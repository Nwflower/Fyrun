"""Two observations per direction at most. Rotation REPLACES a paid slot."""

from collections import Counter
from datetime import datetime, timezone

DIRECTIONS = {
    "data": ("sqlite", "zstd"),
    "build": ("gcc", "busybox"),
    "files": ("git", "disk"),
    "dynamic": ("runtime", "jit", "python"),
    "vm": ("faults", "cow", "memory"),
    "parallel": ("process", "blas"),
    "network": ("service", "tcp"),
    "os": ("boot", "idle"),
}
DIRECTION = {name: k for k, items in DIRECTIONS.items() for name in items}
CORE = ("sqlite", "zstd", "git", "gcc", "process", "faults", "cow", "blas", "jit")
DEFAULT = {
    "quick": CORE,
    "standard": CORE + ("busybox", "service", "tcp"),
    "full": CORE + ("busybox", "runtime", "service", "tcp", "idle"),
}
# The same workload never appears twice in one run. The epoch is reproducible
# offline; all engines share the sealed image for that epoch.
ROTATION = (
    ("git", "git_grep"),
    ("zstd", "zstd_decompress"),
    ("jit", "python"),
    ("faults", "memory"),
)


def epoch():
    return datetime.now(timezone.utc).date().toordinal()


def choose(level, only, cycle):
    if only and cycle is not None:
        raise ValueError("rolling replaces a default slot, incompatible with --only")
    if len(only) != len(set(only)):
        raise ValueError("duplicate groups")
    groups = list(only or DEFAULT[level])
    if cycle is not None:
        fixed, swap = ROTATION[cycle % len(ROTATION)]
        if swap in DIRECTION:
            groups[groups.index(fixed)] = swap
    return groups


def check_budget(jobs):
    counts = Counter(["os"])  # boot
    for job in jobs:
        group = job["group"]
        if group != "custom" and group not in DIRECTION:
            raise ValueError("unknown group: " + group)
        direction = DIRECTION.get(group, "custom")
        counts[direction] += 1
        if counts[direction] > 2:
            raise ValueError("at most two cases per direction: " + direction)


def select(p, cycle):
    candidates = {j["name"]: j for j in p.jobs}
    if len(candidates) != len(p.jobs):
        raise ValueError("duplicate case name")
    swap = ROTATION[cycle % len(ROTATION)][1] if cycle is not None else None
    if "zstd_compress" in candidates:
        comp = candidates["zstd_compress"]
        decomp = candidates["zstd_decompress"]
        if swap == "zstd_decompress":
            decomp["before"] = comp["run"] + "\n" + comp["check"]
            del candidates["zstd_compress"]
        else:
            comp["check"] += "\n" + decomp["run"] + "\n" + decomp["check"]
            del candidates["zstd_decompress"]
    if "git_checkout" in candidates:
        if swap == "git_grep":
            del candidates["git_checkout"]
        else:
            del candidates["git_grep"]
    jobs = list(candidates.values())
    # A cold CPython launch is always measured before other Python workloads.
    positions = (
        "runtime",
        "sqlite",
        "zstd",
        "git",
        "gcc",
        "busybox",
        "process",
        "faults",
        "cow",
        "blas",
        "jit",
        "service",
        "tcp",
        "idle",
        "disk",
    )
    aliases = {"python": "jit", "memory": "faults"}
    jobs.sort(key=lambda j: positions.index(aliases.get(j["group"], j["group"])))
    check_budget(jobs)
    p.jobs = jobs
    if cycle is not None:
        if len(jobs) != len(DEFAULT[p.level]):
            raise ValueError("rolling slot count changed")
        p.rotation = next(j["name"] for j in jobs if swap in (j["name"], j["group"]))


MICRO = {
    "integer": ("sha256_mix", "hash_probe"),
    "numeric": ("matrix_f32",),
    "calls": ("call_tree", "cross_page_call_chain"),
    "memory": ("zero_page_dc-zva", "zero_page_stp"),
    "switch": ("mmu_context_switch_asid16", "mmu_context_switch_granule4k"),
    "smp": ("smp_store_tax_single", "smp_store_tax_independent-writes"),
}


def micro(jobs, only):
    fixed = {n for names in MICRO.values() for n in names}
    chosen = set(only) if only else fixed
    if chosen - {j["name"] for j in jobs}:
        raise ValueError("unknown micro case")

    def group(n):
        for k, names in MICRO.items():
            if n in names:
                return k
        if n.startswith("mmu_"):
            return "switch"
        if n.startswith("smp_"):
            return "smp"
        if "call" in n:
            return "calls"
        return "integer"

    if any(v > 2 for v in Counter(map(group, chosen)).values()):
        raise ValueError("at most two diagnostics per direction")
    return [j for j in jobs if j["name"] in chosen]
