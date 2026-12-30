"""单卡排队决策。只读快照，每次至多返回一个请求，实际准入由节点完成。"""

from dataclasses import dataclass
from math import isfinite
from statistics import median
from typing import Iterable, Mapping, Optional, Tuple


POLICIES = ("fifo", "warm", "cost")


@dataclass(frozen=True)
class Job:
    job_id: str
    user: str
    model: str
    arrived: float


@dataclass(frozen=True)
class Resident:
    """每个模型对应一个实例。未就绪时传入 busy=slots、evictable=False。"""

    model: str
    mib: Optional[int]
    busy: int = 0
    slots: int = 1
    last_used: float = 0.0
    evictable: bool = True


@dataclass(frozen=True)
class Decision:
    job: Job
    evict: Tuple[str, ...]
    warm: bool
    reason: str


def choose(
    jobs: Iterable[Job],
    residents: Iterable[Resident],
    *,
    now: float,
    policy: str = "cost",
    free_mib: Optional[int] = None,
    required_mib: Optional[Mapping[str, int]] = None,
    reserve_mib: int = 0,
    load_seconds: Optional[Mapping[str, float]] = None,
    max_wait: float = 30.0,
) -> Optional[Decision]:
    """按同一个单调时钟的秒数决策。调用方先检查用户权限、限额与超时。

    free_mib 是当前剩余量，required_mib 是新实例所需总量，均以 MiB 为单位。
    已加载实例的槽位已计入该实例预留。缺少显存估算时不推测可回收对象。
    max_wait 防止较新的请求持续插队，无法保证显存不足时一定能按时运行。
    回收建议不是授权，调用方仍须在卸载前核实空闲状态并让节点复核容量。
    """
    if policy not in POLICIES:
        raise ValueError("未知调度策略")
    if not isfinite(now) or not isfinite(max_wait) or max_wait < 0 or reserve_mib < 0:
        raise ValueError("调度时间或预留量无效")
    if free_mib is not None and free_mib < 0:
        raise ValueError("剩余显存不得为负值")
    pending = sorted((j for j in jobs if j.arrived <= now), key=lambda j: j.arrived)
    if not pending:
        return None
    # Prefer retaining an idle instance needed by another waiting request.
    # This is a tie-break within the available pool, never a hard reservation
    # that could prevent a protected head request from making progress.
    requested = {job.model for job in pending}
    protected = policy != "fifo" and now - pending[0].arrived >= max_wait
    if policy == "fifo" or protected:
        pending = pending[:1]
    pool = {}
    for instance in residents:
        if instance.model in pool or instance.busy < 0 or instance.slots < 0:
            raise ValueError("实例快照重复或槽位无效")
        pool[instance.model] = instance
    costs = {k: v for k, v in (load_seconds or {}).items()
             if v is not None and isfinite(v) and v > 0}
    fallback = median(costs.values()) if costs else 5.0

    def load(model):
        return costs.get(model, fallback)

    idle = [r for r in pool.values()
            if r.busy == 0 and r.evictable and r.slots > 0 and r.mib and r.mib > 0]
    idle.sort(key=lambda r: (r.model in requested,
                             load(r.model) / r.mib if policy == "cost" else 0,
                             r.last_used, r.model))

    def reclaim(need):
        """空闲实例按策略贪心选择，代价策略再剔除不必回收的实例。"""
        selected = []
        remaining = need
        for r in idle:
            if remaining <= 0:
                break
            selected.append(r)
            remaining -= r.mib
        if remaining > 0:
            return None
        if policy == "cost":
            for r in sorted(selected, key=lambda x: load(x.model), reverse=True):
                if remaining + r.mib <= 0:
                    selected.remove(r)
                    remaining += r.mib
        return tuple(r.model for r in selected)

    candidates = []
    for job in pending:
        instance = pool.get(job.model)
        warm = instance is not None
        victims = ()
        if warm:
            if instance.busy >= instance.slots:
                continue
            action = "复用已加载实例"
        else:
            size = (required_mib or {}).get(job.model)
            if size is None or size <= 0 or free_mib is None:
                action = "显存估算不完整，交由节点核准加载"
            else:
                victims = reclaim(size + reserve_mib - free_mib)
                if victims is None:
                    continue
                action = (f"计划回收 {len(victims)} 个空闲实例后加载" if victims else "加载新实例")
                action += f"（预计占用 {size} MiB，预留 {reserve_mib} MiB）"

        if protected:
            reason = "已达到等待保护阈值"
        elif policy == "fifo":
            reason = "按到达顺序"
        elif policy == "warm":
            reason = "驻留优先"
        else:
            reason = "加载代价与等待时间综合排序"

        # 代价分数用于排序，并非对实际响应时间的预测。回收的惩罚按
        # 未来重新加载一次估计，不假设能够提前知道下一个请求。
        if policy == "cost":
            cold = 0.0 if warm else load(job.model)
            penalty = sum(load(name) for name in victims)
            score = cold + penalty - (now - job.arrived)
            priority = (score, not warm, job.arrived)
            reason += f"（预计加载 {cold:.2f} 秒，回收代价 {penalty:.2f} 秒）"
        else:
            priority = (not warm, job.arrived)
        candidates.append((priority, Decision(job, victims, warm, reason + "，" + action)))
    return min(candidates, key=lambda pair: pair[0])[1] if candidates else None
