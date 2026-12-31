"""Enforce root and second-level workspace directory/file whitelist."""
from pathlib import PurePosixPath

ROOT_FILES = {
    "CONTRIBUTING.md",
    "Cargo.lock",
    "Cargo.toml",
    "LICENSE",
    "README.md",
    "THIRD_PARTY_NOTICES.md",
    "rustfmt.toml",
    ".editorconfig",
    ".gitattributes",
    ".gitignore",
}
DIRECTORIES = {
    "crates": {
        "fyrun",
        "vmm-arm64-exec",
        "vmm-contracts",
        "vmm-core",
        "vmm-devices",
        "vmm-gpu-native",
        "vmm-host",
        "vmm-hv",
        "vmm-hv-kvm",
        "vmm-hv-whp",
        "vmm-machine-x86",
        "vmm-oracle",
        "vmm-reims-gpu",
        "vmm-runtime",
        "vmm-storage",
    },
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
    for name in ws.files:
        parts = PurePosixPath(name).parts
        if parts[0] in IGNORED_ROOT:
            continue
        entries.add(("", parts[0], len(parts) > 1))
        if len(parts) > 1 and parts[0] in DIRECTORIES:
            entries.add((parts[0], parts[1], len(parts) > 2))
    for parent, name, directory in sorted(entries):
        allowed = DIRECTORIES[parent] if (parent and directory) else (
            DIRECTORIES if directory else (FILES.get(parent, set()) if parent else ROOT_FILES)
        )
        if name not in allowed:
            yield f"unexpected workspace entry: {PurePosixPath(parent, name)}"
