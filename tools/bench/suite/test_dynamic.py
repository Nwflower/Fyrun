from pathlib import Path
import hashlib
import io
import json
import os
import struct
import subprocess
import sys
import tarfile
import tempfile
import unittest
from unittest.mock import patch
import zipfile

from fixture import Plan
from workloads import dynamic
from prepare_dynamic import CACHE, prepare


def plan_for(group, level="quick"):
    p = Plan(level, 1, [group])
    dynamic.register(p)
    return p


class DynamicTests(unittest.TestCase):
    def test_luajit_only(self):
        for level, size in (("quick", 130), ("standard", 500), ("full", 1000)):
            p = plan_for("jit", level)
            self.assertEqual(p.pkgs, {"libgcc"})
            self.assertEqual(len(p.jobs), 1)
            job = p.jobs[0]
            self.assertEqual(job["group"], "jit")
            self.assertEqual(job["variant"], "adapted")
            self.assertIn(f"driver.lua {size} ", job["run"])
            self.assertIn("texit=yes", job["check"])
            self.assertIn(dynamic.REV, job["source"])
            binary = p.files["opt/dynamic/luajit"][1]
            self.assertEqual(binary[:6], b"\x7fELF\x02\x01")
            self.assertEqual(binary[18:20], b"\xb7\x00")
            self.assertIn(b"tracemc", binary)
            self.assertIn(b"texit", binary)
            for filename, expected in dynamic.LOCK.items():
                if filename.endswith(".lua"):
                    data = p.files["opt/dynamic/" + filename][1]
                    self.assertEqual(hashlib.sha256(data).hexdigest(), expected)
            verifier = p.files["opt/dynamic/mandelbrot.lua"][1]
            self.assertIn(f" {size} then".encode(), verifier)
            self.assertEqual(dynamic.DRIVER.count("suite:inner_benchmark_loop("), 1)
            self.assertIn('jit.attach(onexit, "texit")', dynamic.DRIVER)
            self.assertIn("util.tracemc(id)", dynamic.DRIVER)
            self.assertNotIn("jit.off()", dynamic.DRIVER)

    def test_python_package_and_cli(self):
        p = plan_for("runtime")
        self.assertEqual(p.pkgs, {"python3"})
        self.assertEqual(len(p.jobs), 1)
        job = p.jobs[0]
        self.assertEqual(job["group"], "runtime")
        self.assertEqual(job["variant"], "upstream")
        self.assertIn("-m pip help install", job["run"])
        with tarfile.open(p.cache / "python3-3.12.16-r0.apk", ignore_zeros=True) as apk:
            executable = apk.extractfile("usr/bin/python3.12").read()
            wheel = apk.extractfile(dynamic.PIP.lstrip("/")).read()
        self.assertIn(b"libpython3.12.so.1.0\0", executable)
        phoff = struct.unpack_from("<Q", executable, 32)[0]
        entsize, count = struct.unpack_from("<HH", executable, 54)
        interpreters = []
        for n in range(count):
            kind, flags, offset = struct.unpack_from("<IIQ", executable, phoff + n * entsize)
            if kind == 3:
                interpreters.append(executable[offset:].split(b"\0", 1)[0])
        self.assertEqual(interpreters, [b"/lib/ld-musl-aarch64.so.1"])
        self.assertEqual(
            hashlib.sha256(wheel).hexdigest(),
            "c46efd13b6aa8279f33f2864459c8ce587ea6a1a59ee20de055868d8f7688f7f",
        )
        with zipfile.ZipFile(io.BytesIO(wheel)) as pip:
            self.assertIn("pip/_internal/commands/install.py", pip.namelist())
        with tempfile.TemporaryDirectory(dir=CACHE) as folder:
            path = Path(folder) / Path(dynamic.PIP).name
            path.write_bytes(wheel)
            out = subprocess.check_output(
                [sys.executable, "-B", "-S", "-m", "pip", "help", "install"],
                cwd=folder,
                env=dict(os.environ, PYTHONPATH=str(path)),
            )
            for marker in (b"pip install", b"--no-deps", b"--upgrade-strategy"):
                self.assertIn(marker, out)

    def test_offline_lock(self):
        manifest = json.loads((CACHE / "manifest.json").read_text(encoding="utf8"))
        with patch("prepare_dynamic.urlopen", side_effect=AssertionError("network")):
            for name, expected in dynamic.LOCK.items():
                self.assertEqual(manifest[name]["sha256"], expected)
                self.assertTrue(manifest[name]["url"].startswith("https://"))
                dynamic.verified(CACHE, name)
            with tempfile.TemporaryDirectory(dir=CACHE) as folder:
                (Path(folder) / "luajit.apk").write_bytes(b"invalid")
                with self.assertRaisesRegex(ValueError, "digest"):
                    prepare(Path(folder))


if __name__ == "__main__":
    unittest.main()
