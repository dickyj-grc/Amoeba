# E2E

The nightly e2e provisions a DigitalOcean droplet, starts Amoeba there with Docker Compose, and runs `scripts/e2e/` against it over HTTP.

## Droplet regions

DigitalOcean intermittently refuses a droplet with 422 when a region can't take the size, which failed whole nightlies before any test ran.

[[scripts/e2e/do_client.py#DigitalOceanClient#create_droplet]] tries the regions in `DO_REGIONS` (default `nyc3,nyc1,sfo3,tor1`) in turn on a 422, prints DigitalOcean's reason for each refusal, and lists them all if every region refuses. `DO_REGION` pins one region.

## What runs on the droplet

The droplet must run the same commit as the tests, or a branch run checks new tests against an old server.

`scripts/e2e-cloud-init.sh` clones the repo, checks out `AMOEBA_E2E_REF`, and runs the orchestrator image named by `AMOEBA_E2E_IMAGE` through `docker-compose.e2e.yml`. Both are substituted by `scripts/e2e/conftest.py`; the defaults are `main` and `ghcr.io/dickyj-grc/amoeba:latest`.

Every run, scheduled or manual on any branch (`gh workflow run nightly-e2e.yml --ref <branch>`), first builds and pushes `ghcr.io/dickyj-grc/amoeba:sha-<commit>` and runs that. It never uses `:latest`, which can lag `main`: `docker-release.yml` cancels a build when a newer push supersedes it, and one run tested a pre-fix image that way.

## Skill library

`scripts/e2e/test_skills.py` installs `amoeba-skills` from its package, seed folder included, and checks the per-skill access model through the real gateway.

The starter skills are published and in the access catalog; no one reads a skill before a grant; a viewer can neither propose nor publish; after the admin grants one skill to `analyst` and approves its tool (what Save access and Approve do in the console), the analyst reads it over HTTP and in `skills/list` on `/mcp/hub`, and a hidden skill errors exactly like a missing one. A newly published skill stays invisible until granted, and a `sandbox` publish is refused with 422 while the gateway has no runner.

An edited skill must not reach agents before an admin approves it again: after the edit is published, `skills/list` and `resources/read` hide it, and after approval they serve the new text.

The package labels skills `private_data`, so reading one marks the reader's flow-guard session; the test checks that, then clears the sessions it marked with `POST /admin/flow/clear` (`clear_flow_sessions` in `conftest.py`). Otherwise Obscura's untrusted input earlier in the run plus these reads make the guard refuse the streaming test's call to an app that sends out (403 `flow-blocked`), which is the guard working, not a bug.

The image comes from `docker-release.yml` (`ghcr.io/dickyj-grc/amoeba-skills:latest`), so the test checks the last image built from `main`, not the branch under test.

## Database service

`scripts/e2e/test_database.py` installs `finance-db` against a real PostgreSQL that the test starts on the droplet, on a Docker network only the app joins (`sandbox.networks`, not egress).

The demo data plus two rows for the e2e org are loaded over SSH. Checked through the gateway: `cs_agent` gets `nik` masked and no `balance`, `compliance` gets both; other orgs' rows never come back; roles without the table or query operation get 403 from the gateway; the named query masks `nik` for `analyst` and stays in the org; unknown params and filters on a masked column are 400; only `compliance` writes. An admin `PUT` of `definitions.json` takes effect without a reinstall and shows in the file history.
