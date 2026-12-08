"""Runs scripts/install.sh with stubbed docker, curl, id and systemctl to check
the modes the 1-Click images use: --no-start must leave nothing started, and
--start-only must start without downloading or pulling.

    python3 -m unittest discover -s packaging/marketplace/tests
"""

# @lat: [[release#Installers#1-Click images#Install modes]]

import os
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path

REPO = Path(__file__).resolve().parents[3]
INSTALL = REPO / "scripts" / "install.sh"
COMPOSE = REPO / "docker-compose.quickstart.yml"

STUBS = {
    # Root without being root.
    "id": "#!/bin/sh\necho 0\n",
    "systemctl": "#!/bin/sh\nexit 0\n",
    # Records every docker call; `docker compose version` succeeds, so no apt.
    "docker": '#!/bin/sh\necho "$*" >> "$STUB_LOG"\nexit 0\n',
    # Real curl for the file:// compose download, success for the health check.
    "curl": (
        "#!/bin/sh\n"
        'for a in "$@"; do case "$a" in http://127.0.0.1*) exit 0 ;; esac; done\n'
        'exec "$REAL_CURL" "$@"\n'
    ),
}


@unittest.skipUnless(shutil.which("bash") and shutil.which("curl"), "needs bash and curl")
class InstallModesTest(unittest.TestCase):
    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory()
        tmp = Path(self._tmp.name)
        self.bin = tmp / "bin"
        self.bin.mkdir()
        for name, body in STUBS.items():
            path = self.bin / name
            path.write_text(body)
            path.chmod(0o755)
        self.dir = tmp / "opt-amoeba"
        self.log = tmp / "docker.log"
        self.env = {
            **os.environ,
            "PATH": f"{self.bin}{os.pathsep}{os.environ['PATH']}",
            "REAL_CURL": shutil.which("curl"),
            "STUB_LOG": str(self.log),
            "AMOEBA_DIR": str(self.dir),
            "AMOEBA_COMPOSE_URL": COMPOSE.as_uri(),
        }
        for key in ("AMOEBA_VERSION", "AMOEBA_DOMAIN", "AMOEBA_ACME_EMAIL"):
            self.env.pop(key, None)

    def tearDown(self):
        self._tmp.cleanup()

    def install(self, *args, **env):
        return subprocess.run(
            ["bash", str(INSTALL), *args],
            env={**self.env, **env},
            capture_output=True,
            text=True,
            timeout=60,
        )

    def docker_calls(self):
        return self.log.read_text().splitlines() if self.log.exists() else []

    def test_no_start_writes_files_and_pulls_without_starting(self):
        r = self.install("--no-start", AMOEBA_VERSION="0.1.10")
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertEqual((self.dir / "docker-compose.yml").read_text(), COMPOSE.read_text())
        env = (self.dir / ".env").read_text()
        self.assertIn("AMOEBA_VERSION=0.1.10\n", env)
        self.assertNotRegex(env, "(?i)secret|password")
        self.assertEqual(oct((self.dir / ".env").stat().st_mode & 0o777), "0o600")
        calls = self.docker_calls()
        self.assertTrue(any(c.endswith(" pull") for c in calls), calls)
        self.assertFalse(any(" up" in c for c in calls), calls)

    def test_start_only_starts_without_pull(self):
        self.assertEqual(self.install("--no-start").returncode, 0)
        self.log.unlink()
        r = self.install("--start-only")
        self.assertEqual(r.returncode, 0, r.stderr)
        calls = self.docker_calls()
        self.assertTrue(any(c.endswith(" up -d") for c in calls), calls)
        self.assertFalse(any(c.endswith(" pull") for c in calls), calls)
        self.assertIn("http://<this-host>:8080", r.stderr)

    def test_start_only_reads_domain_from_env_file(self):
        self.assertEqual(self.install("--no-start", AMOEBA_DOMAIN="mcp.example.com").returncode, 0)
        r = self.install("--start-only")
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertIn("https://mcp.example.com/mcp/hub", r.stderr)

    def test_start_only_without_install_fails(self):
        r = self.install("--start-only")
        self.assertEqual(r.returncode, 1)
        self.assertIn("run without --start-only first", r.stderr)
        self.assertEqual(self.docker_calls(), [])

    def test_default_installs_and_starts(self):
        r = self.install()
        self.assertEqual(r.returncode, 0, r.stderr)
        calls = self.docker_calls()
        self.assertTrue(any(c.endswith(" pull") for c in calls), calls)
        self.assertTrue(any(c.endswith(" up -d") for c in calls), calls)

    def test_unknown_option_fails(self):
        r = self.install("--bogus")
        self.assertEqual(r.returncode, 2)
        self.assertIn("unknown option: --bogus", r.stderr)


if __name__ == "__main__":
    unittest.main()
