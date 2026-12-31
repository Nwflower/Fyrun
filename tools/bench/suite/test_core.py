import tempfile
from pathlib import Path
from unittest import TestCase, mock

import fixture
import recipes
import runner


class Fixtures(TestCase):
    def test_recipe_and_required_sources(self):
        p = recipes.recipe(fixture.HERE / "examples/sqlite-cli.json", "quick", 1)
        self.assertEqual([x["name"] for x in p.jobs], ["sqlite_cli_smoke"])
        for name, src in [
            ("other", "bad"),
            ("sqlite_cli_smoke", "https://example.com"),
            ("bad/slash", "https://example.com"),
        ]:
            with self.assertRaises(ValueError):
                p.case(
                    name, "echo", source=src, check="test -s out", version="1", variant="upstream"
                )
        with self.assertRaises(ValueError):
            p.file("/../etc/foo", b"")

    def test_immutable_guest(self):
        with (
            tempfile.TemporaryDirectory() as t,
            mock.patch.object(fixture, "HERE", Path(t)),
            mock.patch.object(fixture, "DATA", Path(t)),
        ):
            (Path(t) / "guest.sh").write_text("exit 0")
            (Path(t) / "packages.lock.json").write_text("{}")
            with mock.patch.object(fixture, "add_packages", return_value={}):
                d = fixture.seal(fixture.Plan("quick", 1, ["boot"]))
                self.assertEqual(fixture.verify(d)["cores"], 1)
                (d / "guest.cpio").write_bytes(b"tampered")
                with self.assertRaises(ValueError):
                    fixture.verify(d)

    def test_same_fixture_for_all_engines(self):
        s = dict(cores=4, memory_mib=1024, cmdline="same")
        for e in ["fyrun", "rootstock", "qemu"]:
            a = runner.command(e, s, "input.cpio", 90)
            for token in ["same", "input.cpio", "4", str(fixture.IMAGE)]:
                self.assertIn(token, a)

    def test_workload_selection(self):
        p = fixture.describe("quick", 1, ["process", "sqlite"])
        self.assertEqual([j["name"] for j in p.jobs], ["sqlite_main", "hackbench_pipe"])
        with self.assertRaises(ValueError):
            fixture.describe("quick", 1, ["busybox"])
