"""Exercise both verify schedules with no Rust builds."""
import io
import json
import ntpath
import os
import posixpath
import sys
import unittest
from contextlib import redirect_stderr, redirect_stdout
from datetime import datetime, timedelta
from pathlib import Path, PurePosixPath, PureWindowsPath
from types import SimpleNamespace
from unittest import mock

sys.dont_write_bytecode = True
HERE = Path(__file__).resolve().parents[1]
if str(HERE) not in sys.path:
    sys.path.insert(0, str(HERE))

import job_monitor
import verify
import verify_split
from fixture import TempRepoTestCase

TEST = ["cargo", "test", "--locked", "--workspace"]
COMPILE = [*TEST, "--no-run", "--message-format=json-render-diagnostics"]
DOC = [*TEST, "--doc"]
REAL_TREE = job_monitor.run_tree
FINISHED = json.dumps({"reason": "build-finished", "success": True})
LIBTEST = "test result: ok. 5 passed; 0 failed; 2 ignored; 0 measured; 0 filtered out"


class VirtualClock:
    def __init__(self, start=1000.0):
        self.start = self.now = start

    def monotonic(self):
        return self.now

    def sleep(self, seconds):
        self.now += max(0.0, seconds)


def counts(row):
    return row["passed"], row["failed"], row["ignored"]


def artifact(name, **fields):
    record = dict(reason="compiler-artifact", profile={"test": True}, executable=name,
                  target={"kind": ["test"], "name": name}, package_id="path+file:///crates/pkg#0.1.0")
    record.update(fields)
    return json.dumps(record)


class VerifySplitTests(TempRepoTestCase):
    def setUp(self):
        super().setUp()
        self.target = self.root / "out"
        self.crate = self.root / "crates/pkg"
        self.crate.mkdir(parents=True)
        self.manifest = "\n".join([
            artifact("skip", profile={"test": False}),
            artifact("skip", profile={"test": 1}), artifact("skip", reason="other"),
            artifact("skip", executable=None), artifact("skip", executable=""),
            artifact("z", manifest_path=str(self.crate / "Cargo.toml")),
            artifact("a", package_id="path+file:///other#my-pkg@0.1.0",
                     target={"name": "lib", "kind": ["lib"]}),
            artifact("z"), FINISHED,
        ])
        self.patch(verify.run_static_gates, "main", lambda args: 0)
        self.patch(verify, "linux_target_installed", lambda *args: True)
        self.resolve = self.patch(verify_split, "resolve_target_dir", mock.Mock(return_value=self.target))
        self.tree = self.patch(job_monitor, "run_tree", mock.Mock(side_effect=self.fake_tree))
        self.failure = None
        self.calls = []
        self.output = {"z": LIBTEST, "a": LIBTEST + "\ntest result: ok. 3 passed; 0 failed; 1 ignored;"}

    def fake_tree(self, cmd, cwd, env, timeout):
        self.calls.append(cmd)
        if cmd == self.failure:
            output = "failure output\ntest result: FAILED. 9 passed; 1 failed; 3 ignored;"
            return job_monitor.TreeResult(101, output, "failure diagnostics")
        if cmd == DOC:
            return job_monitor.TreeResult(0, LIBTEST, "")
        if cmd == COMPILE:
            return job_monitor.TreeResult(0, self.manifest, "compiler diagnostics")
        return job_monitor.TreeResult(0, self.output.get(cmd[0], ""), "")

    def capture(self, action):
        stdout, stderr = io.StringIO(), io.StringIO()
        with redirect_stdout(stdout), redirect_stderr(stderr):
            code = action()
        self.out, self.err = stdout.getvalue(), stderr.getvalue()
        self.rows = [json.loads(s[7:]) for s in self.out.splitlines() if s.startswith("TIMING ")]
        self.steps = [r for r in self.rows if r["event"] == "step"]
        self.results = [r for r in self.rows if r["event"] == "binary"]
        for row in self.rows:
            start = datetime.fromisoformat(row["start_utc"])
            end = datetime.fromisoformat(row["end_utc"])
            self.assertEqual(start.utcoffset(), timedelta(0))
            self.assertEqual(end.utcoffset(), timedelta(0))
            self.assertGreaterEqual(end, start)
            self.assertGreaterEqual(row["queue_wait_s"], 0)
            self.assertGreaterEqual(row["exec_s"], 0)
            self.assertIsInstance(row["exit_code"], int)
        return code

    def cli_verify(self, *args):
        return self.capture(lambda: verify.main(["--repo-root", str(self.root), *args]))

    def split(self):
        return self.capture(lambda: verify_split.run_split(
            self.root, self.env, verify.STEP_TIMEOUT_S, verify_split.TimingLog()
        ))

    def test_default_and_explicit_combined_keep_one_workspace_test(self):
        for args in ((), ("--test-mode", "combined")):
            with self.subTest(args=args):
                self.calls.clear()
                self.assertEqual(self.cli_verify(*args), 0)
                self.assertEqual([c for c in self.calls if c[1] == "test"], [TEST])
                expected = ["static", "unittest tools/checks/tests", "unittest tools/bench/tests",
                            "unittest tools/bench/suite", "unittest tools/release/tests",
                            "cargo fmt", "cargo clippy", "cargo test"]
                if os.name == "nt":
                    expected.append("cargo clippy (linux cross-check)")
                self.assertEqual([r["step"] for r in self.steps], expected)
                self.assertFalse(self.results)
                self.resolve.assert_not_called()

    def test_split_cli_log_manifest_order_and_binary_environment(self):
        log = self.root / ".debug/timing/verify.jsonl"
        self.assertEqual(self.cli_verify("--test-mode", "split", "--timing-log", str(log)), 0)
        self.assertEqual([json.loads(s) for s in log.read_text(encoding="utf-8").splitlines()], self.rows)
        compile_index = len(verify.PYTHON_SUITES) + 2  # fmt and clippy precede compilation
        self.assertEqual(self.calls[compile_index:compile_index + 4], [COMPILE, ["z"], ["a"], DOC])
        self.assertNotIn(TEST, self.calls)
        self.assertIn("compiler diagnostics", self.err)
        self.assertEqual(self.out.count(LIBTEST), 3)
        test_steps = self.steps[compile_index + 1:compile_index + 4]  # static is also timed
        self.assertEqual([r["step"] for r in test_steps], ["test-compile", "test-run", "test-doc"])
        compile_row, run_row, doc_row = test_steps
        self.assertEqual(compile_row["binary_count"], 2)
        first, second = compile_row["manifest"]
        self.assertEqual(first, dict(package_id="path+file:///crates/pkg#0.1.0", package_name="pkg",
                                     target_name="z", target_kind=["test"], manifest_dir=str(self.crate),
                                     executable="z"))
        self.assertEqual(second["target_kind"], ["lib"])
        self.assertEqual((run_row["executed"], run_row["total"], doc_row["exit_code"]), (2, 2, 0))
        self.assertEqual(list(map(counts, self.results)), [(5, 0, 2), (8, 0, 3)])
        self.assertEqual(counts(run_row), (13, 0, 5))
        self.assertEqual([(r["index"], r["total"], r["target_name"], r["executable"], r["timed_out"])
                          for r in self.results], [(1, 2, "z", "z", False), (2, 2, "lib", "a", False)])
        calls = self.tree.call_args_list[compile_index + 1:compile_index + 3]
        for call, directory, package in zip(calls, [self.crate, self.root], ["pkg", "my-pkg"]):
            _, cwd, env = call.args
            self.assertEqual(cwd, str(directory))
            self.assertEqual(env["CARGO_MANIFEST_DIR"], cwd)
            self.assertEqual(env["CARGO_PKG_NAME"], package)
            self.assertEqual(env["RUST_TEST_THREADS"], "4")
            key = "DYLD_FALLBACK_LIBRARY_PATH" if sys.platform == "darwin" else "LD_LIBRARY_PATH"
            key = "PATH" if os.name == "nt" else key
            debug = self.target / "debug"
            self.assertEqual(env[key].split(os.pathsep)[:2], [str(debug / "deps"), str(debug)])
            for key in ("TEMP", "TMP", "TMPDIR"):
                self.assertEqual(env[key], str(self.root / ".debug/tmp"))

    def test_binary_library_paths_precede_inherited_entries_on_all_hosts(self):
        for platform, key, path, module in [
            ("win32", "PATH", PureWindowsPath("D:/build"), ntpath),
            ("linux", "LD_LIBRARY_PATH", PurePosixPath("/build"), posixpath),
            ("darwin", "DYLD_FALLBACK_LIBRARY_PATH", PurePosixPath("/build"), posixpath),
        ]:
            windows = platform == "win32"
            host = SimpleNamespace(name="nt" if windows else "posix", path=module, pathsep=module.pathsep)
            parts = ("debug", "tests", "clang64/bin", "bin")
            debug, extra, clang, tools = (str(path / part) for part in parts)
            deps = str(path / "debug/deps")
            duplicate = deps.upper() if windows else deps
            inherited = module.pathsep.join([clang, duplicate, tools])
            with self.subTest(platform=platform), mock.patch.object(verify_split, "os", host), \
                    mock.patch.object(sys, "platform", platform):
                for parent, prefix in [(extra, [deps, debug, extra]), (duplicate, [deps, debug])]:
                    env = {key: inherited}
                    verify_split._library_path(env, path, module.join(parent, "binary"))
                    self.assertEqual(env[key].split(module.pathsep), [*prefix, clang, tools])

    def test_unparsed_summary_does_not_look_like_zero_tests(self):
        self.output["a"] = "custom harness"
        self.assertEqual(self.split(), 1)
        self.assertIn("unparseable test summary", self.err)
        self.assertNotIn(DOC, self.calls)
        self.assertIn("custom harness", self.out)
        self.assertEqual(counts(self.results[1]), (None, None, None))
        self.assertEqual(counts(self.steps[1]), (None, None, None))

    def test_fail_fast(self):
        for cmd, count, executed in [(COMPILE, 1, 0), (["z"], 2, 1), (DOC, 4, 2)]:
            with self.subTest(cmd=cmd):
                self.calls.clear()
                self.failure = cmd
                self.assertEqual(self.split(), 1)
                self.assertEqual(self.calls, [COMPILE, ["z"], ["a"], DOC][:count])
                self.assertEqual(len(self.results), executed)
                self.assertEqual(self.steps[-1]["exit_code"], 1)
                self.assertIn("failure diagnostics", self.err)
                if cmd == ["z"]:
                    self.assertEqual(self.results[0]["exit_code"], 101)
                    self.assertFalse(self.results[0]["timed_out"])
                    self.assertEqual(self.steps[-1]["executed"], 1)
                    self.assertEqual(counts(self.results[0]), (9, 1, 3))
                    self.assertEqual(counts(self.steps[-1]), (9, 1, 3))
                    self.assertIn("failure output", self.out)

    def test_empty_manifest_cannot_pass_the_workspace(self):
        self.manifest = artifact("none", executable=None) + "\n" + FINISHED
        self.assertEqual(self.split(), 1)
        self.assertEqual(self.calls, [COMPILE])
        self.assertEqual(self.steps[0]["manifest"], [])

    def assert_rejected_manifest(self, *tail):
        self.calls.clear()
        self.manifest = "\n".join([artifact("z"), *tail])
        self.assertEqual(self.split(), 1)
        self.assertEqual(self.calls, [COMPILE])
        self.assertEqual([r["step"] for r in self.rows], ["test-compile"])
        self.assertEqual(self.steps[0]["exit_code"], 1)

    def test_valid_artifact_then_truncated_json_is_rejected_even_with_success(self):
        self.assert_rejected_manifest('{"reason":"compiler-art', FINISHED)

    def test_valid_artifact_without_build_finished_is_rejected(self):
        self.assert_rejected_manifest()

    def test_valid_artifact_then_unsuccessful_build_is_rejected(self):
        for value in (False, 1, "true", None):
            with self.subTest(value=value):
                self.assert_rejected_manifest(json.dumps({"reason": "build-finished", "success": value}))

    def test_non_object_and_output_after_build_finished_are_rejected(self):
        for line in ("null", "[]", "42", '"string"'):
            with self.subTest(line=line):
                self.assert_rejected_manifest(line, FINISHED)
        self.assert_rejected_manifest(FINISHED, artifact("extra"))

    def test_bad_stream_does_not_hide_diagnostics_or_override_timeout(self):
        diagnostic = {"reason": "compiler-message", "message": {"rendered": "late diagnostic"}}
        stream = "\n".join([artifact("z"), "{", "null", json.dumps(diagnostic)])
        for child, timed_out, expected in [(101, False, 1), (124, True, 124)]:
            with self.subTest(child=child):
                self.tree.side_effect = None
                self.tree.return_value = job_monitor.TreeResult(child, stream, "", timed_out)
                self.assertEqual(self.split(), expected)
                self.assertIn("late diagnostic", self.err)
                self.assertEqual(self.steps[0]["exit_code"], expected)
                self.assertEqual(len(self.rows), 1)

    def test_zero_initial_budget_does_not_launch(self):
        self.patch(verify, "STEP_TIMEOUT_S", 0)
        self.assertEqual(self.split(), 124)
        self.resolve.assert_not_called()
        self.tree.assert_not_called()
        self.assertEqual(self.steps[0]["exit_code"], 124)

    def test_no_next_launch_after_compile_exhausts_the_budget(self):
        clock = self.patch(verify_split, "time", VirtualClock())

        def consume(cmd, *args, **kwargs):
            clock.sleep(600)
            return self.fake_tree(cmd, *args, **kwargs)

        self.tree.side_effect = consume
        self.assertEqual(self.split(), 124)
        self.assertEqual(self.calls, [COMPILE])
        self.assertEqual(self.steps[-1]["exit_code"], 124)

    def test_remaining_budget_kills_python_tree_and_skips_next_binary_and_docs(self):
        clock = self.patch(verify_split, "time", VirtualClock())
        script = (
            "import os, subprocess, sys, time\n"
            "child = subprocess.Popen([sys.executable, '-B', '-c', 'import time; time.sleep(90)'])\n"
            "print(os.getpid(), child.pid, flush=True)\n"
            "time.sleep(90)"
        )
        pids = []

        def observed(cmd, cwd, env, timeout):
            if cmd == COMPILE:
                clock.sleep(597)
                return self.fake_tree(cmd, cwd, env, timeout)
            self.assertEqual(cmd, ["z"])
            self.assertAlmostEqual(timeout, 3, delta=0.1)
            result = REAL_TREE([sys.executable, "-B", "-c", script], cwd, env, timeout)
            clock.sleep(timeout)
            pids.extend(map(int, result.stdout.split()))
            return result

        self.tree.side_effect = observed
        self.assertEqual(self.split(), 124)
        self.assertEqual(len(pids), 2)
        self.assertFalse(any(job_monitor.is_alive(pid) for pid in pids))
        self.assertTrue(self.results[0]["timed_out"])
        self.assertEqual(self.steps[-1]["exit_code"], 124)


if __name__ == "__main__":
    unittest.main()
