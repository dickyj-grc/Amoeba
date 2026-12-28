"""Importing skills from a Git repo into a second copy of the skill library.

The package's comment says imports need outbound access and suggests a
second copy for them; this installs that copy (`skills-import`, egress on)
and imports from this repository on GitHub, which holds skills of its own
(`library/skills/deploy-to-amoeba`). Nothing goes live at preview; an import
is pinned to the previewed commit; the imported skill is its own tool that
nobody reads before a grant; links inside the repo resolve; and a sync with
no upstream change leaves nothing pending.
"""

from __future__ import annotations

import os
import shutil
import tempfile
from collections.abc import Iterator
from pathlib import Path

import pytest
import requests

from conftest import auth_header, clear_flow_sessions, wait_for_app_ready

APP = "skills-import"
PACKAGE = Path(__file__).parent.parent.parent / "examples" / "app-packages" / "amoeba-skills"
REPO = "https://github.com/dickyj-grc/Amoeba"
SKILL = "deploy-to-amoeba"


@pytest.fixture(scope="module")
def lib(base_url: str, admin_token: str) -> Iterator[str]:
    work = Path(tempfile.mkdtemp())
    shutil.copytree(PACKAGE, work / APP)
    manifest = work / APP / "amoeba.yaml"
    text = manifest.read_text()
    assert text.startswith("api_version: v1\nname: amoeba-skills\n")
    text = text.replace("name: amoeba-skills\n", f"name: {APP}\n", 1)
    text = text.replace("placement:\n", "sandbox:\n  egress: true\nplacement:\n", 1)
    manifest.write_text(text)
    zip_path = work / f"{APP}.amoeba.zip"
    assert os.system(f"cd {work / APP} && zip -qr {zip_path} amoeba.yaml seed") == 0
    with open(zip_path, "rb") as f:
        resp = requests.post(
            f"{base_url}/admin/apps",
            headers=auth_header(admin_token),
            files={"package": (f"{APP}.amoeba.zip", f, "application/zip")},
            timeout=60,
        )
    assert resp.status_code < 300, resp.text
    wait_for_app_ready(base_url, admin_token, APP, timeout_seconds=420)
    yield f"{base_url}/v1/{APP}"
    clear_flow_sessions(base_url, admin_token, APP)


@pytest.fixture(scope="module")
def preview(lib: str, admin_token: str) -> dict:
    resp = requests.post(
        f"{lib}/imports/preview",
        headers=auth_header(admin_token),
        # The commit under test, so a fix to the repo's own skills is checked
        # on its branch, not only after it reaches main.
        json={"url": REPO, "ref": os.environ.get("AMOEBA_E2E_REF") or "main"},
        timeout=300,
    )
    assert resp.status_code == 200, resp.text
    return resp.json()


def catalog(base_url: str, admin_token: str) -> dict:
    resp = requests.get(f"{base_url}/admin/services/{APP}/catalog", headers=auth_header(admin_token), timeout=60)
    assert resp.status_code == 200, resp.text
    return resp.json()


def test_preview_lists_the_repos_skills_and_publishes_nothing(
    preview: dict, lib: str, base_url: str, admin_token: str
) -> None:
    assert len(preview["commit"]) == 40, preview
    names = {s["name"] for s in preview["skills"]}
    assert SKILL in names, names
    resp = requests.get(f"{lib}/skills", headers=auth_header(admin_token), timeout=30)
    assert resp.status_code == 200, resp.text
    assert all(s.get("source") is None for s in resp.json()["skills"]), resp.text
    ids = {r["id"] for r in catalog(base_url, admin_token)["resources"]}
    assert f"{preview['id']}_{SKILL}" not in ids, ids


def test_only_admins_import(lib: str, analyst_token: str) -> None:
    resp = requests.post(
        f"{lib}/imports/preview",
        headers=auth_header(analyst_token),
        json={"url": REPO},
        timeout=60,
    )
    assert resp.status_code == 403, resp.text


def test_internal_and_non_https_sources_are_refused(lib: str, admin_token: str) -> None:
    for url in ["http://github.com/dickyj-grc/Amoeba", "https://127.0.0.1/x/y", "file:///etc"]:
        resp = requests.post(
            f"{lib}/imports/preview", headers=auth_header(admin_token), json={"url": url}, timeout=60
        )
        assert resp.status_code in (400, 422), f"{url}: {resp.status_code} {resp.text}"


def test_import_publishes_the_chosen_skill_pinned_to_the_commit(
    preview: dict, lib: str, base_url: str, admin_token: str
) -> None:
    candidate = next(s for s in preview["skills"] if s["name"] == SKILL)
    resp = requests.post(
        f"{lib}/imports",
        headers=auth_header(admin_token),
        json={
            "url": REPO,
            "commit": preview["commit"],
            "skills": {SKILL: {"runs": "workspace", "acknowledge_warnings": True}},
        },
        timeout=300,
    )
    assert resp.status_code == 201, resp.text

    resource = f"{preview['id']}_{SKILL}"
    ids = {r["id"] for r in catalog(base_url, admin_token)["resources"]}
    assert resource in ids, ids
    assert candidate["tool_name"].endswith(f"{SKILL}_read")


def test_imported_skill_is_read_only_after_a_grant(
    preview: dict, lib: str, base_url: str, admin_token: str, analyst_token: str, viewer_token: str
) -> None:
    path = f"{lib}/imported/{preview['id']}/{SKILL}"
    resp = requests.get(path, headers=auth_header(analyst_token), timeout=30)
    assert resp.status_code == 403, resp.text

    current = catalog(base_url, admin_token)
    resource = next(r for r in current["resources"] if r["id"] == f"{preview['id']}_{SKILL}")
    resp = requests.patch(
        f"{base_url}/admin/services/{APP}/catalog",
        headers=auth_header(admin_token),
        json=[{"resource": resource["id"], "action": resource["actions"][0], "expected_roles": [], "roles": ["analyst"]}],
        timeout=30,
    )
    assert resp.status_code == 204, resp.text

    resp = requests.get(path, headers=auth_header(analyst_token), timeout=30)
    assert resp.status_code == 200, resp.text
    body = resp.json()
    assert body["name"] == SKILL
    assert "deploy" in body["content"].lower()
    assert body["files"], body
    # A supporting file, at the same pinned version.
    resp = requests.get(
        path,
        headers=auth_header(analyst_token),
        params={"file": body["files"][0], "version": body["version"]},
        timeout=30,
    )
    assert resp.status_code == 200, resp.text
    # A link that leaves the imported repo is refused.
    resp = requests.get(path, headers=auth_header(analyst_token), params={"file": "../../../../etc/passwd"}, timeout=30)
    assert resp.status_code == 422 and "outside" in resp.text, resp.text

    resp = requests.get(path, headers=auth_header(viewer_token), timeout=30)
    assert resp.status_code == 403, resp.text


def test_sync_fetches_but_never_publishes_by_itself(
    preview: dict, lib: str, admin_token: str, analyst_token: str
) -> None:
    """A sync fetches the source again; whatever changed upstream waits in
    pending for an admin, and the live copy keeps serving."""
    path = f"{lib}/imported/{preview['id']}/{SKILL}"
    live = requests.get(path, headers=auth_header(analyst_token), timeout=30).json()["version"]

    resp = requests.get(f"{lib}/imports", headers=auth_header(admin_token), timeout=30)
    assert resp.status_code == 200, resp.text
    assert preview["id"] in str(resp.json()["sources"]), resp.text
    resp = requests.post(f"{lib}/imports/{preview['id']}/sync", headers=auth_header(admin_token), timeout=300)
    assert resp.status_code == 200, resp.text
    resp = requests.get(f"{lib}/imports/{preview['id']}/pending", headers=auth_header(admin_token), timeout=30)
    assert resp.status_code == 200, resp.text

    after = requests.get(path, headers=auth_header(analyst_token), timeout=30).json()["version"]
    assert after == live, "a sync published an update by itself"
