"""The skill library (amoeba-skills) installed from its package, end to end.

Real image, real gateway, real users: the starter skills are published on
first start, nobody sees a skill until an admin grants it and approves its
tool, then only the granted role can read it, over HTTP and over the MCP
Skills extension on /mcp/hub. Publishing stays admin only, and sandbox
skills are refused while the gateway has no runner.
"""

from __future__ import annotations

import os
from collections.abc import Iterator
from pathlib import Path

import pytest
import requests

from conftest import auth_header, wait_for_app_ready

APP = "amoeba-skills"
PACKAGE = Path(__file__).parent.parent.parent / "examples" / "app-packages" / APP
HUB = "/mcp/hub"
# Starter skills from the package's seed folder.
GRANTED = "writing-tone"
HIDDEN = "odoo-month-end-close"


@pytest.fixture(scope="module")
def skills(base_url: str, admin_token: str) -> Iterator[str]:
    """Install the package with its seed folder and wait until it answers."""
    zip_path = Path(f"/tmp/{APP}.amoeba.zip")
    zip_path.unlink(missing_ok=True)
    assert os.system(f"cd {PACKAGE} && zip -qr {zip_path} amoeba.yaml seed") == 0
    with open(zip_path, "rb") as f:
        resp = requests.post(
            f"{base_url}/admin/apps",
            headers=auth_header(admin_token),
            files={"package": (f"{APP}.amoeba.zip", f, "application/zip")},
            timeout=60,
        )
    assert resp.status_code < 300, resp.text
    # The first pull of the image can take a while on a fresh droplet.
    wait_for_app_ready(base_url, admin_token, APP, timeout_seconds=420)
    yield f"{base_url}/v1/{APP}"
    clear_skill_reads(base_url, admin_token)


def skill_sessions(base_url: str, admin_token: str) -> list[str]:
    """Sessions the flow guard marks as holding private data from the library."""
    resp = requests.get(f"{base_url}/admin/flow", headers=auth_header(admin_token), timeout=30)
    assert resp.status_code == 200, resp.text
    return [
        s["session"]
        for s in resp.json()["sessions"]
        if (s.get("private") or {}).get("source", "").split(" ")[0] == APP
    ]


def clear_skill_reads(base_url: str, admin_token: str) -> None:
    """The package labels skills private_data, so reading them is remembered
    by the flow guard; with Obscura's untrusted input earlier in the run, the
    next call to an app that sends out would be refused. Later tests are not
    about that, so forget what this module read."""
    for session in skill_sessions(base_url, admin_token):
        resp = requests.post(
            f"{base_url}/admin/flow/clear",
            headers=auth_header(admin_token),
            json={"session": session},
            timeout=30,
        )
        assert resp.status_code in (204, 404), resp.text


def rpc(base_url: str, token: str, method: str, params: dict | None = None) -> dict:
    resp = requests.post(
        f"{base_url}{HUB}",
        headers={**auth_header(token), "Accept": "application/json, text/event-stream"},
        json={"jsonrpc": "2.0", "id": 1, "method": method, "params": params or {}},
        timeout=60,
    )
    assert resp.status_code == 200, f"{method}: {resp.status_code} {resp.text}"
    return resp.json()


def catalog(base_url: str, admin_token: str) -> dict:
    resp = requests.get(
        f"{base_url}/admin/services/{APP}/catalog",
        headers=auth_header(admin_token),
        timeout=60,
    )
    assert resp.status_code == 200, resp.text
    return resp.json()


def test_starter_skills_are_published_and_in_the_catalog(
    skills: str, base_url: str, admin_token: str
) -> None:
    resp = requests.get(f"{skills}/skills", headers=auth_header(admin_token), timeout=30)
    assert resp.status_code == 200, resp.text
    names = {s["name"] for s in resp.json()["skills"]}
    assert {GRANTED, HIDDEN} <= names, names

    ids = {r["id"] for r in catalog(base_url, admin_token)["resources"]}
    assert {GRANTED, HIDDEN} <= ids, ids


def test_nobody_reads_a_skill_before_a_grant(skills: str, analyst_token: str) -> None:
    resp = requests.get(f"{skills}/skills/{GRANTED}", headers=auth_header(analyst_token), timeout=30)
    assert resp.status_code == 403, resp.text


def test_only_admins_publish_or_propose(skills: str, viewer_token: str) -> None:
    resp = requests.post(
        f"{skills}/proposals",
        headers=auth_header(viewer_token),
        json={"name": "sneaky", "files": [{"path": "SKILL.md", "content": "x"}]},
        timeout=30,
    )
    assert resp.status_code == 403, resp.text
    resp = requests.post(
        f"{skills}/proposals/anything/publish",
        headers=auth_header(viewer_token),
        json={"runs": "chat"},
        timeout=30,
    )
    assert resp.status_code == 403, resp.text


def test_grant_and_approve_one_skill_for_analysts(
    skills: str, base_url: str, admin_token: str
) -> None:
    """What Save access and Approve do in the console."""
    current = catalog(base_url, admin_token)
    resource = next(r for r in current["resources"] if r["id"] == GRANTED)
    resp = requests.patch(
        f"{base_url}/admin/services/{APP}/catalog",
        headers=auth_header(admin_token),
        json=[{
            "resource": GRANTED,
            "action": resource["actions"][0],
            "expected_roles": [],
            "roles": ["analyst"],
        }],
        timeout=30,
    )
    assert resp.status_code == 204, resp.text
    resp = requests.post(
        f"{base_url}/admin/apps/{APP}/tools/approve",
        headers={**auth_header(admin_token), "x-amoeba-catalog-review": current["mcp_review"]},
        timeout=30,
    )
    assert resp.status_code == 200, resp.text


def test_granted_role_reads_the_skill_and_others_do_not(
    skills: str, analyst_token: str, viewer_token: str
) -> None:
    resp = requests.get(f"{skills}/skills/{GRANTED}", headers=auth_header(analyst_token), timeout=30)
    assert resp.status_code == 200, resp.text
    assert "Writing tone" in resp.json()["content"]
    resp = requests.get(f"{skills}/skills/{HIDDEN}", headers=auth_header(analyst_token), timeout=30)
    assert resp.status_code == 403, resp.text
    resp = requests.get(f"{skills}/skills/{GRANTED}", headers=auth_header(viewer_token), timeout=30)
    assert resp.status_code == 403, resp.text


def test_hub_lists_only_granted_skills_over_the_skills_extension(
    skills: str, base_url: str, analyst_token: str, viewer_token: str
) -> None:
    init = rpc(base_url, analyst_token, "initialize", {
        "protocolVersion": "2025-11-25", "capabilities": {},
    })["result"]
    assert init["capabilities"]["extensions"]["io.modelcontextprotocol/skills"]["directoryRead"]

    listed = rpc(base_url, analyst_token, "skills/list")["result"]["skills"]
    assert [s["uri"] for s in listed] == [f"skill://{GRANTED}/SKILL.md"], listed
    read = rpc(base_url, analyst_token, "resources/read", {"uri": f"skill://{GRANTED}/SKILL.md"})
    assert "Writing tone" in read["result"]["contents"][0]["text"]

    # A hidden skill errors exactly like one that does not exist.
    hidden = rpc(base_url, analyst_token, "resources/read", {"uri": f"skill://{HIDDEN}/SKILL.md"})
    missing = rpc(base_url, analyst_token, "resources/read", {"uri": "skill://no-such-skill/SKILL.md"})
    assert hidden["error"]["code"] == missing["error"]["code"] == -32602
    assert hidden["error"]["message"].replace(HIDDEN, "X") == missing["error"]["message"].replace(
        "no-such-skill", "X"
    )

    assert rpc(base_url, viewer_token, "skills/list")["result"]["skills"] == []


def test_a_new_skill_is_invisible_until_granted(
    skills: str, base_url: str, admin_token: str, analyst_token: str
) -> None:
    body = {
        "name": "e2e-new-skill",
        "files": [{
            "path": "SKILL.md",
            "content": "---\nname: e2e-new-skill\ndescription: Made by the e2e test\n---\nSay hello.\n",
        }],
    }
    resp = requests.post(f"{skills}/proposals", headers=auth_header(admin_token), json=body, timeout=30)
    assert resp.status_code == 201, resp.text
    proposal = resp.json()["proposal"]["id"]
    resp = requests.post(
        f"{skills}/proposals/{proposal}/publish",
        headers=auth_header(admin_token),
        json={"runs": "chat"},
        timeout=30,
    )
    assert resp.status_code == 200, resp.text

    ids = {r["id"] for r in catalog(base_url, admin_token)["resources"]}
    assert "e2e-new-skill" in ids
    listed = rpc(base_url, analyst_token, "skills/list")["result"]["skills"]
    assert [s["uri"] for s in listed] == [f"skill://{GRANTED}/SKILL.md"], listed


def test_sandbox_skills_are_refused_without_a_runner(skills: str, admin_token: str) -> None:
    body = {
        "name": "e2e-sandbox",
        "files": [
            {
                "path": "SKILL.md",
                "content": "---\nname: e2e-sandbox\ndescription: Shouts\nmetadata:\n  runs: sandbox\n---\nRun it.\n",
            },
            {"path": "scripts/shout.py", "content": "print('HI')\n"},
        ],
    }
    resp = requests.post(f"{skills}/proposals", headers=auth_header(admin_token), json=body, timeout=30)
    assert resp.status_code == 201, resp.text
    proposal = resp.json()["proposal"]["id"]
    resp = requests.post(
        f"{skills}/proposals/{proposal}/publish",
        headers=auth_header(admin_token),
        json={"runs": "sandbox", "scripts": {"scripts/shout.py": {
            "runtime": "python",
            "input": {"type": "object"},
            "timeout_seconds": 5,
            "memory_mb": 128,
        }}},
        timeout=30,
    )
    assert resp.status_code == 422, resp.text


def test_reading_a_skill_marks_private_data_for_the_flow_guard(
    skills: str, base_url: str, admin_token: str
) -> None:
    """The package's `flow: {private_data: true}` reaches the gateway."""
    assert any(s.endswith("/analyst") for s in skill_sessions(base_url, admin_token))
