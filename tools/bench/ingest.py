"""Validate published E005 and E007 reports without launching the oracle."""
from itertools import product
import json
from math import isclose, isfinite
from statistics import geometric_mean, median

from schema import FIDELITY_POLICIES, HOST, fidelity_matrix, number

POLICIES = ("FullQarma5", "ImpdefFast", "NullCompat")
WORKLOADS = ("IntAlu", "BranchIndirect", "MemStrided4K", "MemStrided16K", "NeonSimd",
             "PauthStress", "MmuTlbWalk4K", "MmuTlbWalk16K", "XnuMixedTrace", "NeonAdvSimd")
SMP = ("LseAtomicsSmp", "IndependentCompute")


def require(condition, why):
    if not condition:
        raise ValueError(f"oracle: {why}")


def positive(x):
    require(number(x, "sample") > 0, "expected positive sample")
    return x


def check(row, key, computed):
    require(isclose(number(row[key], key), computed, abs_tol=1e-9), f"inconsistent {key}")


def samples(data, check_spread=True):
    require(isinstance(data, list) and len(data) == 3, "need three samples")
    mid = median(positive(v) for v in data)
    if check_spread:
        require((max(data)-min(data))/mid*100 <= 10, "excessive spread")
    return mid


def timing(row, hz):
    net = positive(samples(row["hot_ms"]) - samples(row["cold_ms"], False))
    check(row, "net_ms", net)
    count = row["instructions"]
    require(type(count) is int and count > 0, "invalid instruction count")
    check(row, "cpi", net * hz / (1000 * count))
    return net


def quiet(sample):
    limit = positive(sample["max_bg_cpu_pct"])
    require(sample["contaminated"] is False and limit <= 35
            and number(sample["pre_cpu_pct"], "pre CPU") <= limit
            and number(sample["post_cpu_pct"], "post CPU") <= limit
            and number(sample["free_ram_gib"], "free RAM") >= 8, "contaminated row")


def matrix(data, keys, expected):
    require(isinstance(data, list), "expected row array")
    rows = {tuple(row[k] for k in keys): row for row in data}
    require(len(rows) == len(data) and rows.keys() == set(expected), "incomplete or duplicate matrix")
    return rows


def smp_scaling(data):
    rows = matrix(data, ("policy", "workload", "cores"), product(POLICIES, SMP, (1, 2, 4)))
    for policy, kind in product(POLICIES, SMP):
        for cores in (1, 2, 4):
            row = rows[policy, kind, cores]
            require(type(row["cores"]) is int, "invalid core count")
            rate = positive(row["iterations_per_cpu"]) * cores * 1000 / samples(row["wall_ms"])
            if cores == 1:
                base = rate
            check(row, "iterations_per_second", rate)
            check(row, "scaling", rate / base)
    return rows["FullQarma5", "LseAtomicsSmp", 4]["scaling"]


def summarize(report):
    if isinstance(report, dict) and report.get("schema_version") == 3:
        return summarize_fidelity(report)
    require(report["schema_version"] == 2, "expected schema_version 2")
    hz = positive(report["tsc"]["tsc_hz"])
    rows = matrix(report["rows"], ("policy", "workload"), product(POLICIES, WORKLOADS))
    total_ms = 0
    expected = 1 + len(POLICIES)
    ratios = {}
    for key, row in rows.items():
        quiet(row["window"])
        attempts = row["tcg_attempts"]
        require(type(attempts) is int and 1 <= attempts <= 8, "invalid retry count")
        expected += 1 + 6 * attempts
        jit = timing(row["jit"], hz)
        tcg = timing(row["tcg"], hz)
        require(row["jit"]["instructions"] == row["tcg"]["instructions"], "unmatched timings")
        check(row, "speedup_vs_tcg", tcg / jit)
        total_ms += jit
        ratios[key] = tcg / jit
    children = report["children"]
    require(isinstance(children, list) and len(children) == expected, "child accounting mismatch")
    for child in children:
        require(child["exited_normally"] is True and child["timed_out"] is False
                and type(child["exit_code"]) is int and child["exit_code"] == 0
                and child["confirmed_dead_after_drop"] is True, "failed child or teardown")
    scaling = smp_scaling(report["smp"])
    cpi = rows["FullQarma5", "MmuTlbWalk4K"]["jit"]["cpi"]
    # Keep the public 30-row aggregate explicitly distinct from policy-specific evidence.
    detail = ", ".join(f"{p} {geometric_mean(ratios[p, w] for w in WORKLOADS):.5g}×"
                       for p in POLICIES)
    return f'''[[targets]]
name = "FyRun ARM64 JIT · E005"
hardware = "{HOST}"
provenance = "same_host"
unquiet_warning = true
# Only replace the warning with verdict = "CLEAN" after verifying the matching
# publisher window.json and physical host. A Tier2Report has no outer verdict.
note = "E005 · 30 clean rows · GM by policy: {detail} · CPI and SMP: FullQarma5"
jit_wall_ms = {total_ms}
[targets.values]
arm64_jit_gm_vs_tcg = {geometric_mean(ratios.values())}
arm64_jit_4k_tlb_cpi = {cpi}
arm64_jit_smp_4c_scaling = {scaling}
'''


def unique(pairs):
    data = dict(pairs)
    require(len(data) == len(pairs), "duplicate JSON key")
    return data


def finite_float(raw):
    result = float(raw)
    require(isfinite(result), "non-finite JSON number")
    return result


def ingest(path, suite=None):
    if path.name.endswith(".pending") or path.name.lower() == "rejected.json":
        raise ValueError("expected a published oracle report")
    report = json.loads(path.read_text(encoding="utf-8"), object_pairs_hook=unique,
                        parse_constant=finite_float, parse_float=finite_float)
    try:
        if suite:
            require(report["schema_version"] == {"e005": 2, "e007": 3}[suite], "wrong suite")
        return summarize(report)
    except (KeyError, TypeError, OverflowError) as exc:
        raise ValueError(f"malformed oracle report: {exc}") from exc


def successful(child):
    require(type(child["pid"]) is int and child["pid"] > 0
            and child["exited_normally"] is True and child["timed_out"] is False
            and type(child["exit_code"]) is int and child["exit_code"] == 0
            and child["confirmed_dead_after_drop"] is True, "child failure or teardown")
    return positive(child["cpu"]["wall_ms"])


def fidelity_sample(sample, workload, checksum):
    require(sample["checksum"] == checksum, "wrong guest result")
    child = sample["child"]
    total = successful(child) + number(child["launch_ms"], "launch")
    check(sample, "cold_total_ms", total)
    begin = number(sample["start_ms"], "start")
    end = positive(sample["end_ms"])
    require(begin < end <= total, "invalid interval")
    check(sample, "net_ms", end - begin)
    if workload.startswith("alpine_"):
        require(sample["calibration"] is None, "unexpected Linux calibration")
        require((begin == 0) == (workload == "alpine_cold_boot"), "invalid boot origin")
    else:
        cal = sample["calibration"]
        check(sample, "start_ms", successful(cal) + number(cal["launch_ms"], "launch"))
        check(sample, "end_ms", total)
    return end - begin, total


def fidelity_row(row, rounds, expected):
    count, checksum = expected
    require(type(row["iterations"]) is int and row["iterations"] == count
            and type(row["cores"]) is int, "invalid workload size")
    pairs = row["samples"]
    require(isinstance(pairs, list) and len(pairs) == rounds, "missing round")
    for index, pair in enumerate(pairs):
        require(pair["reims_first"] is (index % 2 == 0), "wrong engine order")
        quiet(pair["window"])
    times = []
    for engine in ("reims", "qemu"):
        require(row[engine + "_checksum"] == checksum, "unverified checksum")
        samples = [fidelity_sample(pair[engine], row["workload"], checksum) for pair in pairs]
        net, cold = zip(*samples)
        mid = median(net)
        check(row[engine], "median_ms", mid)
        check(row[engine], "cold_median_ms", median(cold))
        check(row[engine], "spread_pct", (max(net) - min(net)) * 100 / mid)
        times.append(mid)
    check(row, "ratio", times[0] / times[1])
    return times[0] / times[1]


def same_boot(rows):
    for cores in (1, 4):
        boot = rows["alpine_cold_boot", "alpine", cores]["samples"]
        user = rows["alpine_userland", "alpine", cores]["samples"]
        for first, second in zip(boot, user):
            require(first["window"] == second["window"], "Linux window mismatch")
            for engine in ("reims", "qemu"):
                a, b = first[engine], second[engine]
                require(a["child"] == b["child"] and a["end_ms"] <= b["start_ms"],
                        "Linux measurements from different boots")


def fidelity_profile(profile, rounds):
    policy = profile["policy"]
    require((profile["reims_pauth"], profile["qemu_cpu"]) == FIDELITY_POLICIES[policy],
            "unmatched PAuth flags")
    expected = fidelity_matrix()
    rows = matrix(profile["rows"], ("workload", "variant", "cores"), expected)
    ratios = {key: fidelity_row(row, rounds, expected[key]) for key, row in rows.items()}
    same_boot(rows)
    worst = max(ratios.values())
    linux = max(v for k, v in ratios.items() if k[1] == "alpine")
    check(profile, "worst_ratio", worst)
    check(profile, "linux_ratio", linux)
    for engine in ("reims", "qemu"):
        def ms(kind, variant, cores=1):
            return rows[kind, variant, cores][engine]["median_ms"]

        single = ms("smp_store_tax", "single")
        dual = ms("smp_store_tax", "independent-writes", 2)
        check(profile["smp_scaling"], engine, 2 * single / dual)
        check(profile["parked_store_tax"], engine, ms("smp_store_tax", "ap-parked", 2) / single)
        check(profile["cross_page_tax"], engine,
              ms("cross_page_call", "chain") / ms("same_page_call", "chain"))

    scaling = profile["smp_scaling"]
    note = (f"E007 · {rounds} rounds · Reims/QEMU time · worst {worst:.6g} · Linux {linux:.6g}"
            f" · SMP scaling {scaling['reims']:.6g}/{scaling['qemu']:.6g}")
    detail = ['[[targets]]', f'name = "FyRun ARM64 · E007 · {policy}"', f'hardware = "{HOST}"',
              'provenance = "same_host"', 'unquiet_warning = true', f'note = "{note}"',
              '[targets.fidelity]']
    for key in ("worst_ratio", "linux_ratio"):
        detail.append(f"{key} = {profile[key]}")
    for key in ("smp_scaling", "parked_store_tax", "cross_page_tax"):
        for engine in ("reims", "qemu"):
            detail.append(f"{key}_{engine} = {profile[key][engine]}")
    for (workload, variant, cores), ratio in ratios.items():
        detail.append(f"{workload}_{variant}_{cores}c = {ratio}")
    return "\n".join(detail) + "\n"


def summarize_fidelity(report):
    require(report["suite"] == "e007" and type(report["schema_version"]) is int, "wrong E007 schema")
    rounds = report["rounds"]
    require(type(rounds) is int and 1 <= rounds <= 100, "invalid round count")
    require(type(report["surviving_children"]) is int and report["surviving_children"] == 0,
            "surviving processes")
    require(isinstance(report["qemu_version"], str) and report["qemu_version"].strip(), "missing QEMU")
    successful(report["version_child"])
    profiles = report["profiles"]
    require(isinstance(profiles, list) and [p["policy"] for p in profiles]
            in (["FullQarma5"], list(FIDELITY_POLICIES)), "missing or duplicate policy")
    return "\n".join(fidelity_profile(p, rounds) for p in profiles)


if __name__ == "__main__":
    import argparse
    from pathlib import Path

    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("suite", choices=("e005", "e007"))
    parser.add_argument("report", type=Path)
    parser.add_argument("--out", type=Path, required=True)
    args = parser.parse_args()
    try:
        require(args.out.resolve() != args.report.resolve(), "output must differ from input")
        snippet = ingest(args.report, args.suite)
        args.out.write_text(snippet, encoding="utf-8")
    except (OSError, ValueError) as error:
        parser.error(str(error))
