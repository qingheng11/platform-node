"""单 GPU 冷态对照实验。只接受独立初始化的实验目录，不连接网页服务。

python3 -B -m thesis.trials --home "$HOME/trial-state" --models qwen06 qwen17 \
    --budget-mib 3200 --rounds 3 --out "$HOME/trial-results"

每轮轮换三种策略的运行顺序。各批次开始前清空实例，使用一致的校准先验。
冷态指无驻留模型，操作系统的文件缓存不清除。仅使用合成提问，不导出回答。
"""
import argparse
import contextlib
import csv
from datetime import datetime, timezone
import hashlib
import json
import math
import os
from pathlib import Path
import signal
import statistics
import subprocess
import sys
import time

if __package__:
    from . import setup_lab
    from .bench import METRICS, PROMPT, number
    from .engine import Engine, validate_settings
    from .lab import stop
    from .scheduling import POLICIES
    from .start import own_node
    from .worker import LocalNode
else:
    import setup_lab
    from bench import METRICS, PROMPT, number
    from engine import Engine, validate_settings
    from lab import stop
    from scheduling import POLICIES
    from start import own_node
    from worker import LocalNode


PATTERN = ("M2", "M2", "M1", "M1", "M2", "M2")
USERS = tuple(f"U{i+1}" for i in range(len(PATTERN)))
DEFAULTS = dict(reserve_mib=512, timeout_s=180, max_wait=90, idle_s=600)


def utc_now():
    return datetime.now(timezone.utc).isoformat(timespec="seconds").replace("+00:00", "Z")


def order(rounds):
    for index in range(rounds):
        offset = index % len(POLICIES)
        for policy in POLICIES[offset:] + POLICIES[:offset]:
            yield index + 1, policy


def isolated(home, out):
    setup_lab.load_lab(home)
    if any(os.path.lexists(home / name) for name in ("network.json", "platform-data", "demo-data")):
        raise ValueError("请另行初始化实验目录，禁止使用工作台目录。")
    if home == out or home in out.parents:
        raise ValueError("结果目录应位于实验节点目录之外。")
    setup_lab.safe_dir(out.parent, private=False)
    out.mkdir(mode=0o700)


def check_node(node, models):
    if not isinstance(node, LocalNode) or node.simulation:
        raise ValueError("仅支持单卡真实节点。")
    if len(set(models)) != 2 or len(models) != 2 or any(
            not setup_lab.NAME.fullmatch(m) or m not in node.models for m in models):
        raise ValueError("请指定两个不同且已登记的模型。")
    gpu, items = node.snapshot()
    if items:
        raise ValueError("本批实验应从无驻留实例开始。")
    return gpu


def empty_node(node, models):
    _, items = node.snapshot()
    if set(items).difference(models) or any(
            row["state"] != "idle" or row["used"] for row in items.values()):
        raise ValueError("出现非本次实验的实例或节点未空闲，已停止。")
    for name in items:
        node.unload(name)
    return check_node(node, models)


def calibrate(node, aliases, budget):
    """Use the same measured cost and reservation for every fresh scheduler."""
    info = {}
    for key, model in aliases.items():
        spec = setup_lab.read_private(node.home / "data/model-plans" / (model + ".json"))
        estimated = node.required.get(model) or node.estimate(model)
        if budget and estimated > budget:
            raise ValueError(f"{key} 估算 {estimated} MiB，超过实验预算。")
        start = time.monotonic()
        node.prewarm(model)
        elapsed = round(1000 * (time.monotonic() - start))
        gpu, items = node.snapshot()
        if set(items) != {model} or not items[model]["load_ms"] or not items[model]["mib"]:
            raise ValueError("预热未取得完整的加载耗时或预留量，未开始实验。")
        actual = items[model]["mib"]
        empty_node(node, aliases.values())
        if budget and actual > budget:
            raise ValueError(f"{key} 预热后预留 {actual} MiB，超过实验预算。")
        node.required[model] = actual
        info[key] = dict(alias=model, model_sha256=spec["model_sha256"],
                         context_tokens=spec["context_tokens"], output_tokens=spec["output_tokens"],
                         parallel_slots=spec["parallel_slots"], gpu_layers=spec["gpu_layers"],
                         cpu_threads=spec["cpu_threads"], estimated_mib=estimated,
                         reserved_mib=actual, used_card_mib=gpu["total_mib"]-gpu["free_mib"],
                         load_ms=items[model]["load_ms"], prewarm_wall_ms=elapsed)
        print(f"{key} 预留 {actual} MiB，加载先验 {items[model]['load_ms']} ms。", flush=True)
    return info


class TrialEngine(Engine):
    """Six independent synthetic identities. Inherit admission, dispatch and execution."""
    def __init__(self, node, **settings):
        self.samples = []
        self.after = {}
        super().__init__(node, **settings)

    def _role(self, user):
        return "member" if user in USERS else None

    def _refresh(self):
        super()._refresh()
        with self.guard:
            self.samples.append((time.monotonic(), self.gpu["free_mib"], self._charged()))

    def _finish(self, task, state, message=None):
        if state == "succeeded" and self.online:
            row = self.items.get(task.job.model, {})
            self.after[task.job.user] = self.gpu["free_mib"], row.get("mib")
        super()._finish(task, state, message)


def batch(node, aliases, costs, policy, index, settings):
    initial = check_node(node, aliases.values())
    with contextlib.closing(TrialEngine(node, policy=policy, **settings)) as engine:
        with engine.guard:
            engine.costs.update(costs)
            start = time.monotonic()
            tasks = {}
            for user, code in zip(USERS, PATTERN):
                engine.submit(user, aliases[code], PROMPT)
                tasks[user] = engine.history[user][-1]
        while True:
            with engine.guard:
                if all(t.finished is not None for t in tasks.values()):
                    break
            if not engine.loop.is_alive() or time.monotonic() - start > settings["timeout_s"] + 1200:
                raise ValueError("调度线程中断或批次未在预期时间内结束。")
            time.sleep(.05)
    final, _ = node.snapshot()
    end = max(t.finished for t in tasks.values())
    elapsed = round(1000 * (end - start), 3)
    samples = [dict(at_ms=0, free_mib=initial["free_mib"], reserved_mib=0)]
    samples.extend(dict(at_ms=round((at-start)*1000, 3), free_mib=free, reserved_mib=reserved)
                   for at, free, reserved in engine.samples if start <= at <= end)
    samples.append(dict(at_ms=round(1000 * (time.monotonic()-start), 3),
                        free_mib=final["free_mib"], reserved_mib=None))
    peak = initial["total_mib"] - min(x["free_mib"] for x in samples)
    sequence = sorted((t.started, u) for u, t in tasks.items() if t.started is not None)
    positions = {u: i for i, (_, u) in enumerate(sequence, 1)}
    rows, decisions = [], []
    for user, code in zip(USERS, PATTERN):
        task = tasks[user]
        view = task.view(end)
        events = view["events"]
        free, reserved = engine.after.get(user, (None, None))
        key = dict(policy=policy, round=index, user=user, model=code, dispatch_order=positions.get(user))
        rows.append(dict(source="measurement", **key, state=task.state, warm=task.warm,
                         submitted_ms=round((task.job.arrived-start)*1000, 3),
                         finished_ms=round((task.finished-start)*1000, 3),
                         evictions=sum(e["stage"] == "evict" for e in events),
                         **{m: number(view.get(m)) for m in METRICS},
                         after_free_mib=free, model_reserved_mib=reserved,
                         batch_elapsed_ms=elapsed, batch_peak_used_mib=peak,
                         initial_free_mib=initial["free_mib"], final_free_mib=final["free_mib"]))
        decisions.append(dict(**key, events=events))
    return rows, dict(policy=policy, round=index, tasks=decisions, gpu_samples=samples)


def summarize(records, policy):
    rows = [r for r in records if r["policy"] == policy]
    successful = [r for r in rows if r["state"] == "succeeded"]
    seconds = sum({r["round"]: r["batch_elapsed_ms"] for r in rows}.values()) / 1000
    result = dict(policy=policy, tasks=len(rows), succeeded=len(successful),
                  warm=sum(r["warm"] is True for r in successful),
                  cold=sum(r["warm"] is False for r in successful),
                  evictions=sum(r["evictions"] for r in rows),
                  throughput_rps=round(len(successful)/seconds, 6) if seconds else None,
                  peak_used_mib=max(r["batch_peak_used_mib"] for r in rows))
    for field in ("wait_ms", "total_ms", "load_ms"):
        values = sorted(r[field] for r in successful if r[field] is not None)
        result["mean_"+field] = round(statistics.mean(values), 3) if values else None
        if field != "load_ms":
            result["p95_"+field] = values[math.ceil(.95*len(values))-1] if values else None
    return result


def write_csv(file, rows):
    writer = csv.DictWriter(file, fieldnames=list(rows[0]))
    if file.tell() == 0:
        writer.writeheader()
    writer.writerows(rows)
    file.flush()


def run(home, models, budget, rounds, out):
    settings = dict(**DEFAULTS, budget_mib=budget)
    aliases = dict(zip(("M1", "M2"), models))
    with setup_lab.locked(home):
        isolated(home, out)
        with own_node(home), (out / "tasks.csv").open("x", encoding="utf-8", newline="") as stream:
            node = LocalNode(home)
            gpu = check_node(node, models)
            validate_settings(settings, gpu["total_mib"])
            priors = calibrate(node, aliases, budget)
            costs = {model: priors[key]["load_ms"] / 1000 for key, model in aliases.items()}
            common = dict(schema=1, source="measurement", gpu=gpu["name"], total_mib=gpu["total_mib"],
                          budget_mib=budget, rounds=rounds, started_utc=utc_now(),
                          models=list(aliases), load_pattern=PATTERN)
            metadata = dict(**common, calibration=priors, settings=settings,
                            prompt=PROMPT, schedule=list(order(rounds)), initial_resident=[],
                            binary_sha256=hashlib.sha256(Path(node.lab["bin"]).read_bytes()).hexdigest(),
                            scripts_sha256={n: hashlib.sha256(Path(__file__).with_name(n).read_bytes()).hexdigest()
                                            for n in ("trials.py", "scheduling.py", "engine.py", "worker.py")},
                            notes=[
                                "同批全部请求入队后开始派发。冷态仅指无驻留实例，未清空系统文件缓存。",
                                "模型预算约束预留量，显存采样为全卡实测，含其他进程。每批次末另取一次采样。",
                                "批次耗时从提交首任务前到最后终态，不含校准、重置、调度器初始化和收尾。",
                                "成功请求数除以各批次耗时之和为吞吐。成功任务的有效值计算均值和最近秩 P95。",
                                "加载耗时来自节点，热复用记零，未测值留空。决策事件时间相对各自提交时刻。",
                                "回收数只含调度中的实际回收，不含批次间清场。每轮同策略批次指标在六行重复。"])
            setup_lab.save_new(out / "metadata.json", metadata)
            records, traces = [], []
            for index, policy in order(rounds):
                rows, trace = batch(node, aliases, costs, policy, index, settings)
                records.extend(rows)
                traces.append(trace)
                write_csv(stream, rows)
                stage = out / "decisions.tmp"
                setup_lab.save_new(stage, traces)
                os.replace(stage, out / "decisions.json")
                done = sum(r["state"] == "succeeded" for r in rows)
                print(f"轮次 {index}/{rounds} · {policy} · 成功 {done}/{len(rows)} · "
                      f"{rows[0]['batch_elapsed_ms']} ms", flush=True)
                empty_node(node, models)
    policies = [summarize(records, policy) for policy in POLICIES]
    with (out / "summary.csv").open("x", encoding="utf-8", newline="") as file:
        write_csv(file, policies)
    setup_lab.save_new(out / "summary.json", dict(**common, finished_utc=utc_now(), policies=policies))
    return int(any(r["state"] != "succeeded" for r in records))


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--home", required=True, type=Path)
    parser.add_argument("--models", nargs=2, required=True)
    parser.add_argument("--out", type=Path, required=True)
    parser.add_argument("--budget-mib", type=int, default=3200, help="模型预留总预算，0 表示不限")
    parser.add_argument("--rounds", type=int, default=3)
    args = parser.parse_args(argv)
    if sys.platform != "linux" or not 1 <= args.rounds <= 30:
        parser.error("请在 Linux 运行，轮数须为 1 至 30。")
    old = os.umask(0o077)
    previous = signal.signal(signal.SIGTERM, stop)
    try:
        return run(args.home.expanduser().absolute(), args.models, args.budget_mib,
                   args.rounds, args.out.expanduser().absolute())
    except FileExistsError:
        print("结果目录已存在，未覆盖。", file=sys.stderr)
    except BlockingIOError:
        print("目录仍被占用，未开始实验。", file=sys.stderr)
    except ValueError as exc:
        print(str(exc), file=sys.stderr)
    except (OSError, subprocess.SubprocessError, KeyError, TypeError):
        print("请核对独立节点、目录权限、模型配置与显卡。", file=sys.stderr)
    except KeyboardInterrupt:
        return 130
    finally:
        signal.signal(signal.SIGTERM, previous)
        os.umask(old)
    return 1


if __name__ == "__main__":
    sys.exit(main())
