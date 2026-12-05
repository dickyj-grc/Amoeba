#!/usr/bin/env bash
# Quick-start smoke test: run the README's one-line install exactly as a user
# would, then sign in, install a library app and call one of its tools
# through POST /mcp. The first call is a cold start: it starts the app.
#
#   scripts/smoke-quickstart.sh            # builds the gateway image first
#   SMOKE_SKIP_BUILD=1 scripts/smoke-quickstart.sh
#
# It tests this checkout, not the published image:
#   - the gateway image is built from here and tagged
#     ghcr.io/dickyj-grc/amoeba:$SMOKE_TAG (default "smoke"), and the
#     one-liner gets AMOEBA_VERSION=$SMOKE_TAG, the README's own pin. Compose
#     pulls only missing images, and this tag exists only locally.
#   - the one-liner is read from README.md and only its URL is swapped for
#     file://<checkout>/docker-compose.quickstart.yml.
#
# It uses the names the quick start uses (container `amoeba`, project
# `amoeba`, network `amoeba-net`), so it refuses to run next to an existing
# quick-start install. At the end it removes what it made: the containers,
# the data volume, the networks and images it created (an image or network
# that was there before is kept). SMOKE_KEEP=1 leaves everything running.
#
# Needs: docker (with compose), curl, jq.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
TAG="${SMOKE_TAG:-smoke}"
IMAGE="ghcr.io/dickyj-grc/amoeba:$TAG"
BASE="${SMOKE_BASE_URL:-http://localhost:8080}"
APP_ID="lightpanda-mcp"            # library entry
APP="${SMOKE_APP:-smoke-lightpanda}"  # installed under its own name
APP_IMAGE="lightpanda/browser:latest"
PAGE_URL="${SMOKE_PAGE_URL:-https://example.com/}"
EXPECT="${SMOKE_EXPECT:-iana.org/}"

START=$(date +%s)
step() { printf '\n==> [%3ss] %s\n' "$(( $(date +%s) - START ))" "$*"; }
die() { printf '\nFAIL: %s\n' "$*" >&2; exit 1; }
for tool in docker curl jq; do
  command -v "$tool" > /dev/null || die "'$tool' is required"
done

TOKEN=""
PASSED=0
PREFLIGHT_DONE=0
cleanup() {
  local status=$?
  set +e
  [ "$PREFLIGHT_DONE" = 1 ] || exit "$status"
  if [ "$status" -ne 0 ] || [ "$PASSED" != 1 ]; then
    printf '\n---- docker logs amoeba ----\n'
    docker logs --tail 300 amoeba 2>&1
    printf '\n---- docker logs %s ----\n' "$APP"
    docker logs --tail 200 "$APP" 2>&1
    printf '\n---- docker ps -a ----\n'
    docker ps -a --filter name=amoeba --filter "name=$APP"
  fi
  if [ "${SMOKE_KEEP:-0}" = 1 ]; then
    step "SMOKE_KEEP=1: leaving everything running"
    exit "$status"
  fi
  step "cleanup"
  # Uninstall through the gateway first, as a user would; then make sure.
  if [ -n "$TOKEN" ]; then
    curl -fsS -X DELETE -H "Authorization: Bearer $TOKEN" "$BASE/admin/apps/$APP" > /dev/null
  fi
  docker rm -f "$APP" amoeba > /dev/null 2>&1
  docker network rm "amoeba-app-$APP" > /dev/null 2>&1
  docker volume rm amoeba_amoeba-data > /dev/null 2>&1
  [ "$NET_EXISTED" = 0 ] && docker network rm amoeba-net > /dev/null 2>&1
  [ "$EGRESS_EXISTED" = 0 ] && docker network rm amoeba-egress > /dev/null 2>&1
  [ "$APP_IMAGE_EXISTED" = 0 ] && docker image rm "$APP_IMAGE" > /dev/null 2>&1
  [ "$IMAGE_EXISTED" = 0 ] && [ "${SMOKE_KEEP_IMAGE:-0}" = 0 ] && docker image rm "$IMAGE" > /dev/null 2>&1
  if [ "$status" -eq 0 ] && [ "$PASSED" = 1 ]; then
    step "PASS"
  else
    [ "$status" -eq 0 ] && status=1
    step "FAILED (exit $status)"
  fi
  exit "$status"
}

# Everything runs inside main, so bash parses the whole script before it
# starts, and only a run that reaches the end counts as passed.
main() {
# --- Preflight: never touch an install that is not ours -------------------
step "preflight"
if docker container inspect amoeba > /dev/null 2>&1; then
  die "a container named 'amoeba' exists; stop your quick start first (docker compose -p amoeba down)"
fi
if docker container inspect "$APP" > /dev/null 2>&1; then
  die "a container named '$APP' exists"
fi
if docker volume inspect amoeba_amoeba-data > /dev/null 2>&1; then
  die "volume amoeba_amoeba-data exists (a quick-start install's data); not touching it"
fi
NET_EXISTED=0
docker network inspect amoeba-net > /dev/null 2>&1 && NET_EXISTED=1
# The gateway makes amoeba-egress for apps with internet access.
EGRESS_EXISTED=0
docker network inspect amoeba-egress > /dev/null 2>&1 && EGRESS_EXISTED=1
APP_IMAGE_EXISTED=0
if docker image inspect "$APP_IMAGE" > /dev/null 2>&1; then
  APP_IMAGE_EXISTED=1
  # Amoeba does not pull an image it already has, so an old local copy is
  # what runs. CI starts with none.
  echo "note: using the local $APP_IMAGE from $(docker image inspect -f '{{.Created}}' "$APP_IMAGE"); docker pull it if the app fails to start"
fi
IMAGE_EXISTED=0
docker image inspect "$IMAGE" > /dev/null 2>&1 && IMAGE_EXISTED=1
trap cleanup EXIT
PREFLIGHT_DONE=1

# --- Build the gateway image from this checkout ---------------------------
if [ "${SMOKE_SKIP_BUILD:-0}" = 1 ]; then
  docker image inspect "$IMAGE" > /dev/null 2>&1 || die "SMOKE_SKIP_BUILD=1 but $IMAGE does not exist"
  IMAGE_EXISTED=1  # built by the caller; the caller removes it
else
  step "build $IMAGE"
  docker build -t "$IMAGE" "$ROOT"
fi

# --- The README one-liner ------------------------------------------------
step "run the README one-liner"
README_CMD="$(grep -m1 -E '^curl -fsSL https://raw\.githubusercontent\.com/[^ ]*/docker-compose\.quickstart\.yml \| docker compose ' "$ROOT/README.md")" \
  || die "README.md has no quick-start one-liner (curl ... docker-compose.quickstart.yml | docker compose ...)"
CMD="$(printf '%s' "$README_CMD" | sed -E "s#https://raw\.githubusercontent\.com/[^ ]*/docker-compose\.quickstart\.yml#file://$ROOT/docker-compose.quickstart.yml#")"
echo "README:  $README_CMD"
echo "running: AMOEBA_VERSION=$TAG $CMD"
(cd "$(mktemp -d)" && AMOEBA_VERSION="$TAG" bash -c "set -o pipefail; $CMD")
[ "$(docker inspect -f '{{.Config.Image}}' amoeba)" = "$IMAGE" ] || die "container amoeba does not run $IMAGE"

# --- Up and ready ---------------------------------------------------------
wait_for() { # path, seconds
  local _
  for _ in $(seq "$2"); do
    curl -fsS "$BASE$1" > /dev/null 2>&1 && return 0
    sleep 1
  done
  curl -sS "$BASE$1" || true
  die "$1 did not answer 200 within $2 s"
}
step "wait for /healthz and /readyz"
wait_for /healthz 60
wait_for /readyz 60
curl -fsS "$BASE/readyz"; echo

# --- Admin password, the way the README says -------------------------------
step "read the admin password (docker logs amoeba 2>&1 | grep password)"
LINE="$(docker logs amoeba 2>&1 | grep password | head -1)" || die "no password line in the log"
PASSWORD="$(printf '%s' "$LINE" | sed -E 's/\x1b\[[0-9;]*m//g; s/.*with password ([A-Za-z0-9]+).*/\1/')"
[ "${#PASSWORD}" -ge 12 ] || die "could not read the password from: $LINE"

login() {
  curl -fsS -X POST "$BASE/auth/login" -H 'Content-Type: application/json' \
    -d "$(jq -n --arg p "$PASSWORD" '{username: "admin", password: $p}')" | jq -r .token
}
step "sign in (POST /auth/login)"
TOKEN="$(login)"
if [ -z "$TOKEN" ] || [ "$TOKEN" = null ]; then die "login returned no token"; fi

# --- Install a library app ------------------------------------------------
step "install $APP_ID from the library as $APP"
curl -fsS -X POST "$BASE/admin/library/$APP_ID/install" \
  -H "Authorization: Bearer $TOKEN" -H 'Content-Type: application/json' \
  -d "$(jq -n --arg n "$APP" '{name: $n}')" | jq -c '{name, version, state}'

app_status() {
  curl -fsS -H "Authorization: Bearer $TOKEN" "$BASE/admin/apps/$APP"
}
# Install pulls the image, starts the app once and pins its tools; the
# console shows "ready" when that is done.
step "wait until $APP is ready"
for _ in $(seq 120); do
  [ "$(app_status | jq -r .state.state)" = ready ] && break
  sleep 2
done
app_status | jq -c '{state: .state.state, running: .runtime.running}'
[ "$(app_status | jq -r .state.state)" = ready ] || die "$APP did not become ready"

# A real first call comes after the app went idle and slept. Shorten the
# idle time to 10 s (an admin setting, as in the console) and let it sleep.
step "let $APP sleep (cooldown 10 s)"
curl -fsS -X PATCH "$BASE/admin/apps/$APP/settings" \
  -H "Authorization: Bearer $TOKEN" -H 'Content-Type: application/json' \
  -d '{"cooldown_seconds": 10}' > /dev/null
for _ in $(seq 30); do
  [ "$(app_status | jq -r .runtime.running)" = false ] && break
  sleep 2
done
[ "$(app_status | jq -r .runtime.running)" = false ] || die "$APP did not go to sleep"

# A "Use apps" token keeps all of its user's roles, admin included, so it
# reaches apps that grant admin; the admin API refuses it by its kind. The
# admin still grants itself the app's own role, as in the console's Users
# page, so the token reaches the app without relying on admin. New roles end
# existing personal tokens, so sign in again before making one.
step "grant admin the role mcp:$APP and sign in again"
curl -fsS -X PATCH "$BASE/admin/users/admin" \
  -H "Authorization: Bearer $TOKEN" -H 'Content-Type: application/json' \
  -d "$(jq -n --arg r "mcp:$APP" '{roles: ["admin", $r]}')" > /dev/null
TOKEN="$(login)"

step "make a Use apps token (POST /auth/mcp-token, kind use)"
USE="$(curl -fsS -X POST "$BASE/auth/mcp-token" \
  -H "Authorization: Bearer $TOKEN" -H 'Content-Type: application/json' \
  -d '{"kind": "use", "ttl_seconds": 3600, "label": "quickstart smoke test"}')"
echo "$USE" | jq -c '{kind, roles, label}'
USE_TOKEN="$(echo "$USE" | jq -r .token)"
echo "$USE" | jq -e --arg r "mcp:$APP" '.kind == "use" and (.roles | index($r))' > /dev/null \
  || die "the use token does not carry mcp:$APP"
step "the use token cannot reach the admin API"
CODE="$(curl -s -o /dev/null -w '%{http_code}' -H "Authorization: Bearer $USE_TOKEN" "$BASE/admin/apps/$APP")"
[ "$CODE" = 403 ] || die "a use token got $CODE from the admin API, want 403"

# --- MCP through /mcp, as Claude would ---------------------------------------
RPC_ID=0
mcp() { # method, params-json
  RPC_ID=$((RPC_ID + 1))
  curl -sS -X POST "$BASE/mcp" --max-time 150 \
    -H "Authorization: Bearer $USE_TOKEN" -H 'Content-Type: application/json' \
    -H 'Accept: application/json, text/event-stream' \
    -d "$(jq -n --arg m "$1" --argjson p "$2" --argjson id "$RPC_ID" '{jsonrpc: "2.0", id: $id, method: $m, params: $p}')"
}

step "initialize"
mcp initialize '{"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "quickstart-smoke", "version": "1"}}' \
  | jq -e '.result.serverInfo.name == "amoeba"' > /dev/null || die "initialize failed"

state() {
  local s
  s="$(docker container inspect -f '{{.State.Status}}' "$APP" 2> /dev/null | tr -d '[:space:]')" || true
  echo "${s:-not created}"
}
echo "app container before the first call: $(state)"

# The first tools/list wakes the sleeping app: the cold start. An app that
# could not answer is listed as an HTTP tool with the error, and that result
# is cached for about a minute, so retry for a few minutes.
step "tools/list (cold start: the app starts now)"
COLD=$(date +%s)
TOOLS=""
for attempt in $(seq 20); do
  LIST="$(mcp tools/list '{}')"
  TOOLS="$(echo "$LIST" | jq -r --arg p "${APP}__" '.result.tools[]?.name | select(startswith($p))')"
  [ -n "$TOOLS" ] && break
  echo "  attempt $attempt: no ${APP}__ tools yet: $(echo "$LIST" | jq -c --arg a "$APP" '[.result.tools[]? | select(.name == $a) | .description] // .error' | cut -c1-700)"
  sleep 15
done
[ -n "$TOOLS" ] || die "no ${APP}__ tools after $(( $(date +%s) - COLD )) s"
echo "cold start to tool list: $(( $(date +%s) - COLD )) s; app container: $(state)"
echo "$TOOLS" | sed 's/^/  /'

# Lightpanda's markdown tool opens a URL and returns the page as markdown.
TOOL="${APP}__markdown"
echo "$TOOLS" | grep -qx "$TOOL" || die "$TOOL is not listed"
echo "$LIST" | jq -c --arg t "$TOOL" '.result.tools[] | select(.name == $t) | .inputSchema'

step "tools/call $TOOL {url: $PAGE_URL}"
RESULT=""
for attempt in $(seq 5); do
  RESULT="$(mcp tools/call "$(jq -n --arg t "$TOOL" --arg u "$PAGE_URL" '{name: $t, arguments: {url: $u}}')")"
  echo "$RESULT" | jq -e '.result' > /dev/null && break
  # -32001: the app is still starting; retry like a client would.
  echo "  attempt $attempt: $(echo "$RESULT" | jq -c .error | cut -c1-300)"
  sleep 10
done
echo "$RESULT" | jq -e '.result.isError != true' > /dev/null || die "tool call failed: $(echo "$RESULT" | cut -c1-500)"
TEXT="$(echo "$RESULT" | jq -r '[.result.content[]? | select(.type == "text") | .text] | join("\n")')"
printf '%s\n' "$TEXT" | head -15 | sed 's/^/  | /'
printf '%s' "$TEXT" | grep -q "$EXPECT" || die "the tool output does not contain '$EXPECT'"
echo "tool output contains '$EXPECT'"
PASSED=1
}

main "$@"
