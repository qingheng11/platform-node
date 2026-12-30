"""单卡排队策略与离线实验的约束测试，无需 GPU。"""

import csv
from pathlib import Path
from tempfile import TemporaryDirectory
import unittest

if __package__:
    from . import experiment
    from .scheduling import POLICIES, Job, Resident, choose
else:
    import experiment
    from scheduling import POLICIES, Job, Resident, choose


class SchedulingTest(unittest.TestCase):
    def setUp(self):
        self.older = Job("1", "A", "large", 0)
        self.newer = Job("2", "B", "small", 1)
        self.pair = [self.older, self.newer]

    def test_fifo_serializes_head_and_never_runs_future_work(self):
        self.assertIsNone(choose([self.newer], [], now=0))
        pool = [Resident("large", 4000, busy=1), Resident("small", 1000)]
        self.assertIsNone(choose(self.pair[::-1], pool, now=5, policy="fifo"))
        for policy in ("warm", "cost"):
            decision = choose(self.pair, pool, now=5, policy=policy)
            self.assertEqual(decision.job, self.newer)
            self.assertTrue(decision.warm)
            self.assertFalse(decision.evict)

    def test_wait_protection_does_not_evict_busy_or_jump_ahead(self):
        for policy in ("warm", "cost"):
            for busy in (0, 1):
                pool = [Resident("small", 1024, busy=busy, slots=2)]
                args = dict(policy=policy, max_wait=10, required_mib={"large": 4096},
                            free_mib=3072, load_seconds={"large": 20})
                early = choose(self.pair, pool, now=9.99, **args)
                self.assertEqual(early.job, self.newer)
                self.assertEqual(early.evict, ())
                protected = choose(self.pair, pool, now=10, **args)
                if busy:
                    self.assertIsNone(protected)
                else:
                    self.assertEqual(protected.job, self.older)
                    self.assertEqual(protected.evict, ("small",))

    def test_load_history_and_age_both_change_decisions(self):
        costs = {"large": 8, "small": 2}
        self.assertEqual(choose(self.pair, [], now=2, load_seconds=costs).job, self.newer)
        self.assertEqual(choose(self.pair, [], now=2, policy="warm").job, self.older)
        delayed = Job("3", "B", "small", 7)
        result = choose([self.older, delayed], [], now=8, load_seconds=costs)
        self.assertEqual(result.job, self.older)

    def test_busy_pinned_and_unmeasured_never_reclaimed(self):
        pool = [Resident("B", 1000, busy=1), Resident("C", 1000, evictable=False),
                Resident("D", None), Resident("E", 900), Resident("F", 500)]
        for policy in POLICIES:
            args = dict(now=11, free_mib=100, required_mib={"large": 1300}, policy=policy)
            choice = choose([self.older], pool, reserve_mib=200, **args)
            self.assertEqual(set(choice.evict), {"E", "F"})
            self.assertIsNone(choose([self.older], pool, reserve_mib=201, **args))

    def test_unknown_size_defers_admission_without_eviction(self):
        for free, needs in ((None, {"large": 500}), (50, {})):
            selected = choose([self.older], [Resident("small", 512)],
                              now=1, free_mib=free, required_mib=needs)
            self.assertFalse(selected.warm)
            self.assertEqual(selected.evict, ())

    def test_eviction_trades_recency_against_reload_cost(self):
        pool = [Resident("expensive", 2048, last_used=1),
                Resident("cheap", 2048, last_used=5)]
        args = dict(now=15, free_mib=0, required_mib={"large": 2048},
                    load_seconds={"expensive": 12, "cheap": 1})
        self.assertEqual(choose([self.older], pool, policy="warm", **args).evict,
                         ("expensive",))
        self.assertEqual(choose([self.older], pool, policy="cost", **args).evict,
                         ("cheap",))

    def test_eviction_avoids_redundant_unloads(self):
        pool = [Resident("X", 1024), Resident("Y", 2048)]
        choice = choose([self.older], pool, now=5, required_mib={"large": 2048},
                        free_mib=0, load_seconds={"X": 1, "Y": 10})
        self.assertEqual(choice.evict, ("Y",))

    def test_unavailable_instance_does_not_trigger_duplicate_load(self):
        pool = [Resident("large", 1024, busy=1, slots=1, evictable=False)]
        self.assertIsNone(choose([self.older], pool, now=1, free_mib=8192))

    def test_waiting_model_is_retained_if_an_alternative_can_be_reclaimed(self):
        pool = [Resident("small", 1024, last_used=1), Resident("unused", 1024, last_used=2)]
        for policy in POLICIES:
            options = dict(policy=policy, now=31, free_mib=0, reserve_mib=128,
                           load_seconds={"small": 1, "unused": 2})
            choice = choose(self.pair, pool, required_mib={"large": 896}, **options)
            self.assertEqual(choice.job, self.older)
            self.assertEqual(choice.evict, ("unused",))
            self.assertIn("预留 128 MiB", choice.reason)
            # A waiting model is a soft preference. Keep the head moving.
            choice = choose(self.pair, pool, required_mib={"large": 897}, **options)
            self.assertEqual(choice.evict, ("unused", "small"))


class SimulationTest(unittest.TestCase):
    def test_reproducible_traces_preserve_workload_and_memory_bound(self):
        for scenario in experiment.SCENARIOS:
            workload = experiment.workload(scenario)
            expected = [(j.job_id, j.user, j.model, j.arrived) for j in workload]
            for policy in POLICIES:
                rows = experiment.simulate(policy, scenario)
                self.assertEqual(rows, experiment.simulate(policy, scenario))
                observed = [(r["job"], r["user"], r["model"], r["arrival_s"]) for r in rows]
                self.assertCountEqual(expected, observed)
                pool = set()
                for row in rows:
                    self.assertEqual(row["source"], "simulation")
                    if row["status"] == "timeout":
                        self.assertEqual(row["queue_wait_s"], experiment.TIMEOUT_S)
                        continue
                    self.assertEqual(row["load_s"] == 0, row["model"] in pool)
                    if row["evicted"]:
                        for victim in row["evicted"].split(","):
                            pool.remove(victim)
                    pool.add(row["model"])
                    self.assertLessEqual(sum(experiment.SIZE_MIB[m] for m in pool)
                                         + experiment.RESERVE_MIB, experiment.CAPACITY_MIB)
                    self.assertEqual(row["finish_s"], row["arrival_s"] + row["queue_wait_s"]
                                     + row["load_s"] + experiment.SERVICE_S)

    def test_summary_includes_timeouts_and_labeled_csv(self):
        rows = experiment.simulate("fifo", "burst")
        out = experiment.summarize(rows)
        completed = sum(r["status"] == "completed" for r in rows)
        self.assertEqual(out["timeouts"] + completed, len(rows))
        self.assertEqual(out["completion_pct"], round(100 * completed / len(rows), 2))
        self.assertAlmostEqual(out["mean_queue_wait_s"],
                               sum(r["queue_wait_s"] for r in rows) / len(rows), places=3)
        self.assertAlmostEqual(out["throughput_req_s"],
                               completed / max(r["finish_s"] for r in rows), places=5)
        with TemporaryDirectory() as folder:
            path = Path(folder) / "simulation.csv"
            experiment.write_csv(path, [out])
            with path.open(encoding="utf-8", newline="") as f:
                self.assertEqual(list(csv.DictReader(f)), [{k: str(v) for k, v in out.items()}])


if __name__ == "__main__":
    unittest.main()
