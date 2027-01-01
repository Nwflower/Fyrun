"""Unit tests for the FyRun portable runtime packager."""
import hashlib
import json
import sys
import tempfile
import unittest
import zipfile
from unittest.mock import patch
from pathlib import Path

HERE = Path(__file__).resolve().parents[1]
if str(HERE) not in sys.path:
    sys.path.insert(0, str(HERE))

import package_runtime


class PackageRuntimeTests(unittest.TestCase):
    def test_zip_package_satisfies_reims_go_contract(self):
        with tempfile.TemporaryDirectory(prefix="fyrun-pkg-test-") as tmp:
            root = Path(tmp)
            fake_bin = root / "fyrun.exe"
            fake_bin.write_bytes(b"FAKE-FYRUN-BINARY-PAYLOAD")
            out_dir = root / "dist"
            res = package_runtime.package_runtime(
                fake_bin,
                out_dir,
                repo_root=package_runtime.ROOT,
                kind="reims-vmm",
                fmt="zip",
                channel="alpha",
                plat="windows-x86_64",
                commit="abc1234",
                full_commit="abc1234" + "0" * 33,
                include_source=False,
            )
            archive = Path(res["archive"])
            self.assertTrue(archive.is_file())
            sidecar = out_dir / f"{archive.name}.sha256"
            self.assertTrue(sidecar.is_file())
            self.assertIn(res["archive_sha256"], sidecar.read_text(encoding="utf-8"))
            sums = (out_dir / "SHA256SUMS.txt").read_text(encoding="utf-8")
            self.assertIn(archive.name, sums)

            with zipfile.ZipFile(archive, "r") as zf:
                names = set(zf.namelist())
                prefix = "fyrun-runtime-windows-x86_64-abc1234"
                self.assertIn(f"{prefix}/manifest.json", names)
                self.assertIn(f"{prefix}/bin/fyrun.exe", names)
                self.assertIn(f"{prefix}/bin/reims-vmm.exe", names)
                self.assertIn(f"{prefix}/LICENSE", names)
                self.assertIn(f"{prefix}/THIRD_PARTY_NOTICES.md", names)
                manifest = json.loads(zf.read(f"{prefix}/manifest.json").decode("utf-8"))
                self.assertEqual(manifest["kind"], "reims-vmm")
                self.assertEqual(manifest["runtime_api"], "1.0.0")
                self.assertEqual(manifest["license"], "AGPL-3.0-only")
                self.assertEqual(manifest["dll_count"], 0)
                self.assertIn("arm64-macos-vmapple", manifest["capabilities"])
                self.assertTrue(manifest["source_package"].endswith(".tar.gz"))
                self.assertEqual(
                    manifest["sha256"]["bin/reims-vmm.exe"],
                    manifest["sha256"]["bin/fyrun.exe"],
                )

    def test_fyrun_kind_omits_legacy_alias_binary(self):
        with tempfile.TemporaryDirectory(prefix="fyrun-pkg-test-") as tmp:
            root = Path(tmp)
            fake_bin = root / "fyrun"
            fake_bin.write_bytes(b"FAKE-LINUX-ELF")
            out_dir = root / "dist"
            res = package_runtime.package_runtime(
                fake_bin,
                out_dir,
                repo_root=package_runtime.ROOT,
                fmt="zip",
                plat="linux-x86_64",
                commit="def5678",
                full_commit="def5678" + "1" * 33,
                include_source=False,
            )
            with zipfile.ZipFile(res["archive"], "r") as zf:
                names = set(zf.namelist())
                prefix = "fyrun-runtime-linux-x86_64-def5678"
                self.assertIn(f"{prefix}/bin/fyrun", names)
                self.assertNotIn(f"{prefix}/bin/reims-vmm", names)
                self.assertEqual(res["manifest"]["kind"], "fyrun")
                self.assertNotIn("x86-macos-q35", res["manifest"]["capabilities"])
                self.assertNotIn("share/ReimsGraphics.rom", res["manifest"]["sha256"])

    def test_windows_gpu_bundle_cli(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            binary, dll, rom = (root / name for name in ("engine", "library", "graphics"))
            binary.write_bytes(b"engine")
            dll.write_bytes(b"driver")
            rom.write_bytes(b"rom")
            args = [
                "--binary", str(binary), "--out-dir", tmp, "--no-source",
                "--platform", "windows-x86_64", "--gpu-dylib", str(dll), "--gpu-rom", str(rom),
            ]
            with patch.object(package_runtime, "git_commit", return_value=("abcd123", "a" * 40)):
                self.assertEqual(package_runtime.main(args), 0)
            archive = next(root.glob("*.zip"))
            with zipfile.ZipFile(archive) as zf:
                manifest = json.loads(zf.read(f"{archive.stem}/manifest.json"))
                self.assertEqual(manifest["kind"], "fyrun")
                self.assertIn("x86-macos-q35", manifest["capabilities"])
                self.assertEqual(manifest["dll_count"], 1)
                self.assertNotIn("bin/reims-vmm.exe", manifest["sha256"])
                for name, src in [("bin/reims_vgpu_c.dll", dll), ("share/ReimsGraphics.rom", rom)]:
                    data = zf.read(f"{archive.stem}/{name}")
                    self.assertEqual(data, src.read_bytes())
                    self.assertEqual(manifest["sha256"][name], hashlib.sha256(data).hexdigest())

    def test_partial_gpu_package_does_not_claim_macos(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            binary = root / "engine"
            binary.write_bytes(b"engine")
            opts = dict(plat="windows-x86_64", commit="abc1234", full_commit="a" * 40, include_source=False)
            with self.assertRaises(ValueError):
                package_runtime.package_runtime(binary, root, gpu_rom=binary, **opts)
            res = package_runtime.package_runtime(binary, root, gpu_dll=binary, gpu_compile=binary, **opts)
            self.assertIn("bin/reims-vgpu-compile.exe", res["manifest"]["sha256"])
            self.assertNotIn("x86-macos-q35", res["manifest"]["capabilities"])
            with self.assertRaises(FileNotFoundError):
                package_runtime.package_runtime(binary, root, gpu_dll=root / "missing", **opts)

    def test_windows_fyrun_bundles_arm64_restore_and_graphics_assets(self):
        with tempfile.TemporaryDirectory(prefix="fyrun-pkg-arm64-") as tmp:
            root = Path(tmp)
            fake_bin = root / "fyrun.exe"
            fake_bin.write_bytes(b"FAKE-FYRUN")
            gpu_dll = root / "reims_vgpu_c.dll"
            gpu_dll.write_bytes(b"FAKE-VGPU-DLL")
            gpu_rom = root / "ReimsGraphics.rom"
            gpu_rom.write_bytes(b"FAKE-ROM")
            restore_exe = root / "reims-restore.exe"
            restore_exe.write_bytes(b"FAKE-RESTORE-EXE")
            graphics_elf = root / "ReimsGraphics.elf"
            graphics_elf.write_bytes(b"\x7fELF-FAKE-GRAPHICS")
            assets_dir = root / "prebuilt-arm64e"
            for bundle_name, binary_rel in package_runtime.ARM64_KEXT_BUNDLES:
                bdir = assets_dir / bundle_name
                (bdir / "Contents" / "MacOS").mkdir(parents=True, exist_ok=True)
                (bdir / "Contents" / "Info.plist").write_text("<plist/>", encoding="utf-8")
                (bdir / Path(binary_rel)).write_bytes(b"MACHO-ARM64E")

            out_dir = root / "dist"
            res = package_runtime.package_runtime(
                fake_bin,
                out_dir,
                repo_root=package_runtime.ROOT,
                kind="fyrun",
                fmt="zip",
                plat="windows-x86_64",
                commit="1234abc",
                full_commit="1234abc" + "0" * 33,
                include_source=False,
                gpu_dll=gpu_dll,
                gpu_rom=gpu_rom,
                arm64_restore_exe=restore_exe,
                arm64_assets_dir=assets_dir,
                arm64_graphics_elf=graphics_elf,
            )
            with zipfile.ZipFile(res["archive"], "r") as zf:
                names = set(zf.namelist())
                prefix = "fyrun-runtime-windows-x86_64-1234abc"
                expected_rels = (
                    "bin/fyrun.exe",
                    "bin/reims_vgpu_c.dll",
                    "bin/reims-restore.exe",
                    "share/ReimsGraphics.rom",
                    "share/arm64/ReimsGraphics.elf",
                    "share/arm64/Graft-arm64e.kext/Contents/Info.plist",
                    "share/arm64/Graft-arm64e.kext/Contents/MacOS/Graft",
                    "share/arm64/ReimsGraphics.kext/Contents/Info.plist",
                    "share/arm64/ReimsGraphics.kext/Contents/MacOS/ReimsGraphics",
                    "share/arm64/RgfxGate.kext/Contents/Info.plist",
                    "share/arm64/RgfxGate.kext/Contents/MacOS/RgfxGate",
                )
                manifest = json.loads(zf.read(f"{prefix}/manifest.json").decode("utf-8"))
                for rel in expected_rels:
                    self.assertIn(f"{prefix}/{rel}", names)
                    self.assertIn(rel, manifest["sha256"])
                self.assertEqual(manifest["kind"], "fyrun")
                self.assertEqual(manifest["dll_count"], 1)
                self.assertIn("x86-macos-q35", manifest["capabilities"])
                self.assertIn("arm64-macos-vmapple", manifest["capabilities"])
                self.assertIn("arm64-macos-restore", manifest["capabilities"])

    def test_windows_fyrun_rejects_incomplete_arm64_assets(self):
        with tempfile.TemporaryDirectory(prefix="fyrun-pkg-bad-") as tmp:
            root = Path(tmp)
            fake_bin = root / "fyrun.exe"
            fake_bin.write_bytes(b"FAKE-FYRUN")
            bad_assets = root / "bad-assets"
            bad_assets.mkdir()
            (bad_assets / "ReimsGraphics.elf").write_bytes(b"\x7fELF")
            with self.assertRaises(FileNotFoundError):
                package_runtime.package_runtime(
                    fake_bin,
                    root / "dist",
                    repo_root=package_runtime.ROOT,
                    kind="fyrun",
                    plat="windows-x86_64",
                    commit="bad0001",
                    full_commit="bad0001" + "0" * 33,
                    include_source=False,
                    arm64_assets_dir=bad_assets,
                )
            with self.assertRaises(ValueError):
                rom = root / "ReimsGraphics.rom"
                rom.write_bytes(b"ROM")
                package_runtime.package_runtime(
                    fake_bin,
                    root / "dist",
                    repo_root=package_runtime.ROOT,
                    kind="fyrun",
                    plat="windows-x86_64",
                    commit="bad0002",
                    full_commit="bad0002" + "0" * 33,
                    include_source=False,
                    gpu_rom=rom,
                )


if __name__ == "__main__":
    unittest.main()
