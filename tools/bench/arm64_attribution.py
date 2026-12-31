#!/usr/bin/env python3
"""Standalone Release single-variable A/B/B/A & Alpine phase attribution runner."""
import argparse
from dataclasses import dataclass
import json
import math
from pathlib import Path
import sys

HERE = Path(__file__).resolve().parent
REPO_ROOT = HERE.parents[1]
if str(HERE) not in sys.path:
    sys.path.insert(0, str(HERE))

from arm64_attribution_exec import (  # noqa: E402
    ALPINE_CMDLINE, ALPINE_DIGEST, ALPINE_IMAGE_SHA256, ALPINE_INITRD_SHA256,
    ALPINE_PHASE_SCRIPT, ALPINE_RELEASE, OPT_FLOAT_FIELDS, OPT_INT_FIELDS,
    ORACLE_ROOT, REQ_INT_FIELDS, LiveExecutor, RunCapture, build_command,
    load_qemu_anchor, probe_qemu_version,
    nonneg_opt, parse_alpine_phases, parse_baremetal_checksum, parse_reims_stderr,
    resolve_kernel, sanitize_slug, stage_alpine, validate_oracle_dir, validate_tag,
)
from schema import ALPINE_RESULT, FIDELITY_POLICIES, fidelity_matrix  # noqa: E402
from pcore_affinity import parse_affinity_mode  # noqa: E402

SCHEMA_VERSION = 1
HIGH_VARIANCE_SPREAD_PCT = 10.0
CORE7_KEYS = (
    ("zero_page", "dc-zva", 1),
    ("zero_page", "stp", 1),
    ("cross_page_call", "chain", 1),
    ("same_page_call", "chain", 1),
    ("mmu_context_switch", "granule4k", 1),
    ("mmu_context_switch", "granule16k", 1),
    ("syscall_return", "pac", 1),
)
PHASE_FIELDS = (
    "compile_ms", "steady_state_ms", "boot_ms", "init_ms",
    "fork_exec_ms", "awk_ms", "pipeline_ms", "poweroff_ms",
)


@dataclass(frozen=True)
class WorkloadSpec:
    name: str
    kind: str
    variant: str
    cores: int
    expected_checksum: str
    is_linux: bool


def build_catalog(suite="all", only=None):
    """Return ordered WorkloadSpec entries backed by schema.fidelity_matrix()."""
    specs = []
    for (kind, variant, cores), (_, checksum) in fidelity_matrix().items():
        if variant == "alpine" or suite == "alpine":
            continue
        if suite == "core7" and (kind, variant, cores) not in CORE7_KEYS:
            continue
        specs.append(WorkloadSpec(f"{kind}:{variant}", kind, variant, cores, checksum, False))
    if suite == "tier-a":
        for kind, variant, checksum in (
            ("syscall_return", "pac-mmu-on", 200_000 * 200_001 // 2),
            ("mmu_context_switch", "asid16", 1728 * 300_000),
        ):
            specs.append(WorkloadSpec(f"{kind}:{variant}", kind, variant, 1, f"{checksum:016x}", False))
    if suite in ("all", "alpine"):
        for cores in (1, 4):
            specs.append(WorkloadSpec(
                f"alpine_{cores}c", "alpine", "alpine", cores, ALPINE_RESULT, True
            ))
    if only:
        wanted = {item.strip() for item in only if item.strip()}
        specs = [s for s in specs if s.name in wanted]
        missing = wanted - {s.name for s in specs}
        if missing:
            raise ValueError(f"unknown workload(s): {sorted(missing)}")
    if not specs:
        raise ValueError("empty workload selection")
    return specs


def _sdiv(num, den):
    if math.isfinite(num) and math.isfinite(den) and den > 0.0:
        q = num / den
        return q if math.isfinite(q) else 0.0
    return 0.0


def _clamp01(val):
    return max(0.0, min(1.0, val))


def compute_per_million(counters):
    """Compute per-1M-instruction attribution metrics (None when inputs absent)."""
    for key in REQ_INT_FIELDS:
        v = int(counters.get(key, 0))
        if v < 0:
            raise ValueError(f"negative counter {key}={v}")
    for key in OPT_INT_FIELDS:
        if counters.get(key) is not None and int(counters[key]) < 0:
            raise ValueError(f"negative counter {key}={counters[key]}")
    compile_ms = nonneg_opt(counters.get("compile_ms"))
    total_ms = nonneg_opt(counters.get("total_ms"))
    insns = int(counters.get("guest_insns", 0))
    hits = int(counters.get("fast_tlb_hits", 0))
    misses = int(counters.get("fast_tlb_misses", 0))
    chained = int(counters.get("chained_transitions", 0))
    entries = counters.get("native_entries")
    entries = None if entries is None else int(entries)
    code_b = counters.get("emitted_code_bytes")
    cycles = counters.get("host_cycles")
    smp_g = counters.get("smp_guarded_entries")

    def pm(n):
        return _sdiv(float(n) * 1_000_000.0, float(insns))

    chained_ratio = (
        None if entries is None
        else _clamp01(_sdiv(float(chained), float(chained) + float(entries)))
    )
    compile_share = (
        None if (compile_ms is None or total_ms is None)
        else _clamp01(_sdiv(compile_ms, total_ms))
    )
    smp_ratio = (
        None if (smp_g is None or entries is None)
        else _clamp01(_sdiv(float(int(smp_g)), float(entries)))
    )
    b_per = None if code_b is None else _sdiv(float(int(code_b)), float(insns))
    c_per = None if cycles is None else _sdiv(float(int(cycles)), float(insns))
    return {
        "slow_exits_per_m": pm(int(counters.get("slow_exits", 0))),
        "fast_tlb_hits_per_m": pm(hits),
        "fast_tlb_misses_per_m": pm(misses),
        "fast_tlb_hit_rate": _clamp01(_sdiv(float(hits), float(hits) + float(misses))),
        "native_entries_per_m": None if entries is None else pm(entries),
        "chained_block_ratio": chained_ratio,
        "compiled_blocks_per_m": pm(int(counters.get("compiled_blocks", 0))),
        "tlb_invalidations_per_m": pm(int(counters.get("tlb_invalidations", 0))),
        "compile_ms_share": compile_share,
        "code_bytes_per_guest_insn": b_per,
        "host_cycles_per_guest_insn": c_per,
        "smp_guarded_ratio": smp_ratio,
    }


def quantile(sorted_vals, p):
    if not sorted_vals:
        return 0.0
    pos = _clamp01(p) * (len(sorted_vals) - 1)
    lo, hi = math.floor(pos), math.ceil(pos)
    return sorted_vals[lo] + (sorted_vals[hi] - sorted_vals[lo]) * (pos - lo)


def summarize_arm(label, samples_ms):
    if not samples_ms or any(not math.isfinite(v) or v <= 0.0 for v in samples_ms):
        raise ValueError(f"{label}: samples must be non-empty finite positive floats")
    ordered = sorted(float(v) for v in samples_ms)
    med = quantile(ordered, 0.5)
    iqr = max(0.0, quantile(ordered, 0.75) - quantile(ordered, 0.25))
    spread_pct = _sdiv((ordered[-1] - ordered[0]) * 100.0, med)
    return {
        "label": label,
        "samples_ms": [float(v) for v in samples_ms],
        "median_ms": med,
        "iqr_ms": iqr,
        "spread_pct": spread_pct,
        "high_variance": spread_pct > HIGH_VARIANCE_SPREAD_PCT,
    }


def check_single_variable(changed_variables):
    if any(not isinstance(v, str) or not v.strip() for v in changed_variables):
        raise ValueError("changed_variables cannot contain blank or whitespace-only entries")
    if len(changed_variables) == 1:
        return True, None
    if not changed_variables:
        return False, "no changed variable declared; specify one change for attribution"
    joined = " + ".join(changed_variables)
    return False, f"multi-change bundle ({joined}): non-attributable to a single optimization"


def expected_pair_order(round_idx):
    return "ab" if round_idx % 2 == 0 else "ba"


def evaluate_ab(baseline_label, candidate_label, pairs, changed_variables):
    if not pairs:
        raise ValueError("A/B comparison requires at least one paired round")
    single_var, warning = check_single_variable(changed_variables)
    for idx, pair in enumerate(pairs):
        want = expected_pair_order(idx)
        if pair["round"] != idx or pair["order"] != want:
            raise ValueError(f"expected order {want} at round {idx}, got {pair}")
    base = summarize_arm(baseline_label, [p["baseline_ms"] for p in pairs])
    cand = summarize_arm(candidate_label, [p["candidate_ms"] for p in pairs])
    speedup = _sdiv(base["median_ms"], cand["median_ms"])
    delta_pct = _sdiv((cand["median_ms"] - base["median_ms"]) * 100.0, base["median_ms"])
    return {
        "pairs": pairs,
        "baseline": base,
        "candidate": cand,
        "relative_speedup": speedup,
        "delta_pct": delta_pct,
        "high_variance": base["high_variance"] or cand["high_variance"],
        "changed_variables": list(changed_variables),
        "single_variable": single_var,
        "bundle_warning": warning,
    }


def _aggregate_phases(phase_list):
    present = [p for p in phase_list if p is not None]
    if not present:
        return None
    out = {}
    for key in PHASE_FIELDS:
        vals = sorted(float(p[key]) for p in present if p.get(key) is not None)
        out[key] = quantile(vals, 0.5) if vals else None
    return out if any(v is not None for v in out.values()) else None


def _pick_median_round(records, median_ms):
    return min(records, key=lambda r: abs(r[0] - median_ms))[1] if records else None


def _fmt_opt(val, scale=1.0, prec=2, suffix=""):
    return "-" if val is None else f"{val * scale:.{prec}f}{suffix}"


def render_markdown(report):
    """Deterministic Markdown formatter for ARM64 A/B/B/A attribution reports."""
    mask = report.get("affinity_mask")
    lines = [
        f"# ARM64 Performance Attribution ({report['suite']})\n",
        f"- **Affinity**: `{report.get('affinity_mode', 'auto')}` (mask `{hex(mask) if mask else '-'}`)",
        f"- **PAuth Policy**: `{report['pauth_policy']}`",
        f"- **Telemetry**: `{report['telemetry']}`",
        f"- **Baseline (A)**: `{report['baseline_label']}`",
        f"- **Candidate (B)**: `{report['candidate_label']}`",
    ]
    if report["single_variable"]:
        joined = ", ".join(report["changed_variables"])
        lines.append(f"- **Attribution**: SINGLE-VARIABLE (`{joined}`)\n")
    else:
        lines.append(f"- **Attribution Warning**: {report['bundle_warning']}\n")
    if report.get("qemu_anchor_source"):
        version = report.get("qemu_version") or "version unrecorded in R3"
        lines.append(f"- **Pinned QEMU**: `{report['qemu_anchor_source']}` ({version})\n")
    lines.extend([
        "## Paired A/B/B/A Timing & Variance\n",
        "| Workload | Cores | Base Med (ms) | Base Spread% | Cand Med (ms) | Cand Spread% "
        "| Speedup (A/B) | QEMU (ms) | Cand vs QEMU | Status |",
        "|---|---:|---:|---:|---:|---:|---:|---:|---:|---|",
    ])
    for w in report["workloads"]:
        c = w["comparison"]
        q = _fmt_opt(w["qemu_anchor_ms"])
        speed = _fmt_opt(w.get("candidate_vs_qemu"), prec=3, suffix="x")
        status = "HIGH_VARIANCE" if c["high_variance"] else "OK"
        lines.append(
            f"| {w['workload']} | {w['cores']} | {c['baseline']['median_ms']:.2f} "
            f"| {c['baseline']['spread_pct']:.2f}% | {c['candidate']['median_ms']:.2f} "
            f"| {c['candidate']['spread_pct']:.2f}% | {c['relative_speedup']:.3f}x "
            f"| {q} | {speed} | {status} |"
        )
    if any(w["candidate_metrics"] is not None for w in report["workloads"]):
        lines.extend([
            "\n## Per-1M Guest Instruction Attribution (Candidate)\n",
            "| Workload | Slow/M | TLB Hit% | Entries/M | Chained% | Blocks/M | TLBI/M "
            "| Compile% | B/Insn | Cyc/Insn | SMP Guard% |",
            "|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|",
        ])
        for w in report["workloads"]:
            m = w["candidate_metrics"]
            if m is None:
                continue
            lines.append(
                f"| {w['workload']} | {m['slow_exits_per_m']:.2f} "
                f"| {m['fast_tlb_hit_rate'] * 100.0:.2f}% | {_fmt_opt(m['native_entries_per_m'])} "
                f"| {_fmt_opt(m['chained_block_ratio'], 100.0, 2, '%')} "
                f"| {m['compiled_blocks_per_m']:.2f} | {m['tlb_invalidations_per_m']:.2f} "
                f"| {_fmt_opt(m['compile_ms_share'], 100.0, 2, '%')} "
                f"| {_fmt_opt(m['code_bytes_per_guest_insn'], 1.0, 3)} "
                f"| {_fmt_opt(m['host_cycles_per_guest_insn'], 1.0, 3)} "
                f"| {_fmt_opt(m['smp_guarded_ratio'], 100.0, 2, '%')} |"
            )
    if any(w["candidate_phases"] is not None for w in report["workloads"]):
        lines.extend([
            "\n## Phase Breakdown (Candidate, ms)\n",
            "| Workload | Compile | Steady | Boot | Init | Fork/Exec | Awk | Pipeline | Poweroff |",
            "|---|---:|---:|---:|---:|---:|---:|---:|---:|",
        ])
        for w in report["workloads"]:
            p = w["candidate_phases"]
            if p is None:
                continue
            vals = [_fmt_opt(p[k]) for k in PHASE_FIELDS]
            lines.append(f"| {w['workload']} | {' | '.join(vals)} |")
    return "\n".join(lines) + "\n"


def _baremetal_phases(elapsed_ms, compile_ms):
    if compile_ms is None:
        return None
    tot = float(elapsed_ms)
    clamped = min(compile_ms, tot)
    return {
        "compile_ms": clamped, "steady_state_ms": max(0.0, tot - clamped),
        "boot_ms": None, "init_ms": None, "fork_exec_ms": None,
        "awk_ms": None, "pipeline_ms": None, "poweroff_ms": None,
    }


def run_ab_suite(
    baseline_bin, candidate_bin, baseline_label, candidate_label, changed_variables,
    specs, rounds=2, policy="FullQarma5", qemu_bin=None, baremetal_dir=None,
    alpine_assets=None, executor=None, stage_dir=None, dry_run=False,
    require_telemetry=False, qemu_anchor=None,
):
    """Execute alternating A/B/B/A rounds across specs and build an AttributionReport dict."""
    if rounds < 1:
        raise ValueError("rounds must be >= 1")
    single_var, warning = check_single_variable(changed_variables)
    anchors, version = {}, None
    if qemu_anchor is not None:
        if qemu_bin is not None:
            raise ValueError("--qemu and --qemu-anchor are mutually exclusive")
        anchors, version = load_qemu_anchor(qemu_anchor, policy, specs)
    plan, workloads = [], []
    for spec in specs:
        reims_k, reims_initrd = resolve_kernel(
            spec, "reims", baremetal_dir, alpine_assets, dry_run=dry_run
        )
        pairs = []
        arm_records = {"baseline": [], "candidate": []}
        arm_phases = {"baseline": [], "candidate": []}
        for idx in range(rounds):
            order = expected_pair_order(idx)
            arms = (("baseline", baseline_bin), ("candidate", candidate_bin))
            if order == "ba":
                arms = (arms[1], arms[0])
            results = {}
            for arm_name, binary in arms:
                cmd = build_command("reims", binary, policy, spec, reims_k, reims_initrd)
                plan.append({"workload": spec.name, "round": idx, "order": order,
                             "arm": arm_name, "cmd": cmd})
                if dry_run:
                    results[arm_name] = 100.0
                    continue
                cap = executor.run("reims", cmd)
                if cap.timed_out or cap.returncode != 0:
                    raise RuntimeError(f"{spec.name} {arm_name} failed: rc={cap.returncode}")
                counters = parse_reims_stderr(cap.stderr_text)
                if counters and counters["host_cycles"] is None:
                    counters["host_cycles"] = cap.host_cycles
                if require_telemetry and counters is None:
                    raise RuntimeError(f"{spec.name} {arm_name}: missing jit_stats telemetry")
                comp_ms = counters["compile_ms"] if counters else None
                if spec.is_linux:
                    phases = parse_alpine_phases(
                        cap.serial_events, spec.cores, cap.elapsed_ms, comp_ms
                    )
                else:
                    parse_baremetal_checksum(cap.serial_events, spec.expected_checksum)
                    phases = _baremetal_phases(cap.elapsed_ms, comp_ms)
                results[arm_name] = cap.elapsed_ms
                arm_records[arm_name].append((cap.elapsed_ms, counters))
                arm_phases[arm_name].append(phases)
            pairs.append({
                "round": idx, "order": order,
                "baseline_ms": results["baseline"], "candidate_ms": results["candidate"],
            })
        qemu_anchor_ms = anchors.get((spec.name, spec.cores))
        if qemu_bin is not None:
            qemu_k, qemu_initrd = resolve_kernel(
                spec, "qemu", baremetal_dir, alpine_assets, dry_run=dry_run
            )
            log_dir = Path(stage_dir) if stage_dir else ORACLE_ROOT
            log = log_dir / f"qemu-{sanitize_slug(spec.name)}.log"
            qcmd = build_command(
                "qemu", qemu_bin, policy, spec, qemu_k, qemu_initrd, serial_log=log
            )
            samples = []
            for idx in range(rounds):
                plan.append({"workload": spec.name, "round": idx, "order": "anchor",
                             "arm": "qemu", "cmd": qcmd})
                if dry_run:
                    continue
                qcap = executor.run("qemu", qcmd, serial_log=log)
                if qcap.timed_out or qcap.returncode != 0:
                    raise RuntimeError(f"{spec.name} qemu anchor failed: rc={qcap.returncode}")
                if spec.is_linux:
                    parse_alpine_phases(qcap.serial_events, spec.cores, qcap.elapsed_ms)
                else:
                    parse_baremetal_checksum(qcap.serial_events, spec.expected_checksum)
                samples.append(qcap.elapsed_ms)
            if samples:
                qemu_anchor_ms = summarize_arm("qemu", samples)["median_ms"]
        cmp = evaluate_ab(baseline_label, candidate_label, pairs, changed_variables)
        base_c = _pick_median_round(arm_records["baseline"], cmp["baseline"]["median_ms"])
        cand_c = _pick_median_round(arm_records["candidate"], cmp["candidate"]["median_ms"])
        workloads.append({
            "workload": spec.name, "cores": spec.cores,
            "baseline_counters": base_c, "candidate_counters": cand_c,
            "baseline_metrics": compute_per_million(base_c) if base_c else None,
            "candidate_metrics": compute_per_million(cand_c) if cand_c else None,
            "baseline_phases": _aggregate_phases(arm_phases["baseline"]),
            "candidate_phases": _aggregate_phases(arm_phases["candidate"]),
            "comparison": cmp, "qemu_anchor_ms": qemu_anchor_ms,
            "candidate_vs_qemu": qemu_anchor_ms / cmp["candidate"]["median_ms"] if qemu_anchor_ms else None,
        })
    has_telem = any(w["baseline_counters"] or w["candidate_counters"] for w in workloads)
    return {
        "schema_version": SCHEMA_VERSION, "suite": "phase-r3-ab",
        "affinity_mode": getattr(executor, "affinity_mode", "auto"),
        "affinity_mask": getattr(executor, "affinity_mask", None),
        "qemu_anchor_source": str(qemu_anchor) if qemu_anchor else None,
        "qemu_version": version, "qemu_accel": "tcg" if anchors or qemu_bin else None,
        "pauth_policy": policy, "telemetry": "present" if has_telem else "absent",
        "baseline_label": baseline_label, "candidate_label": candidate_label,
        "changed_variables": list(changed_variables),
        "single_variable": single_var, "bundle_warning": warning, "workloads": workloads,
    }, plan


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--baseline", type=Path, required=True)
    parser.add_argument("--candidate", type=Path, required=True)
    parser.add_argument("--baseline-label", default="baseline")
    parser.add_argument("--candidate-label", default="candidate")
    parser.add_argument("--change", "--variable", dest="change", action="append", default=[])
    parser.add_argument("--suite", choices=("all", "baremetal", "core7", "alpine", "tier-a"), default="all")
    parser.add_argument("--workloads", help="Comma-separated workload names")
    parser.add_argument("--rounds", type=int, default=2)
    parser.add_argument("--policy", choices=tuple(FIDELITY_POLICIES), default="FullQarma5")
    qemu = parser.add_mutually_exclusive_group()
    qemu.add_argument("--qemu", type=Path)
    qemu.add_argument("--qemu-anchor", type=Path, help="reuse a pinned R3 JSON instead of launching QEMU")
    parser.add_argument("--baremetal-dir", type=Path)
    parser.add_argument("--alpine-dir", type=Path)
    parser.add_argument("--out-dir", type=Path, default=ORACLE_ROOT)
    parser.add_argument("--tag", default="arm64-ab-attribution")
    parser.add_argument("--timeout", type=float, default=180.0)
    parser.add_argument("--affinity", default="auto", metavar="auto|pcore|MASK")
    parser.add_argument("--require-telemetry", action="store_true")
    parser.add_argument("--dry-run", action="store_true")
    args = parser.parse_args(argv)
    try:
        tag = validate_tag(args.tag)
        affinity = parse_affinity_mode(args.affinity)
        out_dir = validate_oracle_dir(args.out_dir)
        check_single_variable(args.change)
        only = args.workloads.split(",") if args.workloads else None
        specs = build_catalog(args.suite, only)
        stage_dir = out_dir / f"{tag}-stage"
        outputs = ((out_dir / f"{tag}.{suffix}").resolve() for suffix in ("json", "md", "plan.json"))
        if args.qemu_anchor and args.qemu_anchor.resolve() in outputs:
            raise ValueError("output would overwrite pinned QEMU anchor")
        version = probe_qemu_version(args.qemu) if args.qemu and not args.dry_run else None
        alpine_assets = None
        if not args.dry_run and any(s.is_linux for s in specs):
            if not args.alpine_dir:
                raise ValueError("--alpine-dir is required for Alpine workloads")
            alpine_assets = stage_alpine(args.alpine_dir, stage_dir)
        executor = LiveExecutor(stage_dir, args.timeout, affinity=affinity)
        report, plan = run_ab_suite(
            args.baseline, args.candidate, args.baseline_label, args.candidate_label,
            args.change, specs, args.rounds, args.policy, args.qemu,
            args.baremetal_dir, alpine_assets, executor, stage_dir, args.dry_run,
            args.require_telemetry, args.qemu_anchor,
        )
        if version:
            report["qemu_version"] = version
        out_dir.mkdir(parents=True, exist_ok=True)
        if args.dry_run:
            for entry in plan:
                entry.update(affinity_mode=affinity[0], affinity_mask=affinity[1])
            (out_dir / f"{tag}.plan.json").write_text(
                json.dumps(plan, indent=2, allow_nan=False) + "\n", encoding="utf-8"
            )
            print(f"DRY-RUN planned {len(plan)} runs across {len(specs)} workloads")
            return 0
        (out_dir / f"{tag}.json").write_text(
            json.dumps(report, indent=2, allow_nan=False) + "\n", encoding="utf-8"
        )
        (out_dir / f"{tag}.md").write_text(render_markdown(report), encoding="utf-8")
        print(f"Wrote {out_dir / (tag + '.json')} and .md")
        return 0
    except (OSError, ValueError, RuntimeError) as exc:
        print(f"arm64_attribution: {exc}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
