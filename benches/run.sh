#!/usr/bin/env bash
# Amoeba benchmark: the reference MCP "everything" server called directly,
# then through Amoeba installed with the README's quick start. Measures
# ready time, idle and peak memory, latency and throughput on the three MCP
# paths, cold starts, and the memory 20 sleeping apps take.
#
#   benches/run.sh
#
# Results go to benches/results/<date>-<host>-<commit>/ (BENCH_OUT): the
# publishable results.md and results.json, and the raw output they come
# from. Run it on a machine with nothing else running for comparable
# numbers; the direct baseline makes results comparable across machines.
#
# Settings:
#   AMOEBA_VERSION   gateway image tag to install (default 0.1)
#   BENCH_COLD_RUNS  cold starts to time (default 10)
#   BENCH_DENSITY    apps for the density test (default 20; 0 skips it)
#   BENCH_KEEP=1     leave Amoeba running at the end
#   BENCH_OUT        where to write results
#
# Like the smoke test, it uses the quick start's names (container `amoeba`,
# volume amoeba_amoeba-data), so it refuses to run next to a quick-start
# install, and removes what it made at the end.
#
# Needs: docker (with compose), curl, jq, python3 with venv.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
BENCH="$ROOT/benches"
BASE="http://localhost:8080"
VERSION="${AMOEBA_VERSION:-0.1}"
GATEWAY_IMAGE="ghcr.io/dickyj-grc/amoeba:$VERSION"
EV_IMAGE="amoeba-bench/everything:local"
EV_VERSION="$(sed -n 's/^ARG EVERYTHING_VERSION=//p' "$BENCH/everything/Dockerfile")"
COLD_RUNS="${BENCH_COLD_RUNS:-10}"
DENSITY="${BENCH_DENSITY:-20}"
COMMIT="$(git -C "$ROOT" rev-parse --short HEAD 2> /dev/null || echo unknown)"
OUT="${BENCH_OUT:-$BENCH/results/$(date -u +%Y-%m-%d)-$(hostname -s)-$COMMIT}"
RAW="$OUT/raw"
VENV="${BENCH_VENV:-${XDG_CACHE_HOME:-$HOME/.cache}/amoeba-bench-venv}"

START=$(date +%s)
step() { printf '\n==> [%4ss] %s\n' "$(($(date +%s) - START))" "$*"; }
die() { printf '\nFAIL: %s\n' "$*" >&2; exit 1; }
for tool in docker curl jq python3; do
  command -v "$tool" > /dev/null || die "'$tool' is required"
done

# --- Phases and the memory sampler ------------------------------------------
# phases.tsv says when each phase ran; mem.tsv samples every container about
# once a second. report.py joins them.
mark() { printf '%s\t%s\t%s\n' "$(date +%s.%N)" "$1" "$2" >> "$RAW/phases.tsv"; }
quiet() { # name, seconds: no traffic, for idle memory
  mark start "$1"; sleep "$2"; mark end "$1"
}
SAMPLER=""
start_sampler() {
  (
    while :; do
      now="$(date +%s.%N)"
      docker stats --no-stream --format '{{.Name}}\t{{.MemUsage}}' 2> /dev/null \
        | sed "s/^/$now\t/" >> "$RAW/mem.tsv"
      sleep 0.5
    done
  ) &
  SAMPLER=$!
}

# --- Cleanup ------------------------------------------------------------------
APPS=()
ADMIN=""
PREFLIGHT_DONE=0
cleanup() {
  local status=$?
  set +e
  [ -n "$SAMPLER" ] && kill "$SAMPLER" 2> /dev/null
  docker rm -f bench-direct > /dev/null 2>&1
  [ "$PREFLIGHT_DONE" = 1 ] || exit "$status"
  if [ "$status" -ne 0 ]; then
    printf '\n---- docker logs amoeba (tail) ----\n'
    docker logs --tail 100 amoeba 2>&1
  fi
  if [ "${BENCH_KEEP:-0}" = 1 ]; then
    step "BENCH_KEEP=1: leaving Amoeba running"
    exit "$status"
  fi
  step "cleanup"
  for app in "${APPS[@]}"; do
    [ -n "$ADMIN" ] && curl -fsS -X DELETE -H "Authorization: Bearer $ADMIN" "$BASE/admin/apps/$app" > /dev/null 2>&1
    docker rm -f "$app" > /dev/null 2>&1
    docker network rm "amoeba-app-$app" > /dev/null 2>&1
  done
  docker rm -f amoeba > /dev/null 2>&1
  docker volume rm amoeba_amoeba-data > /dev/null 2>&1
  [ "$NET_EXISTED" = 0 ] && docker network rm amoeba-net > /dev/null 2>&1
  [ "$EGRESS_EXISTED" = 0 ] && docker network rm amoeba-egress > /dev/null 2>&1
  [ "$status" -eq 0 ] && step "done: $OUT/results.md"
  exit "$status"
}

# --- Gateway helpers ----------------------------------------------------------
PASSWORD=""
login() { # prints an admin console token (they last an hour, so ask often)
  curl -fsS -X POST "$BASE/auth/login" -H 'Content-Type: application/json' \
    -d "$(jq -n --arg p "$PASSWORD" '{username: "admin", password: $p}')" | jq -r .token
}
use_token() { # a "Use apps" token, as an AI client would hold
  curl -fsS -X POST "$BASE/auth/mcp-token" -H "Authorization: Bearer $(login)" \
    -H 'Content-Type: application/json' \
    -d '{"kind": "use", "ttl_seconds": 7200, "label": "benchmark"}' | jq -r .token
}
app_status() {
  curl -fsS -H "Authorization: Bearer $ADMIN" "$BASE/admin/apps/$1"
}
install_app() { # name, cooldown seconds
  local name="$1" dir
  dir="$(mktemp -d)"
  sed -e "s/^name: everything$/name: $name/" -e "s/mcp:everything/mcp:$name/" \
    -e "s/^  cooldown_seconds: .*/  cooldown_seconds: $2/" \
    "$BENCH/everything/amoeba.yaml" > "$dir/amoeba.yaml"
  python3 -c 'import sys, zipfile; z = zipfile.ZipFile(sys.argv[1], "w"); z.write(sys.argv[2], "amoeba.yaml"); z.close()' \
    "$dir/package.zip" "$dir/amoeba.yaml"
  APPS+=("$name")
  curl -fsS -X POST "$BASE/admin/apps" -H "Authorization: Bearer $ADMIN" \
    -F "package=@$dir/package.zip" > /dev/null
  rm -rf "$dir"
}
wait_state() { # name, jq filter that must be true, seconds
  local _
  for _ in $(seq "$3"); do
    app_status "$1" | jq -e "$2" > /dev/null 2>&1 && return 0
    sleep 1
  done
  die "$1: '$2' not true after $3 s: $(app_status "$1" | jq -c '{state: .state, runtime: .runtime}')"
}
set_cooldown() { # name, seconds
  curl -fsS -X PATCH "$BASE/admin/apps/$1/settings" -H "Authorization: Bearer $ADMIN" \
    -H 'Content-Type: application/json' -d "{\"cooldown_seconds\": $2}" > /dev/null
}
bench() { # writes raw/<name>.json; args after the name go to bench.py
  local name="$1"
  shift
  mark start "$name"
  "$VENV/bin/python" "$BENCH/bench.py" "$@" | tee "$RAW/$name.json"
  mark end "$name"
}

main() {
# --- Preflight -------------------------------------------------------------------
step "preflight"
docker container inspect amoeba > /dev/null 2>&1 \
  && die "a container named 'amoeba' exists; stop your quick start first (docker compose -p amoeba down)"
docker volume inspect amoeba_amoeba-data > /dev/null 2>&1 \
  && die "volume amoeba_amoeba-data exists (a quick-start install's data); not touching it"
NET_EXISTED=0
docker network inspect amoeba-net > /dev/null 2>&1 && NET_EXISTED=1
EGRESS_EXISTED=0
docker network inspect amoeba-egress > /dev/null 2>&1 && EGRESS_EXISTED=1
mkdir -p "$RAW"
: > "$RAW/phases.tsv"
: > "$RAW/mem.tsv"
trap cleanup EXIT
PREFLIGHT_DONE=1

step "load client ($VENV)"
[ -x "$VENV/bin/python" ] || python3 -m venv "$VENV"
"$VENV/bin/pip" install -q --upgrade pip 'mcp==2.3.0'
MCP_VERSION="$("$VENV/bin/python" -c 'import importlib.metadata as m; print(m.version("mcp"))')"

step "build the everything server image ($EV_VERSION)"
docker build -q -t "$EV_IMAGE" --build-arg "EVERYTHING_VERSION=$EV_VERSION" "$BENCH/everything" > /dev/null

GATEWAY_CACHED=false
docker image inspect "$GATEWAY_IMAGE" > /dev/null 2>&1 && GATEWAY_CACHED=true
jq -n \
  --arg date "$(date -u +%Y-%m-%dT%H:%M:%SZ)" --arg commit "$COMMIT" \
  --arg version "$VERSION" --arg image "$GATEWAY_IMAGE" --argjson cached "$GATEWAY_CACHED" \
  --arg everything "$EV_VERSION" --arg mcp "$MCP_VERSION" \
  --arg cpu "$(grep -m1 'model name' /proc/cpuinfo 2> /dev/null | cut -d: -f2- | sed 's/^ //')" \
  --argjson cpus "$(nproc)" \
  --argjson mem_kb "$(awk '/MemTotal/ {print $2}' /proc/meminfo)" \
  --arg os "$(. /etc/os-release 2> /dev/null && echo "$PRETTY_NAME")" \
  --arg kernel "$(uname -r)" --arg docker "$(docker version -f '{{.Server.Version}}')" \
  --argjson cold_runs "$COLD_RUNS" --argjson density "$DENSITY" \
  '{date: $date, commit: $commit, amoeba_version: $version, gateway_image: $image,
    gateway_image_cached: $cached, everything_version: $everything, mcp_client: $mcp,
    host: {cpu: $cpu, cpus: $cpus, memory_mb: ($mem_kb / 1024 | floor), os: $os,
           kernel: $kernel, docker: $docker},
    cold_runs: $cold_runs, density_apps: $density}' > "$RAW/run.json"
cat "$RAW/run.json"
start_sampler

# --- 1. Direct baseline ------------------------------------------------------------
step "direct baseline"
docker run -d --name bench-direct -p 127.0.0.1:13001:3001 "$EV_IMAGE" > /dev/null
for _ in $(seq 30); do
  curl -s -o /dev/null -X POST http://127.0.0.1:13001/mcp && break
  sleep 1
done
bench direct warm http://127.0.0.1:13001/mcp - echo
docker rm -f bench-direct > /dev/null

# --- 2. Ready in: empty gateway to the first working call ----------------------------
step "ready in: the README one-liner, install the app, first echo"
README_CMD="$(grep -m1 -E '^curl -fsSL https://raw\.githubusercontent\.com/[^ ]*/docker-compose\.quickstart\.yml \| docker compose ' "$ROOT/README.md")" \
  || die "README.md has no quick-start one-liner"
CMD="$(printf '%s' "$README_CMD" | sed -E "s#https://raw\.githubusercontent\.com/[^ ]*/docker-compose\.quickstart\.yml#file://$ROOT/docker-compose.quickstart.yml#")"
T0=$(date +%s.%N)
# Rate limits off: the default 600 calls a minute per caller would cap the
# throughput runs (the hub has its own limit, so the app's setting is not enough).
(cd "$(mktemp -d)" && AMOEBA_VERSION="$VERSION" AMOEBA_RATE_LIMIT_PER_MINUTE=0 bash -c "set -o pipefail; $CMD")
for _ in $(seq 120); do
  curl -fsS "$BASE/readyz" > /dev/null 2>&1 && break
  sleep 0.2
done
T_UP=$(date +%s.%N)
LINE="$(docker logs amoeba 2>&1 | grep password | head -1)" || die "no password line in the log"
PASSWORD="$(printf '%s' "$LINE" | sed -E 's/\x1b\[[0-9;]*m//g; s/.*with password ([A-Za-z0-9]+).*/\1/')"
ADMIN="$(login)"
install_app everything 3600
wait_state everything '.state.state == "ready"' 120
USE="$(use_token)"
"$VENV/bin/python" "$BENCH/bench.py" cold "$BASE/v1/everything/mcp" "$USE" echo > /dev/null
T_READY=$(date +%s.%N)
jq -n --argjson t0 "$T0" --argjson up "$T_UP" --argjson ready "$T_READY" \
  '{gateway_up_s: (($up - $t0) * 10 | round / 10), ready_in_s: (($ready - $t0) * 10 | round / 10)}' \
  | tee "$RAW/ready.json"

# --- 3. Idle memory with the app awake, then warm runs on each path -----------------------
step "idle, app awake"
quiet idle-awake 20

step "warm: /v1/everything/mcp (proxy)"
bench proxy warm "$BASE/v1/everything/mcp" "$USE" echo
step "warm: /mcp"
bench mcp warm "$BASE/mcp" "$USE" everything__echo
step "warm: /mcp/hub"
bench hub warm "$BASE/mcp/hub" "$USE" echo --hub everything

# --- 4. Idle with the app asleep, and cold starts ---------------------------------------
step "let the app sleep (cooldown 10 s)"
ADMIN="$(login)"
set_cooldown everything 10
wait_state everything '.runtime.running == false' 90
quiet idle-asleep 20

step "cold starts x$COLD_RUNS"
: > "$RAW/cold.jsonl"
for i in $(seq "$COLD_RUNS"); do
  ADMIN="$(login)"
  wait_state everything '.runtime.running == false' 90
  "$VENV/bin/python" "$BENCH/bench.py" cold "$BASE/v1/everything/mcp" "$USE" echo | tee -a "$RAW/cold.jsonl"
done

# --- 5. Density: many apps asleep, then all awake ---------------------------------------
if [ "$DENSITY" -gt 0 ]; then
  step "density: install $DENSITY apps"
  NAMES=()
  for i in $(seq -w 1 "$DENSITY"); do
    NAMES+=("ev$i")
  done
  for name in "${NAMES[@]}"; do
    ADMIN="$(login)"
    install_app "$name" 10
    wait_state "$name" '.state.state == "ready"' 120
  done
  step "density: wait until all $DENSITY are asleep"
  ADMIN="$(login)"
  # Amoeba stops idle apps one at a time, so allow a few seconds each.
  for name in "${NAMES[@]}"; do
    wait_state "$name" '.runtime.running == false' $((120 + 10 * DENSITY))
  done
  wait_state everything '.runtime.running == false' 90
  quiet density-asleep 20
  step "density: wake all $DENSITY"
  for name in "${NAMES[@]}"; do
    set_cooldown "$name" 3600
  done
  USE="$(use_token)"
  PIDS=()
  for name in "${NAMES[@]}"; do
    "$VENV/bin/python" "$BENCH/bench.py" cold "$BASE/v1/$name/mcp" "$USE" echo > /dev/null &
    PIDS+=($!)
  done
  for pid in "${PIDS[@]}"; do
    wait "$pid" || die "an app did not wake"
  done
  quiet density-awake 20
fi

kill "$SAMPLER" 2> /dev/null || true
SAMPLER=""
step "report"
"$VENV/bin/python" "$BENCH/report.py" "$OUT"
}

main "$@"
