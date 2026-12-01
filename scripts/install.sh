#!/bin/bash
# One-shot Amoeba install for an Ubuntu (or Debian) VM: installs Docker if it
# is missing and starts Amoeba: the quick start (gateway + web console on
# :8080), or with AMOEBA_DOMAIN the public setup with built-in HTTPS on 443.
#
#   curl -fsSL https://raw.githubusercontent.com/dickyj-grc/Amoeba/main/scripts/install.sh | sudo bash
#
# Works as cloud-init user data too (paste this file as the user data, with any
# AMOEBA_* overrides exported near the top). Safe to run again: it re-pulls the
# image and recreates the container only if something changed; state stays in
# the amoeba-data volume.
#
# Environment:
#   AMOEBA_VERSION  image tag of ghcr.io/dickyj-grc/amoeba (default: 0.1, the
#                   newest 0.1.x release; "latest" follows main)
#   AMOEBA_DOMAIN   optional public DNS name pointing at this VM: serves HTTPS
#                   for it with a Let's Encrypt certificate (ports 80 and 443)
#   AMOEBA_ACME_EMAIL optional contact for Let's Encrypt
#   AMOEBA_DIR      where the compose file and .env live (default: /opt/amoeba)
set -euo pipefail

AMOEBA_VERSION="${AMOEBA_VERSION:-0.1}"
AMOEBA_DOMAIN="${AMOEBA_DOMAIN:-}"
AMOEBA_ACME_EMAIL="${AMOEBA_ACME_EMAIL:-}"
AMOEBA_DIR="${AMOEBA_DIR:-/opt/amoeba}"
if [ -n "$AMOEBA_DOMAIN" ]; then
  COMPOSE_URL="https://raw.githubusercontent.com/dickyj-grc/Amoeba/main/docker-compose.public.yml"
else
  COMPOSE_URL="https://raw.githubusercontent.com/dickyj-grc/Amoeba/main/docker-compose.quickstart.yml"
fi

log() { printf 'amoeba-install: %s\n' "$*" >&2; }
die() { log "error: $*"; exit 1; }

if [ "$(id -u)" -ne 0 ]; then
  die "run as root (e.g. curl -fsSL ... | sudo bash)"
fi
[[ "$AMOEBA_VERSION" =~ ^[A-Za-z0-9._-]+$ ]] || die "invalid AMOEBA_VERSION: $AMOEBA_VERSION"
[[ -z "$AMOEBA_ACME_EMAIL" || "$AMOEBA_ACME_EMAIL" =~ ^[^[:space:]@]+@[^[:space:]@]+$ ]] || die "invalid AMOEBA_ACME_EMAIL"
[[ -z "$AMOEBA_DOMAIN" || "$AMOEBA_DOMAIN" =~ ^[A-Za-z0-9.-]+$ ]] || die "invalid AMOEBA_DOMAIN: $AMOEBA_DOMAIN"

export DEBIAN_FRONTEND=noninteractive

# --- Docker (skipped when docker and the compose plugin already work) ---
if ! command -v docker > /dev/null 2>&1 || ! docker compose version > /dev/null 2>&1; then
  log "installing Docker"
  # shellcheck disable=SC1091
  . /etc/os-release
  case "${ID:-}" in
    ubuntu | debian) ;;
    *) die "automatic Docker install supports Ubuntu and Debian; install Docker yourself and re-run" ;;
  esac
  apt-get update
  apt-get install -y ca-certificates curl
  install -m 0755 -d /etc/apt/keyrings
  curl -fsSL "https://download.docker.com/linux/${ID}/gpg" -o /etc/apt/keyrings/docker.asc
  chmod a+r /etc/apt/keyrings/docker.asc
  echo "deb [arch=$(dpkg --print-architecture) signed-by=/etc/apt/keyrings/docker.asc] https://download.docker.com/linux/${ID} ${VERSION_CODENAME} stable" \
    > /etc/apt/sources.list.d/docker.list
  apt-get update
  apt-get install -y docker-ce docker-ce-cli containerd.io docker-buildx-plugin docker-compose-plugin
fi
systemctl enable --now docker > /dev/null 2>&1 || true
command -v curl > /dev/null 2>&1 || { apt-get update && apt-get install -y curl; }

# --- Compose file and settings ---
install -m 0755 -d "$AMOEBA_DIR"
tmp="$(mktemp)"
trap 'rm -f "$tmp"' EXIT
log "downloading $COMPOSE_URL"
curl -fsSL --retry 5 --retry-delay 3 -o "$tmp" "$COMPOSE_URL"
# The compose files read the image tag from AMOEBA_VERSION (in .env below).
install -m 0644 "$tmp" "$AMOEBA_DIR/docker-compose.yml"

# .env next to the compose file, so later `docker compose` commands in
# $AMOEBA_DIR (logs, pull, up) see the same settings.
umask 077
cat > "$AMOEBA_DIR/.env" <<EOF
AMOEBA_VERSION=${AMOEBA_VERSION}
AMOEBA_DOMAIN=${AMOEBA_DOMAIN}
AMOEBA_ACME_EMAIL=${AMOEBA_ACME_EMAIL}
EOF
umask 022
export AMOEBA_VERSION AMOEBA_DOMAIN AMOEBA_ACME_EMAIL

# --- Start ---
compose=(docker compose -p amoeba --project-directory "$AMOEBA_DIR" -f "$AMOEBA_DIR/docker-compose.yml")
log "starting Amoeba ${AMOEBA_VERSION}"
"${compose[@]}" pull
"${compose[@]}" up -d

ready=""
for _ in $(seq 1 60); do
  # /healthz on newer images; the web console at / on older ones.
  if curl -fsS -o /dev/null http://127.0.0.1:8080/healthz 2> /dev/null \
    || curl -fsS -o /dev/null http://127.0.0.1:8080/ 2> /dev/null; then
    ready=1
    break
  fi
  sleep 2
done
if [ -z "$ready" ]; then
  log "Amoeba did not answer on :8080 yet; check: docker logs amoeba"
  exit 1
fi

if [ -n "$AMOEBA_DOMAIN" ]; then
  log "Amoeba is up at https://${AMOEBA_DOMAIN} (the certificate arrives within a minute or two once DNS points here)"
  log "connector URL for ChatGPT or Claude: https://${AMOEBA_DOMAIN}/mcp/hub"
else
  log "Amoeba is up on http://<this-host>:8080"
fi
log "sign in as 'admin'; password: sudo docker exec amoeba cat /etc/amoeba/admin-password"
log "manage with: cd $AMOEBA_DIR && docker compose -p amoeba ps|logs|pull|up -d"
