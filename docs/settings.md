---
title: Settings reference
description: Every AMOEBA_* environment variable the gateway, amoeba-admin, amoeba-mcp, the Compose files and the installers read, with its default and what it changes.
---

# Settings reference

Every `AMOEBA_*` environment variable, in one place. Most installs need none of them beyond what the Compose files already set; the ones worth a look first are marked **Security**.

A test (`tests/settings_reference.rs`) fails when the code reads a variable this page does not list, or this page lists one nothing reads, so the list stays complete.

## Setting them

With Docker Compose, put them under the gateway's `environment:` in your own Compose file, or in the `.env` file next to it for the ones the Compose file passes on (`${AMOEBA_…}`). Then run `docker compose up -d` again; the gateway reads them at start.

Run natively, they are ordinary environment variables of the `amoeba` process. Where `config.toml` has the same setting, the file wins; the variables are for a start without one, as in the quick start.

A value that cannot be read (say, `AMOEBA_RATE_LIMIT_PER_MINUTE=lots`) falls back to the default; a setting with a fixed set of values logs a warning and takes the safe one.

## Security

| Variable | Default | What it does |
|---|---|---|
| `AMOEBA_ALERT_WEBHOOK_URL` | off | **Security.** A URL that gets a JSON `POST` when someone uses the decoy key (`/etc/amoeba/admin-token`), at most once a minute, with the caller's address. Point it at Slack, Teams or your paging tool. See [lockdown](https://github.com/dickyj-grc/Amoeba/blob/main/lat.md/lockdown.md). |
| `AMOEBA_DECOY_LOCKDOWN` | off | **Security.** `1` also starts a lockdown when the decoy key is used: every token ends and everything but sign-in and the Keys page closes until `amoeba-admin unlock`. Off by default, because whoever finds the decoy could stop the gateway with it on purpose. |
| `AMOEBA_ENCRYPTION_KEY_FILE` | off (set in every Compose file) | **Security.** The key file that encrypts apps' saved keys and sign-in providers' refresh tokens on disk. The Compose files use `/etc/amoeba-key/key` in a volume of its own. Keep the recovery copy: `amoeba-admin encryption-key`. Without it the gateway and doctor warn that keys are stored unencrypted. |
| `AMOEBA_LOCAL_JWT_SECRET` | none | **Security.** The secret that signs sign-ins in `local_jwt` mode when there is no `config.toml`. Required then, unless `AMOEBA_BOOTSTRAP` made one. Use a long random value; anyone who has it can sign in as anyone. |
| `AMOEBA_RATE_LIMIT_PER_MINUTE` | `600` | **Security.** Requests per caller, per app, per minute. `0` turns the limit off. |
| `AMOEBA_FLOW_GUARD` | `enforce` | **Security.** The rule that stops one AI session from reading untrusted input and private data and then sending data out. `monitor` only logs what it would refuse; `off` turns it off. |
| `AMOEBA_FLOW_WINDOW_MINUTES` | `60` | How long a session remembers what it read, for the flow guard. |
| `AMOEBA_CONFIRM` | `ask` | **Security.** Tool calls marked as needing confirmation: `ask` asks a client that can show a form and refuses the rest; `refuse` refuses them all. |
| `AMOEBA_APPROVER` | `self` | Who approves such a call: `self` is the person who made it. Any other value refuses every call that needs approval. |
| `AMOEBA_PRIVATE_HOSTS_ALLOWED` | none | **Security.** Host names, comma separated, that may resolve to private addresses, such as an internal Git server for skill imports (`git.corp.local`). Everything else on a private address is refused, so an app or import cannot reach your internal network. |
| `AMOEBA_AGE_SECRET_KEY` | none | The age identity (`AGE-SECRET-KEY-1…`) that decrypts secret files shipped inside app packages. Only needed for packages with `file:` secrets. |

## Start-up and state

| Variable | Default | What it does |
|---|---|---|
| `AMOEBA_BOOTSTRAP` | off (on in the quick start) | `1`: on first start, make a signing secret, an `admin` user with a random password (`/etc/amoeba/admin-password`) and an empty catalog. Existing state is never changed. |
| `AMOEBA_CONFIG` | `/etc/amoeba/config.toml` | Where `config.toml` is. Without the file, settings come from these variables. |
| `AMOEBA_SERVICES_FILE` | `/etc/amoeba/services.json` | The app catalog, for a native run that keeps it elsewhere. |
| `AMOEBA_SECRETS_DIR` | `/etc/amoeba/secrets` | Where apps' saved keys are, for a native run. |
| `AMOEBA_IDENTITY_KEY_FILE` | `/etc/amoeba/identity_key` | The key that signs the identity header apps receive (`x-amoeba-identity`). Made on first start. |
| `AMOEBA_CONSOLE_DIR` | `/app/console` | Where the web console's files are. Without them the gateway serves the API only. |
| `AMOEBA_TOKEN_TTL_SECONDS` | `3600` | How long a console sign-in lasts. |
| `AMOEBA_DRAIN_SECONDS` | `25` | On shutdown, how long open requests get to finish. Keep it under Compose's `stop_grace_period` (30 s). |

## HTTPS and public access

| Variable | Default | What it does |
|---|---|---|
| `AMOEBA_DOMAIN` | none | A public DNS name pointing at this host: the gateway serves HTTPS for it with a Let's Encrypt certificate. See [On a public domain](install.md#on-a-public-domain-with-https). |
| `AMOEBA_ACME_EMAIL` | none | The contact Let's Encrypt writes to about the certificate. |
| `AMOEBA_ACME_STAGING` | off | `1` uses Let's Encrypt's staging server, for trying a setup without hitting its limits. Browsers do not trust its certificates. |
| `AMOEBA_ACME_CACHE_DIR` | `/etc/amoeba/acme` | Where certificates are kept across restarts. |
| `AMOEBA_HTTPS_BIND` | `0.0.0.0:443` | The HTTPS listener, with `AMOEBA_DOMAIN`. |
| `AMOEBA_HTTP_REDIRECT_BIND` | `0.0.0.0:80` | The plain HTTP listener, which answers certificate checks and redirects to HTTPS. |
| `AMOEBA_OAUTH_PUBLIC_URL` | none | Turns on the OAuth server ChatGPT and Claude sign in through, with this public URL, when there is no `config.toml`. See [Sign-in and users](auth.md). |
| `AMOEBA_OAUTH_ENABLED` | on with a domain | `false` keeps the OAuth server off even with `AMOEBA_DOMAIN`. |

## Docker and apps

| Variable | Default | What it does |
|---|---|---|
| `AMOEBA_SELF_CONTAINER` | the container's host name | The gateway's own container, which joins each app's network. The Compose files set it to `amoeba`. |
| `AMOEBA_DOCKER_NETWORK` | `amoeba-net` | The network the gateway and older apps share. |
| `AMOEBA_APP_NETWORKS` | none | Docker networks apps may join with `sandbox.networks`, such as a database's: names, comma separated. |
| `AMOEBA_APP_SUBNET_POOL` | `10.213.0.0/16` | The address range each app's own network is carved from. Change it if it overlaps a network you use. |
| `AMOEBA_COLD_START_MAX_WAIT_SECS` | `100` | How long a request waits for a stopped app to start before it gets "still being prepared". Tunnels and AI clients give up after about two minutes. |
| `AMOEBA_READINESS_TIMEOUT_MS` | `30000` | How long a start waits for the app's port, when its manifest sets no `placement.startup_timeout_seconds`. |
| `AMOEBA_PULL_TIMEOUT_SECS` | `900` | How long an image pull may take before the install fails. |
| `AMOEBA_BUILD_TIMEOUT_SECS` | `900` | How long a source build may take. |
| `AMOEBA_BUILD_CPUS` | all the host's CPUs | CPUs a source build may use. |
| `AMOEBA_BUILD_MEMORY` | half the host's memory, at least `2G` (`4G` if unknown) | Memory a source build may use. |
| `AMOEBA_TASK_MAX_HOLD_SECONDS` | `86400` | For MCP tasks, how long a finished task's result is waited for when the status does not carry it. |

## Installing apps by name

| Variable | Default | What it does |
|---|---|---|
| `AMOEBA_MCP_REGISTRY_URL` | `https://registry.modelcontextprotocol.io` | The MCP registry apps are looked up in. |
| `AMOEBA_NPM_REGISTRY_URL` | `https://registry.npmjs.org` | The npm registry, for a mirror. |
| `AMOEBA_PYPI_URL` | `https://pypi.org` | The Python package index, for a mirror. |

## Metrics

| Variable | Default | What it does |
|---|---|---|
| `AMOEBA_METRICS_BIND_ADDR` | off | Serves Prometheus `/metrics` on this address (say `127.0.0.1:9464`) when there is no `config.toml`. |
| `AMOEBA_METRICS_BEARER_TOKEN` | none | **Security.** The token Prometheus must send. Required unless the address is loopback. |

## Compose files and installers

Read by the Compose files or the install scripts, not by the gateway.

| Variable | Default | What it does |
|---|---|---|
| `AMOEBA_VERSION` | `0.2` | The image tag the Compose files run, and the release the installers fetch. `0.2` follows the newest 0.2.x; an exact version pins it. |
| `AMOEBA_DIR` | `/opt/amoeba` | Where `scripts/install.sh` puts the Compose file and `.env`. |
| `AMOEBA_COMPOSE_URL` | the quick start's or public file from `main` | Another Compose file for `scripts/install.sh` (`file://` works). |
| `AMOEBA_INSTALL_DIR` | `/usr/local/bin`, else `~/.local/bin` | Where `scripts/install-binaries.sh` puts the binaries. |
| `AMOEBA_REPO` | `dickyj-grc/Amoeba` | The GitHub repository `scripts/install-binaries.sh` downloads releases from, for a fork. |
| `AMOEBA_DOWNLOAD_URL` | the release on GitHub | A URL holding the release files, for a mirror; overrides `AMOEBA_REPO` and `AMOEBA_VERSION`. |
| `AMOEBA_SOCKET_PROXY_PREFIX` | `10.214.213` | With `docker-compose.hardened.yml`: the first three numbers of the Docker proxy's network. Change it if that range is in use. |
| `AMOEBA_SOCKET_PROXY_BUILD` | `0` | With `docker-compose.hardened.yml`: `1` lets the gateway run source builds through the proxy. |
| `AMOEBA_SOCKET_PROXY_VOLUMES` | `0` | With `docker-compose.hardened.yml`: `1` lets compose apps work through the proxy. |

## amoeba-admin

| Variable | Default | What it does |
|---|---|---|
| `AMOEBA_BACKUP_PASSPHRASE` | none | **Security.** The passphrase for `amoeba-admin backup` and `restore`, instead of `--passphrase-file`. Never put it on the command line. |

## amoeba-mcp

[amoeba-mcp](mcp-server.md) runs on your machine or in its own container, and reads its own settings.

| Variable | Default | What it does |
|---|---|---|
| `AMOEBA_URL` | `http://localhost:8080` | The gateway. |
| `AMOEBA_TOKEN` | none | **Security.** A Deploy token from the console. Required. |
| `AMOEBA_REGISTRY` | none | Registry prefix for the images it builds and pushes. |
| `AMOEBA_BUILD_DIR` | `$TMPDIR/amoeba-builds` | Where build contexts are made. |
| `AMOEBA_ORG` | `mcp` | The organisation a deploy uses when it names none. |
| `AMOEBA_CONTAINER_RUNTIME` | found on the machine | `docker` or `container` (Apple's), for builds. |
| `AMOEBA_MCP_LOG` | `error` | Log level. |

## Given to your apps

Amoeba sets these in every app's environment; you do not set them.

| Variable | What it holds |
|---|---|
| `AMOEBA_SERVICE_NAME` | The app's name, which the identity token it receives must be for. |
| `AMOEBA_IDENTITY_PUBLIC_KEY` | The gateway's public key, to check the `x-amoeba-identity` header. |
