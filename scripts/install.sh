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
# Options (through a pipe: `| sudo bash -s -- --no-start`):
#   --no-start    install Docker, write the compose file and .env and pull the
#                 image, but start nothing: no container, volume or secret
#                 exists afterwards. The 1-Click VM images are built this way
#                 (packaging/marketplace).
#   --start-only  start what an earlier --no-start left in AMOEBA_DIR, with no
#                 Docker install, download or pull. The container generates
#                 its signing secret and admin password on this first start
#                 (the 1-Click images' first boot).
#
# Environment:
#   AMOEBA_VERSION  image tag of ghcr.io/dickyj-grc/amoeba (default: 0.1, the
#                   newest 0.2.x release; "latest" follows main)
#   AMOEBA_DOMAIN   optional public DNS name pointing at this VM: serves HTTPS
#                   for it with a Let's Encrypt certificate (ports 80 and 443)
#   AMOEBA_ACME_EMAIL optional contact for Let's Encrypt
#   AMOEBA_DIR      where the compose file and .env live (default: /opt/amoeba)
#   AMOEBA_COMPOSE_URL optional compose file to use instead of the quick-start
#                   or public one from main (file:// works)
set -euo pipefail

MODE=install
for arg in "$@"; do
  case "$arg" in
    --no-start) MODE=no-start ;;
    --start-only) MODE=start-only ;;
    *)
      printf 'amoeba-install: error: unknown option: %s\n' "$arg" >&2
      exit 2
      ;;
  esac
done

AMOEBA_VERSION="${AMOEBA_VERSION:-0.2}"
AMOEBA_DOMAIN="${AMOEBA_DOMAIN:-}"
AMOEBA_ACME_EMAIL="${AMOEBA_ACME_EMAIL:-}"
AMOEBA_DIR="${AMOEBA_DIR:-/opt/amoeba}"
if [ -n "${AMOEBA_COMPOSE_URL:-}" ]; then
  COMPOSE_URL="$AMOEBA_COMPOSE_URL"
elif [ -n "$AMOEBA_DOMAIN" ]; then
  COMPOSE_URL="https://raw.githubusercontent.com/dickyj-grc/Amoeba/main/docker-compose.public.yml"
else
  COMPOSE_URL="https://raw.githubusercontent.com/dickyj-grc/Amoeba/main/docker-compose.quickstart.yml"
fi
compose=(docker compose -p amoeba --project-directory "$AMOEBA_DIR" -f "$AMOEBA_DIR/docker-compose.yml")

log() { printf 'amoeba-install: %s\n' "$*" >&2; }
die() {
  log "error: $*"
  exit 1
}

if [ "$(id -u)" -ne 0 ]; then
  die "run as root (e.g. curl -fsSL ... | sudo bash)"
fi

# Docker, the compose file and .env, and the image; starts nothing.
install_files() {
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
  # $AMOEBA_DIR (logs, pull, up) see the same settings. No secrets go here:
  # the container generates its own on first start, in the amoeba-data volume.
  umask 077
  cat > "$AMOEBA_DIR/.env" << EOF
AMOEBA_VERSION=${AMOEBA_VERSION}
AMOEBA_DOMAIN=${AMOEBA_DOMAIN}
AMOEBA_ACME_EMAIL=${AMOEBA_ACME_EMAIL}
EOF
  umask 022
  export AMOEBA_VERSION AMOEBA_DOMAIN AMOEBA_ACME_EMAIL

  log "pulling Amoeba ${AMOEBA_VERSION}"
  "${compose[@]}" pull
}

case "$MODE" in
  install) install_files ;;
  no-start)
    install_files
    # Nothing started: no container, volume, network or generated secret yet.
    log "installed in $AMOEBA_DIR without starting it; start with --start-only"
    exit 0
    ;;
  start-only)
    [ -f "$AMOEBA_DIR/docker-compose.yml" ] || die "$AMOEBA_DIR/docker-compose.yml is missing; run without --start-only first"
    # Only for the message below; compose reads the whole .env itself.
    AMOEBA_DOMAIN="$(sed -n 's/^AMOEBA_DOMAIN=//p' "$AMOEBA_DIR/.env" 2> /dev/null || true)"
    systemctl enable --now docker > /dev/null 2>&1 || true
    ;;
esac

# --- Start ---
log "starting Amoeba"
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
# An older image has no such command, and nothing to save.
if docker exec amoeba test -s /etc/amoeba-key/key 2> /dev/null; then
  log "save the encryption key in your password manager (a backup's keys need it): sudo docker exec amoeba amoeba-admin encryption-key"
fi
log "manage with: cd $AMOEBA_DIR && docker compose -p amoeba ps|logs|pull|up -d"
