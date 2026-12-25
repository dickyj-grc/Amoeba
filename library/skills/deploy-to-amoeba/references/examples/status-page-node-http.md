# Example: an incident status API in Node

The request: "an endpoint our status page can read, where on-call can post the current incident". People and a web page call it, so an HTTP API.

## Scaffold

```bash
amoeba-admin new-app incident-status --kind http --lang node
cd incident-status
```

## Code

The container's filesystem is read-only and the app is stopped when idle, so state in memory is lost on scale-to-zero. Keep the state somewhere durable: here, an `amoeba-db` table the app reaches through the gateway (list it in `calls`), or an app data folder (`data:` in the manifest).

Routes in `server.js`:

- `GET /status` answers `{"state": "ok" | "degraded" | "down", "message": "...", "updated": "<iso time>"}`.
- `PUT /status` sets it from a JSON body. Read the body as in the MCP template's `POST /mcp` handler.

Test both in `server.test.js` with `fetch`.

## Manifest

The method maps to the operation, so the permission map separates readers from writers:

```yaml
permissions:
  read: [admin, viewer, mcp:incident-status]   # GET /status
  update: [admin, oncall]                      # PUT /status
interface:
  type: http
  path: /
  summary: "GET /status for the current incident; PUT /status (on-call) to change it."
  try:
    method: GET
    path: /status
```

## Check, deploy, cooldown

```bash
npm test && amoeba-admin check-app .
```

Deploy with `cooldown_seconds: 300`. A status page polls: if it polls more often than every five minutes the app never sleeps, which is fine, and the boot profile for a Node built-ins server says scale-to-zero is appropriate.
