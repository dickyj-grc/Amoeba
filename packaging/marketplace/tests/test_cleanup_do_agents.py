"""Tests for the DigitalOcean agent removal in scripts/cleanup.sh.

    python3 -m unittest discover -s packaging/marketplace/tests

Runs only that part of cleanup.sh (from its "DigitalOcean's droplet agent"
comment to `apt-get -y autoremove`), with `set -euo pipefail` as in the
script, in sandbox.py's namespace with dpkg-query, apt-get and systemctl
stubbed. The rest of cleanup.sh is not run here.
"""

from __future__ import annotations

import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
sys.path.insert(0, str(Path(__file__).resolve().parent.parent))

import img_check  # noqa: E402
import sandbox  # noqa: E402

CLEANUP = Path(__file__).resolve().parent.parent / "scripts" / "cleanup.sh"

BINDS = (
    "opt",
    "var/lib",
    "etc/systemd/system",
    "etc/cron.hourly",
    "etc/apt/sources.list.d",
    "etc/apt/preferences.d",
    "usr/share/keyrings",
)

# Files DigitalOcean's agent installers write, all of which must go.
AGENT_FILES = (
    "opt/digitalocean/bin/droplet-agent",
    "var/lib/digitalocean/droplet-agent-install/retry_install.sh",
    "etc/systemd/system/droplet-agent-install-retry.timer",
    "etc/systemd/system/droplet-agent-install-retry.service",
    "etc/cron.hourly/droplet-agent-install",
    "etc/apt/sources.list.d/droplet-agent.list",
    "etc/apt/preferences.d/droplet-agent.pref",
    "usr/share/keyrings/droplet-agent-keyring.gpg",
    "etc/apt/sources.list.d/digitalocean-agent.list",
    "usr/share/keyrings/digitalocean-agent-keyring.gpg",
)

# Neighbours that must stay.
OTHER_FILES = (
    "opt/amoeba/.env",
    "var/lib/digitalocean/other",
    "etc/systemd/system/multi-user.target.wants/docker.service",
    "etc/apt/sources.list.d/docker.list",
    "usr/share/keyrings/docker.gpg",
)


def agent_block() -> str:
    text = CLEANUP.read_text()
    start = text.index("# DigitalOcean's droplet agent")
    end = text.index("\napt-get -y autoremove --purge", start)
    return "set -euo pipefail\nexport DEBIAN_FRONTEND=noninteractive\n" + text[start:end] + "\n"


@unittest.skipUnless(sandbox.namespaces_work(), "needs unprivileged user and mount namespaces (unshare -rm)")
class CleanupDoAgentsTest(unittest.TestCase):
    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory()
        self.t = Path(self._tmp.name)
        self.fs = sandbox.make_dirs(self.t, BINDS)
        for rel in AGENT_FILES + OTHER_FILES:
            path = self.fs / rel
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text("x\n")
        # dpkg-query prints the states in $T/dpkg and, like the real one when
        # any name is unknown, exits 1.
        sandbox.stub(self.t, "dpkg-query", 'echo "dpkg-query $*" >> "$T/calls"\ncat "$T/dpkg"\nexit 1\n')
        sandbox.stub(self.t, "apt-get", 'echo "apt-get $*" >> "$T/calls"\n')
        sandbox.stub(self.t, "systemctl", 'echo "systemctl $*" >> "$T/calls"\nexit 1\n')
        self.script = self.t / "agents.sh"
        self.script.write_text(agent_block())

    def tearDown(self):
        self._tmp.cleanup()

    def run_block(self, dpkg_states: str):
        (self.t / "dpkg").write_text(dpkg_states)
        result = sandbox.run(self, self.t, BINDS, [str(self.script)])
        self.assertEqual(result.returncode, 0, result.stderr)
        return (self.t / "calls").read_text().splitlines()

    def test_purges_installed_agents_and_removes_their_files(self):
        calls = self.run_block("installed droplet-agent\ninstalled droplet-agent-keyring\n")
        self.assertIn("systemctl disable --now droplet-agent-install-retry.timer", calls)
        self.assertIn("dpkg-query -W -f=${db:Status-Status} ${Package}\\n droplet-agent droplet-agent-keyring do-agent", calls)
        self.assertIn("apt-get -y purge droplet-agent droplet-agent-keyring", calls)
        for rel in AGENT_FILES:
            self.assertFalse((self.fs / rel).exists(), rel)
        self.assertFalse((self.fs / "opt/digitalocean").exists())
        for rel in OTHER_FILES:
            self.assertTrue((self.fs / rel).exists(), rel)
        # What is left passes the image check's agent rule.
        self.assertEqual(img_check.check_do_agents(self.fs), [])

    def test_nothing_installed_purges_nothing(self):
        calls = self.run_block("")
        self.assertFalse([c for c in calls if c.startswith("apt-get")])
        self.assertFalse((self.fs / "opt/digitalocean").exists())

    def test_config_files_are_purged_and_not_installed_is_skipped(self):
        calls = self.run_block("not-installed droplet-agent\nconfig-files do-agent\n")
        self.assertEqual([c for c in calls if c.startswith("apt-get")], ["apt-get -y purge do-agent"])


if __name__ == "__main__":
    unittest.main()
