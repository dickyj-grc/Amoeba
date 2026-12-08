#!/bin/bash
# Provisions an Amoeba 1-Click image on a fresh Ubuntu 24.04 build VM, for
# every Packer builder in amoeba.pkr.hcl. Expects the uploads from the template:
#   /tmp/amoeba/install.sh                 scripts/install.sh from this checkout
#   /tmp/amoeba/docker-compose.yml         docker-compose.quickstart.yml
#   /var/lib/cloud/scripts/per-instance/001_amoeba, /etc/update-motd.d/99-one-click
#
# Installs Amoeba with `install.sh --no-start`, so the image has Docker and the
# pulled image but no container, data volume or generated secret: each VM
# makes its own on first boot (001_amoeba runs `install.sh --start-only`).
set -euo pipefail
export DEBIAN_FRONTEND=noninteractive

AMOEBA_VERSION="${AMOEBA_VERSION:-0.1}"
apt_opts=(-y -o Dpkg::Options::=--force-confdef -o Dpkg::Options::=--force-confold)

# The base image's own cloud-init run may still hold the apt lock.
cloud-init status --wait > /dev/null 2>&1 || true

# DigitalOcean's img_check fails an image with pending security updates.
apt-get update
apt-get "${apt_opts[@]}" upgrade
apt-get "${apt_opts[@]}" install ufw curl ca-certificates

# Same installer as `curl ... | sudo bash`, with this checkout's compose file.
AMOEBA_VERSION="$AMOEBA_VERSION" \
  AMOEBA_COMPOSE_URL="file:///tmp/amoeba/docker-compose.yml" \
  bash /tmp/amoeba/install.sh --no-start
install -m 0755 /tmp/amoeba/install.sh /opt/amoeba/install.sh

chmod 0755 /var/lib/cloud/scripts/per-instance/001_amoeba /etc/update-motd.d/99-one-click

# Firewall. 8080 is the quick start's console and MCP endpoint, 80 and 443
# the built-in HTTPS after AMOEBA_DOMAIN is set. Docker publishes container
# ports through its own iptables chain, ahead of ufw, so these rules describe
# what is open rather than restrict it; the public setup binds 8080 to
# 127.0.0.1 itself.
ufw default deny incoming
ufw default allow outgoing
ufw limit 22/tcp
ufw allow 80/tcp
ufw allow 443/tcp
ufw allow 8080/tcp
ufw --force enable

rm -rf /tmp/amoeba
