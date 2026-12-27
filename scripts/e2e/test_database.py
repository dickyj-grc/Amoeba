"""The database service (amoeba-db) installed from the finance-db package.

A real PostgreSQL runs on the droplet, on a Docker network of its own that
only the database service joins (`sandbox.networks`, as the package comment
recommends instead of egress). Checks, through the real gateway with real
users: the gateway's per-operation grants, column masking per role done in
the database, org isolation, writes only for the role allowed to, filters
refused on masked columns, and definitions changed live as app files.
"""

from __future__ import annotations

import base64
import json
import os
import shutil
import tempfile
import time
from collections.abc import Iterator
from pathlib import Path

import pytest
import requests

from conftest import (
    auth_header,
    clear_flow_sessions,
    create_user,
    login,
    wait_for_app_ready,
)
from ssh_client import SshClient

APP = "finance-db"
PACKAGE = Path(__file__).parent.parent.parent / "examples" / "app-packages" / APP
NETWORK = "e2e-db"
PG = "e2e-postgres"
PG_PASSWORD = "e2e-db-password"
ORG = "org_e2e"

# The droplet's users are in org_e2e; the demo data is for two banks. Rows
# for org_e2e are added, and the banks' rows must never come back.
E2E_ROWS = f"""
INSERT INTO customers VALUES
  (10, 'Dewi Kartika', '3174015555666677', 5000000.00, '{ORG}'),
  (11, 'Eko Prasetyo', '3174018888999900', 750000.00, '{ORG}');
INSERT INTO loans (customer_id, branch, status, amount, due_date) VALUES
  (10, 'JKT-01', 'overdue', 3000000, '2026-11-30'),
  (11, 'JKT-01', 'current', 500000, '2027-01-31');
"""


def masked(value: str) -> str:
    return "*" * (len(value) - 4) + value[-4:]


@pytest.fixture(scope="module")
def postgres(ssh: SshClient) -> Iterator[None]:
    """PostgreSQL with the demo data, on a network only the app will join."""
    ssh.run(f"docker network create {NETWORK} >/dev/null 2>&1 || true")
    ssh.run(
        f"docker run -d --name {PG} --network {NETWORK} "
        f"-e POSTGRES_PASSWORD={PG_PASSWORD} postgres:16-alpine",
        timeout=180,
    )
    deadline = time.time() + 120
    while time.time() < deadline:
        if "accepting connections" in ssh.run(f"docker exec {PG} pg_isready -U postgres || true"):
            break
        time.sleep(2)
    else:
        raise AssertionError("postgres did not start")
    sql = (PACKAGE / "demo.sql").read_text() + E2E_ROWS
    b64 = base64.b64encode(sql.encode()).decode()
    out = ssh.run(
        f"echo {b64} | base64 -d | docker exec -i {PG} psql -v ON_ERROR_STOP=1 -U postgres -q",
        timeout=60,
    )
    print(f"Loaded demo data: {out.strip()}")
    yield
    ssh.run(f"docker rm -f {PG} >/dev/null 2>&1 || true")


@pytest.fixture(scope="module")
def db(postgres: None, base_url: str, admin_token: str) -> Iterator[str]:
    """Install finance-db joined to the database network instead of egress."""
    work = Path(tempfile.mkdtemp())
    shutil.copytree(PACKAGE, work / APP)
    manifest = work / APP / "amoeba.yaml"
    text = manifest.read_text()
    assert "sandbox:\n  egress: true\n" in text
    manifest.write_text(text.replace("sandbox:\n  egress: true\n", f"sandbox:\n  networks: [{NETWORK}]\n"))
    zip_path = work / f"{APP}.amoeba.zip"
    assert os.system(f"cd {work / APP} && zip -qr {zip_path} amoeba.yaml defs") == 0
    values = {"secrets": {"DATABASE_URL": f"postgres://postgres:{PG_PASSWORD}@{PG}:5432/postgres"}}
    with open(zip_path, "rb") as f:
        resp = requests.post(
            f"{base_url}/admin/apps",
            headers=auth_header(admin_token),
            files={"package": (f"{APP}.amoeba.zip", f, "application/zip")},
            data={"values": json.dumps(values)},
            timeout=60,
        )
    assert resp.status_code < 300, resp.text
    wait_for_app_ready(base_url, admin_token, APP, timeout_seconds=420)
    yield f"{base_url}/v1/{APP}"
    clear_flow_sessions(base_url, admin_token, APP)


@pytest.fixture(scope="module")
def cs_token(base_url: str, admin_token: str) -> str:
    create_user(base_url, admin_token, "db-cs", "dbcs-password-123", ["cs_agent"])
    return login(base_url, "db-cs", "dbcs-password-123")


@pytest.fixture(scope="module")
def compliance_token(base_url: str, admin_token: str) -> str:
    create_user(base_url, admin_token, "db-compliance", "dbcomp-password-123", ["compliance"])
    return login(base_url, "db-compliance", "dbcomp-password-123")


def test_cs_agent_sees_nik_masked_and_no_balance(db: str, cs_token: str) -> None:
    resp = requests.get(f"{db}/tables/customers/10", headers=auth_header(cs_token), timeout=30)
    assert resp.status_code == 200, resp.text
    row = resp.json()["row"]
    assert row["name"] == "Dewi Kartika"
    assert row["nik"] == masked("3174015555666677")
    assert "balance" not in row


def test_compliance_sees_every_column(db: str, compliance_token: str) -> None:
    resp = requests.get(f"{db}/tables/customers/10", headers=auth_header(compliance_token), timeout=30)
    assert resp.status_code == 200, resp.text
    row = resp.json()["row"]
    assert row["nik"] == "3174015555666677"
    assert "balance" in row


def test_rows_of_other_orgs_never_come_back(db: str, compliance_token: str) -> None:
    resp = requests.get(f"{db}/tables/customers", headers=auth_header(compliance_token), timeout=30)
    assert resp.status_code == 200, resp.text
    ids = sorted(r["id"] for r in resp.json()["rows"])
    assert ids == [10, 11], ids
    resp = requests.get(f"{db}/tables/customers/1", headers=auth_header(compliance_token), timeout=30)
    assert resp.status_code == 404, resp.text


def test_gateway_refuses_roles_without_the_operation(
    db: str, analyst_token: str, viewer_token: str
) -> None:
    # customers.read is granted to cs_agent and compliance only.
    resp = requests.get(f"{db}/tables/customers", headers=auth_header(analyst_token), timeout=30)
    assert resp.status_code == 403, resp.text
    resp = requests.post(
        f"{db}/queries/overdue-loans",
        headers=auth_header(viewer_token),
        json={"branch": "JKT-01"},
        timeout=30,
    )
    assert resp.status_code == 403, resp.text


def test_named_query_masks_per_role_and_stays_in_the_org(db: str, analyst_token: str) -> None:
    resp = requests.post(
        f"{db}/queries/overdue-loans",
        headers=auth_header(analyst_token),
        json={"branch": "JKT-01"},
        timeout=30,
    )
    assert resp.status_code == 200, resp.text
    rows = resp.json()["rows"]
    assert [r["customer"] for r in rows] == ["Dewi Kartika"], rows
    assert rows[0]["nik"] == masked("3174015555666677")


def test_query_params_are_checked(db: str, analyst_token: str) -> None:
    resp = requests.post(
        f"{db}/queries/overdue-loans",
        headers=auth_header(analyst_token),
        json={"branch": "JKT-01", "extra": "x"},
        timeout=30,
    )
    assert resp.status_code == 400, resp.text


def test_filtering_on_a_masked_column_is_refused(db: str, cs_token: str) -> None:
    resp = requests.get(
        f"{db}/tables/customers",
        headers=auth_header(cs_token),
        params={"nik": "3174015555666677"},
        timeout=30,
    )
    assert resp.status_code == 400, resp.text


def test_only_compliance_writes(db: str, cs_token: str, compliance_token: str) -> None:
    resp = requests.patch(
        f"{db}/tables/customers/11",
        headers=auth_header(cs_token),
        json={"name": "Not Allowed"},
        timeout=30,
    )
    assert resp.status_code == 403, resp.text
    resp = requests.patch(
        f"{db}/tables/customers/11",
        headers=auth_header(compliance_token),
        json={"name": "Eko P."},
        timeout=30,
    )
    assert resp.status_code == 200, resp.text
    assert resp.json()["rows_affected"] == 1
    assert resp.json()["rows"][0]["name"] == "Eko P."


def test_definitions_change_live_as_app_files(
    db: str, base_url: str, admin_token: str, compliance_token: str
) -> None:
    """An admin edits definitions.json with one PUT; the service reloads it
    without a reinstall, and the change is in the file history."""
    path = f"{base_url}/admin/apps/{APP}/files/defs/definitions.json"
    defs = json.loads((PACKAGE / "defs" / "definitions.json").read_text())
    defs["tables"]["customers"]["columns"]["nik"] = {"mask": ["cs_agent", "compliance"]}
    resp = requests.put(
        path,
        headers={**auth_header(admin_token), "Content-Type": "application/json"},
        data=json.dumps(defs),
        timeout=30,
    )
    assert resp.status_code < 300, resp.text

    deadline = time.time() + 60
    row = {}
    while time.time() < deadline:
        resp = requests.get(f"{db}/tables/customers/10", headers=auth_header(compliance_token), timeout=30)
        assert resp.status_code == 200, resp.text
        row = resp.json()["row"]
        if row["nik"] == masked("3174015555666677"):
            break
        time.sleep(2)
    assert row["nik"] == masked("3174015555666677"), "the new definitions never took effect"

    resp = requests.get(
        f"{base_url}/admin/apps/{APP}/file-history", headers=auth_header(admin_token), timeout=30
    )
    assert resp.status_code == 200, resp.text
    assert "definitions.json" in resp.text
