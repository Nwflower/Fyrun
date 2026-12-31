import tempfile
from pathlib import Path
from unittest import TestCase, mock

import bench
import fixture
import macos
import recipes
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


class Fixtures(TestCase):
    def test_recipe_and_required_sources(self):
        p = recipes.recipe(fixture.HERE / "examples/sqlite-cli.json", "quick", 1)
        self.assertEqual([x["name"] for x in p.jobs], ["sqlite_cli_smoke"])
        for name, src in [
            ("other", "bad"),
            ("sqlite_cli_smoke", "https://example.com"),
            ("bad/slash", "https://example.com"),
        ]:
            with self.assertRaises(ValueError):
                p.case(
                    name, "echo", source=src, check="test -s out", version="1", variant="upstream"
                )
        with self.assertRaises(ValueError):
            p.file("/../etc/foo", b"")

    def test_immutable_guest(self):
        with (
            tempfile.TemporaryDirectory() as t,
            mock.patch.object(fixture, "HERE", Path(t)),
            mock.patch.object(fixture, "DATA", Path(t)),
        ):
            (Path(t) / "guest.sh").write_text("exit 0")
            (Path(t) / "packages.lock.json").write_text("{}")
            with mock.patch.object(fixture, "add_packages", return_value={}):
                d = fixture.seal(fixture.Plan("quick", 1, ["boot"]))
                self.assertEqual(fixture.verify(d)["cores"], 1)
                (d / "guest.cpio").write_bytes(b"tampered")
                with self.assertRaises(ValueError):
                    fixture.verify(d)

    def test_same_fixture_for_all_engines(self):
        s = dict(cores=4, memory_mib=1024, cmdline="same")
        for e in ["fyrun", "rootstock", "qemu"]:
            a = runner.command(e, s, "input.cpio", 90)
            for token in ["same", "input.cpio", "4", str(fixture.IMAGE)]:
                self.assertIn(token, a)

    def test_workload_selection(self):
        p = fixture.describe("quick", 1, ["process", "sqlite"])
        self.assertEqual([j["name"] for j in p.jobs], ["sqlite_main", "hackbench_pipe"])
        with self.assertRaises(ValueError):
            fixture.describe("quick", 1, ["busybox"])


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
