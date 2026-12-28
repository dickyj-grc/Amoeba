"""Deploying from source the way an agent does: amoeba-mcp's deploy_service.

The app comes from `amoeba-admin new-app` (the deploy-to-amoeba skill's first
step), run in the gateway's container. amoeba-mcp runs on the droplet from
its published image, over stdio, with a `deployer` user's token: it builds
the Dockerfile with the host's Docker, installs the app through the gateway,
and the app then answers through the gateway. A deployer manages only its
own apps.
"""

from __future__ import annotations

import json
import os
import shlex

import pytest
import requests

from conftest import auth_header, create_user, login
from ssh_client import SshClient

APP = "e2e-deployed"
MCP_IMAGE = "ghcr.io/dickyj-grc/amoeba-mcp:latest"
# The gateway as amoeba-mcp on the droplet reaches it: Caddy on port 80.
GATEWAY_URL = os.environ.get("E2E_GATEWAY_URL_ON_HOST", "http://127.0.0.1")
COMPOSE = "cd /opt/amoeba && docker compose exec -T orchestrator"


@pytest.fixture(scope="module")
def deployer_token(base_url: str, admin_token: str) -> str:
    create_user(base_url, admin_token, "e2e-deployer", "deployer-password-123", ["deployer"])
    return login(base_url, "e2e-deployer", "deployer-password-123")


@pytest.fixture(scope="module")
def context_b64(ssh: SshClient) -> str:
    """A scaffolded Python HTTP app, as the base64 tarball deploy_service takes."""
    ssh.run(f"{COMPOSE} rm -rf /tmp/{APP}")
    ssh.run(
        f"{COMPOSE} amoeba-admin new-app {APP} --kind http --lang python --dir /tmp/{APP}",
        timeout=60,
    )
    return ssh.run(f"{COMPOSE} tar -C /tmp/{APP} -cf - . | base64 -w0", timeout=60).strip()


def mcp_session(ssh: SshClient, token: str, messages: list[dict], timeout: int = 900) -> list[dict]:
    """Runs amoeba-mcp over stdio with `messages` and returns every JSON-RPC
    reply. Stdin stays open until the last reply arrives, then closes, so the
    server finishes its work and exits."""
    lines = "\n".join(json.dumps(m) for m in messages) + "\n"
    wanted = sum(1 for m in messages if "id" in m)
    script = f"""set -u
d=$(mktemp -d); cd "$d"; mkfifo in
printf %s {shlex.quote(lines)} > msgs
docker run -i --rm --network host -v /var/run/docker.sock:/var/run/docker.sock \\
  -e AMOEBA_URL={shlex.quote(GATEWAY_URL)} -e AMOEBA_TOKEN={shlex.quote(token)} -e AMOEBA_ORG=org_e2e \\
  {MCP_IMAGE} < in > out 2> err &
pid=$!
exec 3> in
cat msgs >&3
end=$((SECONDS + {timeout}))
while [ "$(grep -c '^{{' out || true)" -lt {wanted} ] && [ $SECONDS -lt $end ] && kill -0 $pid 2>/dev/null; do sleep 2; done
exec 3>&-
wait $pid || true
cat out
tail -n 20 err >&2
rm -rf "$d"
"""
    out = ssh.run(f"bash -c {shlex.quote(script)}", timeout=timeout + 120)
    replies = [json.loads(line) for line in out.splitlines() if line.startswith("{")]
    assert len(replies) >= wanted, out
    return [r for r in replies if "id" in r]


def test_agent_deploys_a_scaffolded_app_with_amoeba_mcp(
    ssh: SshClient, base_url: str, deployer_token: str, context_b64: str
) -> None:
    dockerfile = ssh.run(f"{COMPOSE} cat /tmp/{APP}/Dockerfile")
    replies = mcp_session(ssh, deployer_token, [
        {"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
            "protocolVersion": "2025-11-25", "capabilities": {},
            "clientInfo": {"name": "amoeba-e2e", "version": "1"},
        }},
        {"jsonrpc": "2.0", "method": "notifications/initialized"},
        {"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {
            "name": "deploy_service",
            "arguments": {
                "name": APP,
                "source_kind": "dockerfile",
                "source": dockerfile,
                "context_b64": context_b64,
                "port": 8080,
                "cooldown_seconds": 300,
                "tenant": "org_e2e",
                "permissions": {"read": ["deployer", "analyst"]},
                "readiness_timeout_secs": 300,
            },
        }},
    ])
    result = replies[1]["result"]
    text = " ".join(c.get("text", "") for c in result.get("content", []))
    assert not result.get("isError"), text

    resp = requests.get(f"{base_url}/v1/{APP}/hello", headers=auth_header(deployer_token), timeout=60)
    assert resp.status_code == 200, resp.text


def test_deployed_app_follows_its_permissions(
    base_url: str, analyst_token: str, viewer_token: str
) -> None:
    resp = requests.get(f"{base_url}/v1/{APP}/hello", headers=auth_header(analyst_token), timeout=60)
    assert resp.status_code == 200, resp.text
    resp = requests.get(f"{base_url}/v1/{APP}/hello", headers=auth_header(viewer_token), timeout=60)
    assert resp.status_code == 403, resp.text


def test_a_deployer_manages_only_its_own_apps(
    base_url: str, admin_token: str, deployer_token: str
) -> None:
    resp = requests.get(f"{base_url}/admin/apps", headers=auth_header(deployer_token), timeout=30)
    assert resp.status_code == 200, resp.text
    assert resp.json()["apps"] == [APP] or list(resp.json()["apps"]) == [APP], resp.text
    # An app an admin installed is not the deployer's.
    other = next(a for a in requests.get(
        f"{base_url}/admin/apps", headers=auth_header(admin_token), timeout=30
    ).json()["apps"] if a != APP)
    resp = requests.delete(f"{base_url}/admin/apps/{other}", headers=auth_header(deployer_token), timeout=30)
    assert resp.status_code == 403, resp.text
    resp = requests.get(f"{base_url}/admin/users", headers=auth_header(deployer_token), timeout=30)
    assert resp.status_code == 403, resp.text


def test_deployer_removes_its_app(base_url: str, deployer_token: str) -> None:
    resp = requests.delete(f"{base_url}/admin/apps/{APP}", headers=auth_header(deployer_token), timeout=120)
    assert resp.status_code < 300, resp.text
    resp = requests.get(f"{base_url}/admin/apps", headers=auth_header(deployer_token), timeout=30)
    assert APP not in resp.json()["apps"], resp.text
