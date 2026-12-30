"""Same-origin API for the private LAN edition. One Engine per application."""
import ipaddress
import threading
from collections import OrderedDict, deque
from pathlib import Path
from time import monotonic
from urllib.parse import urlsplit
from uuid import UUID

from fastapi import FastAPI, HTTPException, Request, Response
from fastapi.exceptions import RequestValidationError
from fastapi.responses import FileResponse, JSONResponse
from fastapi.staticfiles import StaticFiles
from pydantic import BaseModel, ConfigDict

from .store import SESSION_SECONDS
from . import analytics
from .setup_lab import read_private
from .web import history as export_metrics


class StrictBody(BaseModel):
    model_config = ConfigDict(strict=True, extra="forbid")


class Login(StrictBody):
    user: str
    password: str


class Password(StrictBody):
    current_password: str
    new_password: str


class Account(Login):
    admin: bool = False


class Edit(StrictBody):
    daily_limit: int | None = None
    enabled: bool | None = None
    admin: bool | None = None
    password: str | None = None


class Prompt(StrictBody):
    model: str
    prompt: str


class ModelAction(StrictBody):
    model: str
    action: str


class Policy(StrictBody):
    policy: str


class SchedulerSettings(StrictBody):
    timeout_s: int
    max_wait: int
    reserve_mib: int
    budget_mib: int
    idle_s: int


class CatalogChange(StrictBody):
    confirm_name: str | None = None
    sha256: str | None = None
    action: str
    name: str
    display_name: str | None = None


class Registration(StrictBody):
    filename: str
    name: str
    display_name: str
    variant: str
    runtime: str


class Download(StrictBody):
    url: str
    filename: str
    sha256: str


def parse_origin(origin, network=None):
    if network is not None and origin != network.origin:
        raise ValueError("访问地址与网络配置不一致。")
    parts = urlsplit(origin)
    if (not parts.hostname or not parts.port or parts.username is not None or
            origin != f"{parts.scheme}://{parts.hostname}:{parts.port}" or
            not (parts.scheme == "https" or parts.scheme == "http" and
                 (parts.hostname == "127.0.0.1" or network is not None))):
        raise ValueError("请指定带端口的 HTTPS 来源，局域网 HTTP 请使用 --network。")
    return parts.netloc, parts.scheme == "https"


class Attempts:
    """Bound repeated login attempts even during loopback-only operation."""
    def __init__(self):
        self.recent = OrderedDict()
        self.lock = threading.Lock()

    def check(self, address):
        with self.lock:
            cutoff = monotonic() - 60
            entries = self.recent.setdefault(address, deque())
            self.recent.move_to_end(address)
            while len(self.recent) > 1024:
                self.recent.popitem(last=False)
            while entries and entries[0] < cutoff:
                entries.popleft()
            if len(entries) >= 12:
                raise HTTPException(429, "尝试次数过多，请稍后再试。")
            entries.append(monotonic())


def create_app(engine, store, origin, *, static_dir=None, network=None, resources=None):
    host, secure = parse_origin(origin, network)
    subnet = network.subnet if network is not None else None
    cookie = "__Host-lab" if secure else "lab_local_" + host.rsplit(":", 1)[-1]
    if network is not None and network.mode == "lan":
        cookie = "lab_lan_" + str(network.port)
    attempts = Attempts()
    app = FastAPI(docs_url=None, redoc_url=None, openapi_url=None, redirect_slashes=False)

    def error(code, detail):
        return JSONResponse({"detail": detail}, status_code=code)

    @app.exception_handler(RequestValidationError)
    async def invalid(request, exc):
        # The default response may echo a password or prompt in the input field.
        return error(422, "请求参数不完整或格式不正确。")

    @app.exception_handler(ValueError)
    async def rejected(request, exc):
        if type(exc) is ValueError:
            return error(400, str(exc))
        return error(400, "请检查请求内容。")

    @app.middleware("http")
    async def boundary(request, call_next):
        if subnet is not None:
            # Use the socket peer only. Uvicorn must run with proxy_headers=False.
            try:
                allowed = request.client and ipaddress.IPv4Address(request.client.host) in subnet
            except ValueError:
                allowed = False
            if not allowed:
                return error(403, "该设备不在允许的访问范围内。")
        h = request.headers
        if (h.getlist("host") != [host] or h.getlist("origin") not in ([], [origin])
                or h.get("sec-fetch-site") not in (None, "same-origin", "none")):
            return error(403, "访问来源不匹配，请使用管理员给出的完整网址。")
        if secure and h.get("x-forwarded-proto") != "https":
            return error(403, "请从 HTTPS 入口访问。")
        if request.method in ("POST", "PATCH"):
            if h.getlist("origin") != [origin] or h.getlist("x-lab-request") != ["1"]:
                return error(403, "缺少同源请求标识。")
            if h.get("content-type", "").split(";")[0].strip().lower() != "application/json":
                return error(415, "请求内容应为 JSON。")
            lengths = h.getlist("content-length")
            if ("transfer-encoding" in h or len(lengths) != 1 or not lengths[0].isdecimal()
                    or len(lengths[0]) > 5 or int(lengths[0]) > 16384):
                return error(413, "请求超过限制或长度无效。")
        elif request.method not in ("GET", "HEAD"):
            return error(405, "请求方法不受支持。")
        response = await call_next(request)
        response.headers.update({
            "Cache-Control": "no-store" if not request.url.path.startswith("/assets/") else "private, max-age=86400",
            "X-Content-Type-Options": "nosniff",
            "X-Frame-Options": "DENY",
            "Referrer-Policy": "no-referrer",
            "Content-Security-Policy": (
                "default-src 'self'; base-uri 'none'; frame-ancestors 'none'; form-action 'self'; "
                "script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; "
                "font-src 'self' data:; object-src 'none'; connect-src 'self'"
            ),
        })
        return response

    def current(request, admin=False, changing=False):
        account = store.session(request.cookies.get(cookie))
        if not account:
            raise HTTPException(401, "登录已失效，请重新登录。")
        if not changing and account["must_change"]:
            raise HTTPException(403, "请先修改临时密码。")
        if admin and not account["admin"]:
            raise HTTPException(403, "此操作仅限管理员。")
        return account["user"]

    def identity(account):
        if account:
            return {k: account[k] for k in ("user", "admin", "must_change")}
        return {"user": None, "admin": False, "must_change": False}

    def clear(response):
        response.delete_cookie(cookie, path="/", secure=secure, httponly=True, samesite="strict")
        return {"ok": True}

    @app.get("/api/session")
    def session(request: Request):
        return identity(store.session(request.cookies.get(cookie)))

    @app.post("/api/login")
    def login(request: Request, response: Response, body: Login):
        address = request.client.host if request.client else "local"
        if secure:
            try:
                address = str(ipaddress.ip_address(request.headers.get("x-real-ip", address)))
            except ValueError:
                address = "local"
        attempts.check(address)
        try:
            token = store.login(body.user, body.password)
        except ValueError:
            raise HTTPException(401, "账号或密码错误，或账号已停用。") from None
        store.logout(request.cookies.get(cookie))
        response.set_cookie(cookie, token, max_age=SESSION_SECONDS, httponly=True,
                            secure=secure, samesite="strict", path="/")
        return identity(store.session(token))

    @app.post("/api/logout")
    def logout(request: Request, response: Response):
        store.logout(request.cookies.get(cookie))
        return clear(response)

    @app.post("/api/password")
    def password(request: Request, response: Response, body: Password):
        user = current(request, changing=True)
        store.change_password(user, body.current_password, body.new_password)
        return clear(response)

    def page(user, limit, offset, live):
        rows = store.history(user, limit, offset)
        latest = {t["id"]: t for t in live}
        for item in rows["items"]:
            if item["id"] in latest:
                item.update(latest[item["id"]])
        return rows

    @app.get("/api/status")
    def status(request: Request):
        with engine.guard:
            user = current(request)
            data = engine.status(user)
            data["quota"] = store.quota(user)
            data["tasks"] = page(user, 20, 0, data["tasks"])["items"]
            if resources:
                index = resources.labels
                visible = {item["name"] for item in data["models"]}
                if not data["admin"]:
                    visible.update(item["model"] for item in data["tasks"])
                data["labels"] = {k: v for k, v in index.items() if data["admin"] or k in visible}
                for item in data["models"]:
                    item.update(index.get(item["name"], {}), enabled=True)
            data["stats"] = store.stats(user)
            data["policy_stats"] = store.policy_stats(user)
            return data

    @app.get("/api/history")
    def history(request: Request, limit: int = 20, offset: int = 0):
        with engine.guard:
            user = current(request)
            rows = page(user, limit, offset, engine.status(user)["tasks"])
            if resources:
                index = resources.labels
                rows["labels"] = {row["model"]: index[row["model"]] for row in rows["items"]
                                  if row["model"] in index}
            return rows

    @app.get("/api/history.csv")
    def export(request: Request):
        user = current(request)
        content = export_metrics(store.history(user, 1000, 0)["items"])
        return Response(content, media_type="text/csv", headers={
            "Content-Disposition": 'attachment; filename="my-recent-1000.csv"'})

    @app.post("/api/tasks")
    def submit(request: Request, body: Prompt):
        with engine.guard:
            user = current(request)
            task_id = engine.submit(user, body.model, body.prompt)
        return {"ok": True, "id": task_id}

    @app.post("/api/tasks/{task_id}/cancel")
    def cancel(request: Request, task_id: UUID):
        with engine.guard:
            engine.cancel(current(request), str(task_id))
        return {"ok": True}

    @app.post("/api/models")
    def model(request: Request, body: ModelAction):
        with engine.guard:
            actor = current(request, admin=True)
            if body.action not in ("prewarm", "unload"):
                raise HTTPException(400, "请指定预热或回收。")
            task_id = engine.submit(actor, body.model, "", kind=body.action)
        return {"ok": True, "id": task_id}

    @app.post("/api/policy")
    def policy(request: Request, body: Policy):
        with engine.guard:
            engine.set_policy(current(request, admin=True), body.policy)
        return {"ok": True}

    @app.get("/api/users")
    def users(request: Request):
        current(request, admin=True)
        return {"items": store.list_users(with_quota=True)}

    @app.get("/api/audit")
    def audit(request: Request, limit: int = 50):
        current(request, admin=True)
        return {"items": store.audit(limit)}

    @app.post("/api/users")
    def create(request: Request, body: Account):
        store.create_user(current(request, admin=True), body.user, body.password, body.admin)
        return {"ok": True}

    @app.patch("/api/users/{name}")
    def edit(request: Request, name: str, body: Edit):
        change = body.model_dump(exclude_unset=True)
        if len(change) != 1 or None in change.values():
            raise HTTPException(400, "每次仅可变更一个账号属性。")
        with engine.guard:
            actor = current(request, admin=True)
            if "daily_limit" in change:
                store.set_quota(actor, name, change["daily_limit"])
                return {"ok": True}
            store.update_user(actor, name, **change)
            if change.get("enabled") is False or "password" in change or "admin" in change:
                engine.restrict(name)
        return {"ok": True}

    def manager(request):
        actor = current(request, admin=True)
        if resources is None:
            raise HTTPException(409, "模拟节点不管理真实模型文件。")
        return actor

    @app.get("/api/admin/settings")
    def scheduler_settings(request: Request):
        current(request, admin=True)
        return engine.settings()

    @app.post("/api/admin/settings")
    def configure(request: Request, body: SchedulerSettings):
        return engine.configure(current(request, admin=True), body.model_dump())

    @app.get("/api/admin/trials")
    def trials(request: Request):
        current(request, admin=True)
        if resources is None:
            return {}
        try:
            report = read_private(resources.home / "trial-summary.json")
        except FileNotFoundError:
            return {}
        except (OSError, ValueError):
            raise ValueError("无法读取本机对照实验摘要。") from None
        if report.get("schema") != 1 or report.get("source") != "measurement":
            raise ValueError("对照实验摘要版本或数据来源无效。")
        return report

    @app.get("/api/admin/catalog")
    def catalog(request: Request):
        manager(request)
        return resources.snapshot()

    @app.post("/api/admin/catalog")
    def change(request: Request, body: CatalogChange):
        actor = manager(request)
        if body.action == "purge":
            resources.change(actor, body.action, body.name, body.display_name,
                             confirm_name=body.confirm_name, sha256=body.sha256)
        else:
            resources.change(actor, body.action, body.name, body.display_name)
        return {"ok": True}

    @app.post("/api/admin/import")
    def register(request: Request, body: Registration):
        resources.start(manager(request), "import", **body.model_dump())
        return {"ok": True}

    @app.post("/api/admin/download")
    def download(request: Request, body: Download):
        resources.start(manager(request), "download", **body.model_dump())
        return {"ok": True}

    @app.post("/api/admin/download/cancel")
    def cancel_download(request: Request):
        resources.cancel(manager(request))
        return {"ok": True}

    @app.get("/api/admin/tasks")
    def tasks(request: Request, limit: int = 20, offset: int = 0, state: str = "all", since: str | None = None):
        return analytics.tasks(store, current(request, admin=True), engine, limit, offset, state, since)

    @app.get("/api/admin/analytics")
    def analysis(request: Request, since: str | None = None):
        return analytics.summary(store, current(request, admin=True), since)

    @app.get("/api/admin/analytics.csv")
    def export_all(request: Request, since: str | None = None):
        content = analytics.export(store, current(request, admin=True), since)
        return Response(content, media_type="text/csv", headers={
            "Content-Disposition": 'attachment; filename="lab-metrics.csv"'})

    if static_dir:
        root = Path(static_dir)
        app.mount("/assets", StaticFiles(directory=root / "assets"), name="assets")

        @app.get("/")
        def index():
            return FileResponse(root / "index.html", media_type="text/html")

    return app
