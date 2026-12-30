"""End-to-end API checks using ASGI in memory, a temporary SQLite DB and DemoNode.

No socket, external account, model or GPU is used. The standalone CLI can run
its own tests without installing the optional web dependencies.
"""
import asyncio
import csv
from importlib.util import find_spec
import io
from pathlib import Path
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch
from uuid import UUID


HAS_API = all(find_spec(module) is not None for module in ("fastapi", "httpx"))
if HAS_API:
    import httpx
    from thesis.network import HttpNetwork

    if __package__:
        from .demo_engine import DemoNode
        from .engine import Engine
        from .platform_api import create_app
        from .store import Store
    else:
        # unittest discover -s thesis, launched from the repository root.
        from thesis.demo_engine import DemoNode
        from thesis.engine import Engine
        from thesis.platform_api import create_app
        from thesis.store import Store


ORIGIN = "http://127.0.0.1:18766"
WRITE = {"Origin": ORIGIN, "X-Lab-Request": "1", "Content-Type": "application/json"}
ADMIN, MEMBER = "lab-admin", "student_1"
INITIAL, TEMP, PRIVATE = "example-admin-1", "example-temp-2", "example-final-3"


@unittest.skipUnless(HAS_API, "Web integration tests require FastAPI and httpx")
class PlatformTest(unittest.IsolatedAsyncioTestCase):
    def setUp(self):
        temp = TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.path = Path(temp.name) / "private" / "accounts.db"
        self.start(first=True)

    def start(self, first=False):
        self.db = Store(self.path)
        self.addCleanup(self.db.close)
        if first:
            self.db.bootstrap(ADMIN, INITIAL)
        self.node = DemoNode()
        self.model = self.node.models[0]
        self.node._load_ms = dict.fromkeys(self.node.models, 1)
        self.node._service_s = 0
        self.engine = Engine(self.node, store=self.db)
        self.addCleanup(self.engine.close)
        self.app = create_app(self.engine, self.db, ORIGIN)
        self.admin = self.client()
        self.member = self.client()

    def client(self):
        transport = httpx.ASGITransport(app=self.app)
        client = httpx.AsyncClient(transport=transport, base_url=ORIGIN, trust_env=False)
        self.addAsyncCleanup(client.aclose)
        return client

    async def request(self, client, path, body=None, *, method=None, denied=False):
        method = method or ("GET" if body is None else "POST")
        opts = {} if body is None else {"json": body, "headers": WRITE}
        response = await client.request(method, "/api/" + path, **opts)
        if denied:
            self.assertTrue(400 <= response.status_code < 500, (method, path, response.status_code))
            for password in (INITIAL, TEMP, PRIVATE):
                self.assertNotIn(password, response.text)
            return response
        self.assertTrue(response.is_success, (method, path, response.status_code))
        return response.json()

    async def login(self, client, user=ADMIN, password=INITIAL, *, must_change=False, admin=True):
        session = await self.request(client, "login", {"user": user, "password": password})
        self.assertEqual(session["user"], user)
        self.assertIs(session["admin"], admin)
        self.assertIs(session["must_change"], must_change)
        self.assertEqual(await self.request(client, "session"), session)

    async def provision(self):
        await self.login(self.admin)
        await self.request(self.admin, "users", {"user": MEMBER, "password": TEMP, "admin": False})
        await self.login(self.member, MEMBER, TEMP, must_change=True, admin=False)

    async def activate(self):
        await self.provision()
        await self.request(self.member, "password", {"current_password": TEMP, "new_password": PRIVATE})
        self.assertIsNone((await self.request(self.member, "session"))["user"])
        await self.login(self.member, MEMBER, PRIVATE, admin=False)

    async def finished(self, client, task_id=None, kind="infer", state="succeeded"):
        deadline = asyncio.get_running_loop().time() + 4
        while True:
            data = await self.request(client, "status")
            for row in data["tasks"]:
                if row["kind"] == kind and (task_id is None or row["id"] == task_id):
                    if row["state"] not in ("queued", "running", "cancelling"):
                        self.assertEqual(row["state"], state)
                        return row
            if asyncio.get_running_loop().time() > deadline:
                self.fail(f"offline task did not reach {state}")
            await asyncio.sleep(0.01)

    async def test_request_boundaries_and_anonymous_access(self):
        c = self.member
        session = await self.request(c, "session")
        self.assertIsNone(session["user"])
        self.assertFalse(session["admin"])
        for path in ("status", "users", "history", "history.csv", "audit"):
            await self.request(c, path, denied=True)
        await self.request(c, "tasks", {"model": self.model, "prompt": "no session"}, denied=True)
        await self.login(self.admin)
        for key, value in (("Origin", None), ("Origin", "https://invalid.example"),
                           ("X-Lab-Request", None), ("X-Lab-Request", "wrong"),
                           ("Content-Type", "text/plain")):
            headers = dict(WRITE)
            if value is None:
                del headers[key]
            else:
                headers[key] = value
            response = await self.admin.post("/api/policy", headers=headers, json={"policy": "warm"})
            self.assertTrue(400 <= response.status_code < 500, key)
        for body in (b'{"policy":"warm"}' + b" " * 16384, b"[]", b"{", b"\xff"):
            response = await self.admin.post("/api/policy", headers=WRITE, content=body)
            self.assertTrue(400 <= response.status_code < 500)
        self.assertEqual(self.db.policy(), "cost")
        for prompt in (" ", "字" * 683, "bad\0text"):
            await self.request(self.admin, "tasks", {"model": self.model, "prompt": prompt}, denied=True)
        self.assertEqual(self.db.history(ADMIN)["total"], 0)
        await self.request(self.admin, "logout", {})
        await self.request(self.admin, "status", denied=True)

    async def test_http_matches_only_explicit_network_and_real_socket_peer(self):
        network = HttpNetwork("lan", "192.168.10.50", 8080, "192.168.10.0/24")
        with self.assertRaises(ValueError):
            create_app(self.engine, self.db, network.origin)
        with self.assertRaises(ValueError):
            create_app(self.engine, self.db, ORIGIN, network=network)
        app = create_app(self.engine, self.db, network.origin, network=network)
        for remote in ("192.168.9.2", "10.2.1.1", "::1"):
            t = httpx.ASGITransport(app=app, client=(remote, 5000))
            async with httpx.AsyncClient(transport=t, base_url=network.origin) as c:
                res = await c.get("/api/session", headers={"X-Real-IP":network.host, "X-Forwarded-For":network.host})
                self.assertEqual(res.status_code, 403)
        transport = httpx.ASGITransport(app=app, client=("192.168.10.15", 5000))
        async with httpx.AsyncClient(transport=transport, base_url=network.origin) as c:
            payload = {"user": ADMIN, "password": INITIAL}
            self.assertEqual((await c.post("/api/login", json=payload, headers=WRITE)).status_code, 403)
            headers = dict(WRITE, Origin=network.origin)
            login = await c.post("/api/login", headers=headers, json=payload)
            self.assertEqual(login.status_code, 200)
            cookie = login.headers["set-cookie"].lower()
            self.assertNotIn("secure", cookie)
            for attr in ("lab_lan_8080=", "httponly", "samesite=strict"):
                self.assertIn(attr, cookie)
            status = (await c.get("/api/status")).json()
            self.assertIsNone(status["queue_info"])
            self.assertEqual([r["policy"] for r in status["policy_stats"]], ["fifo", "warm", "cost"])
            self.assertEqual((await c.post("/api/logout", headers=headers, json={})).status_code, 200)
            self.assertEqual((await c.get("/api/status")).status_code, 401)

    async def test_https_proxy_origin_and_cookie(self):
        origin = "https://lab.invalid:18443"
        app = create_app(self.engine, self.db, origin)
        headers = dict(WRITE, Origin=origin)
        async with httpx.AsyncClient(transport=httpx.ASGITransport(app=app),
                                     base_url=origin, trust_env=False) as client:
            self.assertEqual((await client.get("/api/session")).status_code, 403)
            headers["X-Forwarded-Proto"] = "https"
            response = await client.post("/api/login", headers=headers,
                                         json={"user": ADMIN, "password": INITIAL})
            self.assertEqual(response.status_code, 200)
            cookie = response.headers["set-cookie"].lower()
            for attribute in ("secure", "httponly", "samesite=strict", "path=/"):
                self.assertIn(attribute, cookie)
            self.assertNotIn("domain=", cookie)
            self.assertEqual(response.headers["cache-control"], "no-store")
            for invalid in ({"Host": "foreign.invalid"}, {"Sec-Fetch-Site": "cross-site"},
                            {"Origin": ORIGIN}, {"X-Forwarded-Proto": "http"}):
                blocked = await client.get("/api/status", headers={**headers, **invalid})
                self.assertEqual(blocked.status_code, 403)
                self.assertNotIn("access-control-allow-origin", blocked.headers)
            self.assertEqual((await client.get("/api/status", headers=headers)).status_code, 200)

    async def test_login_rate_limit_before_password_work(self):
        # Isolate the HTTP throttling check from scrypt cost. All other tests
        # use real password hashes, session lookups and revocation.
        with patch.object(self.db, "login", side_effect=ValueError("private")) as login:
            for i in range(13):
                response = await self.member.post("/api/login", headers=WRITE,
                                                  json={"user": MEMBER, "password": TEMP})
                self.assertEqual(response.status_code, 401 if i < 12 else 429)
                self.assertNotIn(TEMP, response.text)
                self.assertNotIn("private", response.text)
            self.assertEqual(login.call_count, 12)

    async def test_temporary_password_access_and_role_boundaries(self):
        await self.provision()
        for path in ("status", "history", "history.csv", "users", "audit"):
            await self.request(self.member, path, denied=True)
        await self.request(self.member, "tasks", {"model": self.model, "prompt": "blocked"}, denied=True)
        await self.request(self.member, "password", {"current_password": INITIAL, "new_password": PRIVATE},
                           denied=True)
        await self.request(self.member, "password", {"current_password": TEMP, "new_password": PRIVATE})
        await self.request(self.member, "status", denied=True)
        await self.request(self.member, "login", {"user": MEMBER, "password": TEMP}, denied=True)
        await self.login(self.member, MEMBER, PRIVATE, admin=False)
        for path, body in (("users", None), ("audit", None), ("policy", {"policy": "fifo"}),
                           ("models", {"model": self.model, "action": "prewarm"}),
                           ("users", {"user": "extra", "password": TEMP, "admin": True})):
            await self.request(self.member, path, body, denied=True)
        await self.request(self.member, "users/" + ADMIN, {"enabled": False}, method="PATCH", denied=True)
        self.assertEqual(self.db.policy(), "cost")
        self.assertFalse(self.node.snapshot()[1])
        users = (await self.request(self.admin, "users"))["items"]
        self.assertEqual({row["user"] for row in users}, {ADMIN, MEMBER})
        for row in users:
            self.assertEqual(set(row), {"user", "admin", "enabled", "must_change", "created_at",
                                        "daily_limit", "used"})

    async def test_settings_and_budget_events_persist_without_exposing_prompts(self):
        await self.activate()
        read = "admin/settings"
        original = await self.request(self.admin, read)
        await self.request(self.member, read, denied=True)
        await self.request(self.member, read, original, denied=True)
        await self.request(self.member, "admin/trials", denied=True)
        self.assertEqual(await self.request(self.admin, "admin/trials"), {})
        for invalid in ({"budget_mib": -2}, {"budget_mib": 8000}, {"timeout_s": 30},
                        {"max_wait": True}, {"idle_s": 605}, {"reserve_mib": 8192}):
            await self.request(self.admin, read, dict(original, **invalid), denied=True)
        self.assertEqual(await self.request(self.admin, read), original)
        settings = dict(original, budget_mib=4400, timeout_s=140, max_wait=11, idle_s=60)
        self.assertEqual(await self.request(self.admin, read, settings), settings)
        await self.request(self.member, "tasks", {"model": self.node.models[2], "prompt": "x"}, denied=True)
        for m in self.node.models[:2]:
            task = await self.request(self.member, "tasks", {"model": m, "prompt": "private-prompt"})
            last = await self.finished(self.member, task["id"])
        events = last["events"]
        self.assertEqual([x["stage"] for x in events],
                         ["queued", "dispatch", "evict", "execute", "result", "finish"])
        self.assertEqual(events, sorted(events, key=lambda e: e["at_ms"]))
        self.assertEqual((await self.request(self.member, "status"))["gpu"]["charged_mib"], 4200)
        await self.request(self.admin, read, dict(settings, budget_mib=3000), denied=True)
        self.engine.close()
        self.db.close()
        self.start()
        await self.login(self.admin)
        self.assertEqual(await self.request(self.admin, read), settings)
        result = await self.request(self.admin, "admin/tasks")
        self.assertNotIn("private-prompt", str(result))
        self.assertEqual(result["items"][0]["events"], events)
        self.assertEqual((await self.request(self.admin, "history"))["total"], 0)

    async def test_quota_counts_inference_submissions_once_and_keeps_session(self):
        await self.activate()
        path = "users/" + MEMBER
        for client, target, value in [(self.admin, path, -1), (self.admin, path, True),
                                      (self.member, path, 1), (self.admin, "users/"+ADMIN, 2)]:
            await self.request(client, target, {"daily_limit": value}, method="PATCH", denied=True)
        await self.request(self.admin, path, {"daily_limit": 1}, method="PATCH")
        prompt = {"model": self.model, "prompt": "x"}
        task = await self.request(self.member, "tasks", prompt)
        await self.finished(self.member, task["id"])
        self.assertEqual((await self.request(self.member, "status"))["quota"], dict(daily_limit=1, used=1))
        await self.request(self.member, "tasks", prompt, denied=True)
        self.assertEqual(self.db.history(MEMBER)["total"], 1)
        await self.request(self.admin, path, {"daily_limit": 0}, method="PATCH")
        await self.request(self.member, "tasks", prompt)
        self.assertEqual((await self.request(self.member, "status"))["quota"], dict(daily_limit=0, used=2))
        self.assertEqual(self.db.quota(ADMIN)["used"], 0)

    async def test_account_changes_revoke_sessions_and_preserve_admin(self):
        await self.activate()
        path = "users/" + MEMBER
        for change in ({"enabled": False}, {"admin": False}, {"password": TEMP}):
            await self.request(self.admin, "users/" + ADMIN, change, method="PATCH", denied=True)
        await self.request(self.admin, path, {"enabled": False, "admin": True}, method="PATCH", denied=True)
        self.assertEqual(self.db.role(MEMBER), "member")
        await self.request(self.admin, path, {"admin": True}, method="PATCH")
        await self.request(self.member, "status", denied=True)
        await self.login(self.member, MEMBER, PRIVATE, admin=True)
        await self.request(self.member, "users")
        await self.request(self.admin, path, {"admin": False}, method="PATCH")
        await self.request(self.member, "users", denied=True)
        await self.login(self.member, MEMBER, PRIVATE, admin=False)
        await self.request(self.admin, path, {"enabled": False}, method="PATCH")
        await self.request(self.member, "status", denied=True)
        await self.request(self.member, "login", {"user": MEMBER, "password": PRIVATE}, denied=True)
        await self.request(self.admin, path, {"enabled": True}, method="PATCH")
        await self.login(self.member, MEMBER, PRIVATE, admin=False)
        await self.request(self.admin, path, {"password": TEMP}, method="PATCH")
        await self.request(self.member, "status", denied=True)
        await self.login(self.member, MEMBER, TEMP, admin=False, must_change=True)
        entries = (await self.request(self.admin, "audit?limit=50"))["items"]
        self.assertTrue({"user.create", "user.disable", "user.enable", "user.promote",
                         "user.demote", "user.reset_password"} <= {row["action"] for row in entries})
        for password in (INITIAL, TEMP, PRIVATE):
            self.assertNotIn(password, str(entries))

    async def test_task_isolation_cancellation_and_metrics_export(self):
        await self.activate()
        self.node._service_s = 4
        question = "仅本人可见的练习内容"
        request = {"model": self.model, "prompt": question}
        result = await self.request(self.member, "tasks", request)
        self.assertTrue(result["ok"])
        task_id = result["id"]
        self.assertEqual(str(UUID(task_id)), task_id)
        cancel_path = f"tasks/{task_id}/cancel"
        await self.request(self.admin, cancel_path, {}, denied=True)
        await self.request(self.member, "tasks", request, denied=True)
        for path in ("status", "history", "audit?limit=50"):
            data = await self.request(self.admin, path)
            self.assertNotIn(question, str(data))
            self.assertNotIn(task_id, str(data))
        self.assertNotIn(task_id, (await self.admin.get("/api/history.csv")).text)
        await self.request(self.admin, "policy", {"policy": "fifo"}, denied=True)
        await self.request(self.member, cancel_path, {})
        await self.finished(self.member, task_id, state="cancelled")
        self.node._service_s = 0
        result = await self.request(self.member, "tasks", request)
        row = await self.finished(self.member, result["id"])
        self.assertEqual(row["prompt"], question)
        self.assertIn("模拟", row["answer"])
        self.assertTrue(row["created_at"])
        stats = (await self.request(self.member, "status"))["stats"]
        self.assertEqual((stats["completed"], stats["cancelled"]), (1, 1))
        data = await self.request(self.member, "history?limit=1&offset=1")
        self.assertEqual(data["total"], 2)
        self.assertEqual([item["id"] for item in data["items"]], [task_id])
        response = await self.member.get("/api/history.csv")
        self.assertTrue(response.is_success)
        text = response.content.decode("utf-8-sig")
        self.assertNotIn(question, text)
        self.assertNotIn(row["answer"], text)
        exported = list(csv.reader(io.StringIO(text)))
        self.assertEqual(len(exported), 3)
        self.assertIn(result["id"], exported[1])
        self.assertIn(task_id, exported[2])

    async def test_management_and_user_history_survive_reopening_database(self):
        await self.login(self.admin)
        await self.request(self.admin, "policy", {"policy": "warm"})
        await self.request(self.admin, "models", {"model": self.model, "action": "prewarm"})
        await self.finished(self.admin, kind="prewarm")
        body = {"model": self.model, "prompt": "持久化练习"}
        submitted = await self.request(self.admin, "tasks", body)
        row = await self.finished(self.admin, submitted["id"])
        self.assertIs(row["warm"], True)
        await self.request(self.admin, "models", {"model": self.model, "action": "unload"})
        await self.finished(self.admin, kind="unload")
        self.assertFalse(self.node.snapshot()[1])
        await self.request(self.admin, "logout", {})
        self.engine.close()
        self.db.close()
        self.start()
        await self.login(self.admin)
        status = await self.request(self.admin, "status")
        self.assertEqual(status["policy"], "warm")
        self.assertEqual(status["stats"]["completed"], 1)
        self.assertEqual([r["completed"] for r in status["policy_stats"]], [0, 1, 0])
        self.assertEqual(status["queued"] + status["running"], 0)
        history = await self.request(self.admin, "history?limit=20&offset=0")
        self.assertEqual(history["total"], 3)
        old = next(item for item in history["items"] if item["id"] == submitted["id"])
        self.assertEqual(old["prompt"], body["prompt"])
        self.assertEqual(old["answer"], row["answer"])
        self.assertEqual(old["created_at"], row["created_at"])
        events = (await self.request(self.admin, "audit?limit=50"))["items"]
        self.assertTrue({"policy.set", "model.prewarm", "model.unload"}
                        <= {event["action"] for event in events})
        self.assertNotIn(body["prompt"], str(events))
        self.assertNotIn(row["answer"], str(events))


if __name__ == "__main__":
    unittest.main()
