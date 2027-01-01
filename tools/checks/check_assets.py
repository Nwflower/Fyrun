"""Enforce zero binary, firmware, OS image, or disk asset policy."""
FORBIDDEN_SUFFIXES = (
    ".iso",
    ".dmg",
    ".ipsw",
    ".qcow2",
    ".raw",
    ".img",
    ".vhdx",
    ".vhd",
    ".fd",
    ".rom",
    ".bin",
    ".dll",
    ".exe",
    ".so",
    ".dylib",
    ".pdb",
    ".zst",
    ".sqlite",
    ".sqlite3",
)
FORBIDDEN_MAGIC = (
    (b"MZ", "PE/MZ binary"),
    (b"\x7fELF", "ELF binary"),
    (b"\xcf\xfa\xed\xfe", "Mach-O 64-bit binary"),
    (b"QFI\xfb", "QCOW2 disk image"),
    (b"SQLite format 3\x00", "SQLite database"),
    (b"\x28\xb5\x2f\xfd", "Zstandard archive"),
)


def check(ws):
    for name in ws.files:
        lower = name.lower()
        if lower.endswith(FORBIDDEN_SUFFIXES):
            yield f"{name}: forbidden binary/image extension"
            continue
        path = ws.root / name
        if not path.is_file():
            continue
        with path.open("rb") as stream:
            head = stream.read(16)
        for magic, label in FORBIDDEN_MAGIC:
            if head.startswith(magic):
                yield f"{name}: forbidden {label} magic header"
                break
        else:
            if len(head) >= 16 and head[8:16] == b"monitor\0":
                yield f"{name}: forbidden Rootstock monitor binary magic header"
