---
title: Architecture, routing and operations
description: How requests flow through Amoeba, the services.json schema, workload types, capacity gating, subpath mapping, and operation rules for role security.
---

# Architecture, routing and operations

## System Architecture Overview

The system follows a two-tier architecture: **Edge Reverse Proxy Layer** (public-facing) and **Compute Orchestrator Layer** (internal control plane).

```
                                  [ PUBLIC INTERNET ]
                                           │
                                           │ Port 80 / 443
                                           ▼
                       ┌───────────────────────────────────────┐
                       │   EDGE PROXY (Caddy / Traefik / etc)  │
                       │   - Public SSL/TLS Termination    │
                       │   - Domain & Subdomain Handling       │
                       └───────────────────┬───────────────────┘
                                           │
                                           │ Loopback / Private Subnet (Port 8080)
                                           ▼
┌───────────────────────────────────────────────────────────────────────────────────────────┐
│                           Amoeba COMPUTE ENGINE (Axum Proxy)                            │
│                                                                                           │
│   ┌───────────────────────────┐  ┌──────────────────────────┐  ┌──────────────────────┐   │
│   │ Unified Auth & Claims     │  │  Capacity & Concurrency  │  │ Usage Metering &     │   │
│   │ (Local HMAC / Remote JWKS)│  │  Limiter (Semaphore)     │  │ Telemetry Extractor  │   │
│   └─────────────┬─────────────┘  └────────────┬─────────────┘  └──────────┬───────────┘   │
│                 │                             │                           │               │
│                 └─────────────────────────────┼───────────────────────────┘               │
│                                               ▼                                           │
│                            ┌─────────────────────────────────────┐                        │
│                            │   Container Lifecycle Manager       │                        │
│                            │   - Cold-boot trigger (<400ms)      │                        │
│                            │   - Active Connection Counter       │                        │
│                            │   - Lock-free ArcSwap Config Engine │                        │
│                            └──────────────────┬──────────────────┘                        │
└───────────────────────────────────────────────┼───────────────────────────────────────────┘
                                                │
                          ┌─────────────────────┴─────────────────────┐
                          │                                           │
                          ▼                                           ▼
          ┌───────────────────────────────┐           ┌───────────────────────────────┐
          │     Scale-to-Zero Workers     │           │    Warm Stateful Services     │
          │   (Gemma 4, Obscura, Docling) │           │     (Metabase, Postgres)      │
          │  - Dynamic start/stop         │           │  - Always running             │
          │  - Token injection/translation│           │  - Telemetry & Auth gated     │
          └───────────────────────────────┘           └───────────────────────────────┘

```

---

## Dynamic Routing & Services Specification

Services are defined declaratively in `/etc/amoeba/services.json`. The orchestrator watches this file at runtime, executing **lock-free atomic memory pointer swaps (`ArcSwap`)** via `notify` kernel events without process restarts.

### Configuration Schema (`services.json`)

Every service declares **where** it's reached (`placement`) and **how Amoeba drives its container lifecycle** — exactly one of `container` (a single image Amoeba starts/stops directly) or `stack_spec` (a multi-container stack driven through the `docker compose` CLI):

```json
{
  "version": 1,
  "machines": {
    "local": { "type": "vm", "drivers": ["docker"], "resources": { "memory": "16Gi" } }
  },
  "services": {
    "gemma4": {
      "placement": { "type": "vm", "ip": "gemma4", "port": 11434, "cooldown_seconds": 180 },
      "container": {
        "image": "ollama/ollama:latest",
        "resources": { "limits": { "memory": "8Gi" } }
      },
      "operation_rules": [
        { "operation": "read", "match_type": "http_method", "values": ["GET", "HEAD"] },
        { "operation": "execute", "match_type": "http_method", "values": ["POST"] }
      ],
      "permissions": {
        "read": ["admin", "analyst", "viewer"],
        "execute": ["admin", "analyst"]
      },
      "upstream_auth": null
    },
    "docling": {
      "placement": { "type": "vm", "ip": "docling", "port": 5000, "cooldown_seconds": 120 },
      "container": { "image": "ds4sd/docling-serve:latest" },
      "permissions": {
        "read": ["admin", "analyst"],
        "add": ["admin", "analyst"]
      },
      "upstream_auth": {
        "type": "bearer_static",
        "token_env_var": "INTERNAL_DOCLING_KEY"
      }
    }
  }
}
```

`machines` and `placement.machine` can be omitted while there's only ever **one** machine — it's implied. They become required fields once a second machine exists (see 2.4).

**`public` (optional, defaults to `false`)** — set `"public": true` on a service to skip JWT verification and the permission check entirely for it. This is an explicit opt-in: a service with `permissions` omitted or empty is *not* public by default — it still requires a valid token, it just denies every role (fails closed with `403`) until you add roles to `permissions`. Only use `public: true` for endpoints that are genuinely meant to be reachable with no auth at all (e.g. a health check or webhook receiver).

### Workload Types: `container` vs. `stack_spec`

A service is exactly one of two shapes — validated at load time (both startup and hot-reload), rejecting a service that sets both or neither:

**`container`** — a single image. Amoeba owns the full lifecycle directly via the Docker Engine API (create/start on cold boot, stop on cooldown). `placement.ip` is both the upstream host *and* the name Amoeba creates the container under, attached to the shared Docker network (`AMOEBA_DOCKER_NETWORK`, default `amoeba-net`). When Amoeba itself runs in a container, it looks up that container's address and connects there, because on Docker networks another container may answer to the same name. A running app on a network of its own stays reachable while Docker does not answer.

**`stack_spec`** — a multi-container stack, driven through the `docker compose` CLI instead. `placement.primary_service` names which container in the stack the gateway routes to, by address as above; that container must be on a network Amoeba's own container is on. Exactly one of:
- **`compose_file`** — a path to a docker-compose file a human already wrote (e.g. a vendored product stack). Amoeba never re-derives it; it just runs `docker compose -f <file> -p <project_name> {up -d|start|stop}` against it.
- **`services`** — an inline, Amoeba-authored stack (no file exists yet). Amoeba regenerates an equivalent compose file on disk before every start, then drives it through the identical CLI path. Every network a service references defaults to `external: true` (must already exist — e.g. a network shared with Amoeba's own container) unless `stack_spec.networks` explicitly marks it `{"external": false}` to have this stack create it fresh.

`project_name` defaults to the service's own key when omitted. A **cooldown on a `stack_spec` service always means `stop`, not `down`** — containers/networks stick around so the next activation is a fast `start` rather than a full `up -d` reconciliation.

```json
{
  "gorules": {
    "placement": { "type": "vm", "cooldown_seconds": 1800, "primary_service": "gorules", "port": 80 },
    "stack_spec": {
      "compose_file": "/etc/amoeba/stacks/gorules/docker-compose.yml",
      "project_name": "gorules"
    },
    "permissions": { "read": ["admin", "analyst"] },
    "env_from_secret": { "DB_PASSWORD": "gorules/db_password" },
    "upstream_auth": null
  },
  "brms": {
    "placement": { "type": "vm", "cooldown_seconds": 1800, "primary_service": "brms", "port": 3000 },
    "stack_spec": {
      "compose_version": "3.8",
      "env_vars": { "LOG_LEVEL": "info" },
      "services": {
        "brms": {
          "image": "gorules/brms:latest",
          "container_name": "gorules-brms",
          "ports": ["3000"],
          "depends_on": ["postgres"],
          "networks": ["gorules_network", "proxy-network"]
        },
        "postgres": {
          "image": "postgres:18.4",
          "container_name": "gorules-postgres",
          "networks": ["gorules_network"]
        }
      }
    },
    "permissions": { "read": ["admin", "analyst"] },
    "env_from_secret": { "DB_PASSWORD": "brms/db_password" },
    "upstream_auth": null
  }
}
```

See `config/services.local.example.json` for these two alongside a `container` service (`gemma4`) in one file — the three local-machine scenarios Amoeba supports today.

**`env_from_secret`** (optional) — `env var name -> "<service>/<key>"`, resolved fresh at every start from `<AMOEBA_SECRETS_DIR, default /etc/amoeba/secrets>/<service>/<key>` and injected directly into the container/compose-subprocess environment. Never written into Amoeba's own config or a generated compose file — a referenced compose file needs to consume it via normal Compose variable interpolation (`${DB_PASSWORD}`) or the `environment: [DB_PASSWORD]` passthrough shorthand.

### A Second `container` Backend: `apple-container` (macOS/Apple Silicon)

A machine's `drivers` list picks which backend drives its `container`-workload services. `drivers: ["docker"]` (the default assumed throughout this doc) talks to the Docker Engine API. `drivers: ["apple-container"]` instead shells out to Apple's native `container` CLI — one lightweight Linux micro-VM per container via Containerization + Virtualization.framework, with sub-second boots and no Docker Desktop/OrbStack VM overhead. It accepts ordinary Docker image references (`ollama/ollama:latest` resolves to `docker.io/library/...` exactly like the Docker CLI) and requires `container system start` to have been run once beforehand.

```json
{
  "version": 1,
  "machines": {
    "local": { "type": "vm", "drivers": ["apple-container"], "resources": { "memory": "16Gi" } }
  },
  "services": {
    "gemma4": {
      "placement": { "type": "vm", "port": 11434, "cooldown_seconds": 180 },
      "container": {
        "image": "ollama/ollama:latest",
        "resources": { "limits": { "memory": "8Gi" } }
      },
      "permissions": { "read": ["admin", "analyst"] },
      "upstream_auth": null
    }
  }
}
```

See `config/services.applecontainer.example.json`. Note what's *missing*: **`placement.ip` is omitted, and validation requires it stay that way** for a `container` workload on an `apple-container` machine. Apple's `container` tool assigns each container a fresh IP on every start (confirmed by hand: stopping and restarting the same container moved it from `192.168.64.2` to `192.168.64.3`), and — unlike a Docker container on a shared bridge network — the bare macOS process running Amoeba can't resolve it by name; there's no DNS between the host and a `container`-managed VM. So the upstream host isn't a static config value here: Amoeba resolves it dynamically after every cold-boot (`container inspect`) and caches it in memory for warm requests to reuse, re-resolving again the next time the service cold-boots.

To try this on a Mac without writing the catalog yourself, run `scripts/dev.sh` (see [Run Locally](install.md#run-locally)); it picks this driver automatically.

`stack_spec` (2.2) has no `apple-container` equivalent yet — Apple's CLI has no compose-like multi-container orchestration today, so multi-container stacks always go through `docker compose` regardless of a machine's `drivers`.

### Machine Capacity Gating (optional)

Rather than have the orchestrator introspect the host's real CPU/memory (which doesn't work consistently across bare metal, Docker cgroup limits, and serverless sandboxes like RunPod/Modal — and can't see GPU/VRAM at all), operators **declare** a capacity budget per machine, and the orchestrator checks declared usage against it before admitting a request that would newly activate a service. No runtime introspection, no platform-specific behavior.

```json
{
  "version": 1,
  "machines": {
    "gpu-box-1": { "type": "vm", "drivers": ["docker"], "resources": { "memory": "32Gi", "gpu_vram": "24Gi" } }
  },
  "services": {
    "gemma4": {
      "placement": {
        "type": "vm", "ip": "gpu-box-1-gemma4", "port": 11434, "cooldown_seconds": 180, "machine": "gpu-box-1"
      },
      "container": {
        "image": "ollama/ollama:latest",
        "resources": { "limits": { "memory": "16Gi", "gpu_vram": "16Gi" } }
      },
      "permissions": { "read": ["admin", "analyst"] }
    }
  }
}
```

See `config/services.capacity.example.json` for a fuller example with multiple services sharing one machine.

- **`placement.machine`** — the entry in the top-level `machines` map this service's usage counts against. Optional only while `machines` has exactly one entry (implied); referencing an undefined machine, or omitting it once a second machine exists, fails config validation (both at startup and on hot-reload) rather than silently skipping the gate or picking one arbitrarily.
- **Quantities** (`memory`, `gpu_vram` on both a machine's `resources` and a container's `resources.limits`) accept Kubernetes-style sized strings (`"16Gi"`, `"512Mi"`) or a bare number (interpreted as MB). `cpu_cores` is always a bare count. **Every field is independently opt-in**: a field missing from a container's `resources.limits` means it requests zero of that dimension (never competes for or is blocked by that budget line); a field missing from a machine's budget means that dimension is completely unconstrained. Omitting `resources` entirely (or using a `stack_spec` workload, which never declares one) means the service requests nothing on any dimension — it's nominally "on" the machine but exempt from capacity accounting.
- **On exceeding budget**: the request is rejected with `503 Service Unavailable` before any upstream call is attempted. No queueing — retry later.
- **Resource usage is per-service, not per-request**: a container's `resources.limits` represents its footprint while running. N concurrent calls to an already-warm service still count as one instance of its declared resources, not N×. Once a service is warm (within its `cooldown_seconds` window, or always-on when `cooldown_seconds` is omitted), further requests to it aren't re-checked against the budget — only the request that newly activates a cold service is gated, and only that same moment triggers the driver's cold-boot (2.2) too.

### Subpath Mapping Protocol

Routing does not require unique DNS subdomains. Any service is reachable via path parameters:

$$\text{Target URL} = \texttt{https://<host>/v1/<service\_name>/<subpath>}$$

| Incoming Request Target | Extracted `service_name` | Extracted `subpath` | Upstream Proxy Destination |
| --- | --- | --- | --- |
| `POST /v1/gemma4/v1/chat/completions` | `gemma4` | `v1/chat/completions` | `[http://gemma4:11434/v1/chat/completions](http://gemma4:11434/v1/chat/completions)` |
| `POST /v1/docling/api/v1/parse` | `docling` | `api/v1/parse` | `[http://docling:5000/api/v1/parse](http://docling:5000/api/v1/parse)` |

## Operation Mapping & Role Security

Requests are evaluated prior to waking or scaling containers.

```
Incoming Request Method / Path
              │
              ▼
    Resolve Operation Name ──► [ "read" | "add" | "update" | "delete" | a named rule ]
              │
              ▼
    Compare `claims.roles` against `service.permissions[operation]`
              │
      ┌───────┴───────┐
      ▼               ▼
 [ Matched ]    [ Unmatched ]
      │               │
      ▼               ▼
Proceed to Proxy    403 Forbidden (Container remains offline)

```

1. **REST Defaults:** Maps `GET` $\rightarrow$ `read`, `POST` $\rightarrow$ `add`, `PUT`/`PATCH` $\rightarrow$ `update`, `DELETE` $\rightarrow$ `delete`.
2. **Named Operations (`operation_rules`):** A service can name its own operations. Rules are checked in order and the first match wins; with no match, the REST defaults apply.
   - `http_method` rules match on the method: `{ "operation": "execute", "match_type": "http_method", "values": ["POST"] }`.
   - `path` rules match on the subpath after `/v1/<service>/`, optionally narrowed by method: `{ "operation": "loans.create", "match_type": "path", "path": "tables/loans", "values": ["POST"] }`. In a pattern, `{name}` and `*` match exactly one segment, and a final `**` matches any remaining segments.
   - The operation name is the key looked up in `permissions`, so `"loans.create": ["loan_officer"]` grants that one call to that one role. Rules are validated when the catalog loads, so a malformed rule fails the reload instead of silently never matching.
3. **Upstream Token Injection:** If `upstream_auth` is set in `services.json`, the proxy strips the incoming caller token and attaches the service-specific static key or custom header before dispatching the request over internal loopback networks. If the configured credential cannot be produced, the request is rejected with `503` and `x-amoeba-rejection-reason: secret-unavailable`.
4. **Caller Identity Headers:** The proxy forwards `x-amoeba-user`, `x-amoeba-org`, and `x-amoeba-roles` taken from the verified token, and drops any copies the client sent, so a service can trust them for its own decisions (for example, per-role column masking).
