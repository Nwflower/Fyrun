"""Inspect libtest timings and run directed ARM64 mutations in a disposable workspace.

slow-tail reads Cargo text, libtest JSON lines, or a JSON array of
{"kind":"integration","name":"test","duration_ms":2345} records.
For stable libtest only aggregate binary times are available. Cargo's
Running lines may be separate from stdout.
"""
import argparse
import json
import math
import re
import shutil
import sys
import tempfile
from dataclasses import asdict, dataclass
from decimal import Decimal, InvalidOperation
from pathlib import Path

sys.dont_write_bytecode = True
HERE = Path(__file__).resolve().parent
if str(HERE) not in sys.path:
    sys.path.insert(0, str(HERE))

import job_monitor
from workspace import ROOT, locked_cargo_env

LIMITS = {"unit": 300, "integration": 2000}
HEADER = re.compile(r"^(?:Running\s+(?:(unittests)\s+)?(\S+)|Doc-tests\s+(\S+))")
TIME = r"(\d+(?:\.\d+)?)\s*(ms|s)"
CASE = re.compile(r"^test (.+?) \.\.\. (?:ok|FAILED)\s+<?" + TIME + r">?$")
SUMMARY = re.compile(r"^test result: .*finished in " + TIME + r"$")


def milliseconds(value, unit):
    if not isinstance(value, (float, int, str)) or isinstance(value, bool):
        raise ValueError("invalid duration")
    try:
        return float(Decimal(str(value)) * (1000 if unit == "s" else 1))
    except InvalidOperation as error:
        raise ValueError("invalid duration") from error


def timing(kind, name, ms, scope="test", binary=None):
    if not isinstance(kind, str) or kind not in LIMITS or not isinstance(name, str) or not name.strip():
        raise ValueError("expected a named unit or integration test")
    if type(ms) not in (float, int) or not math.isfinite(ms) or ms < 0:
        raise ValueError(f"invalid duration for {name}")
    return dict(kind=kind, name=name, duration_ms=ms, scope=scope, binary=binary)


def structured(data, kind, binary):
    if not isinstance(data, dict):
        raise ValueError("expected a timing object")
    if data.get("type") in ("suite", "test") and "exec_time" not in data:
        return None
    if data.get("type") == "suite" or data.get("event") == "ignored":
        return None
    if "duration_ms" in data:
        ms = data["duration_ms"]
    elif "exec_time" in data:
        ms = milliseconds(data["exec_time"], "s")
    else:
        raise ValueError("missing duration_ms or exec_time")
    return timing(data.get("kind", kind), data.get("name"), ms, binary=binary)


def parse_timings(content, default_kind="unit"):
    if re.match(r"\s*\[\s*\{", content):
        return [row for item in json.loads(content) if (row := structured(item, default_kind, None))]
    lines = re.sub(r"\x1b\[[0-9;]*m", "", content).splitlines()
    headers = []
    for line in lines:
        match = HEADER.match(line.strip())
        if match:
            unit, path, doc = match.groups()
            headers.append(("unit" if unit or doc else "integration", path or doc))
    rows = []
    index = 0
    has_cases = False
    for line in lines:
        line = line.strip()
        kind, binary = headers[index] if index < len(headers) else (default_kind, None)
        total = None
        if line.startswith("{"):
            item = json.loads(line)
            row = structured(item, kind, binary)
            if row:
                rows.append(row)
                has_cases = True
            if item.get("type") == "suite" and "exec_time" in item:
                total = milliseconds(item["exec_time"], "s")
        elif case := CASE.match(line):
            rows.append(timing(kind, case[1], milliseconds(case[2], case[3]), binary=binary))
            has_cases = True
        elif result := SUMMARY.match(line):
            total = milliseconds(*result.groups())
        if total is not None:
            if not has_cases:
                name = binary or f"binary-{index + 1}"
                rows.append(timing(kind, name, total, "binary", name))
            index += 1
            has_cases = False
    if not rows:
        raise ValueError("no timing data found")
    return rows


def slow_tail(rows):
    slow = [row for row in rows if row["duration_ms"] > LIMITS[row["kind"]]]
    return sorted(slow, key=lambda row: (-row["duration_ms"], row["kind"], row["name"]))


ALTERNATIVE_SOURCES = {
    "mmu.rs": ("exec/mmu.rs", "platform/mmu.rs"),
    "atomic.rs": ("exec/atomic.rs",),
    "jit/fast_traps.rs": ("jit/lower/fast_traps.rs", "jit/emit/fast_traps.rs", "jit/tlb/fast_traps.rs"),
    "jit/lower_mem.rs": ("jit/lower/mem.rs", "jit/lower/lower_mem.rs"),
    "jit/asid_banks.rs": ("jit/tlb/asid_banks.rs", "jit/lower/asid_banks.rs"),
}


@dataclass(frozen=True)
class Mutation:
    name: str
    source: str
    before: str
    after: str
    test: str

    def path(self, root):
        base = root / "crates/vmm-arm64-exec/src"
        base_resolved = base.resolve()
        source_rel = Path(self.source)
        if source_rel.is_absolute():
            raise ValueError(f"invalid source {self.source}")
        primary = base / source_rel
        if not primary.resolve().is_relative_to(base_resolved):
            raise ValueError(f"invalid source {self.source}")
        if primary.is_file():
            return primary
        for alt in ALTERNATIVE_SOURCES.get(self.source, ()):
            candidate = base / Path(alt)
            if candidate.resolve().is_relative_to(base_resolved) and candidate.is_file():
                return candidate
        if base.is_dir():
            matches = [
                p for p in sorted(base.rglob(source_rel.name))
                if p.is_file() and p.resolve().is_relative_to(base_resolved)
            ]
            if len(matches) == 1:
                return matches[0]
        return primary

    def command(self):
        target = self.test.partition("::")[0]
        selector = ["--lib"] if target == "jit" else ["--test", "arm64_" + target]
        return ["cargo", "test", "--locked", "-p", "vmm-arm64-exec", *selector,
                "--", "--exact", self.test]


BANK_TEST = ("jit_memory::invalidation::persistent_banks_survive_svc_eret_pan_ttbr0_while_enforcing_"
             "isolation_and_tlbi")
CATALOG = (
    Mutation("write_as_read", "mmu.rs",
             "AccessKind::Write => mapping.write,", "AccessKind::Write => mapping.read,",
             "isa::mmu::cached_read_permission_does_not_grant_write_and_fault_suppresses_writeback"),
    Mutation("miss_crossing_store", "atomic.rs",
             "self.size != 0 && self.pa - pa < size", "self.size != 0 && self.pa == pa",
             "jit_core::parity::independent_monitor_lines_do_not_serialize_and_crossing_range_invalidates"),
    Mutation("svc_syndrome", "jit/fast_traps.rs",
             "0x5600_0000 | u64::from(imm),", "0x5400_0000 | u64::from(imm),",
             "jit::fast_traps::tests::svc_mrs_esr_pauth_sp_el0_eret_loop_zero_slow_steps"),
    Mutation("post_index_writeback", "jit/lower_mem.rs",
             "Index::Post => self.lea(R11, Ax, off as i32),",
             "Index::Post => self.lea(R11, Ax, 0),",
             "jit_memory::access::base_clobber_writeback_and_overlapping_signed_loads"),
    Mutation("merge_pan_banks", "jit/asid_banks.rs",
             "(_, true) => BANK_EL1_PAN1,", "(_, true) => BANK_EL1_PAN0,", BANK_TEST),
)


def verify_catalog(root, catalog=CATALOG):
    if not catalog:
        raise ValueError("empty mutation catalog")
    seen = set()
    for item in catalog:
        if (item.name in seen or not item.before or item.before == item.after
                or re.search(r"[\r\n]", item.before + item.after)):
            raise ValueError(f"invalid mutation {item.name}")
        seen.add(item.name)
        lines = item.path(root).read_text(encoding="utf-8").splitlines()
        matches = sum(line.strip() == item.before for line in lines)
        if matches != 1:
            raise ValueError(f"{item.name} in {item.source}: expected one line, found {matches}")


def copy_workspace(root, dest):
    # Only build inputs, no Git metadata, target directories, or hard links.
    files = [root / name for name in ("Cargo.toml", "Cargo.lock", ".cargo/config.toml")]
    files.extend(root.glob("crates/*/Cargo.toml"))
    for folder in ("crates", "src", "tests"):
        files.extend((root / folder).rglob("*.rs"))
    for source in files:
        if not source.resolve().is_relative_to(root):
            raise ValueError(f"external build input {source}")
        path = dest / source.relative_to(root)
        path.parent.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(source, path)


def run_case(root, item, timeout):
    env = locked_cargo_env()
    env["CARGO_TARGET_DIR"] = str(root / ".debug/target")
    run = job_monitor.run_tree(item.command(), root, env=env, timeout=timeout)
    outcome = re.findall(rf"^test {re.escape(item.test)} \.\.\. (ok|FAILED)\r?$", run.stdout, re.M)
    if not run.timed_out and run.returncode == 0 and outcome == ["ok"]:
        return "passed"
    if not run.timed_out and run.returncode == 101 and outcome == ["FAILED"]:
        return "failed"
    detail = (run.stdout + run.stderr)[-1200:]
    raise ValueError(f"{item.name}: inconclusive test, exit {run.returncode}\n{detail}")


def audit(root, timeout, catalog=CATALOG):
    verify_catalog(root, catalog)
    scratch = root / ".debug"
    scratch.mkdir(exist_ok=True)
    results = []
    with tempfile.TemporaryDirectory(dir=scratch, prefix="mut-") as temp:
        copy = Path(temp)
        copy_workspace(root, copy)
        verify_catalog(copy, catalog)
        controls = set()
        for item in catalog:
            if item.test not in controls and run_case(copy, item, timeout) != "passed":
                raise ValueError(f"{item.name}: baseline test failed")
            controls.add(item.test)
        for item in catalog:
            path = item.path(copy)
            original = path.read_bytes()
            lines = original.splitlines(keepends=True)
            mutated = b"".join(
                line.replace(item.before.encode(), item.after.encode())
                if line.strip() == item.before.encode() else line for line in lines
            )
            try:
                path.write_bytes(mutated)
                state = run_case(copy, item, timeout)
            finally:
                path.write_bytes(original)
            results.append(dict(name=item.name, test=item.test, killed=state == "failed"))
    killed = sum(row["killed"] for row in results)
    return dict(killed=killed, total=len(results), kill_rate=killed / len(results), results=results)


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    tail = commands.add_parser("slow-tail")
    tail.add_argument("file", nargs="?", type=Path, help="timing log (default stdin)")
    tail.add_argument("--kind", choices=LIMITS, default="unit", help="kind when Cargo headers are absent")
    tail.add_argument("--format", choices=("json", "text"), default="json")
    catalog = commands.add_parser("mutation-catalog")
    catalog.add_argument("--verify", "--dry-run", action="store_true")
    runner = commands.add_parser("mutation-audit")
    mode = runner.add_mutually_exclusive_group(required=True)
    mode.add_argument("--dry-run", action="store_true")
    mode.add_argument("--apply-temp", action="store_true")
    runner.add_argument("--timeout", type=int, default=300, help="seconds per Cargo command")
    args = parser.parse_args(argv)
    try:
        if args.command == "slow-tail":
            content = args.file.read_text(encoding="utf-8-sig") if args.file else sys.stdin.read()
            report = slow_tail(parse_timings(content, args.kind))
            if args.format == "text":
                for row in report:
                    print(f"{row['duration_ms']:.3f} ms {row['kind']} {row['scope']} {row['name']}")
                return 0
        elif args.command == "mutation-audit" and args.apply_temp:
            if args.timeout <= 0:
                raise ValueError("timeout must be positive")
            report = audit(ROOT, args.timeout)
        else:
            verified = args.command == "mutation-audit" or args.verify
            if verified:
                verify_catalog(ROOT)
            report = dict(verified=verified, mutations=[asdict(item) for item in CATALOG])
        print(json.dumps(report, indent=2))
        return 0
    except (ValueError, OSError) as error:
        print(f"audit failed: {error}", file=sys.stderr)
        return 2


if __name__ == "__main__":
    sys.exit(main())
