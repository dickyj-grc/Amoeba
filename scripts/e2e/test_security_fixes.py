"""Amoeba's security fixes and protections, one test per check.

security_fixes.py does the work on the droplet, with a gateway of its own next
to the one the other tests use. security-e2e.yml runs the same script on every
pull request.
"""

from __future__ import annotations

import os

import pytest

from security_fixes import CHECKS
from ssh_client import SshClient


@pytest.mark.parametrize("advisory", CHECKS)
def test_security_fix_holds(ssh: SshClient, advisory: str) -> None:
    image = os.environ.get("AMOEBA_E2E_IMAGE") or "ghcr.io/dickyj-grc/amoeba:latest"
    script = "python3 /opt/amoeba/scripts/e2e/security_fixes.py"
    # In one stream, so a failure shows every check and the gateway's log.
    print(ssh.run(f"{script} --image {image} {advisory} 2>&1"))
