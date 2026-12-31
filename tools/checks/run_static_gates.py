#!/usr/bin/env python3
"""Run all independent static quality gates and report EXECUTED count."""
import argparse
import subprocess
import sys
import time
import tomllib
from pathlib import Path, PurePosixPath

sys.dont_write_bytecode = True
HERE = Path(__file__).resolve().parent
if str(HERE) not in sys.path:
    sys.path.insert(0, str(HERE))

import check_assets
import check_dependencies
import check_encoding
import check_errors
import check_layout
import check_naming
import check_secrets
import check_size
import check_stubs
import check_test_targets
from workspace import ROOT, Workspace, changed_paths

GATES = (check_layout, check_naming, check_encoding, check_size, check_assets, check_errors, check_secrets)


def check_cargo(root):
    if not (root / "Cargo.lock").is_file():
        return ["missing frozen Cargo.lock"]
    return check_dependencies.collect_violations(root)


def feedback(root, base):
    changes = changed_paths(root, base)
    modules = sum(check_size.implementation_module(name) for name in changes)
    packages = set()
    manifests = [root / "Cargo.toml", *(root / "crates").glob("*/Cargo.toml")]
    for manifest in manifests:
        if not manifest.is_file():
            continue
        directory = manifest.parent.relative_to(root)
        for name in changes:
            path = PurePosixPath(name)
            if directory == Path("."):
                relevant = path.parts[0] in {"src", "tests", "examples", "benches", "build.rs", "Cargo.toml"}
            else:
                relevant = path.is_relative_to(directory.as_posix())
            if relevant or name == "Cargo.lock":
                package = tomllib.loads(manifest.read_text(encoding="utf-8")).get("package")
                if package:
                    packages.add(package["name"])
                break
    names = sorted(packages)
    print(f"CHANGED={len(changes)} IMPLEMENTATION_MODULES={modules} PACKAGES={','.join(names) or 'none'}")
    if names:
        print("cargo test --locked" + "".join(f" -p {name}" for name in names))
    else:
        print("No affected Cargo packages")


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--repo-root", default=ROOT, type=Path)
    parser.add_argument("--base")
    parser.add_argument("--dev-feedback", action="store_true", help="time gates and suggest focused tests")
    parser.add_argument("--skip-cargo", action="store_true")
    args = parser.parse_args(argv)
    if args.dev_feedback and (not args.base or args.skip_cargo):
        print("FAIL --dev-feedback requires --base and all Cargo checks", file=sys.stderr)
        return 1
    try:
        ws = Workspace(args.repo_root.resolve())
        if not ws.files:
            raise ValueError("empty repository inventory")
        problems = []
        executed = 0

        def run(label, check, *inputs, **options):
            nonlocal executed
            start = time.perf_counter()
            problems.extend(check(*inputs, **options))
            executed += 1
            if args.dev_feedback:
                print(f"TIMING {label} {(time.perf_counter() - start) * 1000:.2f} ms")

        for gate in GATES:
            run(gate.__name__, gate.check, ws)
        run("check_test_targets", check_test_targets.check, ws, args.base or "HEAD")
        run("check_stubs", check_stubs.violations, ws.root)
        if not args.skip_cargo or not (ws.root / "Cargo.lock").is_file():
            run("check_dependencies", check_cargo, ws.root)
        for issue in problems:
            print(f"FAIL {issue}")
        if args.dev_feedback:
            feedback(ws.root, args.base)
        print(f"EXECUTED={executed}")
        return int(bool(problems))
    except subprocess.TimeoutExpired as exc:
        print(exc, file=sys.stderr)
        return 124
    except (OSError, ValueError, KeyError, TypeError) as exc:
        print(f"configuration: {exc}", file=sys.stderr)
        return 2


if __name__ == "__main__":
    sys.exit(main())
