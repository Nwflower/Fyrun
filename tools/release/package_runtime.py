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
HERE = Path(__file__).resolve().parent
if str(HERE) not in sys.path:
    sys.path.insert(0, str(HERE))

from x86_bundle import stage_x86
from rootstock_bundle import (
    MIXED_LICENSE_EXPR,
    check_agpl_only_source_tree,
    detect_mixed_license_binary,
    stage_rootstock_payload,
)

ROOT = Path(__file__).resolve().parents[2]
RUNTIME_API = "1.0.0"
DEFAULT_CAPS = (
    "native-fullscreen",
    "exit-hotkey",
    "load-state",
    "save-state-on-exit",
    "prefault-limit-mib",
    "arm64-jit",
    "arm64-macos-vmapple",
    "native-img",
    "usb-host",
    "usb-trackpad",
    "wireless-bus",
    "virtio-fs",
)
MAX_GPU_ROM_BYTES = 16 << 20
ARM64_KEXT_BUNDLES = (
    ("Graft-arm64e.kext", "Contents/MacOS/Graft"),
    ("ReimsGraphics.kext", "Contents/MacOS/ReimsGraphics"),
    ("RgfxGate.kext", "Contents/MacOS/RgfxGate"),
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


def _require_nonempty_file(path: Path, label: str) -> Path:
    if not path.is_file():
        raise FileNotFoundError(f"missing {label}: {path}")
    if path.stat().st_size <= 0:
        raise ValueError(f"empty {label}: {path}")
    return path


def _copy_kext_bundle(src_root: Path, dst_root: Path, bundle_name: str, binary_rel: str) -> None:
    _require_nonempty_file(src_root / "Contents" / "Info.plist", f"{bundle_name} Info.plist")
    _require_nonempty_file(src_root / Path(binary_rel), f"{bundle_name} binary")
    for item in sorted(src_root.rglob("*")):
        if item.is_symlink():
            raise ValueError(f"refusing symlink in {bundle_name}: {item}")
        if not item.is_file():
            continue
        rel = item.relative_to(src_root)
        target = dst_root / rel
        target.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(item, target)


def _stage_macos_payload(
    stage: Path,
    *,
    plat: str,
    exe_suffix: str,
    gpu_dll: Path | None,
    gpu_rom: Path | None,
    gpu_compile: Path | None,
    arm64_restore_exe: Path | None,
    arm64_assets_dir: Path | None,
    arm64_graphics_elf: Path | None,
) -> list[str]:
    if gpu_rom is not None and gpu_dll is None:
        raise ValueError("--gpu-rom requires --gpu-dll")
    if arm64_graphics_elf is not None and arm64_assets_dir is None:
        raise ValueError("--arm64-graphics-elf requires --arm64-assets-dir")

    extra_caps: list[str] = []
    if gpu_dll is not None:
        src = _require_nonempty_file(gpu_dll, "reims_vgpu_c.dll")
        shutil.copy2(src, stage / "bin" / "reims_vgpu_c.dll")
    if gpu_rom is not None:
        src = _require_nonempty_file(gpu_rom, "ReimsGraphics.rom")
        if src.stat().st_size > MAX_GPU_ROM_BYTES:
            raise ValueError("ReimsGraphics.rom exceeds 16 MiB")
        share_dir = stage / "share"
        share_dir.mkdir(parents=True, exist_ok=True)
        shutil.copy2(src, share_dir / "ReimsGraphics.rom")
        if plat == "windows-x86_64":
            extra_caps.extend(("x86-macos-q35", "window-file-drop", "win32-unicode-input"))
    if gpu_compile is not None:
        src = _require_nonempty_file(gpu_compile, "reims-vgpu-compile")
        shutil.copy2(src, stage / "bin" / f"reims-vgpu-compile{exe_suffix}")
    if arm64_restore_exe is not None:
        src = _require_nonempty_file(arm64_restore_exe, "reims-restore executable")
        shutil.copy2(src, stage / "bin" / f"reims-restore{exe_suffix}")
    if arm64_assets_dir is not None:
        if not arm64_assets_dir.is_dir():
            raise FileNotFoundError(f"missing ARM64 assets directory: {arm64_assets_dir}")
        elf_src = arm64_graphics_elf if arm64_graphics_elf is not None else (
            arm64_assets_dir / "ReimsGraphics.elf"
        )
        elf_src = _require_nonempty_file(elf_src, "ReimsGraphics.elf")
        arm64_share = stage / "share" / "arm64"
        arm64_share.mkdir(parents=True, exist_ok=True)
        shutil.copy2(elf_src, arm64_share / "ReimsGraphics.elf")
        for bundle_name, binary_rel in ARM64_KEXT_BUNDLES:
            bundle_src = arm64_assets_dir / bundle_name
            if not bundle_src.is_dir():
                bundle_src = arm64_assets_dir / "kexts" / bundle_name
            if not bundle_src.is_dir():
                raise FileNotFoundError(f"missing ARM64 kext bundle {bundle_name} in {arm64_assets_dir}")
            _copy_kext_bundle(bundle_src, arm64_share / bundle_name, bundle_name, binary_rel)
    if (
        plat == "windows-x86_64"
        and gpu_dll is not None
        and arm64_restore_exe is not None
        and arm64_assets_dir is not None
    ):
        extra_caps.append("arm64-macos-restore")
    return extra_caps


def package_runtime(
    binary: Path,
    out_dir: Path,
    *,
    repo_root: Path = ROOT,
    kind: str = "fyrun",
    fmt: str = "zip",
    channel: str = "alpha",
    plat: str | None = None,
    commit: str | None = None,
    full_commit: str | None = None,
    include_source: bool = True,
    gpu_dll: Path | None = None,
    gpu_rom: Path | None = None,
    vgpu_repo: Path | None = None,
    vgpu_commit: str | None = None,
    gpu_compile: Path | None = None,
    arm64_restore_exe: Path | None = None,
    arm64_assets_dir: Path | None = None,
    arm64_graphics_elf: Path | None = None,
    rootstock_bin: Path | None = None,
    rootstock_license: Path | None = None,
    rootstock_version: Path | None = None,
    rootstock_source: str | None = None,
    require_agpl_only: bool = False,
) -> dict:
    if not binary.is_file():
        raise FileNotFoundError(f"missing compiled binary: {binary}")
    if fmt not in {"zip", "tar.zst"}:
        raise ValueError(f"unsupported archive format: {fmt}")
    if require_agpl_only and include_source:
        check_agpl_only_source_tree(repo_root)
    if not commit or not full_commit:
        short_sha, full_sha = git_commit(repo_root)
        commit = commit or short_sha
        full_commit = full_commit or full_sha
    plat = plat or detect_platform()
    exe_suffix = ".exe" if plat.startswith("windows-") else ""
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
        for doc_name in ("LICENSE", "THIRD_PARTY_NOTICES.md"):
            src_doc = repo_root / doc_name
            if src_doc.is_file():
                shutil.copy2(src_doc, stage / doc_name)
        extra_caps = _stage_macos_payload(
            stage,
            plat=plat,
            exe_suffix=exe_suffix,
            gpu_dll=gpu_dll,
            gpu_rom=gpu_rom,
            gpu_compile=gpu_compile,
            arm64_restore_exe=arm64_restore_exe,
            arm64_assets_dir=arm64_assets_dir,
            arm64_graphics_elf=arm64_graphics_elf,
        )
        mixed_license, rs_caps, license_components, rootstock_meta = stage_rootstock_payload(
            stage,
            repo_root,
            binary_has_rootstock=detect_mixed_license_binary(binary),
            require_agpl_only=require_agpl_only,
            rootstock_bin=rootstock_bin,
            rootstock_license=rootstock_license,
            rootstock_version=rootstock_version,
            rootstock_source=rootstock_source,
        )
        extra_caps.extend(rs_caps)
        if gpu_rom is not None:
            if require_agpl_only:
                raise ValueError("x86 graphics drivers require a mixed-license package")
            license_components.append(stage_x86(stage, vgpu_repo, vgpu_commit))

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
            "upstream_repo": "Nwflower/Fyrun",
            "commit": commit,
            "full_commit": full_commit,
            "built_at": datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
            "channel": channel,
            "license": MIXED_LICENSE_EXPR if mixed_license else "AGPL-3.0-only",
            "mixed_license": mixed_license,
            "publisher": "FyRun",
            "origin": "official",
            "capabilities": list(DEFAULT_CAPS) + extra_caps,
            "file_count": len(sha_map),
            "dll_count": dll_count,
            "raw_bytes": raw_bytes,
            "sha256": sha_map,
        }
        if gpu_rom is not None:
            manifest["mixed_license"] = True
            manifest["license"] += " AND (" + license_components[-1]["license"] + ")"
        if include_source:
            manifest["source_package"] = source_name
        if license_components:
            manifest["license_components"] = license_components
        if rootstock_meta is not None:
            manifest["rootstock"] = rootstock_meta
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
        f"{archive_sha}  {archive_name}\n", encoding="utf-8", newline="\n"
    )
    sums = [f"{archive_sha}  {archive_name}"]
    source_path = None
    if include_source:
        source_path = build_source_archive(repo_root, out_dir / source_name, commit)
        sums.append(f"{sha256_file(source_path)}  {source_name}")
    (out_dir / "SHA256SUMS.txt").write_text(
        "\n".join(sums) + "\n", encoding="utf-8", newline="\n"
    )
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
    parser.add_argument("--gpu-compile", type=Path, help="Bundle the reims-vgpu-compile pipeline helper")
    parser.add_argument("--format", dest="fmt", default="zip", choices=("zip", "tar.zst"))
    parser.add_argument("--channel", default="alpha", choices=("alpha", "stable"))
    parser.add_argument("--platform", dest="plat", default=None)
    parser.add_argument("--gpu-dll", "--gpu-dylib", type=Path, default=None, help="Path to reims_vgpu_c.dll")
    parser.add_argument("--vgpu-repo", type=Path, help="Local reims-go/reims-vgpu Git repository")
    parser.add_argument("--vgpu-commit", help="Full clean commit stamped into --gpu-dll")
    parser.add_argument("--gpu-rom", type=Path, default=None, help="Path to ReimsGraphics.rom")
    parser.add_argument(
        "--arm64-restore-exe",
        type=Path,
        default=None,
        help="Path to reims-restore helper executable",
    )
    parser.add_argument(
        "--arm64-assets-dir",
        type=Path,
        default=None,
        help="Directory holding ARM64e kexts (and ReimsGraphics.elf unless --arm64-graphics-elf is set)",
    )
    parser.add_argument(
        "--arm64-graphics-elf",
        type=Path,
        default=None,
        help="Optional override path to ReimsGraphics.elf when stored outside --arm64-assets-dir",
    )
    parser.add_argument("--rootstock-bin", type=Path, default=None, help="Path to rootstock.bin image")
    parser.add_argument(
        "--rootstock-license",
        type=Path,
        default=None,
        help="Rootstock LICENSE file or directory (required with --rootstock-bin)",
    )
    parser.add_argument(
        "--rootstock-version",
        type=Path,
        default=None,
        help="Rootstock VERSION file containing version and 40-char commit (required with --rootstock-bin)",
    )
    parser.add_argument(
        "--rootstock-source",
        default=None,
        help="Corresponding source URL or archive reference for rootstock.bin (required with --rootstock-bin)",
    )
    parser.add_argument(
        "--require-agpl-only",
        action="store_true",
        help="Refuse mixed-license binaries or Rootstock payloads",
    )
    parser.add_argument("--no-source", action="store_true")
    args = parser.parse_args(argv)
    result = package_runtime(
        args.binary,
        args.out_dir,
        kind=args.kind,
        gpu_compile=args.gpu_compile,
        fmt=args.fmt,
        channel=args.channel,
        plat=args.plat,
        include_source=not args.no_source,
        gpu_dll=args.gpu_dll,
        gpu_rom=args.gpu_rom,
        vgpu_repo=args.vgpu_repo,
        vgpu_commit=args.vgpu_commit,
        arm64_restore_exe=args.arm64_restore_exe,
        arm64_assets_dir=args.arm64_assets_dir,
        arm64_graphics_elf=args.arm64_graphics_elf,
        rootstock_bin=args.rootstock_bin,
        rootstock_license=args.rootstock_license,
        rootstock_version=args.rootstock_version,
        rootstock_source=args.rootstock_source,
        require_agpl_only=args.require_agpl_only,
    )
    print(json.dumps({"archive": result["archive"], "sha256": result["archive_sha256"]}))
    return 0


if __name__ == "__main__":
    sys.exit(main())
