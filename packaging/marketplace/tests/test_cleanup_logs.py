"""Tests for the log cleanup in scripts/cleanup.sh.

    python3 -m unittest discover -s packaging/marketplace/tests

Runs only that part of cleanup.sh (from its "# Logs." comment to the zero
fill), with `set -euo pipefail` as in the script, in sandbox.py's namespace
with /var/log bound from a temporary tree and journalctl stubbed.
"""

from __future__ import annotations

import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

import sandbox  # noqa: E402

CLEANUP = Path(__file__).resolve().parent.parent / "scripts" / "cleanup.sh"
BINDS = ("var/log",)


def logs_block() -> str:
    text = CLEANUP.read_text()
    start = text.index("# Logs.")
    end = text.index("# Zero free space", start)
    return "set -euo pipefail\n" + text[start:end]


@unittest.skipUnless(sandbox.namespaces_work(), "needs unprivileged user and mount namespaces (unshare -rm)")
class CleanupLogsTest(unittest.TestCase):
    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory()
        self.t = Path(self._tmp.name)
        self.log = sandbox.make_dirs(self.t, BINDS) / "var/log"
        sandbox.stub(self.t, "journalctl", "exit 0\n")
        self.script = self.t / "logs.sh"
        self.script.write_text(logs_block())

    def tearDown(self):
        self._tmp.cleanup()

    def write(self, rel: str, text: str = "line\n") -> Path:
        path = self.log / rel
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text)
        return path

    def run_block(self):
        result = sandbox.run(self, self.t, BINDS, [str(self.script)])
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_removes_archives_and_dated_looking_directories_and_empties_the_rest(self):
        self.write("unattended-upgrades/unattended-upgrades-dpkg.log")
        self.write("kern.log", "[UFW BLOCK] ...\n" * 10)
        self.write("syslog.1")
        self.write("apt/history.log.1.gz")
        self.write("dmesg.0")
        self.write("installer/subiquity-server-debug.log")
        journal = self.write("journal/abc/system.journal", "binary")
        self.run_block()
        self.assertFalse((self.log / "unattended-upgrades").exists())
        for gone in ("syslog.1", "apt/history.log.1.gz", "dmesg.0"):
            self.assertFalse((self.log / gone).exists(), gone)
        self.assertEqual((self.log / "kern.log").stat().st_size, 0)
        self.assertEqual((self.log / "installer/subiquity-server-debug.log").stat().st_size, 0)
        self.assertEqual(journal.read_text(), "binary")

    def test_nothing_to_remove_is_not_an_error(self):
        self.write("syslog")
        self.run_block()
        self.assertEqual((self.log / "syslog").stat().st_size, 0)


if __name__ == "__main__":
    unittest.main()
