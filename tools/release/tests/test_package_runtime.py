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
from graphics_fixture import graphics_repo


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
                self.assertEqual(manifest["upstream_repo"], "Nwflower/Fyrun")
                self.assertEqual(manifest["license"], "AGPL-3.0-only")
                self.assertEqual(manifest["dll_count"], 0)
                self.assertIn("arm64-macos-vmapple", manifest["capabilities"])
                self.assertNotIn("source_package", manifest)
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
            repo, commit = graphics_repo(root, dll)
            rom.write_bytes(b"rom")
            args = [
                "--binary", str(binary), "--out-dir", tmp, "--no-source",
                "--vgpu-repo", str(repo), "--vgpu-commit", commit,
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
                self.assertNotIn(b"Wlan", zf.read(f"{archive.stem}/share/x86/set.toml"))
                self.assertIn(commit.encode(), zf.read(f"{archive.stem}/share/x86/SOURCE.txt"))
                self.assertFalse(any("Wlan" in k for k in manifest["sha256"]))
                for name in ("Graft", "ReimsGraphics", "RgfxGate"):
                    self.assertIn(f"share/x86/{name}.kext/Contents/MacOS/{name}", manifest["sha256"])
                for name, src in [("bin/reims_vgpu_c.dll", dll), ("share/ReimsGraphics.rom", rom)]:
                    data = zf.read(f"{archive.stem}/{name}")
                    self.assertEqual(data, src.read_bytes())
                    self.assertEqual(manifest["sha256"][name], hashlib.sha256(data).hexdigest())

    def test_x86_requires_matching_dll_and_checked_drivers(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            dll = root / "lib"
            repo, commit = graphics_repo(root, dll, corrupt=True)
            opts = dict(plat="windows-x86_64", commit="abc1234", full_commit="a" * 40,
                        include_source=False, gpu_dll=dll, gpu_rom=dll)
            with self.assertRaisesRegex(ValueError, "vgpu-repo"):
                package_runtime.package_runtime(dll, root, **opts)
            opts.update(vgpu_repo=repo, vgpu_commit=commit)
            with self.assertRaisesRegex(ValueError, "SHA-256"):
                package_runtime.package_runtime(dll, root, **opts)
            dll.write_bytes(commit.encode() + b"-dirty")
            with self.assertRaisesRegex(ValueError, "stamp"):
                package_runtime.package_runtime(dll, root, **opts)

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
            repo, commit = graphics_repo(root, gpu_dll)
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
                gpu_rom=gpu_rom, vgpu_repo=repo, vgpu_commit=commit,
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

    def test_mixed_license_binary_and_rootstock_bundle_contract(self):
        import struct
        import subprocess

        gplv3_text = (package_runtime.ROOT / "crates/fyrun-rootstock/LICENSE").read_text(
            encoding="utf-8"
        )
        with tempfile.TemporaryDirectory(prefix="fyrun-pkg-rs-") as tmp:
            root = Path(tmp)
            pure_bin = root / "fyrun-pure.exe"
            pure_bin.write_bytes(b"PURE-AGPL-BINARY")
            mixed_bin = root / "fyrun.exe"
            mixed_bin.write_bytes(
                b"FAKE-PE" + b"FYRUN_LICENSE_COMPONENT=fyrun-rootstock:GPL-3.0-only\0" + b"END"
            )
            rs_bin = root / "rootstock.bin"
            hdr = struct.pack(
                "<8sQIIQ", b"\xeb\x1e" + b"\x90" * 6, 0x0072_6F74_696E_6F6D, 8, 0x2000, 4096
            )
            rs_bin.write_bytes(hdr + b"\x00" * 32)
            rs_lic_dir = root / "rs-lic"
            (rs_lic_dir / "LICENSES").mkdir(parents=True)
            rs_lic_file = rs_lic_dir / "LICENSE"
            rs_lic_file.write_text(
                "Copyright (C) 2026 Anees Iqbal\n"
                "- LICENSES/GPL-2.0-or-later.txt\n"
                "- LICENSES/LGPL-3.0-or-later.txt\n"
                "- LICENSES/GPL-3.0-or-later.txt\n",
                encoding="utf-8",
            )
            (rs_lic_dir / "LICENSES" / "GPL-2.0-or-later.txt").write_text("GPL2\n", encoding="utf-8")
            (rs_lic_dir / "LICENSES" / "LGPL-3.0-or-later.txt").write_text(
                "LGPL3\n", encoding="utf-8"
            )
            (rs_lic_dir / "LICENSES" / "GPL-3.0-or-later.txt").write_text(
                gplv3_text, encoding="utf-8"
            )
            rs_ver = root / "VERSION"
            rs_ver.write_text(
                "version: 0.1.0-beta.6\ncommit: 40f99c31eac89fc92e4b417d3986c58cba22baa5\n",
                encoding="utf-8",
            )
            source_url = "https://github.com/steelbrain/rootstock/releases/tag/v0.1.0-beta.6"
            common = dict(
                repo_root=package_runtime.ROOT,
                plat="windows-x86_64",
                commit="abc1234",
                full_commit="a" * 40,
                include_source=False,
            )

            # Mixed-license binary must reject --require-agpl-only.
            with self.assertRaisesRegex(ValueError, "require-agpl-only"):
                package_runtime.package_runtime(
                    mixed_bin, root / "d0", require_agpl_only=True, **common
                )

            # --require-agpl-only must also reject source archives containing fyrun-rootstock.
            with self.assertRaisesRegex(ValueError, "fyrun-rootstock"):
                package_runtime.package_runtime(
                    pure_bin,
                    root / "d0-src",
                    repo_root=package_runtime.ROOT,
                    plat="windows-x86_64",
                    commit="abc1234",
                    full_commit="a" * 40,
                    include_source=True,
                    require_agpl_only=True,
                )

            # Pure binary with --require-agpl-only and --no-source succeeds and omits source_package.
            pure_res = package_runtime.package_runtime(
                pure_bin, root / "d0-ok", require_agpl_only=True, **common
            )
            self.assertEqual(pure_res["manifest"]["license"], "AGPL-3.0-only")
            self.assertNotIn("source_package", pure_res["manifest"])

            # Pure binary with clean AGPL-only git repo succeeds with include_source=True.
            agpl_repo = root / "agpl-repo"
            agpl_repo.mkdir()
            (agpl_repo / "LICENSE").write_text("AGPL\n", encoding="utf-8")
            (agpl_repo / "THIRD_PARTY_NOTICES.md").write_text("pure\n", encoding="utf-8")
            (agpl_repo / "crates" / "fyrun").mkdir(parents=True)
            (agpl_repo / "crates" / "fyrun" / "Cargo.toml").write_text(
                '[package]\nname = "fyrun"\nlicense = "AGPL-3.0-only"\n', encoding="utf-8"
            )
            git_cfg = [
                "git", "-c", "core.autocrlf=false", "-c", "user.name=T",
                "-c", "user.email=t@example.invalid", "-c", "commit.gpgsign=false",
            ]
            subprocess.check_call(git_cfg + ["init", "-q"], cwd=agpl_repo)
            subprocess.check_call(git_cfg + ["add", "."], cwd=agpl_repo)
            subprocess.check_call(git_cfg + ["commit", "-qm", "init"], cwd=agpl_repo)
            pure_with_src = package_runtime.package_runtime(
                pure_bin,
                root / "d0-clean-src",
                repo_root=agpl_repo,
                plat="windows-x86_64",
                commit="abc1234",
                full_commit="a" * 40,
                include_source=True,
                require_agpl_only=True,
            )
            self.assertEqual(pure_with_src["manifest"]["source_package"], "fyrun-src-abc1234.tar.gz")
            self.assertTrue(Path(pure_with_src["source"]).is_file())

            # Mixed binary without image must include full GPLv3 text and NOT claim arm64-monitor.
            res = package_runtime.package_runtime(mixed_bin, root / "d1", **common)
            self.assertEqual(res["manifest"]["license"], "AGPL-3.0-only AND GPL-3.0-only")
            self.assertTrue(res["manifest"]["mixed_license"])
            self.assertNotIn("arm64-monitor", res["manifest"]["capabilities"])
            self.assertNotIn("source_package", res["manifest"])
            self.assertIn("share/rootstock/PROVENANCE.md", res["manifest"]["sha256"])
            self.assertIn("share/rootstock/GPL-3.0-only.txt", res["manifest"]["sha256"])

            # Pure binary + rootstock.bin declares mixed license but MUST NOT claim arm64-monitor.
            pure_img = package_runtime.package_runtime(
                pure_bin,
                root / "d1-pure-img",
                rootstock_bin=rs_bin,
                rootstock_license=rs_lic_file,
                rootstock_version=rs_ver,
                rootstock_source=source_url,
                **common,
            )
            self.assertEqual(pure_img["manifest"]["license"], "AGPL-3.0-only AND GPL-3.0-only")
            self.assertNotIn("arm64-monitor", pure_img["manifest"]["capabilities"])

            # Missing license file referenced by Rootstock LICENSE must be refused.
            orphan_lic = root / "orphan-LICENSE"
            orphan_lic.write_text(
                "Copyright (C) 2026 Anees Iqbal\n- LICENSES/GPL-2.0-or-later.txt\n",
                encoding="utf-8",
            )
            with self.assertRaisesRegex(ValueError, "missing license file referenced"):
                package_runtime.package_runtime(
                    mixed_bin,
                    root / "d1-orphan",
                    rootstock_bin=rs_bin,
                    rootstock_license=orphan_lic,
                    rootstock_version=rs_ver,
                    rootstock_source=source_url,
                    **common,
                )

            # Bundling rootstock.bin requires license, version, and corresponding source info.
            for bad_kwargs in (
                dict(rootstock_bin=rs_bin, rootstock_version=rs_ver, rootstock_source=source_url),
                dict(rootstock_bin=rs_bin, rootstock_license=rs_lic_file, rootstock_source=source_url),
                dict(rootstock_bin=rs_bin, rootstock_license=rs_lic_file, rootstock_version=rs_ver),
                dict(rootstock_source=source_url),
            ):
                with self.assertRaises(ValueError):
                    package_runtime.package_runtime(mixed_bin, root / "bad", **bad_kwargs, **common)

            bad_bin = root / "bad-monitor.bin"
            bad_bin.write_bytes(b"NOT-A-MONITOR" + b"\x00" * 32)
            with self.assertRaisesRegex(ValueError, "magic"):
                package_runtime.package_runtime(
                    mixed_bin,
                    root / "bad-magic",
                    rootstock_bin=bad_bin,
                    rootstock_license=rs_lic_file,
                    rootstock_version=rs_ver,
                    rootstock_source=source_url,
                    **common,
                )

            bad_ver = root / "BAD_VERSION"
            bad_ver.write_text("version: 0.1.0\ncommit: short\n", encoding="utf-8")
            with self.assertRaisesRegex(ValueError, "commit"):
                package_runtime.package_runtime(
                    mixed_bin,
                    root / "bad-ver",
                    rootstock_bin=rs_bin,
                    rootstock_license=rs_lic_file,
                    rootstock_version=bad_ver,
                    rootstock_source=source_url,
                    **common,
                )

            # Complete mixed binary + rootstock.bin succeeds and bundles referenced licenses + GPLv3.
            bundled = package_runtime.package_runtime(
                mixed_bin,
                root / "d2",
                rootstock_bin=rs_bin,
                rootstock_license=rs_lic_file,
                rootstock_version=rs_ver,
                rootstock_source=source_url,
                **common,
            )
            manifest = bundled["manifest"]
            self.assertEqual(manifest["license"], "AGPL-3.0-only AND GPL-3.0-only")
            self.assertTrue(manifest["mixed_license"])
            self.assertIn("arm64-monitor", manifest["capabilities"])
            self.assertEqual(manifest["rootstock"]["version"], "0.1.0-beta.6")
            self.assertEqual(manifest["rootstock"]["source"], source_url)
            for rel in (
                "share/rootstock.bin",
                "share/rootstock/LICENSE",
                "share/rootstock/GPL-3.0-only.txt",
                "share/rootstock/LICENSES/GPL-2.0-or-later.txt",
                "share/rootstock/LICENSES/LGPL-3.0-or-later.txt",
                "share/rootstock/LICENSES/GPL-3.0-or-later.txt",
                "share/rootstock/VERSION",
                "share/rootstock/SOURCE.txt",
                "share/rootstock/PROVENANCE.md",
            ):
                self.assertIn(rel, manifest["sha256"])

            # External license dir/file must never overwrite reserved metadata files.
            for idx, reserved in enumerate(
                ("GPL-3.0-only.txt", "PROVENANCE.md", "SOURCE.txt", "VERSION", "provenance.md")
            ):
                collide_dir = root / f"collide-{idx}"
                collide_dir.mkdir()
                (collide_dir / "LICENSE").write_text("Copyright (C) 2026\n", encoding="utf-8")
                (collide_dir / reserved).write_text("forged\n", encoding="utf-8")
                with self.assertRaisesRegex(ValueError, "reserved|overwrite"):
                    package_runtime.package_runtime(
                        mixed_bin, root / f"dc-{idx}",
                        rootstock_bin=rs_bin, rootstock_license=collide_dir,
                        rootstock_version=rs_ver, rootstock_source=source_url, **common,
                    )
            single_reserved = root / "PROVENANCE.md"
            single_reserved.write_text("forged\n", encoding="utf-8")
            with self.assertRaisesRegex(ValueError, "reserved"):
                package_runtime.package_runtime(
                    mixed_bin, root / "dc-single",
                    rootstock_bin=rs_bin, rootstock_license=single_reserved,
                    rootstock_version=rs_ver, rootstock_source=source_url, **common,
                )

            # Missing PROVENANCE.md / LICENSE in repo_root is refused for mixed-license binaries.
            fake_repo = root / "fake-repo"
            fake_repo.mkdir()
            (fake_repo / "LICENSE").write_text("AGPL\n", encoding="utf-8")
            (fake_repo / "THIRD_PARTY_NOTICES.md").write_text("no rootstock\n", encoding="utf-8")
            with self.assertRaises(FileNotFoundError):
                package_runtime.package_runtime(
                    mixed_bin,
                    root / "d3",
                    repo_root=fake_repo,
                    plat="windows-x86_64",
                    commit="abc1234",
                    full_commit="a" * 40,
                    include_source=False,
                )


if __name__ == "__main__":
    unittest.main()
