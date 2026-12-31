"""Integration checks for the guest selections. These never launch a VM."""

import json
import unittest
from hashlib import sha256
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest.mock import patch

import prepare_vmemory as prepare
from fixture import Plan
from workloads import vmemory


class VMemoryTests(unittest.TestCase):
    def test_selection_single_run(self):
        for level, count in vmemory.PAGES.items():
            for group in ("faults", "cow"):
                with self.subTest(level=level, group=group):
                    plan = Plan(level, 4, [group])
                    vmemory.register(plan)
                    [job] = plan.jobs
                    self.assertEqual(job["name"], "linux_" + group)
                    self.assertEqual(job["group"], group)
                    self.assertEqual(job["variant"], "adapted")
                    self.assertIn("/v6.12/tools/testing/selftests/mm/", job["source"])
                    self.assertIn(f"/opt/vmemory/{group} {count} ", job["run"])
                    self.assertIn("pass:1 fail:0", job["check"])
                    self.assertIn("skip:0", job["check"])
                    self.assertIn("minflt=", job["check"])
                    self.assertIn("cat /tmp/vmemory_", job["check"])
                    self.assertIn(f"pages={count} ", job["check"])
                    self.assertIn("opt/vmemory/" + group, plan.files)

    def test_offline_sources_and_adapters(self):
        manifest = json.loads((prepare.ROOT / "manifest.json").read_text("utf8"))
        self.assertEqual(manifest["sources"], prepare.SOURCES)
        with patch(
            "urllib.request.urlopen", side_effect=AssertionError("cache must be sufficient")
        ):
            for group, source in prepare.sources():
                self.assertEqual(
                    sha256(source.encode()).hexdigest(),
                    manifest["artifacts"][group]["source_sha256"],
                )
                self.assertIn("getrusage(RUSAGE_SELF", source)
                if group == "cow":
                    self.assertIn("child write leaked into parent", source)
                    self.assertIn("return memcmp(old, mem, size) != 0", source)
                else:
                    self.assertIn("MREMAP_DONTUNMAP | MREMAP_MAYMOVE", source)
                    self.assertIn("missing page faults", source)

    def test_tampered_guest_is_rejected(self):
        plan = Plan("quick", 1, ["faults"])
        with TemporaryDirectory(dir=prepare.ROOT) as tmp:
            plan.cache = Path(tmp)
            d = plan.cache / "vmemory"
            d.mkdir()
            for path in ("manifest.json", "faults"):
                (d / path).write_bytes((prepare.ROOT / path).read_bytes())
            with (d / "faults").open("ab") as fp:
                fp.write(b"corrupt")
            with self.assertRaisesRegex(ValueError, "Invalid MM executable"):
                vmemory.register(plan)

    def test_default_suite_unchanged(self):
        plan = Plan("quick", 1, ["boot"])
        vmemory.register(plan)
        self.assertFalse(plan.jobs or plan.files)


if __name__ == "__main__":
    unittest.main()
