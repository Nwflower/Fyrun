"""Host-only protocol, planning and scoring tests. No prepared guest assets."""

import tempfile
from pathlib import Path
from unittest import TestCase, mock

import bench
import macos
import results
import runner


class Protocol(TestCase):
    def setUp(self):
        self.s = {"jobs": [{"name": "git"}]}
        self.events = [
            ("FYBENCH " + s, t)
            for s, t in zip(
                ["READY", "BEGIN git", "END git", "PASS git", "DONE"], [7, 16, 25, 35, 37]
            )
        ]

    def test_boundaries_exclude_preparation_and_validation(self):
        self.assertEqual(runner.validate(self.s, self.events), {"boot": 7, "git": 9})

    def test_malformed_or_failed_never_scored(self):
        es = self.events
        for broken in (
            es[:-1],
            es + es,
            es[:2] + [es[1]] + es[2:],
            es[:3] + es[4:],
            es[:2] + [("FYBENCH END git", 16)] + es[3:],
            es[:3] + [("FYBENCH FAIL git", 31)] + es[4:],
        ):
            with self.assertRaises(ValueError):
                runner.validate(self.s, broken)

    def test_single_round_only(self):
        for engines in ["fyrun,fyrun", "nil"]:
            with self.assertRaises(ValueError):
                bench.execute(bench.parser().parse_args(["quick", "--engines", engines]))

    def test_affinity_and_background(self):
        self.assertEqual(runner.parse_affinity_mode("0xffff")[1], 65535)
        self.assertEqual(results.quality(20, {"contaminated": False}), "NOISY")
        self.assertEqual(results.quality(0, {"contaminated": True}), "NOISY")
        self.assertEqual(results.quality(2, {"contaminated": False}), "OK")

    def test_macos_milestones(self):
        es = [("load_init_program: attempting to load /sbin/launchd", 1)]
        es.extend((f"ReimsGraphics: present {n} shown, status 0 at 10", n) for n in range(2, 6))
        self.assertEqual(macos.milestones(es)["fourth_present"], 5)
        for bad in [es[:-1], es + [("panic(cpu 0)", 7)]]:
            with self.assertRaises(ValueError):
                macos.milestones(bad)

    def test_affected(self):
        self.assertIn("faults", bench.affected(["jit/tlb_banks.rs"]))
        self.assertEqual(bench.affected(["new_thing.rs"]), [])


class Baselines(TestCase):
    def test_mismatch_or_noise_excluded(self):
        base = dict(
            protocol="1", host={"mask": "0xffff"}, level="quick", fixture="abc", id="previous"
        )
        e = dict(times={"boot": 100}, status="OK", artifacts={})
        base["engines"] = {"fyrun": e}
        with tempfile.TemporaryDirectory() as t, mock.patch.object(results, "REFS", Path(t)):
            results.promote(base, "fyrun")
            for key in ["fixture", "level", "host", "protocol"]:
                self.assertIsNone(results.reference(dict(base, **{key: "other"}), "fyrun"))
            run = dict(base, id="new", engines={"fyrun": dict(e, times={"boot": 89})})
            results.comparisons(run)
            self.assertEqual(
                run["engines"]["fyrun"]["comparisons"]["fyrun"]["pairs"]["boot"]["delta_pct"], -11
            )
            e["status"] = "NOISY"
            with self.assertRaises(ValueError):
                results.promote(base, "fyrun")
            self.assertEqual(results.reference(base, "fyrun")["times"]["boot"], 100)

    def test_reference_does_not_time_again(self):
        self.assertEqual(results.classify(2.9), "flat")
        self.assertEqual(results.classify(-20), "large faster")


class Planning(TestCase):
    def args(self, *argv):
        return bench.parser().parse_args([*argv, "--affinity", "0x01"])

    def test_invalid_requests_stop_before_preparation(self):
        for argv, message in [
            (["quick", "--epoch", "3"], "rolling only"),
            (["rolling", "--only", "git"], "cannot add"),
            (["standard", "--arch", "x86_64"], "Quick only"),
            (["replay"], "without overrides"),
            (["quick", "--fixture", "abc"], "replay"),
            (["quick", "--timeout", "0"], "positive timeout"),
            (["quick", "--wait-quiet", "10"], "at least 11"),
            (["pin"], "provide --run"),
            (["compare", "--run", "bad"], "provide --run"),
        ]:
            with self.subTest(argv=argv), self.assertRaisesRegex(ValueError, message):
                bench.execute(self.args(*argv))

    def test_pin_and_compare_leave_the_source_record_unchanged(self):
        run = "20261231T102000Z-abc"
        record = dict(
            id=run, protocol="test", host={"cpu": "test", "mask": "auto"}, cores=1,
            level="quick", fixture="abc", manifest="fixture.json", cases=[],
            engines={"fyrun": dict(status="OK", times={"boot": 1})},
        )
        with (
            tempfile.TemporaryDirectory() as tmp,
            mock.patch.object(results, "RUNS", Path(tmp) / "runs"),
            mock.patch.object(results, "REFS", Path(tmp) / "refs"),
        ):
            folder = results.RUNS / run
            folder.mkdir(parents=True)
            source = folder / "result.json"
            bench.save(source, record)
            original = source.read_bytes()
            for action in ("pin", "compare"):
                self.assertEqual(bench.execute(self.args(action, "--run", run)), 0)
            self.assertEqual(results.reference(record, "fyrun")["run"], run)
            comparison = bench.load(folder / "comparison" / "result.json")
            self.assertEqual(comparison["manifest"], "../fixture.json")
            self.assertTrue((folder / "comparison" / "report.md").is_file())
            self.assertEqual(source.read_bytes(), original)

    def test_selection_and_replay(self):
        args = self.args("affected", "--changed", "jit/tlb.rs", "--level", "full")
        selected = bench.plan_run(args, None)
        self.assertEqual(selected.level, "full")
        self.assertIn("faults", selected.only)
        args = self.args("rolling", "--epoch", "0")
        engines, cycle = bench.validate_request(args)
        self.assertEqual(bench.plan_run(args, cycle).cycle, 0)
        args = self.args("replay", "--fixture", "abc")
        spec = {"level": "standard", "boot": {"version": "test"}, "jobs": [], "cores": 1}
        with (
            mock.patch.object(bench.recipes, "find", return_value=Path("abcdef")) as find,
            mock.patch.object(bench, "verify", return_value=spec),
        ):
            sealed = bench.prepare_run(args, bench.plan_run(args, None), engines)
        find.assert_called_once_with("abc")
        self.assertEqual((sealed.level, sealed.fixture), ("standard", "abcdef"))
