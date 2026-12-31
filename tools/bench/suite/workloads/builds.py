"""Git, GCC and kbuild workloads for the shared offline Alpine harness."""

import hashlib
import io
import os
import subprocess
import tarfile
import tempfile
import zipfile
from pathlib import Path

SQLITE = "sqlite-src-3500400/"
LOCK = {
    "sqlite.zip": "b7b4dc060f36053902fb65b344bbbed592e64b2291a26ac06fe77eec097850e9",
    "amalgam.zip": "1d3049dd0f830a025a53105fc79fd2ab9431aea99e137809d064d8ee8356b032",
    "busybox.tar.bz2": "3311dff32e746499f4df0d5df04d7eb396382d7e108bb9250e7b519b837043a4",
}
GIT = dict(
    source="https://git-scm.com/docs/git", version="Git 2.49.1 / SQLite 3.50.4", variant="adapted"
)
GCC = dict(
    source="https://gcc.gnu.org/gcc-14/", version="GCC 14.2.0 / SQLite 3.50.4", variant="adapted"
)
BB = dict(
    source="https://busybox.net/downloads/busybox-1.37.0.tar.bz2",
    version="BusyBox 1.37.0",
    variant="adapted",
)


def _input(plan, name):
    data = (plan.cache / name).read_bytes()
    if hashlib.sha256(data).hexdigest() != LOCK[name]:
        raise ValueError(f"Unexpected upstream input: {name}")
    return data


def _git_fixture(files, cache):
    """Use Git's own packer, with a fixed commit and no personal config."""
    env = {k: v for k, v in os.environ.items() if not k.startswith("GIT_")}
    env.update(GIT_CONFIG_NOSYSTEM="1", GIT_CONFIG_GLOBAL=os.devnull)
    stage = cache / "builds"
    stage.mkdir(exist_ok=True)
    with tempfile.TemporaryDirectory(dir=stage) as directory:

        def git(*args, data=None):
            return subprocess.run(
                ["git", *args],
                cwd=directory,
                input=data,
                env=env,
                stdout=subprocess.PIPE,
                check=True,
            ).stdout

        git("init", "--bare", "--template=", "--quiet", "--object-format=sha1")
        stream = bytearray(
            b"commit refs/heads/source\ncommitter SQLite <sqlite@example.invalid> 1 +0000\ndata 7\nfixture\n"
        )
        for name, blob in files:
            stream.extend(f"M 100644 inline {name}\ndata {len(blob)}\n".encode())
            stream.extend(blob)
            stream.extend(b"\n")
        stream.extend(b"\ndone\n")
        git("-c", "pack.threads=1", "fast-import", "--quiet", "--done", data=stream)
        commit = git("rev-parse", "refs/heads/source").strip().decode()
        root = Path(directory)
        objects = {
            p.relative_to(root).as_posix(): p.read_bytes()
            for p in sorted((root / "objects").rglob("*"))
            if p.is_file()
        }
        return commit, objects


def _git(plan):
    plan.packages("git")
    count = {"quick": 12, "standard": 100, "full": None}[plan.level]
    with zipfile.ZipFile(io.BytesIO(_input(plan, "sqlite.zip"))) as z:
        sources = sorted(p for p in z.namelist() if p.endswith((".c", ".h")))
        files = [(p.removeprefix(SQLITE), z.read(p)) for p in sources[:count]]
    commit, objects = _git_fixture(files, plan.cache)
    for name, data in objects.items():
        plan.file("/workgit/.git/" + name, data)
    plan.file("/workgit/.git/HEAD", "ref: refs/heads/empty\n")
    plan.file("/workgit/.git/refs/heads/source", commit + "\n")
    # Reflog creation otherwise waits for hostname resolution in the offline guest.
    plan.file(
        "/workgit/.git/config",
        "[core]\n\tbare = false\n\tautocrlf = false\n"
        "[user]\n\tname = Fixture\n\temail = fixture@example.invalid\n",
    )
    manifest = "".join(f"{hashlib.sha256(blob).hexdigest()}  {name}\n" for name, blob in files)
    plan.file("/git-files.sha256", manifest)
    hits = [name for name, blob in files if b"sqlite3_" in blob]
    digest = hashlib.sha256(("\n".join(hits) + "\n").encode()).hexdigest()
    plan.case(
        "git_checkout",
        "git checkout -q --detach refs/heads/source",
        before="cd /workgit",
        check=f'test "$(git rev-parse HEAD)" = {commit}; sha256sum -c /git-files.sha256 >/dev/null',
        **GIT,
    )
    plan.case(
        "git_grep",
        f"git grep --cached --threads={plan.cores} -l -F sqlite3_ > /tmp/git-hits",
        before="cd /workgit\ngit read-tree refs/heads/source",
        check=f"echo '{digest}  /tmp/git-hits' | sha256sum -c - >/dev/null",
        **GIT,
    )


def _gcc(plan):
    if plan.level == "full":
        with zipfile.ZipFile(io.BytesIO(_input(plan, "amalgam.zip"))) as z:
            source = z.read("sqlite-amalgamation-3500400/sqlite3.c")
        flags = "-O2 -c"
        check = "test -s /tmp/gcc-out; readelf -h /tmp/gcc-out | grep -F AArch64 >/dev/null; nm /tmp/gcc-out > /tmp/gcc-symbols; grep -q ' T sqlite3_open$' /tmp/gcc-symbols"
    else:
        quick = plan.level == "quick"
        with zipfile.ZipFile(io.BytesIO(_input(plan, "sqlite.zip"))) as z:
            source = z.read(SQLITE + ("tool/varint.c" if quick else "tool/lemon.c"))
        flags = "-O0" if quick else "-O2"
        check = (
            'test "$(/tmp/gcc-out 300)" = "300 = 82 2c"'
            if quick
            else 'test "$(/tmp/gcc-out -x)" = "Lemon version 1.0"'
        )
    plan.file("/gcc-input.c", source)
    plan.case("gcc", f"gcc {flags} /gcc-input.c -o /tmp/gcc-out", check=check, group="gcc", **GCC)


def _busybox(plan):
    plan.packages("make", "linux-headers")
    with tarfile.open(fileobj=io.BytesIO(_input(plan, "busybox.tar.bz2")), mode="r:bz2") as src:
        for item in src:
            if item.isfile() and (
                plan.level == "full" or item.name.startswith("busybox-1.37.0/scripts/")
            ):
                plan.file("/" + item.name, src.extractfile(item).read(), item.mode & 0o777)
    before = "cd /busybox-1.37.0"
    if plan.level == "standard":
        target = "-f scripts/Makefile.build obj=scripts/basic srctree=. HOSTCC=gcc HOSTCFLAGS=-O2"
        check = "test -x scripts/basic/fixdep; test -x scripts/basic/split-include; test -x scripts/basic/docproc"
    else:
        before += "; make defconfig > /tmp/bb-defconfig.log; sed -i 's/^CONFIG_TC=y$/# CONFIG_TC is not set/' .config"
        target = "busybox"
        check = 'test -x busybox; test "$(./busybox echo busybox-ok)" = busybox-ok'
    plan.case(
        "busybox",
        f"make -j{plan.cores} {target} > /tmp/bb-build.log",
        before=before,
        check=check,
        group="busybox",
        **BB,
    )


def register(plan):
    if plan.want("git"):
        _git(plan)
    gcc = plan.want("gcc")
    busybox = plan.level != "quick" and plan.want("busybox")
    if gcc or busybox:
        plan.packages("gcc", "musl-dev", "binutils")
    if gcc:
        _gcc(plan)
    if busybox:
        _busybox(plan)
