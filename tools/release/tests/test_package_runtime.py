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
            res = package_runtime.package_runtime(binary, root, gpu_rom=binary, **opts)
            self.assertNotIn("x86-macos-q35", res["manifest"]["capabilities"])
            with self.assertRaises(FileNotFoundError):
                package_runtime.package_runtime(binary, root, gpu_dylib=root / "missing", **opts)


if __name__ == "__main__":
    unittest.main()
