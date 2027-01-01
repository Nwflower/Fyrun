"""Exercise static quality gates with real Git snapshots."""
import io
import json
import os
import re
import subprocess
import sys
import time
import unittest
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path
from unittest.mock import patch

HERE = Path(__file__).resolve().parents[1]
if str(HERE) not in sys.path:
    sys.path.insert(0, str(HERE))

import check_assets
import check_dependencies
import check_errors
import check_layout
import check_naming
import check_secrets
import check_size
import check_stubs
import check_test_targets
import clean_debug
import run_static_gates
import verify
import verify_split
from fixture import TempRepoTestCase
from workspace import Workspace, member_manifests

HEADER = "-----BEGIN " + "OPENSSH PRIVATE KEY-----"


class Governance(TempRepoTestCase):
    def git(self, *args):
        return subprocess.check_output(
            ["git", "-c", "core.autocrlf=false", "-c", "user.name=Fixture",
             "-c", "user.email=fixture@example.invalid",
             "-c", "commit.gpgsign=false", *args], cwd=self.root, text=True, timeout=20,
        ).strip()

    def setUp(self):
        super().setUp()
        self.git("init", "-q")
        self.write("src/main.rs", "fn main() {}\n")
        self.write("tests/cli.rs", "")
        self.write("tools/old.txt", "ok\n")
        self.base = self.commit()

    def commit(self):
        self.git("add", "-A")
        self.git("commit", "-qm", "fixture")
        return self.git("rev-parse", "HEAD")

    def test_clean_fyrun_layout_passes(self):
        for rel in (
            "CONTRIBUTING.md", "Cargo.lock", "Cargo.toml", "LICENSE",
            "README.md", "README.zh-CN.md", "THIRD_PARTY_NOTICES.md", "rustfmt.toml",
            ".editorconfig", ".gitattributes", ".gitignore", "LOCAL.md",
            ".cargo/config.toml", ".github/workflows/ci.yml",
            "docs/ARCHITECTURE.md", "docs/assets/banner.svg",
            "docs/guides/quickstart.md", "docs/reference/cli-and-control.md",
            "tools/checks/run_static_gates.py", "tools/bench/cli.py",
            "tools/release/package_runtime.py",
        ):
            self.write(rel, "<svg/>" if rel.endswith(".svg") else "ok\n")
        members = [f"crates/{crate}" for crate in sorted(check_layout.DIRECTORIES["crates"])]
        self.write("Cargo.toml", f"[workspace]\nmembers = {json.dumps(members)}\n")
        for crate in check_layout.DIRECTORIES["crates"]:
            self.write(f"crates/{crate}/Cargo.toml", f'[package]\nname = "{crate}"\n')
        self.git("rm", "-qf", "src/main.rs", "tests/cli.rs", "tools/old.txt")
        ws = Workspace(self.root)
        self.assertEqual(list(check_layout.check(ws)), [])
        self.assertEqual(list(check_assets.check(ws)), [])

    def test_layout_rejects_internal_entries(self):
        for bad in ("AGENTS.md", "HANDOFF.md", ".agents/skills/demo.md", "docs/specs/a.md"):
            path = self.write(bad, "internal\n")
            issues = list(check_layout.check(Workspace(self.root)))
            self.assertTrue(any(bad.split("/")[0] in item for item in issues), issues)
            path.unlink()

    def test_root_rust(self):
        ws = Workspace(self.root)
        self.assertFalse(list(check_errors.check(ws)))
        self.assertFalse(check_stubs.violations(self.root))
        self.write("src/main.rs", "fn main() { value.unwrap(); todo!() }\n")
        self.assertIn("src/main.rs:1", next(check_errors.check(ws)))
        self.assertIn("src/main.rs:1", check_stubs.violations(self.root)[0])
        self.write("src/main.rs", "#[cfg(test)]\nmod tests { fn test() { value.unwrap(); } }\n")
        self.assertFalse(list(check_errors.check(ws)))

    def test_runtime_paths_are_independent_of_the_build_tree(self):
        runtime = "crates/fyrun-core/src/restore.rs"
        path = 'const ROOT: &str = env!("CARGO_MANIFEST_DIR");'
        self.write(runtime, f"// {path}\n#[cfg(test)]\nmod tests {{ {path} }}\n")
        self.write("crates/fyrun-testkit/src/files.rs", path)
        self.write("crates/fyrun-core/build.rs", path)
        self.assertFalse(list(check_errors.check(Workspace(self.root))))
        for macro in ("env!", "option_env!"):
            self.write(runtime, path.replace("env!", macro))
            issues = list(check_errors.check(Workspace(self.root)))
            self.assertEqual(len(issues), 1)
            self.assertIn(f"{runtime}:1: runtime paths", issues[0])

    def test_cli_architecture_isolation(self):
        cli = "crates/fyrun/src"
        with patch.object(check_dependencies, "run_cmd", return_value=(0, "{}", "")):
            self.write(f"{cli}/arm64_bad.rs", "use fyrun_machine_x86::HostRngBackend;\n")
            issues = check_dependencies.collect_violations(self.root)
            self.assertEqual(len(issues), 1)
            self.assertIn("arm64_bad.rs:1", issues[0])
            self.assertIn("fyrun_machine_x86", issues[0])
            self.write(f"{cli}/arm64_bad.rs", "// fyrun_machine_x86\nuse fyrun_host::HostRngBackend;\n")
            self.write(f"{cli}/device_resources.rs", "use fyrun_machine_x86::Machine;\n")
            self.assertFalse(check_dependencies.collect_violations(self.root))
            for prefix in ("q35", "boot", "x86"):
                path = self.write(f"{cli}/{prefix}_bad.rs", "type Cpu = ::fyrun_arm64::CpuState;\n")
                issues = check_dependencies.collect_violations(self.root)
                self.assertEqual(len(issues), 1)
                self.assertIn(path.name, issues[0])
                self.assertIn("fyrun_arm64", issues[0])
                path.unlink()
            nested_arm64 = self.write(f"{cli}/arm64/sub/runner.rs", "use fyrun_machine_x86::Machine;\n")
            issues = check_dependencies.collect_violations(self.root)
            self.assertEqual(len(issues), 1)
            self.assertIn("arm64/sub/runner.rs:1", issues[0])
            self.assertIn("fyrun_machine_x86", issues[0])
            nested_arm64.unlink()
            nested_x86 = self.write(f"{cli}/x86/sub/runner.rs", "use fyrun_arm64::CpuState;\n")
            issues = check_dependencies.collect_violations(self.root)
            self.assertEqual(len(issues), 1)
            self.assertIn("x86/sub/runner.rs:1", issues[0])
            self.assertIn("fyrun_arm64", issues[0])
            nested_x86.unlink()

    def test_shared_does_not_link_machines_even_with_aliases(self):
        rel = "crates/fyrun/src/shared/selection.rs"
        self.write(rel, '// fyrun_arm64\nconst DOC: &str = r#"fyrun_machine_x86"#;\n')
        self.assertFalse(check_dependencies.cli_arch_violations(self.root))
        aliases = [{"name": "fyrun-machine-arm64", "rename": "arm-board"}]
        for name in ("arm_board", "fyrun_machine_arm64", "fyrun_arm64", "fyrun_machine_x86", "fyrun_jit"):
            self.write(rel, f"use ::{name}::Options as Selection;\n")
            issues = check_dependencies.cli_arch_violations(self.root, aliases)
            self.assertEqual(len(issues), 1)
            self.assertIn(name, issues[0])

    def test_explicit_members_and_metadata_must_agree(self):
        self.write("Cargo.toml", '[workspace]\nmembers = ["crates/fyrun"]\n')
        self.write("crates/fyrun/Cargo.toml", '[package]\nname="wrong"\n')
        with self.assertRaisesRegex(ValueError, "mismatched"):
            member_manifests(self.root)
        self.write("crates/fyrun/Cargo.toml", '[package]\nname="fyrun"\n')
        self.assertEqual(set(member_manifests(self.root)), {"fyrun"})
        self.write("crates/fyrun-devices/Cargo.toml", '[package]\nname="fyrun-devices"\n')
        problems = list(check_layout.check(Workspace(self.root)))
        self.assertIn("undeclared workspace directory: crates/fyrun-devices", problems)
        with patch.object(check_dependencies, "run_cmd", return_value=(0, "{}", "")):
            self.assertTrue(check_dependencies.collect_violations(self.root))
        for members in [["crates/fyrun"] * 2, ["../fyrun"], ["crates/*"], ["crates/no-such-package"]]:
            self.write("Cargo.toml", f"[workspace]\nmembers = {json.dumps(members)}\n")
            with self.assertRaises(ValueError):
                member_manifests(self.root)

    def test_only_guarded_arm64_test_fixtures_may_unwrap(self):
        directory = "crates/fyrun-testkit/src/arm64"
        self.write(f"{directory}/fixtures/mod.rs", "fn fixture() { foo.unwrap(); }")
        self.write(f"{directory}/mod.rs", "pub mod fixtures;\n")
        self.assertTrue(list(check_errors.check(Workspace(self.root))))
        self.write(f"{directory}/mod.rs", '#[cfg(feature = "arm64-fixtures")]\npub mod fixtures;\n')
        self.assertFalse(list(check_errors.check(Workspace(self.root))))
        self.write(f"{directory}/fixtures/mod.rs", 'fn fixture() { panic!("no"); }')
        self.write(f"{directory}/fixtures_extra.rs", 'fn fixture() { foo.expect("x"); }')
        self.assertEqual(len(list(check_errors.check(Workspace(self.root)))), 2)

    def test_secrets_names_staged_content_and_chunk_boundary(self):
        self.assertFalse(list(check_secrets.check(Workspace(self.root))))
        for name in ("id_rsa", "ID_ED25519", "a.PEM", "a.key", "x.p12", "y.pfx"):
            self.assertTrue(check_secrets.credential_name(name))
        self.write("tools/key.txt", HEADER)
        self.git("add", "tools/key.txt")
        self.write("tools/key.txt", "clean")
        self.write("tools/chunk", " " * (1024 * 1024 - 5) + HEADER)
        failures = list(check_secrets.check(Workspace(self.root)))
        self.assertEqual(len(failures), 2)
        self.assertTrue(all("private key header" in item for item in failures))
        self.assertNotIn(HEADER, str(failures))
        for kind in ("RSA ", "EC ", "PGP ", "ENCRYPTED ", ""):
            self.assertTrue(check_secrets.PRIVATE_KEY.search(f"-----BEGIN {kind}PRIVATE KEY-----".encode()))
        key = self.write(".debug/kvm-vm/id_ed25519", HEADER)
        self.assertEqual(len(list(check_secrets.audit_debug(self.root))), 1)
        self.assertEqual(key.read_text(), HEADER)
        self.assertIn(check_secrets, run_static_gates.GATES)

    def test_naming_scope_has_no_legacy_exemptions(self):
        self.assertIn(check_naming, run_static_gates.GATES)
        self.assertEqual(check_naming.LEGACY_PATHS, frozenset())
        blocked = {
            "src/wave_foo.rs", "tests/arm64_r9_test.rs", "docs/26b131-new.md",
            "crates/demo/src/nested/phase12_timer.rs", "crates/demo/tests/host_k8.rs",
            "docs/redteam.md", "docs/jit-wg-loop.md", "src/jit_wc_register.rs",
            "crates/demo/src/wave_d.rs", "crates/fyrun-machine-x86/src/wave_d.rs",
            "crates/fyrun-machine-x86/tests/q35_wave_d_devices.rs", "docs/CLI-WAVE-Z.md",
            "src/wave_foo/uart.rs", "crates/demo/tests/support/host_k8.rs",
            "tests/helpers/redteam.rs",
            "crates/fyrun-machine-x86/tests/q35_wave_d_support/a.rs",
            "tests/p0/a.rs", "crates/fyrun-host/tests/p0/a.rs",
            "crates/fyrun-host/tests/host_p0.rs", "crates/fyrun-hypervisor-kvm/tests/kvm_p0.rs",
            "crates/fyrun-hypervisor-whp/tests/whp_p0.rs", "src/e006.rs",
            "crates/fyrun-testkit/src/amd64/e006.rs", "crates/fyrun-testkit/src/arm64/e005.rs",
            "crates/fyrun-testkit/tests/amd64/q35_temp.rs",
        }
        allowed = {
            "crates/demo/src/vmapple.rs", "tests/gicv3.rs", "docs/ARCHITECTURE.md",
            "docs/guides/quickstart.md", "docs/reference/cli-and-control.md",
            "crates/demo/src/foo_template.rs", "crates/demo/src/p01_helper.rs",
            "crates/demo/src/sp0.rs",
        }
        for path in blocked | allowed:
            self.write(path, "")
        self.commit()
        issues = list(check_naming.check(Workspace(self.root)))
        self.assertEqual({issue.split(":")[0] for issue in issues}, blocked)

    def test_core_warnings_and_universal_hard_limit(self):
        self.assertEqual(check_size.HARD_LIMIT, 750)
        cases = (
            ("crates/fyrun-arm64/src/jit/tlb.rs", 600, None),
            ("crates/fyrun-devices/src/nvme.rs", 650, None),
            ("crates/fyrun-core/src/bus.rs", 660, 650),
            ("crates/fyrun-hypervisor/src/lib.rs", 750, 650),
            ("crates/fyrun-hypervisor-kvm/src/vcpu.rs", 651, 650),
            ("crates/fyrun-machine-x86/src/boot.rs", 751, None),
            ("crates/fyrun-core/tests/bus.rs", 550, 500),
            ("crates/fyrun-core/src/bus_tests.rs", 550, 500),
            ("crates/fyrun-core/src/tests/bus.rs", 550, 500),
            ("crates/fyrun-testkit/src/lib.rs", 550, 500),
            ("tools/checks/helper.py", 550, 500),
            ("tools/checks/helper.py", 751, None),
        )
        for name, count, warning in cases:
            with self.subTest(name=name, count=count), redirect_stdout(io.StringIO()) as out:
                path = self.write(name, "\n" * count)
                errors = list(check_size.check(Workspace(self.root)))
                path.unlink()
                expected = f"WARN {name}: {count} lines exceeds {warning}\n" if warning else ""
                self.assertEqual(out.getvalue(), expected)
                self.assertEqual(errors, [f"{name}: 751 lines exceeds hard cap 750"] if count > 750 else [])

    def test_dev_feedback_real_changes_and_timings(self):
        (self.root / "tools/old.txt").unlink()
        (self.root / "src/main.rs").unlink()
        (self.root / "src").rmdir()
        (self.root / "tests/cli.rs").unlink()
        (self.root / "tests").rmdir()
        self.write("Cargo.toml", '[workspace]\nmembers = ["crates/fyrun", "crates/fyrun-core", "crates/fyrun-devices"]\n')
        self.write("Cargo.lock", "")
        self.write("crates/fyrun/Cargo.toml", '[package]\nname = "fyrun"\n')
        self.write("crates/fyrun/src/main.rs", "fn main() {}\n")
        self.write("crates/fyrun-core/Cargo.toml", '[package]\nname = "fyrun-core"\n')
        self.write("crates/fyrun-devices/Cargo.toml", '[package]\nname = "fyrun-devices"\n')
        base = self.commit()
        self.write("crates/fyrun-core/src/bus.rs", "")
        self.commit()
        self.write("crates/fyrun-core/src/bus_tests.rs", "")
        self.write("crates/fyrun/src/main.rs", "fn main() { }\n")
        self.git("add", "crates/fyrun/src/main.rs")
        self.write("crates/fyrun-core/src/io.rs", "")
        args = ["--repo-root", str(self.root), "--base", base]
        with patch.object(run_static_gates.check_dependencies, "collect_violations", return_value=[]):
            with redirect_stdout(io.StringIO()) as out:
                self.assertEqual(run_static_gates.main(args), 0, out.getvalue())
            self.assertEqual(out.getvalue(), "EXECUTED=11\n")
            with redirect_stdout(io.StringIO()) as out:
                self.assertEqual(run_static_gates.main(args + ["--dev-feedback"]), 0, out.getvalue())
            output = out.getvalue()
            self.assertEqual(len(re.findall(r"(?m)^TIMING \w+ [\d.]+ ms$", output)), 11)
            self.assertIn("CHANGED=4 IMPLEMENTATION_MODULES=3 PACKAGES=fyrun,fyrun-core", output)
            self.assertIn("cargo test --locked -p fyrun -p fyrun-core\n", output)
            self.write("crates/fyrun-core/src/io.rs", "\n" * 751)
            with redirect_stdout(io.StringIO()) as out:
                self.assertEqual(run_static_gates.main(args + ["--dev-feedback"]), 1)
            self.assertIn("exceeds hard cap 750", out.getvalue())
        with redirect_stderr(io.StringIO()):
            self.assertEqual(run_static_gates.main(["--dev-feedback"]), 1)
            self.assertEqual(run_static_gates.main(args + ["--dev-feedback", "--skip-cargo"]), 1)

    def test_per_package_ratchet_and_nested_module(self):
        self.write("crates/fyrun/Cargo.toml", '[package]\nname = "fyrun"\n')
        self.write("crates/fyrun/tests/cli.rs", "fn main() {}\n")
        self.write("crates/fyrun/tests/support/helper.rs", "")
        self.write("crates/fyrun-core/Cargo.toml", '[package]\nname = "fyrun-core"\n')
        self.write("crates/fyrun-core/tests/a.rs", "")
        self.write("crates/fyrun-core/tests/b.rs", "")
        (self.root / "tests/cli.rs").unlink()
        self.commit()
        self.write("tools/old.txt", "baseline2\n")
        self.commit()
        self.assertFalse(list(check_test_targets.check(Workspace(self.root))))
        self.write("crates/fyrun/tests/extra.rs", "")
        self.assertIn("exceed ratchet 1", next(check_test_targets.check(Workspace(self.root))))
        (self.root / "crates/fyrun/tests/extra.rs").unlink()
        self.write("crates/fyrun/tests/extra/main.rs", "")
        self.assertIn("exceed ratchet 1", next(check_test_targets.check(Workspace(self.root))))
        (self.root / "crates/fyrun/tests/extra/main.rs").unlink()
        self.write("crates/sub/fyrun/tests/hidden.rs", "")
        self.assertIn("exceed ratchet 0", next(check_test_targets.check(Workspace(self.root))))
        (self.root / "crates/sub/fyrun/tests/hidden.rs").unlink()
        self.write("crates/fyrun/tests/staged_only.rs", "")
        self.git("add", "crates/fyrun/tests/staged_only.rs")
        (self.root / "crates/fyrun/tests/staged_only.rs").unlink()
        issues = list(check_test_targets.check(Workspace(self.root)))
        self.assertTrue(any("staged workspace:" in item for item in issues), issues)
        self.git("reset", "-q", "HEAD", "--", "crates/fyrun/tests/staged_only.rs")
        for mode in ("git_mv", "unstaged", "staged_rewrite"):
            with self.subTest(mode=mode):
                self.write("crates/fyrun-devices/Cargo.toml", '[package]\nname = "fyrun"\n')
                (self.root / "crates/fyrun-devices/tests").mkdir(parents=True, exist_ok=True)
                if mode == "git_mv":
                    self.git("mv", "crates/fyrun/tests/cli.rs", "crates/fyrun-devices/tests/cli.rs")
                    self.write("crates/fyrun-devices/tests/extra.rs", "")
                elif mode == "unstaged":
                    (self.root / "crates/fyrun/tests/cli.rs").unlink()
                    self.write("crates/fyrun-devices/tests/one.rs", "// new content 1\n")
                    self.write("crates/fyrun-devices/tests/two.rs", "// new content 2\n")
                else:
                    self.git("rm", "-q", "crates/fyrun/tests/cli.rs", "crates/fyrun/Cargo.toml")
                    self.write("crates/fyrun-devices/tests/one.rs", "// completely rewritten 1\n")
                    self.write("crates/fyrun-devices/tests/two.rs", "// completely rewritten 2\n")
                    self.git("add", "crates/fyrun-devices")
                (self.root / "crates/fyrun-core/tests/b.rs").unlink()
                issues = list(check_test_targets.check(Workspace(self.root)))
                self.assertTrue(
                    any("crates/fyrun-devices: 2" in item and "ratchet 1" in item for item in issues),
                    f"{mode}: {issues}",
                )
                self.git("reset", "--hard", "-q", "HEAD")
                self.git("clean", "-fdq")

    def test_target_ownership_through_rename_and_split(self):
        self.git("rm", "-q", "tests/cli.rs")
        old = "crates/vmm-core"
        core = "crates/fyrun-core"
        control = "crates/fyrun-control"
        self.write(f"{old}/Cargo.toml", '[package]\nname="vmm-core"\n')
        self.write(f"{old}/tests/control_session.rs", "")
        self.write(f"{old}/tests/core_concurrency.rs", "")
        baseline = self.commit()
        self.git("mv", old, core)
        self.write(f"{core}/Cargo.toml", '[package]\nname="fyrun-core"\n')
        self.commit()

        def issues():
            return list(check_test_targets.check(Workspace(self.root), baseline))

        source, dest = f"{core}/tests/control_session.rs", f"{control}/tests/control_session.rs"
        self.write(f"{control}/Cargo.toml", '[package]\nname="fyrun-control"\n')
        self.write(dest, "")
        self.assertTrue(any("unique transfer" in problem for problem in issues()))
        self.git("rm", "-q", source)
        partial = issues()
        self.assertTrue(any("staged workspace" in problem for problem in partial), partial)
        self.git("add", control)
        self.assertEqual(issues(), [])
        self.commit()
        self.assertEqual(issues(), [])
        (self.root / dest).unlink()
        self.write(f"{control}/tests/impostor.rs", "")
        self.assertTrue(any("unique transfer" in problem for problem in issues()))

    def test_unmigrated_target_cannot_fund_another_package(self):
        source = {"crates/vmm-arm64-exec": "vmm-arm64-exec"}
        historical = check_test_targets.targets(
            ["crates/vmm-arm64-exec/tests/arm64_isa.rs",
             "crates/vmm-arm64-exec/tests/arm64_jit_core.rs"], source,
        )
        dest = {"crates/fyrun-arm64": "fyrun-arm64", "crates/fyrun-jit": "fyrun-jit"}
        invalid = ["crates/fyrun-jit/tests/arm64_jit_core.rs", "crates/fyrun-jit/tests/arm64_isa.rs"]
        problems = list(check_test_targets.check_view("workspace", invalid, dest, [historical], 2))
        self.assertTrue(any("ratchet 1" in item for item in problems), problems)
        self.assertEqual(sum(check_test_targets.LIMITS.values()), 54)

    def test_cargo_targets_and_path_ratchet_must_match(self):
        source = self.root / "tests/cli.rs"
        target = dict(name="cli", kind=["test"], src_path=str(source))
        package = dict(manifest_path=str(self.root / "Cargo.toml"), targets=[target])
        members = {"fixture": package}
        self.assertFalse(list(check_test_targets.cargo_target_violations(members)))
        target["src_path"] = str(self.root / "src/custom.rs")
        problems = list(check_test_targets.cargo_target_violations(members))
        self.assertTrue(any("unaccounted" in p for p in problems))
        self.assertTrue(any("missing" in p for p in problems))

    def test_summary_failures_and_preserved_timeout(self):
        good = "test result: ok. 1 passed; 0 failed; 0 ignored;"
        for text in ("", "no harness", good + "\ntest result: broken", good.replace("0 failed", "1 failed")):
            with self.subTest(text=text), redirect_stderr(io.StringIO()) as err:
                self.assertEqual(verify_split.checked_counts(text, 0, "example")[0], 1)
                self.assertIn("FAIL example", err.getvalue())
        self.assertEqual(verify_split.checked_counts("", 124, "example")[0], 124)

    def test_verify_mandatory_suites(self):
        self.assertEqual(verify.PYTHON_SUITES, (
            ("tools/checks/tests", "test_*.py"),
            ("tools/bench/tests", "test_*.py"),
            ("tools/bench/suite", "test_protocol.py"),
            ("tools/release/tests", "test_*.py"),
        ))
        with patch.object(run_static_gates, "main", return_value=0), redirect_stdout(io.StringIO()):
            with patch.object(verify, "run_step", side_effect=[0, 1]) as step:
                self.assertEqual(verify.main(["--repo-root", str(self.root)]), 1)
                self.assertEqual(step.call_count, 2)

    def test_assets_and_notices(self):
        self.assertIn("THIRD_PARTY_NOTICES.md", check_layout.ROOT_FILES)
        self.write("tools/binary", "MZ...")
        self.write("docs/assets/chart.svg", "<svg xmlns='http://www.w3.org/2000/svg'></svg>")
        ws = Workspace(self.root)
        with patch("pathlib.Path.read_bytes", side_effect=AssertionError("unbounded read")):
            issues = list(check_assets.check(ws))
            self.assertEqual(len(issues), 1)
            self.assertIn("PE/MZ", issues[0])

    def test_cleanup_is_opt_in_and_protects_references_worktrees_and_keys(self):
        if sys.platform == "linux":
            # Other same-UID processes on a shared runner may have unreadable
            # fd tables. Keep real file descriptors, but limit this fixture
            # to the process that opens and closes the candidate below.
            proc = Path("/proc")
            iterdir = Path.iterdir

            def fixture_entries(path):
                if path == proc:
                    return iter([proc / str(os.getpid())])
                return iterdir(path)

            self.patch(Path, "iterdir", fixture_entries)
        candidate = self.write(".debug/tmp/old.log", "scratch")
        others = [
            self.write(".debug/tmp/referenced.log", "evidence"),
            self.write(".debug/tmp/active.tmp", "running"),
            self.write(".debug/tmp/hidden.log", HEADER),
            self.write(".debug/vm-26b131/disk.img", "image"),
            self.write(".debug/kvm-vm/id_rsa", "key"),
            self.write(".debug/tmp/worktree/old.tmp", "data"),
        ]
        self.write("docs/evidence/current.md", ".debug/tmp/referenced.log")
        self.assertIn("referenced.log", clean_debug.references(self.root))
        with candidate.open("rb"):
            self.assertTrue(clean_debug.in_use(candidate))
        self.assertFalse(clean_debug.in_use(candidate))
        refs = "referenced.log active.tmp"
        future = time.time() + clean_debug.AGE_SECONDS + 60
        with patch.object(clean_debug, "references", return_value=refs), redirect_stdout(io.StringIO()):
            with patch.object(clean_debug.time, "time", return_value=future):
                clean_debug.inventory(self.root)
                self.assertTrue(candidate.exists())
                with patch.object(clean_debug, "worktrees", return_value={candidate.parent}):
                    clean_debug.inventory(self.root, apply=True)
                    self.assertTrue(candidate.exists())
                clean_debug.inventory(self.root, apply=True)
        self.assertFalse(candidate.exists())
        self.assertTrue(all(path.exists() for path in others))

    @unittest.skipUnless(sys.platform == "linux", "Linux procfs")
    def test_cleanup_keeps_files_when_process_descriptors_are_inaccessible(self):
        candidate = self.write(".debug/tmp/old.log", "scratch")
        process = Path("/proc") / str(os.getpid())

        def denied_entries(path):
            if path == Path("/proc"):
                return iter([process])
            self.assertEqual(path, process / "fd")
            raise PermissionError("cannot inspect file descriptors")

        with patch.object(Path, "iterdir", denied_entries):
            self.assertTrue(clean_debug.in_use(candidate))


if __name__ == "__main__":
    unittest.main()
