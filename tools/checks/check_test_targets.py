"""Keep Cargo's integration test binaries within each package's budget."""
from collections import Counter
from pathlib import Path, PurePosixPath
import tomllib

from workspace import git_paths, run_cmd

# A move may transfer an existing test binary exactly once, never create quota.
# Remove the old package names once no supported baseline still uses them.
RENAMES = {
    "vmm-contracts": "fyrun-types",
    "vmm-core": "fyrun-core",
    "vmm-host": "fyrun-host",
    "vmm-storage": "fyrun-storage",
    "vmm-devices": "fyrun-devices",
    "vmm-hv": "fyrun-hypervisor",
    "vmm-hv-kvm": "fyrun-hypervisor-kvm",
    "vmm-hv-whp": "fyrun-hypervisor-whp",
    "vmm-reims-gpu": "fyrun-gpu-reims",
    "vmm-gpu-native": "fyrun-gpu-native",
    "vmm-machine-x86": "fyrun-machine-x86",
    "vmm-arm64-exec": "fyrun-arm64",
    "vmm-oracle": "fyrun-testkit",
}
TRANSFERS = {
    ("fyrun-core", "control_session"): "fyrun-control",
    ("fyrun-core", "control_native_mode"): "fyrun-control",
    ("fyrun-arm64", "arm64_jit_core"): "fyrun-jit",
    ("fyrun-arm64", "arm64_jit_memory"): "fyrun-jit",
    ("fyrun-arm64", "arm64_devices"): "fyrun-machine-arm64",
    ("fyrun-arm64", "arm64_platform"): "fyrun-machine-arm64",
    ("fyrun-arm64", "arm64_smp"): "fyrun-machine-arm64",
    ("fyrun-arm64", "arm64_linux"): "fyrun-machine-arm64",
    ("fyrun-arm64", "arm64_macos"): "fyrun-machine-arm64",
}
LIMITS = {
    ".": 0,
    "crates/fyrun": 4,
    "crates/fyrun-arm64": 1,
    "crates/fyrun-machine-arm64": 5,
    "crates/fyrun-rootstock": 0,
    "crates/fyrun-jit": 2,
    "crates/fyrun-types": 0,
    "crates/fyrun-core": 3,
    "crates/fyrun-memory": 0,
    "crates/fyrun-control": 2,
    "crates/fyrun-devices": 6,
    "crates/fyrun-gpu-native": 0,
    "crates/fyrun-host": 6,
    "crates/fyrun-hypervisor": 2,
    "crates/fyrun-hypervisor-kvm": 5,
    "crates/fyrun-hypervisor-whp": 4,
    "crates/fyrun-machine-x86": 6,
    "crates/fyrun-testkit": 3,
    "crates/fyrun-gpu-reims": 3,
    "crates/fyrun-storage": 2,
}


def target_package(name):
    """Return the owning package for any Cargo integration test target (<pkg>/tests/*.rs or */main.rs)."""
    path = PurePosixPath(name)
    if path.suffix != ".rs":
        return None
    if path.parent.name == "tests":
        return str(path.parent.parent)
    if path.name == "main.rs" and path.parent.parent.name == "tests":
        return str(path.parent.parent.parent)
    return None


def targets(names, manifests):
    """Count (owning directory, package name, binary name) in one Git view."""
    result = Counter()
    for name in names:
        directory = target_package(name)
        if directory is not None:
            path = PurePosixPath(name)
            binary = path.stem if path.parent.name == "tests" else path.parent.name
            result[directory, manifests.get(directory), binary] += 1
    return result


def canonical(name):
    return RENAMES.get(name, name)


def cargo_target_violations(members):
    """The path-based Git ratchet must cover exactly the binaries Cargo sees."""
    for package, data in members.items():
        tests = Path(data["manifest_path"]).parent / "tests"
        expected = {
            (path.stem, path.resolve()) for path in tests.glob("*.rs") if path.is_file()
        } | {
            (path.parent.name, path.resolve()) for path in tests.glob("*/main.rs") if path.is_file()
        }
        actual = {
            (target["name"], Path(target["src_path"]).resolve())
            for target in data["targets"] if "test" in target["kind"]
        }
        for name, path in sorted(expected - actual):
            yield f"{package}: missing Cargo test target {name} ({path})"
        for name, path in sorted(actual - expected):
            yield f"{package}: unaccounted Cargo test target {name} ({path})"


def path_budget(directory, package, members):
    if directory == f"crates/{package}":
        directory = f"crates/{canonical(package)}"
    budget = LIMITS.get(directory, 0)
    # Before a split, the donor still owns those specific binaries.
    budget += sum(
        directory == f"crates/{source}" and dest not in members
        for (source, _), dest in TRANSFERS.items()
    )
    return budget


def parse_package_name(raw):
    try:
        return tomllib.loads(raw).get("package", {}).get("name")
    except tomllib.TOMLDecodeError:
        return None


def manifest_maps_in_rev(root, rev, files):
    """Look up package ownership at the baseline, independent of the worktree."""
    by_dir = {}
    for name in files:
        path = PurePosixPath(name)
        if path.name != "Cargo.toml":
            continue
        code, out, _ = run_cmd(["git", "show", f"{rev}:{name}"], root)
        if code:
            continue
        pkg_name = parse_package_name(out)
        if pkg_name:
            owner = str(path.parent)
            by_dir[owner] = pkg_name
    return by_dir


def manifest_names_on_disk(ws):
    """Map directory -> package_name from working-tree Cargo.toml files only."""
    by_dir = {}
    for name in sorted(set(ws.files)):
        path = PurePosixPath(name)
        if path.name != "Cargo.toml":
            continue
        disk = ws.root / name
        if disk.is_file():
            pkg_name = parse_package_name(disk.read_text(encoding="utf-8", errors="replace"))
            if pkg_name:
                by_dir[str(path.parent)] = pkg_name
    return by_dir


def manifest_names_in_index(ws):
    """Map directory -> package_name from staged Git index Cargo.toml blobs only."""
    by_dir = {}
    for name in sorted(set(ws.tracked)):
        path = PurePosixPath(name)
        if path.name != "Cargo.toml":
            continue
        code, out, _ = run_cmd(["git", "show", f":{name}"], ws.root)
        if code == 0:
            pkg_name = parse_package_name(out)
            if pkg_name:
                by_dir[str(path.parent)] = pkg_name
    return by_dir


def check_view(label, files, manifests, baselines, total_cap):
    view = targets(files, manifests)
    members = set(manifests.values())
    budgets = []
    prefix = "" if label == "workspace" else f"{label} "
    # Each historical binary contributes one slot to exactly one owner.
    for baseline in baselines:
        slots = Counter()
        for (directory, origin, binary), number in baseline.items():
            source = canonical(origin)
            dest = TRANSFERS.get((source, binary))
            owner = dest if dest in members else source
            slots[owner or directory] += number
            if origin in RENAMES or dest is not None:
                expected = origin if origin in members and owner == source else owner
                key = (f"crates/{expected}", expected, binary)
                if view[key] != 1 or (expected != origin and (directory, origin, binary) in view):
                    yield f"{label}: expected unique transfer of {origin}/{binary} to {expected}"
        budgets.append(slots)

    counts = Counter()
    for (directory, package, binary), count in view.items():
        counts[directory] += count
        if count != 1:
            yield f"{label}: duplicate target {directory}/{binary}"
        if package in RENAMES and canonical(package) in members:
            yield f"{label}: duplicate package after migration: {package}"
    for directory, count in sorted(counts.items()):
        package = manifests.get(directory)
        caps = [path_budget(directory, package, members)]
        caps.extend(slots[canonical(package) or directory] for slots in budgets)
        if count > min(caps):
            yield f"{prefix}{directory}: {count} top-level tests/*.rs targets exceed ratchet {min(caps)}"
    total = sum(counts.values())
    if total > total_cap:
        yield f"{label}: {total} integration test targets exceed total ratchet {total_cap}"


def check(ws, base="HEAD"):
    if not base or base.startswith("-"):
        raise ValueError("invalid test target baseline")
    # The previous commit catches a rebound in an already-committed checkout.
    # Worker reviews additionally compare with the frozen dispatch point.
    code, out, err = run_cmd(["git", "rev-list", "--first-parent", "-2", "HEAD"], ws.root)
    if code or not out.strip():
        raise ValueError(f"cannot resolve test target history: {err.strip()}")
    revisions = set(out.splitlines())
    if base != "HEAD":
        code, out, _ = run_cmd(["git", "rev-parse", "--verify", f"{base}^{{commit}}"], ws.root)
        if code:
            raise ValueError(f"invalid test target baseline: {base}")
        revisions.add(out.strip())
    baselines = []
    for rev in revisions:
        names = git_paths(ws.root, "ls-tree", "-rz", "--name-only", rev)
        baselines.append(targets(names, manifest_maps_in_rev(ws.root, rev, names)))
    current = [name for name in ws.files if (ws.root / name).is_file()]
    total_cap = min(sum(LIMITS.values()), *(sum(tree.values()) for tree in baselines))
    yield from check_view("workspace", current, manifest_names_on_disk(ws), baselines, total_cap)
    yield from check_view("staged workspace", ws.tracked, manifest_names_in_index(ws), baselines, total_cap)
