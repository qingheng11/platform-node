"""Serialize catalog writes without stopping the currently serving GPU worker."""
from pathlib import Path
from threading import Event, Lock, Thread

from . import download, setup_lab
from .worker import LocalNode


def labels(models):
    return {m["name"]: dict(display_name=m["display_name"], variant=m["variant"]) for m in models}


class Resources:
    """One manager per private lab. Never acquire the catalog lock inside engine.guard."""

    def __init__(self, home, catalog, engine):
        self.home, self.catalog, self.engine = Path(home), catalog, engine
        self.store = engine.store
        self.lock = Lock()
        self.closed, self.cancelled = Event(), Event()
        self.thread, self.job = None, None
        self.writing, self.publishing = False, False
        self.labels = labels(catalog.list_models())

    def close(self):
        with self.lock:
            self.closed.set()
            self.cancelled.set()
            thread = self.thread
        if thread is not None:
            thread.join()

    def snapshot(self):
        try:
            rows, disk = self.catalog.inventory()
            models = [dict(m, runtime=m["runtime_id"]) for m in rows]
            runtimes = [dict(r, id=r["runtime_id"]) for r in self.catalog.runtimes()]
            files = self.catalog.scan()
            disk["imports_bytes"] = sum(item["size_bytes"] for item in files if not item["error"])
        except OSError:
            raise ValueError("读取模型目录失败，请检查文件和目录权限。") from None
        try:
            inbox = "~/" + str(self.catalog.imports.relative_to(Path.home()))
        except ValueError:
            inbox = str(self.catalog.imports)
        with self.lock:
            job = dict(self.job) if self.job else None
        return dict(models=models, runtimes=runtimes, imports=files, inbox=inbox, job=job, disk=disk)

    def _claim(self):
        if self.closed.is_set() or self.writing:
            raise ValueError("模型管理任务正在处理，请稍后再试。")
        self.writing = True

    def _permission(self, user):
        if self.closed.is_set() or self.store.role(user) != "admin":
            raise ValueError("管理员权限已变更或服务即将退出。")

    def _update_node(self, user, name, operation):
        # Fence only the affected ID. Other users keep their queue and instances.
        e = self.engine
        with e.guard:
            self._permission(user)
            if not e.online or e.dirty or e.stopping:
                raise ValueError("节点暂不可用，请稍后再试。")
            if name == e.releasing or name in e.items or any(t and t.job.model == name for t in [e.running, *e.pending]):
                raise ValueError("模型已驻留或存在排队、执行中的任务，请等待任务结束并回收实例。")
            e.catalog_changes.add(name)
        try:
            prepared = []

            def validate():
                self._permission(user)
                candidate = LocalNode(self.home)
                candidate.calibrate()
                self._permission(user)
                prepared.append(candidate)

            operation(validate)
            candidate, = prepared
            # The process stays alive. Replace just the plan index; no GPU reset.
            with e.probing, e.guard:
                e.node = candidate
                e.need = {m: e.need.get(m, n) for m, n in candidate.required.items()}
                for field in (e.observed, e.last_use, e.costs):
                    for m in set(field).difference(candidate.models):
                        field.pop(m, None)
                e.wake.set()
        finally:
            with e.guard:
                e.catalog_changes.discard(name)

    def change(self, user, action, name, display_name=None, *, confirm_name=None, sha256=None):
        if not setup_lab.NAME.fullmatch(name) or action not in ("enable", "disable", "edit", "archive", "restore", "purge"):
            raise ValueError("模型标识或操作无效。")
        if action == "purge":
            if name != confirm_name or not sha256:
                raise ValueError("请确认模型标识和文件摘要。")
            self.start(user, "purge", name, name=name, confirm_name=confirm_name, sha256=sha256)
            return
        if action == "enable":
            self.start(user, "enable", name, name=name)
            return
        with self.lock:
            self._claim()
        try:
            self._permission(user)
            if action == "edit":
                if not display_name:
                    raise ValueError("请填写模型展示名称。")
                self.catalog.rename(name, display_name)
            elif action == "disable":
                self._update_node(user, name, lambda check: self.catalog.set_enabled(name, False, refresh=check))
            else:
                self.catalog.set_archived(name, action == "archive")
            self.labels = labels(self.catalog.list_models())
            self.store.log(user, "model." + action, name)
        except OSError:
            raise ValueError("模型目录操作失败，请检查磁盘和文件权限。") from None
        finally:
            with self.lock:
                self.writing = False

    def start(self, user, kind, filename, **args):
        self._permission(user)
        if kind == "download":
            download.validate(args["url"], filename, args["sha256"])
        elif kind not in ("import", "enable", "purge") or not setup_lab.NAME.fullmatch(args["name"]):
            raise ValueError("请检查模型标识。")
        with self.lock:
            self._claim()
            self.cancelled.clear()
            self.publishing = False
            hints = {"download": "正在下载并校验文件。", "purge": "正在核验归档文件，校验通过后清理。"}
            self.job = dict(kind=kind, filename=filename, state="running", received=0,
                            total=None, message=hints.get(kind, "正在核对模型和显存需求。"))
            self.thread = Thread(target=self._run, args=(user, kind, filename, args),
                                 name="catalog-job", daemon=True)
            try:
                self.thread.start()
            except RuntimeError:
                self.thread = self.job = None
                self.writing = False
                raise ValueError("无法启动模型管理任务。") from None

    def _progress(self, received, total):
        with self.lock:
            if self.closed.is_set() or self.cancelled.is_set():
                raise ValueError("任务已取消。")
            self.job.update(received=received, total=total)

    def cancel(self, user):
        with self.lock:
            if (not self.writing or not self.job or self.job["state"] != "running"
                    or self.job["kind"] != "download" or self.publishing):
                raise ValueError("没有可取消的下载任务。")
            self.store.log(user, "model.cancel_download", "inbox")
            self.cancelled.set()
            self.job["message"] = "正在取消下载。"

    def _run(self, user, kind, filename, args):
        state = "succeeded"
        message = "模型已通过校验并上架。"

        def publishing():
            with self.lock:
                self._permission(user)
                if self.cancelled.is_set():
                    raise ValueError("下载已取消。")
                self.publishing = True

        try:
            if kind == "download":
                download.fetch(self.catalog.imports, args["url"], filename, args["sha256"],
                               self._progress, self.cancelled, publishing)
                message = "校验通过。请在导入目录选择运行环境，确认导入。"
                self.store.log(user, "model.download", "inbox")
            elif kind == "purge":
                name = args["name"]
                e = self.engine

                def verify():
                    self._permission(user)
                    if (not e.online or e.dirty or e.stopping or name in e.node.models or name in e.items
                            or name == e.releasing or name in e.catalog_changes
                            or any(t and t.job.model == name for t in [e.running, *e.pending])):
                        raise ValueError("请确认节点在线，模型已归档且没有任务或驻留实例。")

                def authorize():
                    with e.guard:
                        verify()
                        self.store.log(user, "model.purge", name)

                with e.guard:
                    verify()
                self.catalog.purge(name, args["confirm_name"], args["sha256"], authorize, self._progress)
                message = "已清理归档模型副本，保留标识、任务历史、共享环境及导入源文件。"
            else:
                name = args["name"]

                def update(check):
                    if kind == "import":
                        self.catalog.import_model(filename, name, args["display_name"], args["variant"],
                                                  args["runtime"], progress=self._progress, refresh=check)
                    else:
                        self.catalog.set_enabled(name, True, refresh=check)

                self._update_node(user, name, update)
                self.labels = labels(self.catalog.list_models())
                self.store.log(user, "model." + kind, name)
        except Exception as exc:
            state = "failed"
            message = "未能确认处理结果，请刷新并检查文件、显存与运行环境。"
            if type(exc) is ValueError:
                message = str(exc)
            if self.cancelled.is_set() and not self.publishing:
                state, message = "cancelled", "任务已取消。"
        finally:
            with self.lock:
                self.job.update(state=state, message=message)
                self.writing = False
