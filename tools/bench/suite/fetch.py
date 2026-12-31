"""Fetch Alpine guest packages into a private, locked cache. Never install on host."""

import base64
import concurrent.futures
import hashlib
import io
import json
import tarfile
import urllib.request
import zlib
from fixture import CACHE, HERE, atomic, VIRT_HASH, sha
from urllib.parse import quote

BASE = "https://dl-cdn.alpinelinux.org/alpine/v3.22/main/aarch64/"


def fetch(url, path, expected=None):
    if not path.is_file():
        if path.suffix == ".whl":
            metadata = json.load(
                urllib.request.urlopen(
                    "https://pypi.org/pypi/pyperformance/1.12.0/json", timeout=30
                )
            )
            url = next(item["url"] for item in metadata["urls"] if item["filename"] == path.name)
        data = urllib.request.urlopen(url, timeout=150).read()
        if expected and hashlib.sha256(data).hexdigest() != expected:
            raise ValueError(path)
        path.write_bytes(data)
    data = path.read_bytes()
    if expected and hashlib.sha256(data).hexdigest() != expected:
        raise ValueError(path)
    return data


def unpack(data):
    part = zlib.decompressobj(31)
    return part.decompress(data), part.unused_data


def download(p):
    name = p["P"] + "-" + p["V"] + ".apk"
    path = CACHE / name
    data = fetch(BASE + quote(name), path, p.get("sha256"))
    _, control = unpack(data)
    metadata, body = unpack(control)
    checksum = hashlib.sha1(control[: len(control) - len(body)]).digest()
    if checksum != base64.b64decode(p["C"][2:]):
        raise ValueError("index mismatch " + name)
    with tarfile.open(fileobj=io.BytesIO(metadata)) as t:
        if (
            b"datahash = " + hashlib.sha256(body).hexdigest().encode()
            not in t.extractfile(".PKGINFO").read()
        ):
            raise ValueError(name)
    print(name, flush=True)
    return {k: p[k] for k in ["P", "V", "C"]} | dict(sha256=hashlib.sha256(data).hexdigest())


if __name__ == "__main__":
    CACHE.mkdir(exist_ok=True, parents=True)
    lock = HERE / "packages.lock.json"
    pkgs = json.loads(lock.read_text())
    with concurrent.futures.ThreadPoolExecutor(5) as pool:
        list(pool.map(download, pkgs.values()))
    for name, (url, h) in json.loads((HERE / "sources.lock.json").read_text()).items():
        fetch(url, CACHE / name, h)

    # Alpine ships a PE zboot wrapper around the flat ARM64 kernel.
    raw = (CACHE / "vmlinuz-virt").read_bytes()
    image = zlib.decompress(raw[raw.index(b"\x1f\x8b\x08") :], 31)
    if sha(image) != VIRT_HASH:
        raise ValueError("unexpected Alpine virt kernel")
    atomic(CACHE / "Image-virt", image)
