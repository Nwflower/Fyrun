#!/usr/bin/env python3
"""Plan rolling A/B measurements, score blind holdouts and summarize frame intervals.

Plans are JSON, never executed here. A speedup is baseline time / candidate time.
Frame input is one event per present, e.g. "rt-presents 12 timestamp_ms=120.5"
or "rt-presents frame_ms=16.7". A final degradation counter alone has no timing.
"""
import argparse
from dataclasses import asdict
import json
import math
from pathlib import Path
import re
import sys

from arm64_attribution import build_catalog, quantile
from arm64_attribution_exec import ALPINE_RELEASE

PRNG_DIGEST = "6ba5dfbe860920d56e2e4bf0aad759b9a31553a423fa73d60e9a63327c44b185"
ALPINE_SETUP = r"""set -eu
set -o pipefail
test "$(grep -c '^processor' /proc/cpuinfo)" -eq 4
work=$(mktemp -d)
cd "$work"
"""
# Integer operations stay below 2^53, even for an awk using double arithmetic.
COMPRESSION = ALPINE_SETUP + r"""awk 'BEGIN {
    x=1
    for (i=0; i<131072; i++) {
        x=(16807*x)%2147483647
        printf "%08x\n", x
    }
}' | gzip -c | gzip -dc > restored
printf '%s  restored\n' '@DIGEST@' | sha256sum -c -
echo MARK_PRNG_DONE
""".replace("@DIGEST@", PRNG_DIGEST)

PARALLEL_BUILD = ALPINE_SETUP + r"""mkdir src extracted
pids=
for j in 1 2 3 4; do
    (
        awk -v j="$j" 'BEGIN {
            for (i=0; i<128; i++)
                printf "int f%d_%d(void){return %d;}\n", j, i, j+i
        }' > "src/unit$j.c"
        cc -O2 -c "src/unit$j.c" -o "src/unit$j.o"
        sha256sum "src/unit$j.c" "src/unit$j.o" > "checks$j"
    ) &
    pids="$pids $!"
done
failed=0
for pid in $pids; do wait "$pid" || failed=1; done
test "$failed" -eq 0
cat checks* > checksums
tar -cf build.tar src
tar -C extracted -xf build.tar
(cd extracted && sha256sum -c ../checksums)
awk 'BEGIN {
    for (j=1; j<=4; j++)
        for (i=0; i<128; i++) printf "int f%d_%d(void);\n", j, i
    print "int main(void) { int sum=0;"
    for (j=1; j<=4; j++)
        for (i=0; i<128; i++) printf "sum+=f%d_%d();\n", j, i
    print "return sum!=33792; }"
}' > verify.c
cc verify.c extracted/src/*.o -o verify
./verify
echo MARK_BUILD_DONE
"""

SNAPSHOT = ".debug/oracle/26B131-desktop.vmstate"
MACOS_REPLAY = {
    "name": "macos-desktop-replay", "os": "macOS 27.2.1", "build": "26B131", "cores": 4,
    "common_args": ["arm64", "--machine-profile", "vmapple", "--engine", "jit", "--cpus", "4",
                    "--pauth", "full", "--window", "--display", "1280x720", "--realtime"],
    "required_inputs": ["pinned boot arguments and RAM size", "Reims GPU library", "APFS and AUX clones",
                        "timestamped input trace", "per-present timestamp or frame duration log"],
    "snapshot": {
        "operation": "--save-state", "capture_args": ["--save-state-on-exit", SNAPSHOT],
        "checkpoint": "Quiesce at the idle WindowServer desktop, then stop cleanly once.",
        "replay_args": ["--load-state", SNAPSHOT],
        "reset": "Restore matching disk and AUX clones before each arm. Verify snapshot and input SHA-256.",
        "workload": "Replay the same window drag, scroll and resize trace at fixed relative times.",
        "reject": "Discard failed restore, unmatched display, incomplete trace or missing frame events.",
    },
    "metric": "rt-presents", "percentiles_ms": [50, 95, 99],
    "event_format": "rt-presents <sequence> timestamp_ms=<monotonic milliseconds>",
}

MANIFEST = {
    "tier-a": {
        "holdout": False, "allow_histogram_inspection": True,
        "workloads": [asdict(spec) for spec in build_catalog("tier-a")],
        "export": ["cargo", "test", "--locked", "-p", "fyrun-testkit", "--lib",
                   "export_tier_a_images", "--", "--ignored"],
        "attribution_args": ["--suite", "tier-a", "--baremetal-dir", ".debug/oracle/tier-a"],
    },
    "tier-b": {
        "holdout": False, "allow_histogram_inspection": True,
        "workloads": [
            {"name": "alpine-prng-gzip", "kernel": ALPINE_RELEASE, "cores": 4,
             "requires": "Alpine BusyBox with procfs and writable TMPDIR",
             "guest_script": COMPRESSION, "success": "MARK_PRNG_DONE", "sha256": PRNG_DIGEST},
            {"name": "alpine-parallel-build-tar", "kernel": ALPINE_RELEASE, "cores": 4,
             "requires": "Alpine build-base rootfs with procfs and executable TMPDIR",
             "guest_script": PARALLEL_BUILD, "success": "MARK_BUILD_DONE"},
            MACOS_REPLAY,
        ],
    },
    "tier-c-holdout": {
        "holdout": True, "allow_histogram_inspection": False,
        "workloads": [{"name": "blind-guest-replay"}, {"name": "blind-desktop-trace"}],
        "inputs": "Reviewer-owned sealed fixtures, identical for both arms. Never tune against these.",
        "output": "Only aggregate paired speedup after both arms pass correctness checks.",
    },
}


def plan(tier, rounds=2):
    if rounds < 2 or rounds % 2:
        raise ValueError("use a positive even number of paired rounds for balanced AB/BA")
    return {
        "tier": tier, **MANIFEST[tier], "pauth_policy": "FullQarma5",
        "controls": ["same host and power plan", "same guest image, vCPUs, RAM and input",
                     "clean quiet window", "identical verified guest result", "release binaries"],
        "pair_order": ["ab", "ba"] * (rounds // 2),
        "speedup": "geometric mean of per-workload baseline median / candidate median",
    }


def evaluate_holdout_verdict(tier_a_speedup, holdout_speedup):
    """The 15% Tier A claim must transfer at least 2% to the blind aggregate."""
    for value in (tier_a_speedup, holdout_speedup):
        if type(value) not in (float, int) or not 0 < value < math.inf:
            raise ValueError("speedups must be finite positive ratios")
    return "REJECT" if tier_a_speedup >= 1.15 and holdout_speedup < 1.02 else "PASS"


PRESENT = re.compile(r"\brt-presents\b(?:[ :=]+(\d+)\b)?")
DURATION = re.compile(r"\b(?:latency|frame|delta|duration)[_-](ms|us|ns)\s*[:=]\s*([^\s,;]+)")
STAMP = re.compile(r"\b(?:timestamp|ts|t)[_-](ms|us|ns)\s*[:=]\s*([^\s,;]+)")
SCALE = {"ms": 1, "us": 1_000, "ns": 1_000_000}


def parse_macos_presents(text):
    """Interpolate percentiles over actual frames. Never interpolate over dropped events."""
    frames = []
    previous = last_seq = mode = None
    for number, line in enumerate(text.splitlines(), 1):
        event = PRESENT.search(line)
        if not event or "degradation counts:" in line:
            continue
        if len(PRESENT.findall(line)) != 1 or len(DURATION.findall(line)) + len(STAMP.findall(line)) != 1:
            raise ValueError(f"line {number}: expected one rt-presents time field")
        duration, stamp = DURATION.search(line), STAMP.search(line)
        field = duration or stamp
        kind = "duration" if duration else "timestamp"
        seq = int(event[1]) if event[1] else None
        signature = kind, field[1], seq is not None
        if mode is not None and mode != signature:
            raise ValueError(f"line {number}: inconsistent frame event format")
        mode = signature
        if last_seq is not None and seq != last_seq + 1:
            raise ValueError(f"line {number}: nonconsecutive rt-presents")
        last_seq = seq
        value = int(field[2]) if field[2].isdecimal() else float(field[2])
        if not 0 <= value < math.inf:
            raise ValueError(f"line {number}: invalid present time")
        if stamp:
            delta = None if previous is None else value - previous
            previous = value
            if delta is None:
                continue
        else:
            delta = value
        ms = delta / SCALE[field[1]]
        if ms <= 0:
            raise ValueError(f"line {number}: nonpositive frame interval")
        frames.append(ms)
    if not frames:
        raise ValueError("no timed rt-presents intervals; aggregate counts cannot give frame latency")
    frames.sort()
    return {"frames": len(frames), **{f"p{p}_ms": quantile(frames, p / 100) for p in (50, 95, 99)}}


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    commands.add_parser("list")
    schedule = commands.add_parser("plan")
    schedule.add_argument("--tier", required=True, choices=tuple(MANIFEST))
    schedule.add_argument("--rounds", type=int, default=2)
    score = commands.add_parser("evaluate-holdout")
    score.add_argument("--tier-a-speedup", type=float, required=True, help="ratio, e.g. 1.15")
    score.add_argument("--holdout-speedup", type=float, required=True, help="ratio, e.g. 1.02")
    commands.add_parser("parse-macos-presents").add_argument("log", type=Path)
    args = parser.parse_args(argv)
    try:
        if args.command == "list":
            result = {tier: {**spec, "workloads": [w["name"] for w in spec["workloads"]]}
                      for tier, spec in MANIFEST.items()}
        elif args.command == "plan":
            result = plan(args.tier, args.rounds)
        elif args.command == "evaluate-holdout":
            verdict = evaluate_holdout_verdict(args.tier_a_speedup, args.holdout_speedup)
            result = {"verdict": verdict, "tier_a_speedup": args.tier_a_speedup,
                      "holdout_speedup": args.holdout_speedup}
        else:
            result = parse_macos_presents(args.log.read_text(encoding="utf-8-sig"))
        print(json.dumps(result, indent=2, allow_nan=False))
        return int(result.get("verdict") == "REJECT")
    except (OSError, ValueError) as exc:
        print(f"rolling_bench: {exc}", file=sys.stderr)
        return 2


if __name__ == "__main__":
    sys.exit(main())
