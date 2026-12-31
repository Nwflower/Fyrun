#!/usr/bin/env python3
"""Authoritative verification entry point: static gates + fmt + clippy + workspace tests + Linux check.

Each command runs as a contained process tree via job_monitor.run_tree.
Exit code 124 indicates a step execution timeout.
"""
import argparse
import os
import subprocess
import sys
import time
import tomllib
from pathlib import Path

sys.dont_write_bytecode = True
HERE = Path(__file__).resolve().parent
if str(HERE) not in sys.path:
    sys.path.insert(0, str(HERE))

import job_monitor
import run_static_gates
from verify_split import EXEC_TIMEOUT_EXIT, TimingLog, WORKSPACE_TEST, run_check_files, run_split, utc_now
from workspace import ROOT, changed_paths, locked_cargo_env, run_cmd

LINUX_TARGET = "x86_64-unknown-linux-gnu"
STEP_TIMEOUT_S = 600.0
PYTHON_SUITES = (
    ("tools/checks/tests", "test_*.py"),
    ("tools/bench/tests", "test_*.py"),
    ("tools/release/tests", "test_*.py"),
)
LINUX_CROSS_CRATES = (
    "fyrun",
    "vmm-contracts",
    "vmm-core",
    "vmm-hv",
    "vmm-hv-kvm",
    "vmm-hv-whp",
    "vmm-host",
    "vmm-storage",
    "vmm-devices",
    "vmm-reims-gpu",
    "vmm-gpu-native",
    "vmm-runtime",
    "vmm-machine-x86",
    "vmm-arm64-exec",
    "vmm-oracle",
)


def run_step(label, cmd, root, env, *, log=None):
    """Run one step as a contained process tree."""
    print(f"==> {label}: {' '.join(cmd)}", flush=True)
    log = log or TimingLog()
    utc, started = utc_now(), time.monotonic()
    result = job_monitor.run_tree(cmd, root, env, STEP_TIMEOUT_S)
    end_utc = utc_now()
    elapsed = time.monotonic() - started
    status = EXEC_TIMEOUT_EXIT if result.timed_out else int(result.returncode != 0)
    log.emit(label, utc, 0, elapsed, status, end_utc=end_utc)
    if result.stdout.strip():
        print(result.stdout.strip())
    if result.stderr.strip():
        print(result.stderr.strip(), file=sys.stderr)
    if result.timed_out:
        print(f"FAIL {label} (timed out after {STEP_TIMEOUT_S:g}s, process tree killed)", file=sys.stderr)
    elif result.returncode:
        print(f"FAIL {label} (exit {result.returncode})", file=sys.stderr)
    return status


def linux_target_installed(root, env):
    code, out, _ = run_cmd(["rustup", "target", "list", "--installed"], root, env=env, timeout=30)
    return code == 0 and LINUX_TARGET in out.splitlines()


def l1_targets(root, paths):
    """None skips Rust. Unknown build inputs or workspace changes select the workspace."""
    packages = set()
    for name in paths:
        path = Path(name)
        top = path.parts[0]
        if path.suffix != ".rs" and not path.name.startswith("Cargo."):
            if top in {"docs", "tools"} or path.suffix == ".md":
                continue
        if top == "crates" and len(path.parts) >= 3:
            manifest = root / top / path.parts[1] / "Cargo.toml"
        elif top in {"src", "tests", "examples", "benches", "build.rs"}:
            manifest = root / "Cargo.toml"
        else:
            return ["--workspace"]
        if not manifest.is_file():
            return ["--workspace"]
        with manifest.open("rb") as stream:
            package = tomllib.load(stream).get("package", {}).get("name")
        if not package:
            return ["--workspace"]
        packages.add(package)
    if not packages:
        return None
    return [arg for name in sorted(packages) for arg in ("-p", name)]


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--repo-root", type=Path, default=ROOT)
    parser.add_argument("--tier", choices=("l0", "l1", "l2", "full"), default="full",
                        help="l0 static, l1 focused diff, l2/full complete workspace and cross-checks")
    parser.add_argument("--base")
    parser.add_argument("--test-mode", choices=("combined", "split"), default="combined")
    parser.add_argument("--timing-log", type=Path, help="append timing records as UTF-8 JSONL")
    args = parser.parse_args(argv)
    if args.tier == "l1" and not args.base:
        print("FAIL verify.py: --tier l1 requires --base", file=sys.stderr)
        return 1
    try:
        return verify(args, TimingLog(args.timing_log))
    except (OSError, ValueError, subprocess.TimeoutExpired) as exc:
        print(f"FAIL verify.py: {exc}", file=sys.stderr)
        return 1


def verify(args, log):
    root = args.repo_root.resolve()
    tmp = root / ".debug/tmp"
    tmp.mkdir(parents=True, exist_ok=True)
    env = dict(locked_cargo_env(), TEMP=str(tmp), TMP=str(tmp), TMPDIR=str(tmp))

    gate_args = ["--repo-root", str(root)]
    if args.base:
        gate_args.extend(["--base", args.base])
    targets = l1_targets(root, changed_paths(root, args.base)) if args.tier == "l1" else ["--workspace"]
    utc, started = utc_now(), time.monotonic()
    gate_code = run_static_gates.main(gate_args)
    log.emit("static", utc, 0, time.monotonic() - started, int(gate_code != 0))
    if gate_code != 0:
        return 1

    if args.tier == "l0":
        print("OK verify.py (l0 static checks only)")
        return 0
    for folder, pattern in PYTHON_SUITES:
        if folder == "tools/checks/tests":
            code = run_check_files(root, env, folder, pattern, STEP_TIMEOUT_S, log)
            if code is not None:
                if code:
                    return code
                continue
        cmd = [sys.executable, "-B", "-m", "unittest", "discover", "-s", folder, "-p", pattern]
        code = run_step(f"unittest {folder}", cmd, root, env, log=log)
        if code:
            return code

    if targets is None:
        print("SKIPPED_RUST (pure python/docs diff)")
        return 0

    heavy_steps = [
        (
            "cargo clippy",
            ["cargo", "clippy", "--locked", *targets, "--all-targets", "--", "-D", "warnings"],
        ),
        ("cargo test", ["cargo", "test", "--locked", *targets]),
    ]
    uncovered = []
    if args.tier == "l1":
        uncovered.append("Cross-checks require --tier full")
    elif os.name == "nt":
        if not linux_target_installed(root, env):
            print(
                f"FAIL verify.py: required cross-check target {LINUX_TARGET} is not installed "
                f"(run: rustup target add {LINUX_TARGET})",
                file=sys.stderr,
            )
            return 1
        cmd = ["cargo", "clippy", "--locked", "--target", LINUX_TARGET, "--all-targets"]
        for pkg in LINUX_CROSS_CRATES:
            cmd.extend(["-p", pkg])
        cmd.extend(["--", "-D", "warnings"])
        heavy_steps.append(("cargo clippy (linux cross-check)", cmd))
        uncovered.append("Linux KVM runtime execution (cross-compiled only on Windows host)")
    else:
        uncovered.append("Windows WHP runtime execution (Linux host)")

    code = run_step("cargo fmt", ["cargo", "fmt", "--all", "--", "--check"], root, env, log=log)
    if code:
        return code
    for label, cmd in heavy_steps:
        if label == "cargo test" and args.test_mode == "split" and cmd == WORKSPACE_TEST:
            code = run_split(root, env, STEP_TIMEOUT_S, log)
        else:
            code = run_step(label, cmd, root, env, log=log)
        if code:
            return code

    for note in uncovered:
        print(f"UNCOVERED_PLATFORM: {note}")
    if args.tier == "l1":
        print("OK verify.py (l1 focused checks)")
        return 0
    print("OK verify.py (all static gates, fmt, clippy, cross-checks, and workspace tests passed)")
    return 0


if __name__ == "__main__":
    for stream in (sys.stdout, sys.stderr):
        stream.reconfigure(errors="backslashreplace")
    sys.exit(main())
