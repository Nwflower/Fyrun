"""Block todo!(), unimplemented!(), and vmm_unverified_stub! in Rust sources."""
import re

from check_errors import strip_line_comment

FORBIDDEN = re.compile(r"\b(?:todo|unimplemented|vmm_unverified_stub)!\s*[\[({]")


def violations(root):
    sources = (path for folder in ("src", "crates") for path in (root / folder).rglob("*.rs"))
    problems = []
    for path in sorted(sources):
        rel = path.relative_to(root).as_posix()
        if rel == "crates/vmm-contracts/src/lib.rs":
            continue
        for lineno, line in enumerate(path.read_text(encoding="utf-8-sig").splitlines(), 1):
            code = strip_line_comment(line)
            if FORBIDDEN.search(code):
                problems.append(f"{rel}:{lineno}: unpermitted stub macro")
    return problems
