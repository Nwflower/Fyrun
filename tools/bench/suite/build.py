"""Build guest binaries from verified Alpine development packages and SQLite sources."""

import subprocess as sp
import tarfile
import zipfile

from fixture import digest, load, HERE, CACHE
from toolchain import llvm


def compile_static(out, dest, sources, target, emulation, flags=()):
    sysroot = out / "sys"
    lib = sysroot / "usr/lib"
    objects = []
    for src in sources:
        obj = src.with_suffix(".o")
        # Preserve the original ARM SQLite __FILE__ and omit the host checkout path.
        cwd = out.parent if src.parent == out else src.parent
        sp.run(
            [
                llvm("clang"),
                f"--target={target}",
                f"--sysroot={sysroot}",
                "-O2",
                *flags,
                "-c",
                src.relative_to(cwd).as_posix(),
                "-o",
                obj,
            ],
            cwd=cwd,
            check=True,
        )
        objects.append(obj)
    sp.run(
        [
            llvm("ld.lld"),
            "-m",
            emulation,
            "-static",
            "-o",
            dest,
            lib / "crt1.o",
            *objects,
            lib / "libc.a",
            next(lib.rglob("libgcc.a")),
        ],
        check=True,
    )


def prepare(out, packages, target, emulation):
    for file, names in [("sqlite", ["test/speedtest1.c"]), ("amalgam", ["sqlite3.c", "sqlite3.h"])]:
        with zipfile.ZipFile(out / (file + ".zip")) as z:
            for name in names:
                src = next(n for n in z.namelist() if n.endswith("/" + name))
                (out / name.split("/")[-1]).write_bytes(z.read(src))
    for pkg in ["musl-dev", "gcc"]:
        with tarfile.open(out / (pkg + "-" + packages[pkg]["V"] + ".apk"), ignore_zeros=True) as f:
            for m in f:
                if m.isfile() and (
                    m.name.startswith("usr/include/")
                    or m.name.endswith(("/libgcc.a", "/crt1.o", "/libc.a"))
                ):
                    p = out / "sys" / m.name
                    if not p.resolve().is_relative_to((out / "sys").resolve()):
                        raise ValueError(m.name)
                    p.parent.mkdir(exist_ok=True, parents=True)
                    p.write_bytes(f.extractfile(m).read())
    compile_static(
        out, out / "speedtest", [out / "speedtest1.c", out / "sqlite3.c"], target, emulation
    )


if __name__ == "__main__":
    packages = load(HERE / "packages.lock.json")
    for name, (_, expected) in load(HERE / "sources.lock.json").items():
        if digest(CACHE / name) != expected:
            raise ValueError(name)
    for pkg in packages.values():
        path = CACHE / (pkg["P"] + "-" + pkg["V"] + ".apk")
        if digest(path) != pkg["sha256"]:
            raise ValueError(path)
    prepare(CACHE, packages, "aarch64-linux-musl", "aarch64elf")
