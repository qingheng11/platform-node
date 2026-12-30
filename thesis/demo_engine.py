"""离线演示节点。内存中的资源计数和等待均为模拟，不连接设备或网络。"""

import threading


class DemoNode:
    simulation = True
    _total_mib = 8192
    _load_ms = {"demo-06": 1000, "demo-17": 1500, "demo-8b": 2000}
    _service_s = 2

    def __init__(self):
        self.required = {"demo-06": 2800, "demo-17": 4200, "demo-8b": 6600}
        self.models = list(self.required)
        self._lock = threading.Lock()
        self._instances = {}
        self._tasks = {}
        self._counter = 0

    def _free(self):
        return self._total_mib - sum(i["mib"] for i in self._instances.values())

    def snapshot(self):
        with self._lock:
            gpu = {"name": "模拟显卡 · 8 GiB", "free_mib": self._free(), "total_mib": self._total_mib}
            return gpu, {name: value.copy() for name, value in self._instances.items()}

    def _check(self, model):
        if not isinstance(model, str) or model not in self.required:
            raise ValueError("未找到演示模型。")

    def _reserve(self, model):
        """Called under lock, before waiting, so concurrent loads cannot overbook."""
        self._check(model)
        current = self._instances.get(model)
        if current:
            if current["state"] != "idle":
                raise ValueError("模型正在加载或使用中。")
            return current
        if self.required[model] > self._free():
            raise ValueError("capacity")
        self._counter += 1
        current = {
            "id": f"demo-instance-{self._counter}", "state": "loading",
            "mib": self.required[model], "load_ms": None, "slots": 1, "used": 0,
        }
        self._instances[model] = current
        return current

    def unload(self, model):
        with self._lock:
            self._check(model)
            instance = self._instances.get(model)
            if not instance or instance["state"] != "idle":
                raise ValueError("仅可卸载空闲实例。")
            del self._instances[model]

    def prewarm(self, model):
        with self._lock:
            instance = self._reserve(model)
            if instance["state"] == "idle":
                return
        threading.Event().wait(self._load_ms[model] / 1000)
        with self._lock:
            instance.update(state="idle", load_ms=self._load_ms[model])

    def cancel(self, task_id):
        with self._lock:
            signal = self._tasks.get(task_id) if isinstance(task_id, str) else None
            if not signal:
                return False
            signal.set()
            return True

    def infer(self, model, task_id, prompt):
        if not isinstance(task_id, str) or not task_id.strip():
            raise ValueError("任务编号无效。")
        if not isinstance(prompt, str) or not prompt.strip():
            raise ValueError("请先输入问题。")
        signal = threading.Event()
        with self._lock:
            if task_id in self._tasks:
                raise ValueError("任务正在执行。")
            instance = self._reserve(model)
            self._tasks[task_id] = signal
            cold = instance["state"] == "loading"
            if not cold:
                instance.update(state="busy", used=1)

        # Never hold the lock during a delay. Cancellation and snapshots are
        # available during both loading and the simulated response.
        if cold:
            signal.wait(self._load_ms[model] / 1000)
            with self._lock:
                if signal.is_set():
                    del self._instances[model]
                    del self._tasks[task_id]
                    raise ValueError("cancelled")
                instance.update(state="busy", used=1, load_ms=self._load_ms[model])
        signal.wait(self._service_s)
        with self._lock:
            instance.update(state="idle", used=0)
            del self._tasks[task_id]
            if signal.is_set():
                raise ValueError("cancelled")
        action = "加载了新实例" if cold else "复用了已驻留的实例"
        return {
            "answer": f"【离线模拟，未执行 GPU 推理】本次请求{action}，任务结束后实例保持空闲，供后续请求复用。",
            "instance": instance["id"], "input_tokens": None, "output_tokens": None, "generation_ms": None,
        }
