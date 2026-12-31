"""Timing fixtures and contained mutation runs without invoking Cargo."""
import io
import json
import sys
import tempfile
import unittest
from contextlib import redirect_stderr, redirect_stdout
from dataclasses import replace
from pathlib import Path
from unittest import mock

sys.dont_write_bytecode = True
HERE = Path(__file__).resolve().parents[1]
if str(HERE) not in sys.path:
    sys.path.insert(0, str(HERE))

import test_audit as audit


class TimingTests(unittest.TestCase):
    def test_unstable_report_time_and_thresholds(self):
        content = """
 Running unittests src/lib.rs (target/test)
test at_limit ... ok <0.300s>
test just_over ... ok <0.3001s>
test result: ok. 2 passed; finished in 4.00s
 Running tests/io.rs (target/io)
test at_limit ... ok <2000ms>
test beta ... FAILED <2100ms>
test alpha ... ok <2.1s>
test result: FAILED. 1 failed; finished in 6.00s
"""
        rows = audit.parse_timings(content)
        self.assertEqual(len(rows), 5)
        slow = audit.slow_tail(rows)
        self.assertEqual([r["name"] for r in slow], ["alpha", "beta", "just_over"])
        self.assertEqual(slow[0]["binary"], "tests/io.rs")
        self.assertTrue(all(r["scope"] == "test" for r in rows))

    def test_stable_split_streams_and_doc_tests(self):
        content = r"""
test foo ... ok
test result: ok. 1 passed; finished in 0.45s
test result: ok. 2 passed; finished in 1.60s
test result: ok. 3 passed; finished in 3.40s
test result: ok. 0 passed; finished in 0.00s
 Running unittests src\lib.rs (lib.exe)
 Running tests\quick.rs (quick.exe)
 Running tests\slow.rs (slow.exe)
 Doc-tests my_library
"""
        rows = audit.slow_tail(audit.parse_timings(content))
        self.assertEqual([r["name"] for r in rows], [r"tests\slow.rs", r"src\lib.rs"])
        self.assertTrue(all(r["scope"] == "binary" for r in rows))

    def test_json_libtest_without_double_counting(self):
        content = """
Running unittests src/lib.rs (lib)
{"type":"suite","event":"started","test_count":1}
{"type":"test","event":"started","name":"a"}
{"type":"test","event":"ok","name":"a","exec_time":0.4}
{"type":"test","event":"ignored","name":"b"}
{"type":"suite","event":"ok","exec_time":2}
Running tests/devices.rs (dev)
{"type":"suite","event":"ok","exec_time":3}
"""
        rows = audit.slow_tail(audit.parse_timings(content))
        self.assertEqual([r["duration_ms"] for r in rows], [3000, 400])
        self.assertEqual([r["scope"] for r in rows], ["binary", "test"])

    def test_json_array_and_cli_formats(self):
        content = json.dumps([
            {"name": "a", "kind": "unit", "duration_ms": 450},
            {"name": "b", "kind": "integration", "duration_ms": 450},
        ], indent=2)
        for fmt in ["json", "text"]:
            output = io.StringIO()
            with mock.patch("sys.stdin", io.StringIO(content)), redirect_stdout(output):
                self.assertEqual(audit.main(["slow-tail", "--format", fmt]), 0)
            if fmt == "json":
                self.assertEqual([r["name"] for r in json.loads(output.getvalue())], ["a"])
            else:
                self.assertEqual(output.getvalue(), "450.000 ms unit test a\n")

    def test_unlabelled_ansi_and_no_slow_tail(self):
        text = "test small ... \x1b[32mok\x1b[0m <1s>"
        self.assertEqual(audit.slow_tail(audit.parse_timings(text, "integration")), [])
        self.assertEqual(audit.milliseconds("8.04", "s"), 8040)

    def test_invalid_inputs_are_not_clean_reports(self):
        for text in ("", "test foo ... ok", "{}", '{"name":"x","duration_ms":-1}',
                     '{"name":"x","duration_ms":NaN}', '{"kind":"other","name":"x","exec_time":1}',
                     '{"name":"x","exec_time":null}', '{"name":"x","duration_ms":true}'):
            with self.subTest(text=text), self.assertRaises(ValueError):
                audit.parse_timings(text)


class MutationTests(unittest.TestCase):
    def setUp(self):
        scratch = audit.ROOT / ".debug"
        scratch.mkdir(exist_ok=True)
        temp = tempfile.TemporaryDirectory(dir=scratch)
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        for name in [".cargo/config.toml", "Cargo.toml", "Cargo.lock", "crates/fyrun-arm64/Cargo.toml"]:
            file = self.root / name
            file.parent.mkdir(parents=True, exist_ok=True)
            file.write_text("", encoding="utf-8")
        self.item = audit.Mutation("first", "mmu.rs", "a,", "b,", "isa::mmu::case",
                                   "fyrun-arm64", "fyrun-arm64", "arm64_isa")
        self.file = self.item.path(self.root)
        self.file.parent.mkdir(parents=True)
        self.original = b"    a,\r\n    c,\r\n"
        self.file.write_bytes(self.original)

    def test_catalog_agrees_with_live_sources_without_spawning_cargo(self):
        with mock.patch.object(audit.job_monitor, "run_tree") as run:
            for command in (["mutation-catalog", "--verify"], ["mutation-audit", "--dry-run"]):
                out = io.StringIO()
                with redirect_stdout(out):
                    self.assertEqual(audit.main(command), 0)
                report = json.loads(out.getvalue())
                self.assertTrue(report["verified"])
                self.assertEqual(len(report["mutations"]), 5)
            run.assert_not_called()

    def test_unique_complete_line_required(self):
        for content in ["// a,\n", "a,\n a,\n", "else a,\n"]:
            self.file.write_text(content, encoding="utf-8")
            with self.assertRaisesRegex(ValueError, "expected one line"):
                audit.verify_catalog(self.root, [self.item])

    def test_duplicate_names_noop_and_multiline_rejected(self):
        for catalog in ([self.item, self.item], [replace(self.item, after="a,")],
                        [replace(self.item, after="a,\nb,")]):
            with self.assertRaisesRegex(ValueError, "invalid mutation"):
                audit.verify_catalog(self.root, catalog)

    def test_catalog_cannot_redirect_to_live_source(self):
        for name in ["../mmu.rs", str(self.file)]:
            with self.assertRaisesRegex(ValueError, "invalid source"):
                audit.verify_catalog(self.root, [replace(self.item, source=name)])
        with self.assertRaisesRegex(ValueError, "empty mutation catalog"):
            audit.verify_catalog(self.root, [])

    def test_mutation_path_resolves_reorganized_arm64_layout(self):
        relocated = self.root / "crates/fyrun-jit/src/lower/mem.rs"
        relocated.parent.mkdir(parents=True, exist_ok=True)
        relocated.write_text("Index::Post => self.lea(R11, Ax, off as i32),\n", encoding="utf-8")
        mem_item = next(m for m in audit.CATALOG if m.name == "post_index_writeback")
        self.assertEqual(mem_item.path(self.root), relocated)
        tlb_item = next(m for m in audit.CATALOG if m.name == "merge_pan_banks")
        tlb_path = self.root / "crates/fyrun-jit/src/tlb/asid_banks.rs"
        tlb_path.parent.mkdir(parents=True, exist_ok=True)
        tlb_path.write_text("(_, true) => BANK_EL1_PAN1,\n", encoding="utf-8")
        self.assertEqual(tlb_item.path(self.root), tlb_path)
        fallback = self.root / "crates/fyrun-jit/src/platform/fast_traps.rs"
        fallback.parent.mkdir(parents=True, exist_ok=True)
        fallback.write_text("0x5600_0000 | u64::from(imm),\n", encoding="utf-8")
        trap_item = next(m for m in audit.CATALOG if m.name == "svc_syndrome")
        self.assertNotEqual(trap_item.path(self.root), fallback)
        with self.assertRaises(FileNotFoundError):
            audit.verify_catalog(self.root, [trap_item])
        with self.assertRaisesRegex(ValueError, "invalid source package"):
            audit.verify_catalog(self.root, [replace(self.item, package="../escape")])

    def test_independent_mutants_and_exact_fraction(self):
        second = replace(self.item, name="second", before="c,", after="d,")
        seen = []

        def run(copy, item, timeout):
            self.assertEqual(timeout, 30)
            self.assertTrue(copy.is_relative_to(self.root / ".debug"))
            self.assertEqual(self.file.read_bytes(), self.original)
            data = item.path(copy).read_bytes()
            seen.append(data)
            return "failed" if b"b," in data else "passed"

        with mock.patch.object(audit, "run_case", side_effect=run):
            report = audit.audit(self.root, 30, [self.item, second])
        self.assertEqual(seen, [self.original, self.original.replace(b"a,", b"b,"),
                                self.original.replace(b"c,", b"d,")])
        self.assertEqual((report["killed"], report["total"], report["kill_rate"]), (1, 2, 0.5))
        self.assertEqual(self.file.read_bytes(), self.original)
        self.assertFalse(list((self.root / ".debug").iterdir()))

    def test_bad_control_stops_and_cleanup_on_exception(self):
        for results in [["failed"], ["passed", OSError("runner")]]:
            with mock.patch.object(audit, "run_case", side_effect=results):
                with self.assertRaises((ValueError, OSError)):
                    audit.audit(self.root, 30, [self.item])
            self.assertFalse(list((self.root / ".debug").iterdir()))
            self.assertEqual(self.file.read_bytes(), self.original)

    def test_run_case_exact_selection(self):
        for code, status, expected in [(0, "ok", "passed"), (101, "FAILED", "failed")]:
            run = audit.job_monitor.TreeResult(code, f"test {self.item.test} ... {status}\n", "")
            with mock.patch.object(audit.job_monitor, "run_tree", return_value=run) as runner:
                self.assertEqual(audit.run_case(self.root, self.item, 19), expected)
            args, kw = runner.call_args
            self.assertEqual(args[0], ["cargo", "test", "--locked", "-p", "fyrun-arm64",
                                       "--test", "arm64_isa", "--", "--exact", self.item.test])
            self.assertEqual(kw["timeout"], 19)
            self.assertEqual(Path(kw["env"]["CARGO_TARGET_DIR"]), self.root / ".debug/target")
        self.assertIn("--lib", replace(self.item, target=None).command())
        moved = replace(self.item, test_package="fyrun-jit", target="arm64_jit_core")
        self.assertEqual(moved.command()[4:7], ["fyrun-jit", "--test", "arm64_jit_core"])

    def test_no_false_kills_on_timeout_compile_error_or_zero_tests(self):
        for code, text in [(124, f"test {self.item.test} ... FAILED"), (101, "compile failed"),
                           (101, "test other ... FAILED"), (0, "running 0 tests"), (0, "ignored")]:
            run = audit.job_monitor.TreeResult(code, text, "", timed_out=code == 124)
            with mock.patch.object(audit.job_monitor, "run_tree", return_value=run):
                with self.assertRaisesRegex(ValueError, "inconclusive"):
                    audit.run_case(self.root, self.item, 5)

    def test_cli_reports_invalid_timeout(self):
        with redirect_stderr(io.StringIO()), mock.patch.object(audit, "audit") as run:
            self.assertEqual(audit.main(["mutation-audit", "--apply-temp", "--timeout", "0"]), 2)
            run.assert_not_called()


if __name__ == "__main__":
    unittest.main()
