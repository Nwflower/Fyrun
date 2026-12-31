"""Block silent error swallowing and production panics (.unwrap/.expect/panic!) in Rust and Python sources."""
import ast
import re

RUST_CFG_TEST = re.compile(r"^\s*#\[cfg\(test\)\]")
RUST_INNER_CFG_TEST = re.compile(r"^\s*#!\[cfg\(test\)\]")
RUST_UNWRAP_PATTERNS = (
    (re.compile(r"\.(?:unwrap|expect)\s*\("), "production .unwrap()/.expect() forbidden"),
    (re.compile(r"\b(?:Result|Option)::(?:unwrap|expect)\s*\("), "production UFCS unwrap/expect forbidden"),
)
RUST_PANIC = (re.compile(r"\bpanic!\s*[\[({]"), "production panic!() forbidden (return Result)")
RUST_BUILD_PATH = (
    re.compile(r'\b(?:option_)?env!\s*\(\s*"CARGO_MANIFEST_DIR"'),
    "runtime paths must not depend on CARGO_MANIFEST_DIR",
)
FIXTURE_ROOT = "crates/fyrun-testkit/src/arm64/fixtures/"
FIXTURE_MODULE = re.compile(
    r'^\s*#\[cfg\(feature\s*=\s*"arm64-fixtures"\)\]\s*pub\s+mod\s+fixtures\s*;',
    re.MULTILINE,
)


def strip_line_comment(line):
    in_str = False
    escaped = False
    i = 0
    while i < len(line):
        ch = line[i]
        if in_str:
            if escaped:
                escaped = False
            elif ch == "\\":
                escaped = True
            elif ch == '"':
                in_str = False
        else:
            if ch == '"':
                in_str = True
            elif ch == "/" and i + 1 < len(line) and line[i + 1] == "/":
                return line[:i]
        i += 1
    return line


def check_python_swallow(name, source):
    try:
        tree = ast.parse(source, filename=name)
    except SyntaxError as exc:
        yield f"{name}:{exc.lineno or 1}: python syntax error: {exc.msg}"
        return
    for node in ast.walk(tree):
        if isinstance(node, ast.ExceptHandler):
            if len(node.body) == 1 and isinstance(node.body[0], ast.Pass):
                yield f"{name}:{node.lineno}: bare except pass forbidden"


def check_rust_production(name, source, *, fixture=False):
    patterns = (RUST_PANIC,) if fixture else (*RUST_UNWRAP_PATTERNS, RUST_PANIC)
    if (name.startswith("src/") or "/src/" in name) and not name.startswith("crates/fyrun-testkit/"):
        patterns = (*patterns, RUST_BUILD_PATH)
    if any(RUST_INNER_CFG_TEST.match(strip_line_comment(line)) for line in source.splitlines()):
        return
    skip_depth = 0
    pending_test_item = False
    for lineno, line in enumerate(source.splitlines(), 1):
        code = strip_line_comment(line)
        if skip_depth > 0:
            skip_depth += code.count("{") - code.count("}")
            if skip_depth < 0:
                skip_depth = 0
            continue
        if pending_test_item:
            opens = code.count("{")
            closes = code.count("}")
            if opens > 0:
                skip_depth = opens - closes
                pending_test_item = False
            elif ";" in code:
                pending_test_item = False
            continue
        if RUST_CFG_TEST.match(code):
            opens = code.count("{")
            closes = code.count("}")
            if opens > 0:
                skip_depth = opens - closes
            elif ";" not in code:
                pending_test_item = True
            continue
        for pat, msg in patterns:
            if pat.search(code):
                yield f"{name}:{lineno}: {msg}"


def check(ws):
    directory = ws.root / FIXTURE_ROOT
    if directory.is_dir():
        parent = directory.parent / "mod.rs"
        if not parent.is_file() or not FIXTURE_MODULE.search(parent.read_text(encoding="utf-8")):
            yield "ARM64 test fixtures must be gated by the arm64-fixtures feature"
    for name, source in ws.sources():
        if name.endswith(".py"):
            yield from check_python_swallow(name, source)
        elif name.startswith(("crates/", "src/")) and name.endswith(".rs") and "/tests/" not in name:
            yield from check_rust_production(name, source, fixture=name.startswith(FIXTURE_ROOT))
