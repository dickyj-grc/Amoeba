---
title: End-to-end tests
description: The nightly end-to-end test on a DigitalOcean droplet: secrets, files, running it locally, and what it verifies.
---

# End-to-end tests

## Nightly End-to-End Test on DigitalOcean

A Python orchestrator spins up a DigitalOcean droplet, installs Caddy and Amoeba, exercises the admin/proxy APIs, verifies scale-to-zero, and destroys the droplet. It is designed to run nightly in GitHub Actions.

### Required GitHub Secrets

| Secret | Purpose |
|---|---|
| `DIGITALOCEAN_TOKEN` | DO API personal access token |
| `DO_SSH_PRIVATE_KEY` | Private SSH key for the droplet |
| `DO_SSH_PUBLIC_KEY` | Public SSH key registered in DO |
| `AMOEBA_LOCAL_JWT_SECRET` | Amoeba JWT signing secret |
| `AMOEBA_AGE_SECRET_KEY` (optional) | Age identity for encrypted app secrets |

### Files

- `scripts/e2e-do.py` — thin wrapper that invokes pytest
- `scripts/e2e/` — pytest test suite and shared fixtures
  - `conftest.py` — droplet provisioning, login tokens, and helpers
  - `do_client.py` — DigitalOcean API client
  - `ssh_client.py` — paramiko wrapper
  - `test_admin_apps.py`, `test_rbac.py`, `test_errors.py`, `test_scale_to_zero.py` — test cases
- `scripts/e2e-cloud-init.sh` — cloud-init user-data that provisions the droplet
- `.github/workflows/nightly-e2e.yml` — GitHub Actions schedule

### Run locally

```bash
export DIGITALOCEAN_TOKEN="dop_v1_..."
export DO_SSH_PRIVATE_KEY="/path/to/id_ed25519"
export DO_SSH_PUBLIC_KEY="ssh-ed25519 AAAAC3NzaC..."
export AMOEBA_LOCAL_JWT_SECRET="..."

python3 -m venv .venv-e2e
source .venv-e2e/bin/activate
pip install -r scripts/requirements-e2e.txt
python scripts/e2e-do.py
```

Add `--keep-droplet` to leave the droplet alive for debugging. You can also run pytest directly:

```bash
pytest scripts/e2e/ -v
```

### What the test verifies

1. Droplet creation and SSH readiness.
2. Amoeba + Caddy come up via Docker Compose.
3. Admin login returns a JWT.
4. `POST /admin/apps` installs the `hello-world` app package.
5. `GET /admin/apps/hello-world` polls until the app reaches the `ready` state.
6. `GET /admin/apps` lists the installed app.
6. Admin creates `analyst` and `viewer` users with different roles.
7. Role-based access control:
   - `analyst` can read and add to `hello-world`.
   - `viewer` can read but not add to `hello-world`.
   - Non-admin users get `403` on `/admin/apps`.
8. `GET /v1/hello-world/` returns the expected response and wakes the container.
9. Error cases fail closed:
   - Missing/invalid token on a private service → `401`
   - Wrong password or unknown user login → `401`
   - Unknown service → `404`
   - Duplicate user creation → `409`
   - Malformed or missing app package → `400`
   - Non-admin user creation attempt → `403`
   - Revoked token → `401`
10. Streaming responses are not buffered: `GET /v1/streaming-echo/stream` receives multiple SSE chunks over several seconds.
11. Obscura headless browser installs, its MCP endpoint is reachable through the proxy, and a `browser_navigate` + `browser_snapshot` tool call round-trip returns real page content.
12. After the cooldown, the container is stopped (scale-to-zero).
13. Droplet is destroyed.
