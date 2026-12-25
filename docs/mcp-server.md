# Amoeba MCP Server

The `amoeba-mcp` server lets AI agents (Claude, ChatGPT, Gemini) deploy and manage microservices on an Amoeba gateway through the [Model Context Protocol](https://modelcontextprotocol.io/) (MCP).

To *use* the apps that are already installed, connect your AI client to the gateway's own `/mcp/hub` or `/mcp` instead ([Claude](#use-the-installed-apps-from-claude), [other clients](#connect-an-ai-client-to-the-apps)). `amoeba-mcp` does not list those apps' tools; it only deploys and manages apps.

## How it works

```
┌──────────────┐     stdio (JSON-RPC)     ┌──────────────┐     HTTP      ┌──────────────┐
│  AI Client   │ ◄──────────────────────► │  amoeba-mcp  │ ◄───────────► │   Amoeba     │
│  (Claude)    │                          │  (this)      │  admin API    │  Gateway     │
└──────────────┘                          └──────┬───────┘               └──────┬───────┘
                                                 │                              │
                                                 │ docker build/logs            │ proxy
                                                 ▼                              ▼
                                          ┌──────────┐                ┌────────────────┐
                                          │  Docker   │                │  Your Service  │
                                          │  Daemon   │                │  Containers    │
                                          └──────────┘                └────────────────┘
```

The MCP server is launched by the AI client as a subprocess. It communicates via stdin/stdout using JSON-RPC 2.0, per the MCP specification. All mutations go through Amoeba's admin API (`/admin/*`) — the MCP server never writes `services.json` directly (except for `update_policy`, which modifies the catalog file to trigger hot-reload for fine-grained policy changes).

## Quick start

### 1. Get a Deploy token

In the console, open **CLI & MCP**, choose **Deploy**, pick a lifetime and create the token. It is shown once.

A Deploy token carries only the `deployer` role. It can install, build, configure and remove the apps it deployed, and nothing else: no users, other people's apps, tokens, sign-ins or tool approval. It expires after at most 90 days; make a new one then. Do not give `amoeba-mcp` a Full admin token.

### 2. Install amoeba-mcp

Pick one.

**Binary** (macOS on Apple Silicon, Linux x86_64 and aarch64). Every release carries it; the installer checks the checksum:

```bash
curl -fsSL https://raw.githubusercontent.com/dickyj-grc/Amoeba/main/scripts/install-binaries.sh | sh
```

It installs `amoeba`, `amoeba-mcp` and `amoeba-admin` to `/usr/local/bin` when that is writable, else to `~/.local/bin`, and prints the directory. Set `AMOEBA_VERSION` (e.g. `0.1.8`) for a specific release and `AMOEBA_INSTALL_DIR` for another directory.

**Docker image** `ghcr.io/dickyj-grc/amoeba-mcp` (`linux/amd64`, `linux/arm64`; tags `:X.Y.Z`, `:X.Y`, `:latest`). Nothing to install besides Docker; also the choice on Windows.

To build from source instead: `cargo build --release --bin amoeba-mcp` (the binary is `target/release/amoeba-mcp`).

### 3. Configure environment

| Variable | Required | Default | Description |
|----------|----------|---------|-------------|
| `AMOEBA_URL` | No | `http://localhost:8080` (image: `http://amoeba:8080`) | Base URL of the Amoeba gateway |
| `AMOEBA_TOKEN` | **Yes** | — | A **Deploy** token from the console (CLI & MCP → Deploy). It can install, build, configure and remove the apps it deployed, and nothing else in the admin API. |
| `AMOEBA_REGISTRY` | No | — | Registry prefix for pushed images (e.g. `registry.example.com/amoeba`) |
| `AMOEBA_BUILD_DIR` | No | `$TMPDIR/amoeba-builds` | Temp directory for build contexts |
| `AMOEBA_ORG` | No | `mcp` | Org used when a deploy does not name one |
| `AMOEBA_MCP_LOG` | No | `error` | Log level (uses `tracing-subscriber` env filter) |

`amoeba-mcp` builds images with the Docker it can reach. Without `AMOEBA_REGISTRY`, run it on the gateway's host, so the gateway finds the images it built.

### 4. Configure your AI client

#### Claude Desktop

Open **Settings → Developer → Edit Config**. The file is `~/Library/Application Support/Claude/claude_desktop_config.json` on macOS and `%APPDATA%\Claude\claude_desktop_config.json` on Windows. Restart Claude Desktop after saving.

With the binary, use the full path the installer printed:

```json
{
  "mcpServers": {
    "amoeba": {
      "command": "/usr/local/bin/amoeba-mcp",
      "env": {
        "AMOEBA_URL": "http://localhost:8080",
        "AMOEBA_TOKEN": "<Deploy token>"
      }
    }
  }
}
```

With the image, on the machine that runs the quick start. The container joins `amoeba-net`, where the gateway is `http://amoeba:8080` (the image's default `AMOEBA_URL`). `-e AMOEBA_TOKEN` with no value passes the token from `env`, so it does not appear in the arguments:

```json
{
  "mcpServers": {
    "amoeba": {
      "command": "docker",
      "args": [
        "run", "-i", "--rm",
        "--network", "amoeba-net",
        "-v", "/var/run/docker.sock:/var/run/docker.sock",
        "-e", "AMOEBA_TOKEN",
        "ghcr.io/dickyj-grc/amoeba-mcp:0.2"
      ],
      "env": {
        "AMOEBA_TOKEN": "<Deploy token>"
      }
    }
  }
}
```

The same `mcpServers` block works in Claude Code's project `.mcp.json`. [examples/claude-desktop-mcp-config.json](../examples/claude-desktop-mcp-config.json) has the binary version.

### Use the installed apps from Claude

`POST /mcp` on the gateway is one MCP server for every app you may use. Tools are named `<app>__<tool>`, e.g. `lightpanda__markdown`. It takes a **Use apps** token: console → **CLI & MCP** → **Use apps**. That token carries your roles without `admin` and `deployer`, so it reaches the apps your roles unlock and none of the admin API. It lasts up to a year. An admin who wants to call an app gives their own user the app's role (`mcp:<app>`) first, in **Users**; new roles end older tokens, so make the token afterwards.

Claude Code takes the URL and the header directly:

```bash
claude mcp add --transport http amoeba http://localhost:8080/mcp \
  --header "Authorization: Bearer <Use apps token>"
```

Claude Desktop starts local servers only as commands, so it reaches a local or private gateway through a stdio bridge such as [`mcp-remote`](https://github.com/geelen/mcp-remote) (needs Node.js). The header is split this way because Claude Desktop on Windows mangles arguments with spaces:

```json
{
  "mcpServers": {
    "amoeba-apps": {
      "command": "npx",
      "args": [
        "-y", "mcp-remote", "http://localhost:8080/mcp",
        "--header", "Authorization:${AUTH_HEADER}"
      ],
      "env": {
        "AUTH_HEADER": "Bearer <Use apps token>"
      }
    }
  }
}
```

`mcp-remote` allows plain HTTP only for `localhost`; for another host use HTTPS or add `--allow-http` on a trusted network.

A gateway on a public HTTPS domain can instead be added as a custom connector (Claude → **Customize → Connectors → Add custom connector**). Claude connects to it from Anthropic's cloud, so the URL must be public and on port 443. Use `https://<your domain>/mcp/hub`: it signs each person in with OAuth, so no token is pasted ([README](../README.md#on-a-public-domain-with-https)).

### Confirm before write

Some calls are put to you before they run, and before their app is woken: a call the [flow guard](manifest.md#flow) would refuse (it can send data out after your agent read both untrusted content and private data), and any tool the app's manifest marks `confirm: true`. Tool annotations such as `destructiveHint` are not used, because nearly every tool would count.

- **A client that can ask you** (MCP 2026-07-28 with the `elicitation` capability) gets an input-required result with a form. It names the app, the tool, the arguments in short and why you are asked. Tick the box and accept, and that one call runs. Decline, cancel or leave it unticked, and the agent gets a tool error; nothing reaches the app.
- **One call only.** The confirmation's `requestState` is sealed to you, to that tool and those exact arguments, lasts 5 minutes and works once. A replayed, changed or borrowed one is refused with -32602.
- **Other clients** (older MCP revisions, no elicitation, plain HTTP on `/v1`) are refused as before, with a message saying confirmation is needed and why. On `/v1` the answer is 403 `flow-blocked` or `confirmation-required`.
- **Settings.** `AMOEBA_CONFIRM=ask` (default) or `refuse` (never ask; refuse every such call). `AMOEBA_FLOW_GUARD=monitor` or `off` turns the flow part off as before; `confirm: true` still asks. `GET /admin/flow` lists each `asked`, `confirmed`, `declined` and `blocked` step.
- **Who approves.** Built in, you confirm your own call (`AMOEBA_APPROVER=self`). The gateway has an `Approver` seam (`src/routing/confirm.rs`) for an external approver, such as a manager who must sign off: it can answer "pending" and decide later while your client checks back. None ships with open-source Amoeba; naming one the build lacks refuses every such call instead of falling back to you.

**What this protects against.** No gateway endpoint or tool approves a call: the yes comes back only in your client's answer to the form. So a prompt-injected agent cannot approve its own call by calling a tool. The form is shown and answered by your MCP client, though, so this trusts the client to put it in front of you. A client that lets the model answer forms itself, or an agent that holds your token and speaks MCP directly, can still say yes. Use an external approver where that matters.

## Connect an AI client to the apps

The console's home has a **Connect any AI** card that writes these configs for your gateway's address; the ones below use `https://gw.example.com`. Each connects to the tool hub, `/mcp/hub`: two tools, `search_tools` and `call_tool`, in front of every app you may use, so idle apps are not started. Use `/mcp` instead to see every app's tools listed directly.

Sign-in (OAuth) needs a gateway on a public HTTPS address with Amoeba's sign-in on, which `AMOEBA_DOMAIN` sets up. Elsewhere, and for VS Code and Cursor, use a **Use apps** token (console → **CLI & MCP** → **Use apps**). Never paste a Full admin token into an AI client.

**Claude Code.** Then run `/mcp` in Claude Code, pick `amoeba` and sign in:

```bash
claude mcp add --transport http --scope user amoeba https://gw.example.com/mcp/hub
```

With a token, add `--header "Authorization: Bearer <Use apps token>"`.

**Gemini CLI.** In `~/.gemini/settings.json` (or `.gemini/settings.json` in a project), then run `/mcp auth amoeba` in Gemini CLI:

```json
{
  "mcpServers": {
    "amoeba": {
      "httpUrl": "https://gw.example.com/mcp/hub"
    }
  }
}
```

With a token, add `"headers": { "Authorization": "Bearer <Use apps token>" }`. Gemini CLI registers itself with a `http://localhost:<port>/oauth/callback` redirect, which Amoeba accepts by default (`[oauth] loopback_client_registration`).

**Codex.** In `~/.codex/config.toml`, then run `codex mcp login amoeba`. Codex sends the OAuth `resource` only when `oauth_resource` is set, and Amoeba requires it:

```toml
[mcp_servers.amoeba]
url = "https://gw.example.com/mcp/hub"
oauth_resource = "https://gw.example.com/mcp/hub"
```

With a token, replace `oauth_resource` with `bearer_token_env_var = "AMOEBA_TOKEN"` and set `AMOEBA_TOKEN` to the token where Codex starts.

**VS Code.** In `.vscode/mcp.json`. VS Code asks for the token once and keeps it in its secret storage:

```json
{
  "inputs": [
    { "type": "promptString", "id": "amoeba-token", "description": "Amoeba Use apps token", "password": true }
  ],
  "servers": {
    "amoeba": {
      "type": "http",
      "url": "https://gw.example.com/mcp/hub",
      "headers": { "Authorization": "Bearer ${input:amoeba-token}" }
    }
  }
}
```

**Cursor.** In `~/.cursor/mcp.json` (or `.cursor/mcp.json` in a project), with `AMOEBA_TOKEN` set in Cursor's environment:

```json
{
  "mcpServers": {
    "amoeba": {
      "url": "https://gw.example.com/mcp/hub",
      "headers": { "Authorization": "Bearer ${env:AMOEBA_TOKEN}" }
    }
  }
}
```

VS Code and Cursor sign in through callbacks that are not on loopback, so Amoeba does not let them register by default; that is why they use a token. [compatibility.md](compatibility.md#ai-clients) says what is tested for each client.

## Tools reference

### `deploy_service`

Deploy a microservice to Amoeba.

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `name` | string | yes | Service name (no path separators) |
| `source_kind` | enum | yes | `dockerfile`, `image`, or `auto` |
| `source` | string | yes | Dockerfile text, image ref, or base64 tarball |
| `port` | integer | yes | Container port |
| `cooldown_seconds` | integer | no | Idle seconds before scale-to-zero |
| `env` | object | no | Environment variables |
| `secrets` | object | no | Secret values, stored as files on the Amoeba host readable only by Amoeba (not in the catalog) |
| `permissions` | object | no | Operation → roles map |
| `public` | boolean | no | Skip JWT auth if true |
| `memory` | string | no | Memory limit (e.g. `512Mi`) |
| `cpu_cores` | integer | no | CPU core limit |
| `readiness_timeout_secs` | integer | no | Max wait for readiness (default 120) |
| `allow_internet` | boolean | no | Let the app open outbound connections (the internet, an outside database). Off by default: the app reaches only the gateway |
| `calls` | array | no | Other Amoeba services this app calls for its caller, e.g. `["lightpanda"]`. Each request then carries `x-amoeba-caller-token`; send it as `Authorization: Bearer <token>` when calling those services through the gateway, so they check the original caller's roles |
| `replace` | boolean | no | Replace an existing service with this name; without it, a taken name fails |

**Example — Deploy a Python FastAPI service from a Dockerfile:**

```
deploy_service {
  name: "pdf-parser",
  source_kind: "dockerfile",
  source: "FROM python:3.12-slim\nWORKDIR /app\nCOPY requirements.txt .\nRUN pip install -r requirements.txt\nCOPY . .\nEXPOSE 8080\nCMD [\"uvicorn\", \"main:app\", \"--host\", \"0.0.0.0\", \"--port\", \"8080\"]",
  port: 8080,
  cooldown_seconds: 300,
  permissions: { read: ["admin", "viewer"] }
}
```

**Example — Deploy from a pre-built image:**

```
deploy_service {
  name: "redis-cache",
  source_kind: "image",
  source: "redis:7-alpine",
  port: 6379,
  cooldown_seconds: 600
}
```

### `get_build_logs`

Fetch build/pull logs for a deploy in progress or recently completed.

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `name` | string | yes | Service name |

### `get_runtime_logs`

Fetch recent stdout/stderr from a running service container.

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `name` | string | yes | Service name |
| `tail` | integer | no | Number of lines (default 50) |

### `get_service_status`

Check a service's health and lifecycle state.

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `name` | string | yes | Service name |

### `list_services`

List all deployed services with their lifecycle states.

No parameters.

### `delete_service`

Remove a service and clean up its resources.

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `name` | string | yes | Service name |

### `update_policy`

Update a service's access policy. Changes hot-reload immediately.

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `name` | string | yes | Service name |
| `permissions` | object | no | Replace entire permissions map |
| `public` | boolean | no | Toggle public access |
| `grant` | object | no | Grant `{operation, role}` |
| `revoke` | object | no | Revoke `{operation, role}` |

### `get_amoeba_help`

Get help and best practices for Amoeba concepts.

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `topic` | enum | no | `overview`, `scale-to-zero`, `auth`, `permissions`, `secrets`, `resources`, or `dockerfile-tips` |

The text comes from the deploy-to-amoeba skill's `references/help/`.

## Skill and starter templates

The [deploy-to-amoeba skill](../library/skills/deploy-to-amoeba/SKILL.md) tells an agent how to chain these tools: scaffold an app, write its manifest, check it, deploy it, and keep the cooldown only when the boot profile allows scale-to-zero. Copy the folder into your agent's skills folder (for Claude Code, `~/.claude/skills/deploy-to-amoeba/`).

To start an app by hand:

```bash
amoeba-admin new-app csv-to-excel --kind mcp --lang python   # or --kind http, --lang node|rust
```

It writes `amoeba.yaml`, a `Dockerfile`, a server with one `hello` tool (or `GET /hello`) and its test, then runs `check-app`.

## The "one-shot" loop

This is the core value proposition of AI + Amoeba. When a deployment fails:

1. The model calls `deploy_service` → it fails
2. The model calls `get_build_logs` → sees the build error
3. The model fixes the Dockerfile/code
4. The model calls `deploy_service` again → it succeeds
5. The model calls `get_runtime_logs` → verifies the app works

All in one conversation. No human intervention needed.

## Architecture decisions

### Why not use Amoeba's Rust crate directly?

The MCP server talks to Amoeba over HTTP rather than linking against it as a library. This means:

- The MCP server can run on a different machine from Amoeba.
- Amoeba's hot-reload and catalog serialization remain the single source of truth.
- The MCP server can be written in any language (this one is Rust, but a Python/Node version would be equally valid).
- Build isolation: the MCP server shells out to `docker build`, so build artifacts never touch Amoeba's process.

### Why modify services.json directly for `update_policy`?

The admin API has `POST /admin/apps` (install) and `DELETE /admin/apps/:name` (uninstall), but no `PATCH` for fine-grained field updates. For policy changes, the MCP server reads `services.json`, modifies the service entry, and writes it back — Amoeba's file watcher picks up the change and hot-reloads within milliseconds. This is safe because Amoeba uses `ArcSwap` for atomic catalog swaps, so readers never see a partially-written file.

A future Amoeba release should add `PATCH /admin/apps/:name` to make this cleaner.

### Build step

The MCP server includes a build step because most AI chat clients can't run `docker build` themselves. The flow:

1. For `source_kind: dockerfile`: write Dockerfile → `docker build` → `docker push` (if registry configured)
2. For `source_kind: image`: use the image reference directly (no build)
3. For `source_kind: auto`: extract tarball → `nixpacks build` (fallback to Dockerfile if present)

The resulting image reference is passed to Amoeba's `POST /admin/apps` as a single-image App Package.

#### Triggering a Docker build from the MCP

When the AI model calls `deploy_service` with `source_kind: "dockerfile"`, the MCP server:

1. Creates a temp directory at `$AMOEBA_BUILD_DIR/<service_name>/`
2. Writes the Dockerfile content from the `source` parameter to that directory
3. Runs `docker build -t amoeba/<service_name>:latest .` in that directory
4. Captures stdout/stderr line-by-line into the build log
5. If `AMOEBA_REGISTRY` is set, runs `docker push` to push the image
6. On success, passes the image reference to Amoeba's `POST /admin/apps`

The AI model can then call `get_build_logs` to see the build output, spot errors, fix the Dockerfile, and re-deploy — all in one conversation.

**Example conversation flow:**
```
User: Deploy a PDF-to-text converter on port 8080
AI:   [calls deploy_service with a Dockerfile]
      → Build failed: "python:3.12-slmi" not found

AI:   [calls get_build_logs]
      → Sees the typo in the image name

AI:   [calls deploy_service again with fixed Dockerfile]
      → Build succeeds, service is ready at /v1/pdf-converter/

AI:   [calls get_runtime_logs]
      → Verifies the app started correctly
```

#### Without a registry (local Docker)

When `AMOEBA_REGISTRY` is not set, the MCP server tags images as `amoeba/<service_name>:latest` locally. This works when:
- The MCP server and Amoeba run on the same Docker host
- Amoeba is configured to pull from the local Docker image store

For production or multi-host setups, set `AMOEBA_REGISTRY` to push images to a registry that Amoeba's Docker daemon can pull from.

## Security

- **Authentication**: The MCP server authenticates to Amoeba using `AMOEBA_TOKEN`. Without this token, all admin API calls fail with 401. Use a Deploy token: it holds only the `deployer` role, so the assistant can manage the apps it deployed but not users, other people's apps, tokens, sign-ins or tool approval. It lasts at most 90 days; revoke it in the same dialog.
- **Secrets**: Secrets passed to `deploy_service` are written to Amoeba's secrets directory with 0600 permissions and injected as env vars at container start. They never appear in `services.json` or build logs.
- **Build isolation**: Builds run in `AMOEBA_BUILD_DIR`, a temp directory. Each service gets its own subdirectory.
- **Docker socket access**: The MCP server needs access to the Docker socket for builds and log retrieval. That access is equivalent to root on the host. Mounting the socket read-only (`:ro`) does not limit it, because the Docker API still accepts every call; run the MCP server only on a trusted machine, or put a Docker socket proxy in front that allows just the build, image and log endpoints it needs.
- **No network exposure**: The MCP server communicates exclusively over stdio. It has no listening ports.

## Limitations

- **No compose support yet**: `deploy_service` only creates single-container (image) services. Multi-service compose stacks must be deployed manually or via a future update.
- **No build caching**: Each `deploy_service` does a fresh `docker build`. For production use, consider a registry with layer caching.
- **No log streaming**: `get_build_logs` returns the full log buffer. For long builds, poll it periodically.
- **Single Amoeba target**: The server connects to exactly one Amoeba gateway (configured via `AMOEBA_URL`).
