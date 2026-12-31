"""Keep process labels out of production modules, test targets, and public documentation."""
import re
from pathlib import PurePosixPath

# Equate Rust underscores and Markdown hyphens. Inspect every path segment.
CODENAME = re.compile(
    r"wave[-_][a-z0-9]|[-_][rk]\d+|redteam|26b131|phase\d+|jit[-_]w[cg]"
    r"|(?:^|[-_])p0(?:$|[-_])|e00\d|[-_]temp(?:$|[-_])",
    re.IGNORECASE,
)


def governed(path):
    parts = path.parts
    if parts[:1] == ("docs",):
        return path.suffix == ".md"
    if path.suffix != ".rs":
        return False
    if parts[0] == "crates":
        parts = parts[2:]
    return parts[:1] in {("src",), ("tests",)}


def governed_segments(path):
    parts = path.parts
    if parts[:1] == ("docs",):
        return parts[1:]
    if parts[0] == "crates":
        return parts[1:]
    return parts


LEGACY_PATHS = frozenset()


def check(ws):
    for name in ws.files:
        path = PurePosixPath(name)
        if not governed(path) or name in LEGACY_PATHS:
            continue
        for segment in governed_segments(path):
            if CODENAME.search(PurePosixPath(segment).stem):
                yield (
                    f"{name}: use a subsystem or behavior name instead of a process or build label"
                )
                break
