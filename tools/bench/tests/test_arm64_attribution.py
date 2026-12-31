"""Deterministic unit tests for arm64_attribution.py & arm64_attribution_exec.py (< 1s)."""
from contextlib import nullcontext, redirect_stderr, redirect_stdout
import io
import json
from pathlib import Path
import sys
import tempfile
import unittest
from unittest import mock as umock

HERE = Path(__file__).resolve().parents[1]
if str(HERE) not in sys.path:
    sys.path.insert(0, str(HERE))

import arm64_attribution as attr
import arm64_attribution_exec as aexec
from schema import ALPINE_RESULT

ORACLE_DIR = HERE.parents[1] / ".debug" / "oracle"
REIMS_MINIMAL_STDERR = (
    "[fyrun] ARM64 cpus=1 engine=jit SystemOff PL011=27 matched=false stop=guest\n"
)
REIMS_STATS_STDERR = (
    REIMS_MINIMAL_STDERR
    + "[fyrun] jit_stats guest_insns=2000000 native_retired=1999000 slow_exits=1000 "
    "fast_tlb_hits=900000 fast_tlb_misses=100000 native_entries=40000 "
    "chained_transitions=160000 compiled_blocks=500 tlb_invalidations=20 "
    "cache_flushes=1 arena_resets=0 emitted_code_bytes=8000000 host_cycles=5000000 "
    "smp_guarded_entries=10000 compile_ms=15.0 total_ms=150.0\n"
)


class MockExecutor:
    """Deterministic mock capturing exact execution order without spawning subprocesses."""

    def __init__(self, timings_by_arm, alpine_6phase=True, bad_uart=False, with_stats=True):
        self.timings = {k: list(v) for k, v in timings_by_arm.items()}
        self.alpine_6phase = alpine_6phase
        self.bad_uart = bad_uart
        self.with_stats = with_stats
        self.calls = []
        self.logs = []

    def run(self, engine, cmd, serial_log=None):
        exe = Path(cmd[0]).name
        arm = "qemu" if engine == "qemu" else ("baseline" if "base" in exe else "candidate")
        elapsed = self.timings[arm].pop(0)
        self.calls.append((arm, engine, cmd))
        if serial_log is not None:
            self.logs.append(Path(serial_log))
        is_alpine = "--initrd" in cmd or "-initrd" in cmd
        if is_alpine:
            cores = cmd[cmd.index("--cpus") + 1] if "--cpus" in cmd else cmd[cmd.index("-smp") + 1]
            if self.alpine_6phase:
                events = [
                    ("boot noise\n", 10.0),
                    (f"MARK_BOOT {attr.ALPINE_RELEASE}\n", elapsed * 0.20),
                    (f"MARK_INIT {cores}\n", elapsed * 0.30),
                    ("MARK_FORK_EXEC 120\n", elapsed * 0.55),
                    ("MARK_AWK 50005000\n", elapsed * 0.70),
                    (f"MARK_PIPELINE {attr.ALPINE_DIGEST}  -\n", elapsed * 0.95),
                    (f"MARK_DONE {ALPINE_RESULT}\n", elapsed * 0.96),
                ]
            else:
                events = [
                    (f"MARK_BOOT {attr.ALPINE_RELEASE}\n", elapsed * 0.20),
                    (f"MARK_BEGIN {cores}\n", elapsed * 0.30),
                    (f"MARK_DONE {ALPINE_RESULT}\n", elapsed * 0.95),
                ]
        else:
            tail = "DONE" if self.bad_uart else "DONE\n"
            events = [("SUM=0000000000000000\n", elapsed * 0.98), (tail, elapsed * 0.99)]
        stderr = "" if engine == "qemu" else (
            REIMS_STATS_STDERR if self.with_stats else REIMS_MINIMAL_STDERR
        )
        return attr.RunCapture(engine, list(cmd), 0, elapsed, events, stderr, False)


class AttributionUnitTests(unittest.TestCase):
    def setUp(self):
        ORACLE_DIR.mkdir(parents=True, exist_ok=True)
        temp = tempfile.TemporaryDirectory(dir=ORACLE_DIR)
        self.addCleanup(temp.cleanup)
        self.tmp = Path(temp.name)

    def test_pinned_anchor_reuses_r3_without_qemu(self):
        specs = attr.build_catalog("core7", ["zero_page:dc-zva"])
        path = self.tmp / "pinned.json"
        row = dict(workload=specs[0].name, cores=1, qemu_anchor_ms=90)
        saved = dict(schema_version=1, suite="phase-r3-ab", pauth_policy="FullQarma5", workloads=[row])
        path.write_text(json.dumps(saved), encoding="utf-8")
        (self.tmp / "zero_page_dc-zva-Reims.img").write_bytes(b"reims")
        mock = MockExecutor({"baseline": [50, 52], "candidate": [44, 46]})
        report, plan = attr.run_ab_suite(
            "base", "cand", "a", "b", ["R6"], specs, qemu_anchor=path,
            baremetal_dir=self.tmp, executor=mock,
        )
        self.assertEqual([p["arm"] for p in plan], ["baseline", "candidate", "candidate", "baseline"])
        self.assertEqual(report["workloads"][0]["candidate_vs_qemu"], 2)
        self.assertIn("| 90.00 | 2.000x |", attr.render_markdown(report))
        self.assertIn("version unrecorded", attr.render_markdown(report))
        self.assertEqual(len(mock.calls), 4)
        for change in (
            {"pauth_policy": "ImpdefFast"}, {"qemu_version": "11.1.9"}, {"qemu_accel": "kvm"},
            {"workloads": [row, row]}, {"workloads": [dict(row, cores=2)]}, {"workloads": []},
            *({"workloads": [dict(row, qemu_anchor_ms=x)]} for x in (0, -1, float("nan"), True, None)),
        ):
            path.write_text(json.dumps(saved | change), encoding="utf-8")
            with self.subTest(change=change), self.assertRaises(ValueError):
                attr.run_ab_suite("base", "cand", "a", "b", ["R6"], specs, qemu_anchor=path,
                                  baremetal_dir=self.tmp, executor=mock)
        self.assertEqual(len(mock.calls), 4)
        saved["qemu_version"] = "QEMU emulator version 11.1.90"
        path.write_text(json.dumps(saved), encoding="utf-8")
        args = ["--baseline", "base", "--candidate", "cand", "--qemu-anchor", str(path),
                "--workloads", specs[0].name, "--out-dir", str(self.tmp), "--dry-run"]
        with redirect_stdout(io.StringIO()), redirect_stderr(io.StringIO()) as err:
            self.assertEqual(attr.main(args), 0)
            self.assertEqual(attr.main([*args, "--policy", "ImpdefFast"]), 1)
            self.assertIn("pauth_policy", err.getvalue())
            self.assertEqual(attr.main([*args, "--tag", "pinned"]), 1)
            with self.assertRaises(SystemExit):
                attr.main([*args, "--qemu", "qemu"])

    def test_live_anchor_median_roundtrips(self):
        specs = attr.build_catalog("core7", ["zero_page:dc-zva"])
        for arm in ("Reims", "Qemu"):
            (self.tmp / f"zero_page_dc-zva-{arm}.img").write_bytes(b"image")
        mock = MockExecutor({"baseline": [30, 31, 32], "candidate": [20, 21, 22], "qemu": [55, 99, 42]})
        report, _ = attr.run_ab_suite(
            "base", "cand", "a", "b", ["R6"], specs, rounds=3, qemu_bin="qemu",
            baremetal_dir=self.tmp, executor=mock,
        )
        path = self.tmp / "live.json"
        path.write_text(json.dumps(report), encoding="utf-8")
        anchors, _ = attr.load_qemu_anchor(path, "FullQarma5", specs)
        self.assertEqual(anchors[(specs[0].name, 1)], 55)

    def test_missing_telemetry_honesty_and_require_flag(self):
        specs = attr.build_catalog("core7", ["zero_page:dc-zva"])
        (self.tmp / "zero_page_dc-zva-Reims.img").write_bytes(b"reims")
        mock = MockExecutor({"baseline": [42.0, 44.0], "candidate": [38.0, 40.0]}, with_stats=False)
        report, _ = attr.run_ab_suite(
            Path("fyrun-base.exe"), Path("fyrun-cand.exe"),
            "j42b", "r1", ["R1-tlb"], specs, rounds=2,
            baremetal_dir=self.tmp, executor=mock, stage_dir=self.tmp,
        )
        self.assertEqual(report["telemetry"], "absent")
        self.assertEqual(report["pauth_policy"], "FullQarma5")
        row = report["workloads"][0]
        self.assertIsNone(row["candidate_counters"])
        self.assertIsNone(row["candidate_metrics"])
        self.assertIsNone(row["candidate_phases"])
        md = attr.render_markdown(report)
        self.assertIn("- **Telemetry**: `absent`", md)
        self.assertIn("- **PAuth Policy**: `FullQarma5`", md)
        self.assertNotIn("Per-1M Guest Instruction Attribution", md)

        # --require-telemetry fails loudly when jit_stats is absent.
        mock2 = MockExecutor({"baseline": [42.0], "candidate": [38.0]}, with_stats=False)
        with self.assertRaisesRegex(RuntimeError, "missing jit_stats"):
            attr.run_ab_suite(
                Path("fyrun-base.exe"), Path("fyrun-cand.exe"),
                "j42b", "r1", ["R1"], specs, rounds=1,
                baremetal_dir=self.tmp, executor=mock2, stage_dir=self.tmp,
                require_telemetry=True,
            )

    def test_per_million_optional_fields_and_full_metrics(self):
        partial = attr.compute_per_million({"guest_insns": 1000, "chained_transitions": 50})
        self.assertIsNone(partial["chained_block_ratio"])
        self.assertIsNone(partial["compile_ms_share"])
        self.assertIsNone(partial["smp_guarded_ratio"])
        counters = attr.parse_reims_stderr(REIMS_STATS_STDERR)
        metrics = attr.compute_per_million(counters)
        self.assertAlmostEqual(metrics["slow_exits_per_m"], 500.0)
        self.assertAlmostEqual(metrics["fast_tlb_hit_rate"], 0.9)
        self.assertAlmostEqual(metrics["chained_block_ratio"], 0.8)
        self.assertAlmostEqual(metrics["compile_ms_share"], 0.1)
        self.assertAlmostEqual(metrics["code_bytes_per_guest_insn"], 4.0)
        self.assertAlmostEqual(metrics["host_cycles_per_guest_insn"], 2.5)
        self.assertAlmostEqual(metrics["smp_guarded_ratio"], 0.25)

    def test_separate_reims_qemu_images_and_windows_safe_logs(self):
        specs = attr.build_catalog("core7", ["zero_page:dc-zva"])
        reims_img = self.tmp / "zero_page_dc-zva-Reims.img"
        qemu_img = self.tmp / "zero_page_dc-zva-Qemu.img"
        reims_img.write_bytes(b"reims")
        # Missing -Qemu.img must fail closed rather than passing -Reims.img to QEMU!
        mock_missing = MockExecutor({"baseline": [40.0], "candidate": [38.0], "qemu": [90.0]})
        with self.assertRaisesRegex(FileNotFoundError, "Qemu bare-metal image"):
            attr.run_ab_suite(
                Path("fyrun-base.exe"), Path("fyrun-cand.exe"),
                "a", "b", ["R1"], specs, rounds=1,
                qemu_bin=Path("qemu-system-aarch64.exe"),
                baremetal_dir=self.tmp, executor=mock_missing, stage_dir=self.tmp,
            )
        qemu_img.write_bytes(b"qemu")
        mock = MockExecutor({"baseline": [40.0], "candidate": [38.0], "qemu": [90.0]})
        report, _ = attr.run_ab_suite(
            Path("fyrun-base.exe"), Path("fyrun-cand.exe"),
            "a", "b", ["R1"], specs, rounds=1,
            qemu_bin=Path("qemu-system-aarch64.exe"),
            baremetal_dir=self.tmp, executor=mock, stage_dir=self.tmp,
        )
        reims_cmd, qemu_cmd = mock.calls[0][2], mock.calls[-1][2]
        self.assertIn(str(reims_img), reims_cmd)
        self.assertIn(str(qemu_img), qemu_cmd)
        self.assertNotIn(str(reims_img), qemu_cmd)
        self.assertEqual(len(mock.logs), 1)
        log_name = mock.logs[0].name
        for bad_ch in (":", "/", "\\", " ", "*", "?", "<", ">", "|"):
            self.assertNotIn(bad_ch, log_name)
        md = attr.render_markdown(report)
        self.assertIn("Per-1M Guest Instruction Attribution", md)

    def test_oracle_containment_tag_guard_and_hash_before_write(self):
        outside = Path(tempfile.gettempdir()) / "outside-oracle"
        with self.assertRaisesRegex(ValueError, "must stay inside"):
            aexec.validate_oracle_dir(outside)
        with self.assertRaisesRegex(ValueError, "path traversal"):
            aexec.validate_oracle_dir(ORACLE_DIR / ".." / "escape")
        for bad_tag in ("", "../bad", "a/b", r"a\b", "bad:tag", "a b"):
            with self.assertRaises(ValueError):
                aexec.validate_tag(bad_tag)
        src = self.tmp / "bad-alpine-src"
        src.mkdir()
        (src / "Image").write_bytes(b"corrupt-img")
        (src / "initramfs-virt").write_bytes(b"corrupt-initrd")
        dest = self.tmp / "never-created-stage"
        with self.assertRaisesRegex(ValueError, "SHA-256 mismatch"):
            aexec.stage_alpine(src, dest)
        # Destination directory must NOT have been created or written before hash check!
        self.assertFalse(dest.exists())

    def test_strict_uart_stderr_counter_and_variable_validation(self):
        with self.assertRaisesRegex(ValueError, "checksum mismatch"):
            attr.parse_baremetal_checksum([("SUM=0000000000000000\n", 1.0), ("DONE", 2.0)],
                                          "0000000000000000")
        for bad_stderr in (
            "[fyrun] ARM64 cpus=1 engine=jit SystemOff PL011=8 matched=false nonstop=guest\n",
            REIMS_MINIMAL_STDERR + REIMS_MINIMAL_STDERR,
            REIMS_MINIMAL_STDERR + "stop=timeout\n",
            REIMS_MINIMAL_STDERR + "[fyrun] jit_stats guest_insns=-5\n",
            REIMS_MINIMAL_STDERR + "[fyrun] jit_stats compile_ms=nan\n",
            REIMS_MINIMAL_STDERR + "[fyrun] jit_stats total_ms=inf\n",
        ):
            with self.assertRaises(ValueError):
                attr.parse_reims_stderr(bad_stderr)
        with self.assertRaisesRegex(ValueError, "blank"):
            attr.check_single_variable(["   "])

    def test_abba_order_median_phases_variance_and_bundle_guard(self):
        specs = attr.build_catalog("alpine", ["alpine_4c"])
        mock = MockExecutor(
            {"baseline": [6325.2, 6456.0, 5445.5], "candidate": [5326.3, 5425.9, 5410.7]},
            alpine_6phase=True, with_stats=False,
        )
        img, initrd = self.tmp / "Image", self.tmp / "initramfs-virt"
        img.write_bytes(b"img")
        initrd.write_bytes(b"initrd")
        report, _ = attr.run_ab_suite(
            Path("fyrun-base.exe"), Path("fyrun-cand.exe"),
            "j42b", "bundle", ["J-41", "J-42A"], specs, rounds=3,
            alpine_assets=(img, initrd), executor=mock, stage_dir=self.tmp,
        )
        want_order = ["baseline", "candidate", "candidate", "baseline", "baseline", "candidate"]
        self.assertEqual([c[0] for c in mock.calls], want_order)
        self.assertFalse(report["single_variable"])
        self.assertIn("J-41 + J-42A", report["bundle_warning"])
        row = report["workloads"][0]
        self.assertTrue(row["comparison"]["high_variance"])
        # Median candidate round is 5410.7 (NOT last-blindly; boot_ms = 20% of 5410.7).
        self.assertAlmostEqual(row["candidate_phases"]["boot_ms"], 5410.7 * 0.20)
        self.assertIsNone(row["candidate_phases"]["compile_ms"])
        self.assertIsNone(row["candidate_phases"]["steady_state_ms"])

    def test_live_executor_finally_joins_threads_and_propagates_errors(self):
        import threading

        state = {"killed": False}

        class FakeTree(nullcontext):
            def __init__(self, fail_wait=True, bad_stream=False):
                super().__init__(self)
                self.fail_wait = fail_wait
                self.bad_stream = bad_stream

            def detach_streams(self):
                if self.bad_stream:
                    class BrokenStream(io.StringIO):
                        def read(self):
                            raise OSError("broken pipe")

                    return io.StringIO(""), BrokenStream()
                return io.StringIO("out\n"), io.StringIO("err\n")

            def wait(self, deadline):
                if self.fail_wait:
                    raise RuntimeError("simulated wait failure")
                return 0

            def kill(self):
                state["killed"] = True

        before = set(threading.enumerate())
        ex = aexec.LiveExecutor(self.tmp, timeout_s=5.0, tree_factory=lambda c, w: FakeTree(True))
        with self.assertRaisesRegex(RuntimeError, "simulated wait failure"):
            ex.run("qemu", ["qemu"], serial_log=self.tmp / "qemu.log")
        self.assertTrue(state["killed"])
        self.assertEqual(set(threading.enumerate()) - before, set())

        ex_err = aexec.LiveExecutor(
            self.tmp, timeout_s=5.0, tree_factory=lambda c, w: FakeTree(False, bad_stream=True)
        )
        with self.assertRaisesRegex(RuntimeError, "broken pipe"):
            ex_err.run("reims", ["reims"])

        spawn = umock.Mock(return_value=FakeTree(False))
        pinned = aexec.LiveExecutor(self.tmp, tree_factory=spawn, affinity=("mask", 7))
        with umock.patch.object(aexec, "inherited_affinity") as pin:
            pin.return_value.__enter__.side_effect = RuntimeError("CPU mask")
            with self.assertRaisesRegex(RuntimeError, "CPU mask"):
                pinned.run("qemu", ["qemu"])
            pin.assert_called_once_with(7)
            spawn.assert_not_called()

    def test_r2_jit_stats_unavailable_and_incomplete_rejected(self):
        unavail = REIMS_MINIMAL_STDERR + "[fyrun] jit_stats unavailable\n"
        self.assertIsNone(attr.parse_reims_stderr(unavail))
        partial = REIMS_MINIMAL_STDERR + "[fyrun] jit_stats guest_insns=100\n"
        with self.assertRaisesRegex(ValueError, "incomplete jit_stats"):
            attr.parse_reims_stderr(partial)

        # Under --require-telemetry, `jit_stats unavailable` MUST fail loudly!
        specs = attr.build_catalog("core7", ["zero_page:dc-zva"])
        (self.tmp / "zero_page_dc-zva-Reims.img").write_bytes(b"reims")

        class UnavailExec:
            def run(self, engine, cmd, serial_log=None):
                events = [("SUM=0000000000000000\n", 10.0), ("DONE\n", 11.0)]
                return attr.RunCapture(engine, list(cmd), 0, 20.0, events, unavail, False)

        with self.assertRaisesRegex(RuntimeError, "missing jit_stats"):
            attr.run_ab_suite(
                Path("fyrun-base.exe"), Path("fyrun-cand.exe"),
                "a", "b", ["R1"], specs, rounds=1,
                baremetal_dir=self.tmp, executor=UnavailExec(), stage_dir=self.tmp,
                require_telemetry=True,
            )

    def test_r2_stage_alpine_zero_toctou_single_read(self):
        import hashlib

        src = self.tmp / "alpine-src"
        src.mkdir()
        img_data, initrd_data = b"verified-kernel-bytes", b"verified-initrd-bytes"
        src_img, src_initrd = src / "Image", src / "initramfs-virt"
        src_img.write_bytes(img_data)
        src_initrd.write_bytes(initrd_data)
        reads = []
        orig_read_bytes = Path.read_bytes

        def counting_read(self_path):
            data = orig_read_bytes(self_path)
            if self_path in (src_img, src_initrd):
                reads.append(self_path.name)
                # Mutate source after first read to prove TOCTOU cannot corrupt output.
                self_path.write_bytes(b"TAMPERED-AFTER-READ")
            return data

        dest = self.tmp / "staged-alpine"
        with (
            umock.patch.object(aexec, "ALPINE_IMAGE_SHA256", hashlib.sha256(img_data).hexdigest()),
            umock.patch.object(
                aexec, "ALPINE_INITRD_SHA256", hashlib.sha256(initrd_data).hexdigest()
            ),
            umock.patch.object(Path, "read_bytes", counting_read),
        ):
            out_img, out_initrd = aexec.stage_alpine(src, dest)
        self.assertEqual(reads, ["Image", "initramfs-virt"])
        self.assertEqual(orig_read_bytes(out_img), img_data)
        self.assertTrue(orig_read_bytes(out_initrd).startswith(initrd_data))

    def test_r2_qemu_tail_without_trailing_newline_rejected(self):
        log_path = self.tmp / "qemu-no-nl.log"

        class WriteNoNewlineTree:
            def __enter__(self):
                return self

            def __exit__(self, *exc):
                return False

            def detach_streams(self):
                return io.StringIO(""), io.StringIO("")

            def wait(self, deadline):
                log_path.write_bytes(b"SUM=0000000000000000\nDONE")
                return 0

            def kill(self):
                return None

        ex = aexec.LiveExecutor(
            self.tmp, timeout_s=5.0, tree_factory=lambda c, w: WriteNoNewlineTree()
        )
        cap = ex.run("qemu", ["qemu"], serial_log=log_path)
        with self.assertRaisesRegex(ValueError, "checksum mismatch"):
            attr.parse_baremetal_checksum(cap.serial_events, "0000000000000000")

    def test_r2_second_thread_start_failure_joins_first_thread(self):
        import threading

        state = {"killed": False, "first_joined": False}

        class MinimalTree:
            def __enter__(self):
                return self

            def __exit__(self, *exc):
                return False

            def detach_streams(self):
                return io.StringIO(), io.StringIO()

            def wait(self, deadline):
                return 0

            def kill(self):
                state["killed"] = True

        orig_start = threading.Thread.start
        orig_join = threading.Thread.join
        starts = []

        def flaky_start(th):
            starts.append(th)
            if len(starts) == 2:
                raise RuntimeError("simulated thread start failure")
            return orig_start(th)

        def tracked_join(th, timeout=None):
            if starts and th is starts[0]:
                state["first_joined"] = True
            return orig_join(th, timeout)

        ex = aexec.LiveExecutor(self.tmp, timeout_s=5.0, tree_factory=lambda c, w: MinimalTree())
        with (
            umock.patch.object(threading.Thread, "start", flaky_start),
            umock.patch.object(threading.Thread, "join", tracked_join),
            self.assertRaisesRegex(RuntimeError, "simulated thread start failure"),
        ):
            ex.run("qemu", ["qemu"], serial_log=self.tmp / "q.log")
        self.assertTrue(state["killed"])
        self.assertTrue(state["first_joined"])
        self.assertFalse(starts[0].is_alive())

    def test_dry_run_cli_rejects_outside_dir_and_allows_oracle_dir(self):
        outside = Path(tempfile.gettempdir()) / "bad-out-dir"
        with redirect_stderr(io.StringIO()):
            rc_bad = attr.main([
                "--baseline", "a.exe", "--candidate", "b.exe",
                "--variable", "R1", "--out-dir", str(outside), "--dry-run",
            ])
        self.assertEqual(rc_bad, 1)
        out = io.StringIO()
        with redirect_stdout(out):
            rc = attr.main([
                "--baseline", "fyrun-j42b.exe", "--candidate", "fyrun-r1.exe",
                "--variable", "R1-tlb", "--suite", "all", "--rounds", "2",
                "--out-dir", str(self.tmp), "--tag", "dry-check", "--dry-run", "--affinity", "0xff",
            ])
        self.assertEqual(rc, 0)
        plan = json.loads((self.tmp / "dry-check.plan.json").read_text(encoding="utf-8"))
        self.assertEqual(len(plan), 48)
        self.assertTrue(all((p["affinity_mode"], p["affinity_mask"]) == ("mask", 255) for p in plan))
        want_arms = ["baseline", "candidate", "candidate", "baseline"]
        self.assertEqual([p["arm"] for p in plan[:4]], want_arms)

    def test_affinity_cli_reports(self):
        (self.tmp / "zero_page_dc-zva-Reims.img").write_bytes(b"image")
        mock = MockExecutor({"baseline": [50], "candidate": [40]})
        args = ["--baseline", "base", "--candidate", "cand", "--rounds", "1", "--tag", "pin",
                "--workloads", "zero_page:dc-zva", "--baremetal-dir", str(self.tmp),
                "--out-dir", str(self.tmp), "--affinity", "pcore"]
        with (umock.patch("pcore_affinity.detect_pcore_mask", return_value=15),
              umock.patch.object(attr.LiveExecutor, "run", side_effect=mock.run),
              redirect_stdout(io.StringIO())):
            self.assertEqual(attr.main(args), 0)
        data = json.loads((self.tmp / "pin.json").read_text(encoding="utf-8"))
        self.assertEqual((data["affinity_mode"], data["affinity_mask"]), ("pcore", 15))
        self.assertIn("`pcore` (mask `0xf`)", (self.tmp / "pin.md").read_text(encoding="utf-8"))


if __name__ == "__main__":
    unittest.main()
