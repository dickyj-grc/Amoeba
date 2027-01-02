# An agent deploys an app with amoeba-mcp

An AI agent builds and deploys a small HTTP app through `amoeba-mcp` using a scoped **Deploy** token. One role can call the app through the gateway, another role is refused, and the deployer token sees only its own app and cannot open user administration.

The commands take about a minute, plus the Python base image pull and your reading. The people and app name are made up.

**You need** Docker with Compose, `git`, `curl`, `jq`, `openssl`, `tar` and `base64`, on Linux, macOS or WSL. Port 8080 and the container name `amoeba` must be free: use a machine without an Amoeba quick start. Run every step in the same terminal.

## 1. Get the files

```bash
git clone --depth 1 https://github.com/dickyj-grc/Amoeba.git
cd Amoeba
```

## 2. Start Amoeba

The first command makes random passwords. The second starts the quick start with [`compose.override.yml`](compose.override.yml) on top, which adds a [`config.toml`](config.toml) that turns on the ledger behind the Activity page.

```bash
RECIPE=examples/recipes/agent-deploy
(umask 077 && cat > "$RECIPE/.env" <<EOF
AMOEBA_LOCAL_JWT_SECRET=$(openssl rand -hex 32)
RECIPE_USER_PASSWORD=$(openssl rand -hex 16)
EOF
)
set -a && . "$RECIPE/.env" && set +a

docker compose -p amoeba-recipe -f docker-compose.quickstart.yml \
  -f "$RECIPE/compose.override.yml" up -d --wait
```

## 3. Sign in as the admin and add the people

The first start created `admin` with a random password, kept in the container. Next, create three users in `default`: Raka (`deployer`), Sari (`analyst`) and Hadi (`viewer`). Raka gets a **Deploy** token (only the `deployer` role), while Sari and Hadi get **Use apps** tokens.

```bash
URL=http://localhost:8080
sign_in() {
  curl -fsS "$URL/auth/login" -H "Content-Type: application/json" \
    -d "{\"username\": \"$1\", \"password\": \"$2\"}" | jq -r .token
}
ADMIN=$(sign_in admin "$(docker exec amoeba cat /etc/amoeba/admin-password)")

add_user() {
  curl -fsS -o /dev/null -w "$1: %{http_code}\n" "$URL/admin/users" \
    -H "Authorization: Bearer $ADMIN" -H "Content-Type: application/json" \
    -d "{\"username\": \"$1\", \"password\": \"$RECIPE_USER_PASSWORD\", \"roles\": [\"$2\"], \"org_id\": \"default\"}"
}
mint_token() {
  curl -fsS "$URL/auth/mcp-token" -H "Content-Type: application/json" \
    -H "Authorization: Bearer $(sign_in "$1" "$RECIPE_USER_PASSWORD")" \
    -d "{\"kind\": \"$2\", \"ttl_seconds\": 86400, \"label\": \"recipe\"}" | jq -r .token
}
add_user raka deployer
add_user sari analyst
add_user hadi viewer
RAKA=$(mint_token raka deploy)
SARI=$(mint_token sari use)
HADI=$(mint_token hadi use)
```

```text
raka: 201
sari: 201
hadi: 201
```

## 4. Scaffold a small app

`amoeba-admin new-app` generates a minimal Python HTTP app (`invoice-check`) using only the standard library, with `GET /hello` and `GET /healthz`. Pack its folder as a base64 tarball so `deploy_service` can build the `Dockerfile`.

```bash
docker exec amoeba amoeba-admin new-app invoice-check --kind http --lang python --dir /tmp/invoice-check > /dev/null
DOCKERFILE=$(docker exec amoeba cat /tmp/invoice-check/Dockerfile)
CONTEXT_B64=$(docker exec amoeba tar -C /tmp/invoice-check -cf - . | base64 | tr -d '\n')
```

## 5. Deploy the app through amoeba-mcp

`amoeba-mcp` speaks MCP (JSON-RPC 2.0) over stdio. Here we run its published image on `amoeba-net` with Raka's **Deploy** token, keep stdin open through a FIFO until both replies arrive, and call `deploy_service` with `permissions` allowing only `deployer` and `analyst` to read.

```bash
WORK=$(mktemp -d)
mkfifo "$WORK/in"
{
  printf '%s\n' '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"recipe","version":"1"}}}'
  printf '%s\n' '{"jsonrpc":"2.0","method":"notifications/initialized"}'
  jq -cn --arg df "$DOCKERFILE" --arg ctx "$CONTEXT_B64" '{
    jsonrpc: "2.0", id: 2, method: "tools/call",
    params: {
      name: "deploy_service",
      arguments: {
        name: "invoice-check",
        source_kind: "dockerfile",
        source: $df,
        context_b64: $ctx,
        port: 8080,
        cooldown_seconds: 300,
        tenant: "default",
        permissions: {read: ["deployer", "analyst"]},
        readiness_timeout_secs: 300
      }
    }
  }'
} > "$WORK/msgs"

AMOEBA_TOKEN="$RAKA" docker run -i --rm --network amoeba-net \
  -v /var/run/docker.sock:/var/run/docker.sock \
  -e AMOEBA_URL=http://amoeba:8080 -e AMOEBA_TOKEN -e AMOEBA_ORG=default \
  ghcr.io/dickyj-grc/amoeba-mcp:0.2 < "$WORK/in" > "$WORK/out" 2> "$WORK/err" &
MCP_PID=$!
exec 3> "$WORK/in"
cat "$WORK/msgs" >&3
for _ in $(seq 1 150); do
  [ "$(grep -c '^{' "$WORK/out" || true)" -ge 2 ] && break
  kill -0 "$MCP_PID" 2>/dev/null || break
  sleep 2
done
exec 3>&-
wait "$MCP_PID" || true

[ -s "$WORK/out" ] || { cat "$WORK/err" >&2; exit 1; }
jq -r 'select(.id == 2) | if .error then error(.error.message) elif .result.isError then error(.result.content[0].text) else (.result.content[0].text | split("\n")[0]) end' "$WORK/out"
```

```text
Service 'invoice-check' is deployed and ready.
```

This AI client config is optional. To let Claude Desktop or Claude Code run `amoeba-mcp` for you with the same **Deploy** token, add this entry to `.mcp.json` (or Claude Desktop's config):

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

## 6. Call the app as each role

Sari (`analyst`) is in the app's `read` permission and gets a greeting. Hadi (`viewer`) is not and is refused with `403`.

```bash
curl -fsS "$URL/v1/invoice-check/hello?name=Sari" \
  -H "Authorization: Bearer $SARI" | jq -r .message
curl -sS -o /dev/null -w "hadi: %{http_code}\n" \
  "$URL/v1/invoice-check/hello?name=Hadi" \
  -H "Authorization: Bearer $HADI"
```

```text
Hello, Sari!
hadi: 403
```

## 7. Check deployer limits

Raka's **Deploy** token lists only the app Raka deployed, and cannot open user administration.

```bash
curl -fsS "$URL/admin/apps" -H "Authorization: Bearer $RAKA" | jq -c .apps
curl -sS -o /dev/null -w "users: %{http_code}\n" \
  "$URL/admin/users" -H "Authorization: Bearer $RAKA"
```

```text
["invoice-check"]
users: 403
```

## 8. Clean up

This removes the deployed app, the gateway, the built image and all temporary files.

```bash
curl -fsS -X DELETE "$URL/admin/apps/invoice-check" -H "Authorization: Bearer $RAKA"
docker compose -p amoeba-recipe -f docker-compose.quickstart.yml \
  -f "$RECIPE/compose.override.yml" down -v
docker rmi -f amoeba/invoice-check:latest
rm -rf "$WORK" "$RECIPE/.env"
```

## Next steps

- Read [amoeba-mcp](../../../docs/mcp-server.md) for all tools (`get_build_logs`, `get_runtime_logs`, `update_policy`, `delete_service`) and how to install the binary.
- Copy the [deploy-to-amoeba skill](../../../library/skills/deploy-to-amoeba/SKILL.md) into your AI client so it scaffolds, checks and deploys apps in one loop.
- For people outside this machine, put Amoeba [on a domain with HTTPS](../../../docs/install.md#on-a-public-domain-with-https).
