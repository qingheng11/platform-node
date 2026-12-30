"""No network or hardware is required."""
import time
import unittest
from concurrent.futures import ThreadPoolExecutor

if __package__:
    from .demo_engine import DemoNode
else:
    from demo_engine import DemoNode


class DemoTest(unittest.TestCase):
    def setUp(self):
        self.node = DemoNode()
        self.a, self.b, self.c = self.node.models
        self.node._load_ms = dict.fromkeys(self.node.models, 0)
        self.node._service_s = 0

    def test_cold_warm_and_reload(self):
        self.assertTrue(self.node.simulation)
        first = self.node.infer(self.a, "one", "secret")
        second = self.node.infer(self.a, "two", "secret")
        self.assertIn("模拟", first["answer"])
        self.assertNotIn("secret", first["answer"])
        self.assertIn("加载了新实例", first["answer"])
        self.assertIn("复用了已驻留的实例", second["answer"])
        self.assertEqual(first["instance"], second["instance"])
        for metric in ("input_tokens", "output_tokens", "generation_ms"):
            self.assertIsNone(second[metric])
        self.assertFalse(self.node.cancel("two"))
        self.node.unload(self.a)
        self.node.prewarm(self.a)
        self.assertNotEqual(first["instance"], self.node.snapshot()[1][self.a]["id"])

    def test_capacity_and_snapshot_isolation(self):
        self.node.prewarm(self.a)
        self.node.prewarm(self.b)
        gpu, instances = self.node.snapshot()
        self.assertEqual(gpu["free_mib"], 1192)
        instances[self.a]["state"] = "busy"
        self.assertEqual(self.node.snapshot()[1][self.a]["state"], "idle")
        with self.assertRaisesRegex(ValueError, "^capacity$"):
            self.node.infer(self.c, "three", "hello")
        self.assertFalse(self.node.cancel("three"))
        self.node.unload(self.a)
        self.node.unload(self.b)
        self.node.prewarm(self.c)
        self.assertEqual(self.node.snapshot()[0]["free_mib"], 1592)

    def test_cancel_while_loading_or_busy(self):
        for state in ("loading", "busy"):
            with self.subTest(state=state), ThreadPoolExecutor(max_workers=1) as pool:
                self.node._load_ms[self.a] = 3000 if state == "loading" else 0
                self.node._service_s = 3
                job = pool.submit(self.node.infer, self.a, "active", "test")
                deadline = time.monotonic() + 1
                while self.node.snapshot()[1].get(self.a, {}).get("state") != state:
                    self.assertLess(time.monotonic(), deadline)
                    time.sleep(0.005)
                with self.assertRaises(ValueError):
                    self.node.unload(self.a)
                with self.assertRaises(ValueError):
                    self.node.infer(self.b, "active", "test")
                with self.assertRaises(ValueError):
                    self.node.infer(self.a, "other", "test")
                with self.assertRaisesRegex(ValueError, "^capacity$"):
                    self.node.prewarm(self.c)
                self.assertTrue(self.node.cancel("active"))
                with self.assertRaisesRegex(ValueError, "^cancelled$"):
                    job.result(timeout=1)
                gpu, instances = self.node.snapshot()
                if state == "loading":
                    self.assertFalse(instances)
                    self.assertEqual(gpu["free_mib"], gpu["total_mib"])
                else:
                    self.assertEqual(instances[self.a]["state"], "idle")
                    self.assertEqual(instances[self.a]["used"], 0)
                self.assertFalse(self.node.cancel("active"))

    def test_invalid_inputs_do_not_change_capacity(self):
        for call in (lambda: self.node.prewarm("secret"), lambda: self.node.unload(self.a),
                     lambda: self.node.infer(self.a, "", "test"), lambda: self.node.infer(self.b, "ok", " ")):
            with self.assertRaises(ValueError) as raised:
                call()
            self.assertNotIn("secret", str(raised.exception))
        self.assertFalse(self.node.snapshot()[1])


if __name__ == "__main__":
    unittest.main()
