"""Fetch the pinned AWFY Lua files and optionally the ARM64 LuaJIT package."""

from fixture import CACHE as GUEST_CACHE
from urllib.request import urlopen
import hashlib
import json

from workloads.dynamic import APK_URL, REV, LOCK, verified

CACHE = GUEST_CACHE / "dynamic"


def prepare(folder=CACHE, *, include_apk=True):
    folder.mkdir(exist_ok=True, parents=True)
    manifest = {}
    for name, digest in LOCK.items():
        if not include_apk and name == "luajit.apk":
            continue
        url = (
            APK_URL
            if name == "luajit.apk"
            else f"https://raw.githubusercontent.com/smarr/are-we-fast-yet/{REV}/benchmarks/Lua/{name}"
        )
        path = folder / name
        if not path.exists():
            with urlopen(url, timeout=60) as fp:
                data = fp.read()
            if hashlib.sha256(data).hexdigest() != digest:
                raise ValueError("download checksum mismatch " + name)
            path.write_bytes(data)
        verified(folder, name)
        manifest[name] = {"url": url, "sha256": digest}
    (folder / "manifest.json").write_text(json.dumps(manifest, indent=2) + "\n", encoding="utf8")


if __name__ == "__main__":
    prepare()
