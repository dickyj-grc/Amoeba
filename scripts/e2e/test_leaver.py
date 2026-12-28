"""Tests that someone who leaves the company loses every token they hold."""

from __future__ import annotations

from ssh_client import SshClient

COMPOSE = (
    "cd /opt/amoeba && docker compose -f docker-compose.yml -f docker-compose.e2e.yml --profile leaver"
)


def test_a_leavers_tokens_stop_working(ssh: SshClient, admin_token: str) -> None:
    """Disabled in Keycloak, a person's console, use and admin tokens and their
    Claude connection are refused within leaver_check_minutes + 1 minute, and a
    colleague's go on. Enabled again, signing in restores the account but none
    of those tokens.

    `admin_token` creates a local admin first: the last admin is never cut off.
    """
    ssh.run(f"{COMPOSE} up -d keycloak")
    try:
        print(ssh.run("python3 /opt/amoeba/scripts/e2e/keycloak_leaver.py"))
    finally:
        ssh.run(f"{COMPOSE} rm -sf keycloak")
