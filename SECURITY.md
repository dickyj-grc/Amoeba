# Security Policy

Amoeba sits between AI agents and a company's internal systems, so we treat security reports as the most important issues we get.

## Supported versions

Amoeba is pre-1.0. Security fixes go into the latest release only. Please upgrade to it before you report a problem.

| Version | Supported |
| ------- | --------- |
| 0.2.x (latest release) | :white_check_mark: |
| Anything older | :x: |

Once 1.0 ships, the latest minor release and the one before it will both get fixes.

## Reporting a vulnerability

**Don't open a public issue.** Report it privately through GitHub instead:

1. Go to the repository's **Security** tab, then **Report a vulnerability**:
   <https://github.com/dickyj-grc/Amoeba/security/advisories/new>
2. Include the Amoeba version (or commit), how you run it (Docker, compose or native; `local_jwt` or `jwks` mode), steps to reproduce, and the impact you expect.

What to expect from us:

- **Acknowledgement within 3 business days.**
- **An initial assessment within 7 days:** whether we can reproduce it, how severe we think it is, and the plan.
- **A fix or a mitigation** for critical and high-severity issues as soon as we can, usually within 30 days. We'll keep you updated at least every two weeks until then.
- **Coordinated disclosure:** we publish a GitHub Security Advisory (with a CVE when it applies) once a fixed release is out, and credit you unless you'd rather stay anonymous.

If we decide something is not a vulnerability, we'll tell you why. You're welcome to disagree and send more detail.

## Scope

In scope:

- The gateway (`amoeba`): authentication, the role and per-tool permission checks, OAuth endpoints, token issuing and revocation, credential injection, the signed identity header, rate limits, and the SSRF URL guard.
- App isolation: the sandbox, per-app networks, gateway-only access.
- The admin API and web console, source builds and app installs.
- `amoeba-mcp`, `amoeba-admin`, and the database service (`amoeba-db`).
- The official container images and compose files in this repository.

Out of scope:

- Vulnerabilities in apps you deploy behind Amoeba, unless Amoeba makes them exploitable.
- Attacks that need an admin token or shell access on the host. An admin can deploy anything by design.
- Denial of service from sheer request volume beyond the documented rate limits.
- Findings from automated scanners that come with no proof of impact.

## How Amoeba is hardened

This is a summary. `lat.md/` has the design notes and the tests that cover each point.
`lat.md/security-classes.md` lists the attack classes seen against MCP gateways (SSRF, tool poisoning, prompt-injection exfiltration, token passthrough, identity replay, DNS rebinding, OverReach, credentials that outlive the person, host takeover through an installed stack), what stops each in Amoeba and what is left open, with one test per class in `tests/security_classes.rs`.

- **Fails closed.** A missing signing secret, a missing upstream credential, or a service without permissions means refusal, never a default.
- **Short-lived, scoped tokens.** Console tokens last an hour by default and can be revoked by `jti`; the list survives restarts. OAuth access tokens work on one service only, use PKCE `S256`, and come with rotating refresh tokens. Reusing a refresh token revokes the whole connection.
- **Backend credentials stay at the gateway.** They're injected per request and never reach callers or AI-built code.
- **Saved keys are encrypted on disk** with a key kept in another volume, so a stolen backup or state volume holds no usable key. Root on the host can still read both.
- **Apps can't impersonate callers.** Each app has its own network, and the gateway signs the caller's identity (`x-amoeba-identity`, EdDSA) for apps to verify.
- **AI-built apps are sandboxed** by default: read-only root, no capabilities, non-root, no outbound network, and process and memory limits.
- **Compose apps stay in their own containers.** An install is refused when the compose file asks for the host (privileged, host paths, the Docker socket, host namespaces, devices), another app's volumes or networks, or files and variables of the gateway. Unlike single-image apps they do not get the sandbox's read-only root or non-root user.
- **Pinned MCP tools.** A tool that changes after an admin approved it is blocked.
- **One SSRF guard** (`src/net/url_guard.rs`) for every URL someone else chooses, such as OAuth client metadata and Git build sources. It allows only HTTPS to public addresses, pins the connection to the address it checked, and follows no redirects.
- **Apps join only networks an admin registered** in `AMOEBA_APP_NETWORKS` (`sandbox.networks`, for a database in Docker). Amoeba's own networks and other apps' are refused even when listed, and an installed app on one is stopped. An installed app on another unregistered network keeps running with a warning in the log: look for `AMOEBA_APP_NETWORKS` there after an upgrade.
- **Apps cannot take the names of Amoeba's own containers**, as an app, a compose service, `container_name`, `hostname` or network alias, and the gateway never stops or removes a container that is not the app's, its own least of all.
- **Rate limits** on failed sign-ins (per account and per address) and on requests per caller per service.

## Least-privilege Docker access

Amoeba starts and stops your apps as sibling containers, so the gateway needs the Docker API. The quick start mounts the Docker socket, which is root on the host for anyone who takes over the gateway. `docker-compose.hardened.yml` puts [`tecnativa/docker-socket-proxy`](https://github.com/Tecnativa/docker-socket-proxy) in between: the gateway gets `DOCKER_HOST=tcp://10.214.213.2:2375` and no socket, the proxy mounts the socket read-only at that fixed address, and the two share an `internal` network that nothing else is on. If `10.214.213.0/29` is in use on your network, set `AMOEBA_SOCKET_PROXY_PREFIX`, for example `10.99.7`.

```bash
docker compose -p amoeba -f docker-compose.quickstart.yml -f docker-compose.hardened.yml up -d
```

**Upgrading from a file with `tcp://socket-proxy:2375`:** fetch the new `docker-compose.hardened.yml` and run the command above again; [docs/install.md](docs/install.md#least-privilege-docker-access) has the steps. By name, an app whose container also answers to `socket-proxy` could receive the gateway's Docker calls. With the old file the gateway warns at each start, and when an installed app uses the name it makes no Docker calls at all and says so in the log.

What the proxy allows, and why:

| API section | Needed for |
| ----------- | ---------- |
| `CONTAINERS` | Creating, inspecting, starting and removing app containers: scale-to-zero, installs, settings changes, uninstall. |
| `ALLOW_START`, `ALLOW_STOP` | Waking an app on its first request and stopping it when idle. |
| `IMAGES` | Pulling an app's image, and reading its user and ports for the sandbox and the "not ready" message. |
| `NETWORKS` | Each sandboxed app's own network, joining the gateway to it, the shared egress network, and removing them on uninstall. |
| `POST` | Every write above. Without it the API is read-only. |
| `BUILD` | Source builds only. Off unless you set `AMOEBA_SOCKET_PROXY_BUILD=1`. The image's `docker` CLI has no BuildKit plugin, so `docker build` uses the classic `/build` endpoint and needs nothing else. |
| `VOLUMES` | Compose apps only. Off unless you set `AMOEBA_SOCKET_PROXY_VOLUMES=1`. `docker compose` lists the project's volumes on every `stop`, `start` and `down`, so without it a compose app starts once but cannot be scaled to zero or uninstalled. |

Off: `EXEC`, `SECRETS`, `AUTH`, `SWARM`, `SYSTEM`, `INFO`, `ALLOW_RESTARTS`, and everything else the proxy knows. The gateway never runs a command inside a container, never restarts one (it stops and starts), and never reads registry credentials through the API. `docker compose` asks for `INFO` but carries on without it.

The honest limit: with `POST` and `CONTAINERS` on, a compromised gateway can still create a container, including a privileged one that mounts the host's disk. The proxy filters by API path, not by what a request asks for. It closes `exec` into your other containers, secrets, swarm and system-wide calls, and it keeps the socket itself off the gateway's filesystem, but it is a smaller door, not a locked one. Amoeba's own code refuses unsafe settings (`src/lifecycle/sandbox.rs` drops all capabilities and runs apps as non-root by default). A later step is a proxy that also checks labels, so the gateway can create and touch only containers labelled `amoeba.managed=true` (app containers carry `amoeba.spec` today, not that label yet).

## Deployment checklist

- Put Amoeba behind TLS. Set `oauth.public_url` to the HTTPS address users reach.
- Supply `auth.jwt_secret` as `env:VAR_NAME`, at least 32 random bytes, so it never sits in a file.
- Change the first-run `admin` password right away.
- Keep `/etc/amoeba` (users, revocation list, grants, secrets) readable only by the Amoeba user.
- Leave `oauth.allow_any_client` and `oauth.dynamic_client_registration` off unless you need them.
- List an internal Git server in `AMOEBA_PRIVATE_HOSTS_ALLOWED` only if builds must reach it.
