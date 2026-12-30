"""单机实验台的本地 HTTP 接口。只监听回环地址，不启动推理服务。"""
import base64
import csv
import hashlib
import io
import json
import re
import secrets
import threading
import time
from http.cookies import CookieError, SimpleCookie
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path


PAGE = Path(__file__).with_name("index.html")
MAX_BODY = 16384
SESSION_SECONDS = 3600
MODEL = re.compile(r"[A-Za-z0-9][A-Za-z0-9_.-]{0,47}")
CANCEL = re.compile(r"/api/tasks/([a-f0-9]{8}(?:-[a-f0-9]{4}){3}-[a-f0-9]{12})/cancel")
COLUMNS = ("id", "model", "kind", "state", "policy", "warm", "wait_ms", "load_ms",
           "generation_ms", "total_ms", "input_tokens", "output_tokens")


class RequestError(Exception):
    def __init__(self, status, message):
        super().__init__(message)
        self.status = status


def csv_cell(value):
    if value is None or not isinstance(value, (int, float, str)):
        return ""
    if not isinstance(value, str):
        return value
    text = "".join(char for char in value if char.isprintable()).strip()
    # Quoting CSV fields alone does not prevent formula evaluation in Excel.
    return "'" + text if text.startswith(tuple("=+-@＝＋－＠")) else text


def history(tasks):
    output = io.StringIO(newline="")
    rows = csv.writer(output, quoting=csv.QUOTE_ALL)
    rows.writerow(COLUMNS)
    for task in tasks:
        rows.writerow(csv_cell(task.get(key)) for key in COLUMNS)
    return output.getvalue().encode("utf-8-sig")


def identity(user):
    return {"user": user, "admin": user == "admin"}


class LocalServer(ThreadingHTTPServer):
    def __init__(self, engine, port):
        self.engine = engine
        self.passwords = {name: secrets.token_urlsafe(18) for name in ("student1", "student2", "admin")}
        self.sessions = {}
        self.guard = threading.Lock()
        super().__init__(("127.0.0.1", port), Handler)
        self.cookie = f"thesis_session_{self.server_port}"

    def current(self, token, logout=False):
        with self.guard:
            user, expiry = self.sessions.get(token, (None, 0))
            if logout or expiry <= time.monotonic():
                self.sessions.pop(token, None)
                return None
            return user

    def login(self, user, password, old):
        if (not isinstance(user, str) or user not in self.passwords
                or not isinstance(password, str) or len(password) > 128
                or not secrets.compare_digest(password.encode(), self.passwords[user].encode())):
            raise RequestError(401, "账号或口令错误。")
        token = secrets.token_urlsafe(32)
        with self.guard:
            now = time.monotonic()
            for key, (owner, expiry) in list(self.sessions.items()):
                if key == old or owner == user or expiry <= now:
                    del self.sessions[key]
            self.sessions[token] = (user, now + SESSION_SECONDS)
        return token

    def snapshot(self, user):
        # The engine returns this user's history, newest first. Filter again
        # if a future engine also sends explicit ownership fields.
        data = dict(self.engine.status(user))
        data["tasks"] = [task for task in data["tasks"]
                         if task.get("user", user) == user and task.get("owner", user) == user]
        data.update(identity(user))
        return data


def fields(body, *names):
    if set(body) != set(names):
        raise RequestError(400, "请检查请求字段。")


def model_name(body):
    model = body.get("model")
    if not isinstance(model, str) or not MODEL.fullmatch(model):
        raise RequestError(400, "请选择有效的模型。")
    return model


class Handler(BaseHTTPRequestHandler):
    timeout = 10

    def log_message(self, *args):
        pass  # Keep private request paths and account details out of recordings.

    def respond(self, status, data, mime="application/json", token=None):
        scripts = "'none'"
        if mime == "application/json":
            data = json.dumps(data, ensure_ascii=False, allow_nan=False).encode()
        elif mime == "text/html":
            # Permit only scripts already present in the trusted static page.
            hashes = [base64.b64encode(hashlib.sha256(code).digest()).decode()
                      for code in re.findall(b"<script>(.*?)</script>", data, re.S)]
            scripts = " ".join(f"'sha256-{digest}'" for digest in hashes) or "'none'"
        self.send_response(status)
        self.send_header("Content-Type", mime + "; charset=utf-8")
        self.send_header("Content-Length", str(len(data)))
        self.send_header("Cache-Control", "no-store")
        self.send_header("X-Content-Type-Options", "nosniff")
        self.send_header("Referrer-Policy", "no-referrer")
        self.send_header("Cross-Origin-Resource-Policy", "same-origin")
        self.send_header("Cross-Origin-Opener-Policy", "same-origin")
        self.send_header("Content-Security-Policy",
                         f"default-src 'none'; script-src {scripts}; style-src 'unsafe-inline'; "
                         "connect-src 'self'; img-src 'self' data:; base-uri 'none'; "
                         "form-action 'none'; frame-ancestors 'none'")
        if mime == "text/csv":
            self.send_header("Content-Disposition", 'attachment; filename="my-history.csv"')
        if token is not None:
            age = SESSION_SECONDS if token else 0
            self.send_header("Set-Cookie", f"{self.server.cookie}={token}; HttpOnly; "
                             f"SameSite=Strict; Path=/api; Max-Age={age}")
        self.end_headers()
        self.wfile.write(data)

    def check_origin(self):
        port = self.server.server_port
        host = self.headers.get("Host")
        origins = self.headers.get_all("Origin", [])
        if (len(self.headers.get_all("Host", [])) != 1
                or host not in (f"127.0.0.1:{port}", f"localhost:{port}")
                or (origins and origins != [f"http://{host}"])
                or self.headers.get("Sec-Fetch-Site") not in (None, "same-origin", "none")):
            raise RequestError(403, "仅允许本机同源访问。")

    def body(self):
        if self.headers.get_content_type() != "application/json":
            raise RequestError(415, "请使用 JSON 格式提交。")
        lengths = self.headers.get_all("Content-Length", [])
        if ("Transfer-Encoding" in self.headers or len(lengths) != 1
                or not re.fullmatch(r"[0-9]{1,10}", lengths[0])):
            raise RequestError(400, "请求长度无效。")
        size = int(lengths[0])
        if size > MAX_BODY:
            raise RequestError(413, "请求内容过长。")
        try:
            raw = self.rfile.read(size)
            data = json.loads(raw.decode("utf-8"))
            if not isinstance(data, dict) or len(raw) != size:
                raise ValueError
            return data
        except (ValueError, RecursionError):
            raise RequestError(400, "请求应为有效的 JSON 对象。") from None

    def mutate(self, user, body):
        engine = self.server.engine
        cancel = CANCEL.fullmatch(self.path)
        if self.path == "/api/tasks":
            fields(body, "model", "prompt")
            prompt = body["prompt"]
            if (not isinstance(prompt, str) or not prompt.strip() or "\0" in prompt
                    or len(prompt.encode()) > 2048):
                raise RequestError(400, "请输入问题，最多 2048 个 UTF-8 字节。")
            engine.submit(user, model_name(body), prompt)
        elif cancel:
            fields(body)
            if not any(t["id"] == cancel[1] for t in self.server.snapshot(user)["tasks"]):
                raise RequestError(404, "未找到该任务。")
            engine.cancel(user, cancel[1])
        elif self.path in ("/api/models", "/api/policy"):
            if user != "admin":
                raise RequestError(403, "此操作仅限管理员。")
            if self.path == "/api/models":
                fields(body, "model", "action")
                if body["action"] not in ("prewarm", "unload"):
                    raise RequestError(400, "请选择预热或回收。")
                engine.submit(user, model_name(body), "", kind=body["action"])
            else:
                fields(body, "policy")
                if body["policy"] not in ("fifo", "warm", "cost"):
                    raise RequestError(400, "请选择有效的调度策略。")
                engine.set_policy(user, body["policy"])
        else:
            raise RequestError(404, "未找到接口。")
        return self.respond(200, {"ok": True})

    def dispatch(self):
        self.check_origin()
        post = self.command == "POST"
        if not post and self.path == "/":
            return self.respond(200, PAGE.read_text(encoding="utf-8").encode(), "text/html")
        cookies = SimpleCookie(self.headers.get("Cookie", ""))
        key = self.server.cookie
        token = cookies[key].value if key in cookies else ""
        body = self.body() if post else {}
        if post and self.path == "/api/login":
            fields(body, "user", "password")
            new = self.server.login(body["user"], body["password"], token)
            return self.respond(200, identity(body["user"]), token=new)
        if post and self.path == "/api/logout":
            fields(body)
            self.server.current(token, logout=True)
            return self.respond(200, identity(None), token="")
        user = self.server.current(token)
        if not post and self.path == "/api/session":
            return self.respond(200, identity(user))
        if not user:
            raise RequestError(401, "请先登录实验账号。")
        if post:
            return self.mutate(user, body)
        if self.path == "/api/status":
            return self.respond(200, self.server.snapshot(user))
        if self.path == "/api/history.csv":
            return self.respond(200, history(self.server.snapshot(user)["tasks"]), "text/csv")
        raise RequestError(404, "未找到页面。")

    def do_GET(self):
        try:
            self.dispatch()
        except RequestError as exc:
            self.respond(exc.status, {"error": str(exc)})
        except (CookieError, UnicodeError, RecursionError):
            self.respond(400, {"error": "请求格式无效。"})
        except ValueError as exc:
            # Engine validation errors are user-facing, sanitized messages.
            self.respond(409, {"error": str(exc)})
        except (BrokenPipeError, ConnectionResetError):
            return
        except TimeoutError:
            self.respond(504, {"error": "请求超时，请刷新后核对任务状态。"})
        except Exception:
            self.respond(500, {"error": "实验服务暂时不可用，请检查本机服务状态。"})

    do_POST = do_GET


def make_server(engine, port):
    return LocalServer(engine, port)
