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

from check_test_targets import cargo_target_violations
from workspace import ROOT, locked_cargo_env, member_manifests, run_cmd

# Direct production edges only. Test and build dependencies cannot grant
# permission to link a module into a released binary.
BACKENDS = {"fyrun-hypervisor-whp", "fyrun-hypervisor-kvm"}
MACHINES = {"fyrun-machine-x86", "fyrun-machine-arm64"}
CPU = {"fyrun-arm64", "fyrun-jit"}
FIXTURE_CONSUMERS = CPU | {"fyrun-machine-arm64"}
BOARDS = {
    "fyrun-types", "fyrun-core", "fyrun-memory", "fyrun-control", "fyrun-hypervisor",
    "fyrun-host", "fyrun-storage", "fyrun-devices", "fyrun-gpu-reims", "fyrun-gpu-native",
}
ALLOWLIST = {
    "fyrun-types": set(),
    "fyrun-core": {"fyrun-types"},
    "fyrun-memory": {"fyrun-types"},
    "fyrun-control": {"fyrun-types", "fyrun-host"},
    "fyrun-hypervisor": {"fyrun-types"},
    "fyrun-hypervisor-whp": {"fyrun-types", "fyrun-hypervisor"},
    "fyrun-hypervisor-kvm": {"fyrun-types", "fyrun-hypervisor"},
    "fyrun-host": {"fyrun-types", "fyrun-core"},
    "fyrun-storage": {"fyrun-types", "fyrun-host"},
    "fyrun-devices": {"fyrun-types"},
    "fyrun-gpu-reims": {"fyrun-types", "fyrun-core", "fyrun-memory", "fyrun-hypervisor"},
    "fyrun-gpu-native": {"fyrun-types", "fyrun-memory", "fyrun-host", "fyrun-devices", "fyrun-gpu-reims"},
    "fyrun-machine-x86": BOARDS | BACKENDS,
    "fyrun-arm64": {"fyrun-types", "fyrun-memory"},
    "fyrun-jit": {"fyrun-types", "fyrun-host", "fyrun-arm64"},
    "fyrun-machine-arm64": BOARDS | CPU | {"fyrun-hypervisor-whp"},
    "fyrun-rootstock": {"fyrun-machine-arm64", "fyrun-memory", "fyrun-types"},
    "fyrun-testkit": (BOARDS - {"fyrun-gpu-native", "fyrun-gpu-reims"}) | MACHINES | CPU | BACKENDS,
    "fyrun": {
        "fyrun-types", "fyrun-control", "fyrun-host", "fyrun-storage", "fyrun-devices",
        "fyrun-rootstock",
    } | BACKENDS | MACHINES,
}
DEV_ALLOWLIST = {
    "fyrun": {"fyrun-testkit", "fyrun-core"},
    "fyrun-devices": {"fyrun-memory", "fyrun-storage"},
    "fyrun-core": {"fyrun-memory", "fyrun-control"},
    "fyrun-arm64": {"fyrun-jit", "fyrun-machine-arm64", "fyrun-hypervisor", "fyrun-testkit"},
    "fyrun-jit": {"fyrun-memory", "fyrun-machine-arm64", "fyrun-hypervisor", "fyrun-testkit"},
    "fyrun-machine-arm64": {"fyrun-testkit"},
    "fyrun-machine-x86": {"fyrun-testkit"},
}
FORBIDDEN_PATHS = {
    "fyrun": {"fyrun-testkit"},
    "fyrun-arm64": MACHINES,
    "fyrun-jit": MACHINES,
    "fyrun-machine-x86": {"fyrun-machine-arm64"},
    "fyrun-machine-arm64": {"fyrun-machine-x86"},
    "fyrun-devices": {"fyrun-host"},
    "fyrun-host": {"fyrun-devices"},
}
OS_AGNOSTIC_CRATES = (
    set(ALLOWLIST) - BACKENDS - {"fyrun-host", "fyrun-storage", "fyrun-gpu-native", "fyrun-testkit",
                                 "fyrun-rootstock"}
)
FORBIDDEN_PLATFORM_DEPS = {"windows-sys", "windows", "kvm", "kvm-ioctls", "kvm-bindings"}
ROOTSTOCK_TARGET = 'cfg(all(windows, target_arch = "x86_64"))'

# The CLI links both machines. Cargo metadata cannot enforce boundaries inside that crate.
CLI_TOKENS = re.compile(
    r"//[^\n]*|/\*.*?\*/|'(?:\\.|[^'\\])'"
    r'|r(?P<hashes>#*)".*?"(?P=hashes)|"(?:\\.|[^"\\])*"'
    r'|(?P<crate>\b[A-Za-z_]\w*\b)',
    re.DOTALL,
)


def cli_arch_violations(root, dependencies=()):
    problems = []
    tracked = MACHINES | CPU | {"fyrun-rootstock"}
    aliases = {name.replace("-", "_"): name for name in tracked}
    for dep in dependencies:
        if dep.get("rename") and dep["name"] in tracked:
            aliases[dep["rename"].replace("-", "_")] = dep["name"]
    src = root / "crates/fyrun/src"
    if not src.is_dir():
        return problems
    for path in sorted(src.rglob("*.rs")):
        dirs = path.relative_to(src).parts[:-1]
        if "shared" in dirs:
            forbidden = tracked
        elif "arm64" in dirs:
            forbidden = {"fyrun-machine-x86"}
        elif "x86" in dirs:
            forbidden = {"fyrun-machine-arm64", "fyrun-rootstock"} | CPU
        elif path.name.startswith("arm64"):
            forbidden = {"fyrun-machine-x86"}
        elif path.name.startswith(("q35", "boot", "x86")):
            forbidden = {"fyrun-machine-arm64", "fyrun-rootstock"} | CPU
        else:
            continue
        source = path.read_text(encoding="utf-8-sig")
        for token in CLI_TOKENS.finditer(source):
            if aliases.get(token["crate"]) in forbidden:
                line = source.count("\n", 0, token.start()) + 1
                name = path.relative_to(root).as_posix()
                problems.append(f"{name}:{line}: forbidden cross-architecture reference to {token[0]}")
                break
    return problems


def member_packages(metadata):
    members = set(metadata.get("workspace_members", []))
    return {pkg["name"]: pkg for pkg in metadata.get("packages", []) if pkg["id"] in members}


def forbidden_paths(graph):
    """Evaluate each host configuration conservatively, including optional edges."""
    for root, forbidden in FORBIDDEN_PATHS.items():
        seen = set()
        pending = [(root,)]
        while pending:
            path = pending.pop()
            node = path[-1]
            if node in seen:
                continue
            seen.add(node)
            if node in forbidden:
                yield "forbidden production path: " + " -> ".join(path)
            for child in sorted(graph.get(node, ())):
                pending.append((*path, child))


def default_features(features):
    enabled = set()
    pending = ["default"]
    while pending:
        flag = pending.pop()
        if flag not in enabled:
            enabled.add(flag)
            pending.extend(features.get(flag, ()))
    return enabled


def violations_from_metadata(metadata):
    members = member_packages(metadata)
    graph = {name: set() for name in members}
    problems = []
    if "fyrun-testkit" in members:
        features = members["fyrun-testkit"].get("features", {})
        if "arm64-fixtures" not in features:
            problems.append("fyrun-testkit: missing arm64-fixtures feature")
        if any("arm64-fixtures" in enabled for enabled in features.values()):
            problems.append("fyrun-testkit: arm64-fixtures must be explicitly opted into")
    for name in sorted(members):
        if name not in ALLOWLIST:
            problems.append(f"unregistered workspace crate: {name}")
            continue
        for dep in members[name].get("dependencies", ()):
            # Cargo reports the original package in name, even for renamed imports.
            target = dep["name"]
            kind = dep.get("kind") or "normal"
            if name in OS_AGNOSTIC_CRATES and target.replace("_", "-") in FORBIDDEN_PLATFORM_DEPS:
                problems.append(f"{name}: forbidden OS-specific dependency {target}")
            if name == "fyrun-rootstock" and target not in members and target not in ALLOWLIST:
                if target != "windows-sys" or kind != "normal" or dep.get("target") != ROOTSTOCK_TARGET:
                    problems.append(
                        f"fyrun-rootstock: external dependency {target} must be Windows x64 windows-sys only"
                    )
            if target not in members and target not in ALLOWLIST:
                continue
            if kind == "normal":
                graph[name].add(target)
                allowed = ALLOWLIST[name]
                if name == "fyrun-control" and target == "fyrun-host":
                    features = members[name].get("features", {})
                    key = "dep:" + (dep.get("rename") or target)
                    owners = {flag for flag, values in features.items() if key in values}
                    if not dep.get("optional") or owners != {"server"} or "server" in default_features(features):
                        problems.append("fyrun-control: host transport requires opt-in via server")
                if name == "fyrun" and target == "fyrun-rootstock":
                    features = members[name].get("features", {})
                    key = "dep:" + (dep.get("rename") or target)
                    owners = {flag for flag, values in features.items() if key in values}
                    if (
                        not dep.get("optional")
                        or dep.get("target") != ROOTSTOCK_TARGET
                        or owners != {"rootstock"}
                    ):
                        problems.append(
                            "fyrun: fyrun-rootstock must be an optional Windows x64 dep via rootstock feature"
                        )
            elif kind == "dev":
                allowed = DEV_ALLOWLIST.get(name, set())
                if target == "fyrun-testkit":
                    fixtures = "arm64-fixtures" in dep.get("features", [])
                    if fixtures != (name in FIXTURE_CONSUMERS):
                        problems.append(f"{name}: unexpected arm64-fixtures feature selection")
            else:
                allowed = set()
            if target not in allowed:
                problems.append(f"{name}: forbidden {kind} workspace dependency on {target}")
    problems.extend(forbidden_paths(graph))
    return problems


def collect_violations(root=ROOT, timeout=60):
    cmd = ["cargo", "metadata", "--locked", "--no-deps", "--format-version", "1"]
    code, out, err = run_cmd(cmd, root, env=locked_cargo_env(), timeout=timeout)
    if code:
        detail = (err.strip() or out.strip())[-400:]
        return [f"cargo metadata exited {code}: {detail}"]
    metadata = json.loads(out)
    members = member_packages(metadata)
    problems = cli_arch_violations(root, members.get("fyrun", {}).get("dependencies", ()))
    problems.extend(cargo_target_violations(members))
    if (root / "Cargo.toml").is_file():
        declared = member_manifests(root)
        for name in sorted(declared.keys() ^ members.keys()):
            problems.append(f"Cargo and workspace.members disagree on {name}")
        for name in sorted(declared.keys() & members.keys()):
            if Path(members[name]["manifest_path"]).resolve() != declared[name].resolve():
                problems.append(f"unexpected Cargo manifest path for {name}")
    return problems + violations_from_metadata(metadata)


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
