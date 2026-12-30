"""复现单卡调度离线对照实验。仅使用固定的模拟数据，不调用模型或 GPU。

从仓库根目录执行 python3 thesis/experiment.py --csv evidence/simulation.csv
可加 --trace evidence/simulation-requests.csv 导出每条模拟请求的结果。
"""

import argparse
import csv
from math import ceil
from pathlib import Path
from statistics import mean

if __package__:
    from .scheduling import POLICIES, Job, Resident, choose
else:
    from scheduling import POLICIES, Job, Resident, choose


# 每个场景均从空卡、无历史开始，所有策略得到相同的到达时间和模型顺序。
# 每次只模拟一个请求执行，排队超时以被派发前的等待为准。
CAPACITY_MIB = 8192
RESERVE_MIB = 512
SIZE_MIB = {"M1": 2800, "M2": 4200, "M3": 6600}
LOAD_S = {"M1": 2, "M2": 4, "M3": 7}
SERVICE_S = 2
PROTECT_S = 30
TIMEOUT_S = 90
USERS = ("A", "B", "C")
PATTERN = ("M1", "M2", "M3", "M1", "M1", "M2", "M3", "M2", "M1", "M3")
SCENARIOS = ("sparse", "burst")


def workload(scenario):
    """两个场景使用相同的 30 个请求，仅改变到达间隔。"""
    if scenario not in SCENARIOS:
        raise ValueError("未知模拟场景")
    return tuple(
        Job(f"J{i + 1:02d}", USERS[i % len(USERS)], model,
            i * 12 if scenario == "sparse" else (i // 10) * 30 + (i % 10) * 0.5)
        for i, model in enumerate(PATTERN * 3)
    )


def simulate(policy, scenario):
    """离散事件模拟。只把已经发生过的加载耗时传给 choose。"""
    trace = workload(scenario)
    pending = list(trace)
    now = 0.0
    pool = {}
    history = {}
    rows = []
    while pending:
        now = max(now, pending[0].arrived)
        expired = [job for job in pending if now - job.arrived >= TIMEOUT_S]
        for job in expired:
            pending.remove(job)
            rows.append(_row(policy, scenario, job, "timeout", TIMEOUT_S,
                             job.arrived + TIMEOUT_S))
        if not pending or pending[0].arrived > now:
            continue
        free = CAPACITY_MIB - sum(r.mib for r in pool.values())
        decision = choose(
            pending, pool.values(), now=now, policy=policy, free_mib=free,
            required_mib=SIZE_MIB, reserve_mib=RESERVE_MIB,
            load_seconds=history, max_wait=PROTECT_S,
        )
        if decision is None:
            # 当前无忙实例，只有新请求到达或最早任务超时会改变候选集。
            now = min([pending[0].arrived + TIMEOUT_S]
                      + [j.arrived for j in pending if j.arrived > now])
            continue
        job = decision.job
        pending.remove(job)
        wait = now - job.arrived
        for name in decision.evict:
            del pool[name]
        loaded = 0
        if not decision.warm:
            loaded = LOAD_S[job.model]
            history[job.model] = loaded
        now += loaded + SERVICE_S
        pool[job.model] = Resident(job.model, SIZE_MIB[job.model], last_used=now)
        if sum(r.mib for r in pool.values()) + RESERVE_MIB > CAPACITY_MIB:
            raise RuntimeError("模拟显存预算超限")
        rows.append(_row(policy, scenario, job, "completed", wait, now,
                         loaded, ",".join(decision.evict)))
    return rows


def _row(policy, scenario, job, status, wait, finish, load=0, evicted=""):
    return {
        "source": "simulation", "scenario": scenario, "policy": policy,
        "job": job.job_id, "user": job.user, "model": job.model, "arrival_s": job.arrived,
        "status": status, "queue_wait_s": wait, "load_s": load, "finish_s": finish,
        "evicted": evicted,
    }


def summarize(rows):
    """排队等待包含超时请求，吞吐为首个到达至最后一个终态的完成数/秒。"""
    waits = sorted(row["queue_wait_s"] for row in rows)
    completed = sum(row["status"] == "completed" for row in rows)
    span = max(row["finish_s"] for row in rows) - min(row["arrival_s"] for row in rows)
    return {
        "source": "simulation", "scenario": rows[0]["scenario"], "policy": rows[0]["policy"],
        "requests": len(rows), "completed": completed, "timeouts": len(rows) - completed,
        "completion_pct": round(100 * completed / len(rows), 2),
        "mean_queue_wait_s": round(mean(waits), 3),
        "p95_queue_wait_s": waits[ceil(len(waits) * 0.95) - 1],
        "cold_loads": sum(row["load_s"] > 0 for row in rows),
        "elapsed_s": span, "throughput_req_s": round(completed / span, 5),
    }


def write_csv(path, rows):
    path.parent.mkdir(parents=True, exist_ok=True)
    with path.open("w", encoding="utf-8", newline="") as stream:
        writer = csv.DictWriter(stream, fieldnames=list(rows[0]))
        writer.writeheader()
        writer.writerows(rows)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--csv", type=Path, help="模拟汇总 CSV 路径")
    parser.add_argument("--trace", type=Path, help="模拟逐请求 CSV 路径")
    args = parser.parse_args()
    if args.csv and args.trace and args.csv.resolve() == args.trace.resolve():
        parser.error("汇总和逐请求数据请指定不同文件")
    print("离线模拟，不执行真实推理。3 名用户，3 个模型，单卡串行，每个场景 30 个请求。")
    print(f"模拟显存 {CAPACITY_MIB} MiB，预留 {RESERVE_MIB} MiB，"
          f"等待保护 {PROTECT_S} 秒，排队超时 {TIMEOUT_S} 秒。")
    print(f"模拟模型占用 MiB {SIZE_MIB}，冷加载秒数 {LOAD_S}，每次推理 {SERVICE_S} 秒。")
    print("sparse 每 12 秒到达 1 条，burst 每 30 秒集中到达 10 条（间隔 0.5 秒）。")
    print("场景    策略  平均排队(s)  P95排队(s)  完成率  冷加载次数  吞吐(请求/s)")
    summary = []
    details = []
    for scenario in SCENARIOS:
        for policy in POLICIES:
            rows = simulate(policy, scenario)
            item = summarize(rows)
            print(f"{scenario:<7} {policy:<5} {item['mean_queue_wait_s']:>9.2f} "
                  f"{item['p95_queue_wait_s']:>11.2f} {item['completion_pct']:>8.2f}% "
                  f"{item['cold_loads']:>7} {item['throughput_req_s']:>14.5f}")
            summary.append(item)
            details.extend(rows)
    print("排队时间含超时请求，不含加载或生成耗时。吞吐按完成数除以整个场景时长计算。")
    print("固定模拟耗时，未模拟卸载开销、并行推理或显存波动，结果仅适用于本次模拟。")
    if args.csv:
        write_csv(args.csv, summary)
    if args.trace:
        write_csv(args.trace, details)


if __name__ == "__main__":
    main()
