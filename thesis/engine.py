"""One dispatch lane for one GPU. Multiple models can remain resident together."""
from collections import deque
from dataclasses import dataclass, field
from threading import Lock, RLock, Thread, Event
from time import monotonic
from uuid import uuid4

if __package__:
    from .scheduling import Job, Resident, choose, POLICIES
else:
    from scheduling import Job, Resident, choose, POLICIES

USERS = ("admin", "student1", "student2")
ACTIVE = ("queued", "running", "cancelling")
CAPACITY_WAIT = "节点容量不足，等待资源。"


def validate_settings(values, total):
    bounds = {"timeout_s": (10, 1800), "max_wait": (0, 1799), "reserve_mib": (0, 8192),
              "budget_mib": (0, total), "idle_s": (10, 600)}
    if not isinstance(values, dict) or values.keys() != bounds.keys() or any(
            type(values[k]) is not int or not lo <= values[k] <= hi
            for k, (lo, hi) in bounds.items()):
        raise ValueError("请核对调度参数的取值范围。")
    if values["max_wait"] >= values["timeout_s"]:
        raise ValueError("队首保护时间必须小于排队超时。")
    budget, reserve = values["budget_mib"], values["reserve_mib"]
    if reserve >= total or (budget and not 256 <= budget <= total - reserve):
        raise ValueError("预算为 0 表示不限，否则须至少 256 MiB，且不得超过扣除预留后的总显存。")


@dataclass
class Task:
    job: Job
    kind: str
    prompt: str
    policy: str
    state: str = "queued"
    reason: str = "正在等待 GPU"
    started: float = None
    finished: float = None
    warm: bool = None
    answer: str = None
    input_tokens: int = None
    output_tokens: int = None
    load_ms: int = None
    generation_ms: int = None
    events: list = field(default_factory=list)

    def record(self, stage, detail):
        # Keep the admission event and the latest attempts even on repeated retries.
        if len(self.events) >= 64:
            self.events.pop(1)
        self.events.append(dict(at_ms=max(0, round(1000*((self.finished or monotonic())-self.job.arrived))),
                                stage=stage, detail=detail))

    def view(self, now):
        end = self.finished or now
        return dict(id=self.job.job_id, model=self.job.model, kind=self.kind,
                    state=self.state, reason=self.reason, policy=self.policy,
                    wait_ms=round(1000*((self.started or end)-self.job.arrived)),
                    total_ms=round(1000*(end-self.job.arrived)), answer=self.answer,
                    input_tokens=self.input_tokens, output_tokens=self.output_tokens,
                    load_ms=self.load_ms, generation_ms=self.generation_ms, warm=self.warm,
                    events=list(self.events))

    def end(self, state, message=None):
        self.prompt = ""
        self.state, self.finished = state, monotonic()
        if message:
            self.reason = message
        self.record("finish", message or ("执行完成" if state == "succeeded" else "任务结束"))


class Engine:
    def __init__(self, node, policy="cost", timeout_s=120, reserve_mib=512, max_wait=30,
                 store=None, budget_mib=0, idle_s=600):
        if policy not in POLICIES or timeout_s <= 0 or reserve_mib < 0 or max_wait < 0:
            raise ValueError("策略或资源参数无效。")
        self.store = store
        self.dirty = {}
        self.node, self.policy = node, store.policy() if store else policy
        self.timeout, self.reserve, self.max_wait = timeout_s, reserve_mib, max_wait
        self.budget, self.idle_s, self.releasing = budget_mib, idle_s, None
        self.guard = RLock()
        self.probing = Lock()
        self.done = Event()
        self.history = {} if store else {u: deque(maxlen=50) for u in USERS}
        self.pending, self.running = [], None
        self.catalog_changes = set()
        self.last_use, self.costs, self.observed = {}, {}, {}
        self.need = dict(node.required)
        self.stopping, self.wake = False, Event()
        self.update()
        saved = store.scheduler_settings() if store else None
        if saved is not None:
            validate_settings(saved, self.gpu["total_mib"])
            self._apply(saved)
        elif budget_mib:
            validate_settings(self.settings(), self.gpu["total_mib"])
        self.loop = Thread(target=self._loop, name="single-gpu", daemon=True)
        self.loop.start()
        self.monitor = Thread(target=self._monitor, name="lab-inventory", daemon=True)
        self.monitor.start()

    def settings(self):
        with self.guard:
            return dict(timeout_s=self.timeout, max_wait=self.max_wait, reserve_mib=self.reserve,
                        budget_mib=self.budget, idle_s=self.idle_s)

    def _apply(self, values):
        self.timeout, self.max_wait = values["timeout_s"], values["max_wait"]
        self.reserve, self.budget = values["reserve_mib"], values["budget_mib"]
        self.idle_s = values["idle_s"]

    def configure(self, actor, values):
        with self.guard:
            if self._role(actor) != "admin":
                raise ValueError("需要管理员权限。")
            if self.running or self.pending or self.releasing or self.catalog_changes or self.dirty or not self.online:
                raise ValueError("请等待任务、回收和模型变更完成，节点在线且空闲后再调整。")
            validate_settings(values, self.gpu["total_mib"])
            if values["budget_mib"] and self._charged() > values["budget_mib"]:
                raise ValueError("新预算低于已驻留模型总量，请先回收空闲实例。")
            if self.store:
                self.store.save_settings(actor, values)
            self._apply(values)
            self.wake.set()
            return self.settings()

    def _charged(self):
        return sum(row["mib"] or self.need.get(m) or self.gpu["total_mib"]
                   for m, row in self.items.items())

    def _available(self):
        # Apply the physical reserve once. Never report an artificial number as GPU telemetry.
        physical = self.gpu["free_mib"]
        if not self.budget:
            return physical
        return min(physical, self.reserve + max(0, self.budget - self._charged()))

    def _idle_candidate(self, now):
        if self.pending or self.running or self.dirty or self.stopping or self.catalog_changes:
            return None
        for name, row in self.items.items():
            if (row["state"] == "idle" and not row["used"]
                    and now - self.last_use.get(name, now) >= self.idle_s):
                return name
        return None

    def _release_idle(self, name):
        try:
            self.node.unload(name)
            if self.store:
                self.store.idle_release(name)
            self.update()
        finally:
            with self.guard:
                self.last_use[name] = monotonic()
                self.releasing = None

    def _role(self, user):
        if self.store:
            return self.store.role(user)
        if user in USERS:
            return "admin" if user == "admin" else "member"
        return None

    def _save(self, task):
        if self.store is None:
            return
        # The initial write is synchronous before admission. If a later write
        # fails, retain the newest state and stop dispatching until it is saved.
        try:
            self.store.save_task(task.job.user, task.view(monotonic()))
            self.dirty.pop(task.job.job_id, None)
        except (ValueError, OSError):
            self.dirty[task.job.job_id] = task

    def _finish(self, task, state, message=None):
        task.end(state, message)
        self._save(task)

    def restrict(self, user):
        """Revoke waiting work after administrative account changes."""
        with self.guard:
            for t in list(self.pending):
                if t.job.user == user:
                    self.pending.remove(t)
                    self._finish(t, "cancelled", "账号权限已变更，排队任务已撤回。")
            self.wake.set()

    def _monitor(self):
        while not self.done.wait(2):
            with self.guard:
                self._expire(monotonic())
                if not self.running:
                    continue
            try:
                self.update()
            except (OSError, ValueError, TypeError, KeyError):
                with self.guard:
                    self.online = False

    def update(self):
        with self.probing:
            self._refresh()

    def _refresh(self):
        gpu, items = self.node.snapshot()
        if self.store:
            self.store.sample_gpu(gpu)
        with self.guard:
            self.gpu, self.items, self.online = gpu, items, True
            for m, it in items.items():
                self.last_use.setdefault(m, monotonic())
                if it["mib"]:
                    self.need[m] = it["mib"]
                if it["load_ms"] and self.observed.get(m) != it["id"]:
                    val = it["load_ms"] / 1000
                    self.costs[m] = .7*self.costs.get(m, val) + .3*val
                    self.observed[m] = it["id"]

    def _expire(self, now):
        for t in list(self.pending):
            if now - t.job.arrived >= self.timeout:
                self._finish(t, "expired", "排队超时，未执行。")
                self.pending.remove(t)

    def _queue_info(self, user, now):
        """Report arrival order, not a promised execution order. Caller holds guard."""
        for ahead, task in enumerate(self.pending):
            if task.job.user != user:
                continue
            first = self.pending[0]
            protected = (self.policy != "fifo" and first.kind != "unload"
                         and now - first.job.arrived >= self.max_wait)
            model = task.job.model
            item = self.items.get(model)
            if self.dirty:
                reason = "正在保存任务记录，调度暂缓。"
            elif not self.online:
                reason = "等待计算节点恢复。"
            elif self.running:
                reason = "GPU 正在执行任务，当前任务结束后重新调度。"
            elif ahead and (self.policy == "fifo" or protected or first.kind == "unload"):
                reason = "等待已受保护的队首任务。" if protected else "等待排在前面的任务。"
            elif task.kind == "unload":
                reason = "等待确认该实例仍空闲且无人排队使用。"
            elif item and (item["state"] != "idle" or item["used"] or not item["slots"]):
                reason = "等待模型实例空闲并可用。"
            elif task.reason == CAPACITY_WAIT:
                reason = task.reason
            elif not item and self.need.get(model):
                gap = self.need[model] + self.reserve - self._available()
                if gap > 0:
                    reason = f"计入预留后还需 {gap} MiB，等待回收空闲实例或释放显存。"
                else:
                    reason = "等待调度器确认显存并派发。"
            else:
                reason = "等待调度器派发。"
            return dict(ahead=ahead, wait_ms=round(1000*(now-task.job.arrived)),
                        reason=reason, protected=protected and not ahead)
        return None

    def status(self, user):
        with self.guard:
            role = self._role(user)
            if role is None:
                raise ValueError("用户无效。")
            now = monotonic()
            self._expire(now)
            models = []
            for name in self.node.models:
                item = self.items.get(name, {})
                state = item.get("state", "absent")
                if self.running and name == self.running.job.model and self.running.kind != "unload":
                    state = "busy" if item.get("id") and state == "idle" else (
                        "loading" if state == "absent" else state)
                models.append(dict(name=name, state=state, mib=self.need.get(name),
                                   load_ms=round(self.costs[name]*1000) if name in self.costs else None,
                                   slots=item.get("slots", 1), used=item.get("used", 0)))
            queue_info = self._queue_info(user, now)
            tasks = [t.view(now) for t in reversed(self.history.get(user, ()))]
            if queue_info:
                for row in tasks:
                    if row["state"] == "queued":
                        row["reason"] = queue_info["reason"]
            return dict(user=user, admin=role=="admin", simulation=self.node.simulation,
                        policy=self.policy, online=self.online and not self.dirty, timeout_s=self.timeout, limit=1,
                        queued=len(self.pending), running=int(self.running is not None),
                        gpu=dict(self.gpu, reserve_mib=self.reserve, budget_mib=self.budget,
                                 charged_mib=self._charged()), models=models,
                        queue_info=queue_info, tasks=tasks)

    def submit(self, user, model, prompt, kind="infer"):
        with self.guard:
            self._expire(monotonic())
            role = self._role(user)
            if not role or model not in self.node.models or kind not in ("infer","unload","prewarm"):
                raise ValueError("用户、模型或操作无效。")
            if model in self.catalog_changes or model == self.releasing:
                raise ValueError("该模型正在调整，请刷新后再试。")
            if kind != "infer" and role != "admin":
                raise ValueError("需要管理员权限。")
            if kind != "unload" and self.budget and (
                    not self.need.get(model) or self.need[model] > self.budget):
                raise ValueError("模型需求未知或超过当前实验预算，请选择较小模型或联系管理员。")
            if self.stopping or not self.online or self.dirty:
                raise ValueError("计算节点暂不可用。")
            if any(t.state in ACTIVE for t in self.history.get(user, ())):
                raise ValueError("每位用户最多一个在途任务。")
            if kind == "infer" and (not isinstance(prompt, str) or not prompt.strip()
                                    or len(prompt.encode()) > 2048 or "\0" in prompt):
                raise ValueError("问题不能为空，最多 2048 字节。")
            if (kind != "unload" and model not in self.items
                    and (self.need.get(model) or 0) > self.gpu["total_mib"]):
                raise ValueError("该模型的显存预算超过整张卡的容量，请选择较小的模型。")
            if kind == "unload":
                it = self.items.get(model, {})
                if (it.get("state") != "idle" or it.get("used") != 0
                        or any(t and t.job.model == model for t in [self.running, *self.pending])):
                    raise ValueError("有用户在使用或等待该模型，仅可回收空闲实例。")
            task = Task(Job(str(uuid4()), user, model, monotonic()), kind, prompt, self.policy)
            task.record("queued", f"已接收任务，前方排队 {len(self.pending)} 个，执行中 {int(bool(self.running))} 个")
            if self.store:
                if kind != "infer":
                    self.store.log(user, "model." + kind, model)
                self.store.save_task(user, task.view(monotonic()), prompt)
            self.history.setdefault(user, deque(maxlen=50)).append(task)
            self.pending.append(task)
            self.wake.set()
            return task.job.job_id

    def cancel(self, user, task_id):
        with self.guard:
            t = next((t for t in self.history.get(user, ()) if t.job.job_id == task_id), None)
            if not t or t.state not in ACTIVE:
                raise ValueError("没有可取消的本人任务。")
            if t in self.pending:
                self.pending.remove(t)
                self._finish(t, "cancelled", "已在排队阶段取消。")
                self.wake.set()
                return
            if t.kind != "infer":
                raise ValueError("模型管理操作已执行，请等待结果。")
            if t.state == "cancelling":
                return
            t.state, t.reason = "cancelling", "等待节点确认停止。"
            self._save(t)
        Thread(target=self._send_cancel, args=(t,), daemon=True).start()

    def _send_cancel(self, t):
        # Cancellation can race with hashing before the node admits the task.
        for _ in range(300):
            with self.guard:
                if t is not self.running or t.state != "cancelling":
                    return
            try:
                if self.node.cancel(t.job.job_id):
                    return
            except ValueError:
                pass
            Event().wait(.5)

    def set_policy(self, user, policy):
        with self.guard:
            if self._role(user) != "admin" or policy not in POLICIES:
                raise ValueError("没有权限或策略无效。")
            if self.pending or self.running:
                raise ValueError("有任务正在运行或排队，暂时不能切换。")
            if self.store:
                self.store.set_policy(user, policy)
            self.policy = policy

    def _pick(self):
        now = monotonic()
        self._expire(now)
        for task in list(self.dirty.values()):
            self._save(task)
        if not self.pending or self.stopping or self.dirty:
            return None
        first = self.pending[0]
        if first.kind == "unload":
            if any(t.job.model == first.job.model for t in self.pending[1:]):
                self.pending.remove(first)
                self._finish(first, "failed", "已有新请求等待，保留该实例。")
                return None
            first.reason = "管理员回收空闲实例"
            return first, ()
        pool = []
        for m, obj in self.items.items():
            free = obj["state"] == "idle" and obj["used"] == 0
            pool.append(Resident(m, obj["mib"], 0 if free else obj["slots"],
                                 obj["slots"], self.last_use.get(m, 0), free))
        decision = choose([t.job for t in self.pending if t.kind != "unload"], pool,
                          now=now, policy=self.policy, free_mib=self._available(),
                          required_mib=self.need, reserve_mib=self.reserve,
                          load_seconds=self.costs, max_wait=self.max_wait)
        if not decision:
            return None
        chosen = next(t for t in self.pending if t.job == decision.job)
        chosen.reason = decision.reason
        return chosen, decision.evict

    def _loop(self):
        while True:
            with self.guard:
                if self.stopping:
                    return
            try:
                self.update()
                with self.guard:
                    pick = self._pick()
                    if not pick:
                        self.releasing = self._idle_candidate(monotonic())
                    if pick:
                        t, evict = pick
                        capacity = max(0, self._available() - self.reserve)
                        t.record("dispatch", f"{t.reason}。排队 {len(self.pending)} 个，"
                                 f"本次可新增 {capacity} MiB" +
                                 (f"，实验预算 {self.budget} MiB" if self.budget else ""))
                        if self.store:
                            role = self._role(t.job.user)
                            if not role or (t.kind != "infer" and role != "admin"):
                                self.restrict(t.job.user)
                                continue
                            running = dict(t.view(monotonic()), state="running")
                            self.store.save_task(t.job.user, running)
                        self.pending.remove(t)
                        self.running = t
                        t.state, t.started = "running", monotonic()
                if pick:
                    self._execute(t, evict)
                    continue
                if self.releasing:
                    self._release_idle(self.releasing)
                    continue
            except (ValueError, OSError, KeyError, TypeError):
                with self.guard:
                    self.online = False
                    self._expire(monotonic())
            self.wake.wait(1.0)
            self.wake.clear()

    def _execute(self, t, evict):
        m = t.job.model
        try:
            for victim in evict:
                if t.state == "cancelling":
                    raise ValueError("cancelled")
                self.update()
                if m in self.items or self._available() >= self.need[m] + self.reserve:
                    break
                row = self.items.get(victim)
                if row and row["state"] == "idle" and not row["used"]:
                    self.node.unload(victim)
                    with self.guard:
                        t.record("evict", f"已回收空闲实例 {victim}，释放预留 {row['mib']} MiB")
                        self._save(t)
                    if self.store:
                        self.store.eviction(victim, t.policy, t.job.job_id)
            if evict:
                self.update()
                if m not in self.items and self._available() < self.need[m] + self.reserve:
                    raise ValueError("capacity")
                if m in self.items and (self.items[m]["state"] != "idle" or self.items[m]["used"]):
                    raise ValueError("capacity")
            before = self.items.get(m, {}).get("id")
            if t.state == "cancelling":
                raise ValueError("cancelled")
            with self.guard:
                t.record("execute", "正在回收实例" if t.kind == "unload" else
                         ("请求复用驻留实例" if before else "请求加载模型"))
                self._save(t)
            if t.kind == "infer":
                out = self.node.infer(m, t.job.job_id, t.prompt)
            elif t.kind == "unload":
                # A new request or a changed instance can invalidate an earlier
                # administrative unload. Check again before asking the node.
                self.update()
                with self.guard:
                    row = self.items.get(m)
                    if (not row or row["id"] != before or row["state"] != "idle" or row["used"]
                            or any(p.job.model == m for p in self.pending)):
                        self._finish(t, "failed", "实例状态或排队需求已变化，取消回收。")
                        return
                self.node.unload(m)
            else:
                self.node.prewarm(m)
            try:
                self.update()
                after = self.items.get(m, {})
            except (ValueError, TypeError, KeyError, OSError):
                after = {}
                with self.guard:
                    self.online = False
            with self.guard:
                self.last_use[m] = monotonic()
                if t.kind != "unload":
                    instance = out["instance"] if t.kind == "infer" else after.get("id")
                    t.warm = (instance == before) if instance else None
                    if t.warm:
                        t.load_ms = 0
                    elif after.get("id") == instance:
                        t.load_ms = after.get("load_ms")
                    t.record("result", "确认复用已有实例" if t.warm else
                             ("确认新加载实例" if t.warm is False else "实例复用情况未知"))
                if t.kind == "infer":
                    t.answer = out["answer"]
                    t.input_tokens, t.output_tokens = out["input_tokens"], out["output_tokens"]
                    t.generation_ms = out["generation_ms"]
                self._finish(t, "succeeded", "任务已先完成，未取消。" if t.state == "cancelling" else None)
        except (ValueError, TypeError, KeyError, OSError) as exc:
            with self.guard:
                code = str(exc) if isinstance(exc, ValueError) else "unknown"
                if code == "capacity" and t.state != "cancelling" and not self.stopping:
                    t.state, t.started, t.reason = "queued", None, CAPACITY_WAIT
                    t.record("retry", CAPACITY_WAIT)
                    self._save(t)
                    # A younger warm request may have overtaken the oldest one.
                    # Retrying it at the front would defeat the age protection.
                    self.pending.append(t)
                    self.pending.sort(key=lambda task: task.job.arrived)
                elif code == "cancelled" or (code=="capacity" and t.state=="cancelling"):
                    self._finish(t, "cancelled", "请求已取消。")
                elif code == "unknown":
                    self._finish(t, "unknown", "未能核对执行结果，请先检查节点。")
                else:
                    self._finish(t, "failed", "节点操作失败，请核对模型和运行环境。")
        finally:
            with self.guard:
                self.running = None
            if t.state == "queued":
                self.wake.wait(2)
                self.wake.clear()

    def close(self):
        with self.guard:
            self.stopping = True
            for t in self.pending:
                self._finish(t, "cancelled", "调度服务已退出。")
            self.pending.clear()
            self.wake.set()
            self.done.set()
        self.loop.join()
        self.monitor.join()
        for t in list(self.dirty.values()):
            self._save(t)
