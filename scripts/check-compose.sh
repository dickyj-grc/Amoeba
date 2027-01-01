#!/usr/bin/env bash
# Validates every Compose file and every documented combination with
# `docker compose config`, so a broken file or overlay fails in CI instead of
# on someone's server. Values are placeholders: nothing is started.
# Usage: scripts/check-compose.sh   (from the repository root)
set -euo pipefail

export AMOEBA_LOCAL_JWT_SECRET=ci-placeholder-secret-0123456789abcdef
export AMOEBA_METRICS_TOKEN=ci-placeholder-metrics-token
export AMOEBA_DOMAIN=mcp.example.com
export TUNNEL_TOKEN=ci-placeholder
export CONTROL_PLANE_API_KEY=ci-placeholder
export CONTROL_PLANE_TUNNEL_ID=tunnel_ci
export RECIPE_DB_PASSWORD=ci-placeholder RECIPE_READER_PASSWORD=ci-placeholder

fail=0
check() {
  local label="$1"; shift
  if out=$(docker compose -p amoeba-ci "$@" config -q 2>&1); then
    echo "ok    $label"
  else
    echo "FAIL  $label"; echo "$out" | sed 's/^/      /'; fail=1
  fi
}

check "docker-compose.yml" -f docker-compose.yml
check "+ dev" -f docker-compose.yml -f docker-compose.dev.yml
check "+ e2e" -f docker-compose.yml -f docker-compose.e2e.yml
check "+ observability" -f docker-compose.yml -f examples/observability/docker-compose.observability.yml
check "quickstart" -f docker-compose.quickstart.yml
check "quickstart + hardened" -f docker-compose.quickstart.yml -f docker-compose.hardened.yml
AMOEBA_SOCKET_PROXY_PREFIX=10.99.7 \
  check "public + hardened (another range)" -f docker-compose.public.yml -f docker-compose.hardened.yml
check "quickstart + tunnel (cloudflare)" -f docker-compose.quickstart.yml -f docker-compose.tunnel.yml --profile cloudflare
check "quickstart + tunnel (openai)" -f docker-compose.quickstart.yml -f docker-compose.tunnel.yml --profile openai
check "public" -f docker-compose.public.yml
for f in examples/recipes/*/compose.override.yml; do
  check "quickstart + $f" -f docker-compose.quickstart.yml -f "$f"
done
for f in examples/app-packages/*/compose.yaml; do
  check "$f" -f "$f"
done

# Prometheus has no login, so only the gateway and Grafana may reach it: it
# must sit on the observability network alone (#93).
nets=$(docker compose -p amoeba-ci -f docker-compose.yml \
  -f examples/observability/docker-compose.observability.yml config --format json \
  | python3 -c 'import json,sys; print(",".join(sorted(json.load(sys.stdin)["services"]["prometheus"]["networks"])))')
if [ "$nets" = "observability" ]; then
  echo "ok    prometheus is only on the observability network"
else
  echo "FAIL  prometheus networks: $nets (want only observability)"; fail=1
fi

exit $fail
