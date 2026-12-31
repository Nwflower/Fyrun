"""Reject private keys in the index and checkout. --audit-debug also inspects ignored local files."""
import argparse
import re
import stat
import sys
from pathlib import Path

sys.dont_write_bytecode = True

from workspace import ROOT, Workspace, run_cmd

SUFFIXES = (".pem", ".key", ".p12", ".pfx")
HEADER = rb"BEGIN ([A-Za-z0-9_./+ -]+ )?PRIVATE KEY"
PRIVATE_KEY = re.compile(HEADER, re.IGNORECASE)


def credential_name(name):
    leaf = Path(name).name.casefold()
    return leaf in {"id_ed25519", "id_rsa"} or leaf.endswith(SUFFIXES)


def has_header(path):
    with path.open("rb") as stream:
        tail = b""
        while chunk := stream.read(1024 * 1024):
            data = tail + chunk
            if PRIVATE_KEY.search(data):
                return True
            tail = data[-512:]
    return False


def check(ws):
    # Also inspect staged blobs: a clean worktree copy can mask a staged credential.
    cmd = ["git", "grep", "--cached", "-a", "-i", "-l", "-z", "-E", "-e", HEADER.decode(), "--"]
    code, out, err = run_cmd(cmd, ws.root)
    if code not in (0, 1) or err:
        raise ValueError(f"cannot scan Git index: {err.strip()}")
    staged = set(out.split("\0"))
    for name in ws.files:
        path = ws.root / name
        if credential_name(name):
            yield f"{name}: forbidden credential filename"
        elif name in staged or (path.is_file() and has_header(path)):
            yield f"{name}: private key header"


def is_link(path):
    return path.is_symlink() or path.is_junction()


def debug_files(folder):
    if is_link(folder):
        raise ValueError(f"refusing redirected directory {folder}")
    for path in folder.iterdir():
        mode = path.lstat().st_mode
        if is_link(path):
            continue
        if stat.S_ISDIR(mode):
            yield from debug_files(path)
        elif stat.S_ISREG(mode):
            yield path


def audit_debug(root):
    folder = root / ".debug"
    if folder.exists():
        for path in debug_files(folder):
            if credential_name(path.name) or has_header(path):
                yield f"{path.relative_to(root).as_posix()}: potential private key"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--audit-debug", action="store_true")
    args = parser.parse_args()
    problems = list(check(Workspace(ROOT)))
    if args.audit_debug:
        problems.extend(audit_debug(ROOT))
    for problem in problems:
        print(f"FAIL {problem}")
    return int(bool(problems))


if __name__ == "__main__":
    sys.exit(main())
