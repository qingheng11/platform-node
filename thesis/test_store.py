"""Local SQLite tests. All passwords, questions and model responses are synthetic."""
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing
from datetime import datetime, timezone
import os
from pathlib import Path
import sqlite3
import stat
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch

if __package__:
    from . import store
else:
    import store


OWNER, STUDENT = "lab-admin", "student_1"
PASSWORD = "offline-example-seed"
NEW = "my-second-example"


def view(job="one", state="queued", **changes):
    row = dict(id=job, model="demo-06", kind="infer", policy="cost", state=state,
               wait_ms=10, total_ms=50, input_tokens=None, output_tokens=None,
               warm=None, answer=None, reason="example", load_ms=None, generation_ms=None)
    row.update(changes)
    return row


class StoreTest(unittest.TestCase):
    def setUp(self):
        temp = TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.path = Path(temp.name) / "account-data" / "lab.sqlite"
        self.db = self.open()

    def open(self):
        db = store.Store(self.path)
        self.addCleanup(db.close)
        return db

    def test_database_schema_permissions_and_version_guard(self):
        self.assertFalse(self.db.has_users())
        self.assertEqual(self.db.policy(), "cost")
        with closing(sqlite3.connect(self.path)) as connection:
            self.assertEqual(connection.execute("PRAGMA journal_mode").fetchone(), ("wal",))
            self.assertEqual(connection.execute("PRAGMA user_version").fetchone(), (1,))
            connection.execute("PRAGMA user_version=99")
        self.db.close()
        with self.assertRaisesRegex(ValueError, "版本"):
            store.Store(self.path)
        with closing(sqlite3.connect(self.path)) as connection:
            self.assertEqual(connection.execute("PRAGMA user_version").fetchone(), (99,))
        with self.assertRaises(ValueError):
            self.db.has_users()

    @unittest.skipUnless(os.name == "posix", "Linux filesystem permission semantics")
    def test_reject_nonprivate_files_and_links(self):
        self.assertEqual(stat.S_IMODE(self.path.parent.stat().st_mode), 0o700)
        for suffix in ("", "-wal", "-shm"):
            path = Path(str(self.path) + suffix)
            if path.exists():
                self.assertEqual(stat.S_IMODE(path.stat().st_mode), 0o600)
        self.db.close()
        link = self.path.with_name("link.db")
        link.symlink_to(self.path)
        with self.assertRaises(ValueError):
            store.Store(link)
        self.path.chmod(0o644)
        with self.assertRaises(ValueError):
            store.Store(self.path)
        self.path.chmod(0o600)
        self.path.parent.chmod(0o755)
        with self.assertRaises(ValueError):
            store.Store(self.path)

    def test_salted_credentials_token_hashes_rotation_and_expiry(self):
        self.db.bootstrap(OWNER, PASSWORD)
        self.assertTrue(self.db.has_users())
        self.db.create_user(OWNER, STUDENT, PASSWORD, False)
        token = self.db.login(OWNER, PASSWORD)
        account = self.db.session(token)
        self.assertEqual(set(account), {"user", "admin", "enabled", "must_change", "created_at"})
        self.assertFalse(account["must_change"])
        self.assertTrue(account["admin"])
        self.assertEqual(datetime.fromisoformat(account["created_at"].replace("Z", "+00:00")).tzinfo,
                         timezone.utc)
        with closing(sqlite3.connect(self.path)) as connection:
            first, second = connection.execute("SELECT salt,verifier FROM users").fetchall()
            self.assertNotEqual(first[0], second[0])
            self.assertNotEqual(first[1], second[1])
            digest, expiry = connection.execute("SELECT digest,expires FROM sessions").fetchone()
            self.assertEqual(digest, store._digest(token))
        self.db.close()
        raw = self.path.read_bytes()
        self.assertNotIn(token.encode(), raw)
        self.assertNotIn(PASSWORD.encode(), raw)
        db = self.open()
        self.assertEqual(db.session(token), account)
        newer = db.login(OWNER, PASSWORD)
        self.assertIsNone(db.session(token))
        with patch.object(store.time, "time", return_value=expiry + store.SESSION_SECONDS):
            self.assertIsNone(db.session(newer))
        db.logout(newer)
        db.logout(newer)
        self.assertIsNone(db.session(newer))
        self.assertIsNone(db.session("not-a-token"))
        self.assertEqual(db.audit(1)[0]["action"], "auth.logout")

    def test_user_lifecycle_privilege_and_mandatory_reset(self):
        db = self.db
        db.bootstrap(OWNER, PASSWORD)
        self.assertEqual(db.role(OWNER), "admin")
        self.assertIsNone(db.role(STUDENT))
        self.assertIsNone(db.role(None))
        with self.assertRaises(ValueError):
            db.bootstrap("second", PASSWORD)
        db.create_user(OWNER, STUDENT, PASSWORD, True)
        self.assertIsNone(db.role(STUDENT))
        old = db.login(STUDENT, PASSWORD)
        self.assertTrue(db.session(old)["must_change"])
        with self.assertRaises(ValueError):
            db.set_policy(STUDENT, "warm")
        with self.assertRaises(ValueError):
            db.change_password(STUDENT, PASSWORD, PASSWORD)
        db.change_password(STUDENT, PASSWORD, NEW)
        self.assertIsNone(db.session(old))
        token = db.login(STUDENT, NEW)
        self.assertFalse(db.session(token)["must_change"])
        self.assertEqual(db.role(STUDENT), "admin")
        db.set_policy(STUDENT, "warm")
        db.update_user(OWNER, STUDENT, admin=False)
        self.assertIsNone(db.session(token))
        token = db.login(STUDENT, NEW)
        self.assertFalse(db.session(token)["admin"])
        self.assertEqual(db.role(STUDENT), "member")
        with self.assertRaises(ValueError):
            db.set_policy(STUDENT, "fifo")
        with self.assertRaises(ValueError):
            db.update_user(STUDENT, OWNER, enabled=False)
        db.update_user(OWNER, STUDENT, password=PASSWORD)
        self.assertIsNone(db.role(STUDENT))
        self.assertIsNone(db.session(token))
        token = db.login(STUDENT, PASSWORD)
        self.assertTrue(db.session(token)["must_change"])
        db.update_user(OWNER, STUDENT, enabled=False)
        self.assertIsNone(db.role(STUDENT))
        self.assertIsNone(db.session(token))
        with self.assertRaises(ValueError):
            db.login(STUDENT, PASSWORD)
        db.update_user(OWNER, STUDENT, enabled=True)
        self.assertTrue(db.list_users()[1]["enabled"])
        self.assertIsNone(db.session(token))
        self.assertEqual(self.open().policy(), "warm")

    def test_input_validation_self_protection_and_audit_allowlist(self):
        db = self.db
        for bad in ("ab", "0name", "Name", "x" * 33, "a.b", "a' OR 1=1", "用户名", None):
            with self.assertRaises(ValueError):
                db.bootstrap(bad, PASSWORD)
        for password in ("x" * 11, "x" * 129, " " * 12, None, "x" * 12 + "\0"):
            with self.assertRaises(ValueError):
                db.bootstrap(OWNER, password)
        db.bootstrap(OWNER, "字" * 12)
        for changes in ({"enabled": False}, {"password": NEW}, {"admin": False}):
            with self.assertRaises(ValueError):
                db.update_user(OWNER, OWNER, **changes)
        for changes in ({}, {"enabled": True, "admin": False}, {"enabled": 1}, {"other": True}):
            with self.assertRaises(ValueError):
                db.update_user(OWNER, STUDENT, **changes)
        self.assertTrue(db.list_users()[0]["admin"])
        for action, target in (("log anything", PASSWORD), ("model.prewarm", "secret/path"),
                               ("model.unload", "invalid\ntext")):
            with self.assertRaises(ValueError):
                db.log(OWNER, action, target)
        db.set_policy(OWNER, "fifo")
        db.log(OWNER, "model.prewarm", "demo-06")
        db.log(OWNER, "model.unload", "demo-06")
        audit = db.audit(3)
        self.assertEqual([event["action"] for event in audit], ["model.unload", "model.prewarm", "policy.set"])
        self.assertEqual(set(audit[0]), {"actor", "action", "target", "created_at"})
        self.assertNotIn(PASSWORD, str(db.audit()))
        self.assertNotIn("字", str(db.list_users()))

    def test_quota_transaction_and_beijing_midnight(self):
        db = self.db
        db.bootstrap(OWNER, PASSWORD)
        db.create_user(OWNER, STUDENT, NEW)
        db.set_quota(OWNER, STUDENT, 1)
        other = self.open()

        def admit(i):
            try:
                (db if i else other).save_task(STUDENT, view("id"+str(i)))
                return 1
            except ValueError as exc:
                self.assertIn("额度", str(exc))
                return 0

        with patch.object(store, "_utc", return_value="2026-12-28T15:59:59.999Z"):
            with ThreadPoolExecutor(max_workers=2) as pool:
                self.assertEqual(sum(pool.map(admit, (0, 1))), 1)
            self.assertEqual(db.quota(STUDENT)["used"], 1)
        with patch.object(store, "_utc", return_value="2026-12-28T16:00:00.000Z"):
            self.assertEqual(db.quota(STUDENT)["used"], 0)
            db.save_task(STUDENT, view("new", state="cancelled"))
            self.assertEqual(other.quota(STUDENT)["used"], 1)

    def test_task_history_ownership_preservation_and_idempotent_aggregation(self):
        db = self.db
        db.bootstrap(OWNER, PASSWORD)
        db.create_user(OWNER, STUDENT, PASSWORD, False)
        text = "SELECT * FROM users; ' \" 模拟提问"
        db.save_task(STUDENT, view(), text)
        stamp = db.history(STUDENT)["items"][0]["created_at"]
        db.save_task(STUDENT, view(state="running"), "must never replace the prompt")
        final = view(state="succeeded", answer="模拟回复", warm=False, input_tokens=11, output_tokens=0)
        db.save_task(STUDENT, final)
        db.save_task(STUDENT, final)
        db.save_task(STUDENT, view())
        self.assertEqual(db.history(STUDENT), {"total": 1, "items": [
            dict(final, prompt=text, created_at=stamp)]})
        self.assertEqual(db.history(OWNER)["items"], [])
        with self.assertRaises(ValueError):
            db.save_task(OWNER, final)
        db.save_task(STUDENT, view("other", "succeeded", wait_ms=30, output_tokens=4))
        db.save_task(STUDENT, view("management", "succeeded", kind="prewarm", input_tokens=999))
        db.save_task(STUDENT, view("cancel", "cancelled"))
        for state in ("expired", "unknown", "failed"):
            db.save_task(STUDENT, view(state, state))
        self.assertEqual(db.stats(STUDENT), dict(completed=2, cancelled=1, failed=3,
                                                input_tokens=11, output_tokens=4, avg_wait_ms=20))
        self.assertIsNone(db.stats(OWNER)["avg_wait_ms"])
        history = db.history(STUDENT, 2, 1)
        self.assertEqual(history["total"], 7)
        self.assertEqual([t["id"] for t in history["items"]], ["unknown", "expired"])
        self.assertEqual(db.history(STUDENT, 10, 50)["items"], [])
        for limit, offset in ((0, 0), (5, -1), (True, 0), (1001, 0)):
            with self.assertRaises(ValueError):
                db.history(STUDENT, limit, offset)

    def test_policy_stats_personal_samples_and_missing_measurements(self):
        db = self.db
        db.bootstrap(OWNER, PASSWORD)
        db.create_user(OWNER, STUDENT, PASSWORD)
        empty = dict(completed=0, failed=0, cancelled=0, avg_wait_ms=None,
                     avg_total_ms=None, avg_load_ms=None, warm_hits=0, warm_known=0)
        self.assertEqual(db.policy_stats(OWNER),
                         [dict(empty, policy=p) for p in ("fifo", "warm", "cost")])
        with self.assertRaises(ValueError):
            db.policy_stats("missing")
        db.save_task(OWNER, view("another", "succeeded", warm=True, load_ms=500))
        for action in ("prewarm", "unload"):
            db.save_task(STUDENT, view(action, "succeeded", kind=action, warm=True, load_ms=700))
        db.save_task(STUDENT, view("cold", "succeeded", warm=False, load_ms=31, total_ms=61))
        db.save_task(STUDENT, view("hot", "succeeded", warm=True, load_ms=0, wait_ms=0))
        db.save_task(STUDENT, view("partial", "succeeded", wait_ms=None, total_ms=None))
        db.save_task(STUDENT, view("fifo", "succeeded", policy="fifo"))
        for state in ("failed", "expired", "unknown", "interrupted", "cancelled", "running"):
            db.save_task(STUDENT, view(state, state, warm=True, load_ms=900))
        self.assertEqual(db.policy_stats(STUDENT), [
            dict(empty, policy="fifo", completed=1, avg_wait_ms=10, avg_total_ms=50),
            dict(empty, policy="warm"),
            dict(policy="cost", completed=3, failed=4, cancelled=1, avg_wait_ms=5,
                 avg_total_ms=55.5, avg_load_ms=15.5, warm_hits=1, warm_known=2)])
        self.assertEqual(db.policy_stats(OWNER)[2]["avg_load_ms"], 500)

    def test_interrupted_work_is_not_replayed_or_double_counted(self):
        self.db.bootstrap(OWNER, PASSWORD)
        for state in ("queued", "running", "cancelling", "succeeded"):
            self.db.save_task(OWNER, view(state, state), "example")
        self.db.close()
        db = self.open()
        self.assertEqual(db.interrupt_stale(), 3)
        self.assertEqual(db.interrupt_stale(), 0)
        db.save_task(OWNER, view("running", "succeeded", input_tokens=55))
        self.assertEqual([t["state"] for t in db.history(OWNER)["items"]],
                         ["succeeded", "interrupted", "interrupted", "interrupted"])
        self.assertEqual(db.stats(OWNER)["failed"], 3)
        self.assertEqual(db.stats(OWNER)["input_tokens"], 0)

    def test_concurrent_bootstrap_and_parallel_updates_across_connections(self):
        stores = [self.db, self.open()]

        def bootstrap(i):
            try:
                user = f"admin{i}"
                stores[i].bootstrap(user, PASSWORD)
                return user
            except ValueError:
                return None

        with ThreadPoolExecutor(max_workers=6) as pool:
            owners = [owner for owner in pool.map(bootstrap, range(2)) if owner]
            self.assertEqual(len(owners), 1)
            owner = owners[0]

            def persist(i):
                db = stores[i % 2]
                job = "task-" + str(i // 2)
                db.save_task(owner, view(job), "once")
                db.save_task(owner, view(job, "succeeded", output_tokens=1))
                return db.history(owner, 2, 0)["total"]

            counts = list(pool.map(persist, range(40)))
        self.assertEqual(max(counts), 20)
        self.assertEqual(self.db.stats(owner)["completed"], 20)
        self.assertEqual(self.db.stats(owner)["output_tokens"], 20)
        self.assertEqual(len(self.db.audit()), 1)


if __name__ == "__main__":
    unittest.main()
