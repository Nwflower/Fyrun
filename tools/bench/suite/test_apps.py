"""Tests for the offline, single-pass application manifests (no VM required)."""

from pathlib import Path
import subprocess
import sys
import unittest
from hashlib import sha256
from fixture import CACHE
from tempfile import TemporaryDirectory

from workloads import apps


class Fixture:
    cache = CACHE

    def __init__(self, level, *selected):
        self.level = level
        self.selected = selected
        self.files = {}
        self.cases = {}
        self.apks = []

    def want(self, name):
        return name in self.selected

    def packages(self, *names):
        self.apks.extend(names)

    def file(self, path, content, mode=0o644):
        if path in self.files:
            raise ValueError(path)
        self.files[path] = content

    def case(self, name, command, *, check, source, version, variant, before=""):
        if name in self.cases or not source.startswith("https://") or not version or not check:
            raise ValueError(name)
        self.cases[name] = command, check, variant


class Applications(unittest.TestCase):
    def test_scale_and_integrity(self):
        for level, (size, triples, limit) in apps.SCALES.items():
            with self.subTest(level=level):
                p = Fixture(level, "sqlite", "python", "zstd")
                apps.register(p)
                self.assertEqual(
                    list(p.cases),
                    ["sqlite_main", "python_json_loads", "zstd_compress", "zstd_decompress"],
                )
                cmd, check, variant = p.cases["sqlite_main"]
                self.assertIn(f"--size {size} --testset main --memdb --verify", cmd)
                self.assertIn(apps.SQL_HASH[size], check)
                self.assertEqual(variant, "upstream")
                self.assertEqual(p.cases["python_json_loads"][2], "adapted")
                self.assertIn(f"objs * {triples}".encode(), p.files["/apps/json_loads.py"])
                data = p.files["/apps/input.c"]
                self.assertEqual(len(data), limit or 9282866)
                self.assertIn(sha256(data).hexdigest(), p.cases["zstd_decompress"][1])

    def test_python_independent_native_check(self):
        p = Fixture("quick", "python")
        apps.register(p)
        self.assertEqual(list(p.cases), ["python_json_loads"])
        self.assertEqual(p.apks, ["python3"])
        src = p.files["/apps/json_loads.py"]
        self.assertNotIn(b"pyperf.Runner", src)
        raw = subprocess.check_output([sys.executable, "-B", "-S", "-"], input=src)
        self.assertEqual(sha256(raw).hexdigest(), apps.JSON_SHA)

    def test_bad_assets_fail_closed(self):
        with TemporaryDirectory(dir=Fixture.cache) as cache:
            for name, asset in (
                ("sqlite", "speedtest"),
                ("python", apps.WHEEL),
                ("zstd", "sqlite3.c"),
            ):
                p = Fixture("quick", name)
                p.cache = Path(cache)
                (p.cache / asset).write_bytes(b"bad")
                with self.assertRaises(ValueError):
                    apps.register(p)


if __name__ == "__main__":
    unittest.main()
