"""Deterministic Phase 10E tests. No engine binaries or system affinity changes required."""
from contextlib import redirect_stderr, redirect_stdout
import ctypes as ct
import hashlib
import io
import json
from pathlib import Path
import struct
import sys
import tempfile
import unittest
from unittest.mock import Mock, call, patch

HERE = Path(__file__).resolve().parents[1]
if str(HERE) not in sys.path:
    sys.path.insert(0, str(HERE))

import four_engine_oracle as oracle
import pcore_affinity as affinity
from arm64_attribution_exec import LiveExecutor

OUTPUT = "SUM=42\nDONE\n"
DIGEST = hashlib.sha256(OUTPUT.encode()).hexdigest()
OK = oracle.job_monitor.TreeResult(0, OUTPUT, "")
COUNTERS = dict(guest_insns=2_000_000, host_cycles=5_000_000, emitted_code_bytes=8000000,
                slow_exits=12, compile_ms=12, total_ms=60, peak_rss_mib=33.5,
                fast_tlb_hits=7, fast_tlb_misses=3, chained_transitions=9, native_entries=1)


def spec_for(*engines, cores=(1,)):
    configs = {}
    for engine in engines:
        cmd = [engine, "{workload}", "{cores}"]
        if engine == "rootstock":
            cmd.extend(["--cache-dir", "{cache_dir}"])
        if engine == "qemu":
            cmd.extend(["-accel", "tcg"])
        configs[engine] = {"cmd": cmd}
    return dict(schema_version=1, workloads=[dict(name="sum", cores=list(cores), sha256=DIGEST)],
                engines=configs)


class AffinityTests(unittest.TestCase):
    @staticmethod
    def core(efficiency, mask, group=0):
        fmt = "<IIxB20xH" + ("Q" if ct.sizeof(ct.c_size_t) == 8 else "I") + "H6x"
        return struct.pack(fmt, 0, struct.calcsize(fmt), efficiency, 1, mask, group)

    def detect(self, data):
        def query(relation, buffer, length):
            self.assertEqual(relation, 0)
            if buffer is None:
                length._obj.value = len(data)
                return False
            self.assertEqual(length._obj.value, len(data))
            ct.memmove(buffer, data, len(data))
            return True

        with patch.object(affinity, "_WINDOWS", True), patch.object(affinity, "_api", return_value=query):
            return affinity.detect_pcore_mask()

    def test_hybrid_max_class_and_homogeneous_all(self):
        high = 1 << (ct.sizeof(ct.c_size_t) * 8 - 1)
        data = self.core(2, 3) + self.core(0, 4) + self.core(1, 8) + self.core(2, high)
        self.assertEqual(self.detect(data), 3 | high)
        self.assertEqual(self.detect(self.core(0, 3) + self.core(0, 12)), 15)

    def test_unavailable_malformed_or_multi_group(self):
        for data in (b"", bytes(48), self.core(1, 3)[:-1], self.core(0, 1) + self.core(1, 2, 1)):
            self.assertIsNone(self.detect(data))
        with patch.object(affinity, "_WINDOWS", True), patch.object(affinity, "_api", side_effect=OSError):
            self.assertIsNone(affinity.detect_pcore_mask())
        with patch.object(affinity, "_WINDOWS", False):
            self.assertIsNone(affinity.detect_pcore_mask())
            self.assertIsNone(affinity.query_process_cycles(123))
            with self.assertRaisesRegex(ValueError, "P-core"):
                affinity.parse_affinity_mode("pcore")

    def test_affinity_modes(self):
        with patch.object(affinity, "detect_pcore_mask", return_value=0xffff) as detect:
            self.assertEqual(affinity.parse_affinity_mode("auto"), ("auto", None))
            self.assertEqual(affinity.parse_affinity_mode("0xff"), ("mask", 255))
            self.assertEqual(affinity.parse_affinity_mode("255"), ("mask", 255))
            detect.assert_not_called()
            self.assertEqual(affinity.parse_affinity_mode("pcore"), ("pcore", 65535))
        for bad in ("0", "0x0", "-1", "0b1", "p-core", "", "0xffg"):
            with self.subTest(bad=bad), self.assertRaises(ValueError):
                affinity.parse_affinity_mode(bad)

    def test_windows_handle_closed_even_on_failure_and_cycles_are_64_bit(self):
        def cycles(handle, out):
            out._obj.value = 1 << 44
            return True

        funcs = dict(OpenProcess=Mock(return_value=23), CloseHandle=Mock(return_value=True),
                     SetProcessAffinityMask=Mock(side_effect=OSError), QueryProcessCycleTime=cycles)
        with (patch.object(affinity, "_WINDOWS", True),
              patch.object(affinity, "_api", side_effect=lambda name, *_: funcs[name])):
            self.assertFalse(affinity.apply_process_affinity(12, 5))
            funcs["OpenProcess"].assert_called_once_with(0x1200, False, 12)
            funcs["SetProcessAffinityMask"].assert_called_once_with(23, 5)
            funcs["CloseHandle"].assert_called_once_with(23)
            self.assertEqual(affinity.query_process_cycles(12), 1 << 44)
            self.assertEqual(affinity.query_process_cycles(ct.c_void_p(33)), 1 << 44)
            self.assertEqual(funcs["CloseHandle"].call_count, 2)

    def test_invalid_cycle_pids_do_not_reach_win32(self):
        with patch.object(affinity, "_WINDOWS", True), patch.object(affinity, "_api") as api:
            for pid in (True, False, 0, -1, 1 << 32, 1.0, "1", None):
                with self.subTest(pid=pid):
                    self.assertIsNone(affinity.query_process_cycles(pid))
            api.assert_not_called()

    def windows_masks(self, saved):
        def get_mask(handle, mask, system):
            if saved is None:
                return False
            mask._obj.value = saved
            system._obj.value = 0xffff
            return True

        funcs = dict(
            OpenProcess=Mock(return_value=23), CloseHandle=Mock(return_value=True),
            GetProcessAffinityMask=Mock(side_effect=get_mask), SetProcessAffinityMask=Mock(return_value=True),
        )
        self.enterContext(patch.object(affinity, "_WINDOWS", True))
        self.enterContext(patch.object(affinity, "_api", side_effect=lambda name, *_: funcs[name]))
        return funcs

    def test_windows_save_failure_never_sets_affinity(self):
        funcs = self.windows_masks(None)
        with self.assertRaisesRegex(RuntimeError, "cannot save current CPU affinity"):
            with affinity.inherited_affinity(7):
                self.fail("entered with unknown parent affinity")
        funcs["GetProcessAffinityMask"].assert_called_once()
        funcs["SetProcessAffinityMask"].assert_not_called()
        funcs["CloseHandle"].assert_called_once_with(23)

    def test_windows_restore_after_spawn_failure(self):
        funcs = self.windows_masks(0xff)
        set_mask = funcs["SetProcessAffinityMask"]

        def spawn(cmd, cwd):
            set_mask.assert_called_once_with(23, 7)
            raise OSError("spawn failed")

        executor = LiveExecutor(oracle.ORACLE_ROOT, tree_factory=spawn, affinity=("mask", 7))
        with self.assertRaisesRegex(OSError, "spawn failed"):
            executor.run("reims", ["reims"])
        self.assertEqual(set_mask.call_args_list, [call(23, 7), call(23, 0xff)])
        self.assertEqual(funcs["CloseHandle"].call_count, 3)

    def test_auto_skips_affinity_calls(self):
        with patch.object(affinity, "_WINDOWS", True), patch.object(affinity, "_api") as api:
            with affinity.inherited_affinity(None):
                api.assert_not_called()
            api.assert_not_called()

    def test_posix_mask_and_restore_after_exception(self):
        with (patch.object(affinity, "_WINDOWS", False),
              patch.object(affinity.os, "sched_setaffinity", create=True) as set_cpus,
              patch.object(affinity.os, "sched_getaffinity", create=True,
                           side_effect=[{0, 1, 2}, {0, 2}, {0, 1, 2}])):
            with self.assertRaisesRegex(RuntimeError, "engine"):
                with affinity.inherited_affinity(5):
                    raise RuntimeError("engine")
            self.assertEqual([call.args[1] for call in set_cpus.call_args_list], [{0, 2}, {0, 1, 2}])


class OracleTests(unittest.TestCase):
    def setUp(self):
        oracle.ORACLE_ROOT.mkdir(parents=True, exist_ok=True)
        self.root = Path(self.enterContext(tempfile.TemporaryDirectory(dir=oracle.ORACLE_ROOT)))
        self.enterContext(patch.object(oracle, "ORACLE_ROOT", self.root))
        self.run_tree = self.enterContext(patch.object(oracle.job_monitor, "run_tree", return_value=OK))
        self.enterContext(patch.object(oracle.time, "perf_counter_ns", side_effect=self.clock))
        self.now = 0

    def clock(self):
        self.now += 1_000_000
        return self.now

    def test_spec_validation_before_any_launch(self):
        spec = spec_for("reims")
        work = spec["workloads"][0]
        for invalid in (
            None, {}, spec | {"schema_version": True}, spec | {"schema_version": 2},
            spec | {"workloads": []}, spec | {"workloads": [work, work]},
            spec | {"engines": {"unknown": {"cmd": ["x"]}}}, spec_for("native"),
            spec | {"engines": {"qemu": {"cmd": ["qemu", "-accel", "kvm"]}}},
            spec | {"engines": {"rootstock": {"cmd": ["rootstock", "--cache-dir", "fixed"]}}},
            spec | {"workloads": [work | {"sha256": hashlib.sha256(b"").hexdigest()}]},
            *(spec | {"workloads": [work | {k: v}]} for k, v in (
                ("name", "../escape"), ("sha256", "bad"), ("cores", [True]), ("cores", []),
                ("cores", [1, 1]), ("cores", [0]), ("cores", [1.2]),
            )),
            *(spec | {"engines": {"reims": {"cmd": cmd}}}
              for cmd in ([], "reims", [""], [2], ["{typo}"], ["{cores.real}"])),
            spec | {"engines": {"reims": {"cmd": ["x"], "serial": "../bad"}}},
            spec_for("reims", cores=(1, 4)) | {"engines": {"reims": {"cmd": ["x"]}}},
        ):
            with self.subTest(spec=invalid), self.assertRaises(ValueError):
                oracle.run_suite(invalid)
        for kwargs in ({"rounds": 0}, {"rounds": True}, {"cache_mode": "mixed"}, {"affinity": "0"}):
            with self.assertRaises(ValueError):
                oracle.run_suite(spec, **kwargs)
        self.run_tree.assert_not_called()

    def test_all_engines_and_measured_ratios(self):
        def execute(cmd, cwd):
            engine, workload, cores = cmd[:3]
            self.assertEqual(workload, "sum")
            ms = {"native": 5, "qemu": 100, "stambha": 40, "reims": 20, "rootstock": 25}[engine]
            self.now += (ms // int(cores) - 1) * 1_000_000
            if engine == "reims":
                (cwd / "counters.json").write_text(json.dumps(COUNTERS), encoding="utf-8")
            return OK

        self.run_tree.side_effect = execute
        spec = spec_for("reims", "qemu", "native", "rootstock", "stambha", cores=(4, 1))
        report = oracle.run_suite(spec, rounds=2, cache_mode="cold")
        self.assertEqual(report["executed"], 20)
        self.assertEqual(len(report["rows"]), 10)
        four, one = report["rows"][0], report["rows"][5]
        self.assertEqual(four["scaling_ratio"], 4)
        self.assertEqual(one["wall_ms"]["median_ms"], 20)
        self.assertEqual(one["pct_native"], 25)
        self.assertEqual(one["vs_qemu"], 5)
        self.assertEqual(one["vs_stambha"], 2)
        self.assertEqual(one["host_cycles_per_guest_insn"], 2.5)
        self.assertEqual(one["emitted_bytes_per_insn"], 4)
        self.assertEqual(one["exits_per_million"], 6)
        self.assertEqual(one["jit_compile_pct"], 20)
        self.assertEqual(one["peak_rss_mib"], 33.5)
        self.assertEqual(one["tlb_hit_pct"], 70)
        self.assertEqual(one["chained_pct"], 90)
        self.assertEqual(report["rows"][8]["pct_native"], 20)

    def test_missing_counters_and_anchors_never_fabricated(self):
        row = oracle.run_suite(spec_for("stambha", cores=(4,)), rounds=1)["rows"][0]
        for field in (*oracle.metrics({}, 10), "pct_native", "vs_qemu", "scaling_ratio"):
            self.assertIsNone(row[field])
        for counters in ({"guest_insns": 1}, {"host_cycles": 2}, {"guest_insns": 0, "host_cycles": 2}):
            self.assertIsNone(oracle.metrics(counters, 10)["host_cycles_per_guest_insn"])
        self.assertEqual(oracle.metrics({"guest_insns": 2, "slow_exits": 0}, 1)["exits_per_million"], 0)
        self.assertEqual(oracle.metrics({"compile_ms": 2}, 10)["jit_compile_pct"], 20)

    def test_cold_warm_isolation_and_variance(self):
        caches, populated, outputs = [], [], []
        durations = iter([9, 300, 19, 10, 20, 11, 21])

        def execute(cmd, cwd):
            cache = Path(cmd[-1])
            self.assertTrue(cache.is_relative_to(self.root / "four-engine"))
            caches.append(cache)
            outputs.append(cwd)
            populated.append((cache / "translation").exists())
            (cache / "translation").write_bytes(b"compiled")
            self.now += (next(durations) - 1) * 1_000_000
            return OK

        self.run_tree.side_effect = execute
        report = oracle.run_suite(spec_for("rootstock"))
        self.assertEqual(populated, [False, False, True, False, True, False, True])
        self.assertEqual(len(set(caches)), 4)
        self.assertEqual(len(set(outputs)), 7)
        self.assertEqual(len({caches[i] for i in (1, 2, 4, 6)}), 1)
        self.assertTrue(all(not d.exists() for d in caches))
        self.assertEqual(report["executed"], 6)
        cold, warm = report["rows"]
        self.assertEqual((cold["cache_mode"], warm["cache_mode"]), ("cold", "warm"))
        self.assertEqual(cold["wall_ms"]["samples_ms"], [9, 10, 11])
        self.assertEqual(warm["wall_ms"]["samples_ms"], [19, 20, 21])
        self.assertEqual(cold["wall_ms"]["iqr_ms"], 1)
        self.assertEqual(cold["wall_ms"]["spread_pct"], 20)
        self.assertTrue(cold["wall_ms"]["high_variance"])
        self.assertFalse(warm["wall_ms"]["high_variance"])
        self.assertIn("HIGH_VARIANCE", oracle.render_markdown(report))

    def test_warmup_must_succeed_and_populate_cache(self):
        for result, reason in ((OK, "empty persistent"), (oracle.job_monitor.TreeResult(1, "", ""), "rc=1")):
            self.run_tree.reset_mock()
            self.run_tree.return_value = result
            with self.assertRaisesRegex(RuntimeError, reason):
                oracle.run_suite(spec_for("rootstock"), cache_mode="warm")
            self.assertEqual(self.run_tree.call_count, 1)

    def test_exit_timeout_checksum_and_guest_stop(self):
        for result, error, reason in (
            (oracle.job_monitor.TreeResult(7, OUTPUT, ""), RuntimeError, "rc=7"),
            (oracle.job_monitor.TreeResult(0, OUTPUT, "", True), RuntimeError, "timeout=True"),
            (oracle.job_monitor.TreeResult(0, OUTPUT.rstrip(), ""), ValueError, "checksum mismatch"),
            (oracle.job_monitor.TreeResult(0, OUTPUT, "[fyrun] ARM64 cpus=1 stop=timeout"),
             ValueError, "abnormal stop"),
        ):
            self.run_tree.return_value = result
            with self.assertRaisesRegex(error, reason):
                oracle.run_suite(spec_for("reims"))

    def test_serial_file_in_fresh_directory_required_on_every_round(self):
        spec = spec_for("qemu")
        spec["engines"]["qemu"].update(cmd=["qemu", "-accel", "tcg,thread=multi",
                                            "-serial", "file:{out_dir}/uart"], serial="uart")

        def execute(cmd, cwd):
            self.assertEqual(cmd[-1], f"file:{cwd}/uart")
            if self.run_tree.call_count == 1:
                (cwd / "uart").write_bytes(OUTPUT.encode())
            return oracle.job_monitor.TreeResult(0, "ignored", "")

        self.run_tree.side_effect = execute
        with self.assertRaises(FileNotFoundError):
            oracle.run_suite(spec)
        self.assertEqual(self.run_tree.call_count, 2)

    def test_reims_summary_matches_requested_vcpu_count(self):
        stderr = "[fyrun] ARM64 cpus=1 engine=jit SystemOff PL011=12 matched=false stop=guest\n"
        self.run_tree.return_value = oracle.job_monitor.TreeResult(0, OUTPUT, stderr)
        with self.assertRaisesRegex(ValueError, "vCPU count"):
            oracle.run_suite(spec_for("reims", cores=(4,)))
        row = oracle.run_suite(spec_for("reims"), rounds=1)["rows"][0]
        self.assertIsNone(row["host_cycles_per_guest_insn"])

    def test_bad_counter_rejected(self):
        for payload in ('{"host_cycles": -1}', '{"compile_ms": NaN}', '{"guest_insns": true}',
                        '{"host_cycles": 3, "host_cycles": 4}', '{"guest_insns": 1.5}'):
            def execute(cmd, cwd):
                (cwd / "counters.json").write_text(payload, encoding="utf-8")
                return OK

            self.run_tree.side_effect = execute
            with self.subTest(payload=payload), self.assertRaises(ValueError):
                oracle.run_suite(spec_for("reims"))

    def test_cli_reports_and_dry_run(self):
        path = self.root / "spec.json"
        path.write_text(json.dumps(spec_for("rootstock", "reims")), encoding="utf-8")
        args = ["--spec", str(path), "--rounds", "2", "--out-dir", str(self.root)]
        with redirect_stdout(io.StringIO()), redirect_stderr(io.StringIO()):
            self.assertEqual(oracle.main([*args, "--out-dir", str(self.root.parent)]), 1)
            self.assertEqual(oracle.main([*args, "--dry-run", "--affinity", "0x5"]), 0)
            self.run_tree.assert_not_called()
            dry = oracle.read_json(self.root / "four-engine.plan.json")
            self.assertEqual((dry["executed"], dry["rows"], len(dry["plan"])), (0, [], 7))
            self.assertEqual(dry["affinity_mask"], 5)
            self.assertFalse((self.root / "four-engine.json").exists())
            with (patch.object(affinity, "detect_pcore_mask", return_value=15),
                  patch.object(oracle, "inherited_affinity") as pin):
                self.assertEqual(oracle.main([*args, "--cache-mode", "cold", "--affinity", "pcore"]), 0)
                pin.assert_called_once_with(15)
        report = oracle.read_json(self.root / "four-engine.json")
        self.assertEqual(report["schema_version"], 1)
        self.assertEqual(report["executed"], 4)
        self.assertIsNone(report["rows"][0]["pct_native"])
        md = (self.root / "four-engine.md").read_text(encoding="utf-8")
        self.assertEqual(md, oracle.render_markdown(report))
        for token in ("EXECUTED=4", "pcore", "0xf", "rootstock | cold", "reims | none", "% native", "| - |"):
            self.assertIn(token, md)


if __name__ == "__main__":
    unittest.main()
