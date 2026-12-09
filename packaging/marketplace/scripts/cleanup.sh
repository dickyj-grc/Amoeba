#!/bin/bash
# Last provisioning step before the snapshot, after DigitalOcean's
# marketplace-partners cleanup.sh: nothing of the build VM (SSH keys, host
# keys, history, logs, cloud-init state, apt caches) may reach the image.
# img_check.py then checks the result.
set -euo pipefail
export DEBIAN_FRONTEND=noninteractive

# DigitalOcean's droplet agent (web console) and metrics agent. The template
# asks DigitalOcean for neither (droplet_agent, monitoring); this removes them
# if they came anyway, since the Marketplace validator fails an image with
# /opt/digitalocean. Names are those DigitalOcean's installers use
# (repos-droplet.digitalocean.com/install.sh and
# repos.insights.digitalocean.com/install.sh). None exist on other providers.
systemctl disable --now droplet-agent-install-retry.timer > /dev/null 2>&1 || true
# dpkg-query lists the packages it knows and exits 1 if any name is unknown.
agents=$(dpkg-query -W -f='${db:Status-Status} ${Package}\n' droplet-agent droplet-agent-keyring do-agent 2> /dev/null |
  awk '$1 != "not-installed" { print $2 }' || true)
if [ -n "$agents" ]; then
  # shellcheck disable=SC2086 # one word per package
  apt-get -y purge $agents
fi
rm -rf /opt/digitalocean /var/lib/digitalocean/droplet-agent-install
rm -f /etc/systemd/system/droplet-agent-install-retry.timer \
  /etc/systemd/system/droplet-agent-install-retry.service \
  /etc/cron.hourly/droplet-agent-install \
  /etc/apt/sources.list.d/droplet-agent.list /etc/apt/preferences.d/droplet-agent.pref \
  /usr/share/keyrings/droplet-agent-keyring.gpg \
  /etc/apt/sources.list.d/digitalocean-agent.list /usr/share/keyrings/digitalocean-agent-keyring.gpg

apt-get -y autoremove --purge
apt-get -y clean
rm -rf /var/lib/apt/lists/*

# The build must not have started Amoeba: no state, no generated secret.
if [ -n "$(docker ps -aq)" ] || [ -n "$(docker volume ls -q)" ]; then
  echo "cleanup: containers or volumes exist; the image would carry this VM's state" >&2
  exit 1
fi
docker network rm amoeba-net > /dev/null 2>&1 || true

rm -rf /tmp/* /tmp/.[!.]* /var/tmp/* /var/tmp/.[!.]* 2> /dev/null || true

# SSH: the build's authorized key and this VM's host keys (cloud-init makes
# new host keys on each instance's first boot).
rm -f /root/.ssh/authorized_keys /etc/ssh/ssh_host_*
for home in /home/*; do
  [ -d "$home" ] && rm -f "$home/.ssh/authorized_keys"
done
touch /etc/ssh/revoked_keys
chmod 600 /etc/ssh/revoked_keys

# Vultr gives the build VM a root password; drop it. Each provider sets the
# new VM's own password (if any) when it boots.
passwd -d root > /dev/null
passwd -l root > /dev/null

# Shell and tool history.
unset HISTFILE
history -c
for home in /root /home/*; do
  [ -d "$home" ] || continue
  rm -f "$home"/.bash_history "$home"/.lesshst "$home"/.viminfo "$home"/.python_history "$home"/.wget-hsts
done

# cloud-init state, so the next boot is a new instance (runs per-instance
# scripts, makes host keys, takes the new user's SSH key). Not `cloud-init
# clean`: it deletes all of /var/lib/cloud, the per-instance script included.
rm -rf /var/lib/cloud/instances/* /var/lib/cloud/instance
truncate -s 0 /etc/machine-id

# Logs.
journalctl --rotate > /dev/null 2>&1 || true
journalctl --vacuum-time=1s > /dev/null 2>&1 || true
find /var/log -type f \( -name '*.gz' -o -name '*.[0-9]' -o -name '*.old' -o -name '*-????????' \) -delete
# DigitalOcean's validator takes anything named /var/log/*-???????? for a log
# archive, directories too: Ubuntu's /var/log/unattended-upgrades. Its own
# cleanup.sh removes them the same way; unattended-upgrades makes the
# directory again when it next logs.
rm -rf /var/log/*-????????
# journald's open files are left to it (rotated and vacuumed above).
find /var/log -path /var/log/journal -prune -o -type f -exec truncate -s 0 {} +

# Zero free space so the snapshot compresses well (DigitalOcean's advice).
dd if=/dev/zero of=/zerofile bs=4M status=none 2> /dev/null || true
sync
rm -f /zerofile
sync
