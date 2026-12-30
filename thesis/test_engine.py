"""Integration checks for the real dispatch thread with an offline DemoNode."""
from concurrent.futures import ThreadPoolExecutor
from threading import Event
import time
import unittest
from unittest.mock import patch
from uuid import UUID

if __package__:
    from . import engine
    from .demo_engine import DemoNode
else:
    import engine
    from demo_engine import DemoNode


A, B, ADMIN = "student1", "student2", "admin"


class EngineTest(unittest.TestCase):
    def setUp(self):
        self.node = DemoNode()
        self.small, self.medium, self.large = self.node.models
        self.node._load_ms = dict.fromkeys(self.node.models, 1)
        self.node._service_s = 0

    def start(self, **options):
        app = engine.Engine(self.node, **options)
        self.addCleanup(app.close)
        return app

    def until(self, check):
        deadline = time.monotonic() + 3
        while True:
            value = check()
            if value:
                return value
            if time.monotonic() >= deadline:
                self.fail("Timed out waiting for the offline engine")
            time.sleep(0.003)

    def result(self, app, user, task_id, state="succeeded"):
        def finished():
            row = next(t for t in app.status(user)["tasks"] if t["id"] == task_id)
            return row if row["state"] not in engine.ACTIVE else None
        row = self.until(finished)
        self.assertEqual(row["state"], state, row)
        self.assertGreaterEqual(row["total_ms"], row["wait_ms"])
        return row

    def test_cold_warm_two_residents_and_pressure_reclaim(self):
        app = self.start()
        cold = self.result(app, A, app.submit(A, self.small, "private A"))
        self.assertFalse(cold["warm"])
        self.assertEqual(cold["load_ms"], 1)
        self.assertIn("模拟", cold["answer"])
        warm = self.result(app, B, app.submit(B, self.small, "private B"))
        self.assertTrue(warm["warm"])
        self.assertEqual(warm["load_ms"], 0)
        for field in ("input_tokens", "output_tokens", "generation_ms"):
            self.assertIsNone(warm[field])
        self.result(app, A, app.submit(A, self.medium, "second"))
        status = app.status(A)
        self.assertTrue(status["simulation"])
        self.assertEqual(status["gpu"]["free_mib"], 1192)
        self.assertEqual([m["state"] for m in status["models"]], ["idle", "idle", "absent"])
        big = self.result(app, B, app.submit(B, self.large, "large"))
        self.assertFalse(big["warm"])
        self.assertIn("回收", big["reason"])
        self.assertEqual(set(self.node.snapshot()[1]), {self.large})
        self.assertEqual(app.status(A)["gpu"]["free_mib"], 1592)
        self.assertEqual([t["id"] for t in app.status(B)["tasks"]], [big["id"], warm["id"]])
        for user in (A, B, ADMIN):
            snapshot = app.status(user)
            self.assertEqual(snapshot["admin"], user == ADMIN)
            self.assertNotIn("private", str(snapshot))
            self.assertTrue(all(not t.prompt for t in app.history[user]))
        self.assertEqual(app.status(ADMIN)["tasks"], [])

    def test_dispatch_order_under_each_policy_and_wait_protection(self):
        self.node.prewarm(self.small)
        for policy, max_wait, first in [
            ("fifo", 30, self.medium), ("warm", 30, self.small),
            ("cost", 30, self.small), ("cost", 0, self.medium),
        ]:
            with self.subTest(policy=policy, max_wait=max_wait):
                app = self.start(policy=policy, max_wait=max_wait)
                try:
                    with patch.object(self.node, "infer", wraps=self.node.infer) as infer:
                        # Give both jobs one arrival timestamp and release them
                        # as one batch without replacing the scheduling function.
                        with app.guard, patch.object(engine, "monotonic", return_value=time.monotonic()):
                            older = app.submit(A, self.medium, "first")
                            newer = app.submit(B, self.small, "second")
                        rows = [self.result(app, A, older), self.result(app, B, newer)]
                        self.assertEqual(infer.call_count, 2)
                        self.assertEqual(infer.call_args_list[0].args[0], first)
                        self.assertTrue(all(row["policy"] == policy for row in rows))
                        if max_wait == 0:
                            self.assertIn("保护", rows[0]["reason"])
                finally:
                    app.close()
                self.assertFalse(app.loop.is_alive())
                self.node.unload(self.medium)

    def test_quota_is_atomic_and_each_user_controls_only_own_jobs(self):
        app = self.start(reserve_mib=8192)  # No cold job fits with this reserve.

        def attempt(_):
            try:
                return app.submit(A, self.small, "request")
            except ValueError:
                return None

        with ThreadPoolExecutor(max_workers=4) as pool:
            accepted = [value for value in pool.map(attempt, range(8)) if value]
        self.assertEqual(len(accepted), 1)
        first = accepted[0]
        self.assertEqual(str(UUID(first)), first)
        other = app.submit(B, self.medium, "other")
        self.assertEqual(app.status(A)["queued"], 2)
        self.assertNotIn(other, str(app.status(A)))
        for user in (B, ADMIN):
            with self.assertRaises(ValueError):
                app.cancel(user, first)
        with self.assertRaises(ValueError):
            app.set_policy(ADMIN, "fifo")
        app.cancel(A, first)
        self.result(app, A, first, "cancelled")
        self.assertEqual(app.status(B)["queued"], 1)
        app.cancel(B, other)
        app.set_policy(ADMIN, "fifo")
        self.assertEqual(app.status(B)["policy"], "fifo")
        self.assertFalse(self.node.snapshot()[1])

    def test_admin_actions_and_late_demand_protect_resident(self):
        app = self.start()
        for action in ("unload", "prewarm"):
            with self.assertRaises(ValueError):
                app.submit(A, self.small, "", kind=action)
        with self.assertRaises(ValueError):
            app.set_policy(B, "cost")
        with self.assertRaises(ValueError):
            app.set_policy(ADMIN, "invalid")
        self.result(app, ADMIN, app.submit(ADMIN, self.small, "", kind="prewarm"))
        with app.guard:
            unload = app.submit(ADMIN, self.small, "", kind="unload")
            request = app.submit(A, self.small, "reuse")
        self.result(app, ADMIN, unload, "failed")
        self.assertTrue(self.result(app, A, request)["warm"])
        self.result(app, ADMIN, app.submit(ADMIN, self.small, "", kind="unload"))
        self.assertFalse(self.node.snapshot()[1])

    def test_queue_info_shows_only_own_arrival_order_pressure_and_protection(self):
        app = self.start(max_wait=10, reserve_mib=8192)
        start = time.monotonic()
        with app.guard, patch.object(engine, "monotonic", return_value=start) as clock:
            first = app.submit(A, self.medium, "private A")
            clock.return_value += 3
            second = app.submit(B, self.small, "private B")
            clock.return_value += 7
            a, b = app.status(A), app.status(B)
            self.assertIsNone(app.status(ADMIN)["queue_info"])
            self.assertEqual(a["queue_info"]["ahead"], 0)
            self.assertEqual(a["queue_info"]["wait_ms"], 10000)
            self.assertIn("4200 MiB", a["queue_info"]["reason"])
            self.assertTrue(a["queue_info"]["protected"])
            self.assertEqual(b["queue_info"]["ahead"], 1)
            self.assertEqual(b["queue_info"]["wait_ms"], 7000)
            self.assertFalse(b["queue_info"]["protected"])
            self.assertIn("队首", b["queue_info"]["reason"])
            self.assertEqual(b["tasks"][0]["reason"], b["queue_info"]["reason"])
            self.assertNotIn(first, str(b))
            self.assertNotIn("private A", str(b))
            app.cancel(A, first)
            self.assertIsNone(app.status(A)["queue_info"])
            self.assertEqual(app.status(B)["queue_info"]["ahead"], 0)
            app.cancel(B, second)

    def test_oversized_cold_requests_cannot_block_other_users(self):
        self.node.required[self.large] = self.node._total_mib + 1
        app = self.start()
        with self.assertRaisesRegex(ValueError, "超过整张卡"):
            app.submit(A, self.large, "too large")
        self.assertFalse(app.status(A)["tasks"])
        self.result(app, B, app.submit(B, self.small, "ok"))

    def test_admin_unload_rechecks_late_demand_before_calling_node(self):
        self.node.prewarm(self.small)
        app = self.start()
        snapshot = self.node.snapshot
        accepted = []

        def changed_demand():
            if app.running and app.running.kind == "unload" and not accepted:
                accepted.append(app.submit(A, self.small, "reuse"))
            return snapshot()

        with patch.object(self.node, "snapshot", side_effect=changed_demand), \
                patch.object(self.node, "unload", wraps=self.node.unload) as unload:
            task = app.submit(ADMIN, self.small, "", kind="unload")
            self.result(app, ADMIN, task, "failed")
            self.assertTrue(self.result(app, A, accepted[0])["warm"])
            unload.assert_not_called()

    def test_cancel_inflight_and_resume_second_user(self):
        self.node.prewarm(self.small)
        app = self.start()
        infer = self.node.infer

        def delay_first(model, task_id, prompt):
            self.node._service_s = 3 if prompt == "running" else 0
            return infer(model, task_id, prompt)

        with patch.object(self.node, "infer", side_effect=delay_first):
            first = app.submit(A, self.small, "running")
            self.until(lambda: self.node.snapshot()[1][self.small]["state"] == "busy")
            second = app.submit(B, self.small, "waiting")
            self.assertEqual(app.status(B)["tasks"][0]["state"], "queued")
            self.assertIsNone(app.status(A)["queue_info"])
            self.assertEqual(app.status(B)["queue_info"]["ahead"], 0)
            self.assertIn("正在执行", app.status(B)["queue_info"]["reason"])
            self.assertEqual(app.status(A)["running"], 1)
            with self.assertRaises(ValueError):
                app.submit(ADMIN, self.small, "", kind="unload")
            with self.assertRaises(ValueError):
                app.cancel(B, first)
            app.cancel(A, first)
            cancelled = self.result(app, A, first, "cancelled")
            self.assertIsNone(cancelled["answer"])
            self.assertTrue(self.result(app, B, second)["warm"])
        self.assertEqual(app.status(B)["queued"], 0)

    def test_snapshot_failure_blocks_new_work_until_recovery(self):
        app = self.start()
        with patch.object(self.node, "snapshot", side_effect=OSError("private details")):
            app.wake.set()
            self.until(lambda: not app.status(A)["online"])
            with self.assertRaises(ValueError):
                app.submit(A, self.small, "blocked")
            self.assertEqual(app.status(A)["tasks"], [])
            self.assertNotIn("private", str(app.status(A)))
        app.wake.set()
        self.until(lambda: app.status(A)["online"])
        self.result(app, A, app.submit(A, self.small, "after recovery"))

    def test_dynamic_idle_release_and_protect_waiting_task(self):
        app = self.start()
        self.result(app, A, app.submit(A, self.small, "one"))
        app.configure(ADMIN, dict(app.settings(), idle_s=10))
        with app.guard:
            app.last_use[self.small] = time.monotonic()-20
            task = app.submit(B, self.small, "two")
            self.assertIsNone(app._idle_candidate(time.monotonic()))
            with self.assertRaises(ValueError):
                app.configure(ADMIN, dict(app.settings(), idle_s=30))
        self.assertTrue(self.result(app, B, task)["warm"])
        with app.guard:
            app.last_use[self.small] = time.monotonic()-20
            app.wake.set()
        self.until(lambda: app.status(A)["gpu"]["charged_mib"] == 0)
        self.assertFalse(self.node.snapshot()[1])

    def test_invalid_payloads_do_not_allocate_or_create_history(self):
        app = self.start()
        for args in (("unknown", self.small, "test"), (A, "missing", "test"),
                     (A, self.small, "x", "unsafe"), (A, self.small, " "),
                     (A, self.small, "字" * 683), (A, self.small, "a\0b")):
            with self.assertRaises(ValueError):
                app.submit(*args)
        self.assertEqual(app.status(A)["tasks"], [])
        self.assertFalse(self.node.snapshot()[1])

    def test_expiry_releases_quota_and_shutdown_cancels_pending(self):
        app = self.start(timeout_s=10, reserve_mib=8192)
        with app.guard:
            first = app.submit(A, self.small, "expire")
            with patch.object(engine, "monotonic", return_value=time.monotonic() + 11):
                expired = self.result(app, A, first, "expired")
            self.assertGreaterEqual(expired["wait_ms"], 10000)
            for _ in range(50):
                app.cancel(A, app.submit(A, self.small, "discard"))
            later = app.submit(A, self.small, "pending")
        app.close()
        self.assertFalse(app.loop.is_alive())
        self.result(app, A, later, "cancelled")
        self.assertEqual(len(app.status(A)["tasks"]), 50)
        self.assertNotIn(first, str(app.status(A)))
        with self.assertRaises(ValueError):
            app.submit(A, self.small, "stopped")

    def test_capacity_retry_vs_unconfirmed_result(self):
        app = self.start()
        called = Event()
        real_infer = self.node.infer

        def temporary_capacity(*args):
            if not called.is_set():
                called.set()
                raise ValueError("capacity")
            return real_infer(*args)

        with patch.object(self.node, "infer", side_effect=temporary_capacity) as infer:
            first = app.submit(A, self.small, "retry")
            self.assertTrue(called.wait(1))
            app.wake.set()
            self.result(app, A, first)
            self.assertEqual(infer.call_count, 2)
            self.assertEqual([call.args[1] for call in infer.call_args_list], [first, first])
        with patch.object(self.node, "infer", side_effect=OSError("private details")) as infer:
            second = app.submit(B, self.medium, "uncertain")
            result = self.result(app, B, second, "unknown")
            self.assertNotIn("private", str(result))
            self.assertIsNone(result["answer"])
            self.assertEqual(infer.call_count, 1)
            self.assertEqual(app.status(B)["queued"], 0)


if __name__ == "__main__":
    unittest.main()
