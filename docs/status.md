---
title: Status and roadmap
description: What is shipped, what is planned, and current limits.
---

# Status and roadmap

## Status

| Area | State |
|---|---|
| JWT auth (local HMAC and JWKS), roles, per-organization permissions | Shipped |
| Operation rules by HTTP method and by path | Shipped |
| Verified identity headers (`x-amoeba-user`, `x-amoeba-org`, `x-amoeba-roles`) | Shipped |
| Upstream credential injection, fail-closed | Shipped |
| Gateway-only access: a network per app, a signed caller identity (`x-amoeba-identity`) apps can verify | Shipped |
| Sandbox for AI-built apps: read-only root, no capabilities, non-root, no egress, process and memory limits | Shipped |
| MCP: per-tool permissions, pinned tool lists, OAuth Protected Resource Metadata | Shipped |
| Built-in OAuth server: add one URL to ChatGPT or Claude, sign in, done; per-service tokens, connected-apps view | Shipped |
| Rate limits on sign-ins and per caller per service | Shipped |
| Scale-to-zero for single containers and compose stacks, capacity budgets | Shipped |
| Zero-idle tool hub (`/mcp/hub`): search every app's tools without starting any; only `call_tool` wakes an app | Shipped |
| Task-aware scale-to-zero: an MCP app with a task in flight is never stopped, so idle costs nothing and no task is dropped | Shipped |
| Streaming responses (SSE, Streamable HTTP for MCP) | Shipped |
| WebSockets, e.g. Playwright or Puppeteer driving a hosted browser over CDP | Shipped |
| App packages, web console deploys, source builds, `amoeba-mcp` | Shipped |
| [Database service](database.md#database-service) (PostgreSQL): approved queries, table CRUD, column masking, MCP tools | Shipped |
| Built-in HTTPS for a public domain (Let's Encrypt), OAuth on at that address | Shipped |
| Private mode through Cloudflare Tunnel or OpenAI's Secure MCP Tunnel; cold starts capped below tunnel deadlines | Shipped |
| Least-privilege Docker access through a socket proxy (`docker-compose.hardened.yml`) | Shipped |
| `/healthz` and `/readyz`, graceful shutdown that keeps apps running, encrypted backup and restore, `amoeba-admin doctor` | Shipped |
| Pluggable secret backends (Vault, HTTP provider) | Planned |
| External upstreams: services Amoeba does not start itself, HTTPS to the upstream | Planned |

**Current limits:** every service must be a container or compose stack that Amoeba starts; the hop from Amoeba to the service is plain `http://` on a private network; request bodies are capped at 10 MB.

### Roadmap

The goal: AI agents and AI-built apps can use any internal system or external API through Amoeba, and no code they write or run ever holds a production credential.

| Phase | What it delivers | State |
|---|---|---|
| **1. Gateway foundations** | Requests fail closed when a backend credential is missing; path-based operation rules (`loans.create`); verified roles forwarded as `x-amoeba-roles` | Done |
| **2. Database service** | Approved queries and table CRUD over PostgreSQL; show/mask/hide columns per role; read-only reads, row caps with rollback, org scoping, audit; MCP tools filtered by role ([section 8](database.md#database-service)) | Done, except idempotency keys on creates |
| **3. Secret providers** | Pluggable secret sources behind one interface: files (today), environment, HashiCorp Vault, and an HTTP provider that fetches by reference with a short cache and fails closed | Planned |
| **4. Egress: external upstreams** | A service that is just an HTTPS URL (Stripe, a CRM, another server), with no container. Amoeba checks the caller, injects the real API key, and logs the call, so AI-built apps can use any API without holding its key | Planned |

Other databases (SQL Server, Oracle) would need their own work in phase 2.

**Ideas being explored** (not scheduled; [open an issue](https://github.com/dickyj-grc/Amoeba/issues) if you need one):

- **Pre-warming:** start a service ahead of known demand, on a schedule or a learned pattern, so the first call of the day does not wait for a cold boot.
- **stdio MCP servers as HTTP:** run an MCP server that only speaks stdio behind Amoeba without a separate bridge, so any MCP server on GitHub can be hosted.
- **Compose stacks from `amoeba-mcp`:** let `deploy_service` take a compose file, so an assistant can deploy a multi-container app in one call.
