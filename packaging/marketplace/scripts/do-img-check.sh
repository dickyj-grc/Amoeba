#!/bin/bash
# Last step of the DigitalOcean build, after img_check.py: DigitalOcean's own
# Marketplace validator, vendored unmodified with its checksum in
# vendor/marketplace-partners (README.md there has its source).
#
#   do-img-check.sh DIR   # DIR holds 99-img-check.sh and 99-img-check.sh.sha256
#
# The build fails unless the validator reports 0 failures and 0 warnings. The
# validator itself exits 0 on warnings, and prints some findings without
# counting them, so this reads its output as well as its exit status.
set -euo pipefail

dir=${1:?usage: do-img-check.sh DIR}

if ! (cd "$dir" && sha256sum --check --strict 99-img-check.sh.sha256); then
  echo "do-img-check: 99-img-check.sh does not match its checksum; not running it" >&2
  exit 1
fi

# The validator warns on any /var/log/*.log over 50 bytes. cleanup.sh emptied
# them, but the build VM goes on writing: ufw logs blocked packets to kern.log
# and sshd each Packer session to auth.log. Stop the syslog daemon until the
# snapshot (it stays enabled, so each VM starts it on boot) and empty the logs
# again, as cleanup.sh does.
if ! systemctl stop syslog.socket rsyslog.service; then
  echo "do-img-check: could not stop rsyslog; the validator may find new log lines" >&2
fi
find /var/log -path /var/log/journal -prune -o -type f -exec truncate -s 0 {} +

status=0
output=$(bash "$dir/99-img-check.sh" 2>&1) || status=$?
printf '%s\n' "$output"

# The validator ran `apt-get update`: drop the package lists again, as
# cleanup.sh does, so the image does not carry them.
rm -rf /var/lib/apt/lists/*

plain=$(printf '%s\n' "$output" | sed 's/\x1b\[[0-9;]*m//g')
# The summary is printed last; tail -n 1 skips any match in a log the
# validator printed.
failed=$(printf '%s\n' "$plain" | sed -n 's/^\([0-9][0-9]*\) Tests FAILED$/\1/p' | tail -n 1)
warned=$(printf '%s\n' "$plain" | sed -n 's/^\([0-9][0-9]*\) WARNINGS$/\1/p' | tail -n 1)
# checkUsers runs in a pipeline subshell, so its findings are printed but not
# counted: count the printed markers too.
marked=$(printf '%s\n' "$plain" | grep -cE '\[(FAIL|WARN)\]' || true)

if [ -z "$failed" ] || [ -z "$warned" ]; then
  echo "do-img-check: no summary in the validator's output (exit status $status)" >&2
  exit 1
fi

echo "do-img-check: exit status $status, $failed failed, $warned warning(s), $marked [FAIL]/[WARN] line(s)"
if [ "$status" -ne 0 ] || [ "$failed" -ne 0 ] || [ "$warned" -ne 0 ] || [ "$marked" -ne 0 ]; then
  echo "do-img-check: the image must pass with 0 failures and 0 warnings" >&2
  exit 1
fi
