"""Offline Linux benchmark evidence, using the same event stream as the runner."""

import sys
from copy import deepcopy
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest import TestCase, mock

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "suite"))

import bench
import fixture
import results
import runner


def observation(index, elapsed=10, *, cores=1):
    jobs = [dict(name="gemm", dimensions=[256] * 3, threads=cores), dict(name="other")]
    events = [("FYBENCH READY", 1)]
    for name, start, value in [("gemm", 2, elapsed), ("other", 1000, 500)]:
        events.extend([
            ("FYBENCH BEGIN " + name, start),
            ("FYBENCH END " + name, start + value),
            ("FYBENCH PASS " + name, start + value + 1),
        ])
    events.append(("FYBENCH DONE", 1502))
    spec = dict(jobs=jobs, cores=cores, memory_mib=1024, kernel="a" * 64, archive="b" * 64)
    data = dict(
        status="OK", times=runner.validate(spec, events), events=events,
        artifacts={"/private/fyrun": "c" * 64}, preflight=2, peak=6, rc=0,
        noise=dict(samples=4, contaminated=False, contaminated_samples=0, peak_net_background_cpu_pct=6),
        execution=dict(requested="jit", actual="jit", cache="cold", pauth="full", profiled=False),
    )
    return dict(
        protocol="fyrun-serial-1", id=f"20260101T0000{index:02}Z-abcd", level="quick",
        host=dict(cpu="test", system="Windows", logical=8, mask="0xf"),
        arch="arm64", cores=cores, fixture="d" * 64, rounds=1, warmup=False,
        guest=results.guest_identity(spec), cases=[dict(name="boot"), *jobs], engines=dict(fyrun=data),
    )


class Distribution(TestCase):
    def test_all_rejected_still_writes_reports_and_pin_requires_one_id(self):
        with TemporaryDirectory() as d, mock.patch.object(results, "RUNS", Path(d)):
            ids = []
            for i in range(2):
                record = observation(i)
                record["engines"]["fyrun"]["execution"]["actual"] = None
                ids.append(record["id"])
                fixture.save(results.RUNS / record["id"] / "result.json", record)
            with self.assertRaisesRegex(ValueError, "exactly one"):
                bench.execute(bench.parser().parse_args(["pin", "--run", *ids]))
            self.assertEqual(bench.execute(bench.parser().parse_args(["compare", "--run", *ids])), 1)
            out = results.RUNS / ids[0] / "comparison"
            summary = fixture.load(out / "distributions.json")
            self.assertEqual(summary["groups"], [])
            self.assertEqual([r["run"] for r in summary["rejected"]], ids)
            self.assertIn("unknown actual", (out / "distributions.md").read_text("utf8"))

    def test_optional_cpu_time_counts_only_measured_cases(self):
        records = [observation(i) for i in range(4)]
        data = [r["engines"]["fyrun"] for r in records]
        data[0]["cpu_times"] = dict(boot=0, gemm=3)
        data[1]["cpu_times"] = dict(gemm=7, other=float("nan"))
        data[2]["cpu_times"] = None
        summary = results.distributions(records)
        group, = summary["groups"]
        self.assertEqual(group["times"]["gemm"]["n"], 4)
        self.assertEqual(group["cpu_times"]["gemm"], dict(n=2, median=5, mad=2, min=3, max=7))
        self.assertEqual(group["cpu_times"]["boot"]["median"], 0)
        self.assertNotIn("other", group["cpu_times"])
        self.assertIn("gemm (CPU ms)", results.markdown(summary))
        self.assertNotIn("cpu_times", results.distributions(records[2:])["groups"][0])

    def test_linux_run_keeps_cpu_and_structural_metrics_alongside_execution(self):
        record = observation(0)
        record["manifest"] = "fixture.json"
        for case in record["cases"]:
            case.update(version="1", variant="adapted")
        spec = dict(
            jobs=record["cases"][1:], cores=1, memory_mib=1024, cmdline="x", kernel=fixture.IMAGE_HASH
        )
        data = record["engines"]["fyrun"]
        launch = dict(
            rc=0, noise=data["noise"], events=data["events"], event_cpu_ms=data["events"],
            process_cpu_ms=200, wall_ms=1600,
        )
        del data["execution"]
        with (
            TemporaryDirectory() as d,
            mock.patch.object(bench, "artifacts", return_value=data["artifacts"]),
            mock.patch.object(bench, "check_artifacts"),
            mock.patch.object(runner, "preflight"),
            mock.patch.object(runner, "execute", return_value=launch) as execute,
        ):
            path = Path(d)
            (path / "stderr.log").write_text(
                "[fyrun] jit_stats guest_insns=100 compile_ms=10 slow_exits=4\n"
                "[fyrun] ARM64 cpus=1 engine=jit SystemOff stop=guest\n", encoding="utf8"
            )
            bench.linux_run("fyrun", path, spec, path, 60, None, data, jit_stats=True)
            self.assertIn("--emit-jit-stats", execute.call_args.args[0])
            self.assertEqual(data["execution"]["actual"], "jit")
            self.assertEqual(data["cpu_times"]["gemm"], 10)
            self.assertEqual(data["structural"]["compile_pct_of_cpu"], 5)
            results.report(record, path)
            report = (path / "report.md").read_text("utf8")
            for label in ("CPU ms", "guest_insns=100", "compile_ms=10", "实际后端 `jit`"):
                self.assertIn(label, report)

    def test_legacy_pins_remain_readable_with_new_guest_metadata(self):
        with TemporaryDirectory() as d, mock.patch.object(results, "REFS", Path(d)):
            for path in results.PUBLIC.glob("*/*.json"):
                ref = fixture.load(path)
                with self.subTest(path=path):
                    new = dict(ref, arch=ref.get("arch", "arm64"), guest={"memory_mib": 1024})
                    self.assertEqual(results.signature(new), path.parent.name)
                    self.assertEqual(results.reference(new, ref["engine"]), ref)
            base = observation(0)
            for case in base["cases"]:
                case.update(version="1", variant="adapted")
            self.assertNotIn("arch", results.snapshot(base, "fyrun"))
            legacy = deepcopy(base)
            del legacy["arch"], legacy["guest"], legacy["engines"]["fyrun"]["execution"]
            results.promote(legacy, "fyrun")
            new = observation(1)
            results.comparisons(new)
            self.assertIn("fyrun", new["engines"]["fyrun"]["comparisons"])
            new["engines"]["fyrun"]["execution"]["profiled"] = True
            results.comparisons(new)
            self.assertEqual(new["engines"]["fyrun"]["comparisons"], {})

    def test_multi_run_compare_never_launches_and_preserves_slower_samples(self):
        with TemporaryDirectory() as d, mock.patch.object(results, "RUNS", Path(d)):
            ids = []
            for i, value in enumerate([6, 10, 80, 5]):
                record = observation(i, value)
                if i == 3:
                    record["engines"]["fyrun"]["status"] = "NOISY"
                ids.append(record["id"])
                fixture.save(Path(d) / record["id"] / "result.json", record)
            args = bench.parser().parse_args(["compare", "--run", *ids])
            self.assertEqual(bench.execute(args), 0)
            out = Path(d) / ids[0] / "comparison"
            summary = fixture.load(out / "distributions.json")
            group, = summary["groups"]
            self.assertEqual(group["times"]["gemm"], dict(n=3, median=10, min=6, max=80, mad=4))
            self.assertEqual(group["times"]["other"]["median"], 500)
            self.assertEqual(group["runs"], ids[:3])
            self.assertIn("NOISY", summary["rejected"][0]["reason"])
            raw = fixture.load(Path(d) / ids[2] / "result.json")
            self.assertEqual(raw["engines"]["fyrun"]["times"]["gemm"], 80)
            report = (out / "distributions.md").read_text("utf8")
            for label in ("gemm", "other", "NOISY", "jit", "cold", *ids):
                self.assertIn(label, report)
            self.assertNotIn("/private", report)

    def test_noise_fallback_output_failure_and_unknown_data_are_explained(self):
        records = [observation(i) for i in range(8)]
        data = [r["engines"]["fyrun"] for r in records]
        data[1]["noise"]["contaminated"] = True
        data[2]["execution"].update(requested="whp", actual="jit")
        data[3]["events"].pop(3)
        del records[4]["guest"]["kernel_sha256"]
        data[5]["execution"]["actual"] = None
        data[6]["times"]["gemm"] = 1
        data[7]["status"] = "FAILED"
        data[7]["error"] = "invalid output"
        report = results.distributions(records)
        self.assertEqual(report["groups"][0]["times"]["gemm"]["n"], 1)
        reasons = [x["reason"] for x in report["rejected"]]
        self.assertEqual(len(reasons), 7)
        fields = ["noise", "fallback", "PASS", "kernel", "actual", "timing", "invalid output"]
        for reason, field in zip(reasons, fields, strict=True):
            self.assertIn(field, reason)

    def test_incompatible_conditions_never_pool(self):
        base = observation(0)
        for key, obj, value in [
            ("mask", "host", "0x1"), ("cpu", "host", "other"), ("memory_mib", "guest", 2048),
            ("guest_sha256", "guest", "e" * 64), ("kernel_sha256", "guest", "f" * 64),
            ("workloads", "guest", {"gemm": {"dimensions": [512] * 3}}),
            ("pauth", "execution", "fast"), ("cache", "execution", "warm"),
            ("cache", "execution", "persisted"), ("profiled", "execution", True),
            ("arch", None, "x86_64"), ("fixture", None, "e" * 64),
        ]:
            with self.subTest(field=key, value=value):
                changed = observation(1)
                target = changed["engines"]["fyrun"] if obj == "execution" else changed
                (target[obj] if obj else target)[key] = value
                report = results.distributions([base, changed])
                self.assertEqual(len(report["groups"]), 2)
                self.assertIn(key, report["varying"])
        records = [observation(i, 80 // cores, cores=cores) for i, cores in enumerate([1, 4, 8])]
        report = results.distributions(records)
        self.assertEqual([g["identity"]["cores"] for g in report["groups"]], [1, 4, 8])
        self.assertEqual([g["times"]["gemm"]["median"] for g in report["groups"]], [80, 20, 10])

    def test_actual_engine_requires_execution_evidence(self):
        cmd = ["fyrun", "arm64", "--engine", "jit", "--pauth", "full"]
        selected = "[fyrun] ARM64 requested_engine=jit selected_engine=jit simd_cap=Avx2 restore=false\n"
        info = runner.execution("fyrun", {}, cmd, selected)
        self.assertIsNone(info["actual"])
        self.assertFalse(info["profiled"])
        for flag in ("--emit-jit-stats", "--jit-stats"):
            self.assertTrue(runner.execution("fyrun", {}, [*cmd, flag], selected)["profiled"])
        stats = (
            "[fyrun] jit_stats guest_insns=123 compile_ms=0.625000 native_retired=100 slow_exits=5\n"
            "[fyrun] exit_profile total=7 wfi_ms=0.000 buckets=none\n"
        )
        end = "[fyrun] ARM64 cpus=1 engine=jit SystemOff PL011=13 matched=false stop=guest\n"
        info = runner.execution("fyrun", {}, cmd, selected + stats + end)
        self.assertEqual((info["requested"], info["actual"], info["pauth"]), ("jit", "jit", "full"))
        self.assertTrue(info["profiled"])
        self.assertEqual(info["compile_ms"], 0.625)
        self.assertEqual(info["slow_exits"], 5)
        self.assertEqual(info["exit_count"], 7)
        record = observation(1)
        record["engines"]["fyrun"]["execution"] = info
        second = deepcopy(record)
        second["id"] = "next"
        del second["engines"]["fyrun"]["execution"]["compile_ms"]
        group, = results.distributions([record, second])["groups"]
        self.assertEqual(group["metrics"]["compile_ms"]["n"], 1)
        self.assertEqual(group["metrics"]["exit_count"]["median"], 7)
        self.assertEqual(group["times"]["gemm"]["n"], 2)
        evidence = "[fyrun] ARM64 actual_engine=whp partition=created blocks=5 hardware_retired=14\n"
        self.assertEqual(runner.execution("fyrun", {}, cmd, evidence)["actual"], "whp")
        self.assertIsNone(runner.execution("fyrun", {}, cmd, evidence + end)["actual"])
        partial = runner.execution("fyrun", {}, cmd, "[fyrun] jit_stats slow_exits=0\n" + end)
        self.assertNotIn("compile_ms", partial)
        self.assertEqual(partial["slow_exits"], 0)

    def test_boot_only_and_missing_evidence(self):
        boot = observation(0)
        boot["guest"] = results.guest_identity(dict(
            jobs=[], memory_mib=1024, kernel="a" * 64, archive="b" * 64,
        ))
        boot["cases"] = boot["cases"][:1]
        boot["engines"]["fyrun"].update(
            times={"boot": 2}, events=[("FYBENCH READY", 2), ("FYBENCH DONE", 3)]
        )
        self.assertEqual(results.distributions([boot])["groups"][0]["times"]["boot"]["median"], 2)
        with self.assertRaisesRegex(ValueError, "duplicate run"):
            results.distributions([boot, boot])
        for field in ("execution", "noise", "events", "times", "artifacts"):
            with self.subTest(field=field):
                data = observation(1)
                data["engines"]["fyrun"][field] = None
                report = results.distributions([data])
                self.assertEqual(report["groups"], [])
                self.assertTrue(report["rejected"][0]["reason"])

    def test_new_measurements_do_not_mix_with_legacy_or_profiled_runs(self):
        legacy = observation(0)
        del legacy["guest"]
        del legacy["engines"]["fyrun"]["execution"]
        profiled = observation(1)
        profiled["engines"]["fyrun"]["execution"].update(profiled=True, slow_exits=0)
        summary = results.distributions([legacy, profiled, observation(2)])
        self.assertEqual(len(summary["groups"]), 2)
        self.assertEqual(summary["groups"][0]["metrics"]["slow_exits"]["median"], 0)
        self.assertIn("unknown", summary["rejected"][0]["reason"])

    def test_inherited_cpu_set_is_recorded(self):
        mask = runner.host(None)["mask"]
        self.assertGreater(int(mask, 16), 0)
        self.assertEqual(runner.host(3)["mask"], "0x3")

    def test_x86_shutdown_qemu_accel_and_unverified_adapter(self):
        spec = dict(arch="x86_64")
        self.assertIsNone(runner.execution("fyrun", spec, [], "")["actual"])
        x86 = runner.execution("fyrun", spec, [], "[fyrun] Q35 Shutdown")
        self.assertEqual(x86["actual"], x86["requested"])
        self.assertIn(x86["actual"], ("whp", "kvm"))
        qemu = runner.execution("qemu", {}, ["-accel", "tcg,thread=multi"], "")
        self.assertEqual((qemu["actual"], qemu["pauth"]), ("tcg", "qarma5"))
        record = observation(0)
        other = deepcopy(record["engines"]["fyrun"])
        other["execution"] = runner.execution("rootstock", {}, [], "")
        record["engines"]["rootstock"] = other
        with TemporaryDirectory() as d, mock.patch.object(results, "REFS", Path(d)):
            with self.assertRaisesRegex(ValueError, "unknown actual"):
                results.promote(record, "fyrun", "rootstock")
            self.assertFalse(results.reference_path(record, "fyrun").exists())

    def test_incomplete_sampling_and_contradictory_metadata(self):
        records = [observation(i) for i in range(9)]
        data = [r["engines"]["fyrun"] for r in records]
        data[0]["noise"]["samples"] = None
        data[1]["noise"]["peak_net_background_cpu_pct"] = None
        data[2]["execution"].update(profiled=True, compile_ms=float("nan"))
        data[3]["execution"].update(requested="auto", fallback="missing hardware")
        records[4]["warmup"] = True
        records[5]["cores"] = 0
        records[6]["engines"] = None
        records[7]["cases"][1].pop("name")
        data[8]["artifacts"]["monitor"] = None
        result = results.distributions(records)
        self.assertEqual(result["groups"], [])
        self.assertEqual(len(result["rejected"]), len(records))

    def test_incompatible_pinned_baseline_and_history(self):
        base, new = observation(0), observation(1)
        for row in (base, new):
            for case in row["cases"]:
                case.update(version="1", variant="adapted")
        with (
            TemporaryDirectory() as d,
            mock.patch.object(results, "RUNS", Path(d) / "runs"),
            mock.patch.object(results, "REFS", Path(d) / "refs"),
        ):
            results.promote(base, "fyrun")
            snap = results.reference(new, "fyrun")
            self.assertEqual(snap["execution"]["actual"], "jit")
            self.assertEqual(snap["guest"]["kernel_sha256"], "a" * 64)
            for i in range(3):
                record = dict(base, id=f"0{i}")
                fixture.save(results.RUNS / record["id"] / "result.json", record)
            self.assertEqual(results.history(new, "fyrun")["gemm"]["n"], 3)
            new["engines"]["fyrun"]["execution"]["cache"] = "persisted"
            results.comparisons(new)
            self.assertEqual(new["engines"]["fyrun"]["comparisons"], {})
            self.assertEqual(new["engines"]["fyrun"]["history"], {})
            new["engines"]["fyrun"]["execution"]["actual"] = "interp"
            with self.assertRaisesRegex(ValueError, "fallback"):
                results.promote(new, "fyrun")
