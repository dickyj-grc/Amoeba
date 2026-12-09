"""Tests for img_check.py against fake image trees.

    python3 -m unittest discover -s packaging/marketplace/tests
"""

import io
import os
import sys
import tempfile
import unittest
from contextlib import redirect_stdout
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))

import img_check  # noqa: E402

UFW_RULES = """*filter
### RULES ###
### tuple ### limit tcp 22 0.0.0.0/0 any 0.0.0.0/0 in
-A ufw-user-input -p tcp --dport 22 -j ufw-user-limit-accept
### tuple ### allow tcp 80 0.0.0.0/0 any 0.0.0.0/0 in
### tuple ### allow tcp 443 0.0.0.0/0 any 0.0.0.0/0 in
### tuple ### allow tcp 8080 0.0.0.0/0 any 0.0.0.0/0 in
### END RULES ###
COMMIT
"""


def write(root: Path, rel: str, text: str = "", mode: int = 0o644) -> Path:
    path = root / rel
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(text)
    path.chmod(mode)
    return path


def clean_image(root: Path) -> None:
    """A tree that passes every check, as cleanup.sh should leave it."""
    write(root, "opt/amoeba/docker-compose.yml", "services: {}\n")
    write(root, "opt/amoeba/.env", "AMOEBA_VERSION=0.1\nAMOEBA_DOMAIN=\nAMOEBA_ACME_EMAIL=\n", 0o600)
    write(root, "opt/amoeba/install.sh", "#!/bin/bash\n", 0o755)
    write(root, "var/lib/cloud/scripts/per-instance/001_amoeba", "#!/bin/bash\n", 0o755)
    write(root, "etc/update-motd.d/99-one-click", "#!/bin/sh\n", 0o755)
    write(root, "etc/ufw/ufw.conf", "# comment\nENABLED=yes\nLOGLEVEL=low\n")
    write(root, "etc/ufw/user.rules", UFW_RULES)
    write(root, "etc/shadow", "root:*:20000:0:99999:7:::\nubuntu:!:20000:0:99999:7:::\n", 0o600)
    write(root, "etc/machine-id", "")
    write(root, "etc/ssh/sshd_config", "PermitRootLogin prohibit-password\n")
    write(root, "etc/ssh/revoked_keys", "", 0o600)
    write(root, "root/.ssh/.keep", "")
    write(root, "var/log/syslog", "")
    write(root, "var/log/journal/abc/system.journal", "binary")
    (root / "var/lib/cloud/instances").mkdir(parents=True)
    (root / "var/lib/docker/volumes").mkdir(parents=True)
    write(root, "var/lib/docker/volumes/metadata.db", "x")
    (root / "var/lib/docker/containers").mkdir(parents=True)
    (root / "var/cache/apt/archives").mkdir(parents=True)
    (root / "var/lib/apt/lists").mkdir(parents=True)
    (root / "tmp").mkdir()


class ImgCheckTest(unittest.TestCase):
    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory()
        self.root = Path(self._tmp.name)
        clean_image(self.root)

    def tearDown(self):
        self._tmp.cleanup()

    def levels(self, check: str) -> list[str]:
        return [f.level for f in img_check.run(self.root) if f.check == check]

    def test_clean_image_passes(self):
        self.assertEqual(img_check.run(self.root), [])
        with redirect_stdout(io.StringIO()):
            self.assertEqual(img_check.main(["--root", str(self.root), "--strict"]), 0)

    def test_authorized_keys_fail(self):
        write(self.root, "root/.ssh/authorized_keys", "ssh-ed25519 AAAA packer\n")
        write(self.root, "home/ubuntu/.ssh/authorized_keys", "ssh-ed25519 AAAA packer\n")
        self.assertEqual(self.levels("ssh"), ["FAIL", "FAIL"])

    def test_empty_authorized_keys_pass(self):
        write(self.root, "root/.ssh/authorized_keys", "")
        self.assertEqual(self.levels("ssh"), [])

    def test_host_keys_fail(self):
        write(self.root, "etc/ssh/ssh_host_ed25519_key", "secret", 0o600)
        write(self.root, "etc/ssh/ssh_host_ed25519_key.pub", "public")
        findings = [f for f in img_check.run(self.root) if f.check == "ssh"]
        self.assertEqual(len(findings), 1)
        self.assertIn("ssh_host_ed25519_key", findings[0].message)

    def test_password_set_or_empty_fails(self):
        write(self.root, "etc/shadow", "root:$6$salt$hash:1::::::\nbob::1::::::\nsys:*:1::::::\n")
        messages = [f.message for f in img_check.run(self.root) if f.check == "passwords"]
        self.assertEqual(messages, ["root has a password set", "bob can log in without a password"])

    def test_history_warns(self):
        write(self.root, "root/.bash_history", "ls\n")
        self.assertEqual(self.levels("history"), ["WARN"])

    def test_logs_warn_but_journal_is_skipped(self):
        write(self.root, "var/log/auth.log", "sshd: accepted\n")
        write(self.root, "var/log/syslog.1", "")
        write(self.root, "var/log/apt/history.log.2.gz", "")
        self.assertEqual(self.levels("logs"), ["WARN", "WARN", "WARN"])

    def test_cached_debs_fail_lists_warn(self):
        write(self.root, "var/cache/apt/archives/docker-ce.deb", "x")
        write(self.root, "var/lib/apt/lists/archive.ubuntu.com_Release", "x")
        self.assertEqual(self.levels("apt"), ["FAIL", "WARN"])

    def test_cloud_init_instance_fails(self):
        (self.root / "var/lib/cloud/instances/i-123").mkdir()
        self.assertEqual(self.levels("cloud-init"), ["FAIL"])

    def test_machine_id_warns(self):
        write(self.root, "etc/machine-id", "0123456789abcdef\n")
        self.assertEqual(self.levels("machine-id"), ["WARN"])

    def test_tmp_warns_except_systemd_private(self):
        (self.root / "tmp/systemd-private-abc").mkdir()
        self.assertEqual(self.levels("tmp"), [])
        write(self.root, "tmp/amoeba/install.sh", "")
        self.assertEqual(self.levels("tmp"), ["WARN"])

    def test_data_volume_or_container_fails(self):
        (self.root / "var/lib/docker/volumes/amoeba_amoeba-data/_data").mkdir(parents=True)
        (self.root / "var/lib/docker/containers/abc123").mkdir()
        messages = [f.message for f in img_check.run(self.root) if f.check == "amoeba"]
        self.assertEqual(len(messages), 2)
        self.assertIn("amoeba_amoeba-data", messages[0])

    def test_secret_in_env_fails(self):
        write(self.root, "opt/amoeba/.env", "AMOEBA_VERSION=0.1\nAMOEBA_LOCAL_JWT_SECRET=abc\nAMOEBA_AGE_SECRET_KEY=\n")
        messages = [f.message for f in img_check.run(self.root) if f.check == "amoeba"]
        self.assertEqual(len(messages), 1)
        self.assertIn("AMOEBA_LOCAL_JWT_SECRET", messages[0])

    def test_missing_or_non_executable_files_fail(self):
        (self.root / "opt/amoeba/docker-compose.yml").unlink()
        os.chmod(self.root / "etc/update-motd.d/99-one-click", 0o644)
        messages = [f.message for f in img_check.run(self.root) if f.check == "files"]
        self.assertEqual(
            messages,
            ["/opt/amoeba/docker-compose.yml is missing", "/etc/update-motd.d/99-one-click is not executable"],
        )

    def test_firewall_disabled_fails(self):
        write(self.root, "etc/ufw/ufw.conf", "ENABLED=no\n")
        self.assertEqual(self.levels("firewall"), ["FAIL"])

    def test_firewall_missing_port_fails(self):
        write(self.root, "etc/ufw/user.rules", UFW_RULES.replace("allow tcp 8080", "deny tcp 8080"))
        findings = [f for f in img_check.run(self.root) if f.check == "firewall"]
        self.assertEqual(len(findings), 1)
        self.assertIn("8080", findings[0].message)

    def test_ufw_ports_reads_v6_and_any_protocol(self):
        rules = "### tuple ### allow any 443 ::/0 any ::/0 in\n### tuple ### allow tcp 9000 0.0.0.0/0 any 0.0.0.0/0 out\n"
        self.assertEqual(img_check.ufw_ports(rules), {443})

    def test_warnings_fail_only_when_strict(self):
        write(self.root, "root/.bash_history", "ls\n")
        with redirect_stdout(io.StringIO()):
            self.assertEqual(img_check.main(["--root", str(self.root)]), 0)
            self.assertEqual(img_check.main(["--root", str(self.root), "--strict"]), 1)

    def test_do_agent_files_fail(self):
        (self.root / "opt/digitalocean/bin").mkdir(parents=True)
        write(self.root, "etc/systemd/system/droplet-agent-install-retry.timer", "[Timer]\n")
        messages = [f.message for f in img_check.run(self.root) if f.check == "do-agent"]
        self.assertEqual(
            messages,
            ["/opt/digitalocean exists", "/etc/systemd/system/droplet-agent-install-retry.timer exists"],
        )
        self.assertEqual(self.levels("do-agent"), ["FAIL", "FAIL"])

    def test_do_agent_packages_fail_unless_purged(self):
        write(
            self.root,
            "var/lib/dpkg/status",
            "Package: docker-ce\nStatus: install ok installed\nVersion: 5:29.10.1\n\n"
            "Package: droplet-agent\nStatus: install ok installed\nDescription: agent\n multi-line\n\n"
            "Package: do-agent\nStatus: deinstall ok config-files\n\n"
            "Package: droplet-agent-keyring\nStatus: purge ok not-installed\n",
        )
        messages = [f.message for f in img_check.run(self.root) if f.check == "do-agent"]
        self.assertEqual(
            messages,
            ["package droplet-agent is installed; purge it", "package do-agent is config-files; purge it"],
        )

    def test_do_agent_repository_fails(self):
        write(
            self.root,
            "etc/apt/sources.list.d/droplet-agent.list",
            "deb [signed-by=/usr/share/keyrings/droplet-agent-keyring.gpg] "
            "https://repos-droplet.digitalocean.com/apt/droplet-agent main main\n",
        )
        write(self.root, "etc/apt/sources.list.d/agent.sources", "URIs: https://repos.insights.digitalocean.com/apt/do-agent\n")
        write(self.root, "etc/apt/sources.list.d/docker.list", "deb https://download.docker.com/linux/ubuntu noble stable\n")
        write(self.root, "etc/apt/sources.list", "")
        messages = [f.message for f in img_check.run(self.root) if f.check == "do-agent"]
        self.assertEqual(len(messages), 2)
        self.assertIn("/etc/apt/sources.list.d/agent.sources", messages[0])
        self.assertIn("/etc/apt/sources.list.d/droplet-agent.list", messages[1])

    def test_failure_exits_nonzero(self):
        write(self.root, "root/.ssh/authorized_keys", "ssh-rsa AAAA\n")
        out = io.StringIO()
        with redirect_stdout(out):
            self.assertEqual(img_check.main(["--root", str(self.root)]), 1)
        self.assertIn("1 failure(s)", out.getvalue())


if __name__ == "__main__":
    unittest.main()
