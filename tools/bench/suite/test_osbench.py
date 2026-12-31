import unittest
from pathlib import Path
from tempfile import TemporaryDirectory

from fixture import Plan
from workloads import osbench


class OsbenchTests(unittest.TestCase):
    def test_single_run_profiles(self):
        for level, size, tasks in [("quick", 64, 8), ("standard", 1024, 32), ("full", 4096, 128)]:
            plan = Plan(level, 1)
            osbench.register(plan)
            self.assertEqual([j["name"] for j in plan.jobs], ["hackbench_pipe", "memtester"])
            self.assertIn(f"{tasks} tasks", plan.jobs[0]["check"])
            self.assertIn(f"{size}K 1 ", plan.jobs[1]["run"])
            self.assertIn(f"{size * 1024} bytes", plan.jobs[1]["check"])
            for job in plan.jobs:
                self.assertEqual(job["variant"], "upstream")
                self.assertTrue(job["source"].startswith("https://"))
                self.assertEqual(len(job["run"].splitlines()), 1)

    def test_select_and_validate(self):
        plan = Plan("quick", 4, ["memory"])
        osbench.register(plan)
        self.assertEqual([job["group"] for job in plan.jobs], ["memory"])
        self.assertNotIn("bench/hackbench", plan.files)
        with TemporaryDirectory(dir=plan.cache / "osbench") as d:
            plan.cache = Path(d)
            path = plan.cache / "osbench" / "memtester"
            path.parent.mkdir()
            path.write_bytes(plan.files["bench/memtester"][1] + b"bad")
            with self.assertRaises(ValueError):
                osbench.register(plan)

    def test_other_groups_load_no_data(self):
        plan = Plan("full", 4, ["git"])
        osbench.register(plan)
        self.assertFalse(plan.jobs or plan.files)


if __name__ == "__main__":
    unittest.main()
