"""Command-line entry point for the guest benchmarks."""

from pathlib import Path
import sys

SUITE = Path(__file__).resolve().parent / "suite"
sys.path.insert(0, str(SUITE))

if sys.argv[1:2] == ["prepare"]:
    import prepare

    del sys.argv[1]
    prepare.main()
else:
    import bench

    bench.main()
