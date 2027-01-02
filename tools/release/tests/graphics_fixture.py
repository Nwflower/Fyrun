"""Build a local mock Git tree for x86 guest packaging tests."""
import hashlib
import subprocess


def graphics_repo(root, dll, *, corrupt=False):
    repo = root / "vgpu"
    repo.mkdir()
    def git(*args):
        return subprocess.check_output(["git", *args], cwd=repo).decode().strip()

    git("init", "-q")
    for rel in ("LICENSE", "guest/graft/LICENSE", "LICENSES/GPL-2.0-or-later.txt",
                "LICENSES/GPL-3.0-or-later.txt", "LICENSES/LGPL-3.0-or-later.txt"):
        (repo / rel).parent.mkdir(parents=True, exist_ok=True)
        (repo / rel).write_bytes(b"license")
    base = repo / "guest/prebuilt"
    entries = ["# one [[kext]] per entry", "format = 1"]
    for name in ("Graft", "ReimsGraphics", "RgfxGate", "ReimsWlan"):
        contents = base / (name + ".kext") / "Contents"
        (contents / "MacOS").mkdir(parents=True)
        (contents / "Info.plist").write_bytes(b"plist")
        (contents / "MacOS" / name).write_bytes(b"wrong" if corrupt else b"binary")
        entries.extend(["[[kext]]", f'BundlePath = "{name}.kext"', 'Arch = "x86_64"',
                        'MinKernel = "20.0.0"', 'MaxKernel = ""', 'PlistPath = "Contents/Info.plist"',
                        f'ExecutablePath = "Contents/MacOS/{name}"',
                        'sha256 = "' + hashlib.sha256(b"binary").hexdigest() + '"'])
    (base / "set.toml").write_text("\n".join(entries))
    git("add", ".")
    git("-c", "user.email=test@example.com", "-c", "user.name=test", "commit", "--no-gpg-sign", "-qm", "set")
    commit = git("rev-parse", "HEAD")
    dll.write_bytes(commit.encode())
    return repo, commit
