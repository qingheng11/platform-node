"""Exercise the real loopback HTTP adapter with a deterministic in-memory engine."""
import csv
import http.client
import io
import json
import threading
import unittest
from unittest.mock import patch

if __package__:
    from . import web
else:
    import web


FIRST = "12345678-1234-1234-1234-123456789abc"
OTHER = "12345678-1234-1234-1234-123456789def"


class Engine:
    def __init__(self):
        self.calls = []
        self.tasks = [
            {"id": FIRST, "user": "student1", "model": "M1", "state": "succeeded",
             "answer": "private-answer", "prompt": "private-prompt", "reason": "private-reason",
             "warm": False, "wait_ms": 0, "load_ms": 1.5, "output_tokens": None},
            {"id": OTHER, "owner": "student2", "answer": "secret", "model": "M2"},
        ]

    def status(self, user):
        # Include an explicitly foreign task and bogus role to test defense in depth.
        return {"user": "someone", "admin": True, "tasks": self.tasks}

    def submit(self, user, model, prompt, kind="infer"):
        self.calls.append((user, kind, model, prompt))
        return {"internal": "do not disclose"}

    def cancel(self, user, task_id):
        self.calls.append((user, "cancel", task_id))

    def set_policy(self, user, policy):
        self.calls.append((user, "policy", policy))


class WebTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.server = web.make_server(Engine(), 0)
        cls.thread = threading.Thread(target=cls.server.serve_forever, args=(0.02,), daemon=True)
        cls.thread.start()

    @classmethod
    def tearDownClass(cls):
        cls.server.shutdown()
        cls.server.server_close()
        cls.thread.join(timeout=3)

    def setUp(self):
        self.engine = self.server.engine = Engine()
        self.host = f"127.0.0.1:{self.server.server_port}"

    def send(self, path, payload=None, cookie="", expected=200, **headers):
        conn = http.client.HTTPConnection("127.0.0.1", self.server.server_port, timeout=3)
        try:
            options = {"Content-Type": "application/json", "Cookie": cookie,
                       "Origin": f"http://{self.host}", **headers}
            body = payload if isinstance(payload, bytes) else json.dumps(payload).encode()
            method = "GET" if payload is None else "POST"
            conn.request(method, path, None if payload is None else body, options)
            reply = conn.getresponse()
            raw = reply.read()
            self.assertEqual(reply.status, expected, path)
            self.assertEqual(reply.headers["Cache-Control"], "no-store")
            self.assertNotIn("Access-Control-Allow-Origin", reply.headers)
            if reply.headers.get_content_type() != "application/json":
                return raw, reply.headers
            data = json.loads(raw)
            if expected >= 400:
                self.assertEqual(set(data), {"error"})
            return data, reply.headers
        finally:
            conn.close()

    def login(self, user):
        data, headers = self.send("/api/login", {"user": user, "password": self.server.passwords[user]})
        self.assertEqual(data, {"user": user, "admin": user == "admin"})
        cookie = headers["Set-Cookie"]
        self.assertIn("HttpOnly", cookie)
        self.assertIn("SameSite=Strict", cookie)
        return cookie.split(";")[0]

    def test_local_page_and_origins(self):
        self.assertEqual(self.server.server_address[0], "127.0.0.1")
        page, headers = self.send("/")
        self.assertIn(b"<script>", page)
        self.assertIn("script-src 'sha256-", headers["Content-Security-Policy"])
        self.assertIn("frame-ancestors 'none'", headers["Content-Security-Policy"])
        self.assertIn("connect-src 'self'", headers["Content-Security-Policy"])
        self.assertEqual(headers["Referrer-Policy"], "no-referrer")
        self.send("/", expected=403, Host="foreign.invalid")
        self.send("/api/session", expected=403, Origin="null")
        self.send("/api/status", expected=403, **{"Sec-Fetch-Site": "cross-site"})
        self.send("/api/login", {}, expected=403, Origin="https://foreign.invalid")
        self.send("/api/history.csv", expected=401)
        self.send("/api/tasks", {}, expected=401)

    def test_session_rotation_logout_and_expiry(self):
        self.assertEqual(set(self.server.passwords), {"student1", "student2", "admin"})
        self.assertEqual(len(set(self.server.passwords.values())), 3)
        self.assertEqual(self.send("/api/session")[0], {"user": None, "admin": False})
        self.send("/api/login", {"user": "admin", "password": "incorrect"}, expected=401)
        a, b = self.login("student1"), self.login("student2")
        fresh = self.login("student1")
        self.send("/api/status", cookie=a, expected=401)
        self.assertEqual(self.send("/api/session", cookie=fresh)[0]["user"], "student1")
        data, headers = self.send("/api/logout", {}, fresh)
        self.assertEqual(data, {"user": None, "admin": False})
        self.assertIn("Max-Age=0", headers["Set-Cookie"])
        self.send("/api/status", cookie=fresh, expected=401)
        self.assertEqual(self.send("/api/session", cookie=b)[0]["user"], "student2")
        with patch.object(web.time, "monotonic", return_value=float("inf")):
            self.send("/api/status", cookie=b, expected=401)

    def test_task_ownership_and_input_boundaries(self):
        a = self.login("student1")
        data, _ = self.send("/api/status", cookie=a)
        self.assertEqual((data["user"], data["admin"]), ("student1", False))
        self.assertEqual([task["id"] for task in data["tasks"]], [FIRST])
        self.send(f"/api/tasks/{OTHER}/cancel", {}, a, 404)
        self.send(f"/api/tasks/{FIRST.upper()}/cancel", {}, a, 404)
        self.send(f"/api/tasks/{FIRST}/cancel", {"user": "admin"}, a, 400)
        for prompt in (None, " ", "字" * 683, ["test"], "a\0b", "\ud800"):
            self.send("/api/tasks", {"model": "M1", "prompt": prompt}, a, 400)
        self.send("/api/tasks", {"model": "../x", "prompt": "test"}, a, 400)
        self.send("/api/tasks", {"model": "M1", "prompt": "test", "kind": "unload"}, a, 400)
        self.send("/api/tasks", b"{}", a, 415, **{"Content-Type": "text/plain"})
        for bad in (b"[]", b"{", b"\xff"):
            self.send("/api/tasks", bad, a, 400)
        self.send("/api/tasks", b"x" * (web.MAX_BODY + 1), a, 413)
        self.assertFalse(self.engine.calls)
        prompt = "字" * 682 + "ab"
        data, _ = self.send("/api/tasks", {"model": "M1", "prompt": prompt}, a)
        self.assertEqual(data, {"ok": True})
        self.send(f"/api/tasks/{FIRST}/cancel", {}, a)
        self.assertEqual(self.engine.calls, [("student1", "infer", "M1", prompt),
                                             ("student1", "cancel", FIRST)])

    def test_admin_only_and_sanitized_errors(self):
        student, admin = self.login("student2"), self.login("admin")
        self.send("/api/policy", {"policy": "cost"}, student, 403)
        self.send("/api/models", {"model": "M1", "action": "prewarm"}, student, 403)
        self.send("/api/policy", {"policy": "other"}, admin, 400)
        self.send("/api/models", {"model": "M1", "action": "infer"}, admin, 400)
        self.assertFalse(self.engine.calls)
        self.send("/api/tasks", {"model": "M1", "prompt": "test"}, admin)
        self.send("/api/policy", {"policy": "cost"}, admin)
        for action in ("prewarm", "unload"):
            self.send("/api/models", {"model": "M1", "action": action}, admin)
        self.assertEqual(self.engine.calls, [
            ("admin", "infer", "M1", "test"), ("admin", "policy", "cost"),
            ("admin", "prewarm", "M1", ""), ("admin", "unload", "M1", "")])
        with patch.object(self.engine, "status", side_effect=ValueError("暂时无可用实例")):
            data, _ = self.send("/api/status", cookie=admin, expected=409)
            self.assertEqual(data, {"error": "暂时无可用实例"})
        with patch.object(self.engine, "status", side_effect=RuntimeError("sensitive details")):
            data, _ = self.send("/api/status", cookie=admin, expected=500)
            self.assertNotIn("sensitive", data["error"])
        with patch.object(self.engine, "status", side_effect=TimeoutError("sensitive details")):
            data, _ = self.send("/api/status", cookie=admin, expected=504)
            self.assertNotIn("sensitive", data["error"])

    def test_private_csv(self):
        a = self.login("student1")
        self.engine.tasks.append({"id": "older", "model": "\n =1+1", "state": "@fn",
                                  "policy": "-cmd", "kind": "+value", "extra": "secret"})
        raw, headers = self.send("/api/history.csv", cookie=a)
        self.assertIn("attachment", headers["Content-Disposition"])
        self.assertEqual(headers.get_content_type(), "text/csv")
        text = raw.decode("utf-8-sig")
        for key in ("prompt", "answer", "reason", "private", "secret", OTHER):
            self.assertNotIn(key, text)
        first, last = list(csv.DictReader(io.StringIO(text)))
        self.assertEqual(first["id"], FIRST)
        self.assertEqual(first["wait_ms"], "0")
        self.assertEqual(first["load_ms"], "1.5")
        self.assertEqual(first["output_tokens"], "")
        self.assertEqual(last["id"], "older")
        for key in ("model", "policy", "state", "kind"):
            self.assertTrue(last[key].startswith("'"))


if __name__ == "__main__":
    unittest.main()
