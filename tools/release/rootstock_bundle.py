"""Mixed-license detection and Rootstock Monitor bundle staging for runtime packages."""
import re
import shutil
import struct
from pathlib import Path

MAX_ROOTSTOCK_BIN_BYTES = 15 << 20
MIXED_LICENSE_EXPR = "AGPL-3.0-only AND GPL-3.0-only"
MIXED_LICENSE_MARKERS = (
    b"FYRUN_LICENSE_COMPONENT=fyrun-rootstock:GPL-3.0-only",
    b"crates/fyrun-rootstock",
    b"crates\\fyrun-rootstock",
    b"fyrun_rootstock::",
)
HEX40 = re.compile(r"^[0-9a-f]{40}$")


def _require_nonempty_file(path: Path, label: str) -> Path:
    if not path.is_file():
        raise FileNotFoundError(f"missing {label}: {path}")
    if path.stat().st_size <= 0:
        raise ValueError(f"empty {label}: {path}")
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


def validate_rootstock_image(path: Path) -> None:
    _require_nonempty_file(path, "rootstock.bin")
    size = path.stat().st_size
    if size < 32 or size > MAX_ROOTSTOCK_BIN_BYTES:
        raise ValueError(f"rootstock.bin size {size} out of valid range (32..={MAX_ROOTSTOCK_BIN_BYTES})")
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
        target = dst_dir / src.name
        shutil.copy2(src, target)
        copied.append(target.name)
    elif src.is_dir():
        for item in sorted(src.rglob("*")):
            if item.is_symlink():
                raise ValueError(f"refusing symlink in {label}: {item}")
            if not item.is_file():
                continue
            rel = item.relative_to(src)
            target = dst_dir / rel
            target.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(item, target)
            copied.append(rel.as_posix())
        if not copied:
            raise ValueError(f"empty {label} directory: {src}")
    else:
        raise FileNotFoundError(f"missing {label}: {src}")
    return copied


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
        raise ValueError("--rootstock-license/--rootstock-version/--rootstock-source require --rootstock-bin")
    mixed = binary_has_rootstock or rootstock_bin is not None
    if not mixed:
        return False, [], [], None
    if require_agpl_only:
        raise ValueError("refusing mixed-license artifact under --require-agpl-only")

    provenance = repo_root / "crates/fyrun-rootstock/PROVENANCE.md"
    notices = repo_root / "THIRD_PARTY_NOTICES.md"
    _require_nonempty_file(provenance, "crates/fyrun-rootstock/PROVENANCE.md")
    _require_nonempty_file(notices, "THIRD_PARTY_NOTICES.md")
    notice_text = notices.read_text(encoding="utf-8-sig")
    if "fyrun-rootstock" not in notice_text or "GPL-3.0-only" not in notice_text:
        raise ValueError("THIRD_PARTY_NOTICES.md must document fyrun-rootstock (GPL-3.0-only)")

    rs_dir = stage / "share" / "rootstock"
    rs_dir.mkdir(parents=True, exist_ok=True)
    shutil.copy2(provenance, rs_dir / "PROVENANCE.md")
    components = [
        {"name": "fyrun", "license": "AGPL-3.0-only", "notice": "LICENSE"},
        {
            "name": "fyrun-rootstock",
            "license": "GPL-3.0-only",
            "provenance": "share/rootstock/PROVENANCE.md",
        },
    ]
    if rootstock_bin is None:
        return True, [], components, None

    if rootstock_license is None or rootstock_version is None or not (rootstock_source or "").strip():
        raise ValueError(
            "--rootstock-bin requires --rootstock-license, --rootstock-version, and --rootstock-source"
        )
    validate_rootstock_image(rootstock_bin)
    version, commit = parse_rootstock_version(rootstock_version)
    shutil.copy2(rootstock_bin, stage / "share" / "rootstock.bin")
    license_entries = _copy_tree_or_file(rootstock_license, rs_dir, "rootstock license")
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
        "version": version,
        "commit": commit,
        "source": source_text,
    })
    return True, ["arm64-monitor"], components, meta
