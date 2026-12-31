#!/usr/bin/env python3
"""Compare external engines with a trusted JSON v1 spec. Example (supply the actual SHA-256):

{
  "schema_version": 1,
  "workloads": [{"name": "sum", "cores": [1, 4], "sha256": "<64 hex digits>"}],
  "engines": {
    "reims": {"cmd": ["fyrun", "arm64", "--engine", "jit", "--cpus", "{cores}",
                      "--kernel", "images/{workload}-FyRun.img"]},
    "qemu": {"cmd": ["qemu-system-aarch64", "-accel", "tcg", "-smp", "{cores}", "-M", "virt",
                     "-serial", "file:{out_dir}/serial.log", "-kernel", "images/{workload}-Qemu.img"],
             "serial": "serial.log"},
    "rootstock": {"cmd": ["rootstock", "--cache-dir", "{cache_dir}", "{workload}", "{cores}"]},
    "stambha": {"cmd": ["stambha", "{workload}", "{cores}"]},
    "native": {"cmd": ["native-x64", "{workload}", "{cores}"]}
  }
}

Use absolute executables or PATH. QEMU must specify -accel tcg (options allowed).
Each invocation has a fresh cwd ({out_dir}). The digest covers
UTF-8 stdout as captured by job_monitor (universal newlines), or the raw bytes of a serial file.
A {cache_dir} argument opts an engine into persistent cache trials. Optional counters.json in cwd
contains measured guest_insns, host_cycles, emitted_code_bytes, slow_exits, compile_ms, total_ms,
peak_rss_mib, fast_tlb_hits, fast_tlb_misses, chained_transitions and/or native_entries.
Reims ARM64 stderr summaries and jit_stats are also recognized. Use one spec per machine, image
set, power plan, RAM and ISA/PAuth configuration. Timings include launch and contained teardown.
"""
import argparse
import hashlib
import json
import math
from pathlib import Path
import re
import statistics
import sys
import tempfile
import time

from arm64_attribution import summarize_arm
from arm64_attribution_exec import ORACLE_ROOT, parse_reims_stderr, validate_oracle_dir
import job_monitor
from pcore_affinity import inherited_affinity, parse_affinity_mode

SCHEMA_VERSION = 1
ENGINES = {"reims", "qemu", "rootstock", "stambha", "native"}
CACHE_MODES = ("cold", "warm", "both")
PLACEHOLDERS = re.compile(r"\{(workload|cores|out_dir|cache_dir)\}")
COUNTS = {"guest_insns", "host_cycles", "emitted_code_bytes", "slow_exits", "fast_tlb_hits",
          "fast_tlb_misses", "chained_transitions", "native_entries"}
MEASURES = {"compile_ms", "total_ms", "peak_rss_mib"}


def _unique_object(items):
    obj = dict(items)
    if len(obj) != len(items):
        raise ValueError("duplicate JSON key")
    return obj


def read_json(path):
    return json.loads(path.read_text(encoding="utf-8-sig"), object_pairs_hook=_unique_object)


def _check_command(engine, cmd):
    if not isinstance(cmd, list) or not cmd or any(
        not isinstance(arg, str) or not arg.strip() or "\0" in arg for arg in cmd
    ):
        raise ValueError(f"{engine}: cmd must be a nonempty argv array")
    if any(re.search("[{}]", PLACEHOLDERS.sub("", arg)) for arg in cmd):
        raise ValueError(f"{engine}: unknown command placeholder")
    for i, arg in enumerate(cmd):
        if arg == "--cache-dir" and cmd[i+1:i+2] != ["{cache_dir}"]:
            raise ValueError(f"{engine}: --cache-dir requires {{cache_dir}}")
        if arg.startswith("--cache-dir=") and arg != "--cache-dir={cache_dir}":
            raise ValueError(f"{engine}: fixed cache path")
    if engine == "qemu":
        accelerators = [cmd[i+1].split(",")[0] for i, arg in enumerate(cmd[:-1]) if arg == "-accel"]
        if accelerators != ["tcg"] or "-enable-kvm" in cmd or cmd[-1] == "-accel":
            raise ValueError("qemu: specify a single -accel tcg")
    return set(PLACEHOLDERS.findall("\n".join(cmd)))


def validate_spec(spec):
    if not isinstance(spec, dict) or spec.keys() != {"schema_version", "workloads", "engines"}:
        raise ValueError("expected schema_version, workloads and engines")
    if type(spec["schema_version"]) is not int or spec["schema_version"] != SCHEMA_VERSION:
        raise ValueError("unsupported schema_version")
    workloads, engines = spec["workloads"], spec["engines"]
    if not isinstance(workloads, list) or not workloads:
        raise ValueError("expected a nonempty workloads array")
    names = set()
    needs_cores = False
    for work in workloads:
        if not isinstance(work, dict) or work.keys() != {"name", "cores", "sha256"}:
            raise ValueError("each workload requires name, cores and sha256")
        name, cores, digest = work["name"], work["cores"], work["sha256"]
        if not isinstance(name, str) or not re.fullmatch(r"[A-Za-z0-9_][A-Za-z0-9_.:-]*", name):
            raise ValueError("invalid workload name")
        if name in names:
            raise ValueError(f"duplicate workload {name}")
        names.add(name)
        if not isinstance(cores, list) or not cores or any(type(c) is not int or c < 1 for c in cores):
            raise ValueError(f"{name}: expected a nonempty array of positive core counts")
        if len(set(cores)) != len(cores):
            raise ValueError("duplicate core count")
        needs_cores |= cores != [1]
        if not isinstance(digest, str) or not re.fullmatch("[0-9a-fA-F]{64}", digest):
            raise ValueError(f"{name}: expected a SHA-256 digest")
        if digest.lower() == hashlib.sha256(b"").hexdigest():
            raise ValueError(f"{name}: empty output cannot verify a workload")
    if not isinstance(engines, dict) or not engines.keys() <= ENGINES or not engines.keys() - {"native"}:
        raise ValueError("expected at least one supported engine, optionally with native")
    for engine, config in engines.items():
        if not isinstance(config, dict) or not config.keys() <= {"cmd", "serial"}:
            raise ValueError(f"{engine}: invalid engine configuration")
        fields = _check_command(engine, config.get("cmd"))
        if (needs_cores and "cores" not in fields) or (len(names) > 1 and "workload" not in fields):
            raise ValueError(f"{engine}: command must vary with selected cores and workloads")
        if "serial" in config:
            filename = config["serial"]
            if not isinstance(filename, str) or not re.fullmatch(r"[A-Za-z0-9_][A-Za-z0-9_.-]*", filename):
                raise ValueError(f"{engine}: serial must be a filename in the invocation directory")


def _counters(engine, stderr, out_dir, cores):
    counters = {}
    if engine == "reims" and "[fyrun] ARM64 " in stderr:
        parsed = parse_reims_stderr(stderr) or {}
        if f"[fyrun] ARM64 cpus={cores} " not in stderr:
            raise ValueError("FyRun vCPU count differs from the requested workload")
        counters = {k: v for k, v in parsed.items() if k in COUNTS | MEASURES and v is not None}
    path = out_dir / "counters.json"
    if path.exists():
        data = read_json(path)
        if not isinstance(data, dict) or not data.keys() <= COUNTS | MEASURES:
            raise ValueError(f"{engine}: invalid counters.json fields")
        for key, value in data.items():
            if value is None:
                continue
            types = (int,) if key in COUNTS else (int, float)
            if type(value) not in types or not 0 <= value < math.inf:
                raise ValueError(f"{engine}: invalid counter {key}")
            if key in counters and value != counters[key]:
                raise ValueError(f"{engine}: conflicting counter {key}")
            counters[key] = value
    return counters


def _ratio(numerator, denominator, scale=1.0):
    if numerator is None or not denominator:
        return None
    return numerator / denominator * scale


def metrics(counters, wall_ms):
    """Compute ratios within a single trial, never by dividing unrelated median counters."""
    insns = counters.get("guest_insns")
    hits, misses = counters.get("fast_tlb_hits"), counters.get("fast_tlb_misses")
    chained, entries = counters.get("chained_transitions"), counters.get("native_entries")
    return {
        "host_cycles_per_guest_insn": _ratio(counters.get("host_cycles"), insns),
        "jit_compile_pct": _ratio(counters.get("compile_ms"), counters.get("total_ms", wall_ms), 100),
        "emitted_bytes_per_insn": _ratio(counters.get("emitted_code_bytes"), insns),
        "exits_per_million": _ratio(counters.get("slow_exits"), insns, 1_000_000),
        "peak_rss_mib": counters.get("peak_rss_mib"),
        "tlb_hit_pct": None if None in (hits, misses) else _ratio(hits, hits + misses, 100),
        "chained_pct": None if None in (chained, entries) else _ratio(chained, chained + entries, 100),
    }


def summarize(samples):
    rows = []
    medians = {}
    for key, trials in samples.items():
        name, cores, engine, mode = key
        wall = summarize_arm(engine, [trial["wall_ms"] for trial in trials])
        medians[key] = wall["median_ms"]
        row = dict(workload=name, cores=cores, engine=engine, cache_mode=mode, wall_ms=wall, samples=trials)
        values = [metrics(t["counters"], t["wall_ms"]) for t in trials]
        for metric in values[0]:
            series = [v[metric] for v in values]
            row[metric] = statistics.median(series) if None not in series else None
        rows.append(row)

    for row in rows:
        name, cores, mode = row["workload"], row["cores"], row["cache_mode"]
        elapsed = row["wall_ms"]["median_ms"]

        def anchor(engine):
            return medians.get((name, cores, engine, mode), medians.get((name, cores, engine, "none")))

        row["pct_native"] = _ratio(anchor("native"), elapsed, 100)
        row["vs_qemu"] = _ratio(anchor("qemu"), elapsed)
        row["vs_stambha"] = _ratio(anchor("stambha"), elapsed)
        row["scaling_ratio"] = _ratio(medians.get((name, 1, row["engine"], mode)), elapsed)
    return rows


def _invoke(entry, config, out_dir, expected):
    out_dir.mkdir()
    start = time.perf_counter_ns()
    result = job_monitor.run_tree(entry["cmd"], cwd=out_dir)
    elapsed = (time.perf_counter_ns() - start) / 1_000_000
    engine = entry["engine"]
    if result.timed_out or result.returncode != 0:
        raise RuntimeError(f"{engine} rc={result.returncode} timeout={result.timed_out}: {result.stderr}")
    if "serial" in config:
        output = (out_dir / config["serial"]).read_bytes()
    else:
        output = result.stdout.encode("utf-8")
    digest = hashlib.sha256(output).hexdigest()
    if digest != expected.lower():
        raise ValueError(f"{engine} {entry['workload']}: checksum mismatch, SHA-256 {digest}")
    counters = _counters(engine, result.stderr, out_dir, entry["cores"])
    return dict(wall_ms=elapsed, sha256=digest, counters=counters)


def _schedule(spec, rounds, cache_mode):
    modes = ("cold", "warm") if cache_mode == "both" else (cache_mode,)
    for index, work in enumerate(spec["workloads"]):
        for cores in work["cores"]:
            for round_id in range(rounds):
                for engine, config in spec["engines"].items():
                    persistent = any("{cache_dir}" in arg for arg in config["cmd"])
                    for mode in modes if persistent else ("none",):
                        if mode == "warm" and round_id == 0:
                            yield index, cores, engine, mode, round_id, True
                        yield index, cores, engine, mode, round_id, False


def _trials(spec, rounds, cache_mode, root, dry_run):
    samples, plan = {}, []
    for index, cores, engine, mode, round_id, prime in _schedule(spec, rounds, cache_mode):
        config, work = spec["engines"][engine], spec["workloads"][index]
        name = work["name"]
        # Never use a workload name as a filesystem path.
        tag = "warm" if mode == "warm" else f"cold-{round_id}"
        cache = root / f"{index}-{cores}-{engine}-{tag}"
        out_dir = root / f"run-{len(plan)}"
        fields = dict(out_dir=out_dir, workload=name, cache_dir=cache, cores=cores)
        argv = [arg.format(**fields) for arg in config["cmd"]]
        entry = dict(engine=engine, workload=name, cores=cores, cache_mode=mode,
                     round=round_id, warmup=prime, cmd=argv, cwd=str(out_dir))
        plan.append(entry)
        if dry_run:
            continue
        if prime or mode == "cold":
            cache.mkdir()
        elif mode == "warm" and not any(p.is_file() and p.stat().st_size for p in cache.rglob("*")):
            raise RuntimeError(f"{engine}: empty persistent cache after warmup")
        trial = _invoke(entry, config, out_dir, work["sha256"])
        if not prime:
            samples.setdefault((name, cores, engine, mode), []).append(trial)
    return samples, plan


def run_suite(spec, rounds=3, cache_mode="both", affinity="auto", dry_run=False):
    validate_spec(spec)
    if type(rounds) is not int or rounds < 1 or cache_mode not in CACHE_MODES:
        raise ValueError("expected positive rounds and a valid cache mode")
    mode, mask = parse_affinity_mode(affinity)
    root = validate_oracle_dir(ORACLE_ROOT / "four-engine", ORACLE_ROOT)
    if dry_run:
        samples, plan = _trials(spec, rounds, cache_mode, root / "plan", True)
    else:
        root.mkdir(parents=True, exist_ok=True)
        with tempfile.TemporaryDirectory(dir=root) as temp, inherited_affinity(mask):
            samples, plan = _trials(spec, rounds, cache_mode, Path(temp), False)
    return dict(schema_version=SCHEMA_VERSION, suite="four-engine", spec=spec, rounds=rounds,
                affinity_mode=mode, affinity_mask=mask, cache_mode=cache_mode, dry_run=dry_run,
                executed=sum(map(len, samples.values())), plan=plan, rows=summarize(samples))


def render_markdown(report):
    mask = report["affinity_mask"]
    lines = [
        "# Four-engine oracle", "",
        f"Schema v{report['schema_version']} · EXECUTED={report['executed']} (warmups excluded)",
        f"Affinity `{report['affinity_mode']}` · mask `{hex(mask) if mask else '-'}`", "",
    ]
    if report["dry_run"]:
        return "\n".join(lines + [f"Dry run with {len(report['plan'])} planned invocations.", ""])
    fields = {
        "pct_native": "% native", "vs_qemu": "vs QEMU", "vs_stambha": "vs Stambha",
        "host_cycles_per_guest_insn": "Cycles/insn", "jit_compile_pct": "JIT %",
        "emitted_bytes_per_insn": "Bytes/insn", "exits_per_million": "Exits/M",
        "tlb_hit_pct": "TLB hit %", "chained_pct": "Chained %", "scaling_ratio": "1c/Nc",
        "peak_rss_mib": "Peak RSS MiB",
    }
    columns = ["Workload", "Cores", "Engine", "Cache", "Median ms", "IQR ms", "Spread %", "Status"]
    lines.append("| " + " | ".join([*columns, *fields.values()]) + " |")
    lines.append("|" + "---|" * (len(columns) + len(fields)))
    for row in report["rows"]:
        wall = row["wall_ms"]
        values = [row["workload"], str(row["cores"]), row["engine"], row["cache_mode"]]
        values.extend(f"{wall[k]:.3f}" for k in ("median_ms", "iqr_ms", "spread_pct"))
        values.append("HIGH_VARIANCE" if wall["high_variance"] else "OK")
        values.extend("-" if row[k] is None else f"{row[k]:.3f}" for k in fields)
        lines.append("| " + " | ".join(values) + " |")
    return "\n".join(lines) + "\n"


def main(argv=None):
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    parser.add_argument("--spec", required=True, type=Path)
    parser.add_argument("--out-dir", type=Path, default=ORACLE_ROOT / "four-engine")
    parser.add_argument("--cache-mode", choices=CACHE_MODES, default="both")
    parser.add_argument("--affinity", metavar="auto|pcore|MASK", default="auto")
    parser.add_argument("--rounds", type=int, default=3)
    parser.add_argument("--dry-run", action="store_true")
    args = parser.parse_args(argv)
    try:
        out = validate_oracle_dir(args.out_dir, ORACLE_ROOT)
        stem = "four-engine.plan" if args.dry_run else "four-engine"
        paths = [out / f"{stem}.{ext}" for ext in ("json", "md")]
        if any(p.is_symlink() or p.resolve() == args.spec.resolve() for p in paths):
            raise ValueError("unsafe report destination")
        report = run_suite(read_json(args.spec), args.rounds, args.cache_mode, args.affinity, args.dry_run)
        out.mkdir(parents=True, exist_ok=True)
        paths[0].write_text(json.dumps(report, indent=2, allow_nan=False) + "\n", encoding="utf-8")
        paths[1].write_text(render_markdown(report), encoding="utf-8")
        print(f"EXECUTED={report['executed']} {'DRY-RUN ' if args.dry_run else ''}{paths[0]}")
        return 0
    except (ValueError, OSError, RuntimeError, OverflowError) as exc:
        print(f"four_engine_oracle: {exc}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
