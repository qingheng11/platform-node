"""A private local compute-node process. No platform API or downloaded code."""
import hashlib
import json
import os
import tempfile
from pathlib import Path
import subprocess

if __package__:
    from . import setup_lab
else:
    import setup_lab


def mib(n):
    return (n + 1048575) // 1048576


class LocalNode:
    simulation = False

    def __init__(self, home):
        self.home = Path(home)
        self.lab = setup_lab.load_lab(self.home)
        self.pin = self.lab["gpu_uuid"]
        self.models = []
        self.required = {}
        self.fingerprints = {}
        root = Path(self.lab["paths"]["state"]) / "model-plans"
        available = self._call("model-list")["plan_assets"]
        for plan in sorted(root.glob("*.json")):
            spec = setup_lab.read_private(plan)
            if (not setup_lab.NAME.fullmatch(plan.stem) or spec.get("gpu_uuid") != self.pin
                    or spec.get("max_gpus") != 1 or not available.get(plan.stem)):
                raise ValueError("计划校验失败，请检查单卡绑定及模型文件。")
            self.models.append(plan.stem)
            self.fingerprints[plan.stem] = hashlib.sha256(plan.read_bytes()).hexdigest()
            if spec.get("resource_mode") == "manual":
                self.required[plan.stem] = int(spec["vram_mib"])
        if not self.models:
            raise ValueError("请先添加一个本地模型。")
        # Use only previously verified budgets bound to this plan and hardware.
        try:
            saved = setup_lab.read_private(self.home / "budgets.json")
        except FileNotFoundError:
            saved = {}
        for model, key in self.fingerprints.items():
            count = saved.get(key)
            if type(count) is int and count > 0:
                self.required.setdefault(model, count)
        for model, item in self.snapshot()[1].items():
            if item["state"] in ("idle", "busy") and item["mib"]:
                self.required[model] = item["mib"]

    def calibrate(self):
        """Caller holds the experiment lock. Only persist fully verified sets."""
        for model in self.models:
            if model not in self.required:
                self.estimate(model)
        values = {self.fingerprints[m]: self.required[m] for m in self.models}
        if not all(type(n) is int and n > 0 for n in values.values()):
            raise ValueError("无法取得完整的显存预算。")
        with tempfile.NamedTemporaryFile("w", dir=self.home, delete=False, encoding="utf-8") as out:
            json.dump(values, out)
        os.replace(out.name, self.home / "budgets.json")

    def _call(self, *args, prompt="", timeout=12):
        try:
            r = subprocess.run(setup_lab.node_command(self.lab, *args),
                               env=setup_lab.node_env(self.lab), input=prompt.encode(),
                               capture_output=True, timeout=timeout)
            if r.returncode:
                err = r.stderr.decode("utf-8", "replace")
                if "请求已取消" in err:
                    raise ValueError("cancelled")
                if "resource_capacity_unavailable" in err:
                    raise ValueError("capacity")
                if "当前节点没有对应的活动任务" in err:
                    raise ValueError("not_active")
                if "请先启动" in err:
                    raise ValueError("请先启动本机实验节点。")
                if "校验" in err or "SHA" in err:
                    raise ValueError("模型或运行环境校验未通过。")
                if "活动任务" in err or "卸载" in err:
                    raise ValueError("节点拒绝卸载，请确认实例空闲。")
                raise ValueError("节点执行失败，请在终端核对本机服务和资源。")
            data = json.loads(r.stdout)
            if not isinstance(data, dict):
                raise ValueError("节点响应无效。")
            return data
        except (OSError, subprocess.TimeoutExpired, json.JSONDecodeError, UnicodeError):
            raise ValueError("unknown") from None

    def snapshot(self):
        raw = self._call("model-list")
        cards = self._call("gpu", "inventory")["gpus"]
        if len(cards) != 1 or cards[0]["uuid"] != self.pin:
            raise ValueError("显卡绑定不匹配，暂停派发。")
        g = cards[0]
        free, total = g["vram_free_bytes"], g["vram_total_bytes"]
        if not isinstance(free, int) or not isinstance(total, int) or not 0 <= free <= total or not total:
            raise ValueError("无法读取有效的显存信息。")
        gpu = dict(name=g["name"], free_mib=free // 1048576, total_mib=total // 1048576)
        items = {}
        for row in raw["instances"]:
            inst, model = row["instance"], row["plan"]
            if model not in self.models or inst["gpu_uuid"] != self.pin or row.get("gpu_count") not in (None, 1):
                raise ValueError("出现未登记实例或多卡实例，停止派发。")
            phase = inst["phase"]
            if row["unloading"] or row.get("calibration_error"):
                state = "blocked"
            elif phase == "ready":
                state = "busy" if row["slots_used"] else "idle"
            else:
                state = "loading" if phase == "starting" else "blocked"
            items[model] = dict(id=inst["instance_id"], state=state,
                                mib=mib(inst["reserved_vram_bytes"]), load_ms=row.get("load_duration_ms"),
                                slots=row["slots_total"], used=row["slots_used"])
        return gpu, items

    def estimate(self, model):
        if model not in self.models:
            raise ValueError("未登记模型。")
        p = self._call("model-estimate", model, timeout=300)["placement"]["gpus"]
        if len(p) != 1 or p[0]["gpu_uuid"] != self.pin:
            raise ValueError("资源估算未限定目标卡。")
        self.required[model] = mib(p[0]["reserved_bytes"])
        return self.required[model]

    def infer(self, model, task_id, prompt):
        if model not in self.models:
            raise ValueError("未登记模型。")
        data = self._call("model-run-stdin", model, task_id, prompt=prompt, timeout=910)
        if data.get("task_id") != task_id or not data.get("instance_id"):
            raise ValueError("unknown")
        answer = data["answer"]
        return dict(answer=answer["text"], instance=data["instance_id"],
                    input_tokens=answer.get("input_tokens"), output_tokens=answer.get("output_tokens"),
                    generation_ms=answer.get("generation_duration_ms"))

    def cancel(self, task_id):
        try:
            data = self._call("model-cancel", task_id)
            return data.get("task_id") == task_id and data.get("cancel_requested") is True
        except ValueError as e:
            if str(e) == "not_active":
                return False
            raise

    def unload(self, model):
        if model not in self.models:
            raise ValueError("未登记模型。")
        item = self.snapshot()[1].get(model)
        if not item or item["used"] or item["state"] != "idle":
            raise ValueError("仅可回收空闲实例。")
        if not self._call("model-unload", model, timeout=120).get("unloaded"):
            raise ValueError("回收结果未确认。")

    def prewarm(self, model):
        if model not in self.models:
            raise ValueError("未登记模型。")
        if not self._call("model-prewarm", model, timeout=600).get("ready"):
            raise ValueError("预热结果未确认。")
