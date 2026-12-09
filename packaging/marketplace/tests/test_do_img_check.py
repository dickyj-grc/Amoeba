"""Tests for scripts/do-img-check.sh and the vendored DigitalOcean validator.

    python3 -m unittest discover -s packaging/marketplace/tests

The checksum and output-format tests run anywhere. The others run the script,
which stops rsyslog, empties /var/log and deletes /var/lib/apt/lists, with
either a stub validator or DigitalOcean's real one, which reads /etc, /root,
/home and /opt. They run in sandbox.py's namespace, with each of those paths
bound from a temporary tree, and are skipped where it cannot run.
"""

# @lat: [[release#Installers#1-Click images#Marketplace validator]]

from __future__ import annotations

import hashlib
import re
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

import sandbox  # noqa: E402

HERE = Path(__file__).resolve().parent.parent
SCRIPT = HERE / "scripts" / "do-img-check.sh"
VENDOR = HERE / "vendor" / "marketplace-partners"

# 99-img-check.sh as published at digitalocean/marketplace-partners@fb9f872
# (last changed in 735b351); see vendor/marketplace-partners/README.md.
UPSTREAM_SHA256 = "91ff2b1880439c97ccdc49554c5ed8901b89ef250c8ac5fffe52811c68abac49"

# Paths the script and the validator use, bound from the test's tree.
BINDS = (
    "var/log",
    "var/lib/apt/lists",
    "opt",
    "root",
    "home",
    "etc/os-release",
    "etc/passwd",
    "etc/shadow",
)

STUBS = {
    # Records how it was called.
    "systemctl": 'echo "systemctl $*" >> "$T/calls"\n',
    "ufw": 'if [ -e "$T/ufw-inactive" ]; then echo "Status: inactive"; else echo "Status: active"; fi\n',
    "apt-get": 'echo "apt-get $*" >> "$T/calls"\n'
    'if [ "$*" = "--just-print upgrade" ] && [ -e "$T/pending" ]; then cat "$T/pending"; fi\n',
    "cloud-init": "exit 0\n",
    "clear": "exit 0\n",
}


def esc(code: str, text: str) -> str:
    return f"\x1b[{code}m{text}\x1b[0m"


def summary(passed: int, warned: int, failed: int) -> str:
    """The last lines of 99-img-check.sh, as it prints them."""
    return (
        "---\n"
        f"{esc('1', f'{passed} Tests PASSED')}\n"
        f"{esc('1', f'{warned} WARNINGS')}\n"
        f"{esc('1', f'{failed} Tests FAILED')}\n"
        "---\n"
    )


class VendoredValidatorTest(unittest.TestCase):
    def test_checksum_matches_upstream(self):
        data = (VENDOR / "99-img-check.sh").read_bytes()
        self.assertNotIn(b"\r\n", data)
        self.assertEqual(hashlib.sha256(data).hexdigest(), UPSTREAM_SHA256)
        recorded = (VENDOR / "99-img-check.sh.sha256").read_text().split()
        self.assertEqual(recorded, [UPSTREAM_SHA256, "99-img-check.sh"])

    def test_summary_lines_the_script_reads_are_there(self):
        source = (VENDOR / "99-img-check.sh").read_text()
        self.assertIn(r'echo -en "\e[1m${WARN} WARNINGS\e[0m\n"', source)
        self.assertIn(r'echo -en "\e[1m${FAIL} Tests FAILED\e[0m\n"', source)
        self.assertIn("[FAIL]", source)
        self.assertIn("[WARN]", source)


class TemplateTest(unittest.TestCase):
    """amoeba.pkr.hcl as text: `packer validate` checks syntax, not these choices."""

    def setUp(self):
        self.hcl = (HERE / "amoeba.pkr.hcl").read_text()

    def test_digitalocean_source_asks_for_no_agent(self):
        source = re.search(r'source "digitalocean" "amoeba" \{(.*?)\n\}', self.hcl, re.S).group(1)
        self.assertRegex(source, r"(?m)^\s*droplet_agent\s*=\s*false\s*$")
        self.assertRegex(source, r"(?m)^\s*monitoring\s*=\s*false\s*$")

    def test_validator_runs_last_and_only_on_digitalocean(self):
        img_check = self.hcl.index("python3 /root/img_check.py")
        validator = self.hcl.index("bash /root/do-img-check.sh /root/marketplace-partners")
        self.assertLess(img_check, validator)
        self.assertNotIn('provisioner "', self.hcl[validator:])
        for block in re.findall(r'provisioner "[a-z]+" \{(.*?)\n  \}', self.hcl, re.S):
            if "do-img-check" in block or "marketplace-partners" in block:
                self.assertIn('only = ["digitalocean.amoeba"]', re.sub(r"\s+", " ", block))


@unittest.skipUnless(sandbox.namespaces_work(), "needs unprivileged user and mount namespaces (unshare -rm)")
class DoImgCheckTest(unittest.TestCase):
    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory()
        self.t = Path(self._tmp.name)
        fs = sandbox.make_dirs(self.t, ("var/log", "var/lib/apt/lists", "opt", "root", "home"))
        (fs / "etc").mkdir()
        (fs / "etc/os-release").write_text('NAME="Ubuntu"\nVERSION_ID="24.04"\nID=ubuntu\n')
        (fs / "etc/passwd").write_text("root:x:0:0:root:/root:/bin/bash\nnobody:x:65534:65534::/nonexistent:/usr/sbin/nologin\n")
        (fs / "etc/shadow").write_text("root:!:20000:0:99999:7:::\nnobody:*:20000:0:99999:7:::\n")
        # What the build VM writes after cleanup.sh: the script must empty it.
        (fs / "var/log/kern.log").write_text("[UFW BLOCK] IN=eth0 SRC=192.0.2.1 DST=198.51.100.2 PROTO=TCP DPT=23\n" * 3)
        (fs / "var/log/auth.log").write_text("sshd[1]: Accepted publickey for root from 192.0.2.1 port 50000 ssh2\n" * 3)
        (fs / "var/lib/apt/lists/archive.ubuntu.com_ubuntu_dists_noble_InRelease").write_text("x")
        for name, body in STUBS.items():
            sandbox.stub(self.t, name, body)
        self.validator_dir = self.t / "validator"

    def tearDown(self):
        self._tmp.cleanup()

    def stub_validator(self, output: str, status: int = 0, checksum: str | None = None) -> Path:
        """A 99-img-check.sh that records what it saw, prints output and exits with status."""
        self.validator_dir.mkdir(exist_ok=True)
        (self.validator_dir / "output").write_text(output)
        script = self.validator_dir / "99-img-check.sh"
        script.write_text(
            "#!/bin/bash\n"
            f'T="{self.t}"\n'
            'echo ran > "$T/validator-ran"\n'
            'wc -c < /var/log/kern.log > "$T/kern-log-size"\n'
            "touch /var/lib/apt/lists/fresh-from-validator\n"
            f'cat "{self.validator_dir}/output"\n'
            f"exit {status}\n"
        )
        digest = checksum or hashlib.sha256(script.read_bytes()).hexdigest()
        (self.validator_dir / "99-img-check.sh.sha256").write_text(f"{digest}  99-img-check.sh\n")
        return self.validator_dir

    def run_script(self, validator_dir: Path) -> subprocess.CompletedProcess:
        return sandbox.run(self, self.t, BINDS, [str(SCRIPT), str(validator_dir)])

    def calls(self) -> str:
        path = self.t / "calls"
        return path.read_text() if path.exists() else ""

    def lists(self) -> list[str]:
        return sorted(p.name for p in (self.t / "fs/var/lib/apt/lists").iterdir())

    # Stub validator: how the script reads results.

    def test_clean_result_passes_after_emptying_logs(self):
        result = self.run_script(self.stub_validator("[PASS] all good\n" + summary(12, 0, 0)))
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("[PASS] all good", result.stdout)
        self.assertIn("0 failed, 0 warning(s)", result.stdout)
        self.assertEqual((self.t / "kern-log-size").read_text().strip(), "0")
        self.assertEqual((self.t / "fs/var/log/auth.log").stat().st_size, 0)
        self.assertIn("systemctl stop syslog.socket rsyslog.service", self.calls())
        self.assertEqual(self.lists(), [".sandbox"])

    def test_warning_fails_although_the_validator_exits_0(self):
        out = esc("93", "[WARN]") + " un-cleared log file, /var/log/kern.log found\n" + summary(11, 1, 0)
        result = self.run_script(self.stub_validator(out, status=0))
        self.assertEqual(result.returncode, 1)
        self.assertIn("0 failed, 1 warning(s)", result.stdout)
        self.assertIn("0 failures and 0 warnings", result.stderr)

    def test_failure_fails(self):
        out = esc("41", "[FAIL]") + " DigitalOcean directory detected.\n" + summary(11, 0, 1)
        result = self.run_script(self.stub_validator(out, status=1))
        self.assertEqual(result.returncode, 1)
        self.assertIn("exit status 1, 1 failed", result.stdout)

    def test_printed_but_uncounted_finding_fails(self):
        out = esc("41", "[FAIL]") + " User alice has a password set on their account.\n" + summary(12, 0, 0)
        result = self.run_script(self.stub_validator(out, status=0))
        self.assertEqual(result.returncode, 1)
        self.assertIn("0 failed, 0 warning(s), 1 [FAIL]/[WARN] line(s)", result.stdout)

    def test_counted_finding_fails_without_a_printed_marker(self):
        # Should a later validator print findings differently, its counts still count.
        for warned, failed in ((1, 0), (0, 1)):
            with self.subTest(warned=warned, failed=failed):
                result = self.run_script(self.stub_validator(summary(11, warned, failed), status=0))
                self.assertEqual(result.returncode, 1)
                self.assertIn(f"{failed} failed, {warned} warning(s), 0 [FAIL]/[WARN] line(s)", result.stdout)

    def test_non_zero_exit_fails_even_with_a_clean_summary(self):
        result = self.run_script(self.stub_validator(summary(12, 0, 0), status=1))
        self.assertEqual(result.returncode, 1)

    def test_missing_summary_fails(self):
        result = self.run_script(self.stub_validator("Error encountered\n", status=0))
        self.assertEqual(result.returncode, 1)
        self.assertIn("no summary", result.stderr)
        # The lists the validator's apt-get update wrote are still removed.
        self.assertEqual(self.lists(), [".sandbox"])

    def test_checksum_mismatch_does_not_run_the_validator(self):
        result = self.run_script(self.stub_validator(summary(12, 0, 0), checksum="0" * 64))
        self.assertEqual(result.returncode, 1)
        self.assertIn("does not match its checksum", result.stderr)
        self.assertFalse((self.t / "validator-ran").exists())

    # DigitalOcean's real validator, unmodified, on a fake image.

    def real_validator(self) -> Path:
        shutil.copytree(VENDOR, self.validator_dir)
        return self.validator_dir

    def test_real_validator_passes_a_clean_image(self):
        result = self.run_script(self.real_validator())
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("All Tests Passed!", result.stdout)
        self.assertIn("0 failed, 0 warning(s), 0 [FAIL]/[WARN] line(s)", result.stdout)
        self.assertIn("apt-get -y update", self.calls())
        self.assertEqual(self.lists(), [".sandbox"])

    def test_real_validator_fails_the_digitalocean_agent(self):
        (self.t / "fs/opt/digitalocean").mkdir()
        result = self.run_script(self.real_validator())
        self.assertEqual(result.returncode, 1)
        self.assertIn("DigitalOcean directory detected", result.stdout)
        self.assertIn("exit status 1, 1 failed", result.stdout)

    def test_real_validator_fails_pending_security_updates(self):
        (self.t / "pending").write_text(
            "Inst libssl3t64 [3.0.13-0ubuntu3.5] (3.0.13-0ubuntu3.6 Ubuntu:24.04/noble-security [amd64])\n"
            "Conf libssl3t64 (3.0.13-0ubuntu3.6 Ubuntu:24.04/noble-security [amd64])\n"
        )
        result = self.run_script(self.real_validator())
        self.assertEqual(result.returncode, 1)
        self.assertIn("1 security updates available", result.stdout)

    def test_real_validator_firewall_warning_fails(self):
        (self.t / "ufw-inactive").write_text("")
        result = self.run_script(self.real_validator())
        self.assertEqual(result.returncode, 1)
        # The validator itself exits 0 and calls the scan clean.
        self.assertIn("exit status 0, 0 failed, 1 warning(s)", result.stdout)
        self.assertIn("All Tests Passed!", result.stdout)

    def test_real_validator_warns_on_a_dated_looking_log_directory(self):
        # Seen on the first live build (Run 7a): Ubuntu's own log directory
        # matches the validator's /var/log/*-???????? archive pattern.
        (self.t / "fs/var/log/unattended-upgrades").mkdir()
        result = self.run_script(self.real_validator())
        self.assertEqual(result.returncode, 1)
        self.assertIn("Log archive /var/log/unattended-upgrades found", result.stdout)
        self.assertIn("exit status 0, 0 failed, 1 warning(s)", result.stdout)

    def test_real_validator_user_password_is_printed_but_not_counted(self):
        fs = self.t / "fs"
        with open(fs / "etc/passwd", "a") as f:
            f.write("alice:x:1000:1000::/home/alice:/bin/bash\n")
        with open(fs / "etc/shadow", "a") as f:
            f.write("alice:$6$salt$hash:20000:0:99999:7:::\n")
        result = self.run_script(self.real_validator())
        self.assertEqual(result.returncode, 1)
        self.assertIn("User alice has a password set", result.stdout)
        self.assertIn("exit status 0, 0 failed, 0 warning(s), 1 [FAIL]/[WARN] line(s)", result.stdout)


if __name__ == "__main__":
    unittest.main()
