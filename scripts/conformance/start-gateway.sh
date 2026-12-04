#!/usr/bin/env bash
# Start a throwaway Amoeba gateway for the MCP conformance suite: native
# binary, empty catalog, one local user, no Docker. Writes a bearer token
# for that user to <state>/token and the gateway's pid to <state>/amoeba.pid.
#
#   scripts/conformance/start-gateway.sh <bin-dir> <state-dir> [port]
#
# <bin-dir> holds the `amoeba` and `amoeba-admin` binaries (for example
# target/debug). The gateway listens on 127.0.0.1:<port> (default 18064).
set -euo pipefail

bin=${1:?usage: start-gateway.sh <bin-dir> <state-dir> [port]}
state=${2:?usage: start-gateway.sh <bin-dir> <state-dir> [port]}
port=${3:-18064}
bin=$(cd "$bin" && pwd)

mkdir -p "$state/secrets"
state=$(cd "$state" && pwd)
chmod 700 "$state" "$state/secrets"

# No machines and no services: nothing needs Docker, and /readyz skips it.
cat > "$state/services.json" <<'JSON'
{ "version": 1, "machines": {}, "services": {} }
JSON

cat > "$state/config.toml" <<TOML
[server]
bind_addr = "127.0.0.1:$port"

[auth]
mode = "local_jwt"
jwt_secret = "env:AMOEBA_LOCAL_JWT_SECRET"
users_file = "$state/users.json"
revocation_file = "$state/revoked_tokens.json"
TOML

password=$(openssl rand -hex 16)
rm -f "$state/users.json"
"$bin/amoeba-admin" add-user conformance "$password" --roles admin --org default \
  --users-file "$state/users.json" >/dev/null

AMOEBA_LOCAL_JWT_SECRET=$(openssl rand -hex 32) \
AMOEBA_CONFIG="$state/config.toml" \
AMOEBA_SERVICES_FILE="$state/services.json" \
AMOEBA_SECRETS_DIR="$state/secrets" \
AMOEBA_RATE_LIMIT_PER_MINUTE=100000 \
RUST_LOG="${RUST_LOG:-info}" \
  nohup "$bin/amoeba" >"$state/amoeba.log" 2>&1 &
echo $! > "$state/amoeba.pid"

for _ in $(seq 1 60); do
  curl -sf "http://127.0.0.1:$port/healthz" >/dev/null && break
  sleep 1
done
curl -sf "http://127.0.0.1:$port/healthz" >/dev/null || {
  echo "gateway did not start; log follows" >&2
  cat "$state/amoeba.log" >&2
  exit 1
}

# A real sign-in, the same one the console does.
curl -sf "http://127.0.0.1:$port/auth/login" \
  -H 'content-type: application/json' \
  -d "{\"username\":\"conformance\",\"password\":\"$password\"}" \
  | node -e 'let s="";process.stdin.on("data",d=>s+=d).on("end",()=>process.stdout.write(JSON.parse(s).token))' \
  > "$state/token"
chmod 600 "$state/token"
echo "gateway up on 127.0.0.1:$port (pid $(cat "$state/amoeba.pid")), token in $state/token"
