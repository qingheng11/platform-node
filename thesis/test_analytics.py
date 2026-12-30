"""Global reports against a disposable SQLite database, without any GPU."""
import asyncio
import csv
from importlib.util import find_spec
import io
import json
from pathlib import Path
import sqlite3
import tempfile
from threading import RLock
from types import SimpleNamespace
import unittest
from unittest.mock import patch

if __package__:
    from . import analytics, store
else:
    import analytics
    import store


ADMIN, STUDENT = "ops", "demo01"
HAS_API = all(find_spec(dep) is not None for dep in ("fastapi", "httpx"))
START = "2026-07-13T11:47:11.980Z"
LATER = "2026-07-13T11:47:12.180Z"
END = "2026-07-13T11:47:12.980Z"


class GlobalAnalyticsTest(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.path = Path(tmp.name) / "lab" / "lab.sqlite3"
        self.db = store.Store(self.path)
        self.addCleanup(self.db.close)
        self.engine = SimpleNamespace(guard=RLock(), running=None, pending=[])
        # Password checks are covered in test_store. Keep these tests focused
        # on role checks and projections after authentication.
        with patch.object(store, "_derive", return_value=b"test"):
            self.db.bootstrap(ADMIN, "synthetic-admin")
            self.db.create_user(ADMIN, STUDENT, "synthetic-first")
            self.db.change_password(STUDENT, "synthetic-first", "synthetic-second")

    def save(self, name, state="succeeded", user=ADMIN, at=START, **values):
        task = dict(id=name, model="tiny", kind="infer", state=state, policy="cost",
                    warm=False, input_tokens=3, output_tokens=6, wait_ms=10,
                    load_ms=40, total_ms=200, generation_ms=120,
                    answer="private answer", reason="private reason")
        with patch.object(store, "_utc", return_value=at):
            self.db.save_task(user, {**task, **values}, "private prompt")

    def test_global_roles_and_field_whitelist(self):
        self.save("job1", user=STUDENT)
        for fn, args in ((analytics.tasks, [self.engine]), (analytics.summary, []), (analytics.export, [])):
            with self.assertRaises(ValueError):
                fn(self.db, STUDENT, *args)
            result = fn(self.db, ADMIN, *args)
            self.assertNotIn("private", str(result))
        page = analytics.tasks(self.db, ADMIN, self.engine)
        self.assertEqual(page["items"][0]["user"], STUDENT)
        self.assertEqual(set(page["items"][0]), set(analytics._FIELDS))
        self.db.update_user(ADMIN, STUDENT, admin=True)
        self.assertEqual(analytics.summary(self.db, STUDENT)["summary"]["completed"], 1)
        self.db.update_user(ADMIN, STUDENT, enabled=False)
        with self.assertRaises(ValueError):
            analytics.export(self.db, STUDENT)
        for action in ("model.import", "model.enable", "model.disable", "model.edit",
                       "model.archive", "model.restore", "model.download", "model.cancel_download"):
            self.db.log(ADMIN, action, "inbox")
            with self.assertRaises(ValueError):
                self.db.log(ADMIN, action, "https://example.invalid/abc")

    def test_live_order_paging_and_filters(self):
        self.save("older")
        self.save("q1", "queued")
        self.save("q2", "queued", at=LATER)
        self.save("r", "running", at=LATER)
        self.save("newer", "expired", at=END)

        def live(name, state):
            return SimpleNamespace(job=SimpleNamespace(job_id=name), view=lambda _: {
                "state": state, "answer": "private answer", "prompt": "private",
                "wait_ms": 980, "total_ms": 1234})

        self.engine.pending.append(live("q1", "queued"))
        self.engine.running = live("r", "running")

        def page(*args, **kwargs):
            return analytics.tasks(self.db, ADMIN, self.engine, *args, **kwargs)

        self.assertEqual([t["id"] for t in page()["items"]], ["r", "q1", "q2", "newer", "older"])
        self.assertEqual(page(1, 1)["items"][0]["wait_ms"], 980)
        self.assertEqual(page()["items"][0]["total_ms"], 1234)
        self.assertNotIn("private", str(page()))
        self.assertEqual(page(state="active")["total"], 3)
        self.assertEqual(page(state="finished")["total"], 2)
        self.assertEqual(page(state="queued", since=LATER)["total"], 1)
        self.assertEqual(page(since="2026-07-13T19:47:12.180+08:00")["total"], 3)
        for opts in ({"limit": 0}, {"offset": -1}, {"state": "invalid"}, {"since": "yesterday"},
                     {"since": "2026-07-13T12:00:00"}, {"since": "2026-13-14T22:00:00Z"}):
            with self.assertRaises(ValueError):
                page(**opts)

    def test_elapsed_uses_successful_span_and_nulls_stay_unknown(self):
        self.save("cold", user=STUDENT, total_ms=1000, model="large", input_tokens=0)
        self.save("warm", at=LATER, warm=True, wait_ms=0, load_ms=0, total_ms=250,
                  generation_ms=None, input_tokens=None)
        self.save("premature", "failed", load_ms=9999)
        self.save("stopped", "cancelled", at=END, policy="warm")
        self.save("waiting", "queued", at=END)
        self.save("prepare", kind="prewarm", model="small", at=END)
        self.save("release", kind="unload", model="large", at=END)
        self.assertTrue(self.db.eviction("small", "cost", "cold"))
        self.assertTrue(self.db.eviction("retired", "cost", "cold"))
        self.assertFalse(self.db.eviction("tiny", "warm", "cold"))
        self.assertFalse(self.db.eviction("tiny", "cost", "unknown"))
        response = analytics.summary(self.db, ADMIN)
        json.dumps(response, allow_nan=False)
        row = response["summary"]
        self.assertEqual((row["submitted"], row["completed"], row["failed"],
                          row["cancelled"], row["active"], row["users"]), (5, 2, 1, 1, 1, 2))
        self.assertEqual((row["warm_hits"], row["warm_known"], row["loads"],
                          row["prewarms"], row["unloads"], row["evictions"]), (1, 2, 1, 1, 1, 2))
        self.assertEqual((row["avg_wait_ms"], row["avg_load_ms"], row["avg_generation_ms"],
                          row["avg_total_ms"]), (5, 20, 120, 625))
        self.assertEqual((row["elapsed_ms"], row["throughput_rps"]), (1000, 2))
        self.assertEqual((row["input_tokens"], row["output_tokens"]), (0, 12))
        fifo, warm, cost = response["policies"]
        self.assertEqual(fifo["submitted"], 0)
        self.assertEqual(warm["cancelled"], 1)
        self.assertEqual(cost["evictions"], 2)
        models = {row["model"]: row for row in response["models"]}
        self.assertEqual(models["small"]["evictions"], 1)
        self.assertEqual(models["retired"]["evictions"], 1)
        self.assertEqual(models["retired"]["completed"], 0)
        filtered = analytics.summary(self.db, ADMIN, LATER)["summary"]
        self.assertEqual((filtered["completed"], filtered["throughput_rps"], filtered["evictions"]),
                         (1, 4, 0))
        self.assertIsNone(filtered["input_tokens"])
        self.save("unknown", at=END, warm=None, total_ms=None, wait_ms=None)
        unknown = analytics.summary(self.db, ADMIN, END)["summary"]
        for field in ("avg_wait_ms", "elapsed_ms", "throughput_rps"):
            self.assertIsNone(unknown[field])
        self.assertEqual(unknown["warm_known"], 0)

    def test_export_uses_submission_time_no_text_no_truncation(self):
        self.save("first")
        self.save("-example", at=LATER, user=STUDENT)
        self.assertTrue(self.db.eviction("outgoing", "cost", "-example"))
        raw = analytics.export(self.db, ADMIN, LATER)
        self.assertTrue(raw.startswith(b"\xef\xbb\xbf"))
        rows = list(csv.DictReader(io.StringIO(raw.decode("utf-8-sig"))))
        self.assertEqual(len(rows), 1)
        self.assertEqual(rows[0]["id"], "'-example")
        self.assertEqual(rows[0]["user"], STUDENT)
        self.assertEqual(rows[0]["evicted_models"], "outgoing")
        with patch.object(analytics, "CSV_LIMIT", 1), self.assertRaises(ValueError):
            analytics.export(self.db, ADMIN)

    def test_bounded_gpu_samples_and_restart(self):
        gpu = dict(free_mib=2, total_mib=16)
        for invalid in ({}, None, dict(free_mib=11, total_mib=10), dict(free_mib=0, total_mib=0)):
            self.assertFalse(self.db.sample_gpu(invalid))
        start = 1_780_000_000
        with patch.object(store.time, "time", return_value=start) as clock:
            self.assertTrue(self.db.sample_gpu(gpu))
            self.assertFalse(self.db.sample_gpu(gpu))
            for i in range(1, 303):
                clock.return_value = start + i * 5
                self.assertTrue(self.db.sample_gpu(dict(gpu, free_mib=0 if i == 42 else 4)))
            self.db.close()
            self.db = store.Store(self.path)
            self.addCleanup(self.db.close)
            self.assertFalse(self.db.sample_gpu(gpu))
            with patch.object(analytics, "_utc", return_value="2026-05-28T22:45:00.000Z"):
                report = analytics.summary(self.db, ADMIN)
                self.assertEqual(report["peak_mib"], 16)
                self.assertLessEqual(len(report["samples"]), 240)
                self.assertEqual(report["samples"], sorted(report["samples"], key=lambda p: p["at"]))
                self.assertEqual(analytics.summary(self.db, ADMIN, END)["samples"], [])
            clock.return_value = start + 3 * 86400
            self.assertTrue(self.db.sample_gpu(gpu))
        with self.db.admin_read(ADMIN) as db:
            self.assertEqual(db.execute("SELECT count(*) FROM gpu_samples").fetchone()[0], 1)

    def test_additive_migration_keeps_previous_accounts_and_tasks(self):
        self.save("existing")
        self.db.close()
        db = sqlite3.connect(self.path)
        with db:
            db.execute("DROP TABLE gpu_samples")
            db.execute("DROP TABLE model_evictions")
        db.close()
        self.db = store.Store(self.path)
        self.addCleanup(self.db.close)
        self.assertEqual(analytics.summary(self.db, ADMIN)["summary"]["completed"], 1)
        self.assertEqual(self.db.history(ADMIN)["items"][0]["answer"], "private answer")

    @unittest.skipUnless(HAS_API, "Web integration test requires FastAPI and httpx")
    def test_two_roles_http_auto_reclamation_and_csv(self):
        import httpx
        if __package__:
            from .demo_engine import DemoNode
            from .engine import Engine
            from .platform_api import create_app
        else:
            from thesis.demo_engine import DemoNode
            from thesis.engine import Engine
            from thesis.platform_api import create_app

        node = DemoNode()
        small, medium, large = node.models
        node._load_ms = dict.fromkeys(node.models, 1)
        node._service_s = 0
        dispatch = Engine(node, store=self.db)
        self.addCleanup(dispatch.close)
        origin = "http://127.0.0.1:18766"
        headers = {"Origin": origin, "X-Lab-Request": "1"}
        app = create_app(dispatch, self.db, origin)
        urls = ["/api/admin/" + name for name in ("tasks", "analytics", "analytics.csv")]

        def client():
            return httpx.AsyncClient(transport=httpx.ASGITransport(app=app),
                                     base_url=origin, trust_env=False)

        async def exercise():
            async with client() as admin, client() as member:
                for url in urls:
                    self.assertEqual((await member.get(url)).status_code, 401)
                for session, user in ((admin, ADMIN), (member, STUDENT)):
                    auth = await session.post("/api/login", headers=headers, json={
                        "user": user, "password": "synthetic-password"})
                    self.assertEqual(auth.status_code, 200)
                for url in urls:
                    self.assertEqual((await member.get(url)).status_code, 403)
                    self.assertEqual((await admin.get(url, params={"since":"bad"})).status_code, 400)
                for who, model in ((member, small), (admin, small), (admin, medium), (member, large)):
                    result = await who.post("/api/tasks", headers=headers, json={
                        "model": model, "prompt": "private question"})
                    self.assertEqual(result.status_code, 200)
                    job_id = result.json()["id"]
                    deadline = asyncio.get_running_loop().time() + 5
                    while True:
                        listing = await admin.get(urls[0])
                        self.assertEqual(listing.status_code, 200)
                        self.assertNotIn("private", listing.text)
                        row = next(r for r in listing.json()["items"] if r["id"] == job_id)
                        self.assertNotIn("answer", row)
                        if row["state"] not in store.ACTIVE:
                            self.assertEqual(row["state"], "succeeded")
                            break
                        if asyncio.get_running_loop().time() >= deadline:
                            self.fail("Timed out waiting for the simulated dispatch")
                        await asyncio.sleep(0.01)
                report = (await admin.get(urls[1])).json()
                self.assertTrue(report["samples"])
                overall = report["summary"]
                self.assertEqual((overall["completed"], overall["users"], overall["warm_hits"],
                                  overall["loads"], overall["evictions"]), (4, 2, 1, 3, 2))
                self.assertEqual((await member.get("/api/history")).json()["total"], 2)
                csv_response = await admin.get(urls[2])
                self.assertTrue(csv_response.headers["content-type"].startswith("text/csv"))
                self.assertNotIn("private", csv_response.text)
                rows = list(csv.DictReader(io.StringIO(csv_response.content.decode("utf-8-sig"))))
                self.assertEqual(len(rows), 4)
                self.assertEqual(set(rows[-1]["evicted_models"].split("|")), {small, medium})

        with patch.object(store, "_derive", return_value=b"test"):
            asyncio.run(exercise())


if __name__ == "__main__":
    unittest.main()
