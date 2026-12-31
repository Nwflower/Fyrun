"""Tier A coverage, Alpine inputs, replay protocol and blind transfer boundary tests."""
from contextlib import redirect_stderr, redirect_stdout
import hashlib
import io
import json
from pathlib import Path
import sys
import tempfile
import unittest

HERE = Path(__file__).resolve().parents[1]
if str(HERE) not in sys.path:
    sys.path.insert(0, str(HERE))

import rolling_bench as rolling
from schema import fidelity_matrix


class RollingTests(unittest.TestCase):
    def cli(self, *args):
        with redirect_stdout(io.StringIO()) as out, redirect_stderr(io.StringIO()) as err:
            code = rolling.main(list(args))
        return code, json.loads(out.getvalue()) if out.getvalue() else err.getvalue()

    def test_manifest_and_backwards_compatible_catalog(self):
        code, listing = self.cli("list")
        self.assertEqual(code, 0)
        self.assertEqual(list(listing), ["tier-a", "tier-b", "tier-c-holdout"])
        code, spec = self.cli("plan", "--tier", "tier-a", "--rounds", "4")
        self.assertEqual(code, 0)
        self.assertEqual(spec["pair_order"], ["ab", "ba", "ab", "ba"])
        self.assertIn("export_tier_a_images", spec["export"])
        self.assertIn("--locked", spec["export"])
        cases = {(w["kind"], w["variant"], w["cores"]): w["expected_checksum"] for w in spec["workloads"]}
        original = fidelity_matrix()
        self.assertEqual(len(original), 14)
        for key, (_, expected) in original.items():
            if key[1] != "alpine":
                self.assertEqual(cases.pop(key), expected)
        self.assertEqual(cases, {
            ("syscall_return", "pac-mmu-on", 1): f"{sum(range(200001)):016x}",
            ("mmu_context_switch", "asid16", 1): f"{sum(18 + 12*i for i in range(16)) * 300000:016x}",
        })
        self.assertEqual(self.cli("plan", "--tier", "tier-a", "--rounds", "3")[0], 2)

    def test_tier_b_guest_scripts_and_replay(self):
        code, plan = self.cli("plan", "--tier", "tier-b")
        self.assertEqual(code, 0)
        compression, build, desktop = plan["workloads"]
        self.assertEqual({w["cores"] for w in plan["workloads"]}, {4})
        digest = hashlib.sha256()
        x = 1
        for _ in range(131072):
            x = x * 16807 % 2147483647
            digest.update(f"{x:08x}\n".encode("ascii"))
        self.assertEqual(compression["sha256"], digest.hexdigest())
        self.assertIn(digest.hexdigest(), compression["guest_script"])
        self.assertNotIn("/dev/zero", compression["guest_script"])
        self.assertIn("gzip -c | gzip -dc", compression["guest_script"])
        for token in ("cc -O2", ") &", 'wait "$pid"', "tar -cf", "sha256sum -c", "./verify"):
            self.assertIn(token, build["guest_script"])
        self.assertEqual(desktop["build"], "26B131")
        snap = desktop["snapshot"]
        self.assertEqual(snap["capture_args"][0], "--save-state-on-exit")
        self.assertEqual(snap["replay_args"], ["--load-state", snap["capture_args"][1]])

    def test_blind_verdict(self):
        _, holdout = self.cli("plan", "--tier", "tier-c-holdout")
        self.assertTrue(holdout["holdout"])
        self.assertFalse(holdout["allow_histogram_inspection"])
        for workload in holdout["workloads"]:
            self.assertEqual(set(workload), {"name"})
        for a, c, verdict in [(1.15, 1.01999, "REJECT"), (2.0, 0.99, "REJECT"),
                              (1.15, 1.02, "PASS"), (1.149999, 1.01, "PASS")]:
            self.assertEqual(rolling.evaluate_holdout_verdict(a, c), verdict)
            rc, result = self.cli("evaluate-holdout", "--tier-a-speedup", str(a), "--holdout-speedup", str(c))
            self.assertEqual(rc, int(verdict == "REJECT"))
            self.assertEqual(result["verdict"], verdict)
        for bad in (float("nan"), float("inf"), 0, -1, False, "1.2"):
            with self.assertRaises(ValueError):
                rolling.evaluate_holdout_verdict(1.2, bad)
            with self.assertRaises(ValueError):
                rolling.evaluate_holdout_verdict(bad, 1.2)

    def test_timestamp_and_duration_percentiles(self):
        base = 10**18
        samples = ["reims-vgpu: boot", f"rt-presents 0 timestamp_ns={base}"]
        for i in range(1, 102):
            base += i * 1_000_000
            samples.append(f"rt-presents {i} timestamp_ns={base}")
        samples.append("degradation counts: rt-imports 3, rt-presents 101")
        expected = {"frames": 101, "p50_ms": 51.0, "p95_ms": 96.0, "p99_ms": 100.0}
        self.assertEqual(rolling.parse_macos_presents("\n".join(samples)), expected)
        durations = "\n".join(f"rt-presents frame_us={i * 1000}" for i in range(1, 102))
        self.assertEqual(rolling.parse_macos_presents(durations), expected)
        root = HERE.parents[1] / ".debug/tmp"
        root.mkdir(parents=True, exist_ok=True)
        with tempfile.TemporaryDirectory(dir=root) as tmp:
            log = Path(tmp) / "replay.log"
            log.write_text(durations, encoding="utf-8")
            self.assertEqual(self.cli("parse-macos-presents", str(log)), (0, expected))
            log.write_text("rt-presents 101", encoding="utf-8")
            self.assertEqual(self.cli("parse-macos-presents", str(log))[0], 2)

    def test_counts_and_ambiguous_or_partial_series_cannot_be_latency(self):
        for invalid in (
            "", "degradation counts: rt-presents 42", "rt-presents 42",
            "rt-presents timestamp_ms=45", "rt-presents latency_ms=nan",
            "rt-presents t_ms=1\nrt-presents t_ms=0", "rt-presents frame_ms=0",
            "rt-presents frame_ms=1 frame_ms=2", "rt-presents ts_ms=1\nrt-presents frame_ms=2",
            "rt-presents 2 timestamp_ms=10\nrt-presents 4 timestamp_ms=20",
        ):
            with self.subTest(invalid=invalid), self.assertRaises(ValueError):
                rolling.parse_macos_presents(invalid)
