"""Explicit one-time preparation. Benchmark execution itself never needs a network."""

import argparse
import os
import subprocess as sp
import sys
from fixture import CACHE, HERE


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--rootstock",
        action="store_true",
        help="also build the isolated Linux adapter against the local external checkout",
    )
    parser.add_argument("--arch", choices=["arm64", "x86_64"], default="arm64")
    options = parser.parse_args()
    if options.arch == "x86_64":
        if options.rootstock:
            parser.error("x86_64 requires FyRun")
        import prepare_x86

        prepare_x86.prepare()
        return
    for script in [
        "fetch.py",
        "build.py",
        "prepare_osbench.py",
        "prepare_platform.py",
        "prepare_numerics.py",
        "prepare_vmemory.py",
        "prepare_dynamic.py",
    ]:
        sp.run([sys.executable, "-B", script], cwd=HERE, check=True)
    if options.rootstock:
        env = os.environ.copy()
        if env.get("CLANG_BIN"):
            env["PATH"] += os.pathsep + env["CLANG_BIN"]
        sp.run(
            [
                "cargo",
                "build",
                "--release",
                "--locked",
                "--offline",
                "--manifest-path",
                "root-linux/Cargo.toml",
                "--target-dir",
                CACHE / "rs",
            ],
            cwd=HERE,
            env=env,
            check=True,
        )
    sp.run([sys.executable, "-B", "bench.py", "pack", "--refresh"], cwd=HERE, check=True)


if __name__ == "__main__":
    main()
