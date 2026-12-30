"""No live node, GPU, inference, subprocess, or network connection."""
import csv
import io
import threading
import unittest
from contextlib import nullcontext, redirect_stdout
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest.mock import Mock, patch

if __package__:
    from . import bench
else:
    import bench


class StubEngine:
    def __init__(self):
        self.guard = threading.RLock()
        self.submitted = []
        self.closed = False
        self.fail_first = False

    def submit(self, user, model, prompt, kind):
        with self.guard:
            self.submitted.append((user, model, prompt, kind))
            return f"private-task-{len(self.submitted)}"

    def status(self, user):
        # The whole batch must already have been submitted on the first poll.
        assert len(self.submitted) in (3, 6)
        index = len(self.submitted) - 2 + bench.USERS.index(user)
        task = dict(id=f"private-task-{index}", state="succeeded", answer="hidden answer",
                    model="sensitive-model", wait_ms=30, generation_ms=700, total_ms=730,
                    input_tokens=12, output_tokens=13, warm=index > 3, load_ms=None)
        if self.fail_first and index == 1:
            task.update(state="expired", warm=None, generation_ms="private diagnostic", total_ms=None)
        return {"tasks": [{"id": "other", "state": "failed"}, task]}

    def close(self):
        self.closed = True


class BenchTest(unittest.TestCase):
    def setUp(self):
        temp = TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.home = Path(temp.name)
        self.output = self.home / "measure.csv"
        self.models = ["private06", "private17", "private8"]
        self.node = Mock(models=self.models, simulation=False)
        self.node.snapshot.return_value = ({"free_mib": 1024}, {})
        self.engine = StubEngine()
        self.factory = Mock(return_value=self.engine)
        lock = patch.object(bench.setup_lab, "locked", return_value=nullcontext())
        self.lock = lock.start()
        self.addCleanup(lock.stop)

    def exercise(self, models=None):
        with redirect_stdout(io.StringIO()):
            return bench.run(self.home, models or self.models, "cost", self.output,
                             lambda home: self.node, self.factory)

    def read(self):
        with self.output.open(encoding="utf-8", newline="") as stream:
            return list(csv.DictReader(stream))

    def test_same_users_and_models_no_sensitive_fields(self):
        self.node.snapshot.side_effect = [
            ({"free_mib": 1024}, {}),
            ({"free_mib": 512}, {"private06": {"state": "idle", "used": 0}}),
        ]
        self.assertEqual(self.exercise(), 0)
        self.lock.assert_called_once_with(self.home)
        self.assertTrue(self.engine.closed)
        self.node.unload.assert_not_called()
        self.assertEqual(self.engine.submitted, [
            (u, m, bench.PROMPT, "infer") for u, m in zip(bench.USERS, self.models)
        ] * 2)
        rows = self.read()
        self.assertEqual(len(rows), 6)
        self.assertEqual([r["initial_resident"] for r in rows],
                         ["False"] * 3 + ["True", "False", "False"])
        for r in rows:
            self.assertEqual((r["source"], r["policy"], r["wait_ms"], r["load_ms"]),
                             ("measurement", "cost", "30", ""))
            self.assertGreater(float(r["round_throughput_req_s"]), 0)
        for secret in (*bench.USERS, *self.models, bench.PROMPT, "private-task", "hidden answer"):
            self.assertNotIn(secret, str(rows))

    def test_reproduce_last_only_before_first_round(self):
        idle = {"state":"idle", "used":0}
        first, second, last = self.models
        gpu = {"free_mib":1024}
        self.node.snapshot.side_effect = [(gpu, {first:idle, second:idle}),
                                          (gpu, {last:idle}), (gpu, dict.fromkeys(self.models, idle))]
        with patch.object(bench.setup_lab, "locked", return_value=nullcontext()), redirect_stdout(io.StringIO()):
            result = bench.run(self.home, self.models, "cost", self.output,
                               Mock(return_value=self.node), self.factory, True)
        self.assertEqual(result, 0)
        self.assertEqual([c.args for c in self.node.unload.call_args_list], [(first,), (second,)])
        self.node.prewarm.assert_called_once_with(last)
        self.assertEqual([r["initial_resident"] for r in self.read()[:3]], ["False","False","True"])

    def test_failed_request_is_retained_not_counted_as_success(self):
        self.engine.fail_first = True
        self.assertEqual(self.exercise(), 1)
        row = self.read()[0]
        self.assertEqual((row["state"], row["warm"], row["generation_ms"]), ("expired", "", ""))

    def test_nonidle_unknown_or_unrelated_instances_block_start(self):
        for state in ("loading", "busy", "blocked", None):
            self.node.snapshot.return_value = ({}, {"private06": {"state": state}})
            with self.assertRaises(ValueError):
                self.exercise()
        self.node.snapshot.return_value = ({}, {"other": {"state": "idle"}})
        with self.assertRaises(ValueError):
            self.exercise()
        self.assertFalse(self.output.exists())
        self.factory.assert_not_called()

    def test_invalid_models_simulation_and_directory_lock_rejected(self):
        for models in (["private06"] * 3, ["private06", "private17", "../bad"]):
            with self.assertRaises(ValueError):
                self.exercise(models)
        self.node.simulation = True
        with self.assertRaises(ValueError):
            self.exercise()
        self.lock.side_effect = BlockingIOError()
        with self.assertRaises(BlockingIOError):
            self.exercise()
        self.assertFalse(self.output.exists())
        self.factory.assert_not_called()

    def test_no_existing_file_overwritten(self):
        self.output.write_text("old", encoding="utf-8")
        with self.assertRaises(FileExistsError):
            self.exercise()
        self.assertEqual(self.output.read_text(encoding="utf-8"), "old")
        self.factory.assert_not_called()

    def test_first_round_persisted_and_engine_closed_when_node_becomes_busy(self):
        self.node.snapshot.side_effect = [({}, {}), ({}, {"private06": {"state": "busy"}})]
        with self.assertRaises(ValueError):
            self.exercise()
        self.assertEqual(len(self.read()), 3)
        self.assertTrue(self.engine.closed)
        self.assertEqual(len(self.engine.submitted), 3)


if __name__ == "__main__":
    unittest.main()
