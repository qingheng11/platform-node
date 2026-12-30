#!/usr/bin/env python3
"""单卡实测。需已启动独立实验节点，运行前退出同一实验目录的网页程序。

python3 thesis/bench.py --home ~/.local/share/llm-lab --models qwen17 qwen8 qwen06 --csv run1.csv

每次运行一个策略，连续两轮，每轮三人同时入队。M1 至 M3 对应传参顺序。
默认保留空闲实例。--prime-last 先回收本次计划里的前两项空闲实例，仅预热第三项。
"""

import argparse
import csv
import math
import statistics
import sys
import time
from pathlib import Path

if __package__:
    from . import setup_lab
    from .scheduling import POLICIES
else:
    import setup_lab
    from scheduling import POLICIES


USERS = ("student1", "student2", "admin")
PROMPT = "请用一句中文解释太阳为什么会发光。"
FINAL = {"succeeded", "failed", "expired", "cancelled", "unknown"}
METRICS = ("wait_ms", "load_ms", "generation_ms", "total_ms", "input_tokens", "output_tokens")
FIELDS = ("source", "policy", "round", "user", "model", "initial_resident", "initial_free_mib",
          "submitted_ms", "state", "warm", *METRICS, "round_elapsed_ms", "round_throughput_req_s")


def number(value):
    """缺测保留空白，既不导出任意字符串，也不把未知量写成零。"""
    if type(value) in (int, float) and value >= 0 and math.isfinite(value):
        return value
    return None


def preflight(node, models):
    if getattr(node, "simulation", False):
        raise ValueError("实测入口不接受模拟节点。")
    if len(set(models)) != 3 or any(not setup_lab.NAME.fullmatch(m) or m not in node.models
                                    for m in models):
        raise ValueError("需指定三个不同的已登记模型计划。")
    gpu, items = node.snapshot()
    if any(item.get("state") != "idle" or item.get("used", 0) != 0 for item in items.values()):
        raise ValueError("实验节点有正在使用、加载或状态异常的实例，请等待恢复空闲。")
    if set(items).difference(models):
        raise ValueError("另有本轮未选中的实例驻留，请改用独立的实验目录。")
    return gpu, items


def batch(engine, models, policy, index, gpu, initial):
    # 同轮请求全都提交后才允许派发。锁内不等待任务，也不调用外部节点。
    with engine.guard:
        start = time.perf_counter()
        pending = {}
        for i, (user, model) in enumerate(zip(USERS, models), 1):
            submitted = (time.perf_counter() - start) * 1000
            task_id = engine.submit(user, model, PROMPT, kind="infer")
            pending[user] = task_id, {
                "source": "measurement", "policy": policy, "round": index,
                "user": f"U{i}", "model": f"M{i}", "initial_resident": model in initial,
                "initial_free_mib": number(gpu.get("free_mib")), "submitted_ms": round(submitted, 3),
            }
    rows = []
    while pending:
        for user, (task_id, row) in list(pending.items()):
            task = next((t for t in engine.status(user)["tasks"] if t.get("id") == task_id), None)
            if not task or task.get("state") not in FINAL:
                continue
            row["state"] = task["state"]
            row["warm"] = task["warm"] if type(task.get("warm")) is bool else None
            row.update({k: number(task.get(k)) for k in METRICS})
            rows.append(row)
            del pending[user]
        if pending:
            # 节点单次推理的超时为 910 秒。为估算、回收和终态确认预留时间。
            if time.perf_counter() - start >= 2700:
                raise ValueError("等待本轮结果超过 45 分钟，请检查实验节点状态。")
            time.sleep(0.05)
    seconds = time.perf_counter() - start
    done = sum(row["state"] == "succeeded" for row in rows)
    for row in rows:
        row["round_elapsed_ms"] = round(seconds * 1000, 3)
        row["round_throughput_req_s"] = round(done / seconds, 6) if seconds > 0 else None
    return sorted(rows, key=lambda r: r["user"])


def report(rows):
    completed = sum(row["state"] == "succeeded" for row in rows)
    seconds = sum(r["round_elapsed_ms"] for r in rows if r["user"] == "U1") / 1000
    print(f"实验结束，成功 {completed}/{len(rows)}，完成率 {completed / len(rows):.1%}。")
    print(f"成功请求中复用 {sum(r['state'] == 'succeeded' and r['warm'] is True for r in rows)} 次，"
          f"冷启动 {sum(r['state'] == 'succeeded' and r['warm'] is False for r in rows)} 次，未知状态不计。")
    if seconds > 0:
        print(f"成功请求吞吐 {completed / seconds:.4f} 请求/秒，按两轮测量时长之和计算。")
    for key, title in (("wait_ms", "排队"), ("load_ms", "加载"),
                       ("generation_ms", "生成"), ("total_ms", "端到端")):
        samples = [r[key] for r in rows if r[key] is not None]
        value = f"{statistics.mean(samples):.1f} 毫秒" if samples else "无数据"
        print(f"{title}平均耗时 {value}，有效样本 {len(samples)}。")
    print("缺失值留空。排队、加载和生成均非首 Token 延迟。每轮吞吐在该轮三行中重复记录。")
    return 0 if completed == len(rows) else 1


def run(home, models, policy, destination, node_factory, engine_factory, prime_last=False):
    if not home.is_absolute():
        raise ValueError("实验目录必须使用绝对路径。")
    if policy not in POLICIES or len(models) != 3:
        raise ValueError("需要一种有效策略和三个已登记模型。")
    with setup_lab.locked(home):
        node = node_factory(home)
        gpu, initial = preflight(node, models)
        with destination.open("x", newline="", encoding="utf-8") as f:
            writer = csv.DictWriter(f, fieldnames=FIELDS)
            writer.writeheader()
            if prime_last:
                for m in models[:2]:
                    if m in initial:
                        node.unload(m)
                if models[2] not in initial:
                    node.prewarm(models[2])
                gpu, initial = preflight(node, models)
                if set(initial) != {models[2]}:
                    raise ValueError("预热后状态不符合实验条件，未开始测量。")
            print(f"真实推理，策略 {policy}。调度器可能复用或回收空闲实验实例。")
            print("M1 至 M3 按命令行模型顺序编号。比较前请核对初始驻留及可用显存。", flush=True)
            engine = engine_factory(node, policy=policy, timeout_s=120, reserve_mib=512)
            try:
                rows = []
                for index in (1, 2):
                    if index == 2:
                        gpu, initial = preflight(node, models)
                    result = batch(engine, models, policy, index, gpu, initial)
                    writer.writerows(result)
                    f.flush()
                    rows.extend(result)
                    print(f"第 {index} 轮已写入 3 条记录。", flush=True)
            finally:
                engine.close()
    return report(rows)


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--home", required=True, type=Path)
    parser.add_argument("--models", required=True, nargs=3)
    parser.add_argument("--csv", required=True, type=Path, help="新文件，已有文件不会覆盖")
    parser.add_argument("--policy", choices=POLICIES, default="cost")
    parser.add_argument("--prime-last", action="store_true", help="回收前两项空闲实例，仅预热最后一项")
    args = parser.parse_args(argv)
    if sys.platform != "linux":
        parser.error("请在已配置独立节点的 Linux 机器上执行。")
    if __package__:
        from .engine import Engine
        from .worker import LocalNode
    else:
        from engine import Engine
        from worker import LocalNode
    try:
        return run(args.home.expanduser(), args.models, args.policy, args.csv.expanduser(),
                   LocalNode, Engine, args.prime_last)
    except BlockingIOError:
        print("同一实验目录正在使用中，请退出网页程序或等待其他实验完成。", file=sys.stderr)
    except FileExistsError:
        print("CSV 已存在，请指定新的文件名。", file=sys.stderr)
    except ValueError as exc:
        print(str(exc), file=sys.stderr)
    except (OSError, RuntimeError):
        print("实测未完成，请检查实验目录、节点状态和 CSV 路径。", file=sys.stderr)
    return 1


if __name__ == "__main__":
    sys.exit(main())
