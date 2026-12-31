"""Acquire pinned ARM64 guest tools locally. No system installs, no guest networking."""

import hashlib
from build import compile_static
import tarfile
import urllib.request
from pathlib import Path

from fixture import CACHE

ROOT = CACHE / "osbench"
RT_URL = "https://cdn.kernel.org/pub/linux/utils/rt-tests/rt-tests-2.10.tar.xz"
APK_URL = "https://dl-cdn.alpinelinux.org/alpine/v3.22/community/aarch64/memtester-4.7.1-r0.apk"


def pinned(url, digest):
    path = ROOT / url.rsplit("/", 1)[1]
    if path.is_file():
        data = path.read_bytes()
    else:
        with urllib.request.urlopen(url, timeout=60) as response:
            data = response.read()
    if hashlib.sha256(data).hexdigest() != digest:
        raise ValueError(f"SHA-256 mismatch: {path}")
    if not path.exists():
        path.write_bytes(data)
    return path


def rt_source():
    ROOT.mkdir(exist_ok=True, parents=True)
    return pinned(RT_URL, "1d1184ab0b578a91c586ea9ed0c50e4b42f9f038d5465eae15beb14751e88ba6")


def hackbench(cache, target, emulation):
    root = cache / "osbench"
    root.mkdir(exist_ok=True, parents=True)
    with tarfile.open(rt_source()) as bundle:
        for name in ("src/hackbench/hackbench.c", "COPYING"):
            data = bundle.extractfile("rt-tests-2.10/" + name).read()
            (root / Path(name).name).write_bytes(data)
    # Only the unused IPv4 branch passes sockaddr_in* to sockaddr*.
    compile_static(
        cache,
        root / "hackbench",
        [root / "hackbench.c"],
        target,
        emulation,
        ["-DVERSION=2.10", "-Wno-incompatible-pointer-types"],
    )


def prepare():
    hackbench(CACHE, "aarch64-linux-musl", "aarch64elf")
    apk = pinned(APK_URL, "559d61033caebd3d7a683200062f19529f626d40a0c4ef46752a58a33e9015ce")
    with tarfile.open(apk, ignore_zeros=True) as bundle:
        (ROOT / "memtester").write_bytes(bundle.extractfile("usr/bin/memtester").read())
    for name in ("hackbench", "memtester"):
        data = (ROOT / name).read_bytes()
        if data[:6] != b"\x7fELF\x02\x01" or data[18:20] != b"\xb7\x00":
            raise ValueError(f"invalid ARM64 ELF: {name}")
        print(name, hashlib.sha256(data).hexdigest())


if __name__ == "__main__":
    prepare()
