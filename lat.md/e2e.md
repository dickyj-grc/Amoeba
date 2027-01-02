# E2E

The nightly e2e provisions a DigitalOcean droplet, starts Amoeba there with Docker Compose, and runs `scripts/e2e/` against it over HTTP. The [[e2e#Security fixes]] also run on every pull request.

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

`scripts/e2e-cloud-init.sh` registers that network in `AMOEBA_APP_NETWORKS` ([[gateway#Gateway is the only way in#Networks an app may join]]).

The demo data plus two rows for the e2e org are loaded over SSH. Checked through the gateway: `cs_agent` gets `nik` masked and no `balance`, `compliance` gets both; other orgs' rows never come back; roles without the table or query operation get 403 from the gateway; the named query masks `nik` for `analyst` and stays in the org; unknown params and filters on a masked column are 400; only `compliance` writes. An admin `PUT` of `definitions.json` takes effect without a reinstall and shows in the file history.

## Recipes

Each folder in `examples/recipes/` is one complete first job for a new user. Its README is also its test: [[scripts/e2e/recipe.py#main]] runs the README's commands in one shell and compares what they print with the output shown there.

`recipes.yml` runs every recipe each night and on pull requests that touch one, with the published images, because that is what a reader gets; it does not test the gateway of the branch. The step that clones the repository is skipped, since the checkout is what is under test. The last step, the clean-up, also runs after a failure, and a container, volume or network left behind fails the run.

A recipe checks that its steps work and show what they promise. The rules behind them stay with the tests of each part, such as [[e2e#Database service]].

### PostgreSQL with masked columns

`examples/recipes/postgres-masking` starts the quick start with a demo PostgreSQL, installs `finance-db` and calls it through `/mcp/hub` as two roles, then reads the audit record and the Activity page's list.

It brings its own `config.toml`, because the [[ledger]] behind Activity is off without one, and `AMOEBA_CONFIG` keeps that file out of the data volume. The service connects with an account that can only read. Activity is per organisation, so the recipe adds an admin to the demo bank's.

### Deploy with amoeba-mcp

`examples/recipes/agent-deploy` scaffolds a Python HTTP app with `amoeba-admin new-app` and deploys it through `amoeba-mcp` using a `deployer` token, then checks role access and deployer limits.

It brings its own `config.toml` with the [[ledger]] on, like the PostgreSQL recipe, and runs `ghcr.io/dickyj-grc/amoeba-mcp:0.2` over stdio on `amoeba-net`. Deeper checks of `amoeba-mcp` stay in [[e2e#Deploys with amoeba-mcp]].

### Skill library

`examples/recipes/skill-library` installs `amoeba-skills`, lets a support user propose a skill, and has the admin review, publish, grant and approve it. Two roles then search, list and read it through `/mcp/hub`.

Only the granted role finds it; the other gets the error of a skill that does not exist. The recipe has its own `config.toml` for Activity, like the PostgreSQL one. Hiding an edited skill until it is approved again is described there but tested in [[e2e#E2E#Skill library]].

## Skill imports from Git

`scripts/e2e/test_skills_import.py` installs a second copy of the skill library, `skills-import`, with egress on, as the package suggests for imports, and imports `deploy-to-amoeba` from this repository on GitHub.

The ref is the commit under test (`AMOEBA_E2E_REF`), so a change to the repo's own skills is checked on its branch. Checked: a preview publishes nothing; only admins import; `http://`, internal and `file://` sources are refused; the import is pinned to the previewed commit and becomes its own catalog resource; nobody reads it before a grant, then the granted role reads it and a supporting file at the same version; a link out of the repo is refused (422); a sync never publishes by itself.

Writing it found that `deploy-to-amoeba` could not be imported: its `metadata.requires` named amoeba-mcp's local tools, which the library reads as `service:operation` grants. They are now `metadata.tools`.

## Deploys with amoeba-mcp

`scripts/e2e/test_deploy_mcp.py` deploys the way an agent does: amoeba-mcp runs `deploy_service` over stdio on the droplet with a `deployer` user's token.

The app is scaffolded by `amoeba-admin new-app` (Python, HTTP) in the gateway's container; amoeba-mcp is `ghcr.io/dickyj-grc/amoeba-mcp:latest`.

Stdin stays open through a FIFO until every reply has arrived, then closes so the server exits. The app answers through the gateway and follows the permissions it was deployed with; the deployer lists only its own app, cannot delete an admin's app or reach user admin, and removes its own app. amoeba-mcp is the last image built from `main`, not the branch under test.

## Metrics

`scripts/e2e-cloud-init.sh` turns on `[metrics]` at `0.0.0.0:9464` with a bearer token that `conftest.py` makes new for every run; the port is not published, so `scripts/e2e/test_metrics.py` scrapes from inside the gateway's container.

It checks that a missing or wrong token gets 401, and that three `tools/list` calls to `/mcp/hub` raise `amoeba_requests_total{outcome="success"}` and `mcp_server_operation_duration_seconds_count{mcp_method_name="tools/list"}` by at least three; the app gauges are present.

## Someone who leaves

`test_leaver.py` checks [[users#People who left]] with a real Keycloak: once disabled there, a person's console, use and admin tokens and their Claude connection must be refused within two minutes (`leaver_check_minutes` is 1 there), a colleague's not.

It starts the `keycloak` service of `docker-compose.e2e.yml` and runs [[scripts/e2e/keycloak_leaver.py#main]] on the droplet over SSH. The service has a profile of its own, so the other tests neither pull nor start it, and a problem with it fails only this test. It shares the orchestrator's network because the gateway and the person's browser must reach it at one address, and the gateway accepts plain http only for localhost.

## Security fixes

`scripts/e2e/security_fixes.py` tries six advisories and two protections on a real gateway with real Docker: the old behaviour must be refused, and the ordinary use next to it must go on working.

One script runs in two places, so the checks exist once. `security-e2e.yml` runs it on a GitHub runner for every pull request and push to `main`, against an image built from that commit, with no secrets and `contents: read` only. `test_security_fixes.py` runs it on the nightly droplet over SSH, one test per advisory, against the image under test.

Each check starts a gateway of its own from `docker-compose.quickstart.yml`, on `127.0.0.1:18080` and next to the droplet's own, and removes it with its apps, networks and volume ([[scripts/e2e/security_fixes.py#Stack]]). It refuses to run where a container named `amoeba` exists. The apps are a few lines of Python in `python:3.12-alpine`, so nothing is built for them.

| Advisory | Refused | Goes on working |
|---|---|---|
| GHSA-mfgq-4mff-7v5c | a deployer's app joins another app's network, listed or not, or an unregistered one ([[gateway#Gateway is the only way in#Networks an app may join]]) | the same app on a registered network reaches the server there |
| GHSA-6f2p-4r77-mmjp, with `docker-compose.hardened.yml` | a service, `container_name`, `hostname` or alias `socket-proxy`; a container that already answers to it receives no Docker call ([[gateway#Gateway is the only way in#Names only Amoeba uses]]) | compose apps with other names, through the proxy |
| GHSA-9m98-rfmp-2527 | an app with another's service name or alias gets its requests ([[gateway#Gateway is the only way in#Apps are reached by address]]) | every app answers its own |
| GHSA-mp72-fqwq-j7v9 | an app uses its caller's token on the admin and deploy routes ([[gateway#Calls for the caller]]) | the token on the services in `calls`; the admin and deployer themselves |
| GHSA-mr7j-fvx8-rjmv | tokens of someone deleted or given a new password with `amoeba-admin`, within 10 seconds and after a restart ([[users#Deleting a user]]) | a colleague's tokens; signing in with the new password |
| GHSA-44wr-g2jj-qf5j (0.2.3) | compose apps, from a deployer or an admin, that are privileged or mount the host's disk, the Docker socket, the gateway's state volume or a volume bound to a host path, use the host's processes or network, add a capability or a device, drop seccomp, or `include` another file; none leaves a container | a deployer's compose app with its own volume, a default capability and no-new-privileges |

Two protections that are not advisories are checked the same way:

| Check | Must hold | Goes on working |
|---|---|---|
| `keys-encrypted-at-rest` ([[secrets#Encryption at rest]]) | a saved key is encrypted in the state volume, which holds no encryption key, nor does `docker inspect`; the state volume with an empty key volume does not start the gateway, makes no key and changes no file | the app gets the plain value; the recovery copy from `amoeba-admin encryption-key` opens the state again |
| `lockdown` ([[lockdown]]) | the decoy key gets 401 and one webhook alert without the key; a lockdown restarts the gateway, refuses every earlier sign-in and personal token, closes the admin API and apps, stops the apps, and `amoeba-admin unlock` is refused until the key is renewed; with `AMOEBA_DECOY_LOCKDOWN=1` the decoy locks the gateway | without that setting the decoy changes nothing; the renewed key reaches the app after unlocking |

A check that cannot fail proves nothing, so a new or changed one is also run against the release before the fix, with that release's Compose files: `security_fixes.py --image ghcr.io/dickyj-grc/amoeba:0.2.3 --compose-dir <checkout of v0.2.3>` must fail for every 0.2.4 advisory, 0.2.2 for GHSA-44wr, and 0.2.4 for the two protections. WebSockets, MCP tool lists and OAuth connections are left to the Rust tests.

## Not covered

Running sandboxed scripts needs the gateway's per-run container, which does not exist yet ([[skills#Sandboxed scripts]]); the e2e checks only that a sandbox publish is refused.

