#!/usr/bin/env python3
"""Checks a built Amoeba 1-Click image before it is snapshotted.

Runs on the build VM as the last Packer step (after scripts/cleanup.sh), in the
spirit of DigitalOcean's marketplace-partners img_check.sh, plus the checks
that matter for Amoeba: the image must not carry a started container, the
amoeba-data volume, or any secret, because each VM generates its own on first
boot.

    python3 img_check.py            # checks /
    python3 img_check.py --root DIR # checks a mounted image or a test tree
    python3 img_check.py --strict   # warnings fail too

Failures exit 1. Warnings (logs written after cleanup, /tmp) only print.
Standard library only: it runs with the build VM's python3.
"""

# @lat: [[release#Installers#1-Click images#Image check]]

from __future__ import annotations

import argparse
import os
import re
import sys
from dataclasses import dataclass
from pathlib import Path

FAIL = "FAIL"
WARN = "WARN"

# Ports the image's ufw must allow (or limit): SSH, HTTPS redirect, HTTPS, and
# the quick start's console and MCP endpoint.
REQUIRED_PORTS = (22, 80, 443, 8080)

HISTORY_FILES = (".bash_history", ".lesshst", ".viminfo", ".python_history", ".wget-hsts", ".mysql_history")

# Executables the first boot and login need, relative to the root.
REQUIRED_EXECUTABLES = (
    "opt/amoeba/install.sh",
    "var/lib/cloud/scripts/per-instance/001_amoeba",
    "etc/update-motd.d/99-one-click",
)
REQUIRED_FILES = ("opt/amoeba/docker-compose.yml", "opt/amoeba/.env")

# A .env line naming a secret (as the e2e and hardened setups use) must not be
# baked into the image; the quick start keeps its secrets in the data volume.
SECRET_KEY = re.compile(r"(SECRET|PASSWORD|TOKEN|PRIVATE_KEY)", re.IGNORECASE)

ROTATED_LOG = re.compile(r"(\.gz|\.\d+|\.old|-\d{8})$")

# DigitalOcean's droplet agent and metrics agent, as their installers lay them
# out (see scripts/cleanup.sh). DigitalOcean's Marketplace validator fails an
# image with /opt/digitalocean.
DO_AGENT_PATHS = (
    "opt/digitalocean",
    "var/lib/digitalocean/droplet-agent-install",
    "etc/systemd/system/droplet-agent-install-retry.timer",
    "etc/systemd/system/droplet-agent-install-retry.service",
    "etc/cron.hourly/droplet-agent-install",
)
DO_AGENT_PACKAGES = ("droplet-agent", "droplet-agent-keyring", "do-agent")
DO_AGENT_REPO = re.compile(r"repos-droplet\.digitalocean\.com|repos\.insights\.digitalocean\.com")


@dataclass(frozen=True)
class Finding:
    level: str
    check: str
    message: str

    def __str__(self) -> str:
        return f"[{self.level}] {self.check}: {self.message}"


def _homes(root: Path) -> list[Path]:
    homes = [root / "root"]
    home = root / "home"
    if home.is_dir():
        homes.extend(sorted(p for p in home.iterdir() if p.is_dir()))
    return homes


def _nonempty(path: Path) -> bool:
    try:
        return path.is_file() and path.stat().st_size > 0
    except OSError:
        return False


def _rel(root: Path, path: Path) -> str:
    return "/" + str(path.relative_to(root))


def check_ssh(root: Path) -> list[Finding]:
    """No authorized key of the build, no host key of the build VM."""
    out = []
    for home in _homes(root):
        keys = home / ".ssh" / "authorized_keys"
        if _nonempty(keys):
            out.append(Finding(FAIL, "ssh", f"{_rel(root, keys)} is not empty"))
    ssh = root / "etc" / "ssh"
    if ssh.is_dir():
        for key in sorted(ssh.glob("ssh_host_*_key")):
            out.append(Finding(FAIL, "ssh", f"host key {_rel(root, key)} would be shared by every VM"))
    return out


def check_passwords(root: Path) -> list[Finding]:
    """Every account's password is locked: SSH keys only, as on the base image."""
    shadow = root / "etc" / "shadow"
    if not shadow.is_file():
        return []
    out = []
    for line in shadow.read_text(errors="replace").splitlines():
        fields = line.split(":")
        if len(fields) < 2 or not fields[0]:
            continue
        user, pw = fields[0], fields[1]
        if pw == "":
            out.append(Finding(FAIL, "passwords", f"{user} can log in without a password"))
        elif not pw.startswith(("!", "*")):
            out.append(Finding(FAIL, "passwords", f"{user} has a password set"))
    return out


def check_history(root: Path) -> list[Finding]:
    out = []
    for home in _homes(root):
        for name in HISTORY_FILES:
            path = home / name
            if _nonempty(path):
                out.append(Finding(WARN, "history", f"{_rel(root, path)} is not empty"))
    return out


def check_logs(root: Path) -> list[Finding]:
    """Rotated or non-empty logs; journald's own files are skipped."""
    logs = root / "var" / "log"
    if not logs.is_dir():
        return []
    out = []
    for dirpath, dirnames, filenames in os.walk(logs):
        if Path(dirpath) == logs and "journal" in dirnames:
            dirnames.remove("journal")
        for name in sorted(filenames):
            path = Path(dirpath) / name
            if ROTATED_LOG.search(name):
                out.append(Finding(WARN, "logs", f"rotated log {_rel(root, path)}"))
            elif _nonempty(path):
                out.append(Finding(WARN, "logs", f"{_rel(root, path)} is not empty"))
    return out


def check_apt(root: Path) -> list[Finding]:
    out = []
    archives = root / "var" / "cache" / "apt" / "archives"
    if archives.is_dir() and any(archives.glob("*.deb")):
        out.append(Finding(FAIL, "apt", "downloaded packages in /var/cache/apt/archives (run apt-get clean)"))
    lists = root / "var" / "lib" / "apt" / "lists"
    if lists.is_dir() and any(p.is_file() and p.name not in ("lock",) for p in lists.iterdir()):
        out.append(Finding(WARN, "apt", "package lists in /var/lib/apt/lists"))
    return out


def check_cloud_init(root: Path) -> list[Finding]:
    """No instance state, or the first boot would not count as a new instance."""
    instances = root / "var" / "lib" / "cloud" / "instances"
    if instances.is_dir() and any(instances.iterdir()):
        return [Finding(FAIL, "cloud-init", "/var/lib/cloud/instances is not empty")]
    return []


def check_machine_id(root: Path) -> list[Finding]:
    if _nonempty(root / "etc" / "machine-id"):
        return [Finding(WARN, "machine-id", "/etc/machine-id is set; every VM would share it")]
    return []


def check_tmp(root: Path) -> list[Finding]:
    out = []
    for name in ("tmp", "var/tmp"):
        tmp = root / name
        if tmp.is_dir():
            left = sorted(p.name for p in tmp.iterdir() if not p.name.startswith("systemd-private-"))
            if left:
                out.append(Finding(WARN, "tmp", f"/{name} holds {', '.join(left[:5])}"))
    return out


def check_amoeba_state(root: Path) -> list[Finding]:
    """Nothing Amoeba makes on first start: container, data volume, secrets."""
    out = []
    docker = root / "var" / "lib" / "docker"
    volumes = docker / "volumes"
    if volumes.is_dir():
        for vol in sorted(volumes.iterdir()):
            if vol.is_dir():
                out.append(Finding(FAIL, "amoeba", f"docker volume {vol.name} exists; the image would carry its state"))
    containers = docker / "containers"
    if containers.is_dir() and any(containers.iterdir()):
        out.append(Finding(FAIL, "amoeba", "a docker container exists; the build must not start Amoeba"))
    env = root / "opt" / "amoeba" / ".env"
    if env.is_file():
        for line in env.read_text(errors="replace").splitlines():
            key, sep, value = line.partition("=")
            if sep and SECRET_KEY.search(key) and value.strip():
                out.append(Finding(FAIL, "amoeba", f"/opt/amoeba/.env sets {key.strip()}; secrets are made on first boot"))
    return out


def _dpkg_states(status: str) -> dict[str, str]:
    """Package name to dpkg state ("installed", "config-files", ...) from /var/lib/dpkg/status."""
    states = {}
    for stanza in status.split("\n\n"):
        fields = dict(line.split(": ", 1) for line in stanza.splitlines() if ": " in line and not line[0].isspace())
        if "Package" in fields and "Status" in fields:
            states[fields["Package"]] = fields["Status"].split()[-1]
    return states


def check_do_agents(root: Path) -> list[Finding]:
    """No DigitalOcean agent: not its files, its package or its apt repository."""
    out = []
    for rel in DO_AGENT_PATHS:
        if (root / rel).exists():
            out.append(Finding(FAIL, "do-agent", f"/{rel} exists"))
    status = root / "var" / "lib" / "dpkg" / "status"
    if status.is_file():
        states = _dpkg_states(status.read_text(errors="replace"))
        for pkg in DO_AGENT_PACKAGES:
            if states.get(pkg, "not-installed") != "not-installed":
                out.append(Finding(FAIL, "do-agent", f"package {pkg} is {states[pkg]}; purge it"))
    apt = root / "etc" / "apt"
    sources = [apt / "sources.list"]
    if (apt / "sources.list.d").is_dir():
        sources += sorted((apt / "sources.list.d").iterdir())
    for path in sources:
        if path.is_file() and DO_AGENT_REPO.search(path.read_text(errors="replace")):
            out.append(Finding(FAIL, "do-agent", f"{_rel(root, path)} has a DigitalOcean agent repository"))
    return out


def check_amoeba_files(root: Path) -> list[Finding]:
    out = []
    for rel in REQUIRED_FILES:
        if not (root / rel).is_file():
            out.append(Finding(FAIL, "files", f"/{rel} is missing"))
    for rel in REQUIRED_EXECUTABLES:
        path = root / rel
        if not path.is_file():
            out.append(Finding(FAIL, "files", f"/{rel} is missing"))
        elif not os.access(path, os.X_OK):
            out.append(Finding(FAIL, "files", f"/{rel} is not executable"))
    return out


def ufw_ports(user_rules: str) -> set[int]:
    """Ports with an incoming allow or limit rule in ufw's user.rules (v4 or v6)."""
    ports = set()
    for line in user_rules.splitlines():
        # ### tuple ### allow tcp 8080 0.0.0.0/0 any 0.0.0.0/0 in
        m = re.match(r"^### tuple ### (allow|limit) (?:tcp|any) (\d+) \S+ \S+ \S+ in\b", line)
        if m:
            ports.add(int(m.group(2)))
    return ports


def check_firewall(root: Path) -> list[Finding]:
    conf = root / "etc" / "ufw" / "ufw.conf"
    if not conf.is_file():
        return [Finding(FAIL, "firewall", "ufw is not installed")]
    if not re.search(r"^ENABLED=yes\s*$", conf.read_text(errors="replace"), re.MULTILINE):
        return [Finding(FAIL, "firewall", "ufw is not enabled")]
    rules = root / "etc" / "ufw" / "user.rules"
    allowed = ufw_ports(rules.read_text(errors="replace")) if rules.is_file() else set()
    missing = [str(p) for p in REQUIRED_PORTS if p not in allowed]
    if missing:
        return [Finding(FAIL, "firewall", f"ufw does not allow port(s) {', '.join(missing)}")]
    return []


CHECKS = (
    check_ssh,
    check_passwords,
    check_history,
    check_logs,
    check_apt,
    check_cloud_init,
    check_machine_id,
    check_tmp,
    check_amoeba_state,
    check_amoeba_files,
    check_firewall,
    check_do_agents,
)


def run(root: Path) -> list[Finding]:
    findings: list[Finding] = []
    for check in CHECKS:
        findings.extend(check(root))
    return findings


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--root", default="/", type=Path, help="filesystem root to check (default: /)")
    parser.add_argument("--strict", action="store_true", help="fail on warnings too")
    args = parser.parse_args(argv)

    findings = run(args.root)
    for f in findings:
        print(f)
    fails = sum(f.level == FAIL for f in findings)
    warns = len(findings) - fails
    print(f"img_check: {fails} failure(s), {warns} warning(s)")
    if fails or (args.strict and warns):
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
