#!/usr/bin/env python3
"""Enforce workspace dependency layering and architecture isolation inside the CLI."""
import argparse
import json
import re
import sys
from pathlib import Path

sys.dont_write_bytecode = True
HERE = Path(__file__).resolve().parent
if str(HERE) not in sys.path:
    sys.path.insert(0, str(HERE))

from workspace import ROOT, locked_cargo_env, run_cmd

ALLOWLIST = {
    "vmm-contracts": [],
    "vmm-core": ["vmm-contracts"],
    "vmm-hv": ["vmm-contracts"],
    "vmm-hv-whp": ["vmm-contracts", "vmm-hv"],
    "vmm-hv-kvm": ["vmm-contracts", "vmm-hv"],
    "vmm-host": ["vmm-contracts", "vmm-core"],
    "vmm-storage": ["vmm-contracts", "vmm-host"],
    "vmm-devices": ["vmm-contracts", "vmm-core", "vmm-hv", "vmm-storage"],
    "vmm-reims-gpu": ["vmm-contracts", "vmm-core", "vmm-hv"],
    "vmm-gpu-native": ["vmm-contracts", "vmm-core", "vmm-host", "vmm-devices", "vmm-reims-gpu"],
    "vmm-runtime": ["vmm-contracts", "vmm-core", "vmm-host", "vmm-devices"],
    "vmm-machine-x86": [
        "vmm-contracts", "vmm-core", "vmm-hv", "vmm-hv-whp", "vmm-hv-kvm",
        "vmm-host", "vmm-storage", "vmm-devices", "vmm-reims-gpu", "vmm-gpu-native", "vmm-runtime",
    ],
    "vmm-arm64-exec": [
        "vmm-contracts", "vmm-core", "vmm-hv", "vmm-host",
        "vmm-storage", "vmm-devices", "vmm-reims-gpu", "vmm-gpu-native", "vmm-runtime",
    ],
    "vmm-oracle": [
        "vmm-contracts", "vmm-core", "vmm-hv", "vmm-hv-whp", "vmm-hv-kvm",
        "vmm-host", "vmm-storage", "vmm-devices", "vmm-reims-gpu", "vmm-gpu-native", "vmm-runtime",
        "vmm-machine-x86", "vmm-arm64-exec",
    ],
    "fyrun": [
        "vmm-contracts", "vmm-core", "vmm-hv", "vmm-hv-whp", "vmm-hv-kvm",
        "vmm-host", "vmm-storage", "vmm-devices", "vmm-reims-gpu", "vmm-gpu-native", "vmm-runtime",
        "vmm-machine-x86", "vmm-arm64-exec", "vmm-oracle",
    ],
}

OS_AGNOSTIC_CRATES = {
    "vmm-contracts",
    "vmm-core",
    "vmm-hv",
    "vmm-devices",
    "vmm-reims-gpu",
    "vmm-runtime",
    "vmm-machine-x86",
    "vmm-arm64-exec",
    "fyrun",
}
FORBIDDEN_PLATFORM_DEPS = {"windows-sys", "windows", "kvm", "kvm-ioctls", "kvm-bindings"}

# The CLI links both machines. Cargo metadata cannot enforce boundaries inside that crate.
CLI_TOKENS = re.compile(
    r"//[^\n]*|/\*.*?\*/|'(?:\\.|[^'\\])'"
    r'|r(?P<hashes>#*)".*?"(?P=hashes)|"(?:\\.|[^"\\])*"'
    r'|(?P<crate>\b(?:vmm_machine_x86|vmm_arm64_exec)\b)',
    re.DOTALL,
)


def cli_arch_violations(root):
    problems = []
    src = root / "crates/fyrun/src"
    if not src.is_dir():
        return problems
    for path in sorted(src.rglob("*.rs")):
        dirs = path.relative_to(src).parts[:-1]
        if "arm64" in dirs:
            forbidden = "vmm_machine_x86"
        elif "x86" in dirs:
            forbidden = "vmm_arm64_exec"
        elif path.name.startswith("arm64"):
            forbidden = "vmm_machine_x86"
        elif path.name.startswith(("q35", "boot", "x86")):
            forbidden = "vmm_arm64_exec"
        else:
            continue
        source = path.read_text(encoding="utf-8-sig")
        for token in CLI_TOKENS.finditer(source):
            if token["crate"] == forbidden:
                line = source.count("\n", 0, token.start()) + 1
                name = path.relative_to(root).as_posix()
                problems.append(f"{name}:{line}: forbidden cross-architecture reference to {forbidden}")
                break
    return problems


def violations_from_metadata(metadata):
    packages = {pkg["id"]: pkg for pkg in metadata.get("packages", [])}
    members = {
        packages[pid]["name"]
        for pid in metadata.get("workspace_members", [])
        if pid in packages
    }
    by_name = {pkg["name"]: pkg for pkg in packages.values() if pkg["name"] in members}
    problems = []
    for name in sorted(members):
        if name not in ALLOWLIST:
            problems.append(f"unregistered workspace crate: {name}")
            continue
        allowed = set(ALLOWLIST[name])
        for dep in by_name[name].get("dependencies", []):
            dep_name = dep.get("name", "")
            norm = dep_name.replace("_", "-")
            if name in OS_AGNOSTIC_CRATES and norm in FORBIDDEN_PLATFORM_DEPS:
                problems.append(f"{name}: forbidden OS-specific dependency {dep_name}")
            if (dep_name in members or dep_name in ALLOWLIST) and dep_name not in allowed:
                problems.append(f"{name}: forbidden workspace dependency on {dep_name}")
    return problems


def collect_violations(root=ROOT, timeout=60):
    problems = cli_arch_violations(root)
    cmd = ["cargo", "metadata", "--locked", "--no-deps", "--format-version", "1"]
    code, out, err = run_cmd(cmd, root, env=locked_cargo_env(), timeout=timeout)
    if code:
        detail = (err.strip() or out.strip())[-400:]
        return problems + [f"cargo metadata exited {code}: {detail}"]
    return problems + violations_from_metadata(json.loads(out))


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--repo-root", type=Path, default=ROOT)
    args = parser.parse_args(argv)
    problems = collect_violations(args.repo_root.resolve())
    for item in problems:
        print(f"FAIL {item}")
    if problems:
        return 1
    print(f"OK dependency layering ({len(ALLOWLIST)} registered crates)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
