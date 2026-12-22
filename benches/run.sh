#!/usr/bin/env bash
# Amoeba benchmark: the reference MCP "everything" server called directly,
# then through Amoeba installed with the README's quick start. Measures
# ready time, idle and peak memory, latency and throughput on the three MCP
# paths, cold starts, and the memory 21 apps take, all asleep and all awake.
#
#   benches/run.sh
#
# Results go to benches/results/<date>-<host>-<commit>/ (BENCH_OUT): the
# publishable results.md and results.json, and the raw output they come
# from. Run it on a machine with nothing else running for comparable
# numbers; the direct baseline makes results comparable across machines.
#
# Settings:
#   AMOEBA_VERSION   gateway image tag to install (default 0.2)
#   BENCH_COLD_RUNS  cold starts to time (default 10)
#   BENCH_DENSITY    extra apps for the density test (default 20; 0 skips it)
#   BENCH_SETTLE     seconds to wait before each idle measurement (default 30)
#   BENCH_KEEP=1     leave Amoeba running at the end
#   BENCH_OUT        where to write results: a new or empty directory
#   BENCH_STATS_TIMEOUT, BENCH_SAMPLE_PAUSE  see benches/sampler.sh
#
# Like the smoke test, it uses the quick start's names (container `amoeba`,
# volume amoeba_amoeba-data). It refuses to start if a container, network or
# volume it would create already exists, stopped or not (a quick-start
# install, say). At the end it removes only what it can show it created: see
# "What this run owns" below.
#
# Needs: docker (with compose), curl, jq, python3 with venv.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
BENCH="$ROOT/benches"
BASE="http://localhost:8080"
VERSION="${AMOEBA_VERSION:-0.2}"
GATEWAY_IMAGE="ghcr.io/dickyj-grc/amoeba:$VERSION"
EV_IMAGE="amoeba-bench/everything:local"
EV_VERSION="$(sed -n 's/^ARG EVERYTHING_VERSION=//p' "$BENCH/everything/Dockerfile")"
# Set but empty is a mistake, not the default.
COLD_RUNS="${BENCH_COLD_RUNS-10}"
DENSITY="${BENCH_DENSITY-20}"
SETTLE="${BENCH_SETTLE-30}"
# The latency calls bench.py makes per warm run; report.py checks each run made them all.
LATENCY_CALLS="$(sed -n 's/^LATENCY_CALLS = //p' "$BENCH/bench.py" | tr -d '\r')"
COMMIT="$(git -C "$ROOT" rev-parse --short HEAD 2> /dev/null || echo unknown)"
OUT="${BENCH_OUT:-$BENCH/results/$(date -u +%Y-%m-%d)-$(hostname -s)-$COMMIT}"
RAW="$OUT/raw"
VENV="${BENCH_VENV:-${XDG_CACHE_HOME:-$HOME/.cache}/amoeba-bench-venv}"

START=$(date +%s)
step() { printf '\n==> [%4ss] %s\n' "$(($(date +%s) - START))" "$*"; }
die() { printf '\nFAIL: %s\n' "$*" >&2; exit 1; }

# --- Settings, checked before anything is created ------------------------------
whole() { # setting, value, smallest allowed
  [[ "$2" =~ ^(0|[1-9][0-9]{0,5})$ ]] && [ "$2" -ge "$3" ] \
    || die "$1 must be a whole number, at least $3, not '$2'"
}
whole BENCH_COLD_RUNS "$COLD_RUNS" 0
whole BENCH_DENSITY "$DENSITY" 0
whole BENCH_SETTLE "$SETTLE" 0
whole BENCH_STATS_TIMEOUT "${BENCH_STATS_TIMEOUT-15}" 1
whole "LATENCY_CALLS in bench.py" "$LATENCY_CALLS" 1
[[ "${BENCH_SAMPLE_PAUSE-0.5}" =~ ^[0-9]{1,4}(\.[0-9]+)?$ ]] \
  || die "BENCH_SAMPLE_PAUSE must be a number of seconds, like 0.5, not '${BENCH_SAMPLE_PAUSE-}'"

for tool in docker curl jq python3; do
  command -v "$tool" > /dev/null || die "'$tool' is required"
done

# Never write into earlier results: an old results.md next to new raw files
# would be read as this run's. An empty directory is fine.
if [ -e "$OUT" ] && { [ ! -d "$OUT" ] || [ -n "$(ls -A "$OUT")" ]; }; then
  die "BENCH_OUT $OUT already exists and is not empty; set BENCH_OUT to a new or empty directory" \
    "(earlier results are left as they are)"
fi

# The harness that ran: the full commit, and whether benches/ differs from
# it (changed or untracked files, saved results aside). Null when git cannot
# say (not a checkout).
HARNESS_COMMIT=null
HARNESS_DIRTY=null
if FULL="$(git -C "$ROOT" rev-parse HEAD 2> /dev/null)" \
  && CHANGES="$(git -C "$ROOT" status --porcelain --untracked-files=all -- benches ':!benches/results' 2> /dev/null)"; then
  HARNESS_COMMIT="\"$FULL\""
  if [ -z "$CHANGES" ]; then HARNESS_DIRTY=false; else HARNESS_DIRTY=true; fi
fi

# --- Phases and the memory sampler ------------------------------------------
# phases.tsv says when each phase ran and which containers it should see
# running; mem.tsv and rounds.tsv hold the sampler's rounds (sampler.sh).
# report.py keeps only the rounds that lie inside a phase and saw exactly
# its containers.
# shellcheck source=benches/sampler.sh
. "$BENCH/sampler.sh"
mark() { # kind, phase[, containers the phase should see running]
  if [ $# -ge 3 ]; then
    printf '%s\t%s\t%s\t%s\n' "$(date +%s.%N)" "$1" "$2" "$3" >> "$RAW/phases.tsv"
  else
    printf '%s\t%s\t%s\n' "$(date +%s.%N)" "$1" "$2" >> "$RAW/phases.tsv"
  fi
}
quiet() { # name, seconds, containers: let memory settle, then no traffic, for idle memory
  # Memory keeps falling for a while after apps start or stop; the settle
  # phase is marked so the wait shows in phases.tsv but is not measured.
  mark start "settle-$1"; sleep "$SETTLE"; mark end "settle-$1"
  mark start "$1" "$3"; sleep "$2"; mark end "$1"
}
json_list() { # args as a JSON array of strings
  if [ $# -eq 0 ]; then echo '[]'; else printf '%s\n' "$@" | jq -R . | jq -sc .; fi
}

# --- What this run owns, and cleanup ------------------------------------------
# Every app the run installs: the first one and the density copies.
APP_NAMES=(everything)
for i in $(seq -w 1 "$DENSITY"); do
  APP_NAMES+=("ev$i")
done
# Ownership takes evidence, never a name or a time. What run.sh creates
# itself carries the label LABEL=RUN_ID, unique to this run: bench-direct
# (docker run, whose printed ID is kept too) and the gateway's container,
# network and volume (compose, through a labels file). A resource is removed
# only if docker shows that label on it right before: containers and
# networks by ID, the volume by name, the only identity a volume has. The
# apps' containers and networks are the gateway's: they go by uninstalling
# the apps through its API, and only while the gateway is this run's
# container. Anything else is left alone; what could not be removed is
# listed and fails the run.
RUN_ID="$(python3 -c 'import uuid; print(uuid.uuid4().hex)')"
LABEL="amoeba.bench.run"
DIRECT_ID=""
GATEWAY_ID=""
COMPOSE_DIR=""
CLEANUP_PROBLEMS=()
ours() { # kind, ID or name: is it there, carrying this run's label?
  local key='{{index .Labels "'"$LABEL"'"}}'
  [ "$1" = container ] && key='{{index .Config.Labels "'"$LABEL"'"}}'
  [ -n "$2" ] && [ "$(docker "$1" inspect -f "$key" "$2" 2> /dev/null)" = "$RUN_ID" ]
}
labeled() { # kind: what carries this run's label (IDs; names for volumes)
  case "$1" in
    container) docker ps -aq --no-trunc --filter "label=$LABEL=$RUN_ID" ;;
    network) docker network ls -q --no-trunc --filter "label=$LABEL=$RUN_ID" ;;
    volume) docker volume ls -q --filter "label=$LABEL=$RUN_ID" ;;
  esac
}
remove_ours() { # kind, ID or name
  local force=()
  [ "$1" = container ] && force=(-f)
  if ! ours "$1" "$2"; then
    CLEANUP_PROBLEMS+=("$1 $2: not removed, it does not carry this run's label")
    return 1
  fi
  docker "$1" rm "${force[@]}" "$2" > /dev/null 2>&1 && return 0
  CLEANUP_PROBLEMS+=("$1 $2: docker $1 rm failed")
  return 1
}
gateway_ours() { # is the gateway this run's container, and running?
  ours container "$GATEWAY_ID" \
    && [ "$(docker container inspect -f '{{.State.Running}}' "$GATEWAY_ID" 2> /dev/null)" = true ]
}
remove_direct() { # bench-direct, by the run label (docker run may have made it and then failed)
  local id
  for id in $(labeled container); do
    [ "$(docker container inspect -f '{{.Name}}' "$id" 2> /dev/null)" = /bench-direct ] && remove_ours container "$id"
  done
  return 0
}

APPS=()
ADMIN=""
PREFLIGHT_DONE=0
cleanup() {
  local status=$? kind ref app
  set +e
  stop_sampler
  [ "$PREFLIGHT_DONE" = 1 ] || exit "$status"
  [ -z "$COMPOSE_DIR" ] || rm -rf "$COMPOSE_DIR"
  if [ "$status" -ne 0 ] && gateway_ours; then
    printf '\n---- docker logs amoeba (tail) ----\n'
    docker logs --tail 100 "$GATEWAY_ID" 2>&1
  fi
  if [ "${BENCH_KEEP:-0}" = 1 ]; then
    remove_direct
    step "BENCH_KEEP=1: leaving Amoeba running"
  else
    step "cleanup"
    # Apps through our gateway, which removes their containers and networks.
    if [ ${#APPS[@]} -gt 0 ]; then
      if gateway_ours && ADMIN="$(login)" && [ -n "$ADMIN" ]; then
        for app in "${APPS[@]}"; do
          curl -fsS -X DELETE -H "Authorization: Bearer $ADMIN" "$BASE/admin/apps/$app" > /dev/null 2>&1 \
            || CLEANUP_PROBLEMS+=("app $app: uninstalling it through the gateway failed")
        done
      else
        CLEANUP_PROBLEMS+=("apps ${APPS[*]}: not uninstalled, the gateway is not this run's running container")
      fi
      for app in "${APPS[@]}"; do
        docker container inspect "$app" > /dev/null 2>&1 \
          && CLEANUP_PROBLEMS+=("container $app: still there, left as it is")
        docker network inspect "amoeba-app-$app" > /dev/null 2>&1 \
          && CLEANUP_PROBLEMS+=("network amoeba-app-$app: still there, left as it is")
      done
    fi
    # Containers before the networks and the volume they use.
    for kind in container network volume; do
      for ref in $(labeled "$kind"); do
        remove_ours "$kind" "$ref"
      done
    done
    if docker network inspect amoeba-egress > /dev/null 2>&1 && ! ours network amoeba-egress; then
      printf 'Left in place: network amoeba-egress (the gateway makes it when an app needs it and never removes it).\n'
    fi
  fi
  if [ ${#CLEANUP_PROBLEMS[@]} -gt 0 ]; then
    printf '\nFAIL: cleanup left these in place:\n' >&2
    printf '  %s\n' "${CLEANUP_PROBLEMS[@]}" >&2
    [ "$status" -ne 0 ] || status=1
  fi
  [ "$status" -eq 0 ] && [ "${BENCH_KEEP:-0}" != 1 ] && step "done: $OUT/results.md"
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
bench() { # name, containers; writes raw/<name>.json; the other args go to bench.py
  local name="$1" containers="$2"
  shift 2
  mark start "$name" "$containers"
  "$VENV/bin/python" "$BENCH/bench.py" "$@" | tee "$RAW/$name.json"
  mark end "$name"
}
image_json() { # reference, image ID: the ID and registry digests docker reports for it
  jq -n --arg ref "$1" --arg id "$2" --argjson digests "$(docker image inspect -f '{{json .RepoDigests}}' "$2")" \
    '{ref: $ref, image_id: $id, repo_digests: ($digests // [])}'
}

main() {
# --- Preflight -------------------------------------------------------------------
step "preflight"
CONFLICTS=()
check_free() { # kind, name
  docker "$1" inspect "$2" > /dev/null 2>&1 && CONFLICTS+=("$1 $2")
  return 0
}
check_free container amoeba
check_free volume amoeba_amoeba-data
check_free container bench-direct
for app in "${APP_NAMES[@]}"; do
  check_free container "$app"
  check_free network "amoeba-app-$app"
done
# compose may recreate an amoeba-net whose settings differ from its file, so
# that one must be free too. amoeba-egress is the gateway's (made only for an
# app that needs it) and left alone either way.
check_free network amoeba-net
[ ${#CONFLICTS[@]} -eq 0 ] || die "these already exist, stopped or not: ${CONFLICTS[*]}." \
  "The benchmark would use their names and does not touch what it did not create; remove them first" \
  "(a quick-start install: docker compose -p amoeba down; its volume amoeba_amoeba-data holds its data)."
mkdir -p "$RAW"
: > "$RAW/phases.tsv"
: > "$RAW/mem.tsv"
: > "$RAW/rounds.tsv"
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
  --argjson cold_runs "$COLD_RUNS" --argjson density "$DENSITY" --argjson settle "$SETTLE" \
  --argjson calls "$LATENCY_CALLS" --argjson harness_commit "$HARNESS_COMMIT" \
  --argjson harness_dirty "$HARNESS_DIRTY" \
  '{date: $date, commit: $commit, amoeba_version: $version, gateway_image: $image,
    gateway_image_cached: $cached, everything_version: $everything, mcp_client: $mcp,
    host: {cpu: $cpu, cpus: $cpus, memory_mib: ($mem_kb / 1024 | floor), os: $os,
           kernel: $kernel, docker: $docker},
    cold_runs: $cold_runs, density_apps: $density, settle_s: $settle, latency_calls: $calls,
    harness_commit: $harness_commit, harness_dirty: $harness_dirty,
    schema_version: 2}' > "$RAW/run.json"
cat "$RAW/run.json"
start_sampler

# --- 1. Direct baseline ------------------------------------------------------------
step "direct baseline"
DIRECT_ID="$(docker run -d --label "$LABEL=$RUN_ID" --name bench-direct -p 127.0.0.1:13001:3001 "$EV_IMAGE")"
# The server image as the measured container ran it, not as the tag says later.
EV_IMAGE_ID="$(docker container inspect -f '{{.Image}}' "$DIRECT_ID")"
for _ in $(seq 30); do
  curl -s -o /dev/null -X POST http://127.0.0.1:13001/mcp && break
  sleep 1
done
bench direct bench-direct warm http://127.0.0.1:13001/mcp - echo
# By the ID docker run printed: if that container is gone, what answered may not have been ours.
remove_ours container "$DIRECT_ID" \
  || die "bench-direct ($DIRECT_ID) was removed or replaced during the run; the direct baseline is not valid"

# --- 2. Ready in: empty gateway to the first working call ----------------------------
step "ready in: the README one-liner, install the app, first echo"
README_CMD="$(grep -m1 -E '^curl -fsSL https://raw\.githubusercontent\.com/[^ ]*/docker-compose\.quickstart\.yml \| docker compose ' "$ROOT/README.md")" \
  || die "README.md has no quick-start one-liner"
# The README's command, with this run's label added to what compose creates.
COMPOSE_DIR="$(mktemp -d)"
cat > "$COMPOSE_DIR/labels.yml" <<EOF
services:
  amoeba:
    labels:
      $LABEL: "$RUN_ID"
networks:
  amoeba-net:
    labels:
      $LABEL: "$RUN_ID"
volumes:
  amoeba-data:
    labels:
      $LABEL: "$RUN_ID"
EOF
CMD="$(printf '%s' "$README_CMD" | sed -E \
  -e "s#https://raw\.githubusercontent\.com/[^ ]*/docker-compose\.quickstart\.yml#file://$ROOT/docker-compose.quickstart.yml#" \
  -e "s# -f - # -f - -f $COMPOSE_DIR/labels.yml #")"
[[ "$CMD" == *" -f $COMPOSE_DIR/labels.yml "* ]] || die "could not add the run label to the README's compose command"
T0=$(date +%s.%N)
# Rate limits off: the default 600 calls a minute per caller would cap the
# throughput runs (the hub has its own limit, so the app's setting is not enough).
(cd "$COMPOSE_DIR" && AMOEBA_VERSION="$VERSION" AMOEBA_RATE_LIMIT_PER_MINUTE=0 bash -c "set -o pipefail; $CMD")
UP=0
for _ in $(seq 120); do
  curl -fsS "$BASE/readyz" > /dev/null 2>&1 && { UP=1; break; }
  sleep 0.2
done
T_UP=$(date +%s.%N)
[ "$UP" = 1 ] || die "the gateway did not answer /readyz within 24 s; gateway_up_s would be wrong"
# Talk to the gateway only once it is shown to be this run's, on this run's volume.
ID="$(docker container inspect -f '{{.Id}}' amoeba 2> /dev/null)" || ID=""
ours container "$ID" || die "container amoeba is not this run's (no $LABEL=$RUN_ID label); leaving it alone"
GATEWAY_ID="$ID"
ours volume amoeba_amoeba-data || die "volume amoeba_amoeba-data is not this run's (no $LABEL=$RUN_ID label)"
LINE="$(docker logs "$GATEWAY_ID" 2>&1 | grep password | head -1)" || die "no password line in the log"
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
# The images that ran, as their containers report them. The image ID is local; a registry digest exists only
# for an image pulled from a registry.
jq -n --argjson gateway "$(image_json "$GATEWAY_IMAGE" "$(docker container inspect -f '{{.Image}}' "$GATEWAY_ID")")" \
  --argjson everything "$(image_json "$EV_IMAGE" "$EV_IMAGE_ID")" \
  '{gateway: $gateway, everything: $everything}' > "$RAW/images.json"

# --- 3. Idle memory with the app awake, then warm runs on each path -----------------------
step "idle, app awake"
quiet idle-awake 20 "amoeba everything"

step "warm: /v1/everything/mcp (proxy)"
bench proxy "amoeba everything" warm "$BASE/v1/everything/mcp" "$USE" echo
step "warm: /mcp"
bench mcp "amoeba everything" warm "$BASE/mcp" "$USE" everything__echo
step "warm: /mcp/hub"
bench hub "amoeba everything" warm "$BASE/mcp/hub" "$USE" echo --hub everything

# --- 4. Idle with the app asleep, and cold starts ---------------------------------------
step "let the app sleep (cooldown 10 s)"
ADMIN="$(login)"
set_cooldown everything 10
wait_state everything '.runtime.running == false' 90
quiet idle-asleep 20 amoeba

step "cold starts x$COLD_RUNS"
: > "$RAW/cold.jsonl"
for i in $(seq "$COLD_RUNS"); do
  ADMIN="$(login)"
  wait_state everything '.runtime.running == false' 90
  "$VENV/bin/python" "$BENCH/bench.py" cold "$BASE/v1/everything/mcp" "$USE" echo | tee -a "$RAW/cold.jsonl"
done

# --- 5. Density: many apps asleep, then all awake ---------------------------------------
AWAKE=()
if [ "$DENSITY" -gt 0 ]; then
  step "density: install $DENSITY apps"
  NAMES=("${APP_NAMES[@]:1}")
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
  # Every installed app: the first one and the copies.
  ALL=(everything "${NAMES[@]}")
  quiet density-asleep 20 amoeba
  step "density: wake all ${#ALL[@]} apps"
  ADMIN="$(login)"
  for name in "${ALL[@]}"; do
    set_cooldown "$name" 3600
  done
  USE="$(use_token)"
  PIDS=()
  for name in "${ALL[@]}"; do
    "$VENV/bin/python" "$BENCH/bench.py" cold "$BASE/v1/$name/mcp" "$USE" echo > /dev/null &
    PIDS+=($!)
  done
  for pid in "${PIDS[@]}"; do
    wait "$pid" || die "an app did not wake"
  done
  for name in "${ALL[@]}"; do
    wait_state "$name" '.runtime.running == true' 60
  done
  quiet density-awake 20 "amoeba ${ALL[*]}"
  # Ask again after the phase: an app that fell asleep during it makes the
  # run invalid (report.py reads density.json, by name), and its missing
  # container rejects the rounds it misses.
  ADMIN="$(login)"
  for name in "${ALL[@]}"; do
    app_status "$name" | jq -e '.runtime.running == true' > /dev/null 2>&1 && AWAKE+=("$name")
  done
  jq -n --argjson installed "$(json_list "${ALL[@]}")" --argjson awake "$(json_list "${AWAKE[@]}")" \
    '{installed: $installed, awake_verified: $awake}' | tee "$RAW/density.json"
fi

stop_sampler
step "report"
# The report is written even when the run is not valid, so its reasons can
# be read; then the run fails.
REPORT_STATUS=0
"$VENV/bin/python" "$BENCH/report.py" "$OUT" || REPORT_STATUS=$?
if [ "$DENSITY" -gt 0 ] && [ "${#AWAKE[@]}" -ne "${#ALL[@]}" ]; then
  die "density: only ${#AWAKE[@]} of ${#ALL[@]} apps were still awake after the awake phase; the results are not valid"
fi
[ "$REPORT_STATUS" -eq 0 ] || die "report.py exited $REPORT_STATUS: the results are not valid (see $OUT/results.md)"
}

main "$@"
