"""Selection contracts and host-side measurements. No VMs or benchmark timing."""

import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

import fixture
import policy
import results
import runner


class Selection(unittest.TestCase):
    def test_one_for_one_in_all_levels(self):
        pairs = [
            ("git_checkout", "git_grep"),
            ("zstd_compress", "zstd_decompress"),
            ("luajit_mandelbrot", "python_json_loads"),
            ("linux_faults", "memtester"),
        ]
        for level, count in (("quick", 9), ("standard", 12), ("full", 14)):
            fixed = fixture.describe(level, 1, [])
            names = [j["name"] for j in fixed.jobs]
            self.assertEqual(len(names), count)
            self.assertFalse({b for a, b in pairs}.intersection(names))
            self.assertNotIn("fio_verify", names)
            if level == "full":
                self.assertEqual(names[0], "python_pip_start")
                self.assertEqual(names[-1], "idle_window")
            for cycle, (old, new) in enumerate(pairs):
                with self.subTest(level=level, cycle=cycle):
                    plan = fixture.describe(level, 1, [], cycle)
                    self.assertEqual(plan.rotation, new)
                    self.assertEqual(
                        [j["name"] for j in plan.jobs], [new if n == old else n for n in names]
                    )
                    for j, k in zip(fixed.jobs, plan.jobs):
                        if j["name"] != old:
                            self.assertEqual(j, k)
                        else:
                            self.assertEqual(
                                policy.DIRECTION[j["group"]], policy.DIRECTION[k["group"]]
                            )
                    self.assertEqual(
                        policy.choose(level, [], cycle), policy.choose(level, [], cycle + 4)
                    )

    def test_reject_additions(self):
        with self.assertRaises(ValueError):
            policy.choose("full", ["git"], 0)
        for groups in (["jit", "runtime", "python"], ["memory", "cow", "faults"], ["custom"] * 3):
            with self.assertRaisesRegex(ValueError, "at most two"):
                policy.check_budget([dict(group=g) for g in groups])
        with self.assertRaisesRegex(ValueError, "dedicated"):
            fixture.describe("quick", 1, ["disk", "idle"])

    def test_micro(self):
        jobs = fixture.load(fixture.HERE / "micro.lock.json")
        self.assertEqual(len(policy.micro(jobs, [])), 11)
        with self.assertRaises(ValueError):
            policy.micro(jobs, [j["name"] for j in jobs if j["name"].startswith("mmu_")])


class Observations(unittest.TestCase):
    def test_scratch_exclusive(self):
        with tempfile.TemporaryDirectory(dir=fixture.CACHE) as d:
            cmd = []
            path = runner.attach_disk("fyrun", cmd, Path(d))
            self.assertEqual(path.stat().st_size, 64 << 20)
            self.assertEqual(cmd, ["--virtio-blk", str(path)])
            with self.assertRaises(FileExistsError):
                runner.attach_disk("qemu", [], Path(d))

    def test_idle_limits(self):
        def observed(ms=5000, ticks=100):
            return runner.idle_cpu(
                dict(cpu_samples=dict(BEGIN=dict(ms=0, ticks=100), END=dict(ms=ms, ticks=ticks))), 5
            )

        self.assertEqual(observed()["ms_per_s"], 0)
        self.assertGreater(observed(ticks=100100)["ms_per_s"], 0)
        for dt, ticks in [(1000, 150), (6100, 150), (5000, 80)]:
            with self.assertRaises(ValueError):
                observed(dt, ticks)
        with self.assertRaises(ValueError):
            runner.idle_cpu({}, 5)

    def test_sleep_not_a_speed_metric(self):
        data = dict(status="OK", times=dict(idle_window=5100, boot=100))
        r = dict(engines=dict(fyrun=data), id="new")
        with (
            patch.object(
                results,
                "reference",
                return_value=dict(run="old", times=dict(idle_window=4900, boot=125)),
            ),
            patch.object(results, "history", return_value={}),
        ):
            results.comparisons(r)
        self.assertEqual(list(data["comparisons"]["fyrun"]["pairs"]), ["boot"])
