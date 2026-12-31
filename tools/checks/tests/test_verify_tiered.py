"""Focused diff, failure ordering, and parallel test discovery checks."""
import io
import sys
import threading
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path
from unittest.mock import Mock, patch

HERE = Path(__file__).resolve().parents[1]
if str(HERE) not in sys.path:
    sys.path.insert(0, str(HERE))

import job_monitor
import verify
from fixture import TempRepoTestCase


class TierTests(TempRepoTestCase):
    def setUp(self):
        super().setUp()
        self.gates = self.patch(verify.run_static_gates, "main", Mock(return_value=0))
        self.step = self.patch(verify, "run_step", Mock(return_value=0))
        self.patch(verify, "linux_target_installed", lambda *_: True)
        self.diff = self.patch(verify, "changed_paths", Mock(return_value={"tools/checks/a.py"}))

    def invoke(self, *args):
        self.step.reset_mock()
        with redirect_stdout(io.StringIO()) as out, redirect_stderr(io.StringIO()):
            code = verify.main(["--repo-root", str(self.root), *args])
        self.output = out.getvalue()
        self.commands = [call.args[1] for call in self.step.call_args_list]
        return code

    def test_l0_and_missing_base(self):
        self.assertEqual(self.invoke("--tier", "l0"), 0)
        self.assertEqual(self.commands, [])
        self.assertEqual(self.invoke("--tier", "l1"), 1)
        self.gates.assert_called_once()
        self.diff.side_effect = ValueError("invalid base")
        self.assertEqual(self.invoke("--tier", "l1", "--base", "unknown"), 1)

    def test_full_l2_and_default_do_not_narrow(self):
        n = len(verify.PYTHON_SUITES)
        for flags in ([], ["--tier", "full"], ["--tier", "l2"]):
            self.assertEqual(self.invoke("--base", "HEAD", *flags), 0)
            self.assertIn(["cargo", "test", "--locked", "--workspace"], self.commands)
            self.assertIn("--workspace", self.commands[n + 1])
            self.assertIn("cargo", self.commands[n])
            for command in self.commands:
                if verify.LINUX_TARGET in command:
                    self.assertIn("--workspace", command)
        self.diff.assert_not_called()

    def test_python_and_docs_still_run_every_suite_and_static_gates(self):
        self.diff.return_value = {"tools/x.py", "docs/BENCHMARKS.md", "README.md"}
        flags = ["--tier", "l1", "--base", "main"]
        self.assertEqual(self.invoke(*flags), 0)
        self.diff.assert_called_once_with(self.root, "main")
        self.assertEqual(self.gates.call_args.args[0][-2:], flags[2:])
        self.assertIn("SKIPPED_RUST (pure python/docs diff)", self.output)
        self.assertEqual([cmd[cmd.index("-s") + 1] for cmd in self.commands],
                         [folder for folder, _ in verify.PYTHON_SUITES])
        self.gates.return_value = 1
        self.assertEqual(self.invoke(*flags), 1)
        self.assertEqual(self.commands, [])

    def test_rust_packages_deduplicated_and_unknown_inputs_fall_back(self):
        self.write("crates/x/Cargo.toml", '[package]\nname="oracle"\n')
        self.write("Cargo.toml", '[package]\nname="cli"\n')
        self.diff.return_value = {"src/a.rs", "crates/x/src/b.rs", "crates/x/Cargo.toml", "tools/x.py"}
        self.assertEqual(self.invoke("--tier", "l1", "--base", "base"), 0)
        n = len(verify.PYTHON_SUITES)
        self.assertEqual(self.commands[n], ["cargo", "fmt", "--all", "--", "--check"])
        flags = ["--locked", "-p", "cli", "-p", "oracle"]
        self.assertEqual(self.commands[n + 1:], [
            ["cargo", "clippy", *flags, "--all-targets", "--", "-D", "warnings"],
            ["cargo", "test", *flags],
        ])
        for path in ("Cargo.lock", "Cargo.toml", ".cargo/config.toml", "docs/x.rs", "tools/x/Cargo.toml",
                     "crates/removed/src/lib.rs"):
            self.assertEqual(verify.l1_targets(self.root, {path}), ["--workspace"])

    def test_native_gpu_contract_selects_both_machine_suites(self):
        self.write("crates/fyrun-testkit/Cargo.toml", '[package]\nname="fyrun-testkit"\n')
        targets = verify.l1_targets(self.root, {"crates/fyrun-testkit/src/native_gpu.rs"})
        self.assertEqual(targets, [
            "-p", "fyrun-machine-arm64", "-p", "fyrun-machine-x86", "-p", "fyrun-testkit",
        ])

    def test_fixture_changes_select_all_arm_consumers_in_l1_and_feedback(self):
        names = ["fyrun-arm64", "fyrun-jit", "fyrun-machine-arm64", "fyrun-testkit"]
        members = [f"crates/{name}" for name in names]
        self.write("Cargo.toml", f"[workspace]\nmembers={members!r}\n")
        for name in names:
            self.write(f"crates/{name}/Cargo.toml", f'[package]\nname="{name}"\n')
        arm = "crates/fyrun-testkit/src/arm64"
        self.diff.return_value = {f"{arm}/fixtures/harness.rs"}
        self.assertEqual(self.invoke("--tier", "l1", "--base", "base"), 0)
        flags = [arg for name in names for arg in ("-p", name)]
        self.assertIn(["cargo", "clippy", "--locked", *flags, "--all-targets", "--", "-D", "warnings"],
                      self.commands)
        self.assertIn(["cargo", "test", "--locked", *flags], self.commands)
        with patch.object(verify.run_static_gates, "changed_paths", self.diff), redirect_stdout(io.StringIO()) as out:
            verify.run_static_gates.feedback(self.root, "base")
        self.assertIn("cargo test --locked " + " ".join(flags), out.getvalue())
        for sibling in ("tier2_diff.rs", "fixtures_other/mod.rs"):
            self.assertEqual(verify.l1_targets(self.root, {f"{arm}/{sibling}"}), ["-p", "fyrun-testkit"])

    def test_parallel_files_are_isolated_and_diagnostics_are_sorted(self):
        for name in ("b", "a"):
            self.write(f"tools/checks/tests/test_{name}.py", "")
        barrier = threading.Barrier(2, timeout=5)
        paths = set()

        def execute(cmd, cwd, env, timeout):
            self.assertEqual(cwd, self.root)
            self.assertEqual(env["TEMP"], env["TMPDIR"])
            paths.add(env["TEMP"])
            barrier.wait()
            return job_monitor.TreeResult(9, "", "error " + cmd[-1])

        with patch.object(job_monitor, "run_tree", execute), redirect_stderr(io.StringIO()) as err:
            with redirect_stdout(io.StringIO()):
                code = verify.main(["--repo-root", str(self.root), "--tier", "l1", "--base", "base"])
        self.assertEqual(code, 1)
        self.assertEqual(len(paths), 2)
        self.assertTrue(all(not Path(p).exists() for p in paths))
        self.assertLess(err.getvalue().index("error test_a"), err.getvalue().index("error test_b"))
        self.assertEqual(err.getvalue().count("exit 9"), 2)
        self.step.assert_not_called()
        timeout = job_monitor.TreeResult(124, "", "", timed_out=True)
        with patch.object(job_monitor, "run_tree", return_value=timeout):
            self.assertEqual(self.invoke("--tier", "l1", "--base", "base"), 124)
