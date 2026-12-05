# MCP compatibility

Which MCP spec revisions Amoeba speaks, what the official conformance suite says about it, and which AI clients the project documents or tests.

## Spec revisions per endpoint

| Endpoint | What it is | Revisions it answers `initialize` with | 2026-07-28 |
|---|---|---|---|
| `POST /mcp` | One MCP server for every installed service | 2025-11-25, 2025-06-18, 2025-03-26, 2024-11-05 (the client's, else 2025-11-25) | Not yet |
| `POST /mcp/hub` | The tool hub: `search_tools` and `call_tool` | 2025-11-25, 2025-06-18, 2025-03-26 (the client's, else 2025-11-25) | Not yet |
| `/v1/<app>/...` | One installed app, proxied | Whatever the app speaks. The gateway forwards the request and does not change the version. | Depends on the app |

Both gateway endpoints:

- offer only `tools`. They answer `resources/*`, `prompts/*`, `logging/*` and `completion/*` with -32601 (method not found);
- are stateless. They answer with plain JSON, give no `Mcp-Session-Id`, and open no SSE stream, so `GET` returns 405;
- need `Authorization: Bearer <token>`. A 401 from `/mcp/hub` points to its OAuth resource metadata;
- answer 403 to a request whose `Origin` header is not a loopback origin or the gateway's own public URL (DNS-rebinding protection). Clients that send no `Origin`, which is almost all of them, are not affected.

When the gateway talks to an app for `/mcp` or the hub, it asks for 2025-03-26 (`/mcp`, tool discovery) or 2025-06-18 (hub `call_tool`). Every current server accepts these.

`amoeba-mcp` ([docs](mcp-server.md)) is a separate stdio server for deploying apps. It answers with 2024-11-05 and is not part of the conformance run.

## Conformance results

CI runs the official [MCP conformance suite](https://github.com/modelcontextprotocol/conformance) on every pull request and push to `main` (workflow `.github/workflows/conformance.yml`, how-to in [`conformance/README.md`](../conformance/README.md)). Each run's summary and raw results are attached to the workflow run. The numbers below come from that run, against a gateway with no apps installed.

Suite version: `@modelcontextprotocol/conformance@0.2.0-alpha.12`, server scenarios only, with `--requirements <revision>`. "Scored" scenarios are the ones the revision requires; others are reported but never scored.

### 2025-11-25: passes, with a baseline (blocking)

| Endpoint | Scored scenarios passed | Expected failures (baseline) | Unexpected failures |
|---|---|---|---|
| `/mcp` | 5 of 30 | 25 | 0 |
| `/mcp/hub` | 5 of 30 | 25 | 0 |

The passing scenarios are `server-initialize`, `ping`, `tools-list`, `dns-rebinding-protection` and `server-sse-multiple-streams` (besides its session warning). Every message the gateway sent was valid against the 2025-11-25 schema.

The expected failures are listed, with reasons, in [`conformance/baseline-2025-11-25.yml`](../conformance/baseline-2025-11-25.yml). In short:

- **Not offered (13):** resources, prompts, logging and completion. The endpoints do not advertise them and answer -32601, as the spec asks.
- **Fixture tools (7):** the `tools-call-*` scenarios call tools such as `test_image_content` that only the suite's reference server has. Amoeba answers -32602 (unknown tool). Results from real apps pass through unchanged.
- **Known gap (5):** progress notifications, sampling and elicitation during a call. The endpoints never answer with an SSE stream, so they cannot send these mid-call.

### 2026-07-28: not supported yet (not blocking)

| Endpoint | Scored scenarios passed | Failed |
|---|---|---|
| `/mcp` | 6 of 37 | 31 |
| `/mcp/hub` | 6 of 37 | 31 |

The six that pass are `dns-rebinding-protection`, `server-sse-multiple-streams`, `sep-2164-resource-not-found` and three `input-required-result-*` scenarios. Most of them pass only because they find nothing to check.

2026-07-28 makes MCP stateless: no `initialize` handshake, per-request `_meta` with the protocol version and client capabilities, `server/discover`, `resultType` and caching hints (`ttlMs`, `cacheScope`) on results, and `InputRequiredResult` in place of server-to-client requests. Amoeba has none of this yet, so most scenarios fail at the first request. This run stays in CI so the gap is visible and shrinks as support lands.

## AI clients

"Documented" means this repository explains how to connect that client. "Tested" means a test in this repository exercises that client's behavior; these are simulations, not runs of the real client.

| Client | How it connects | Status | Where |
|---|---|---|---|
| Claude (claude.ai connectors) | `/mcp/hub` or `/v1/<app>/...` over HTTPS, OAuth sign-in | Documented; OAuth flow tested with Claude's client metadata and redirect URL | README "One-URL sign-in", `tests/oauth.rs` |
| ChatGPT (developer mode connectors) | Same as Claude; also OpenAI's Secure MCP Tunnel to `/mcp/hub` | Documented | README "One-URL sign-in", [private-mode.md](private-mode.md) |
| OpenAI API (MCP tool) | Tunnel id or server URL, bearer token header | Documented | [private-mode.md](private-mode.md) |
| Claude Desktop | `amoeba-mcp` over stdio | Documented | [mcp-server.md](mcp-server.md) |
| Claude Code | `/mcp/hub` with OAuth sign-in (`claude mcp add --transport http`, then `/mcp`), or a Use apps token header | Documented; its client metadata document's portless `localhost` callback is tested | [mcp-server.md](mcp-server.md#connect-an-ai-client-to-the-apps), console Connect card, `src/oauth/clients.rs` |
| Gemini CLI | `/mcp/hub` as `httpUrl` in `~/.gemini/settings.json`, OAuth sign-in with `/mcp auth`, or a Use apps token header | Documented; its registration and sign-in requests, taken from its source (v0.72.0), are replayed in `tests/oauth.rs` | [mcp-server.md](mcp-server.md#connect-an-ai-client-to-the-apps), console Connect card |
| Codex | `[mcp_servers]` in `~/.codex/config.toml`, OAuth with `codex mcp login` and `oauth_resource`, or `bearer_token_env_var` | Documented; its portless `127.0.0.1` callback is tested, the full OAuth flow is not | [mcp-server.md](mcp-server.md#connect-an-ai-client-to-the-apps), console Connect card |
| VS Code | `servers` in `.vscode/mcp.json`, Use apps token from a hidden `promptString` input | Documented | [mcp-server.md](mcp-server.md#connect-an-ai-client-to-the-apps), console Connect card |
| Cursor | `mcpServers` in `~/.cursor/mcp.json`, Use apps token from `${env:AMOEBA_TOKEN}` | Documented | [mcp-server.md](mcp-server.md#connect-an-ai-client-to-the-apps), console Connect card |

Any client that speaks MCP 2025-03-26 to 2025-11-25 over Streamable HTTP and can send a bearer token should work with `/mcp` and `/mcp/hub`. Clients not in the table have not been checked.

OAuth sign-in for local clients relies on two rules: an app whose callbacks are all on `localhost`, `127.0.0.1` or `[::1]` may register itself (`loopback_client_registration`, on by default), and a loopback callback may use any port (RFC 8252). VS Code and Cursor register non-loopback callbacks (`https://vscode.dev/redirect`, a `cursor://` URL), so they use a token unless an admin sets `dynamic_client_registration = true` (or, for VS Code's metadata document, adds `vscode.dev` to `allowed_client_hosts`).
