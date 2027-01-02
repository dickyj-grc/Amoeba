# Dev

`scripts/dev.sh` runs Amoeba locally in one command: the API on `localhost:8064` and the web console on `localhost:3064`.

It creates `.env` with a random JWT secret, an empty service catalog and an `admin` user, and prints the admin password. `--down` stops everything; `--help` lists the other flags.

## Mode selection

The script picks native mode on macOS when Apple's `container` CLI and `cargo` are installed, and docker mode everywhere else. `--native` and `--docker` override it.

Each mode keeps its own state so their catalogs never mix: native in `.dev/native/`, docker in `config/` (mounted at `/etc/amoeba`).

## Native mode on macOS

Amoeba runs as a native binary and starts apps as Apple `container` micro-VMs, so no Docker Desktop VM or x86 emulation is involved.

The script builds `amoeba` and `amoeba-admin` in release mode and writes a catalog whose only machine uses the `apple-container` driver. It then starts the server with `AMOEBA_CONFIG`, `AMOEBA_SERVICES_FILE` and `AMOEBA_SECRETS_DIR` pointing into `.dev/native/`. `AMOEBA_SERVICES_FILE` overrides the default `/etc/amoeba/services.json`.

Compose apps (`app.type: compose`, such as the Obscura and streaming-echo examples) still need Docker, so use docker mode for those. The hello-world example is a single image, so it runs in both modes.

### Apple container installs

An image app installed on an `apple-container` machine must leave a catalog the loader accepts, and its readiness probe must use the driver's resolved IP.

Apple containers get a new IP on every start, so the loader rejects `placement.ip` for them. [[src/apps/manager.rs#AppManager#install]] drops it, and validates the whole catalog with [[src/config/watcher.rs#validate_catalog]] before writing so a bad entry fails the install instead of being silently skipped on reload. [[src/apps/manager.rs#spawn_readiness_probe]] pulls with `container image pull` and probes the host returned by `ensure_started`. The Apple driver passes plain `env` as well as secrets, like the Docker driver. Uninstall removes the Apple container and its network and leaves Docker alone, so it logs no `docker stop` failure for a container Docker never had.

### Compose apps are refused

Installing a compose app on an `apple-container` machine fails at once with a message pointing to docker mode, instead of failing later as "nothing answered on port N".

Compose stacks always run under Docker, and the gateway routes to the compose service name, which only Docker's network resolves; a native gateway on the host cannot reach it. [[src/apps/manager.rs#refuse_compose_on_apple_container]] checks this in [[src/apps/manager.rs#AppManager#install]] before anything is written.

## Docker mode

The orchestrator runs in Docker Compose with `docker-compose.dev.yml`, which publishes only the orchestrator on `127.0.0.1:8064` (no Caddy). Inside the container it still listens on 8080.

By default it pulls `ghcr.io/dickyj-grc/amoeba:latest`, published for `linux/amd64` and `linux/arm64` (see [[release#Images]]), so Apple Silicon runs it natively; `--build` builds an image from the checkout instead.

## Docker connection

The gateway reaches Docker the way the `docker` CLI does: `DOCKER_HOST` if set (`unix://`, `tcp://`, `http://`), else the local socket.

[[src/state.rs#AppState#new]] uses bollard's `connect_with_defaults`; `connect_with_local_defaults` ignored `tcp://`, so a socket proxy only worked for the CLI-driven paths (compose, builds, pulls). `docker-compose.hardened.yml` puts `tecnativa/docker-socket-proxy` between the gateway and the socket; SECURITY.md lists the API sections it allows and why. The proxy has a fixed address, since any container could take its name ([[gateway#Gateway is the only way in#Names only Amoeba uses]]).

## Private mode

`docker-compose.tunnel.yml` reaches the gateway through Cloudflare Tunnel or OpenAI's Secure MCP Tunnel, with port 8080 bound to `127.0.0.1` only.

Profiles `cloudflare` (`cloudflared`, `TUNNEL_TOKEN`) and `openai` (`tunnel-client` mounted from the host into a distroless image, pointed at `/mcp/hub`). `docs/private-mode.md` compares them with a public domain and covers sign-in through the OpenAI tunnel; [[gateway#Gateway#Cold start cap]] keeps cold starts under the tunnel's deadline.

## Quick start

`docker-compose.quickstart.yml` runs the published image on port 8080 with the web console, so a first-time user needs one `docker compose up` and no checkout.

The compose file can be piped to `docker compose -p amoeba -f - up -d`, so the README gives one command. State lives in the `amoeba-data` volume, apps join the `amoeba-net` network by name, and the Docker socket lets Amoeba start them.

CI runs that exact command on every pull request, against the image built from it ([[release#Quick start smoke test]]).

### First run

With `AMOEBA_BOOTSTRAP=1`, an empty `/etc/amoeba` gets a signing secret, an `admin` user and an empty catalog, so the quick start needs no setup step.

[[src/bootstrap.rs#jwt_secret]] keeps a generated secret in `jwt_secret`, used only when there is no `config.toml` and no `AMOEBA_LOCAL_JWT_SECRET`. [[src/bootstrap.rs#ensure_admin]] creates `admin` only when there are no users, writes its random password to `admin-password` (mode 0600) and logs it once. [[src/bootstrap.rs#ensure_catalog]] writes a one-machine Docker catalog when there is none. Existing state is never changed. Without the variable a missing secret is still a startup error, so a misconfigured production server fails closed.

### Console in the image

The Dockerfile builds `web/` and copies it to `/app/console`; the gateway serves it at every path the API does not use, with `index.html` as the fallback. `AMOEBA_CONSOLE_DIR` moves it; without the directory nothing is served, as before.

## Continuous integration

Every pull request, into any branch, runs `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings` and `cargo test` for the gateway and each service crate.

`.github/workflows/rust.yml` has one job per crate: the gateway at the root, `services/amoeba-db` (against a Postgres service container) and `services/amoeba-skills`. Each service crate has its own `Cargo.lock`, so each job builds in its own directory with its own `Swatinem/rust-cache` entry. Pull requests are not limited to `main`, so a pull request stacked on another one is checked before its base merges.

### Compose files

`scripts/check-compose.sh` runs `docker compose config` with placeholder secrets on every Compose file and each documented overlay combination.

The combinations: the dev, e2e and observability overlays on `docker-compose.yml`; hardened and both tunnel profiles on the quick start; the public file; each example app's `compose.yaml`.

It also requires Prometheus in the observability example to sit on the `observability` network alone, the rule #93 fixed: Prometheus has no login. `.github/workflows/compose.yml` runs it on pull requests that touch a Compose file and on `main`.

### Dependency updates

Dependabot (`.github/dependabot.yml`) opens weekly pull requests for base images, GitHub Actions, the three Cargo lockfiles and the console's npm packages.

Cargo and npm minor and patch updates come grouped, one pull request per directory; major versions come one by one, since they are the ones that break builds.

Every ecosystem has a 7-day `cooldown`: a release is proposed only once it is a week old, since most malicious or broken releases are yanked within days. Security updates for a known vulnerability skip the wait.

### Dependency checks

`cargo-deny` checks every crate in the three `Cargo.lock` files against `deny.toml`: RustSec advisories, yanked versions, licenses and sources.

`.github/workflows/deny.yml` runs it in each crate directory with the root `deny.toml`, on pull requests that change a manifest or lockfile, on `main`, and daily, because a new advisory can name a crate that passed yesterday.

A vulnerable, unsound or yanked crate fails the check, and so does a crate from anywhere but crates.io or under a license outside the permissive list (MIT, Apache-2.0, BSD-3-Clause, ISC and similar). An advisory that does not apply is ignored in `deny.toml` with the reason, and removed once the crate is upgraded.

### Scorecard and docs site

`scorecard.yml` runs the OpenSSF Scorecard weekly and on pushes to `main`, feeding the README badge; `docs.yml` builds `docs/` into the GitHub Pages site.

The docs build runs on pull requests that change `docs/` and publishes only from `main`. Publishing needs Pages set to "GitHub Actions" in the repository settings; until then the deploy job fails and nothing is published. Every file in `docs/` is published, images included.

### README and docs pages

`README.md` stays short: the ten things Amoeba gives a company, each linking to a page, then the quick start and a table of the docs pages. Reference material lives in `docs/`, which `docs.yml` publishes.

The quick-start one-liner must stay in the README, because [[release#Quick start smoke test#Same command as the README]] reads it from there. Docs pages link to each other relatively and to repo files by full GitHub URL, so they work both on GitHub and on the Pages site. A command containing `{{` sits between `<!-- {% raw %} -->` comments so Jekyll leaves it alone.

### Agent instructions

`AGENTS.md` at the root points agents that read it (Codex, Cursor, Copilot) to `CLAUDE.md`, `lat.md/` and `CONTRIBUTING.md`, so every agent follows one set of rules.

`CONTRIBUTING.md` has a *Contributing with AI agents* section: `Done-by` and `Co-Authored-By` trailers, a test plan with the commands run, and `lat check`.
