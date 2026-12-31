#!/usr/bin/env python3
"""Inventory .debug/. Only --apply removes stale loose scratch files directly under .debug/tmp/."""
import argparse
import ctypes
import os
import stat
import sys
import time
from pathlib import Path

sys.dont_write_bytecode = True

from check_secrets import credential_name, has_header, is_link
from workspace import ROOT, run_cmd

AGE_SECONDS = 7 * 86400
PROTECTED = ("vm-26b131", "kvm-vm", "credential", "secret", "evidence", "id_rsa", "id_ed25519")


def output(root, command):
    code, out, err = run_cmd(command, root)
    if code or err.strip() or not out.strip():
        raise ValueError(f"cannot inventory {command[0]}: {err.strip() or code}")
    return out


def worktrees(root):
    data = output(root, ["git", "worktree", "list", "--porcelain", "-z"])
    paths = {Path(row[9:]).resolve() for row in data.split("\0") if row.startswith("worktree ")}
    if root not in paths:
        raise ValueError("Git did not report this worktree")
    return paths - {root}


def references(root):
    # Include command lines and executable paths. Never emit them in the report.
    if os.name == "nt":
        command = [
            "powershell.exe", "-NoProfile", "-NonInteractive", "-Command",
            "[Console]::OutputEncoding = [Text.Encoding]::UTF8; "
            "Get-CimInstance Win32_Process -ErrorAction Stop | "
            "ForEach-Object { $_.ExecutablePath; $_.CommandLine }",
        ]
    else:
        command = ["ps", "-ww", "-eo", "args="]
    text = [output(root, command)]
    for path in (root / "docs").rglob("*"):
        if path.suffix in {".md", ".toml"} and path.is_file():
            text.append(path.read_text(encoding="utf-8"))
    return "\n".join(text).casefold().replace("\\", "/")


def in_use(path):
    """Also protect files held open without appearing on a command line."""
    if os.name == "nt":
        kernel = ctypes.WinDLL("kernel32", use_last_error=True)
        create = kernel.CreateFileW
        create.restype = ctypes.c_void_p
        # OPEN_EXISTING with GENERIC_READ and no sharing. Denial always means keep.
        handle = create(str(path), 0x80000000, 0, None, 3, 0, None)
        if handle == ctypes.c_void_p(-1).value:
            return True
        if not kernel.CloseHandle(ctypes.c_void_p(handle)):
            raise ctypes.WinError(ctypes.get_last_error())
        return False
    proc = Path("/proc")
    if not proc.is_dir():
        return True
    for process in proc.iterdir():
        if not process.name.isdecimal():
            continue
        try:
            if process.stat().st_uid != os.getuid():
                continue
            for fd in (process / "fd").iterdir():
                if os.readlink(fd) == str(path):
                    return True
        except FileNotFoundError:
            continue  # Process exited or descriptor closed during inspection.
        except PermissionError:
            return True
    return False


def reason(path, info, trees, refs, cutoff):
    if is_link(path) or not stat.S_ISREG(info.st_mode) or info.st_nlink != 1:
        return "link or non-file"
    if any(path.is_relative_to(tree) or tree.is_relative_to(path) for tree in trees):
        return "worktree"
    name = path.name.casefold()
    if any(item in name for item in PROTECTED) or credential_name(name):
        return "protected"
    if path.suffix.casefold() not in (".log", ".tmp") or len(path.suffixes) != 1:
        return "outside scratch allowlist"
    if info.st_mtime > cutoff or info.st_ctime > cutoff:
        return "recent"
    if name in refs or ".debug/tmp/*" in refs:
        return "process or evidence reference"
    if info.st_size > 16 * 1024 * 1024:
        return "large file"
    if in_use(path):
        return "open file"
    if has_header(path) or b"\0" in path.read_bytes():
        return "credential or binary"
    return None


def inventory(root, apply=False):
    debug = root / ".debug"
    scratch = debug / "tmp"
    if is_link(debug) or is_link(scratch):
        raise ValueError("refusing redirected .debug or tmp")
    if not debug.exists():
        print("No .debug directory")
        return
    trees = worktrees(root)
    for path in sorted(debug.iterdir()):
        label = "protected"
        if is_link(path):
            label = "link"
        elif any(tree.is_relative_to(path) or path.is_relative_to(tree) for tree in trees):
            label = "worktree"
        elif path == scratch and path.is_dir():
            label = "inspect loose files"
        print(f"KEEP {path.name} ({label})")
    if not scratch.is_dir() or any(scratch.is_relative_to(t) for t in trees):
        return
    refs = references(root)
    cutoff = time.time() - AGE_SECONDS
    files = size = 0
    for path in sorted(scratch.iterdir()):
        info = path.lstat()
        why = reason(path, info, trees, refs, cutoff)
        if why:
            print(f"KEEP tmp/{path.name} ({why})")
            continue
        if apply:
            if is_link(debug) or is_link(scratch) or path.resolve().parent != scratch:
                raise ValueError("scratch location changed")
            current = path.lstat()
            if not os.path.samestat(info, current) or info.st_ctime_ns != current.st_ctime_ns:
                raise ValueError(f"scratch file changed: {path.name}")
            if current.st_mtime_ns != info.st_mtime_ns or current.st_size != info.st_size or in_use(path):
                raise ValueError(f"scratch file changed or in use: {path.name}")
            path.unlink()
        print(f"{'REMOVED' if apply else 'WOULD REMOVE'} tmp/{path.name} ({info.st_size} bytes)")
        files += 1
        size += info.st_size
    print(f"{'APPLY' if apply else 'DRY-RUN'} files={files} bytes={size}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--dry-run", action="store_true", help="report only (default)")
    mode.add_argument("--apply", action="store_true", help="remove eligible files older than seven days")
    args = parser.parse_args()
    try:
        inventory(ROOT, args.apply)
    except (OSError, ValueError) as exc:
        print(f"FAIL {exc}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
