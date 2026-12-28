---
title: Why Amoeba
description: What Amoeba does, who it is for, how it compares, and what it protects.
---

# Why Amoeba

## Highlights

### Claude deploys the app it just wrote

<!-- GIF: Claude writes a small app, calls deploy_service, reads the build log, fixes an error, and opens the deployed URL. Save as images/claude-deploys.gif and replace this comment with:
<img src="https://raw.githubusercontent.com/dickyj-grc/Amoeba/main/images/claude-deploys.gif" alt="Claude deploying an app to Amoeba with amoeba-mcp" width="720" /> -->

Connect [amoeba-mcp](mcp-server.md) to Claude, ChatGPT or Gemini, and the assistant that wrote an app deploys it itself:

1. It calls `deploy_service` with a Dockerfile, a source tarball or an image.
2. amoeba-mcp builds the image on the Amoeba host, and Amoeba starts it at `/v1/<app>/` behind a login. With a cooldown set, it sleeps when idle.
3. If the build or start fails, the assistant reads `get_build_logs` or `get_runtime_logs`, fixes the code and deploys again.

No DNS record, TLS certificate, reverse-proxy rule or port to pick. Who may call the app is a role list you can change in the console.

### Agents query your database and see only what their role allows

The [database service](database.md#database-service) lets agents use PostgreSQL without the password and without writing SQL. Callers run only approved queries and tables, and each column is shown, masked or hidden per role, in the SQL itself:

| Caller's role | `GET /v1/finance-db/tables/customers/1` returns |
|---|---|
| `cs_agent` | `id`, `name`, `nik: "************8901"` |
| `compliance` | every column, `nik` in full, `balance` |
| a role not granted the table | `403`, and no row is read |

Every approved query and table is also an MCP tool, and an agent is shown only the tools its roles may use.

### Change an app's scripts and queries without a rebuild

An app can declare **app files**: folders Amoeba keeps and mounts read-only into the container, such as browser replay scripts, SQL definitions or prompts.

```yaml
files:
  - mount: /scripts
    description: Lightpanda replay scripts
    seed: scripts          # starting files from the package
```

An admin, or the deployer who installed the app, replaces one with `PUT /admin/apps/<app>/files/scripts/compare.js` and the app sees it at once. A **Deploy** token reaches only the files of apps its user deployed, so an agent using `amoeba-mcp` can fix its own app's scripts in place but not anyone else's; there is no approval step, so the write goes live immediately. The app itself can't change them, and every change is recorded with who made it and the file's hash before and after (`GET /admin/apps/<app>/file-history`). The example `finance-db` keeps its approved queries this way. See [`files`](manifest.md#files) in the manifest reference; with Amoeba's state in a Docker volume (the quick start), this needs Docker 26 or newer.

## How Amoeba compares

These projects overlap with parts of Amoeba, and each is the better choice for some jobs. Compared from each project's own documentation in November 2026; if something here is wrong or out of date, please [open an issue](https://github.com/dickyj-grc/Amoeba/issues).

| | **Amoeba** | [Docker MCP Gateway](https://github.com/docker/mcp-gateway) | [Obot](https://github.com/obot-platform/obot) | [agentgateway](https://agentgateway.dev) | [Sablier](https://github.com/sablierapp/sablier) |
|---|---|---|---|---|---|
| **What it is** | Gateway that runs your apps and MCP servers | Docker CLI plugin that runs catalog MCP servers | MCP platform: catalog, hosting, chat | Proxy for MCP, A2A and LLM traffic | Scale-to-zero add-on for reverse proxies |
| **Language, license** | Rust, MIT | Go, MIT | Go, MIT | Rust, Apache-2.0 | Go, AGPL-3.0 |
| **Runs the workloads** | Yes, Docker or Apple containers | Yes, MCP servers as containers | Yes, MCP servers on Docker or Kubernetes | No, proxies servers that already run | Starts and stops containers you define |
| **Deploys any HTTP app, from an image, Git or Dockerfile** | Yes | No, MCP servers only | No, MCP servers only | No | No |
| **Stops idle workloads** | Yes, per-service cooldown | Starts servers on demand | Not documented for hosted servers | No | Yes, its main job |
| **Who may call what** | Roles per operation, per organization, on every request | OAuth to the services it calls; per-user access, policy and audit are in Docker's paid Enterprise Gateway | Per user and group, per server and tool | JWT and fine-grained RBAC | None; leave it to the proxy |
| **Keeps backend credentials from callers** | Yes, injected at the gateway | Secrets mounted into the server container | Yes, managed credentials and OAuth | Yes, backend auth policies | No |
| **Database access with per-role column masking** | Yes | No | No | No | No |
| **AI deploys apps itself** | Yes, `amoeba-mcp` | Adds catalog servers on request | No | No | No |
| **Production setup** | One binary or container | Docker Desktop or Docker Engine | Kubernetes recommended | One binary, or Kubernetes | Next to Traefik, Caddy, Nginx and others |

**When to pick something else:**

- **Docker MCP Gateway**, if you want catalog MCP servers on your own machine through Docker Desktop, with signed images and secret scanning.
- **Obot**, for an organization-wide MCP catalog with SSO groups, a chat client and Kubernetes hosting.
- **agentgateway**, for a high-throughput proxy in front of agents and LLM providers that already run elsewhere, especially on Kubernetes.
- **Sablier**, if you only want idle containers to sleep behind the reverse proxy you already use.

Amoeba is younger than these and has known limits: one machine per instance, PostgreSQL only for the database service, and plain HTTP from the gateway to the app (see [Status](status.md#status)).

## What Amoeba Does

Amoeba does two jobs, and both go through the same gateway.

### Job 1: Expose internal systems to agents, without exposing their secrets

AI agents are quick to create and hard to let near real systems. Each one needs an answer to "who may call this, with which key, and what does it cost to keep running?" before a security team will approve it.

Amoeba sits in front of every service at `/v1/<service>/...` and answers three questions on each request:

| Question | How Amoeba answers it |
|---|---|
| **Who is calling, and may they?** | Verifies the caller's JWT (issued locally, or by your identity provider through JWKS), names the operation from the HTTP method and path, and checks the caller's roles for that operation, per organization if needed. A denied request never wakes the service. |
| **With what credential?** | Strips the caller's token and attaches the backend's own key. Callers hold only a personal token that can be revoked; they never see the backend credential. |
| **Is the service awake?** | Cold-boots the container on the first request, keeps it up while connections (including long streams) are live, and stops it after a cooldown. |

Every request is logged with the caller, organization, service, operation, status, and latency.

```
agent ──(personal JWT)──►  Amoeba  ──(backend's own key)──►  service
                             │
                             ├─ verify token, resolve operation, check roles
                             ├─ start the container if it is asleep
                             └─ log who called what
```

For databases, the [database service](database.md#database-service) goes one step further: agents run only approved queries and table operations, and see only the columns their roles allow.

### Job 2: Deploy apps that AI built, straight away

Ask Claude, ChatGPT, or Gemini to build a small app, and it can be running on Amoeba a few minutes later, as a Docker container, behind a login, at its own path.

- **From the AI itself:** with [amoeba-mcp](mcp-server.md) connected, the assistant that wrote the app deploys it with one tool call (`deploy_service`), from a Dockerfile, a source tarball, or an image. It can then read the build and runtime logs and fix what broke.
- **From the web console:** pick a ready-made app from the **App library** (its image, start command, port and API come set up, with no build), or paste a Dockerfile, point at a Git repo, or enter an image. Amoeba builds the image on its own host when needed and deploys it.
- **Any MCP server by name:** type an [MCP Registry](https://registry.modelcontextprotocol.io) name (`io.github.owner/server`), an npm package or `pypi:<package>`. Amoeba pins the exact version, runs the stdio server in the sandbox behind an HTTP bridge, sleeps it when idle, and asks only for the secrets it declares ([generated manifests](manifest.md#manifests-generated-from-a-name)).
- **No platform work per app:** no DNS record, TLS certificate, reverse-proxy rule, or port to pick. The app is reachable at `/v1/<app>/`, sleeps when idle, and gets its secrets from Amoeba instead of from its code.

### Why they belong together

An AI-built app is usually built to do something with your systems: read a report, update a ticket, query a database. On Amoeba it sits behind the same access control as everything else, and it calls your internal systems through the gateway, so the app never needs their passwords either. Only people and agents with the right roles can use it.

## Who It Is For

- **Teams running MCP tool servers** that need per-tool access control and do not want every server running all day.
- **Teams letting Claude, ChatGPT, or Gemini build small apps** who need somewhere safe to run them the same day (job 2).
- **Security and data teams** asked to give agents access to internal systems and databases without handing out credentials (job 1).
- **Anyone putting an open-source tool behind a login** when the tool ships with no authentication of its own.
- **Home labs and small VMs** that want many services on one machine without paying for idle containers.

---

## Why Amoeba?

### Access Control for Agents and Services
Amoeba enforces JWT-based access control in front of any HTTP service without modifying the service.

- Every service gets role-based permissions. Operations default to `read`, `add`, `update`, and `delete` by HTTP method, and path rules let you name finer ones such as `loans.create` (see [section 4](architecture.md#operation-mapping--role-security)).
- Permissions can differ per organization, so one service can serve several tenants with separate role maps.
- Local HMAC mode bootstraps users from a simple JSON file. JWKS mode plugs into a corporate identity provider, so agents and people use the logins you already manage.
- The verified user, organization, and roles are forwarded to the service as `x-amoeba-user`, `x-amoeba-org`, and `x-amoeba-roles`. Copies sent by the client are stripped.

### Backend Credentials Stay at the Gateway
Amoeba keeps sensitive material out of callers' hands, compose files, and config.

- `upstream_auth` replaces the caller's JWT with a backend-specific static token or custom header before forwarding.
- `env_from_secret` injects secrets from a protected directory at container-start time. `header_from_secret` keeps a secret on the gateway and sends it to the service per request.
- A configured credential that cannot be produced fails closed with `503`, so a request is never forwarded with an empty key.
- App packages can carry secrets encrypted with [age](app-packages.md#encrypted-secrets-with-age).

### Cut Energy and Infrastructure Costs
Amoeba's scale-to-zero lifecycle means workloads are only running when they are actually being used.

- **Local machines**: a home lab or workstation no longer has to keep every container — GPU models, scrapers, databases, dashboards — idling 24/7. Services cold-boot on demand and stop after a configurable cooldown, directly reducing power draw and fan noise.
- **Cloud VMs**: because containers are started only when requested, a single VM can host far more services than it could if everything were always-on. You pay for compute only when it is being used, and you can pack more workloads onto smaller instances.
- Scale-to-zero is optional per service. An always-on, stateful app can sit behind Amoeba for access control and credential injection alone.

### Protect Machine Resources With Declared Capacity Budgets
Instead of guessing whether a machine can handle another workload, Amoeba enforces declared CPU, memory, and GPU-VRAM budgets before admitting a request that would cold-start a service.

- Services declare their footprint in `services.json`.
- Amoeba sums currently-occupying siblings and rejects the request with `503` if the new workload would exceed the budget.
- This lets you safely pack more services onto the same box without accidentally starving the GPU or RAM.

### Built-In Usage Metering and Auditability
Every proxied request emits a telemetry log containing the caller, organization, service, operation, status code, and latency.

- No extra observability tooling is required to answer "who called what and when."
- A backend that only knows one shared service account still gets a per-person and per-agent trail at the gateway.
- The same logs form the basis for chargeback, debugging, and security auditing.

### Deploy New Apps Without Subdomain or SSL Plumbing
Adding a containerized app usually means DNS records, reverse-proxy rules, TLS certificates, and port management. Amoeba removes that toil:

- New services are reached via `/v1/<service_name>/<subpath>`; no custom subdomain is required.
- The edge proxy (Caddy, Traefik, etc.) handles SSL termination once for the whole gateway.
- Adding or removing an app is a single entry in `services.json`; Amoeba hot-reloads it without a restart.
- The web console and the MCP server can build an image from a Git repo or a Dockerfile and deploy it in one step.

### Safe Defaults for AI-Built Apps
An app an AI just wrote runs confined, so a security team can approve one-shot deploys.

- **The gateway is the only way in.** Each app has a network shared only with the gateway, and requests carry a signed caller identity (`x-amoeba-identity`) apps can verify, so one app cannot reach another directly or pose as a different caller.
- **A sandbox by default:** read-only root filesystem, no Linux capabilities, no root user, no outbound network, and limits on processes and memory. Each relaxes per app in its manifest ([`sandbox`](manifest.md#sandbox)).
- **MCP tools under control:** permissions per tool ("analysts may search invoices, only admins delete them"), and a tool whose description changes after approval is blocked until an admin approves it again.
- **Rate limits** on failed sign-ins and on each caller's requests to each service.

### Minimal, Self-Hosted, and Portable
Amoeba is designed for environments where you want control without operational overhead, including ones where data may not leave your own servers.

- The release image is a small static binary; no Kubernetes or managed control plane is required.
- Works with Docker on Linux/Windows and Apple's native `container` CLI on macOS/Apple Silicon.
- Each machine runs its own instance with its own config, so scaling out is as simple as adding another box.
