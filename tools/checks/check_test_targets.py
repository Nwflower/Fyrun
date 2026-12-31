"""Keep Cargo's integration test binaries within each package's budget."""
from collections import Counter
from pathlib import PurePosixPath
import tomllib

from workspace import git_paths, run_cmd

# Consolidated domain harnesses across all 15 crates (total 54 integration test binaries).
LIMITS = {
    ".": 0,
    "crates/fyrun": 4,
    "crates/vmm-arm64-exec": 8,
    "crates/vmm-contracts": 0,
    "crates/vmm-core": 5,
    "crates/vmm-devices": 6,
    "crates/vmm-gpu-native": 0,
    "crates/vmm-host": 6,
    "crates/vmm-hv": 2,
    "crates/vmm-hv-kvm": 5,
    "crates/vmm-hv-whp": 4,
    "crates/vmm-machine-x86": 6,
    "crates/vmm-oracle": 3,
    "crates/vmm-reims-gpu": 3,
    "crates/vmm-runtime": 0,
    "crates/vmm-storage": 2,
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


def counts(names):
    totals = Counter()
    for name in names:
        package = target_package(name)
        if package is not None:
            totals[package] += 1
    return totals


def parse_package_name(raw):
    try:
        return tomllib.loads(raw).get("package", {}).get("name")
    except tomllib.TOMLDecodeError:
        return None


def manifest_maps_in_rev(root, rev, files):
    """Return (name->dir, dir->name) maps for Cargo manifests in a Git revision."""
    by_name, by_dir = {}, {}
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
            by_name[pkg_name] = owner
            by_dir[owner] = pkg_name
    return by_name, by_dir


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


def check_view(label, view_counts, view_manifests, baselines, total_cap):
    for package, count in sorted(view_counts.items()):
        caps = [LIMITS.get(package, 0)]
        pkg_name = view_manifests.get(package)
        for tree, rev_by_name, rev_by_dir in baselines:
            if pkg_name:
                caps.append(tree[rev_by_name[pkg_name]] if pkg_name in rev_by_name else 0)
            elif package in tree and package not in rev_by_dir:
                caps.append(tree[package])
            else:
                caps.append(0)
        limit = min(caps)
        if count > limit:
            prefix = "" if label == "workspace" else f"{label} "
            yield f"{prefix}{package}: {count} top-level tests/*.rs targets exceed ratchet {limit}"
    total = sum(view_counts.values())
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
        revisions.add(base)
    baselines = []
    for rev in revisions:
        names = git_paths(ws.root, "ls-tree", "-rz", "--name-only", rev)
        by_name, by_dir = manifest_maps_in_rev(ws.root, rev, names)
        baselines.append((counts(names), by_name, by_dir))
    current = counts(name for name in ws.files if (ws.root / name).is_file())
    tracked = counts(ws.tracked)
    total_cap = min(sum(LIMITS.values()), *(sum(tree.values()) for tree, _, _ in baselines))
    yield from check_view("workspace", current, manifest_names_on_disk(ws), baselines, total_cap)
    yield from check_view("staged workspace", tracked, manifest_names_in_index(ws), baselines, total_cap)
