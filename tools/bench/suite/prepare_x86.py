"""Prepare the single-vCPU WHP Linux Quick suite in a separate cache."""

import shutil
import subprocess
import tarfile
from urllib.parse import quote

import build
import prepare_dynamic
import prepare_osbench
import prepare_vmemory
from fetch import fetch
from fixture import CACHE, HERE, atomic, digest, load, save
from prepare_numerics import X86_ADAPTER
from toolchain import llvm

BASE = "https://dl-cdn.alpinelinux.org/alpine/v3.22/"
OUT = CACHE / "x86_64"
TARGET = "x86_64-linux-musl"
EMU = "elf_x86_64"


def blas(apks):
    root = OUT / "numerics"
    loader = "lib/ld-musl-x86_64.so.1"
    for pkg, member, name in [
        ("musl", loader, "libc.so"),
        ("openblas", "usr/lib/libopenblasp-r0.3.28.so", "libopenblas.so.3"),
        ("openblas-dev", "usr/include/cblas.h", "cblas.h"),
        ("openblas-dev", "usr/include/openblas_config.h", "openblas_config.h"),
    ]:
        with tarfile.open(apks[pkg], ignore_zeros=True) as arc:
            atomic(root / name, arc.extractfile(member).read())
    atomic(root / "bridge.c", X86_ADAPTER.encode())
    sysroot = OUT / "sys"
    subprocess.run(
        [
            llvm("clang"),
            f"--target={TARGET}",
            f"--sysroot={sysroot}",
            "-O2",
            "-c",
            "bridge.c",
            "-o",
            "bridge.o",
        ],
        cwd=root,
        check=True,
    )
    subprocess.run(
        [
            llvm("ld.lld"),
            "-m",
            EMU,
            "--dynamic-linker=/" + loader,
            "-o",
            "sgemm",
            sysroot / "usr/lib/crt1.o",
            "bridge.o",
            "libopenblas.so.3",
            "libc.so",
        ],
        cwd=root,
        check=True,
    )
    save(
        root / "manifest.json",
        dict(target=TARGET, files={name: digest(root / name) for name in ("bridge.c", "sgemm")}),
    )


def prepare():
    OUT.mkdir(parents=True, exist_ok=True)
    lock = load(HERE / "x86_64.lock.json")
    for name, expected in lock["boot"].items():
        fetch(BASE + "releases/x86_64/netboot/" + name, OUT / name, expected)
    apks = {}
    for pkg, info in lock["packages"].items():
        name = pkg + "-" + info["V"] + ".apk"
        apks[pkg] = OUT / name
        fetch(BASE + info["repo"] + "/x86_64/" + quote(name), apks[pkg], info["sha256"])
    sources = load(HERE / "sources.lock.json")
    for name in ("sqlite.zip", "amalgam.zip"):
        url, expected = sources[name]
        fetch(url, CACHE / name, expected)
        shutil.copyfile(CACHE / name, OUT / name)
    build.prepare(OUT, lock["packages"], TARGET, EMU)
    prepare_osbench.hackbench(OUT, TARGET, EMU)
    prepare_vmemory.prepare(OUT, TARGET, EMU)
    prepare_dynamic.prepare(OUT / "dynamic", include_apk=False)
    blas(apks)
