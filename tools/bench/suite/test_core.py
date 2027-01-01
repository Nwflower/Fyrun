import tempfile
from pathlib import Path
from unittest import TestCase, mock

import fixture
import recipes
import runner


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

    def test_process_cpu_and_structural_metrics(self):
        spec = dict(jobs=[dict(name="gcc_build")])
        cpu_events = [
            ["FYBENCH READY", 120.5],
            ["FYBENCH BEGIN gcc_build", 130.0],
            ["FYBENCH END gcc_build", 510.25],
            ["FYBENCH PASS gcc_build", 512.0],
            ["FYBENCH DONE", 515.0],
        ]
        self.assertEqual(
            runner.validate_cpu(spec, cpu_events),
            {"boot": 120.5, "gcc_build": 380.25},
        )
        stderr = (
            "[fyrun] jit_stats guest_insns=1000000000 compiled_blocks=50000 "
            "fast_tlb_hits=9900000 fast_tlb_misses=100000 slow_steps=250000 "
            "cache_flushes=2 arena_resets=1 chained_transitions=50000000 "
            "native_entries=2000000 emitted_code_bytes=25000000 compile_ms=100.0 "
            "native_retired=999750000 slow_exits=250000 tlb_invalidations=500 "
            "host_cycles=1000000000 smp_guarded_entries=0 total_ms=500.0\n"
        )
        parsed = runner.parse_jit_stats(stderr)
        metrics = runner.structural_metrics(parsed, cpu_ms=400.0)
        self.assertEqual(metrics["insns_per_entry"], 500.0)
        self.assertEqual(metrics["slow_per_1k_insns"], 0.25)
        self.assertEqual(metrics["compiled_per_1b_insns"], 50000.0)
        self.assertEqual(metrics["bytes_per_block"], 500.0)
        self.assertEqual(metrics["fast_tlb_miss_pct"], 1.0)
        self.assertEqual(metrics["arena_resets_per_1b_insns"], 1.0)
        self.assertEqual(metrics["compile_pct_of_cpu"], 25.0)
        cmd = runner.command("fyrun", dict(cores=1, memory_mib=512, cmdline="x"), "a.cpio", 60, jit_stats=True)
        self.assertIn("--emit-jit-stats", cmd)
