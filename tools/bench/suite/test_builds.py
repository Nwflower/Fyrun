"""Offline validation of the build and repository workload adapters."""

import hashlib
import os
import subprocess
import unittest
from pathlib import Path
from tempfile import TemporaryDirectory

from fixture import Plan
from workloads import builds


def fixture(level, *groups):
    plan = Plan(level, 4, groups)
    builds.register(plan)
    return plan


class BuildsTest(unittest.TestCase):
    def test_tiers_and_groups(self):
        for level in ("quick", "standard", "full"):
            p = fixture(level, "gcc", "busybox")
            expected = ["gcc"] if level == "quick" else ["gcc", "busybox"]
            self.assertEqual(expected, [j["group"] for j in p.jobs])
            self.assertTrue({"gcc", "binutils", "musl-dev"} <= p.pkgs)
            for job in p.jobs:
                self.assertTrue(job["source"].startswith("https://"))
                self.assertEqual("adapted", job["variant"])
                self.assertTrue(job["check"])
            if level != "quick":
                self.assertIn("make -j4", p.jobs[-1]["run"])
                self.assertIn("busybox-1.37.0/scripts/Makefile.build", p.files)
            if level == "full":
                self.assertIn("sqlite3_open", p.jobs[0]["check"])
                self.assertIn("busybox-1.37.0/Makefile", p.files)

    def test_only_git(self):
        p = fixture("quick", "git")
        self.assertEqual({"git"}, p.pkgs)
        config = p.files["workgit/.git/config"][1]
        self.assertIn(b"name = Fixture", config)
        self.assertIn(b"email = fixture@example.invalid", config)
        self.assertEqual(["git_checkout", "git_grep"], [j["name"] for j in p.jobs])
        self.assertEqual(p.files, fixture("quick", "git").files)

    def test_source_tampering(self):
        plan = Plan("quick", 1, ["gcc"])
        (plan.cache / "builds").mkdir(exist_ok=True)
        with TemporaryDirectory(dir=plan.cache / "builds") as tmp:
            plan.cache = Path(tmp)
            (plan.cache / "sqlite.zip").write_bytes(b"untrusted")
            with self.assertRaisesRegex(ValueError, "Unexpected upstream"):
                builds.register(plan)

    def test_upstream_git_checkout_and_grep(self):
        env = {k: v for k, v in os.environ.items() if not k.startswith("GIT_")}
        env.update(GIT_CONFIG_NOSYSTEM="1", GIT_CONFIG_GLOBAL=os.devnull)
        for level, size in (("quick", 12), ("standard", 100), ("full", 389)):
            p = fixture(level, "git")
            with TemporaryDirectory(dir=p.cache / "builds") as tmp:
                root = Path(tmp) / "workgit"
                for name, (mode, data) in p.files.items():
                    if name.startswith("workgit/") and data:
                        target = Path(tmp) / name
                        target.parent.mkdir(exist_ok=True, parents=True)
                        target.write_bytes(data)

                def git(*args):
                    return subprocess.check_output(["git", *args], cwd=root, env=env)

                git("read-tree", "refs/heads/source")
                self.assertFalse(any(f.name != ".git" for f in root.iterdir()))
                output = git("grep", "--cached", "--threads=4", "-l", "-F", "sqlite3_")
                self.assertIn(hashlib.sha256(output).hexdigest(), p.jobs[1]["check"])
                git("read-tree", "--empty")
                git("checkout", "-q", "--detach", "refs/heads/source")
                self.assertIn(git("rev-parse", "HEAD").strip().decode(), p.jobs[0]["check"])
                manifest = p.files["git-files.sha256"][1].decode().splitlines()
                self.assertEqual(size, len(manifest))
                for row in manifest:
                    expected, path = row.split("  ")
                    self.assertEqual(
                        expected, hashlib.sha256((root / path).read_bytes()).hexdigest()
                    )


if __name__ == "__main__":
    unittest.main()
