"""Check and publish an anonymous local trial summary without importing business tasks."""
import argparse
import csv
import json
import os
from pathlib import Path
import tempfile

from . import setup_lab
from .scheduling import POLICIES
from .trials import PATTERN, USERS, order, summarize


def require(ok):
    if not ok:
        raise ValueError("实验数据不完整或汇总与逐条记录不一致。")


def build(folder, labels=None):
    report = setup_lab.read_private(folder / "summary.json")
    meta = setup_lab.read_private(folder / "metadata.json")
    rounds = report["rounds"]
    require(type(rounds) is int and 1 <= rounds <= 30 and report["schema"] == 1
            and report["source"] == "measurement" and report["load_pattern"] == list(PATTERN)
            and report["models"] == ["M1", "M2"] and not meta["initial_resident"])
    keys = ("schema", "source", "gpu", "total_mib", "budget_mib", "rounds",
            "started_utc", "models", "load_pattern")
    public = {k: report[k] for k in keys}
    require(all(meta[k] == v for k, v in public.items()))
    with (folder / "tasks.csv").open(encoding="utf-8", newline="") as stream:
        raw = list(csv.DictReader(stream))
    require(len(raw) == rounds * len(POLICIES) * len(USERS))
    batches, records = [], []
    for i, (index, policy) in enumerate(order(rounds)):
        group = raw[i*len(USERS):(i+1)*len(USERS)]
        require([r["model"] for r in group] == list(PATTERN)
                and [r["user"] for r in group] == list(USERS)
                and sorted(int(r["dispatch_order"]) for r in group) == list(range(1, len(USERS)+1))
                and len({r["batch_elapsed_ms"] for r in group}) == 1)
        for row in group:
            require(row["state"] == "succeeded" and row["source"] == "measurement"
                    and row["policy"] == policy and int(row["round"]) == index)
            records.append(dict(policy=policy, round=index, state="succeeded",
                                warm={"True": True, "False": False, "": None}[row["warm"]],
                                batch_elapsed_ms=float(row["batch_elapsed_ms"]),
                                **{k: int(row[k]) if row[k] else None for k in (
                                    "load_ms", "wait_ms", "total_ms", "evictions", "batch_peak_used_mib")}))
        batches.append(dict(round=index, policy=policy, elapsed_ms=float(group[0]["batch_elapsed_ms"]),
                            sequence=[r["model"] for r in sorted(group, key=lambda r:int(r["dispatch_order"]))],
                            evictions=sum(int(r["evictions"]) for r in group)))
    policies = [summarize(records, p) for p in POLICIES]
    require(report["policies"] == policies)
    if labels:
        require(len(labels) == 2 and all(x.isprintable() and 1 <= len(x) <= 96 for x in labels))
        public["model_labels"] = dict(zip(public["models"], labels))
    return dict(**public, finished_utc=report["finished_utc"], policies=policies, batches=batches)


def publish(home, folder, labels=None):
    setup_lab.safe_dir(home)
    setup_lab.safe_dir(folder)
    lab = setup_lab.load_lab(home)
    require((home / "platform-data/lab.sqlite3").is_file() and home not in folder.parents
            and home != folder and folder not in home.parents)
    report = build(folder, labels)
    meta = setup_lab.read_private(folder / "metadata.json")
    for code in report["models"]:
        model = meta["calibration"][code]
        alias = model["alias"]
        require(setup_lab.NAME.fullmatch(alias))
        spec = setup_lab.read_private(home / "data/model-plans" / (alias + ".json"))
        require(spec["model_sha256"] == model["model_sha256"] and spec["gpu_uuid"] == lab["gpu_uuid"])
    target = home / "trial-summary.json"
    with tempfile.TemporaryDirectory(dir=home) as tmp:
        path = Path(tmp) / "summary"
        setup_lab.save_new(path, report)
        require(setup_lab.read_private(path) == report)
        if os.path.lexists(target):
            previous = setup_lab.read_private(target)
            require(previous.get("source") == "measurement" and previous.get("schema") == 1)
        os.replace(path, target)
    require(setup_lab.read_private(target) == report)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--home", type=Path, required=True)
    parser.add_argument("--results", type=Path, required=True)
    parser.add_argument("--labels", nargs=2)
    args = parser.parse_args()
    os.umask(0o077)
    try:
        publish(args.home.absolute(), args.results.absolute(), args.labels)
        print("已核对并发布实验摘要，原始数据保留在实验目录。")
    except (OSError, ValueError, KeyError, TypeError, csv.Error):
        parser.error("请检查实验结果、目录权限及网页模型绑定。")
