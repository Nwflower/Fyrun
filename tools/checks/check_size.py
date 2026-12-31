"""Line budgets and Python style checks."""
import io
import tokenize

HARD_LIMIT = 750
WARN_LIMIT = 500
CORE_WARN_LIMIT = 650
CORE_CRATES = {"vmm-arm64-exec", "vmm-devices", "vmm-core", "vmm-machine-x86"}


def implementation_module(name):
    if not name.endswith(".rs"):
        return False
    parts = name[:-3].split("/")
    if parts[0] == "crates":
        parts = parts[2:]
    return len(parts) >= 2 and parts[0] == "src" and not any(
        part in {"test", "tests"} or part.startswith(("test_", "tests_"))
        or part.endswith(("_test", "_tests")) for part in parts[1:]
    )


def warning_limit(name):
    if name.startswith("crates/") and implementation_module(name):
        package = name.split("/")[1]
        if package in CORE_CRATES or package.startswith("vmm-hv"):
            return CORE_WARN_LIMIT
    return WARN_LIMIT


def packing(source, name):
    lines = source.split("\n")
    masked = [set() for _ in lines]
    try:
        for tok in tokenize.generate_tokens(io.StringIO(source).readline):
            row, start = tok.start
            if tok.type == tokenize.OP and tok.string == ";":
                tail = tok.line[tok.end[1]:].strip().split("#")[0]
                if tail:
                    yield f"{name}:{row}: semicolon packing"
            if tok.type in {tokenize.STRING, tokenize.COMMENT, tokenize.FSTRING_MIDDLE}:
                end_row, stop = tok.end
                for idx in range(row - 1, end_row):
                    left = start if idx == row - 1 else 0
                    right = stop if idx == end_row - 1 else len(lines[idx])
                    masked[idx].update(range(left, right))
    except (tokenize.TokenError, SyntaxError) as exc:
        yield f"{name}: {exc}"
    for number, line in enumerate(lines, 1):
        code = "".join(c for i, c in enumerate(line) if i not in masked[number - 1])
        if len(code.expandtabs(8).rstrip()) > 110:
            yield f"{name}:{number}: Python code exceeds 110 columns"


def check(ws):
    for name, source in ws.sources():
        count = len(source.splitlines())
        limit = warning_limit(name)
        if count > HARD_LIMIT:
            yield f"{name}: {count} lines exceeds hard cap {HARD_LIMIT}"
        elif count > limit:
            print(f"WARN {name}: {count} lines exceeds {limit}")
        if name.endswith(".py"):
            yield from packing(source, name)
