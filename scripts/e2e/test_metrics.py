"""Prometheus /metrics on the gateway's own listener.

The droplet's config.toml turns it on at 0.0.0.0:9464 with a bearer token
that is new for every run (conftest.METRICS_TOKEN). The port is not
published, so the scrape runs inside the gateway's container.
"""

from __future__ import annotations

import re

import requests

from conftest import auth_header
from ssh_client import SshClient

SCRAPE = (
    "cd /opt/amoeba && docker compose exec -T orchestrator "
    "wget -S -qO- {header} http://127.0.0.1:9464/metrics 2>&1 || true"
)


def scrape(ssh: SshClient, token: str | None) -> str:
    header = f"--header 'Authorization: Bearer {token}'" if token else ""
    return ssh.run(SCRAPE.format(header=header), timeout=60)


def sample(text: str, name: str, **labels: str) -> float:
    """Sum of every sample of `name` whose labels include `labels`."""
    total = 0.0
    for line in text.splitlines():
        if not line.startswith(name):
            continue
        m = re.match(rf"^{re.escape(name)}(?:\{{(.*)\}})? ([0-9.eE+-]+)$", line)
        if not m:
            continue
        found = dict(re.findall(r'(\w+)="([^"]*)"', m.group(1) or ""))
        if all(found.get(k) == v for k, v in labels.items()):
            total += float(m.group(2))
    return total


def test_metrics_need_the_bearer_token(ssh: SshClient, metrics_token: str) -> None:
    out = scrape(ssh, None)
    assert "401" in out, out
    out = scrape(ssh, "not-the-token-0123456789")
    assert "401" in out, out
    out = scrape(ssh, metrics_token)
    assert "200 OK" in out, out[:500]


def test_requests_and_mcp_calls_are_counted(
    ssh: SshClient, metrics_token: str, base_url: str, admin_token: str
) -> None:
    before = scrape(ssh, metrics_token)
    ok_before = sample(before, "amoeba_requests_total", outcome="success")
    mcp_before = sample(before, "mcp_server_operation_duration_seconds_count", mcp_method_name="tools/list")

    for _ in range(3):
        resp = requests.post(
            f"{base_url}/mcp/hub",
            headers={**auth_header(admin_token), "Accept": "application/json, text/event-stream"},
            json={"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {}},
            timeout=30,
        )
        assert resp.status_code == 200, resp.text

    after = scrape(ssh, metrics_token)
    assert sample(after, "amoeba_requests_total", outcome="success") >= ok_before + 3
    assert (
        sample(after, "mcp_server_operation_duration_seconds_count", mcp_method_name="tools/list")
        >= mcp_before + 3
    ), [line for line in after.splitlines() if "mcp_server_operation" in line][:10]
    # Gauges read from the gateway's state at scrape time.
    assert "amoeba_apps_installed" in after
    assert "amoeba_apps_awake" in after
