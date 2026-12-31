"""Ensure all text sources are clean UTF-8 without BOM or embedded NUL bytes."""
TEXT_SUFFIXES = (".rs", ".py", ".toml", ".md", ".txt", ".json", ".yml", ".yaml")


def check(ws):
    for name in ws.files:
        if not name.endswith(TEXT_SUFFIXES):
            continue
        path = ws.root / name
        if not path.is_file():
            continue
        raw = path.read_bytes()
        if raw.startswith(b"\xef\xbb\xbf"):
            yield f"{name}: UTF-8 BOM is forbidden"
        if b"\x00" in raw:
            yield f"{name}: embedded NUL byte"
        try:
            raw.decode("utf-8")
        except UnicodeDecodeError as exc:
            yield f"{name}: invalid UTF-8 ({exc})"
