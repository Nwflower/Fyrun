"""Mixed-license detection and Rootstock Monitor bundle staging for runtime packages."""
import re
import shutil
import struct
import subprocess
import tomllib
from pathlib import Path, PurePosixPath

MAX_ROOTSTOCK_BIN_BYTES = 15 << 20
MIXED_LICENSE_EXPR = "AGPL-3.0-only AND GPL-3.0-only"
MIXED_LICENSE_MARKERS = (
    b"FYRUN_LICENSE_COMPONENT=fyrun-rootstock:GPL-3.0-only",
    b"crates/fyrun-rootstock",
    b"crates\\fyrun-rootstock",
    b"fyrun_rootstock::",
)
HEX40 = re.compile(r"^[0-9a-f]{40}$")
GPLV3_MARKERS = (
    "GNU GENERAL PUBLIC LICENSE",
    "Version 3, 29 June 2007",
    "END OF TERMS AND CONDITIONS",
)
REFERENCED_LICENSE_RE = re.compile(
    r"\b((?:LICENSES|licenses|spec)/[A-Za-z0-9._-]+(?:\.txt)?)\b"
)
RESERVED_ROOTSTOCK_FILES = frozenset({
    "gpl-3.0-only.txt",
    "provenance.md",
    "source.txt",
    "version",
})


def _check_not_reserved(rel: PurePosixPath, label: str) -> None:
    if rel.as_posix().lower() in RESERVED_ROOTSTOCK_FILES:
        raise ValueError(f"refusing {label} colliding with reserved file {rel.as_posix()}")


def _require_nonempty_file(path: Path, label: str) -> Path:
    if not path.is_file():
        raise FileNotFoundError(f"missing {label}: {path}")
    if path.stat().st_size <= 0:
        raise ValueError(f"empty {label}: {path}")
    return path


def validate_gplv3_text(path: Path, label: str) -> Path:
    _require_nonempty_file(path, label)
    text = path.read_text(encoding="utf-8-sig")
    if len(text) < 30000 or not all(marker in text for marker in GPLV3_MARKERS):
        raise ValueError(f"{label} does not contain full GNU GPLv3 license text: {path}")
    return path


def detect_mixed_license_binary(binary: Path) -> bool:
    """Stream-scan a compiled binary for embedded fyrun-rootstock GPL-3.0-only markers."""
    overlap = max(len(marker) for marker in MIXED_LICENSE_MARKERS)
    tail = b""
    with binary.open("rb") as stream:
        while chunk := stream.read(1 << 20):
            window = tail + chunk
            if any(marker in window for marker in MIXED_LICENSE_MARKERS):
                return True
            tail = window[-overlap:]
    return False


def check_agpl_only_source_tree(repo_root: Path) -> None:
    """Refuse archiving a git HEAD tree that contains GPL-3.0-only crates under --require-agpl-only."""
    listing = subprocess.check_output(
        ["git", "ls-tree", "-r", "--name-only", "HEAD"],
        cwd=repo_root,
        text=True,
        timeout=30,
    )
    paths = [line.strip() for line in listing.splitlines() if line.strip()]
    if any(p.startswith("crates/fyrun-rootstock/") for p in paths):
        raise ValueError(
            "refusing source archive containing GPL-3.0-only crates/fyrun-rootstock "
            "under --require-agpl-only"
        )
    for rel in paths:
        parts = PurePosixPath(rel).parts
        if len(parts) == 3 and parts[0] == "crates" and parts[2] == "Cargo.toml":
            raw = subprocess.check_output(
                ["git", "show", f"HEAD:{rel}"],
                cwd=repo_root,
                text=True,
                timeout=30,
            )
            lic = tomllib.loads(raw).get("package", {}).get("license")
            if lic is not None and lic != "AGPL-3.0-only" and lic != {"workspace": True}:
                raise ValueError(
                    f"refusing source archive containing non-AGPL crate {rel} ({lic}) "
                    "under --require-agpl-only"
                )


def validate_rootstock_image(path: Path) -> None:
    _require_nonempty_file(path, "rootstock.bin")
    size = path.stat().st_size
    if size < 32 or size > MAX_ROOTSTOCK_BIN_BYTES:
        raise ValueError(
            f"rootstock.bin size {size} out of valid range (32..={MAX_ROOTSTOCK_BIN_BYTES})"
        )
    with path.open("rb") as stream:
        header = stream.read(32)
    magic, version, own_cpus, memory = struct.unpack("<8xQIIQ", header)
    if magic != 0x0072_6F74_696E_6F6D:
        raise ValueError(f"invalid rootstock.bin magic: {magic:#018x}")
    if version != 8:
        raise ValueError(f"unsupported rootstock.bin ABI version {version} (expected 8)")
    if (own_cpus & 0x2000) == 0:
        raise ValueError("rootstock.bin lacks apic_hz timing capability bit (COUNTS)")
    if memory < size or memory > MAX_ROOTSTOCK_BIN_BYTES:
        raise ValueError(f"invalid rootstock.bin header memory {memory}")


def parse_rootstock_version(path: Path) -> tuple[str, str]:
    _require_nonempty_file(path, "rootstock VERSION")
    fields = {}
    for line in path.read_text(encoding="utf-8-sig").splitlines():
        if ":" in line:
            key, val = line.split(":", 1)
            fields[key.strip().lower()] = val.strip()
    version = fields.get("version", "")
    commit = fields.get("commit", "")
    if not version:
        raise ValueError(f"missing 'version:' field in {path}")
    if not HEX40.match(commit):
        raise ValueError(f"missing or invalid 40-char 'commit:' SHA in {path}")
    return version, commit


def _copy_tree_or_file(src: Path, dst_dir: Path, label: str) -> list[str]:
    if src.is_symlink():
        raise ValueError(f"refusing symlink in {label}: {src}")
    dst_dir.mkdir(parents=True, exist_ok=True)
    copied = []
    if src.is_file():
        _require_nonempty_file(src, label)
        rel_posix = PurePosixPath(src.name)
        _check_not_reserved(rel_posix, label)
        target = dst_dir / src.name
        if target.exists():
            raise ValueError(f"refusing to overwrite existing {src.name} from {label}")
        shutil.copy2(src, target)
        copied.append(target.name)
    elif src.is_dir():
        for item in sorted(src.rglob("*")):
            if item.is_symlink():
                raise ValueError(f"refusing symlink in {label}: {item}")
            if not item.is_file():
                continue
            rel = item.relative_to(src)
            _check_not_reserved(PurePosixPath(rel.as_posix()), label)
            target = dst_dir / rel
            if target.exists():
                raise ValueError(f"refusing to overwrite existing {rel.as_posix()} from {label}")
            target.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(item, target)
            copied.append(rel.as_posix())
        if not copied:
            raise ValueError(f"empty {label} directory: {src}")
    else:
        raise FileNotFoundError(f"missing {label}: {src}")
    return copied


def _stage_referenced_licenses(src: Path, rs_dir: Path, copied: list[str]) -> list[str]:
    """Validate and stage any relative license files referenced by Rootstock's LICENSE."""
    base_dir = src.parent if src.is_file() else src
    license_files = [src] if src.is_file() else [p for p in (src / "LICENSE",) if p.is_file()]
    entries = list(copied)
    seen = set(entries)
    for lic_path in license_files:
        text = lic_path.read_text(encoding="utf-8-sig")
        for match in REFERENCED_LICENSE_RE.finditer(text):
            rel_posix = match.group(1)
            rel_path = PurePosixPath(rel_posix)
            if rel_path.is_absolute() or ".." in rel_path.parts:
                raise ValueError(f"unsafe license reference in {lic_path}: {rel_posix}")
            _check_not_reserved(rel_path, "referenced license")
            ref_src = base_dir / Path(*rel_path.parts)
            if ref_src.is_symlink():
                raise ValueError(f"refusing symlink for referenced license: {ref_src}")
            if not ref_src.is_file() or ref_src.stat().st_size <= 0:
                raise ValueError(
                    f"missing license file referenced by {lic_path.name}: {rel_posix}"
                )
            if rel_path.name.startswith("GPL-3.0"):
                validate_gplv3_text(ref_src, rel_posix)
            dst = rs_dir / Path(*rel_path.parts)
            dst.parent.mkdir(parents=True, exist_ok=True)
            if not dst.exists():
                shutil.copy2(ref_src, dst)
            if rel_posix not in seen:
                entries.append(rel_posix)
                seen.add(rel_posix)
    return entries


def stage_rootstock_payload(
    stage: Path,
    repo_root: Path,
    *,
    binary_has_rootstock: bool,
    require_agpl_only: bool,
    rootstock_bin: Path | None,
    rootstock_license: Path | None,
    rootstock_version: Path | None,
    rootstock_source: str | None,
) -> tuple[bool, list[str], list[dict], dict | None]:
    extra_meta = (rootstock_license, rootstock_version, rootstock_source)
    if rootstock_bin is None and any(item is not None for item in extra_meta):
        raise ValueError(
            "--rootstock-license/--rootstock-version/--rootstock-source require --rootstock-bin"
        )
    mixed = binary_has_rootstock or rootstock_bin is not None
    if not mixed:
        return False, [], [], None
    if require_agpl_only:
        raise ValueError("refusing mixed-license artifact under --require-agpl-only")

    provenance = repo_root / "crates/fyrun-rootstock/PROVENANCE.md"
    gplv3_license = repo_root / "crates/fyrun-rootstock/LICENSE"
    notices = repo_root / "THIRD_PARTY_NOTICES.md"
    _require_nonempty_file(provenance, "crates/fyrun-rootstock/PROVENANCE.md")
    validate_gplv3_text(gplv3_license, "crates/fyrun-rootstock/LICENSE")
    _require_nonempty_file(notices, "THIRD_PARTY_NOTICES.md")
    notice_text = notices.read_text(encoding="utf-8-sig")
    if "fyrun-rootstock" not in notice_text or "GPL-3.0-only" not in notice_text:
        raise ValueError("THIRD_PARTY_NOTICES.md must document fyrun-rootstock (GPL-3.0-only)")

    rs_dir = stage / "share" / "rootstock"
    rs_dir.mkdir(parents=True, exist_ok=True)
    shutil.copy2(provenance, rs_dir / "PROVENANCE.md")
    shutil.copy2(gplv3_license, rs_dir / "GPL-3.0-only.txt")
    components = [
        {"name": "fyrun", "license": "AGPL-3.0-only", "notice": "LICENSE"},
    ]
    if binary_has_rootstock:
        components.append({
            "name": "fyrun-rootstock",
            "license": "GPL-3.0-only",
            "license_file": "share/rootstock/GPL-3.0-only.txt",
            "provenance": "share/rootstock/PROVENANCE.md",
        })
    if rootstock_bin is None:
        return True, [], components, None

    if (
        rootstock_license is None
        or rootstock_version is None
        or not (rootstock_source or "").strip()
    ):
        raise ValueError(
            "--rootstock-bin requires --rootstock-license, "
            "--rootstock-version, and --rootstock-source"
        )
    validate_rootstock_image(rootstock_bin)
    version, commit = parse_rootstock_version(rootstock_version)
    shutil.copy2(rootstock_bin, stage / "share" / "rootstock.bin")
    copied_licenses = _copy_tree_or_file(rootstock_license, rs_dir, "rootstock license")
    license_entries = _stage_referenced_licenses(rootstock_license, rs_dir, copied_licenses)
    if "GPL-3.0-only.txt" not in license_entries:
        license_entries.append("GPL-3.0-only.txt")
    shutil.copy2(rootstock_version, rs_dir / "VERSION")
    source_text = rootstock_source.strip()
    (rs_dir / "SOURCE.txt").write_text(
        f"version: {version}\ncommit: {commit}\nsource: {source_text}\n",
        encoding="utf-8",
    )
    meta = {
        "binary": "share/rootstock.bin",
        "version": version,
        "commit": commit,
        "license": "GPL-2.0-or-later OR LGPL-3.0-or-later (adopted under GPL-3.0-only)",
        "license_files": [f"share/rootstock/{entry}" for entry in license_entries],
        "version_file": "share/rootstock/VERSION",
        "source": source_text,
        "source_file": "share/rootstock/SOURCE.txt",
    }
    components.append({
        "name": "rootstock.bin",
        "license": "GPL-2.0-or-later OR LGPL-3.0-or-later",
        "adopted_license": "GPL-3.0-only",
        "license_files": meta["license_files"],
        "version": version,
        "commit": commit,
        "source": source_text,
    })
    caps = ["arm64-monitor"] if binary_has_rootstock else []
    return True, caps, components, meta
