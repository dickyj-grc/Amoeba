#!/usr/bin/env bash
# Runs library apps in the sandbox, the way a user would install them.
#
#   scripts/check-library-app.sh <id> [<id>...]
#
# For the given apps (folders under library/), it:
#   1. runs the manifest checker (`amoeba-admin check-app`), unless --no-checker;
#   2. builds the gateway image from this checkout, unless --image is given;
#   3. starts the gateway like the quick start (its own container and data
#      volume, the Docker socket, AMOEBA_BOOTSTRAP=1, AMOEBA_SELF_CONTAINER);
#   4. signs in as admin and installs each app from the library, with dummy
#      values for required settings and secrets;
#   5. sends the app's interface.try request through /v1/<id>/..., retrying
#      while the app is being prepared, and passes when the answer is not a
#      5xx and the container is still running.
# Apps whose image is over the size limit are skipped with a notice.
# Everything it created is removed at the end; nothing else is touched.
#
# Options:
#   --image <ref>    use this gateway image instead of building one
#   --no-checker     skip step 1 (CI runs the checker as its own step)
#   --keep           leave the gateway and apps running for a look around
#
# Environment:
#   AMOEBA_CHECK_PORT         host port for the gateway (default 18080)
#   AMOEBA_CHECK_MAX_IMAGE_MB skip images larger than this, compressed (2048)
#   AMOEBA_CHECK_TIMEOUT      seconds to wait for an app to answer (300)
#
# Needs docker, curl and jq; cargo for the checker.
set -euo pipefail

cd "$(dirname "$0")/.."

PORT="${AMOEBA_CHECK_PORT:-18080}"
MAX_MB="${AMOEBA_CHECK_MAX_IMAGE_MB:-2048}"
TIMEOUT="${AMOEBA_CHECK_TIMEOUT:-300}"
GATEWAY="amoeba-libcheck"
VOLUME="amoeba-libcheck-data"
NETWORK="amoeba-net"
BUILT_IMAGE="amoeba-library-check:local"
BASE="http://127.0.0.1:${PORT}"

image=""
run_checker=1
keep=0
apps=()
while [ $# -gt 0 ]; do
  case "$1" in
    --image) image="$2"; shift 2 ;;
    --no-checker) run_checker=0; shift ;;
    --keep) keep=1; shift ;;
    -h|--help) sed -n '2,30p' "$0"; exit 0 ;;
    -*) echo "unknown option $1" >&2; exit 2 ;;
    *) apps+=("$1"); shift ;;
  esac
done
[ ${#apps[@]} -gt 0 ] || { echo "usage: $0 [--image REF] [--no-checker] [--keep] <id>..." >&2; exit 2; }
for tool in docker curl jq; do
  command -v "$tool" >/dev/null || { echo "$tool is required" >&2; exit 2; }
done

notice() {
  if [ "${GITHUB_ACTIONS:-}" = true ]; then echo "::notice::$*"; else echo "NOTICE: $*"; fi
}
fail_msg() {
  if [ "${GITHUB_ACTIONS:-}" = true ]; then echo "::error::$*"; else echo "FAIL: $*"; fi
}

# --- What exists before we start, so cleanup removes only what we made. ---
exists_container() { docker container inspect "$1" >/dev/null 2>&1; }
exists_network() { docker network inspect "$1" >/dev/null 2>&1; }
exists_volume() { docker volume inspect "$1" >/dev/null 2>&1; }
exists_image() { docker image inspect "$1" >/dev/null 2>&1; }

if exists_container "$GATEWAY"; then
  echo "a container named $GATEWAY already exists; remove it first" >&2
  exit 2
fi
if exists_volume "$VOLUME"; then
  echo "a volume named $VOLUME already exists; remove it first" >&2
  exit 2
fi
had_network=0; exists_network "$NETWORK" && had_network=1
had_egress=0; exists_network amoeba-egress && had_egress=1
built=0
installed=()
pulled=()

cleanup() {
  local code=$?
  if [ "$keep" = 1 ]; then
    echo "--keep: gateway at $BASE (container $GATEWAY, volume $VOLUME) left running"
    exit "$code"
  fi
  echo "--- cleaning up"
  for id in "${installed[@]+"${installed[@]}"}"; do
    curl -s -o /dev/null -X DELETE -H "Authorization: Bearer ${TOKEN:-}" "$BASE/admin/apps/$id" || true
    # Uninstall removes the app's container and network; make sure.
    if exists_container "$id" && [ -n "$(docker container inspect -f '{{index .Config.Labels "amoeba.spec"}}' "$id" 2>/dev/null)" ]; then
      docker rm -f -v "$id" >/dev/null 2>&1 || true
    fi
    if exists_network "amoeba-app-$id"; then docker network rm "amoeba-app-$id" >/dev/null 2>&1 || true; fi
  done
  if exists_container "$GATEWAY"; then docker rm -f -v "$GATEWAY" >/dev/null 2>&1 || true; fi
  if exists_volume "$VOLUME"; then docker volume rm "$VOLUME" >/dev/null 2>&1 || true; fi
  if [ "$had_egress" = 0 ] && exists_network amoeba-egress; then
    docker network rm amoeba-egress >/dev/null 2>&1 || true
  fi
  if [ "$had_network" = 0 ] && exists_network "$NETWORK"; then
    docker network rm "$NETWORK" >/dev/null 2>&1 || true
  fi
  for img in "${pulled[@]+"${pulled[@]}"}"; do
    docker image rm "$img" >/dev/null 2>&1 || true
  done
  if [ "$built" = 1 ]; then docker image rm "$BUILT_IMAGE" >/dev/null 2>&1 || true; fi
  exit "$code"
}
trap cleanup EXIT

# --- 1. Manifest checker ---
if [ "$run_checker" = 1 ]; then
  echo "--- checking manifests"
  dirs=()
  for id in "${apps[@]}"; do dirs+=("library/$id"); done
  cargo run -q --bin amoeba-admin -- check-app "${dirs[@]}"
fi

# --- 2. Gateway image ---
if [ -z "$image" ]; then
  echo "--- building the gateway image ($BUILT_IMAGE)"
  exists_image "$BUILT_IMAGE" || built=1
  docker build -t "$BUILT_IMAGE" .
  image="$BUILT_IMAGE"
fi

# --- 3. Start it like the quick start ---
echo "--- starting the gateway on $BASE"
[ "$had_network" = 1 ] || docker network create "$NETWORK" >/dev/null
docker volume create "$VOLUME" >/dev/null
docker run -d --name "$GATEWAY" \
  -p "127.0.0.1:${PORT}:8080" \
  -v "$VOLUME:/etc/amoeba" \
  -v /var/run/docker.sock:/var/run/docker.sock \
  -e AMOEBA_BOOTSTRAP=1 \
  -e AMOEBA_SELF_CONTAINER="$GATEWAY" \
  -e RUST_LOG=info \
  --network "$NETWORK" \
  "$image" >/dev/null
for _ in $(seq 1 60); do
  curl -fs "$BASE/healthz" >/dev/null 2>&1 && break
  sleep 1
done
curl -fs "$BASE/healthz" >/dev/null || { docker logs "$GATEWAY" | tail -50; echo "gateway did not start" >&2; exit 1; }

# --- 4. Sign in ---
password=""
for _ in $(seq 1 20); do
  password="$(docker exec "$GATEWAY" cat /etc/amoeba/admin-password 2>/dev/null || true)"
  [ -n "$password" ] && break
  sleep 1
done
TOKEN="$(jq -n --arg p "$password" '{username: "admin", password: $p}' \
  | curl -fs -H 'content-type: application/json' -d @- "$BASE/auth/login" | jq -r .token || true)"
if [ -z "$TOKEN" ] || [ "$TOKEN" = null ]; then echo "could not sign in as admin" >&2; exit 1; fi
auth=(-H "Authorization: Bearer $TOKEN")

# Compressed size of an image in MB, for this machine's platform, or empty
# when the registry cannot tell.
image_mb() {
  local arch
  arch="$(docker version -f '{{.Server.Arch}}' 2>/dev/null || echo amd64)"
  docker manifest inspect -v "$1" 2>/dev/null | jq --arg arch "$arch" '
    (if type == "array"
      then ((map(select(.Descriptor.platform.os == "linux" and .Descriptor.platform.architecture == $arch)) + .)[0])
      else . end)
    | ((.SchemaV2Manifest // .OCIManifest).layers // []) | map(.size) | add // 0
    | (. / 1048576 | floor)' 2>/dev/null || true
}

show_failure() {
  local id="$1"
  echo "--- GET /admin/apps/$id"
  curl -s "${auth[@]}" "$BASE/admin/apps/$id" | jq . 2>/dev/null || true
  echo "--- docker logs $id"
  docker logs --tail 200 "$id" 2>&1 || true
  echo "--- gateway log (last 40 lines)"
  docker logs --tail 40 "$GATEWAY" 2>&1 || true
}

# --- 5. Each app ---
failed=()
passed=()
skipped=()
for id in "${apps[@]}"; do
  echo "=== $id"
  entry="$(curl -fs "${auth[@]}" "$BASE/admin/library/$id" || true)"
  if [ -z "$entry" ]; then
    fail_msg "$id is not in the gateway's library (missing index entry?)"
    failed+=("$id"); continue
  fi
  if exists_container "$id"; then
    notice "$id: a container named $id already exists on this machine; skipping so it is not touched"
    skipped+=("$id"); continue
  fi

  app_image="$(jq -r '.image // empty' <<<"$entry")"
  if [ -n "$app_image" ] && ! exists_image "$app_image"; then
    mb="$(image_mb "$app_image")"
    if [ -n "$mb" ] && [ "$mb" -gt "$MAX_MB" ]; then
      notice "$id: image $app_image is ${mb} MB compressed, over the ${MAX_MB} MB limit; not run in CI. Run scripts/check-library-app.sh $id locally."
      skipped+=("$id"); continue
    fi
    [ -n "$mb" ] && echo "image $app_image: ${mb} MB compressed"
    pulled+=("$app_image")
  fi

  # Dummy values: the first option, a number for numbers, false for booleans.
  body="$(jq --arg id "$id" '{
      name: $id,
      replace: true,
      env: (.env | with_entries(select(.value.required))
        | map_values(if .options then .options[0]
                     elif .type == "boolean" then "false"
                     elif .type == "number" or .type == "integer" then "1"
                     else "dummy" end)),
      secrets: (.secrets | with_entries(select(.value.required)) | map_values("dummy-value"))
    }' <<<"$entry")"
  install_out="$(mktemp)"
  status="$(curl -s -o "$install_out" -w '%{http_code}' --max-time 900 "${auth[@]}" \
    -H 'content-type: application/json' -d "$body" "$BASE/admin/library/$id/install" || true)"
  status="${status:-000}"
  installed+=("$id")
  if [ "${status:0:1}" != 2 ]; then
    fail_msg "$id: install answered $status: $(head -c 500 "$install_out")"
    rm -f "$install_out"; show_failure "$id"; failed+=("$id"); continue
  fi
  rm -f "$install_out"

  method="$(jq -r '.interface.try.method // "GET"' <<<"$entry")"
  path="$(jq -r '.interface.try.path // .interface.path // "/"' <<<"$entry")"
  try_body="$(jq -c '.interface.try.body // empty' <<<"$entry")"
  answer_file="$(mktemp)"
  args=(-s -o "$answer_file" -w '%{http_code}' --max-time 120 -X "$method" "${auth[@]}"
        -H 'Accept: application/json, text/event-stream')
  [ -n "$try_body" ] && args+=(-H 'content-type: application/json' --data "$try_body")
  echo "try: $method /v1/$id$path"
  deadline=$(( $(date +%s) + TIMEOUT ))
  code=000
  while :; do
    code="$(curl "${args[@]}" "$BASE/v1/$id$path" || true)"
    code="${code:-000}"
    # 503 while the image pulls and the app starts; 000 if the request timed out.
    if [ "$code" != 503 ] && [ "$code" != 000 ]; then break; fi
    [ "$(date +%s)" -lt "$deadline" ] || break
    sleep 5
  done
  answer="$(head -c 300 "$answer_file" 2>/dev/null || true)"
  rm -f "$answer_file"

  state="$(docker container inspect -f '{{.State.Status}} restarts={{.RestartCount}} oom={{.State.OOMKilled}}' "$id" 2>/dev/null || echo missing)"
  echo "answer: $code; container: $state"
  if [ "$code" = 000 ] || [ "$code" -ge 500 ]; then
    fail_msg "$id: the try request answered $code: $answer"
    show_failure "$id"; failed+=("$id"); continue
  fi
  case "$state" in
    running*) ;;
    *) fail_msg "$id: container is not running ($state)"; show_failure "$id"; failed+=("$id"); continue ;;
  esac
  passed+=("$id")
done

echo
echo "passed:  ${passed[*]:-none}"
echo "skipped: ${skipped[*]:-none}"
echo "failed:  ${failed[*]:-none}"
[ ${#failed[@]} -eq 0 ]
