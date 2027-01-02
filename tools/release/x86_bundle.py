"""Stage the three OpenCore graphics bundles from the host DLL's exact Git tree."""
import hashlib
import re
import subprocess
import tomllib
from pathlib import Path

NAMES = ("Graft", "ReimsGraphics", "RgfxGate")
LICENSE = "GPL-2.0-or-later OR LGPL-3.0-or-later"


def stage_x86(stage: Path, repo: Path | None, commit: str | None) -> dict:
    if not repo or not commit or not re.fullmatch("[0-9a-f]{40}", commit):
        raise ValueError("--gpu-rom requires --vgpu-repo and the full --vgpu-commit of the DLL")
    dll = (stage / "bin/reims_vgpu_c.dll").read_bytes()
    stamp = commit.encode("ascii")
    if stamp not in dll or stamp + b"-dirty" in dll:
        raise ValueError("GPU DLL missing matching clean build stamp for " + commit)

    def blob(path):
        # Use committed bytes even if the checkout is at a later revision or uses CRLF.
        data = subprocess.check_output(
            ["git", "cat-file", "blob", f"{commit}:{path}"], cwd=repo, timeout=30
        )
        if not data:
            raise ValueError(f"empty reims-vgpu file: {path}")
        return data

    dest = stage / "share/x86"
    dest.mkdir(parents=True)
    raw = blob("guest/prebuilt/set.toml").decode("utf-8")
    header, *blocks = re.split(r"(?m)^\[\[kext\]\]$", raw)
    selected = [b for b in blocks if tomllib.loads(b)["BundlePath"] in {n + ".kext" for n in NAMES}]
    subset = header + "".join("[[kext]]" + b for b in selected)
    spec = tomllib.loads(subset)
    if spec["format"] != 1 or len(selected) != len(NAMES):
        raise ValueError("incomplete x86 graphics set.toml")
    for name, entry in zip(NAMES, spec["kext"]):
        expected = dict(BundlePath=name + ".kext", Arch="x86_64", MinKernel="20.0.0",
                        MaxKernel="", ExecutablePath="Contents/MacOS/" + name,
                        PlistPath="Contents/Info.plist")
        if any(entry.get(k) != v for k, v in expected.items()):
            raise ValueError(f"unexpected x86 graphics entry or load order: {name}")
        for key in ("ExecutablePath", "PlistPath"):
            rel = entry["BundlePath"] + "/" + entry[key]
            data = blob("guest/prebuilt/" + rel)
            if key == "ExecutablePath" and hashlib.sha256(data).hexdigest() != entry["sha256"]:
                raise ValueError(f"x86 graphics SHA-256 mismatch: {name}")
            (dest / rel).parent.mkdir(parents=True, exist_ok=True)
            (dest / rel).write_bytes(data)
    (dest / "set.toml").write_bytes(subset.encode("utf-8"))
    for path in ("LICENSE", "guest/graft/LICENSE", "LICENSES/GPL-2.0-or-later.txt",
                 "LICENSES/GPL-3.0-or-later.txt", "LICENSES/LGPL-3.0-or-later.txt"):
        (dest / path).parent.mkdir(parents=True, exist_ok=True)
        (dest / path).write_bytes(blob(path))
    source = f"https://github.com/reims-go/reims-vgpu/tree/{commit}"
    (dest / "SOURCE.txt").write_bytes((
        f"reims-vgpu (host DLL and guest/prebuilt x86 graphics subset)\n{source}\n"
        f"Graft source and notice: {source}/guest/graft\n{LICENSE}\n"
        "set.toml excludes wireless drivers. See manifest.json for all file hashes.\n"
    ).encode("utf-8"))
    return dict(name="reims-vgpu-x86", license=LICENSE, notice="share/x86/LICENSE",
                provenance="share/x86/SOURCE.txt", source=source)
