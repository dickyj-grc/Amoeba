---
name: deploy-to-amoeba
description: Build a small service (an MCP tool server or an HTTP API) and deploy it to an Amoeba gateway with amoeba-mcp, so it runs and scales to zero when idle. Use when the user asks to turn an idea into a running internal tool or app on Amoeba.
license: MIT
metadata:
  author: Amoeba Project
  version: "1.0.0"
  # Tools of the local amoeba-mcp server, not gateway operations: Amoeba's
  # skill library reads `requires` as service:operation grants.
  tools: amoeba-mcp (deploy_service, get_build_logs, get_runtime_logs, get_service_status)
---

# Deploy to Amoeba

Turn a request such as "a tool that converts CSV to Excel" into a running app on Amoeba: scaffold it, write its manifest, check it, deploy it, and keep it only as awake as it needs to be.

You need the amoeba-mcp tools. `amoeba-admin` (the gateway's CLI) gives you the scaffold and the checker; without it, copy a worked example from `references/examples/` instead.

## 1. Pick the shape

- **MCP server** (`--kind mcp`) when agents will call it as tools. This is the default for "a tool that…".
- **HTTP API** (`--kind http`) when people or other services call it over plain HTTP.
- **Language**: whatever the user asks for; otherwise Python. The templates use only the standard library (Node built-ins, Rust with `serde_json`), so builds are fast and there is nothing to pin.

## 2. Scaffold

```bash
amoeba-admin new-app csv-to-excel --kind mcp --lang python
```

This writes `amoeba.yaml`, a `Dockerfile`, a server with one `hello` tool (or `GET /hello`), a test and a README into `./csv-to-excel/`, then runs the checker. The name is the service name, the image tag and the scoped role `mcp:csv-to-excel`: lowercase letters, digits and dashes.

## 3. Write the code

Replace `hello` with the real tool. Keep the server's shape: `POST /mcp` answers one JSON-RPC message with JSON, `GET /healthz` answers 200, the port comes from `$PORT`.

- Add a library only when the standard library cannot do it, and pin it (`requirements.txt` with `==`, a lockfile for Node and Rust). Install it in the `Dockerfile`.
- The container runs as a non-root user on a read-only filesystem. Write temporary files to `/tmp` only, and return results in the response, not on disk.
- Update the test for the new tool and run it: `python -m unittest`, `npm test` or `cargo test`.

## 4. Write the manifest

Edit `amoeba.yaml`. See `references/manifest.md` for every field.

- `interface.type: mcp` (or `http`), `path`, a one-line `summary` of what the tools do, and a `try` request. The `try` request is the health check the console and CI send: keep it cheap (`initialize` for MCP, a `GET` for HTTP).
- `placement.port` matches the server. `placement.cooldown_seconds` is the idle cooldown: leave the template's 300 for now, step 7 decides whether to keep it.
- `permissions` is the permission map, operation to roles. MCP posts every call, so it needs `add`. Keep `mcp:<name>` so deployer tokens for this app can call it; add the user's roles; restrict risky tools with `tool:<name>: [admin]`.
- If the app reaches the internet, set `sandbox.egress: true` and say in `flow` what it reads and sends out.

## 5. Check

```bash
amoeba-admin check-app csv-to-excel
```

Fix every error and warning before you deploy. Do not deploy with errors: the install refuses the same things.

## 6. Deploy

Ask the user before you deploy: it creates or replaces a running service. Then call `deploy_service`:

| Argument | Value |
|---|---|
| `name` | the app name |
| `source_kind` | `dockerfile` |
| `source` | the `Dockerfile` text |
| `context_b64` | the app folder as a base64 tarball, so the `COPY` lines find the files |
| `port` | `placement.port` |
| `cooldown_seconds` | `placement.cooldown_seconds` |
| `permissions` | the manifest's `permissions` map; omit it to bind the app to the deployer's org and scoped role |
| `allow_internet` | `sandbox.egress` |

If the deploy fails, read `get_build_logs` (build errors) or `get_runtime_logs` (crashes, wrong port), fix the code, check again and deploy with `replace: true`. Repeat until it is ready.

## 7. Read the boot advice and set the cooldown

`deploy_service` answers with a boot profile measured from the first start (`scale_to_zero` in the gateway's advice).

- **"Boot profile: scale-to-zero is appropriate."** The app wakes fast enough. Keep `cooldown_seconds` (300 for most tools).
- **"Boot profile: keep this service always-on (omit cooldown_seconds)."** Waking it would make callers wait; the notes after it say why. Deploy again with `replace: true` and **no** `cooldown_seconds`, so it stays up, remove it from `amoeba.yaml` too, and tell the user why.

## 8. Confirm and hand over

Call `get_service_status`, then call one tool through the gateway (or the `try` request). Tell the user the service name, its URL, who can call it, whether it scales to zero, and that an admin approves its MCP tools once in the console (*Approve current tools*) before agents can call them.

## References

- `references/manifest.md`: the `amoeba.yaml` reference.
- `references/examples/`: three worked examples (an MCP tool in Python, an HTTP API in Node, an MCP tool that needs the internet, in Rust).
- `references/help/`: Amoeba concepts (scale-to-zero, auth, permissions, secrets, resources, Dockerfile tips, overview). amoeba-mcp's `get_amoeba_help` returns the same text.
