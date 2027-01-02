# Changelog

## Unreleased

## 0.2.5 — 2027-01-02

A security release. Three fixes for 0.2.4 and earlier ([GHSA-cvvr-mp6q-2hrh](https://github.com/dickyj-grc/Amoeba/security/advisories/GHSA-cvvr-mp6q-2hrh)): a replaced app could receive the key saved for the app before it, a new password or roles set in the console left the user's sign-ins working, and the gateway started with the example signing secret, with which anyone can sign in as an admin. It also brings saved keys encrypted on disk, a lockdown after a break-in, and a decoy key. Read "Before upgrading", then upgrade.

### Before upgrading

- **Back up first**, for example with `amoeba-admin backup`. An older version cannot read keys once they are encrypted.
- **Check your signing secret.** If `AMOEBA_LOCAL_JWT_SECRET` (or `auth.jwt_secret`) starts with `change_this` or `change-me`, or is shorter than 32 bytes, 0.2.5 does not start: set a new one first (`openssl rand -hex 32`). Everyone signs in again. `amoeba-admin upgrade` checks this and stops before changing anything. The quick start and `install.sh` made a random one and are not affected.
- **Enter apps' secrets again when you replace an app.** A reinstall with `replace: true` keeps only the secrets it is given.
- **To encrypt saved keys, use the new Compose files** and save the recovery copy (`docker exec amoeba amoeba-admin encryption-key`). See "Encryption of saved keys" in `docs/install.md`.

### Security

- **Saved keys are encrypted on disk.** With the new Compose files, apps' secrets and sign-in provider tokens are encrypted with a key kept in a volume of its own, `amoeba-key`, so a stolen backup or state volume holds no usable key. **Save a recovery copy** (`docker exec amoeba amoeba-admin encryption-key`): a restored backup needs it. With the old Compose file nothing changes, and the log and `doctor` say so. To turn it on, back up first: an older version cannot read encrypted keys. See "Encryption of saved keys" in `docs/install.md`.
- **The gateway no longer starts with a weak signing secret.** In `local_jwt` mode it refuses the value from older `.env.example` files, which anyone could use to sign in as an admin, and anything under 32 bytes. **If yours is one of these, set a new one before upgrading** (`openssl rand -hex 32`); everyone signs in again. `amoeba-admin upgrade` stops before changing anything. The quick start and `install.sh` generate a random one and are not affected. (GHSA-cvvr-mp6q-2hrh)
- **A new password or other roles set in the console end the user's sign-ins at once.** Before, a console session lasted until it expired, an hour by default. Changing your own password signs you out too. New roles still keep connected AI apps. (GHSA-cvvr-mp6q-2hrh)
- **A replaced app no longer keeps the secrets of the version before.** An install with `replace: true` deletes the secrets it does not give, and is refused with 400 when `upstream_auth` has no value for its secret. Give an app its secrets again when you upgrade it. (GHSA-cvvr-mp6q-2hrh)

### Added

- **Settings reference.** `docs/settings.md` lists every `AMOEBA_*` environment variable with its default and what it changes; 18 were documented nowhere before. A test keeps the page complete.
- **Saved keys and lockdown.** The console's Keys page lists every saved key, without its value, and renews one in place. After a break-in, **Lock down** there, or `amoeba-admin lockdown` on the server, stops all apps and ends every sign-in, token and AI app connection, and the page becomes a checklist of keys to renew. Only `amoeba-admin unlock` on the server opens it again.
- **A decoy key.** `admin-token` in the state directory looks like an admin's token and opens nothing. When someone uses it, Amoeba logs an error and posts to `AMOEBA_ALERT_WEBHOOK_URL`; `AMOEBA_DECOY_LOCKDOWN=1` also locks down.
- **Recipe: an agent reads PostgreSQL, with columns masked per role.** `examples/recipes/postgres-masking` goes from nothing to masked answers, an audit record and the Activity page in nine steps, with made-up data. CI runs the README as written (`recipes.yml`).
- **Recipe: an agent deploys an app with `amoeba-mcp`.** `examples/recipes/agent-deploy` scaffolds a small HTTP app, deploys it through `amoeba-mcp` with a scoped Deploy token, checks per-role access and deployer limits, and cleans up in eight steps. CI runs the README as written (`recipes.yml`).
- **Recipe: a company skill library, with review and access per role.** `examples/recipes/skill-library` takes one skill from a proposal to an agent of the granted role in ten steps, and shows that other roles do not see it.

### Supply chain

- **`cargo-deny` in CI** (`deny.toml`, `.github/workflows/deny.yml`) checks the gateway's and both services' crates for RustSec advisories, yanked versions, licenses outside a permissive list, and sources other than crates.io, on pull requests, on `main` and daily. Its first run found curve25519-dalek 4.1.3 (RUSTSEC-2026-0620, a wrong result in the AVX-512 backend) and three yanked crates (chacha20 0.10.1, ecdsa 0.17.0, pin-project-lite 0.2.17); all four are updated here.
- **Dependabot waits 7 days** before proposing a new release (`cooldown`), so a malicious or broken release is usually yanked before it is proposed. Security updates are not delayed.

### Fixed

- **`amoeba-admin` backup, restore and doctor no longer skip the option after one with a value.** `restore backup.age --dir /x --force` ignored `--force`.
- **`docs/database.md` installs `finance-db` as written again.** The command used the development port (8064 instead of 8080) and left the `defs` folder out of the package, which the gateway refused.

### Dependencies

- **Major upgrades:** git2 0.22 in `amoeba-skills` (a failed write to a skill's Git tree is now an error instead of being ignored), rcgen 0.14, hmac 0.13 with sha2 0.11 in the gateway, and vite 8, @vitejs/plugin-react 6 and TypeScript 7 in the console. Completes Dependabot's #128, #134, #136, #137, #138 and #140.
- **More upgrades:** ed25519-dalek 3 (the gateway and `amoeba-skills`), notify 9, sha2 0.11 and base64 0.23 in `amoeba-skills`, vitest 5 and @types/node 26 in the console, and tokio 1.55.1 and hyper-util 0.1.23 everywhere. No code changes were needed. Completes Dependabot's #125, #126, #127, #129, #131, #132, #133, #135, #139 and #151.

### Tests

- **End-to-end checks for GHSA-44wr, encryption at rest and lockdown.** `scripts/e2e/security_fixes.py`, which runs on every pull request and nightly, now also tries compose apps that reach the Docker host (refused, from a deployer or an admin), a copy of the state volume without its key (the gateway does not start; the recovery copy opens it), and a lockdown with the decoy key (alert, tokens ended, apps closed until the key is renewed and the server unlocks).

## 0.2.4 — 2026-12-31

A security release with five fixes, all for 0.2.3 and earlier. In three of them, an app installed by a `deployer` could reach other apps or receive traffic meant for them or for Docker ([GHSA-mfgq-4mff-7v5c](https://github.com/dickyj-grc/Amoeba/security/advisories/GHSA-mfgq-4mff-7v5c), [GHSA-6f2p-4r77-mmjp](https://github.com/dickyj-grc/Amoeba/security/advisories/GHSA-6f2p-4r77-mmjp), [GHSA-9m98-rfmp-2527](https://github.com/dickyj-grc/Amoeba/security/advisories/GHSA-9m98-rfmp-2527)). In the fourth, an app could use the admin API as the admin who called it ([GHSA-mp72-fqwq-j7v9](https://github.com/dickyj-grc/Amoeba/security/advisories/GHSA-mp72-fqwq-j7v9)). In the fifth, people deleted or changed with `amoeba-admin` kept their access until their tokens expired ([GHSA-mr7j-fvx8-rjmv](https://github.com/dickyj-grc/Amoeba/security/advisories/GHSA-mr7j-fvx8-rjmv)). Read "Before upgrading", upgrade, then follow "After upgrading". **Installs with `docker-compose.hardened.yml` also need the new Compose files.**

### Security

- **Apps join only Docker networks an admin registered.** `sandbox.networks` took any network name, so an app could join another app's private network and skip the gateway's sign-in and permissions, or join the Docker proxy's. An admin now lists the allowed networks in `AMOEBA_APP_NETWORKS` (names, comma separated). Networks of Amoeba and of other apps are refused even when listed. A compose app can no longer be named `amoeba` or `amoeba-app-…`. See "Networks an app may join" in `docs/manifest.md`. (GHSA-mfgq-4mff-7v5c)
- **Apps cannot take the names of Amoeba's own containers.** With `docker-compose.hardened.yml`, a compose app with a service named `socket-proxy` received the gateway's Docker calls, with other apps' secrets. The proxy now has a fixed address, and an app, or a compose service, `container_name`, `hostname` or network alias, with one of Amoeba's names is refused. These settings may no longer contain a variable. (GHSA-6f2p-4r77-mmjp)
- **The gateway reaches apps by address, never by name.** Two compose apps with the same service name, such as `web`, got each other's requests, and an app could copy another's name on purpose. The gateway now connects to the app's own container on the app's own network, for HTTP, WebSocket, MCP tool lists and the readiness check, and answers 503 when there is no address. (GHSA-9m98-rfmp-2527)
- **An app cannot use its caller's token on the admin API.** An app that declares `calls` gets a token to call those services as its caller. When an admin called the app, that token also opened `/admin`: the app could create an admin or mint a service token. The deploy routes took a deployer's token the same way. Both now answer 403; the token still works on the services in `calls`. (GHSA-mp72-fqwq-j7v9)
- **Deleting or changing a user with `amoeba-admin` ends their access.** `delete-user`, and `update-user` with a new password or other roles, ended no token: sign-ins, personal tokens and OAuth access tokens worked until they expired, up to 366 days for a personal token, also after a restart. Someone new with a deleted person's name brought the old AI app connections back. The running gateway now refuses all of these within seconds and after a restart. A sign-in of someone deleted in the console no longer works again after a restart either. This applies to `local_jwt` mode. (GHSA-mr7j-fvx8-rjmv)
- **An app can no longer make the gateway remove itself.** An image app named like the gateway's container, or like the start of its container id, did that at install, and uninstalling a compose app named `amoeba` did too. The gateway now stops and removes only an app's own container.

### Before upgrading

- **Back up first**, for example with `amoeba-admin backup`.
- **List the apps that join extra networks** (quick start container name; needs `jq` on the host):

  ```bash
  docker exec amoeba cat /etc/amoeba/services.json | jq -r '.services | to_entries[] | select((.value.sandbox.networks // []) | length > 0) | "\(.key): \(.value.sandbox.networks | join(", "))"'
  ```

  - On a network of Amoeba, of another app or stack, or one the gateway's container is on: **the app is stopped at the first start.** To share a database, put it on a Docker network of its own first, and register that one.
  - On any other network, such as a database's: the app keeps running with a warning. Register the network in `AMOEBA_APP_NETWORKS`, or the app cannot be installed again.
- **List the apps with a name Amoeba now keeps for itself:**

  ```bash
  docker exec amoeba cat /etc/amoeba/services.json | jq -r '.services | keys[] | select(test("^(amoeba|orchestrator|socket-proxy|amoeba-(app-.*|caddy|cloudflared|grafana|jaeger|openai-tunnel|orchestrator|prometheus|socket-proxy))$"; "i"))'
  ```

  Install them again under another name. After the upgrade, a compose app named `amoeba` or `amoeba-app-…` is stopped, and an image app named like one of Amoeba's existing containers does not start.
- **`AMOEBA_APP_NETWORKS` needs the new Compose file**, or the variable added to your own. With an older file, setting it in `.env` has no effect.
- **With `docker-compose.hardened.yml`, the new image alone is not enough.** Follow the six steps in [docs/install.md](https://github.com/dickyj-grc/Amoeba/blob/main/docs/install.md#least-privilege-docker-access). The proxy uses `10.214.213.0/29`; if that range is taken, set `AMOEBA_SOCKET_PROXY_PREFIX`. With the old file the gateway warns at each start, and if an installed app has or may have the proxy's name it makes no Docker calls: no app starts and `/readyz` fails until the file is replaced.

### After upgrading

- **Check the version:** `docker exec amoeba amoeba --version` must say 0.2.4. If `.env` pins `AMOEBA_VERSION` to an exact release, change it and pull again.
- **Read the warnings:**

  ```bash
  docker logs amoeba 2>&1 | grep -E '"level":"(WARN|ERROR)"'
  ```

  `Amoeba's own containers use` means that app needs another name. `AMOEBA_APP_NETWORKS` means that app is on a network that is not registered, or is not allowed.
- **Check that `/readyz` answers 200** and that your apps answer.
- **Look for admins and service tokens nobody recognizes.** The upgrade does not remove what an app may have created with an admin's token. This matters if you have installed an app with `calls`. The steps are under "Checking for past misuse" in [GHSA-mp72-fqwq-j7v9](https://github.com/dickyj-grc/Amoeba/security/advisories/GHSA-mp72-fqwq-j7v9).
- **End by hand what people deleted or changed with `amoeba-admin` before the upgrade still hold.** The upgrade does not end their personal tokens and AI app connections. As an admin, list them with `GET /auth/mcp-tokens?all=true` and `GET /admin/oauth/connections`, and end them with `DELETE /auth/mcp-tokens/<jti>` and `DELETE /admin/oauth/connections/<id>`. See [docs/auth.md](https://github.com/dickyj-grc/Amoeba/blob/main/docs/auth.md). Do not give a deleted person's name to someone new before that.

### Changed behavior

- **After `amoeba-admin update-user` sets a new password or other roles**, that person signs in and connects their AI apps again.
- **Installed apps do not have to be installed again** for the address change. A compose service with several replicas is now served by the first one.
- **`HTTP_PROXY` on the gateway no longer applies to calls to apps reached by address.**
- **Slightly slower under heavy load.** In our tests with 50 requests at once and apps that answer immediately, the gateway handled 12 to 19% fewer requests per second, with a median 0.3 to 1 ms higher. One request at a time was not slower.
- **While Docker does not answer**, a running app on its own network goes on at its last address. An app on the shared `amoeba-net`, installed before apps had their own network, answers 503.
- **`amoeba-admin doctor` warns** when `DOCKER_HOST` names a host instead of giving its address.

### Known limits

- Apps on the same registered network can reach each other there.
- Old apps without a sandbox on `amoeba-net` can still answer to `amoeba` or `orchestrator` there, or take each other's address if they have network privileges. Install them again to give each its own network.

## 0.2.3 — 2026-12-29

A security release: a `deployer` could gain root on the Docker host through a compose app ([GHSA-44wr-g2jj-qf5j](https://github.com/dickyj-grc/Amoeba/security/advisories/GHSA-44wr-g2jj-qf5j), critical, affects 0.2.2 and earlier). Upgrade, then follow "Before upgrading" below. Also: people disabled in the identity provider lose access by themselves, Prometheus metrics, and skills over MCP.

### Security

- **Compose apps can no longer reach the Docker host.** An install, by an admin or a `deployer`, is refused with 400 when the compose file asks for `privileged`, extra capabilities, host paths, the Docker socket, host namespaces, devices or a weaker security profile, or gets there another way: `include`, `extends`, volumes and networks of other apps, files or variables of the gateway, `${VAR}` in a checked setting, YAML tags. The error names the service, the setting and the fix, and `check-app` reports it too. The list is in `docs/manifest.md`.
- **Every compose app gets its own network**, also when its file names none. Without `sandbox.egress` its other networks are internal, so they are no way to the internet.
- **`docker compose` for installed apps no longer sees the gateway's environment**, only what Docker needs (`PATH`, `HOME`, `DOCKER_*`, proxies) and the app's own settings and secrets. Private registries work as before when the sign-in is in Docker's config file.
- **Before upgrading:** apps already installed are not checked again and keep running. Look through `stacks/*/compose.yaml` for the settings above, then uninstall and reinstall those apps. Compose apps that need the internet must set `sandbox: {egress: true}`.

### Docs

- **A short README.** It now leads with what Amoeba gives a company (a safe skill library, one controlled door for SaaS and internal APIs, keys in one place, scale to zero, AI deploys, safe database access, protection against agent attacks, one sign-in, audit, easy installs), then the quick start. The reference sections moved unchanged to pages in `docs/`: install, why Amoeba, status, architecture, sign-in and users, app packages, database, skills and end-to-end tests. `docs/skills.md` adds why the library is safe and how Git imports work.

### Contributing

- **CI checks every pull request**, into any branch: `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings` and `cargo test` for the gateway, `services/amoeba-db` and `services/amoeba-skills`, with a Rust build cache.
- **Dependabot** now also opens weekly pull requests for the three Cargo lockfiles and the console's npm packages (minor and patch updates grouped).
- **OpenSSF Scorecard** runs weekly, with a README badge, and `docs.yml` publishes `docs/` to GitHub Pages.
- **`AGENTS.md`** points AI coding agents to `CLAUDE.md`, `lat.md/` and `CONTRIBUTING.md`, which has a new *Contributing with AI agents* section.

### Deploying with agents

- **Deploy to Amoeba skill.** `library/skills/deploy-to-amoeba/` teaches an agent the whole flow with amoeba-mcp: scaffold, write `amoeba.yaml` (interface, health request, cooldown, permission map), `check-app`, `deploy_service`, then keep `cooldown_seconds` only when the boot profile says scale-to-zero is appropriate. It is a plain Agent Skills folder for Claude Code, Codex and Cursor, with the manifest reference and three worked examples. `get_amoeba_help` now returns the skill's `references/help/` text, so both read one source.
- **`amoeba-admin new-app <name> --kind mcp|http --lang python|node|rust`** writes `amoeba.yaml`, a `Dockerfile`, one `hello` tool (or `GET /hello`) and its test, then runs `check-app`. The templates (`library/templates/`) use only the standard library and pass `check-app` with no warnings.

### People who leave

- **Admins can disable a user** (`POST /admin/users/<name>/disable`, and `/enable`): no sign-in, and every token they hold is refused from the next request on. Enabling brings no old token back. An open WebSocket stays open until it closes.
- **People disabled in the identity provider lose access by themselves.** The gateway asks the `[[auth.providers]]` every `[auth] leaver_check_minutes` (15; 0 turns off this timer, not the same question asked when an AI app refreshes its connection) whether the people who signed in with them are still active. When one refuses someone (`invalid_grant`), all their access ends until they sign in with it again; their personal tokens and AI app connections then have to be made again. An outage, a wrong client secret or a disabled realm ends no one's access. The last admin is kept, with an error in the log. The first check runs at start-up, also right after the upgrade. **Before going back to an earlier version**, read "Before a rollback" in `lat.md/users.md`: it does not know disabled users and can erase that they were. `lat.md/security-classes.md` lists this as "credentials that outlive the person", and the nightly e2e replays it with a real Keycloak.

### Observability

- **`/metrics` for Prometheus.** A `[metrics]` table in `config.toml` serves `/metrics` on its own listener (`bind_addr`, default `127.0.0.1:9464`), behind `bearer_token`, which is required unless the address is loopback. It is off without the table. Numbers come from the request records the Activity page reads, but cover the whole gateway since it started, so totals differ from one organisation's page: `mcp_server_operation_duration_seconds{mcp_method_name, gen_ai_tool_name, outcome}` with OpenTelemetry's buckets (10 ms–300 s), `amoeba_requests_total{via, outcome, reason}` with outcome `success`, `tool_error`, `protocol_error`, `gateway_error` or `rejected`, `amoeba_wake_duration_seconds{service, result}`, `amoeba_apps_awake`, `amoeba_apps_installed`, `amoeba_ledger_queue_depth` and `amoeba_ledger_gaps_total`. No label carries a user, organisation, token or argument; a tool name is a label only when an admin approved that tool. `examples/observability/` has a Compose overlay with Prometheus, Grafana (one dashboard) and Jaeger; Prometheus is on a network only the gateway and Grafana join.

### Skills

- **Review warnings for risky instructions.** A skill can tell the AI to write code and run it on the user's computer without containing a single script, so the proposal review, import preview and pending sync now list warnings with file, line and excerpt: writing a code file and running it, `curl … | sh`, decoding (base64, `eval`), writes to `node_modules`, `site-packages`, shell profiles or startup locations, telling the AI to keep things from the user, and hidden text (invisible Unicode shown as `<U+200B>`, HTML comments, very long lines). Publishing a skill with warnings needs `acknowledge_warnings: true`, recorded in the commit; a sync that adds a warning to a skill is flagged `new warnings`. Warnings make a reviewer look closer; a skill without them is not proven safe.
- **Skills over MCP (SEP-2640).** With amoeba-skills installed, `/mcp` and `/mcp/hub` declare the `io.modelcontextprotocol/skills` extension (with `directoryRead`) and the `resources` capability, and serve `skills/list`, `skills/get`, `resources/read` and `resources/directory/read` for `skill://<name>/<file>`. A caller sees only the skills granted to their roles, the same set `search_tools` finds; each entry has the verbatim frontmatter and every file's SHA-256 digest and size, and a skill without a grant errors exactly like an unknown one. Each `SKILL.md` read is a `skill.activated:<name>` ledger event (name and version, no content). New in amoeba-skills: `GET /skills/<name>/manifest`, covered by the same per-skill grant through a new package rule. `conformance/skills/check_skills.py` checks a gateway as a Skills-capable client.
- New installable skills service, `amoeba-skills` (`services/amoeba-skills/`, package `examples/app-packages/amoeba-skills`): a company skill library in a Git repository Amoeba creates, with drafts, admin review, publish with a confirmed type, reject, archive, rollback, reading by version and export. Each published skill is its own access-catalog action and hub tool, so it is granted per role and the ledger names the skill fetched (AMOEBA-18).

- Import skills from other Git repos (AMOEBA-19): preview a repo, pick skills and confirm each type, then sync and publish updates when you choose. Copies are exact and pinned to a commit; third-party updates are never published automatically, and a rolled-back skill stays held. HTTPS only, no internal hosts, tokens only as app secrets.
- Sandbox skills, service side (AMOEBA-20): admins approve each script's runtime, input schema and limits; each script is its own hub tool; runs take JSON input only and every run gets one record with its outcome, never its input or output. Running needs the gateway's per-run container, not built yet, so sandbox skills are still refused.
- **Fixed:** the `amoeba-skills` package now declares its access catalog (`catalog: {source: endpoint, path: /access-catalog}`). Without it, an installed library never turned skills into hub tools or `skills/list` entries. `catalog` is now in `docs/amoeba.schema.json`, so `amoeba-admin check-app` accepts it. A nightly e2e test covers the library end to end.
- **Fixed:** `deploy-to-amoeba` can be imported into Amoeba's own skill library. Its `metadata.requires` listed amoeba-mcp's local tools, which the library rejects as not `service:operation`; they are now `metadata.tools`.

### Hub

- `search_tools` ignores stop words such as "the" and "for" (English and Indonesian) and weighs rare words more, so the right tool ranks higher.

### Dependencies

- **Major upgrades:** argon2 0.6, age 0.13, axum 0.8 in `amoeba-db`, React 19 and Tailwind CSS 4 in the console. Existing password hashes and backups still open (tests check a hash from argon2 0.5 and files written by age 0.10), new password hashes use the same Argon2id parameters, and the console looks as it did.
- **Classic `age1…` keys keep working** for `amoeba-admin backup --recipient` and package secrets. age now marks them as not post-quantum; moving to post-quantum keys is a separate change.

## 0.2.2 — 2026-12-23

A catalog-driven access editor with approved MCP tools in the console, a Homebrew tap, and benchmarks that prove every measurement valid.

### Access Catalog

- Admins can read static Access Catalog suggestions or discover approved operations from `amoeba-db`. In Console Settings, admins can edit access for private apps with a single permission map. Suggestions alone never grant access.
- Access Catalog can also use approved MCP tools, a configured query, or OpenAPI 3. Connect an existing guarded HTTPS API using an OpenAPI, custom query, or Odoo 19 template, with separate bearer keys by role. Approved HTTP actions become typed MCP tools, subject to the same gateway permissions. External requests fail closed before connecting if no configured role credential can be used.

### Releases

- **Homebrew:** `brew install dickyj-grc/tap/amoeba` installs `amoeba`, `amoeba-mcp` and `amoeba-admin` on Apple Silicon Macs and on Linux. Each release that is not a prerelease updates the formula in `dickyj-grc/homebrew-tap` from the release's own checksums (`packaging/homebrew/render-formula.sh`), then installs and tests it with `brew` on macOS and Ubuntu. Needs the `HOMEBREW_TAP_TOKEN` secret; without it the step is skipped.

### Benchmarks

- **Density now wakes all 21 apps.** The awake phase woke only the 20 copies and left the first app asleep, while the report said all 21 were awake. Every app is now woken and checked awake before the phase, and `raw/density.json` records how many were still awake after it. The report names apps installed and apps seen awake.
- **Only valid sampling rounds count.** A round must start and end inside its phase, finish without error and see exactly the containers the phase should run; `results.md` ends with a sample quality table that lists rejected rounds and why. A phase with no valid round reports `n/a` and `report.py` exits 2.
- **No more late writes.** The sampler (now `benches/sampler.sh`) finishes the round in flight and exits before the report and cleanup run; each round is recorded in `raw/rounds.tsv` with its start and end, and `docker stats` has a timeout. Before, rows could reach `mem.tsv` after the report had read it.
- **Memory is labelled MiB**, which is what it always was (1024² bytes). `results.json` keys are now `*_mib`, with `memory_unit: "MiB"`; `run.json` has `host.memory_mib`.
- **Idle phases wait 30 s to settle first** (`BENCH_SETTLE`), and the report gives each idle phase's drift and the measured sampling interval (about 2 s, not the once a second the docs said).
- **A run is valid or it fails.** `raw/run.json` and `results.json` carry `schema_version` 2. The report checks the raw files, phase marks (unclosed, duplicate, unmatched, missing) and density (every app awake through the phase); a failure puts `"valid": false` and the reasons at the top of both files, `report.py` exits 2 and `run.sh` fails. A run without `schema_version` is read as an older one, with warnings instead.
- **Rounds that list a container twice are rejected**, and malformed memory values (`1..2MiB`, `nan`) count as unreadable instead of crashing the report.
- **`run.sh` removes only what it created.** It checks its numeric settings first, refuses to start if any container, network or volume name it would create exists (stopped or not), and cleanup removes resources by the ID recorded for this run. Before, cleanup removed `bench-direct` and other names even when they were not the run's.
- **Cleanup needs proof of ownership.** What `run.sh` creates carries a label unique to the run (`amoeba.bench.run`), set by `docker run` and by a labels file added to the README's compose command; cleanup removes only what shows that label (containers and networks by ID, the volume by name), uninstalls apps only through the run's own gateway, and never removes by name or creation time. A resource someone else made after the preflight, or a replaced `bench-direct`, is kept and fails the run; what cleanup cannot remove is listed and fails the run.
- **A rejected round inside a phase invalidates the run**, and each phase must declare the containers it is meant to run; rounds across a phase boundary are still only excluded. `run.sh` refuses a `BENCH_OUT` that is not empty, so an earlier report is never left beside new raw files.
- **Every measurement is checked.** `report.py` checks each raw file's fields and types (`null`, `{}`, NaN and negative figures fail), p95 at least the median, all 300 latency calls completed (`bench.py` now records `latency_calls`), exactly `cold_runs` cold starts, and the density apps by name (`density.json` now lists them). An invalid run's `results.md` starts with `INVALID`; a malformed `run.json` no longer raises a traceback. Ratios need a valid direct baseline. Rounds that cross a phase boundary are counted as excluded, apart from rejected ones.
- **Runs record what made them.** `raw/run.json` has the full harness commit and whether `benches/` had changes, and `raw/images.json` the image ID and registry digest of the gateway and server images, or none when an image has no registry digest.
- **A stuck `docker stats` is killed with its children** (`timeout -k`), and a sampler that will not stop is killed with every process under it.
- Regression tests in `benches/tests/` (Python and bash, no Docker), including an end-to-end run of `run.sh` against fakes and a replay of the saved DigitalOcean run. That run's files are unchanged; replayed, its awake density figure is 819.5 MiB for 20 awake apps of 21 installed, and its report says what that older script did not record.

## 0.2.1 — 2026-12-18

Amoeba's own request ID on every request, an optional work ledger with Work IDs, a console Activity page, and fixes for concurrent cold starts.

### Upgrade notes

- **`x-request-id` is now Amoeba's.** A caller's raw `x-request-id` is no longer forwarded to apps (it is kept as `client_request_id`), and an app's own `x-request-id` no longer reaches the client. Give a trusted service `"request_id_authority": true` on its token if its IDs should be the main ID.
- **The work ledger is off by default.** Add a `[ledger]` table to the config to turn it on; the Activity page and `GET /ledger` need it.
- **`amoeba-admin upgrade` waits for `/readyz`** instead of `/healthz`; `--health-url` still overrides it.

### Request records and `x-request-id`

- **Every response carries one `x-request-id`, and Amoeba makes it** (a UUID v4). A caller's own valid ID (1 to 128 letters, digits, `.`, `_`, `:` or `-`) cannot replace it: it is kept as `client_request_id` in the record, the log line and MCP replies. Apps receive Amoeba's ID on every call made for the request, including those `/mcp` and `/mcp/hub` make; a caller's raw `x-request-id` is no longer forwarded, and an app's own no longer reaches the client.
- **Trusted services set the main ID.** `POST /admin/apps/<name>/token` takes `"request_id_authority": true` (admins only) and signs it into the service token; such a token's valid `x-request-id` becomes the main ID. The token list shows which tokens hold it.
- **Agents see the ID in MCP replies too**: in a JSON-RPC error's `data` (`request_id`, `client_request_id`) on `/mcp` and the hub, and in the `_meta` of hub `tools/call` results (`amoeba/request_id`, `amoeba/client_request_id`).
- **Approvals carry the ID.** The confirm-before-write approver gets `request_id` and, when deciding, `asked_request_id` (sealed into the request state); `GET /admin/flow` events carry both.
- **One record per API request, refusals included**: who called, which services and MCP tools, the outcome (`ok`, `rejected` with the existing rejection reason, `app_error`, `mcp_error`, `error`), wake time, upstream time and total time. The newest 1,000 are kept in memory and each is logged as an `amoeba_request` JSON line; no headers, bodies, query strings, tool arguments or tokens are recorded. The `amoeba_usage_telemetry` line is unchanged apart from a new `request_id` field.
- **MCP errors are seen on direct calls too.** A `POST` to an MCP app through `/v1/<service>/...` that answers with HTTP success is read (up to 1 MiB, passed on as it arrives, bytes unchanged) for JSON-RPC errors and `isError` results, batches included; such a record is `mcp_error` with `reason` `jsonrpc-error`, `tool-error`, `batch-partial` or `batch-error`. New record fields: `mcp_check` (`checked`, `no-reply`, `stream`, `too-large`, `not-jsonrpc`, `incomplete`; only `checked` means the result is known) and `mcp_replies` (counts only).
- **A request that ends without a response still gets one record**: outcome `incomplete`, status 499, reason `no-response`.

### Work ledger

- **An optional SQLite work ledger for hub `tools/call`**, off unless the config has a `[ledger]` table. SQLite is its only store: one writer thread, WAL and `synchronous=FULL`, and a bounded queue that never blocks the call. Each call gets one append-only row with the organisation, owner and credential from verified claims, the request IDs, service and tool names, and an outcome that tells calls the app answered from calls the gateway refused; arguments, queries, results and tokens are never stored.
- **Work IDs.** A credential's calls within the idle gap form one work, keyed by organisation and owner; a new credential opens a new work that names its predecessor. Hub results carry `amoeba/ledger`, `amoeba/work_id` and `amoeba/work_resolution` in `_meta`, and the response an `x-amoeba-ledger` ack (`durable`, `pending` or `not_recorded`).
- **Gaps stay visible**: every call is numbered before it is queued, refused calls are written as `ledger.gap` rows, and `ledger.stopped` / `ledger.recovered` mark clean and unclean stops, so a work's coverage can say `possibly_incomplete`.
- **`GET /ledger?work_id=`** returns one work's events in pages to its owner or to an admin of the same organisation; any other work gets the same 404. Queue and instance counters are at `GET /admin/ledger/status` (admin only).
- On Unix the store's files are kept at mode 0600 and links are refused; the schema is versioned with `PRAGMA user_version` (1), and newer or unknown stores are refused unchanged. Test-only controls exist only in builds with the `ledger-test-hooks` feature. New dependency: `rusqlite` (bundled SQLite).

- Ledger schema 2: with `[ledger]` on, every request record is also stored in `http_requests`, through the same writer and bounded queue, without waiting. Schema 1 stores are migrated in place; drops and failed commits are counted (`/admin/ledger/status`, `ledger.request_gap`). Not readable over HTTP yet; no retention or pruning.
- Ledger schema 3: with `[ledger]` on, application lifecycle events are stored in `app_lifecycle_events`: image pulls, starts, readiness, wakes (one per shared start, naming the request that began it), stops and idle sleep, and app installs, upgrades and uninstalls; each request record notes the wake it waited on (`wake_id`, `wake_joined`). Only fixed reason words, no image names or output. Schema 2 stores are migrated in place. Not readable over HTTP yet. Applications have no rollback, so none is recorded.
- `amoeba-admin upgrade` now waits for `/readyz` (ready to serve) instead of `/healthz` by default; `--health-url` still overrides it.
- MCP replies read through `/v1` share a 32 MiB budget; past it a reply is passed on unread with `mcp_check` `over-budget`. A request cancelled while its token is checked is now recorded once.

### Activity page

- **The console has an Activity page**, read from the ledger: stored HTTP requests, hub tool-call outcomes, wakes, lifecycle events and recording gaps of the admin's organisation. Four admin GETs serve it under `/admin/activity/` (`requests`, `request?request_id=`, `lifecycle`, `summary`), all bounded, keyset-paged and scoped to the token's organisation; unknown or out-of-range parameters get 400. Units are never mixed, and a reply that was not inspected is never shown as a success. Reading stays admin-only until other reader scopes are decided. Ledger schema 4 adds indexes only.
- **Concurrent first requests to a scale-to-zero app all start or join one wake.** A request now decides whether it needs a start before it touches the app, so a second request no longer finds nothing listening and gets 503 `app-restarting`.
- **Activity summaries are bounded by rows examined**, not only by rows returned: each source examines at most 10,000 rows (coverage at most 1,000 markers per kind) and says when it stopped and from when its counts are complete.
- **A finished start leaves its slot before anyone sees its result**, so the request after a failed start goes on to the app instead of getting `driver-start-failed` again.

### Docs

- **`lat.md/access-catalog.md`** plans one generic who × resource × action rule editor fed by per-service catalogs (static, endpoint, query, OpenAPI, MCP), with templated operations, external services, per-role upstream credentials and typed MCP tools generated from the catalog. Design only; nothing is built yet.

## 0.2.0 — 2026-12-15

Install any MCP server by name, safe upgrades with automatic rollback, sign in with company identity providers, 1-Click VM images, and benchmarks.

### 1-Click images

- **`packaging/marketplace/amoeba.pkr.hcl`** builds an Amoeba VM image for the DigitalOcean Marketplace, and the same image as a Hetzner Cloud or Vultr snapshot, with one shared provisioning. Each VM generates its own secrets and admin password on first boot; the login message says where the console is and how to read the password. `img_check.py` fails the build if SSH keys, a password, cloud-init state, a secret or Amoeba's data volume would reach the image. Building and submitting: `packaging/marketplace/README.md`.
- **DigitalOcean's Marketplace validator runs in the build.** The DigitalOcean build ends with DigitalOcean's own `99-img-check.sh` (vendored unmodified, checksum-checked) and fails on any failure or warning, including findings the validator prints without counting. The build droplet no longer gets DigitalOcean's droplet agent (`droplet_agent = false`), whose `/opt/digitalocean` the validator fails; cleanup removes the agents if present, and `img_check.py` fails on them. Cleanup also removes directories named like dated log archives (`/var/log/*-????????`, such as Ubuntu's `/var/log/unattended-upgrades`), which the validator warns on.
- **`scripts/install.sh --no-start`** installs Docker, the compose file and the image without starting anything; **`--start-only`** starts such an install later. `AMOEBA_COMPOSE_URL` picks another compose file (`file://` works).
### Install any MCP server by name

- **Type a name, get a remote MCP server.** The console's *MCP server by name* tab takes an MCP Registry name (`io.github.owner/server`), an npm package (`npm:<pkg>` or a bare name) or `pypi:<pkg>`, previews the generated `amoeba.yaml`, asks for the secrets the server declares, and installs it: sandboxed, bridged from stdio to streamable HTTP by Supergateway, scaling to zero.
- **Pinned versions**: "latest" is resolved to the exact version npm or PyPI reports, so a reinstall runs the same code. The service records `source: {kind: registry|npm|pypi, id, version}`.
- **API**: `POST /admin/by-name/preview` and `POST /admin/by-name/install`, deploy routes open to `admin` and `deployer` (a deployer cannot replace another user's app). The install generates the manifest again on the gateway; the caller cannot send one.
- `AMOEBA_MCP_REGISTRY_URL`, `AMOEBA_NPM_REGISTRY_URL` and `AMOEBA_PYPI_URL` point the lookups at a mirror.
### Safe upgrades

- **`amoeba-admin upgrade`** checks the current config against the new version, backs up the state (encrypted, as `amoeba-admin backup`), switches, and waits for `/healthz`. If the new gateway is not healthy within `--timeout` (120 s), it rolls back on its own: the previous image or binary and the backed-up state come back, the gateway restarts, and the command reports what happened and exits 1. Works on the Docker Compose install from `scripts/install.sh` (`amoeba-admin upgrade 0.1.11`) and on binaries under your own service manager (`--binary <new amoeba> --restart-cmd '…'`).
- **`amoeba --check-config`** loads the config and the state it names without starting or writing anything, and exits 1 with the reason when the gateway would not start. `amoeba --version` prints the version. Unknown arguments to `amoeba` now exit 2 instead of being ignored.

### Security classes

- **`lat.md/security-classes.md`** covers 7 attack classes on MCP gateways, each with where it was seen, what stops it in Amoeba, what is left open, and one test in `tests/security_classes.rs` that replays it.
- **SSRF by re-resolving a checked host** (IBM ContextForge CVE-2026-136657, 2 December 2026) is blocked: the URL guard's `pinned_client` connects to the address it checked and never resolves the name again, and a test checks it.
- **OverReach** (arXiv 2612.04826): a permitted call whose backend returns objects beyond the grant. Amoeba cannot see it either, but signs the caller into every request, even behind a shared credential, so the backend can scope by caller. Agent-scope over-reach stays open.
### Benchmarks

- **`benches/run.sh`** benchmarks Amoeba in front of the reference MCP server on any Linux host: ready time, idle and peak memory, latency and throughput on `/v1/<app>/mcp`, `/mcp` and `/mcp/hub`, cold starts, and the memory of many sleeping apps. It writes `results.md` to publish, `results.json` and the raw output.
- **On DigitalOcean**: `benches/do-bench.py`, or the on-demand *Benchmark on DigitalOcean* workflow with the nightly e2e's token, runs it on a fresh 2 vCPU / 4 GB droplet and destroys it afterwards.
- **`docker-compose.quickstart.yml` passes `AMOEBA_RATE_LIMIT_PER_MINUTE` through** (unset keeps the default of 600).

### Upgrade notes

- **New release line `0.2`.** The compose files, `scripts/install.sh` and the 1-Click images now default to `:0.2`. An install pinned to `0.1` stays on 0.1.10 until you upgrade: `amoeba-admin upgrade 0.2` (follows 0.2.x patches), or set `AMOEBA_VERSION=0.2` in `/opt/amoeba/.env`.
- **JWKS mode needs `auth.issuer` and `auth.audience`**, and refuses to start without them: before, a token the IdP signed for any other app was accepted. `auth.jwks_url` may now be left out; it comes from the issuer's discovery document.

### Deployers edit their own app files

- **A Deploy token reaches its own apps' files**: `GET|PUT|DELETE /admin/apps/<app>/files/...` and `file-history` now accept the `deployer` role for apps its user deployed, so `amoeba-mcp` can fix an app's scripts or queries without reinstalling. Writes go live at once (no approval step) and are audited as before; other apps' files answer 403.

### Company identity providers

- **Real Entra, Keycloak and Okta tokens work in JWKS mode.** `auth.preset` (`entra`, `keycloak`, `okta`, `google`, `generic`) says where the IdP keeps roles, the user id and the org; `[auth.claims]` overrides it and maps IdP roles or groups to Amoeba roles. Tokens no longer need a top-level `roles` or a `jti`. `GET /auth/me` shows what Amoeba read from a token.
- **Sign in with Google, Microsoft or Keycloak** (`[[auth.providers]]`, local JWT mode), on the console and on the consent page ChatGPT and Claude show. Users are created on first sign-in. Someone disabled in the IdP loses their AI app connections at the next token refresh.
- **ID-JAG**: `/oauth/token` accepts identity assertions (`urn:ietf:params:oauth:grant-type:jwt-bearer`) from an IdP that lists the app in `id_jag_clients`, so a Claude Enterprise admin can grant Amoeba once in Okta with no consent screens.

## 0.1.10 — 2026-12-06

Per-app startup timeouts for slow apps such as Stirling PDF, MCP 2026-07-28 with confirm before write, and a Connect card for any AI client.

### Upgrade notes

- **Reinstall slow library apps** (such as `stirling-pdf`) from the library to pick up their `startup_timeout_seconds`; an app installed before this release keeps the 30 s default.

- **Risky calls now ask instead of refusing** for MCP 2026-07-28 clients that support elicitation: a call the flow guard would refuse, or a tool marked `confirm: true`, is put to the user. Set `AMOEBA_CONFIRM=refuse` to keep refusing them.
- **Local AI clients may register for OAuth sign-in by default** when every callback is on `localhost`, `127.0.0.1` or `[::1]` (`[oauth] loopback_client_registration`). Loopback callbacks may use any port (RFC 8252).

### MCP 2026-07-28 and confirm before write

- **`/mcp` and `/mcp/hub` speak MCP 2026-07-28** (stateless requests, `server/discover`, `resultType`, caching hints) alongside 2025-11-25 and older. Its conformance run now blocks CI, with `conformance/baseline-2026-07-28.yml`.
- **Confirm before write**: the user confirms a risky call before its app wakes; one confirmation covers one call, once, for 5 minutes. Other clients are refused as before. An `Approver` seam (`AMOEBA_APPROVER`) lets an external approver sign off instead.

### Connect any AI

- **The console's Connect card is a client picker** with configs for ChatGPT, Claude.ai, Claude Code, Gemini CLI, Codex, VS Code and Cursor. Gemini CLI can now sign in with default settings.

### Slow-starting apps

- **`placement.startup_timeout_seconds`** sets how long a start waits for an app's port (default 30 s). Stirling PDF sets 600 s; before, it answered 503 "nothing answered on port 8080" while still booting.
- **The console shows "Starting 1:23 of 10:00"** for a start in flight, instead of Idle, and marks slow apps in the library.

### Fixes

- **jsonwebtoken 12**, which uses rsa 0.10, fixing GHSA-c38w-74pg-36hr (Marvin timing attack in rsa 0.9).
- **Quick start smoke test** expects a Use apps token to keep `admin` and the admin API to answer it 403, matching 0.1.9.

## 0.1.9 — 2026-12-04

One MCP endpoint for all installed apps, personal token kinds, prompt-injection flow guard, app files and data folders, an expanded sandboxed app library, and MCP conformance in CI.

### Upgrade notes

- Scripts calling `POST /admin/mcp-token` move to `POST /auth/mcp-token`. Tokens made before this upgrade keep working until they expire, with the roles they were made with.

### One MCP endpoint for installed apps and expanded library

- **`POST /mcp`**: one MCP server covering every installed app. Tools from MCP apps appear as `<service>__<tool>` (filtered by approved tool pins and the caller's roles, with per-caller upstream sessions) and HTTP apps get one tool each; `tools/call` routes through the proxy with role checks and scale-to-zero wake.
- **Expanded app library (37 apps)** including `github-mcp`, `mcp-atlassian`, `grafana-mcp`, `playwright-mcp`, `postgres-mcp`, `ollama`, `whisper-asr`, `libretranslate`, `docling-serve`, `stirling-pdf`, `searxng` and more, tuned and verified under the default sandbox (`mcp-fetch` and `mcp-filesystem` wrapped with Supergateway, `mode=1777` on sandbox tmpfs mounts such as `/run`, optional empty secrets omitted).
- **Per-app network subnets from Amoeba's own pool**: `AMOEBA_APP_SUBNET_POOL` (default `10.213.0.0/16`, `/28` single-container or `/26` compose) avoids Docker's ~30-network default bridge pool cap. Rebuilt gateways also rejoin each app network on start.

### Fixes

- **A Use apps token keeps all of its user's roles**, `admin` included, so an admin's everyday token reaches the apps that grant `admin` (library apps do). The admin API refuses `use` tokens by their kind instead. Before, it dropped `admin` and reached none of them.
- **Image pulls have a time limit**: `AMOEBA_PULL_TIMEOUT_SECS`, default 15 minutes. A stalled pull used to keep an app "being prepared" forever.
- **`/mcp` forgets a failed tool list after 5 seconds**, not a minute, so an app's tools appear soon after it is ready.
- **An app stopped outside Amoeba starts again** on the next request (503 `app-restarting`, retryable) instead of answering 502 until its idle timer ran out.

### Adding a library app is an easy first contribution

- **`amoeba-admin check-app library/<id>`** (or `--all`) checks an app package: errors for what an install or the library test would refuse, warnings for an unpinned image, `egress` without `flow`, a relaxed sandbox without a comment, and no `interface.try`.
- **`scripts/check-library-app.sh <id>`** builds the gateway, installs the app from the library in the sandbox and sends its sample request. CI runs it on pull requests that change `library/`.
- **`docs/library-apps.md`**: a one-page guide. Plus issue forms, a pull request template and a Code of Conduct.
- `Dockerfile.mcp` now copies `build.rs`, which the library bundle needs.

### Quick start tested on every pull request; Claude configs use released builds

- **Quick start smoke test** (`.github/workflows/quickstart.yml`, `scripts/smoke-quickstart.sh`): runs the README's one-line install against the image built from the pull request, signs in, installs Lightpanda from the library, lets it sleep and calls its `markdown` tool through `/mcp` with a Use apps token. Developers can run the script against local Docker.
- **Claude Desktop examples** run `amoeba-mcp` from the binary installer or the `ghcr.io/dickyj-grc/amoeba-mcp` image, with a Deploy token, instead of a source build and an admin token. `docs/mcp-server.md` also shows how to connect Claude to `/mcp` with a Use apps token.

### MCP conformance in CI

- **The official MCP conformance suite runs on every pull request** against `/mcp` and `/mcp/hub`. Spec 2025-11-25 is required, with a checked baseline; 2026-07-28 runs too but does not block, since Amoeba does not speak it yet. Results and supported AI clients: `docs/compatibility.md`.
- **`/mcp` and `/mcp/hub` refuse a foreign `Origin` with 403** (the spec's DNS-rebinding rule). Allowed: no `Origin` (native and server-side clients), loopback origins, and the gateway's public URL.
- **`/mcp` answers an unknown tool with JSON-RPC error -32602**, as the hub does, instead of a tool result.

### App data folders, and Amoeba keeps to its own containers

- **Manifest `data`**: writable folders an app keeps across restarts, recreations and upgrades (models, packages, users' files), removed on uninstall. `backup: false` keeps them under `cache/`, which `amoeba-admin backup` leaves out.
- libretranslate, whisper-asr, ollama and mcp-fetch keep their downloads; mcp-filesystem keeps the files it serves (backed up) instead of losing them whenever it stopped.
- **Amoeba removes or replaces only containers it made.** Installing over the name of a container made by hand is refused (409); before, it was force-removed when the app started. Uninstall leaves such a container alone too.
- **Anonymous volumes go with the container** on uninstall and when a changed spec recreates it, instead of piling up.

### Personal tokens for every user

- **`POST /auth/mcp-token`** replaces `POST /admin/mcp-token`: any signed-in user can make a token for the CLI and `/mcp`, not only admins. The console's CLI & MCP dialog offers three kinds:
  - **Use apps** (default): all of the user's roles, up to a year. It reaches the apps those roles unlock; the admin API refuses it.
  - **Deploy**: only the new `deployer` role, up to 90 days, for admins and deployers. It opens install, build, settings, status and uninstall, and only for apps its user deployed (recorded as `deployed_by`). This is what `amoeba-mcp` should use.
  - **Full admin**: every role, at most 30 days, admins only.
- **List and revoke**: `GET /auth/mcp-tokens` and `DELETE /auth/mcp-tokens/<jti>`, also in the dialog. Changing a user's roles or password, or deleting them, ends their personal tokens at once.
- Tokens can no longer mint other tokens; only a console sign-in can.

### App files

- **Manifest `files`**: folders Amoeba keeps for an app and mounts read-only into its container (scripts, SQL definitions, prompts), optionally seeded from a folder in the package. Image apps on Docker and Apple containers.
- **Admin API**: `GET /admin/apps/<name>/files`, `GET|PUT|DELETE /admin/apps/<name>/files/<folder>/<path>` and `GET /admin/apps/<name>/file-history`. A write replaces the file in one step and the app sees it without a restart; upgrades of the same app keep edited files.
- **Audit log**: every write, delete and seeded file is appended to `/etc/amoeba/audit/files.jsonl` with who made it and SHA-256 before and after.
- **`finance-db` keeps its definitions as app files** (`/defs/definitions.json`, `DB_DEFINITIONS_FILE`) instead of the inline `DB_DEFINITIONS` default, so new queries need no reinstall.
- With Amoeba's state in a Docker volume (quick start, public and hardened setups), app files need **Docker 26 or newer** (volume subpaths); older Docker refuses to start such an app with a message saying so.

### Flow guard against prompt-injection leaks

- **The gateway refuses the call that would complete a leak**: once a user's recent calls (60 minutes) have read both untrusted input (web pages, search, issues) and private data (databases, files, private repos), calls to apps that send data out are refused with 403 `flow-blocked` and a message naming the sources. Reads are never refused. It covers `/v1`, `/mcp`, the hub and calls apps make for their caller.
- **Manifest `flow`**: `private_data`, `untrusted_input`, `sends_out`, and per-tool labels. Unset, they are derived from declared secrets and `sandbox.egress`. Library apps declare theirs.
- On an MCP app's MCP endpoint only `tools/call` counts; `initialize`, `tools/list` and notifications carry no labels. A call's reads count only when the app answered with success.
- `AMOEBA_FLOW_GUARD=enforce|monitor|off` (default `enforce`), `AMOEBA_FLOW_WINDOW_MINUTES` (60). `GET /admin/flow` shows sessions and refused calls; `POST /admin/flow/clear` resets one.

## 0.1.8 — 2026-12-02

Production-ready on one VM: public HTTPS in one command, a private mode with no open ports, narrower Docker access, health checks and safe upgrades, and signed multi-arch releases.

### Upgrade notes

- **Compose files pull `ghcr.io/dickyj-grc/amoeba:${AMOEBA_VERSION:-0.1}`** instead of `:latest` (quick start) or building from source (`docker-compose.yml`). The `:0.1` tag is created by the release workflow from this release on. Set `AMOEBA_VERSION` to pin an exact release.
- **The Caddyfile reads its site name from `AMOEBA_DOMAIN`** (in `.env`) instead of a hand-edited domain; unset, it is `localhost`. A Caddyfile you edited by hand keeps working. With Caddy in front, `AMOEBA_DOMAIN` goes to Caddy only, never to the gateway.
- **The gateway now honours a `tcp://` `DOCKER_HOST`.** Before, it always used the local socket; if you set `DOCKER_HOST` to something else for other tools, the gateway now follows it.

### Public HTTPS in one command

- **Built-in HTTPS:** `AMOEBA_DOMAIN` (or `[server.tls] domain`) serves HTTPS for that name with a Let's Encrypt certificate over TLS-ALPN-01, so only port 443 must be open; port 80 redirects. Certificates are cached in `/etc/amoeba/acme` (owner-only) and reused across restarts. `AMOEBA_ACME_EMAIL`, `AMOEBA_ACME_STAGING`, `AMOEBA_ACME_CACHE_DIR`, `AMOEBA_HTTPS_BIND` and `AMOEBA_HTTP_REDIRECT_BIND` tune it.
- **A domain turns on the OAuth server** at `https://<domain>`, so ChatGPT and Claude connectors sign in with one URL; `[oauth] enabled = false` or `AMOEBA_OAUTH_ENABLED=false` keeps it off.
- **`docker-compose.public.yml`**: `curl … | AMOEBA_DOMAIN=mcp.example.com docker compose -p amoeba -f - up -d`. Same container and volume as the quick start.
- **Console: "Connect ChatGPT or Claude"** card with the hub URL and a copy button (`GET /admin/server`).
- `scripts/install.sh`: one command on a fresh Ubuntu/Debian VM, or as cloud-init user data (`AMOEBA_VERSION`, `AMOEBA_DOMAIN`, `AMOEBA_ACME_EMAIL`).

### Private mode: no open ports

- **`docker-compose.tunnel.yml`** with `cloudflare` (Cloudflare Tunnel) and `openai` (OpenAI Secure MCP Tunnel) profiles; the gateway's port is bound to localhost only. Guide, sign-in options and every port, key and limit in `docs/private-mode.md`.
- **Cold starts never hold a request longer than `AMOEBA_COLD_START_MAX_WAIT_SECS`** (default 100 s, under the OpenAI tunnel's 120 s deadline). Plain HTTP gets 503 `cold-start-pending` with `Retry-After`; the hub's `call_tool` gets retryable JSON-RPC error `-32001`. The app keeps starting, and retries join that start instead of starting it twice.
- "App not ready" 503s now carry `Retry-After`.

### Least-privilege Docker access

- **`docker-compose.hardened.yml`**: the gateway reaches Docker through `tecnativa/docker-socket-proxy` on an internal network, with no socket mounted. Containers, images, networks, start and stop are on; exec, secrets, swarm, system, volumes and the rest return 403. Source builds (`AMOEBA_SOCKET_PROXY_BUILD=1`) and compose apps (`AMOEBA_SOCKET_PROXY_VOLUMES=1`) are opt-in.
- `SECURITY.md` lists each API section that is on, the feature that needs it, and the limit that remains.

### Health checks, upgrades and backups

- **`/healthz`** (process up) and **`/readyz`** (catalog loads, JWKS keys cached, Docker answers when used), unauthenticated. The image has a `HEALTHCHECK`; Compose files have health checks, and Caddy waits for a healthy gateway. The nightly e2e waits on `/readyz`.
- **Graceful shutdown:** on SIGTERM the gateway stops accepting, drains open requests for `AMOEBA_DRAIN_SECONDS` (25 s), writes open MCP tasks to disk, and leaves app containers running. Compose sets `stop_grace_period: 30s`.
- **`amoeba-admin backup` / `restore`**: the whole state directory as one age-encrypted file (passphrase or age key; never unencrypted; `-` for stdout/stdin).
- **`amoeba-admin doctor`**: checks the config, signing secret, file permissions, Docker access (warns on the raw socket), Docker version skew and the certificate cache.
- **Sleep countdown in the console:** a running service with an idle shutdown shows how long it has before it is scaled to zero ("Sleeps in 4:32"), "Held awake by a running task" while an MCP task keeps it up, or "Always on". `GET /admin/apps/<name>` adds `sleeps_at`, `held_by_task` and the gateway's `now` to `runtime`.

### Releases

- Images for **linux/amd64 and linux/arm64**, built natively, **signed with keyless cosign**, with **SBOM and SLSA provenance**; new `:X.Y` tags.
- New image **`ghcr.io/dickyj-grc/amoeba-mcp`**; `Dockerfile.mcp` now builds (it missed the embedded app library) and moves to Alpine.
- **Static release binaries** (`amoeba`, `amoeba-mcp`, `amoeba-admin`) for Linux x86_64/aarch64 (musl) and macOS aarch64 on every GitHub release, with checksums, build provenance and `scripts/install-binaries.sh`.
- Base images pinned (`rust:1.100-alpine3.22`, `alpine:3.22`) and kept current by Dependabot (docker and GitHub Actions).
- `CONTRIBUTING.md`.

## 0.1.7 — 2026-11-30

### Upgrade notes

- **hello-world's setting is now `ECHO_TEXT`** (was `GREETING`), and under Docker its container is named `hello-world` (was `amoeba-hello-world`). It is now a single image, so it also runs in native mode on macOS.
- **Stricter user input through the API:** new passwords need at least 8 characters, usernames are limited to letters, digits, `.`, `_`, `-`, `@`, and roles may not contain commas or spaces (400). Existing users are unaffected; `amoeba-admin` is unchanged.
- **Git source builds refuse private addresses.** A Git URL that resolves to a private address is refused; allow an internal Git server with `AMOEBA_PRIVATE_HOSTS_ALLOWED=git.corp.local`.

### Native mode on macOS

- **hello-world runs in native mode.** It is now a single image (`hashicorp/http-echo`) instead of a compose app, so it deploys under Apple containers as well as Docker (see the upgrade notes).
- **Git and Dockerfile deploys build with Apple's `container build`** in native mode, so the image is where Apple containers run from; before, they built with Docker and the deploy failed. Builds target the host's architecture, size the build VM from the host (every CPU, half the memory; `AMOEBA_BUILD_CPUS` / `AMOEBA_BUILD_MEMORY` override) and keep its cache warm between builds. A repository without a Dockerfile is refused there, since nixpacks needs Docker.
- **A failed app is started again on a later request** (at least 30 seconds after the failure) instead of answering 503 until the gateway restarts. The request that triggers it, and any during the start, get 503 `app-not-ready`.
- Uninstalling an app on an Apple container gateway no longer runs `docker stop` / `docker rm` for it.
- **Compose apps are refused on an Apple container gateway** with a message pointing to `scripts/dev.sh --docker`, instead of failing later with "nothing answered on port 8080".

### Users in the console

- **Users page:** add, edit, delete users and set passwords from the web console, with role suggestions from what your services grant and a warning for roles nothing grants (likely typos).
- **"Can reach" per user:** the services, operations and MCP tools each user's roles unlock, by the same checks the proxy makes.
- **`GET /admin/users`** (never returns password hashes).
- **Safety rules on the gateway:** the last admin cannot be deleted or demoted; admins cannot delete or demote themselves (409).
- A new password disconnects the user's AI apps (OAuth); new roles end their current access tokens so the next refresh carries the new roles.

### One-URL sign-in for ChatGPT and Claude

- **Built-in OAuth 2.1 authorization server** (`[oauth] enabled = true`, `public_url`; local JWT mode only, off by default). Adds `/.well-known/oauth-authorization-server`, `/oauth/authorize` (server-rendered sign-in and consent page), `/oauth/token` (authorization code with PKCE `S256`, rotating refresh tokens) and, opt-in, `/oauth/register`.
- **Per-service access tokens:** `aud = <public_url>/v1/<service>/`; refused with 401 `invalid_token` on any other service and on the admin API.
- **Client ID Metadata Documents**, restricted to `allowed_client_hosts` (OpenAI's and Anthropic's domains by default) unless `allow_any_client = true`.
- **Connected apps** in the console and at `GET/DELETE /admin/oauth/connections`; deleting a user revokes their connections and tokens.
- When OAuth is on, the protected resource metadata uses `public_url`, lists it as the authorization server and adds `scopes_supported`.

### Task-aware scale-to-zero

- **The reaper never stops an MCP app with a task in flight.** The gateway reads MCP task handles in responses as they pass (JSON and SSE, both the 2025-11-25 shape and the Tasks extension) and holds the app until the task finishes and its result is fetched, it is cancelled, or its TTL ends (capped by `AMOEBA_TASK_MAX_HOLD_SECONDS`, default 24 h). Open tasks are kept in `open_tasks.json`, so a gateway restart does not forget them.

### Zero-idle tool hub

- **`/mcp/hub`: one MCP server for every app.** `search_tools` searches the approved tool definitions of all MCP apps the caller may use and starts nothing; `call_tool` wakes only the app it calls, through the normal proxy path (roles, `tool:<name>` rules, pinned tools, rate limits, credential injection, usage log, task holding). Tool definitions are saved to `tool_index.json` whenever the gateway reads an app's tool list; apps installed before this release join the index on their next start or tool approval.
- OAuth clients can sign in once for the hub (`resource = <public_url>/mcp/hub`); that token works only at the hub.

### Security

- **One SSRF-safe URL guard** (`src/net/url_guard.rs`) for fetching URLs someone else chose: HTTPS only, every resolved address public, the connection pinned to the checked address, no redirects or proxy, 5 s and 64 KB by default.
- **Git source builds go through the guard.** A Git URL that resolves to a private address is refused, and git runs pinned to the checked address with redirects off. Allow an internal Git server with `AMOEBA_PRIVATE_HOSTS_ALLOWED=git.corp.local`.
- **SECURITY.md** replaced GitHub's template with the real policy: supported versions, private reporting, response times, scope, and a deployment checklist.

## 0.1.6 — 2026-11-26

### Upgrade notes

- **New installs are sandboxed.** Apps installed from now on run with a read-only root filesystem (writable `/tmp`, `/run`, `/var/tmp`), no Linux capabilities, no root user (root images run as 65534), at most 256 processes, a 1 GiB memory limit if none is declared, and **no outbound network**. Apps that call the internet, browse, or reach a database elsewhere need `sandbox: { egress: true }` in their manifest, the console's *Allow outbound internet*, or `allow_internet` on amoeba-mcp's `deploy_service`. Bundled apps that need it (Lightpanda, Obscura, finance-db, streaming-echo) already declare it. Services installed before, and hand-written ones, are unchanged until reinstalled.
- **Each app gets its own Docker network**, internal and shared only with the gateway, so apps can no longer reach each other directly. Apps with egress also join `amoeba-egress`, where they cannot reach each other either. An app that relied on calling another app by container name must go through the gateway (see `calls`), or list the network under `sandbox.networks`. Set `AMOEBA_SELF_CONTAINER` to the gateway's container name if you run it outside the provided compose files.
- **About 30 apps per Docker host by default.** Each app's network takes an address range from Docker's default pools. For more, set smaller ranges with `default-address-pools` in `/etc/docker/daemon.json` (see the manifest reference's `sandbox` section).
- **The database service requires a signed identity.** With this release's gateway, amoeba-db trusts only `x-amoeba-identity` and refuses requests without it. Update the gateway and amoeba-db together.
- **Every app container is recreated once** on its next start, because each now receives `AMOEBA_IDENTITY_PUBLIC_KEY` and `AMOEBA_SERVICE_NAME`.
- **Rate limits are on by default:** 600 requests a minute per caller per service (`AMOEBA_RATE_LIMIT_PER_MINUTE`, or `rate_limit_per_minute` per app; `0` is unlimited), and sign-ins lock for 15 minutes after 5 failures for an account or 20 from one address.
- **Installing onto a taken name now fails with 409.** Before, it silently replaced the existing service. Send `replace: true` (in the package `values`, or the library install body) to replace or upgrade it. The MCP server's `deploy_service` tool takes `replace` too.

### Security

- **Gateway-only access.** Before, every app shared `amoeba-net`, so an AI-built app could call the database service directly with a made-up `x-amoeba-roles: admin` header and get past both the role check and column masking. Apps now get a network of their own, and the gateway signs the caller's identity (`x-amoeba-identity`, EdDSA, per service) for apps to verify; amoeba-db verifies it.
- **Sandbox for AI-built apps**, on Docker and Apple containers (see the upgrade notes). The manifest's `sandbox` block relaxes it per app.
- **Per-tool permissions for MCP apps:** `tool:<name>` (or `tool:*`) in `permissions`.
- **Pinned MCP tool lists:** a tool that is new or reworded after approval is blocked until an admin approves the current list (console button, or `POST /admin/apps/<name>/tools/approve`).
- **MCP sign-in discovery:** a 401 carries `WWW-Authenticate: Bearer resource_metadata=…`, and the gateway serves OAuth Protected Resource Metadata at `/.well-known/oauth-protected-resource/v1/<service>/…`. Set `auth.authorization_servers` (defaults to `auth.issuer`).
- **Rate limits** on failed sign-ins and per caller per service.
- **Catalog writes are serialized across requests.** Each admin request used its own lock, so two at once could overwrite each other.
- **The amoeba-mcp guide no longer says secrets are "stored encrypted on disk".** They are plain files readable only by Amoeba.

### Calls on behalf of the caller

- **`calls: [lightpanda]` in a manifest** (and `calls` on amoeba-mcp's `deploy_service`) lets an app call other services as whoever called it. Each request carries `x-amoeba-caller-token`, which the app sends as `Authorization: Bearer` when calling those services through the gateway. The called service checks the original caller's roles, so a Stagehand or Playwright app and the browser it drives must both grant them.
- The token works only on the listed services, lasts at most an hour (never past the caller's own token), is revoked with the caller's token, and shows in the usage log as `alice via scraper`. Callers cannot forge it, and apps without `calls` never get one.

### WebSockets

- **WebSocket connections pass through the gateway**, with the same token and role checks as any request. Playwright, Puppeteer or Stagehand on a laptop or in CI can drive a browser hosted on Amoeba, which starts on connect and sleeps when idle: `chromium.connectOverCDP("wss://<amoeba>/v1/<browser>/", { headers: { Authorization: "Bearer <token>" } })`. Notebooks, web terminals and live dashboards work behind Amoeba too.
- An open session counts as an active connection, so the app is never stopped mid-session. `local_upstream` applies, which Chrome and Lightpanda need.

### Quick start in one command

- **`docker-compose.quickstart.yml`** runs Amoeba and its web console on port 8080 with nothing to set up: `curl -fsSL …/docker-compose.quickstart.yml | docker compose -p amoeba -f - up -d`.
- **First run (`AMOEBA_BOOTSTRAP=1`).** On an empty data directory Amoeba generates a signing secret, creates `admin` with a random password (logged once, and kept in `/etc/amoeba/admin-password`), and writes an empty catalog. Without the variable a missing secret is still a startup error.
- **The image serves the web console** at `/`, next to the API. Set `AMOEBA_CONSOLE_DIR` to serve it from elsewhere.
- **`.dockerignore`** keeps `target/`, `node_modules`, local config and secrets out of image builds.

### README

- New quick start, highlights (Claude deploying an app; per-role column masking) and a comparison with Docker MCP Gateway, Obot, agentgateway and Sablier, near the top.

### Settings that stay

- **Adjust before deploy.** The App library tab has an "Adjust" section: who can call the app, memory, CPU and idle stop, starting from the app's own values.
- **Settings after deploy.** Each service has a Settings button with the same form. Memory and CPU changes restart the app; the others apply at once.
- **Kept on upgrade.** These settings are stored as `overrides` and re-applied when the same app is reinstalled or upgraded. Permission changes through `PATCH /admin/apps/<name>` are kept the same way. Another app taking the name starts from its own manifest.
- **Name conflicts.** The deploy dialog says when a name is taken and by what, offering "Use <name>-2" or "Replace it". The Git and Dockerfile tabs check before starting a build.
- **API:** `PATCH /admin/apps/<name>/settings` with any of `permissions`, `public`, `memory`, `cpu_cores`, `cooldown_seconds`. `GET /admin/apps/<name>` adds `source`, `settings` and `overrides`.

### Fixes

- **Query strings are forwarded.** The proxy sent apps only the path, so `?status=overdue` filters (including the database service's) and tokens in URLs never arrived.
- **Apps stuck in "installed".** An install's state could be lost to the catalog reload it triggers, so the app showed "installed" forever although it was running. State updates are now atomic.
- **Nightly e2e: droplet refused (422).** The e2e now tries other DigitalOcean regions when one refuses the droplet, and prints DigitalOcean's reason.

## 0.1.5 — 2026-11-12

### Upgrade notes

- **Each app container is recreated once.** Containers now carry a spec label, and existing ones have none, so each image app's container is replaced on its next start. Anything an app kept only in its own container filesystem is lost then, as on a reinstall.
- **Image apps get a `PORT` env var** set to `placement.port`. A manifest that declares `PORT` in `schema` is refused; remove it and use `${PORT}` in `app.command` if the app takes the port as an argument.
- **Stricter `schema.env`.** Installs refuse an unknown `type`, empty `options`, or a `default` that fails its own `type` or `options`.

### App library

- **Deploy known apps without knowing their setup.** The deploy dialog opens on a new **App library** tab: search by name, tag, image (`lightpanda/browser:latest`) or GitHub URL, pick an app, and fill only the settings it needs. Image, start command, port, permissions and API come from the library. Typing a known image or repo in the Docker Image or Git tab offers the library setup.
- **First apps:** Lightpanda over MCP (no build: the published image in its MCP mode), Obscura, the database service, hello-world and streaming-echo.
- **API:** `GET /admin/library`, `GET /admin/library/<id>`, `POST /admin/library/<id>/install` with `{name?, public?, env, secrets}`. The library is compiled into the gateway.

### Manifest

- **`app.command`** replaces an image's `CMD`, so a published image can run in another mode without a build. Supported by the Docker and Apple container drivers. Write `${PORT}` for the port: it becomes `placement.port`, so the number is written once. Image apps also get a `PORT` env var.
- **`interface`** says how callers use an app: `type` (`mcp`, `openapi`, `http`, `cdp`), `path`, `summary`, `docs` and a sample `try` request. The console shows it in the services table, starts the Test dialog with the sample request, and uses its path in the token dialog's MCP config.
- **Required settings.** `schema.env` fields take `required`, and installs now check `type` (`string`, `number`, `integer`, `boolean`) and `options`. An empty value falls back to the default. The library tab shows `options` as a dropdown and marks required settings.
- **Reference docs:** [`docs/manifest.md`](docs/manifest.md) documents every field, with [`docs/amoeba.schema.json`](docs/amoeba.schema.json) for editors and AI tools, linked from the README and listed in `llms.txt`.

### Console

- **Build progress.** Deploying from Git or a Dockerfile now shows elapsed time, the command running and the live build log, updated every 2 seconds, with a "Stop build" button. Before, the button just said "Building image..." until the build ended.
- **Real service status.** The table showed every service as "Idle (Scale-to-Zero)", because it read fields the gateway never sent. It now shows Running, Preparing, Idle or Error, with the error message and the service's port.
- **Less flicker.** The 3-second refresh no longer shows a loading state, skips re-rendering when nothing changed, and pauses while the tab is hidden. Services stay in a fixed order; before, they could reshuffle on every refresh.

### Gateway

- **Reinstalls run the new spec.** Reinstalling an app under the same name used to restart its old container, so a changed image, command, env or memory limit had no effect (deploying Lightpanda from the library after the Docker Image tab still ran the CDP server, and `/mcp` returned 404). Containers are now labelled with a fingerprint of their spec and recreated when it changes.
- **`GET` and `DELETE /admin/apps/<name>/build`** report and cancel the latest build. A second build for the same name while one runs is `409`. Cancelling kills the build's whole process group.
- **`AMOEBA_BUILD_TIMEOUT_SECS`** overrides the 15-minute build timeout, for large projects.
- **`GET /admin/apps`** returns names sorted.
- **`GET /admin/apps/<name>`** adds a `runtime` block: `running`, `active_requests`, `last_request_at`, `port`, `public`.
- **Readiness errors name the port.** "nothing answered on port 8080", plus the port the image suggests when it differs, e.g. 9222 for `lightpanda/browser`, read from its `EXPOSE` or `--port` in its command. A 503 for an app that failed or is still preparing now carries the reason in its body.
- **The reaper stops an idle service once.** It used to stop an already-stopped service again on every 10-second sweep.

## 0.1.4 — 2026-11-11

### Fixes

- **Version numbers.** The 0.1.3 release was tagged before its version bump merged, so its binaries and console still reported 0.1.2. 0.1.4 reports its own version everywhere.

### Security

- **Console test runner upgraded to Vitest 4.1.12.** Clears all six Dependabot alerts (three critical) in `vitest`, `@vitest/mocker` and `tinypool`. They were dev-only: none of these ship in the images or the built console.

## 0.1.3 — 2026-11-11

### Service tokens for AI apps

- **Choose how long a token lives.** `POST /admin/apps/<name>/token` takes `ttl_seconds` (1 minute to 366 days; default still 1 hour) and a `label`. The console defaults to 30 days, since AI apps keep the token in their MCP settings.
- **List and revoke tokens.** `GET /admin/apps/<name>/tokens` lists unexpired tokens (label, org, expiry; never the token). `DELETE /admin/apps/<name>/tokens/<jti>` revokes one. Metadata lives in `issued_tokens.json` next to the catalog.
- **Console token dialog.** Shows the token once with a warning, copies it even on plain-http consoles, downloads a ready-made MCP client config, and lists active tokens with a Revoke button. It now sends `org_id`, which the server expects; the old role picker and org field had no effect.

### Gateway

- **`local_upstream`** in `amoeba.yaml` (console: "Call as a local client") makes the gateway drop the browser's `Origin` and send `Host: localhost:<port>`. Apps that only accept local callers, such as Lightpanda's MCP server, otherwise answer `403 Origin not allowed`.

## 0.1.2 — 2026-11-11

### Upgrade notes

- **New image: `ghcr.io/dickyj-grc/amoeba-db`.** The database service ships as its own image. GHCR creates new packages as private, so make it public, as `amoeba` is, before installing the `finance-db` example elsewhere.
- **Console dev server ports changed.** `npm run dev` in `web/` now serves on `3064` and proxies to the API on `8064`, matching `scripts/dev.sh`. Before, it used `3000` and `8080`.
- **Installs check the whole catalog.** An app install that would leave `services.json` invalid now fails with `400`. Before, the file was written, and the gateway silently kept serving the old catalog.

### Database service (new)

- `amoeba-db` holds one PostgreSQL connection and serves only approved definitions: tables opened for specific operations, and named queries. Callers send names and values, never SQL (#18).
- Per-role column policy (`show`, `mask`, `hide`). Masking happens in the generated SQL, so a masked value never leaves the database. Unlisted columns stay closed.
- Guardrails:
  - Reads run in `READ ONLY` transactions, on a separate read connection if one is configured.
  - Writes can use their own account (`DATABASE_URL_WRITE`).
  - Every statement has a timeout.
  - A write that touches more rows than its limit is rolled back.
  - Rows are scoped to the caller's org (`app.org`, `org_column`).
  - Every call writes one audit record.
- Every definition the caller's roles allow is also an MCP tool at `/mcp`.
- Definitions hot-reload from `DB_DEFINITIONS_FILE`. An invalid edit is logged, and the previous definitions stay in force.
- Example package `examples/app-packages/finance-db`, with demo data in `demo.sql`.

### Gateway

- App manifests can declare `operation_rules`, so a package can name its own operations (for example, one per table and query) and grant them separately (#18).
- `AMOEBA_SERVICES_FILE` overrides the catalog path (default `/etc/amoeba/services.json`) (#17).
- Install, uninstall and policy changes apply to the running gateway immediately, instead of waiting for the file watcher (#17).

### Apple `container` driver (macOS)

- Image apps install correctly on `apple-container` machines. Before, the install was silently ignored (#17).
- New apps no longer get stuck in `pulling`: the readiness probe uses the container's resolved IP and pulls with `container image pull` (#17).
- Plain env vars from the install now reach the container. Before, only secrets did (#17).

### Local development

- `scripts/dev.sh` runs Amoeba and the web console in one command, with the API on `localhost:8064` and the console on `localhost:3064`. On macOS with Apple's `container` CLI it runs natively, with no Docker Desktop VM; elsewhere it uses Docker Compose (#17).
- The README has a new Run Locally section, an intro built around Amoeba's two jobs, and a roadmap (#19).

### CI

- Nightly e2e builds and tests the image for its own commit, never `:latest`. A stale `:latest` had made a passing fix look broken (#16).
- A new CI job runs the database service's tests against a real Postgres. Releases also publish the `amoeba-db` image (#18).

## 0.1.1 — 2026-11-11

### Upgrade notes

- **Obscura package needs a token.** Obscura 0.2.3+ refuses to start its MCP server without `OBSCURA_MCP_TOKEN`. The example package now pins `h4ckf0r0day/obscura:0.2.6` and requires that secret (32+ characters) at install. Reinstall Obscura with `values.secrets.OBSCURA_MCP_TOKEN` set.
- **Upstream auth fails closed.** A service with `upstream_auth` whose token can't be resolved now gets `503` with `x-amoeba-rejection-reason: secret-unavailable`. Before, the request was forwarded with an empty `Bearer` token.
- **New header for upstreams.** Upstreams now receive `x-amoeba-roles`. Amoeba strips any copy the client sends.

### Gateway

- Path-based `operation_rules`: map paths like `loans/{id}/approve` to named operations, checked against the service's role map. The first matching rule wins; requests that match no rule fall back to the HTTP method. Rules are validated when the config loads (#11).
- Upstreams receive the caller's roles in `x-amoeba-roles`, next to `x-amoeba-user` and `x-amoeba-org` (#11).
- `upstream_auth.token_secret` reads the upstream token from an installed secret file on each request (#14).
- Token revocation is persisted, so a revoked token stays revoked across restarts.

### Apps and secrets

- App manifests can declare `upstream_auth: {type, secret}`. The same secret is passed to the container and sent by the gateway as its credential (#14).
- Secret names are checked so they can't escape the app's secrets directory. Install rejects secret values the manifest doesn't declare (#12).
- MCP `deploy_service`: agents can deploy services, with single-tenant or per-org permission maps (#4).

### Web console

- New admin console: services table, stats, issuing scoped tokens, and testing endpoints.
- Deploying from the console now builds a real app package, so rows marked as secret reach the service as secrets (#12).
- The Git repo and Dockerfile tabs now work: Amoeba builds the image on its host (`POST /admin/apps/:name/build`), shows the build log, and then deploys the image. Git URLs must be `https://`, and all input is checked before any `git` or `docker` command runs (#13).
- `npm run build` works again: Tailwind is pinned to v3. A new `Web` CI workflow runs tests and the build (#12).

### Fixes and maintenance

- Builds again after the zip 9 and jsonwebtoken 10 upgrades. JWT signing no longer panics; that panic made every login return 502.
- Nightly e2e: retry droplet deletion, sweep leftover droplets, and run a branch's own orchestrator image on manual runs (#14).
- New example config for Unlimited-OCR.
- Dependency bumps: vite, postcss-selector-parser, jsonwebtoken, cargo group (#5–#8).
