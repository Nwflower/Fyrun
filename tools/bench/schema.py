"""Fail-closed release manifest reader. Missing TOML keys represent null cells."""
from dataclasses import dataclass
from datetime import date
from math import isfinite
from pathlib import Path
import re
import tomllib
from urllib.parse import urlsplit

from metrics import HYPERVISOR, METRICS

HOST = "i7-12700K + RTX 4070 Ti + 32 GiB RAM + Windows 10 Pro 19045"
SAME = "same_host"
LOCAL = "cross_device_local"
DISCLOSED = "cross_device_disclosed"
MARKS = "*†‡"


@dataclass(frozen=True)
class Value:
    low: float
    high: float
    approximate: bool = False

    def __str__(self):
        def fmt(n):
            return f"{n:,}" if isinstance(n, int) else f"{n:,.8g}"

        if self.low != self.high:
            return f"{fmt(self.low)}–{fmt(self.high)}"
        return ("~" if self.approximate else "") + fmt(self.low)


@dataclass(frozen=True)
class Target:
    name: str
    provenance: str
    hardware: str
    values: dict[str, Value]
    note: str
    flagship: bool = False
    mark: str = ""
    urls: tuple[str, ...] = ()
    jit_wall_ms: float | None = None
    unquiet_warning: bool = False
    fidelity: dict[str, float] | None = None

    @property
    def same(self):
        return self.provenance == SAME


def fields(obj, allowed, where):
    if not isinstance(obj, dict):
        raise ValueError(f"{where} must be a table")
    extra = obj.keys() - set(allowed)
    if extra:
        raise ValueError(f"unknown {where} field(s): {sorted(extra)}")


def string(obj, key):
    s = obj.get(key)
    if not isinstance(s, str) or not s.strip() or not s.isprintable():
        raise ValueError(f"missing or invalid {key}")
    return s.strip()


def number(x, field):
    if type(x) not in (float, int) or x < 0 or x > 1e308 or not isfinite(x):
        raise ValueError(f"{field} must be a finite non-negative number")
    return x


def value(raw, key, disclosed):
    if disclosed and isinstance(raw, dict):
        if raw.keys() == {"approx"}:
            n = number(raw["approx"], key)
            return Value(n, n, True)
        if raw.keys() == {"min", "max"}:
            lo, hi = number(raw["min"], key), number(raw["max"], key)
            if lo < hi:
                return Value(lo, hi)
        raise ValueError(f"invalid disclosed range or approximation for {key}")
    n = number(raw, key)
    return Value(n, n)


def source_link(row, key):
    url = string(row, key)
    parts = urlsplit(url)
    if (parts.scheme not in ("https", "http") or not parts.hostname
            or parts.username is not None or parts.port == 0 or re.search(r'[\s<>"|\\]', url)):
        raise ValueError(f"invalid {key}")
    return url


def citation(row):
    urls = (source_link(row, "source_url"),)
    if "supplement_url" in row:
        urls += (source_link(row, "supplement_url"),)
    day = row.get("source_date")
    if isinstance(day, str):
        day = date.fromisoformat(day)
    if type(day) is not date:
        raise ValueError("missing or invalid source_date")
    mark = string(row, "footnote_key")
    if mark not in tuple(MARKS):
        raise ValueError("footnote_key must be *, † or ‡")
    return mark, urls, f"Community disclosure · source {day.isoformat()}"


def parse_target(row):
    if not isinstance(row, dict):
        raise ValueError("target must be a table")
    name = string(row, "name")
    hardware = string(row, "hardware")
    tier = string(row, "provenance")
    allowed = {"name", "hardware", "provenance", "values", "note"}
    mark, urls, warning = "", (), False
    wall = None
    if tier == SAME:
        allowed.update(("fidelity", "verdict", "unquiet_warning", "flagship", "wall_s", "jit_wall_ms"))
        if hardware != HOST:
            raise ValueError(f"{name}: same_host hardware must match {HOST}")
        warning = row.get("unquiet_warning", False)
        verdict = row.get("verdict", "UNKNOWN")
        if (type(warning) is not bool or verdict not in ("CLEAN", "CONTAMINATED", "UNKNOWN")
                or (verdict != "CLEAN" and not warning)):
            raise ValueError(f"{name}: require CLEAN or explicit unquiet_warning = true")
        status = f"Quiet window · {verdict}" if not warning else f"UNQUIET WARNING · {verdict}"
        if "jit_wall_ms" in row:
            wall = number(row["jit_wall_ms"], "jit_wall_ms")
            if not 0 < wall <= METRICS["arm64_jit_gm_vs_tcg"].wall_budget_s * 1000:
                raise ValueError("invalid JIT time")
    elif tier == LOCAL:
        allowed.add("wall_s")
        status = "Local native device"
    elif tier == DISCLOSED:
        allowed.update(("source_date", "source_url", "supplement_url", "footnote_key"))
        mark, urls, status = citation(row)
    else:
        raise ValueError(f"{name}: unknown provenance {tier}")
    fields(row, allowed, name)
    if type(row.get("flagship", False)) is not bool:
        raise ValueError("flagship must be boolean")
    raw = row.get("values", {})
    fields(raw, METRICS, "metric")
    values = {}
    for key, item in raw.items():
        if tier != SAME and METRICS[key].card == HYPERVISOR:
            raise ValueError(f"{name}: {key} is same_host only")
        if item is not None:
            values[key] = value(item, key, tier == DISCLOSED)
            if key in ("cold_boot_login_s", "snapshot_restore_ms"):
                scale = 1000 if METRICS[key].unit == "ms" else 1
                if values[key].high > METRICS[key].wall_budget_s * scale:
                    raise ValueError(f"{key} exceeds wall budget")
    if wall is not None and "arm64_jit_gm_vs_tcg" not in values:
        raise ValueError("jit_wall_ms requires GM")
    durations = row.get("wall_s", {})
    fields(durations, values, "wall_s")
    for key, seconds in durations.items():
        if not 0 < number(seconds, key) <= METRICS[key].wall_budget_s:
            raise ValueError(f"{key} outside wall budget")
    if "note" in row:
        status += " · " + string(row, "note")
    fidelity = None
    if "fidelity" in row:
        if values or wall is not None:
            raise ValueError("E007 requires a separate target")
        fidelity = parse_fidelity(row["fidelity"])
    return Target(name, tier, hardware, values, status, row.get("flagship", False),
                  mark, urls, wall, warning, fidelity)


def validate(data):
    fields(data, {"targets"}, "manifest")
    rows = data.get("targets")
    if not isinstance(rows, list) or not rows:
        raise ValueError("require at least one [[targets]] table")
    targets = [parse_target(row) for row in rows]
    for attr in ("name", "mark", "flagship"):
        keys = [getattr(t, attr) for t in targets if getattr(t, attr)]
        if len(set(keys)) != len(keys):
            raise ValueError(f"duplicate {attr}")
    return sorted(targets, key=lambda target: not target.same)


def load(path: Path):
    with path.open("rb") as f:
        return validate(tomllib.load(f))


# E007 keeps per-workload ratios out of the E005 geometric-mean metric.
# Values are (iterations, exact result) for the pinned guest programs.
ALPINE_RESULT = "120 50005000 bb9f8df61474d25e71fa00722318cd387396ca1736605e1248821cc0de3d3af8  -"
FIDELITY_POLICIES = {
    "FullQarma5": ("full", "max,pauth-qarma5=on"),
    "ImpdefFast": ("impdef", "max,pauth-impdef=on"),
}


def fidelity_matrix():
    cases = {}

    def bare(name, variant, count, checksum, cores=1):
        cases[name, variant, cores] = (count, f"{checksum:016x}")

    for variant in ("dc-zva", "stp"):
        bare("zero_page", variant, 1024, 0)
    for kind in ("cross_page_call", "same_page_call"):
        bare(kind, "chain", 100_000, 256 * 100_000)
    for variant in ("granule4k", "granule16k"):
        bare("mmu_context_switch", variant, 300_000, (11 + 23 + 2 * 7) * 300_000)
    bare("syscall_return", "pac", 200_000, 200_000 * 200_001 // 2)
    bare("smp_store_tax", "single", 24_000_000, 24_000_000)
    bare("smp_store_tax", "ap-parked", 24_000_000, 24_000_000, 2)
    bare("smp_store_tax", "independent-writes", 24_000_000, 48_000_000, 2)
    for cores in (1, 4):
        cases["alpine_cold_boot", "alpine", cores] = (1, f"6.12.115-0-virt/{cores}")
        cases["alpine_userland", "alpine", cores] = (1, ALPINE_RESULT)
    return cases


def parse_fidelity(raw):
    ratios = {f"{w}_{v}_{c}c" for w, v, c in fidelity_matrix()}
    controls = {f"{name}_{engine}" for name in ("smp_scaling", "parked_store_tax", "cross_page_tax")
                for engine in ("reims", "qemu")}
    keys = ratios | controls | {"worst_ratio", "linux_ratio"}
    fields(raw, keys, "fidelity")
    if raw.keys() != keys or any(number(v, k) <= 0 for k, v in raw.items()):
        raise ValueError("invalid or incomplete E007 comparison")
    if (raw["worst_ratio"] != max(raw[k] for k in ratios)
            or raw["linux_ratio"] != max(raw[k] for k in ratios if k.startswith("alpine_"))):
        raise ValueError("inconsistent E007 summary")
    return dict(raw)
