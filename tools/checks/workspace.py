"""Repository discovery and Git inventories. Paths use Git's POSIX slash spelling."""
import os
import subprocess
import tomllib
from pathlib import Path

NO_WINDOW = getattr(subprocess, "CREATE_NO_WINDOW", 0)
ROOT = Path(__file__).resolve().parents[2]


def member_manifests(root):
    """Read the explicit flat workspace without requiring a Cargo installation."""
    manifest = root / "Cargo.toml"
    workspace = tomllib.loads(manifest.read_text(encoding="utf-8")).get("workspace", {})
    members = workspace.get("members")
    if not isinstance(members, list) or not members:
        raise ValueError("expected an explicit, nonempty workspace.members list")
    result = {}
    for entry in members:
        directory = root / entry
        path = directory / "Cargo.toml"
        if (entry != f"crates/{directory.name}" or not path.is_file()
                or directory.is_symlink() or path.is_symlink()
                or not path.resolve().is_relative_to(root.resolve())):
            raise ValueError(f"invalid workspace member: {entry}")
        name = tomllib.loads(path.read_text(encoding="utf-8")).get("package", {}).get("name")
        if name != directory.name or name in result:
            raise ValueError(f"mismatched or duplicate member: {entry} ({name})")
        result[name] = path
    return result


def run_cmd(cmd, cwd, env=None, timeout=120):
    proc = subprocess.run(
        cmd,
        cwd=cwd,
        env=env,
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
        timeout=timeout,
        creationflags=NO_WINDOW,
    )
    return proc.returncode, proc.stdout, proc.stderr


def git_paths(root, *args):
    proc = subprocess.run(
        ["git", *args],
        cwd=root,
        capture_output=True,
        timeout=45,
        creationflags=NO_WINDOW,
    )
    if proc.returncode:
        raise ValueError(proc.stderr.decode("utf-8", "replace"))
    return set(filter(None, proc.stdout.decode("utf-8").split("\0")))


def changed_paths(root, base):
    if not base or base.startswith("-"):
        raise ValueError("invalid base revision")
    # Check each transition: an unstaged reversal must not hide a forbidden staged edit.
    flags = ("--no-renames", "--name-only", "-z", "--ignore-submodules=none")
    diff = git_paths(root, "diff", *flags, base, "HEAD", "--")
    diff |= git_paths(root, "diff", *flags, "--cached", "HEAD", "--")
    diff |= git_paths(root, "diff", *flags, "--")
    untracked = git_paths(root, "ls-files", "-z", "--others", "--exclude-standard")
    return diff | untracked


class Workspace:
    def __init__(self, root):
        self.root = Path(root).resolve()
        self.tracked = git_paths(self.root, "ls-files", "-z", "--cached")
        others = git_paths(self.root, "ls-files", "-z", "--others", "--exclude-standard")
        self.files = sorted(self.tracked | others)
        for name in self.files:
            path = self.root / name
            if not path.resolve().is_relative_to(self.root) or path.is_symlink():
                raise ValueError(f"unexpected symlink or external path: {name}")

    def sources(self):
        for name in self.files:
            path = self.root / name
            if name.endswith((".py", ".rs")) and path.is_file():
                yield name, path.read_text(encoding="utf-8-sig")


def locked_cargo_env():
    env = dict(os.environ, CARGO_BUILD_JOBS="4", RUST_TEST_THREADS="4")
    if os.name == "nt":
        extra_bin = os.environ.get("FYRUN_CLANG_BIN")
        if extra_bin and Path(extra_bin).is_dir():
            path = env.get("PATH", "")
            if extra_bin.lower() not in path.lower():
                env["PATH"] = f"{extra_bin};{path}"
    return env
