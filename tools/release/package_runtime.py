#!/usr/bin/env python3
"""Package a portable FyRun runtime archive compatible with Reims-Go."""
import argparse
import hashlib
import json
import os
import platform
import shutil
import subprocess
import sys
import tarfile
import tempfile
import zipfile
from datetime import datetime, timezone
from pathlib import Path

sys.dont_write_bytecode = True

ROOT = Path(__file__).resolve().parents[2]
RUNTIME_API = "1.0.0"
DEFAULT_CAPS = (
    "native-fullscreen",
    "exit-hotkey",
    "load-state",
    "save-state-on-exit",
    "prefault-limit-mib",
    "arm64-jit",
    "native-img",
    "usb-host",
    "usb-trackpad",
    "wireless-bus",
    "virtio-fs",
)


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as stream:
        for chunk in iter(lambda: stream.read(1 << 20), b""):
            digest.update(chunk)
    return digest.hexdigest()


def detect_platform() -> str:
    sys_name = platform.system().lower()
    machine = platform.machine().lower()
    arch = "x86_64" if machine in {"amd64", "x86_64"} else machine
    if sys_name == "windows":
        return f"windows-{arch}"
    if sys_name == "linux":
        return f"linux-{arch}"
    return f"{sys_name}-{arch}"


def git_commit(repo_root: Path) -> tuple[str, str]:
    full = subprocess.check_output(
        ["git", "rev-parse", "HEAD"], cwd=repo_root, text=True, timeout=15
    ).strip()
    return full[:7], full


def build_source_archive(repo_root: Path, out_path: Path, commit: str) -> Path:
    subprocess.run(
        ["git", "archive", "--format=tar.gz", f"--prefix=fyrun-src-{commit}/", "-o", str(out_path), "HEAD"],
        cwd=repo_root,
        check=True,
        timeout=120,
    )
    return out_path


def write_zip_archive(stage_dir: Path, archive_path: Path, root_name: str) -> None:
    with zipfile.ZipFile(archive_path, "w", compression=zipfile.ZIP_DEFLATED, compresslevel=9) as zf:
        for item in sorted(stage_dir.rglob("*")):
            if item.is_file():
                arc = f"{root_name}/{item.relative_to(stage_dir).as_posix()}"
                zf.write(item, arcname=arc)


def write_tar_zst_archive(stage_dir: Path, archive_path: Path, root_name: str) -> None:
    zstd = shutil.which("zstd")
    if not zstd:
        raise RuntimeError("zstd executable not found on PATH; use --format zip or install zstd")
    with tempfile.NamedTemporaryFile(suffix=".tar", delete=False) as tmp:
        tar_path = Path(tmp.name)
    try:
        with tarfile.open(tar_path, "w") as tf:
            for item in sorted(stage_dir.rglob("*")):
                if item.is_file():
                    arc = f"{root_name}/{item.relative_to(stage_dir).as_posix()}"
                    tf.add(item, arcname=arc)
        subprocess.run([zstd, "-q", "-19", "-f", str(tar_path), "-o", str(archive_path)], check=True)
    finally:
        if tar_path.exists():
            tar_path.unlink()


def package_runtime(
    binary: Path,
    out_dir: Path,
    *,
    repo_root: Path = ROOT,
    kind: str = "fyrun",
    gpu_dylib: Path | None = None,
    gpu_rom: Path | None = None,
    gpu_compile: Path | None = None,
    fmt: str = "zip",
    channel: str = "alpha",
    plat: str | None = None,
    commit: str | None = None,
    full_commit: str | None = None,
    include_source: bool = True,
) -> dict:
    if not binary.is_file():
        raise FileNotFoundError(f"missing compiled binary: {binary}")
    if fmt not in {"zip", "tar.zst"}:
        raise ValueError(f"unsupported archive format: {fmt}")
    if not commit or not full_commit:
        short_sha, full_sha = git_commit(repo_root)
        commit = commit or short_sha
        full_commit = full_commit or full_sha
    plat = plat or detect_platform()
    exe_suffix = ".exe" if plat.startswith("windows-") else ""
    assets = {
        "bin/reims_vgpu_c.dll": gpu_dylib,
        f"bin/reims-vgpu-compile{exe_suffix}": gpu_compile,
        "share/ReimsGraphics.rom": gpu_rom,
    }
    capabilities = list(DEFAULT_CAPS)
    for name, src in assets.items():
        if src is None:
            continue
        if not src.is_file():
            raise FileNotFoundError(f"missing GPU asset for {name}: {src}")
        size = src.stat().st_size
        if not size or (name.endswith(".rom") and size > 16 << 20):
            raise ValueError(f"invalid GPU asset size for {name}: {src}")
    if plat == "windows-x86_64" and gpu_dylib and gpu_rom:
        capabilities.extend(("x86-macos-q35", "window-file-drop", "win32-unicode-input"))
    out_dir.mkdir(parents=True, exist_ok=True)
    source_name = f"fyrun-src-{commit}.tar.gz"
    bundle_name = f"fyrun-runtime-{plat}-{commit}"
    archive_name = f"{bundle_name}.{fmt}"

    with tempfile.TemporaryDirectory(prefix="fyrun-pkg-") as tmp:
        stage = Path(tmp) / bundle_name
        bin_dir = stage / "bin"
        bin_dir.mkdir(parents=True, exist_ok=True)
        shutil.copy2(binary, bin_dir / f"fyrun{exe_suffix}")
        if kind == "reims-vmm":
            shutil.copy2(binary, bin_dir / f"reims-vmm{exe_suffix}")
        for name, src in assets.items():
            if src is not None:
                (stage / name).parent.mkdir(exist_ok=True)
                shutil.copy2(src, stage / name)
        for doc_name in ("LICENSE", "THIRD_PARTY_NOTICES.md"):
            src_doc = repo_root / doc_name
            if src_doc.is_file():
                shutil.copy2(src_doc, stage / doc_name)

        sha_map = {}
        raw_bytes = 0
        dll_count = 0
        for item in sorted(stage.rglob("*")):
            if item.is_file():
                rel = item.relative_to(stage).as_posix()
                sha_map[rel] = sha256_file(item)
                raw_bytes += item.stat().st_size
                if item.suffix.lower() in {".dll", ".so", ".dylib"}:
                    dll_count += 1

        manifest = {
            "schema_version": 2,
            "name": "FyRun",
            "kind": kind,
            "runtime_api": RUNTIME_API,
            "platform": plat,
            "upstream_repo": "reims-go/fyrun",
            "commit": commit,
            "full_commit": full_commit,
            "built_at": datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
            "channel": channel,
            "license": "AGPL-3.0-only",
            "publisher": "FyRun",
            "origin": "official",
            "source_package": source_name,
            "capabilities": capabilities,
            "file_count": len(sha_map),
            "dll_count": dll_count,
            "raw_bytes": raw_bytes,
            "sha256": sha_map,
        }
        (stage / "manifest.json").write_text(
            json.dumps(manifest, indent=2, sort_keys=False) + "\n", encoding="utf-8"
        )

        archive_path = out_dir / archive_name
        if fmt == "zip":
            write_zip_archive(stage, archive_path, bundle_name)
        else:
            write_tar_zst_archive(stage, archive_path, bundle_name)

    archive_sha = sha256_file(archive_path)
    (out_dir / f"{archive_name}.sha256").write_text(
        f"{archive_sha}  {archive_name}\n", encoding="utf-8"
    )
    sums = [f"{archive_sha}  {archive_name}"]
    source_path = None
    if include_source:
        source_path = build_source_archive(repo_root, out_dir / source_name, commit)
        sums.append(f"{sha256_file(source_path)}  {source_name}")
    (out_dir / "SHA256SUMS.txt").write_text("\n".join(sums) + "\n", encoding="utf-8")
    return {
        "archive": str(archive_path),
        "archive_sha256": archive_sha,
        "source": str(source_path) if source_path else None,
        "sums": str(out_dir / "SHA256SUMS.txt"),
        "manifest": manifest,
    }


def main(argv=None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", required=True, type=Path, help="Compiled fyrun executable")
    parser.add_argument("--out-dir", required=True, type=Path, help="Output directory")
    parser.add_argument("--kind", default="fyrun", choices=("reims-vmm", "fyrun"))
    parser.add_argument("--gpu-dylib", type=Path, help="Bundle the Windows reims_vgpu_c DLL")
    parser.add_argument("--gpu-rom", type=Path, help="Bundle the ReimsGraphics PCI option ROM")
    parser.add_argument("--gpu-compile", type=Path, help="Bundle the reims-vgpu-compile pipeline helper")
    parser.add_argument("--format", dest="fmt", default="zip", choices=("zip", "tar.zst"))
    parser.add_argument("--channel", default="alpha", choices=("alpha", "stable"))
    parser.add_argument("--platform", dest="plat", default=None)
    parser.add_argument("--no-source", action="store_true")
    args = parser.parse_args(argv)
    result = package_runtime(
        args.binary,
        args.out_dir,
        kind=args.kind,
        gpu_dylib=args.gpu_dylib,
        gpu_rom=args.gpu_rom,
        gpu_compile=args.gpu_compile,
        fmt=args.fmt,
        channel=args.channel,
        plat=args.plat,
        include_source=not args.no_source,
    )
    print(json.dumps({"archive": result["archive"], "sha256": result["archive_sha256"]}))
    return 0


if __name__ == "__main__":
    sys.exit(main())
