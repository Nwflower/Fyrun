"""Enforce root and second-level workspace directory/file whitelist."""
from pathlib import PurePosixPath

from check_dependencies import ALLOWLIST
from workspace import git_paths, member_manifests

ROOT_FILES = {
    "CONTRIBUTING.md",
    "Cargo.lock",
    "Cargo.toml",
    "LICENSE",
    "README.md",
    "README.zh-CN.md",
    "THIRD_PARTY_NOTICES.md",
    "rustfmt.toml",
    ".editorconfig",
    ".gitattributes",
    ".gitignore",
}
DIRECTORIES = {
    "crates": set(ALLOWLIST),
    "docs": {"assets", "guides", "reference"},
    ".github": {"workflows"},
    "tools": {"checks", "bench", "release"},
    ".cargo": set(),
}
FILES = {
    "docs": {
        "ARCHITECTURE.md",
    },
    ".cargo": {"config.toml"},
}
IGNORED_ROOT = {".git", ".debug", "LOCAL.md"}


def check(ws):
    entries = {
        ("", p.name, p.is_dir())
        for p in ws.root.iterdir()
        if p.name not in IGNORED_ROOT
    }
    for parent in DIRECTORIES:
        folder = ws.root / parent
        if folder.is_dir() and not folder.is_symlink():
            for child in folder.iterdir():
                entries.add((parent, child.name, child.is_dir()))
    # A deleted legacy directory can still exist in HEAD and the index until
    # the move is staged. Keep checking any staged additions hidden on disk.
    staged = git_paths(ws.root, "diff", "--cached", "--name-only", "-z", "--no-renames")
    for name in ws.files:
        if name not in staged and not (ws.root / name).exists():
            continue
        parts = PurePosixPath(name).parts
        if parts[0] in IGNORED_ROOT:
            continue
        entries.add(("", parts[0], len(parts) > 1))
        if len(parts) > 1 and parts[0] in DIRECTORIES:
            entries.add((parts[0], parts[1], len(parts) > 2))
    if (ws.root / "Cargo.toml").is_file():
        members = member_manifests(ws.root)
        for package in sorted({n for parent, n, is_dir in entries if parent == "crates" and is_dir} - members.keys()):
            yield f"undeclared workspace directory: crates/{package}"
        for manifest in sorted((ws.root / "crates").rglob("Cargo.toml")):
            if manifest not in members.values():
                yield f"undeclared package manifest: {manifest.relative_to(ws.root).as_posix()}"
    for parent, name, directory in sorted(entries):
        allowed = DIRECTORIES[parent] if (parent and directory) else (
            DIRECTORIES if directory else (FILES.get(parent, set()) if parent else ROOT_FILES)
        )
        if name not in allowed:
            yield f"unexpected workspace entry: {PurePosixPath(parent, name)}"
