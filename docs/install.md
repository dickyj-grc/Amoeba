---
title: Installing and running Amoeba
description: Every way to run Amoeba: quick start, public HTTPS, VMs, 1-click images, releases, private mode, Docker Compose with Caddy, health, upgrades, backups, and running from a checkout.
---

# Installing and running Amoeba

## Quick start

One command, on any machine with Docker:

```bash
curl -fsSL https://raw.githubusercontent.com/dickyj-grc/Amoeba/main/docker-compose.quickstart.yml | docker compose -p amoeba -f - up -d
```

Open <http://localhost:8080> and sign in as `admin`; `docker logs amoeba 2>&1 | grep password` prints the password the first run made. Stop it with `docker compose -p amoeba down`.

### Choosing how people reach Amoeba

The quick start listens on plain `http://localhost:8080`: enough to try Amoeba, but ChatGPT and Claude connectors need a public **HTTPS** URL. Pick one of these:

| Setup | You need | Who handles HTTPS | Command or file |
|---|---|---|---|
| **Built-in HTTPS** (recommended) | A domain with a DNS record pointing at the VM; ports 80 and 443 open | Amoeba itself | `AMOEBA_DOMAIN=… docker compose -f docker-compose.public.yml` ([below](#on-a-public-domain-with-https)) |
| **Caddy in front** | The same domain and ports | Caddy | `docker-compose.yml` ([Deployment](#deployment-docker-compose)) |
| **Private tunnel** | A Cloudflare account, or an OpenAI tunnel; no open ports, no DNS record to the VM | The tunnel provider | `docker-compose.tunnel.yml` ([Private mode](#private-mode-no-open-ports)) |

`AMOEBA_DOMAIN` means "the public name of this gateway". Which program uses it depends on the setup: with built-in HTTPS, Amoeba gets the certificate for it; with Caddy, only Caddy reads it and Amoeba stays on plain HTTP behind it. Without `AMOEBA_DOMAIN`, Amoeba never opens port 443 or contacts Let's Encrypt.

## On a public domain, with HTTPS

You still need your own domain; what you no longer need is a reverse proxy. Create a DNS A record (and AAAA, if the VM has IPv6) for a name such as `mcp.example.com` pointing at the VM, open ports 80 and 443, then:

```bash
curl -fsSL https://raw.githubusercontent.com/dickyj-grc/Amoeba/main/docker-compose.public.yml \
  | AMOEBA_DOMAIN=mcp.example.com docker compose -p amoeba -f - up -d
```

Put `AMOEBA_DOMAIN` on the `docker compose` side of the pipe, as above: in front of `curl` it would reach only `curl`. What happens next:

1. Amoeba opens HTTPS on port 443 and asks Let's Encrypt for a certificate for `mcp.example.com`.
2. Let's Encrypt checks that the name points at this VM by connecting to it on port 443 (TLS-ALPN-01), which Amoeba answers itself. This is why DNS must be in place first. Port 80 only redirects to HTTPS.
3. The certificate is usually there within a minute or two. It is kept in the data volume (`/etc/amoeba/acme`), reused on restart and renewed automatically before it expires.
4. Amoeba's OAuth server turns on at `https://mcp.example.com`, so ChatGPT and Claude can sign people in with one URL. Open `https://mcp.example.com`, sign in, and the console's **Connect ChatGPT or Claude** card shows the URL to paste: `https://mcp.example.com/mcp/hub`.

Plain HTTP on 8080 stays open on the VM itself (`127.0.0.1:8080`) for scripts and health checks. Useful settings:

| Variable | Default | What it does |
|---|---|---|
| `AMOEBA_DOMAIN` | unset (no HTTPS) | The public DNS name to serve and get a certificate for |
| `AMOEBA_ACME_EMAIL` | unset | Where Let's Encrypt sends expiry warnings |
| `AMOEBA_ACME_STAGING` | `0` | `1` uses Let's Encrypt's staging service (untrusted certificates, generous rate limits) while you check DNS |
| `AMOEBA_OAUTH_ENABLED` | on with a domain | `false` keeps the OAuth server off, e.g. when connectors sign in through your own identity provider |

A quick-start install switches over with the command above and keeps its users and apps (same container and data volume). Running Amoeba without Docker? Set `[server.tls] domain = "mcp.example.com"` in `config.toml` instead; see `config/config.example.toml`.

> **About the Docker socket.** The quick start mounts `/var/run/docker.sock` so Amoeba can start and stop your apps as sibling containers. Access to that socket is equivalent to root on the host, so treat the Amoeba container as a privileged component: run it on a host or VM dedicated to Amoeba and its apps, and keep the console off the public internet unless it is behind TLS. To narrow it, add `-f docker-compose.hardened.yml`: the gateway then reaches Docker through a socket proxy that allows only what Amoeba uses, with no socket mounted in the gateway (see [Least-privilege Docker access](#least-privilege-docker-access)).

## On a fresh VM, or as cloud-init

```bash
curl -fsSL https://raw.githubusercontent.com/dickyj-grc/Amoeba/main/scripts/install.sh | sudo AMOEBA_DOMAIN=mcp.example.com bash
```

It installs Docker if missing and starts the public setup (without `AMOEBA_DOMAIN`, the quick start). Paste the same file as cloud-init user data on DigitalOcean, Hetzner or any Ubuntu VM.

## 1-Click images (DigitalOcean, Hetzner, Vultr)

`packaging/marketplace/` builds a ready VM image with Packer from the same installer: Docker and Amoeba are in the image, and each VM generates its own signing secret and admin password on first boot. The login message shows the console URL and how to read the password. How to build each image and submit the DigitalOcean Marketplace one: [packaging/marketplace/README.md](https://github.com/dickyj-grc/Amoeba/blob/main/packaging/marketplace/README.md).

## Releases: multi-arch, signed, and binaries

Images (`ghcr.io/dickyj-grc/amoeba`, `amoeba-mcp`, `amoeba-db`) are published for `linux/amd64` and `linux/arm64`, so they run natively on Graviton, Ampere and Hetzner CAX VMs. Tags: `:X.Y.Z`, `:X.Y` (follows patch releases) and `:latest`. Each image is signed with keyless cosign and carries an SBOM and SLSA provenance:

<!-- {% raw %} -->
```bash
cosign verify ghcr.io/dickyj-grc/amoeba:0.2 \
  --certificate-identity-regexp '^https://github\.com/dickyj-grc/Amoeba/\.github/workflows/docker-release\.yml@refs/(heads/main|tags/v.*)$' \
  --certificate-oidc-issuer https://token.actions.githubusercontent.com
docker buildx imagetools inspect ghcr.io/dickyj-grc/amoeba:0.2 --format '{{ json .SBOM }}'
```
<!-- {% endraw %} -->

Every GitHub release also carries static binaries of `amoeba`, `amoeba-mcp` and `amoeba-admin` for Linux (x86_64, aarch64) and macOS (Apple Silicon), with checksums and build provenance. To install `amoeba-mcp` on a Mac and point it at a remote gateway:

```bash
curl -fsSL https://raw.githubusercontent.com/dickyj-grc/Amoeba/main/scripts/install-binaries.sh | sh
```

Or with Homebrew (Apple Silicon Macs and Linux):

```bash
brew install dickyj-grc/tap/amoeba
```

Give `amoeba-mcp` a **Deploy** token from the console (**CLI & MCP → Deploy**), not a full admin token. It can manage only the apps it deployed (install, settings, builds, uninstall, and their app files) and lasts at most 90 days. The Claude Desktop config, with the binary or the `ghcr.io/dickyj-grc/amoeba-mcp` image, is in [docs/mcp-server.md](mcp-server.md#4-configure-your-ai-client). To let Claude *use* your apps, connect it to `/mcp` with a **Use apps** token instead ([how](mcp-server.md#use-the-installed-apps-from-claude)).

## Private mode: no open ports

If your server has no public IP, or inbound ports are not allowed, reach Amoeba through an outbound-only tunnel instead: Cloudflare Tunnel, or OpenAI's Secure MCP Tunnel for ChatGPT.

```bash
docker compose -p amoeba -f docker-compose.quickstart.yml -f docker-compose.tunnel.yml --profile cloudflare up -d   # or --profile openai
```

The tunnel overlay binds the gateway's port to `127.0.0.1` only, so nothing listens on the network. [docs/private-mode.md](private-mode.md) compares the three options (public domain, Cloudflare Tunnel, OpenAI tunnel), covers sign-in through each, and lists every port, key and limit involved. A cold start never holds a request past `AMOEBA_COLD_START_MAX_WAIT_SECS` (100 s, under the OpenAI tunnel's 120 s deadline): plain HTTP gets 503 with `Retry-After`, and the hub's `call_tool` a retryable JSON-RPC error `-32001`, while the app keeps starting.

## Least-privilege Docker access

`docker-compose.hardened.yml` puts a [`docker-socket-proxy`](https://github.com/Tecnativa/docker-socket-proxy) on an internal network shared only with the gateway, and drops the socket mount from the gateway:

```bash
docker compose -p amoeba -f docker-compose.quickstart.yml -f docker-compose.hardened.yml up -d
```

Containers, images, networks, start and stop are allowed; exec, secrets, swarm, system, volumes and the rest are refused with 403. Set `AMOEBA_SOCKET_PROXY_BUILD=1` for source builds and `AMOEBA_SOCKET_PROXY_VOLUMES=1` for compose apps. [SECURITY.md](https://github.com/dickyj-grc/Amoeba/blob/main/SECURITY.md#least-privilege-docker-access) lists which feature needs which API section, and the limit that remains. It also works with `docker-compose.public.yml`.

The proxy has a fixed address in `10.214.213.0/29`. If that range is in use on your network, or Docker says the pool overlaps, set `AMOEBA_SOCKET_PROXY_PREFIX` in `.env` to the first three numbers of a free one, such as `10.99.7`.

**Upgrading an older hardened install** (its file says `tcp://socket-proxy:2375`). Run these in the folder with your Compose files:

1. Fetch the new files. If you changed yours, keep a copy and make the same changes in the new ones. If you start Amoeba with `docker-compose.public.yml`, fetch that one instead of `docker-compose.quickstart.yml`, and name it in the commands below. With the old file, `AMOEBA_APP_NETWORKS` in `.env` has no effect.

   ```bash
   curl -fsSLO https://raw.githubusercontent.com/dickyj-grc/Amoeba/main/docker-compose.quickstart.yml
   curl -fsSLO https://raw.githubusercontent.com/dickyj-grc/Amoeba/main/docker-compose.hardened.yml
   ```

2. Pull the new image, with the same `-f` files you start Amoeba with. Without this, Docker keeps running the version it already has. If `.env` pins `AMOEBA_VERSION` to an exact release, change it first.

   ```bash
   docker compose -p amoeba -f docker-compose.quickstart.yml -f docker-compose.hardened.yml pull
   ```

3. Start it, with the same `AMOEBA_SOCKET_PROXY_*` settings as before. The gateway and the proxy are recreated; apps and data stay.

   ```bash
   docker compose -p amoeba -f docker-compose.quickstart.yml -f docker-compose.hardened.yml up -d
   ```

4. Check that the gateway is the new version. It must be later than 0.2.3:

   ```bash
   docker exec amoeba amoeba --version
   ```

5. Read the warnings in the gateway's log:

   ```bash
   docker logs amoeba 2>&1 | grep -E '"level":"(WARN|ERROR)"'
   ```

   - `Amoeba's own containers use`: uninstall that app and install it under another name.
   - `AMOEBA_APP_NETWORKS`: that app is on a network, such as its database's, that is not registered. Register it before you install the app again; see [Networks an app may join](manifest.md#networks-an-app-may-join).

6. The old network is no longer used:

   ```bash
   docker network rm amoeba_docker-api
   ```

If you set `NO_PROXY` for `socket-proxy`, add the address. With the new version but the old file, the gateway warns at each start. If an installed app uses the name `socket-proxy`, it stays away from Docker, so no app starts and `/readyz` fails; the log says which app.

## Run Locally

Want to contribute? [CONTRIBUTING.md](https://github.com/dickyj-grc/Amoeba/blob/main/CONTRIBUTING.md) covers the dev loop, the tests to run and the PR style. Adding an app to the App library is a good first one: see [docs/library-apps.md](library-apps.md). Questions go to [Discussions](https://github.com/dickyj-grc/Amoeba/discussions).

To try Amoeba, use the [quick start](https://github.com/dickyj-grc/Amoeba#quick-start). To work on Amoeba itself, run it from a checkout with live code changes:

```bash
git clone https://github.com/dickyj-grc/Amoeba.git && cd Amoeba
scripts/dev.sh
```

```text
  API:      http://localhost:8064
  Console:  http://localhost:3064
  User:     admin
  Password: <printed on first run>
```

On first run it creates `.env` with a random JWT secret, an empty service catalog, and an `admin` user. It prints that user's password, which is also saved in the mode's state directory as `.dev-admin-password`. The console stays in the foreground; Ctrl-C stops it, and the API keeps running.

The script picks a mode for your machine:

| Mode | When | How apps run | State |
|---|---|---|---|
| **native** | macOS with Apple's [`container`](https://github.com/apple/container) CLI and a Rust toolchain | Amoeba runs as a native binary; each app is an Apple `container` micro-VM. No Docker Desktop VM, no x86 emulation. | `.dev/native/` |
| **docker** | everywhere else | The orchestrator runs in Docker Compose and starts apps as Docker containers. | `config/` |

Compose-based apps (such as the Obscura and streaming-echo examples) need Docker, so use `--docker` for those even on a Mac.

| Command | Does |
|---|---|
| `scripts/dev.sh --down` | Stop the API and the app containers it started |
| `scripts/dev.sh --no-console` | Start only the API |
| `scripts/dev.sh --reset-admin` | Give `admin` a new random password |
| `scripts/dev.sh --docker` / `--native` | Override the mode |
| `scripts/dev.sh --build` | Docker mode: build the image from your checkout instead of pulling `ghcr.io/dickyj-grc/amoeba:latest` (images are published for amd64 and arm64, so pulling is native on Apple Silicon too) |

Logs are in `.dev/native/amoeba.log` (native) or `docker logs -f amoeba-orchestrator` (docker). To try it, sign in to the console and deploy an image, or install an app package with the admin API ([7.2](app-packages.md#install-and-uninstall-via-curl)) using a token from `POST /auth/login`. Those examples use the server's default port 8080; under `scripts/dev.sh` use `localhost:8064`.

For a production setup with Caddy and TLS, see [5. Deployment](#deployment-docker-compose).

## Deployment (Docker Compose)

The shortest path to production is [built-in HTTPS](#on-a-public-domain-with-https) (`docker-compose.public.yml`): no proxy in front, a certificate from Let's Encrypt, one command. This section covers the alternative with Caddy in front: a `docker-compose.yml` that puts Caddy and the orchestrator on a shared Docker bridge network. Caddy handles automatic HTTPS and domain routing; the orchestrator stays on plain HTTP behind it and manages backend container lifecycles over the host's Docker socket. Choose this if you already run Caddy, want its features (request size limits, extra sites, custom headers), or prefer TLS outside the gateway.

Here `AMOEBA_DOMAIN` is read by Caddy only: the Caddyfile uses it as the site name (`{$AMOEBA_DOMAIN:localhost}`), and the orchestrator never sees it, so it does not open port 443 or get certificates itself. Leave it unset to try the stack on `https://localhost` with Caddy's local certificate, or replace the first line of the Caddyfile with your domain written out, as in earlier versions; both keep working. Amoeba's OAuth server is not turned on automatically behind Caddy: set `[oauth] enabled = true` and `public_url = "https://your.domain"` in `config/config.toml` (see `config/config.example.toml`).

Every Compose file pulls `ghcr.io/dickyj-grc/amoeba:${AMOEBA_VERSION:-0.2}`: the 0.2 release line, so `docker compose pull && docker compose up -d` picks up fixes without jumping to a release that may change behaviour. Set `AMOEBA_VERSION` to pin an exact release.

### Health, upgrades and backups

- **Health checks.** `GET /healthz` answers while the process runs; `GET /readyz` answers 200 only when the catalog loads, JWKS keys are cached (JWKS mode) and Docker answers, else 503 with each check in the body. Both need no token. The Compose files' health checks use `/healthz`, and Caddy waits for the orchestrator to be healthy.
- **Upgrades without dropping requests.** On `docker compose up -d` with a new image, the old gateway stops accepting, lets open requests finish for up to `AMOEBA_DRAIN_SECONDS` (25 s, inside Compose's 30 s `stop_grace_period`), then exits. Your apps keep running, so nothing cold-boots after the upgrade.
- **Safe upgrades with rollback.** `amoeba-admin upgrade` runs the new version's `amoeba --check-config` against your current config and state first and refuses, changing nothing, if it fails. Then it takes an encrypted backup, switches, and waits up to `--timeout` (120 s) for `/readyz` to pass three times in a row. If it does not, it puts the previous image or binary and the backed-up state back, restarts, and tells you what happened (exit 1).

  ```bash
  # Docker Compose install from scripts/install.sh (/opt/amoeba), on the host:
  sudo amoeba-admin upgrade 0.2.1 --passphrase-file /root/amoeba-backup-passphrase

  # Binaries under your own service manager (Amoeba ships no unit file):
  AMOEBA_INSTALL_DIR=/tmp/amoeba-new AMOEBA_VERSION=0.2.1 sh install-binaries.sh
  sudo amoeba-admin upgrade --binary /tmp/amoeba-new/amoeba --passphrase-file /root/amoeba-backup-passphrase \
    --restart-cmd 'systemctl restart amoeba' --stop-cmd 'systemctl stop amoeba' \
    --env-file /etc/amoeba/env
  ```

  The Compose form needs `amoeba-admin` on the host (`install-binaries.sh`) and the compose file saved in `/opt/amoeba` (`--compose-dir`), not piped from `curl`. Backups land in `/opt/amoeba/backups` or `/var/backups/amoeba` (`--backup-dir`). The target version must have `--check-config` (this release on); an older target times out at the check and nothing changes.
- **Backups.** `amoeba-admin backup` writes the whole state directory (users, catalog, approved tools, OAuth clients, secrets, certificates) as one age-encrypted file; it never writes an unencrypted one.

  ```bash
  # Back up from the host (the passphrase stays out of the command line):
  docker exec -e AMOEBA_BACKUP_PASSPHRASE amoeba amoeba-admin backup - > amoeba-backup.age

  # Restore on a fresh VM, before the first start:
  docker volume create amoeba_amoeba-data
  docker run --rm -i -e AMOEBA_BACKUP_PASSPHRASE -v amoeba_amoeba-data:/etc/amoeba \
    ghcr.io/dickyj-grc/amoeba:0.2 amoeba-admin restore -
  ```

  `--recipient age1…` encrypts to an age public key instead (restore with `--identity key.txt`).
- **Encryption of saved keys.** The Compose files encrypt your apps' keys on disk. The encryption key is made on the first start, in the `amoeba-key` volume, apart from everything else, so a stolen backup or copy of the state has no usable key in it. Save a recovery copy somewhere else, such as your password manager:

  ```bash
  docker exec amoeba amoeba-admin encryption-key
  ```

  A restored backup needs that copy. Put it back before the gateway starts:

  ```bash
  docker run --rm -i -e AMOEBA_ENCRYPTION_KEY_FILE=/etc/amoeba-key/key -v amoeba_amoeba-key:/etc/amoeba-key \
    ghcr.io/dickyj-grc/amoeba:0.2 amoeba-admin encryption-key --set - < recovery-copy.txt
  ```

  **Upgrading from 0.2.4 or earlier:** the new image alone changes nothing, and the log says that saved keys are not encrypted. To turn it on, back up, fetch the new Compose file and start with it; the keys you have are encrypted at that start. An older version cannot read them any more, so going back means restoring that backup. Outside Docker, set `AMOEBA_ENCRYPTION_KEY_FILE` to a file outside the state directory.

  This does not protect against someone with root on the server, who can read both places, or someone signed in as an admin.
- **After a break-in.** Disconnect the server from the internet if the intruder may have root on it. Then lock Amoeba down, in the console (**Keys**, then **Break-in? Lock down**) or on the server:

  ```bash
  docker exec amoeba amoeba-admin lockdown --reason "stolen laptop"
  ```

  Every app stops, and every sign-in, token and AI app connection ends. Sign in again, revoke each key at its vendor and save the new one on the **Keys** page, then open Amoeba with `docker exec amoeba amoeba-admin unlock`. If the server itself was taken over, rebuild it instead of cleaning it.

  To hear about a break-in early, set `AMOEBA_ALERT_WEBHOOK_URL` in your own Compose file. Amoeba posts there when someone uses the decoy key, `/etc/amoeba/admin-token`. That file looks like an admin's token and opens nothing, so never use it yourself.
- **Doctor.** `docker exec amoeba amoeba-admin doctor` checks the config, signing secret, file permissions, whether saved keys are encrypted and open, Docker access (it warns when the raw Docker socket is mounted), Docker version and the certificate cache, and exits 1 on a failure.

### Project Layout

Everything lives in the repo, using paths relative to it — clone it anywhere and `docker compose up` works, no fixed install path required:

```text
Amoeba/
├── docker-compose.yml
├── Dockerfile
├── Caddyfile
├── .env.example
└── config/
    ├── config.example.toml
    ├── services.example.json
    ├── services.docker.example.json
    └── users.example.json
```

### Quickstart

```bash
# 1. Clone the repo
git clone https://github.com/dickyj-grc/Amoeba.git && cd Amoeba

# 2. Set your own JWT signing secret
cp .env.example .env
sed -i.bak "s/^AMOEBA_LOCAL_JWT_SECRET=$/&$(openssl rand -hex 32)/" .env && rm .env.bak

# 3. Provide a service catalog (container-name based, see 5.3 below)
cp config/services.docker.example.json config/services.json

# 4. Set Caddy's site name in .env (AMOEBA_DOMAIN=mcp.example.com, with its DNS
#    record pointing here), or leave it out to try https://localhost; then start
docker compose up -d
```

This pulls the orchestrator image, then starts both `amoeba-caddy` and `amoeba-orchestrator` on the shared `amoeba-net` bridge network. `docker-compose.yml` mounts `./config` to `/etc/amoeba` inside the orchestrator container and refuses to start if `AMOEBA_LOCAL_JWT_SECRET` isn't set, rather than silently falling back to an insecure default.

### Routing to Workers on the Same Network

Any worker container joined to `amoeba-net` is reachable by its container/service name via Docker's built-in DNS — no static IPs needed. Point `services.json` at those names instead of IP addresses:

```json
{
  "version": 1,
  "machines": { "local": { "type": "vm", "drivers": ["docker"], "resources": {} } },
  "services": {
    "gemma4": {
      "placement": { "type": "vm", "ip": "amoeba-gemma4-worker", "port": 11434, "cooldown_seconds": 180 },
      "container": { "image": "ollama/ollama:latest" },
      "permissions": { "read": ["admin", "analyst"] }
    }
  }
}
```

Add each worker as its own service in `docker-compose.yml`, give it a `container_name` matching what you put in `services.json`, and attach it to `amoeba-net`:

```yaml
services:
  gemma4:
    image: ollama/ollama:latest
    container_name: amoeba-gemma4-worker
    restart: unless-stopped
    networks:
      - amoeba-net
```

### Hot Reload

Editing `./config/services.json` on the host is picked up immediately by the orchestrator's `notify`-based file watcher inside the container — no restart of the orchestrator or Caddy required.

### Why This Is Easy to Operate

1. **Zero system dependencies** — only Docker and Docker Compose are required; no Rust toolchain, Caddy, or system libraries need to be installed on the host.
2. **Automatic TLS** — Caddy fetches and renews Let's Encrypt/ZeroSSL certificates on port 443 once `Caddyfile` points at a real domain with DNS pointing at the host.
3. **Small image** — the multi-stage `Dockerfile` produces a ~30MB Alpine-based runtime image with just the two release binaries (`amoeba`, `amoeba-admin`) and CA certificates.

### Running Across Multiple Machines

If your services are spread across more than one machine — say, a local box for a GPU model and a cloud VM for a lighter CPU-only service — run **one Amoeba instance per machine**, not one central instance trying to reach into the others.

Each instance gets its **own** `services.json`, listing only the services physically on that box, with a `machines` entry for itself:

```json
// on the local machine
{
  "version": 1,
  "machines": {
    "local-machine": { "type": "vm", "drivers": ["docker"], "resources": { "memory": "32Gi", "gpu_vram": "8Gi" } }
  },
  "services": {
    "gemma4": {
      "placement": { "type": "vm", "ip": "localhost", "port": 11434, "cooldown_seconds": 180 },
      "container": {
        "image": "ollama/ollama:latest",
        "resources": { "limits": { "memory": "16Gi", "gpu_vram": "8Gi" } }
      },
      "permissions": { "read": ["admin", "analyst"] }
    }
  }
}
```

See `config/services.local.example.json` and `config/services.cloud.example.json` for a full matching pair.

Why per-machine rather than one shared file:

- **`ip` only ever needs to be local** — `localhost`, a loopback address, or a Docker container name on that machine's own network. Nothing in a service's config ever needs to name another machine, since each instance never reaches outside its own host.
- **Container lifecycle stays local** — each instance only ever needs to talk to its *own* Docker socket (the same `/var/run/docker.sock` mount `docker-compose.yml` already sets up) to eventually start/stop its own containers. There's no remote Docker API, no per-machine control agent, no SSH to build or secure.
- **`machine`/`machines` naming stays unambiguous** — a service's `machine` field always refers to *this* instance's own machine, not a name that has to stay in sync across a shared file describing every box in the fleet.

**Routing — independent entry points, no shared edge layer.** Each instance is reachable at its own address; they don't talk to each other. A cloud VM's instance can sit behind its own public Caddy exactly as in 5.2–5.3. A local machine's instance typically has no public IP (home networks sit behind NAT), so it's reachable only over a private tunnel (Tailscale, WireGuard, Cloudflare Tunnel) between the two — never exposed directly to the internet. Whoever calls a service just needs to know which endpoint to hit for it; that knowledge lives with the caller, not inside Amoeba.

One thing this implies for auth: `AMOEBA_LOCAL_JWT_SECRET` and `users.json` are also per-instance. If you want the same caller/token to work against both machines, either configure the same JWT secret on both instances, or point both at the same `mode = "jwks"` identity provider (section 3) instead of two independent `local_jwt` stores.
