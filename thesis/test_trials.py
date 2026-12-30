"""Exercise the real scheduler against in-memory fixtures. No model or GPU is needed."""
from contextlib import nullcontext, redirect_stdout
import csv
import io
import json
from pathlib import Path
import tempfile
import time
import unittest
from unittest.mock import patch

if __package__:
    from . import trials
else:
    import trials


class FixtureNode:
    simulation = False

    def __init__(self, home):
        self.home = home
        self.lab = {"bin": __file__}
        self.models = ["small", "large"]
        self.required = {"small": 1400, "large": 2500}
        self.items = {}
        self.next_id = 0

    def snapshot(self):
        used = sum(i["mib"] for i in self.items.values())
        return dict(name="fixture", total_mib=16384, free_mib=16384-used), self.items.copy()

    def unload(self, model):
        del self.items[model]

    def prewarm(self, model):
        self.next_id += 1
        self.items[model] = dict(state="idle", used=0, mib=1401 if model == "small" else 2501,
                                 id=f"private-instance-{self.next_id}",
                                 load_ms=10 if model == "small" else 80, slots=1)

    def infer(self, model, task_id, prompt):
        if model not in self.items:
            self.prewarm(model)
        time.sleep(.001)
        return dict(instance=self.items[model]["id"], answer="private-text",
                    generation_ms=1, input_tokens=10, output_tokens=None)


class TrialTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.home = Path(directory.name) / "lab"
        self.home.mkdir()
        self.out = self.home.parent / "trials"

    def test_rotates_order_and_first_place(self):
        self.assertEqual(list(trials.order(3)), [
            (1, "fifo"), (1, "warm"), (1, "cost"),
            (2, "warm"), (2, "cost"), (2, "fifo"),
            (3, "cost"), (3, "fifo"), (3, "warm")])

    def test_reserved_directories_and_existing_output_are_untouched(self):
        with patch.object(trials.setup_lab, "load_lab"), patch.object(trials.setup_lab, "safe_dir"):
            with self.assertRaises(ValueError):
                trials.isolated(self.home, self.home / "data")
            for name in ("network.json", "platform-data", "demo-data"):
                with self.subTest(name=name):
                    folder = self.home / name
                    folder.mkdir()
                    with self.assertRaises(ValueError):
                        trials.isolated(self.home, self.out)
                    folder.rmdir()
            self.assertFalse(self.out.exists())
            trials.isolated(self.home, self.out)
            with self.assertRaises(FileExistsError):
                trials.isolated(self.home, self.out)

    def test_refuses_unknown_or_busy_models_and_simulators(self):
        node = FixtureNode(self.home)
        with self.assertRaises(ValueError):
            trials.check_node(node, node.models)
        with patch.object(trials, "LocalNode", FixtureNode):
            node.simulation = True
            with self.assertRaises(ValueError):
                trials.check_node(node, node.models)
            node.simulation = False
            with self.assertRaises(ValueError):
                trials.check_node(node, ["small", "small"])
            node.prewarm("small")
            node.items["small"]["used"] = 1
            with self.assertRaises(ValueError):
                trials.empty_node(node, node.models)
            self.assertIn("small", node.items)
            node.items["small"]["used"] = 0
            with self.assertRaises(ValueError):
                trials.empty_node(node, ["large"])
            self.assertIn("small", node.items)

    def test_identical_arrivals_different_decisions_and_anonymous_output(self):
        plan = dict(context_tokens=2048, output_tokens=128, parallel_slots=1,
                    gpu_layers=999, cpu_threads=4, model_sha256="c"*64)
        with (patch.object(trials, "LocalNode", FixtureNode),
              patch.object(trials.setup_lab, "locked", return_value=nullcontext()),
              patch.object(trials, "own_node", return_value=nullcontext()),
              patch.object(trials.setup_lab, "load_lab"),
              patch.object(trials.setup_lab, "safe_dir"),
              patch.object(trials.setup_lab, "read_private", return_value=plan),
              redirect_stdout(io.StringIO())):
            self.assertEqual(trials.run(self.home, ["small", "large"], 3200, 1, self.out), 0)
        with (self.out / "tasks.csv").open(encoding="utf-8", newline="") as file:
            rows = list(csv.DictReader(file))
        self.assertEqual(len(rows), 18)
        patterns = {"fifo": "221122", "warm": "222211", "cost": "112222"}
        for policy, expected in patterns.items():
            selected = [r for r in rows if r["policy"] == policy]
            self.assertEqual(tuple(r["model"] for r in selected), trials.PATTERN)
            self.assertTrue(all(r["initial_free_mib"] == "16384" for r in selected))
            self.assertTrue(all(r["output_tokens"] == "" for r in selected))
            selected.sort(key=lambda r: int(r["dispatch_order"]))
            self.assertEqual("".join(r["model"][-1] for r in selected), expected)
        def read(name):
            return json.loads((self.out / name).read_text(encoding="utf-8"))
        self.assertEqual(read("metadata.json")["calibration"]["M2"]["estimated_mib"], 2500)
        self.assertEqual(read("metadata.json")["calibration"]["M2"]["reserved_mib"], 2501)
        summary = read("summary.json")["policies"]
        self.assertEqual([r["evictions"] for r in summary], [2, 1, 1])
        self.assertEqual([r["cold"] for r in summary], [3, 2, 2])
        self.assertTrue(all(r["peak_used_mib"] == 2501 for r in summary))
        for trace in read("decisions.json"):
            self.assertEqual(len(trace["tasks"]), 6)
            self.assertGreaterEqual(len(trace["gpu_samples"]), 8)
            self.assertTrue(all(t["events"][-1]["stage"] == "finish" for t in trace["tasks"]))
        for path in self.out.iterdir():
            body = path.read_text(encoding="utf-8")
            for secret in ("private-text", "private-instance", str(self.home), "gpu_uuid"):
                self.assertNotIn(secret, body)
        from thesis import publish_trials
        with patch.object(publish_trials.setup_lab, "read_private",
                          side_effect=lambda p: json.loads(p.read_text(encoding="utf-8"))):
            actual = publish_trials.build(self.out, ["Tiny", "Big"])
            self.assertEqual(actual["batches"][1]["sequence"], ["M2"]*4 + ["M1"]*2)
            self.assertNotIn("prompt", actual)
            self.assertEqual(actual["model_labels"], {"M1": "Tiny", "M2": "Big"})
            csvfile = self.out / "tasks.csv"
            csvfile.write_text(csvfile.read_text().replace("succeeded", "failed", 1))
            with self.assertRaises(ValueError):
                publish_trials.build(self.out)

    def test_summary_only_uses_measured_successes_and_distinct_batches(self):
        template = dict(policy="warm", warm=True, load_ms=0, evictions=0,
                        state="succeeded", batch_elapsed_ms=1000, batch_peak_used_mib=1500)
        rows = [dict(template, wait_ms=i, total_ms=i+2, round=i//10+1) for i in range(20)]
        rows.append(dict(template, wait_ms=999, total_ms=1000, round=2))
        rows[-1].update(state="expired", evictions=1)
        summary = trials.summarize(rows, "warm")
        self.assertEqual(summary["succeeded"], 20)
        self.assertEqual(summary["throughput_rps"], 10)
        self.assertEqual(summary["p95_wait_ms"], 18)
        self.assertEqual(summary["evictions"], 1)
        self.assertIsNone(trials.summarize(rows[-1:], "warm")["mean_wait_ms"])


if __name__ == "__main__":
    unittest.main()
