"""Positive and negative tests for license isolation, provenance table, CLI scan, and monitor assets."""
import struct
import subprocess
import sys
import unittest
from pathlib import Path

TESTS = Path(__file__).resolve().parent
HERE = TESTS.parent
for entry in (TESTS, HERE):
    if str(entry) not in sys.path:
        sys.path.insert(0, str(entry))

import check_assets
import check_dependencies
import check_licenses
from fixture import TempRepoTestCase
from workspace import Workspace

SHA_UP = "40973d97b77df82c697debfa5941440446860b8a"
SHA_LAB = "be8b8eec21cbe3b808b4ed57fe3445874d5d7dcc"

GOOD_NOTICES = (
    "fyrun-rootstock GPL-3.0-only steelbrain/rootstock "
    "Copyright (C) 2026 Anees Iqbal GPL-2.0-or-later OR LGPL-3.0-or-later "
    "steelbrain/qemu-reims-vgpu accel/rootstock\n"
)


class LicenseGateTests(TempRepoTestCase):
    def git(self, *args):
        subprocess.check_output(
            [
                "git", "-c", "core.autocrlf=false", "-c", "user.name=Fixture",
                "-c", "user.email=fixture@example.invalid", "-c", "commit.gpgsign=false",
                *args,
            ],
            cwd=self.root,
            text=True,
            timeout=20,
        )

    def setUp(self):
        super().setUp()
        self.git("init", "-q")
        self.write("THIRD_PARTY_NOTICES.md", GOOD_NOTICES)
        self.write(
            "crates/fyrun-rootstock/Cargo.toml",
            '[package]\nname = "fyrun-rootstock"\nlicense = "GPL-3.0-only"\npublish = false\n',
        )
        self.write(
            "crates/fyrun-rootstock/src/abi.rs",
            "// SPDX-License-Identifier: GPL-3.0-only\n"
            "// Copyright (C) 2026 Anees Iqbal, GPL-2.0-or-later OR LGPL-3.0-or-later\n",
        )
        self.write(
            "crates/fyrun-rootstock/src/lib.rs",
            "// SPDX-License-Identifier: GPL-3.0-only\n",
        )
        self._write_provenance([
            (
                "`crates/fyrun-rootstock/src/abi.rs`",
                "`https://github.com/steelbrain/rootstock :: crates/abi/include/monitor_abi.h`",
                f"`{SHA_UP}`",
                "`GPL-2.0-or-later OR LGPL-3.0-or-later`",
                "`GPL-3.0-only`",
                "改写",
                "ABI v8 Rust port",
            ),
            (
                "`crates/fyrun-rootstock/src/lib.rs`",
                "`rootstock-lab :: host/src/main.rs`",
                f"`{SHA_LAB}`",
                "`GPL-2.0-or-later`",
                "`GPL-3.0-only`",
                "改写",
                "Minimal Monitor API",
            ),
        ])

    def _write_provenance(self, rows):
        header = "| " + " | ".join(check_licenses.REQUIRED_COLUMNS) + " |\n"
        sep = "| " + " | ".join("---" for _ in check_licenses.REQUIRED_COLUMNS) + " |\n"
        body = "".join("| " + " | ".join(row) + " |\n" for row in rows)
        self.write("crates/fyrun-rootstock/PROVENANCE.md", header + sep + body)

    def test_valid_rootstock_crate_passes_license_gate(self):
        self.assertEqual(list(check_licenses.check(Workspace(self.root))), [])

    def test_rejects_bad_manifests_outside_gpl_and_c_files(self):
        self.write(
            "crates/fyrun-rootstock/Cargo.toml",
            '[package]\nname = "fyrun-rootstock"\nlicense = "AGPL-3.0-only"\npublish = true\n',
        )
        issues = list(check_licenses.check(Workspace(self.root)))
        self.assertTrue(any('license = "GPL-3.0-only"' in item for item in issues), issues)
        self.assertTrue(any("publish = false" in item for item in issues), issues)
        self.write(
            "crates/fyrun-rootstock/Cargo.toml",
            '[package]\nname = "fyrun-rootstock"\nlicense = "GPL-3.0-only"\npublish = false\n',
        )

        self.write(
            "crates/fyrun-core/Cargo.toml",
            '[package]\nname = "fyrun-core"\nlicense = "GPL-3.0-only"\n',
        )
        self.write("crates/fyrun-core/src/bad.rs", "// SPDX-License-Identifier: GPL-3.0-only\n")
        self.write("crates/fyrun-rootstock/src/rootstock-windows.c", "/* forbidden */\n")
        issues = list(check_licenses.check(Workspace(self.root)))
        self.assertTrue(any("outside fyrun-rootstock" in item for item in issues), issues)
        self.assertTrue(any("SPDX header is forbidden outside" in item for item in issues), issues)
        self.assertTrue(any("C/C++ source files" in item for item in issues), issues)

    def test_rejects_bad_provenance_headers_and_notices(self):
        # Missing row for extra source file, short commit, forbidden GPL-2.0-only, QEMU upstream.
        self.write("crates/fyrun-rootstock/src/extra.rs", "// no header\n")
        self._write_provenance([
            (
                "`crates/fyrun-rootstock/src/abi.rs`",
                "`https://github.com/steelbrain/qemu-reims-vgpu :: accel/rootstock/host.c`",
                "`shortsha`",
                "`GPL-2.0-only`",
                "`AGPL-3.0-only`",
                "引入",
                "",
            ),
            (
                "`crates/fyrun-rootstock/src/lib.rs`",
                "`rootstock-lab :: host/src/main.rs`",
                f"`{SHA_LAB}`",
                "`GPL-2.0-or-later`",
                "`GPL-3.0-only`",
                "改写",
                "ok",
            ),
        ])
        self.write("THIRD_PARTY_NOTICES.md", "incomplete\n")
        issues = list(check_licenses.check(Workspace(self.root)))
        for needle in (
            "full 40-char",
            "forbidden original SPDX",
            "adopted license must be GPL-3.0-only",
            "direct QEMU upstream path",
            "missing provenance row",
            "missing GPL-3.0-only SPDX header",
            "missing required Rootstock notice",
        ):
            self.assertTrue(any(needle in item for item in issues), f"missing {needle!r} in {issues}")

    def test_rejects_missing_upstream_copyright_and_monitor_binary_magic(self):
        self.write("crates/fyrun-rootstock/src/abi.rs", "// SPDX-License-Identifier: GPL-3.0-only\n")
        issues = list(check_licenses.check(Workspace(self.root)))
        self.assertTrue(any("copyright notice" in item for item in issues), issues)

        # Renamed monitor binary without .bin extension must still be blocked by check_assets.
        payload = struct.pack("<8sQIIQ", b"\xeb\x1e" + b"\x90" * 6, 0x0072_6F74_696E_6F6D, 8, 0x2000, 4096)
        path = self.root / "tools/disguised-monitor"
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(payload)
        asset_issues = list(check_assets.check(Workspace(self.root)))
        self.assertTrue(any("Rootstock monitor binary magic" in item for item in asset_issues), asset_issues)

    def test_cli_arch_scan_forbids_rootstock_in_shared_and_x86(self):
        aliases = [{"name": "fyrun-rootstock", "rename": "mon_backend"}]
        for rel in ("crates/fyrun/src/shared/util.rs", "crates/fyrun/src/x86/q35_run.rs"):
            for ident in ("fyrun_rootstock", "mon_backend"):
                self.write(rel, f"use ::{ident}::Monitor;\n")
                issues = check_dependencies.cli_arch_violations(self.root, aliases)
                self.assertEqual(len(issues), 1, (rel, ident, issues))
                self.assertIn(ident, issues[0])
            (self.root / rel).unlink()
        self.write("crates/fyrun/src/arm64/monitor.rs", "use fyrun_rootstock::Monitor;\n")
        self.assertFalse(check_dependencies.cli_arch_violations(self.root, aliases))


if __name__ == "__main__":
    unittest.main()
