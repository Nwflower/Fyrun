"""Minimal temporary workspace fixture for tools/checks unit tests."""
from pathlib import Path
import tempfile
import unittest
from unittest import mock

from workspace import locked_cargo_env


class TempRepoTestCase(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory(prefix="fyrun-check-")
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name).resolve()
        tmp = self.root / ".debug/tmp"
        tmp.mkdir(parents=True, exist_ok=True)
        self.env = dict(locked_cargo_env(), TEMP=str(tmp), TMP=str(tmp), TMPDIR=str(tmp))

    def write(self, rel, content=""):
        path = self.root / rel
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(content, encoding="utf-8", newline="\n")
        return path

    def patch(self, target, attr, new):
        patcher = mock.patch.object(target, attr, new)
        value = patcher.start()
        self.addCleanup(patcher.stop)
        return value
