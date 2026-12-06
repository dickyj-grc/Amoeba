#!/usr/bin/env python3
"""Runs benches/run.sh on a fresh DigitalOcean droplet and brings the results home.

    python benches/do-bench.py [--ref COMMIT] [--size s-2vcpu-4gb] [--keep]

Creates an Ubuntu 24.04 droplet (2 vCPU / 4 GB by default, the size the
published gateway comparison used), installs Docker, checks out --ref from
GitHub (it must be pushed), runs the benchmark and copies
benches/results/<name>/ back. The droplet is destroyed at the end, also on
failure, unless --keep. It costs a few cents per run.

Environment, the same as the nightly e2e:
    DIGITALOCEAN_TOKEN   DO API token
    DO_SSH_PRIVATE_KEY   path to the private key
    DO_SSH_PUBLIC_KEY    the matching public key
Optional: DO_REGIONS (default nyc3,nyc1,sfo3,tor1).

Needs: pip install requests paramiko
"""

import argparse
import base64
import io
import os
import subprocess
import sys
import tarfile
import time
from datetime import datetime, timezone
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT / "scripts" / "e2e"))
from do_client import DigitalOceanClient, env  # noqa: E402
from ssh_client import SshClient, wait_for_ssh  # noqa: E402

TAG = "amoeba-bench"
USER_DATA = """#!/bin/bash
set -euo pipefail
export DEBIAN_FRONTEND=noninteractive
install -m 0755 -d /etc/apt/keyrings
curl -fsSL https://download.docker.com/linux/ubuntu/gpg -o /etc/apt/keyrings/docker.asc
chmod a+r /etc/apt/keyrings/docker.asc
echo "deb [arch=$(dpkg --print-architecture) signed-by=/etc/apt/keyrings/docker.asc] \
https://download.docker.com/linux/ubuntu $(. /etc/os-release && echo "$VERSION_CODENAME") stable" \
  > /etc/apt/sources.list.d/docker.list
apt-get update
apt-get install -y docker-ce docker-ce-cli containerd.io docker-buildx-plugin \
  docker-compose-plugin jq git curl python3-venv
touch /root/bench-ready
"""


def git_head() -> str:
    return subprocess.check_output(["git", "-C", str(ROOT), "rev-parse", "HEAD"], text=True).strip()


def wait_until(ssh: SshClient, check: str, timeout: int, what: str) -> None:
    deadline = time.time() + timeout
    while time.time() < deadline:
        if ssh.run(f"{check} && echo yes || echo no", timeout=30).strip() == "yes":
            return
        time.sleep(10)
    raise RuntimeError(f"timed out after {timeout} s waiting for {what}")


def run_benchmark(ssh: SshClient, args, name: str) -> int:
    settings = (
        f"AMOEBA_VERSION={args.version} BENCH_DENSITY={args.density} "
        f"BENCH_COLD_RUNS={args.cold_runs} BENCH_OUT=/root/results/{name}"
    )
    ssh.run(
        f"git clone -q {args.repo} /root/Amoeba && cd /root/Amoeba && git checkout -q {args.ref}",
        timeout=60,
    )
    # Detached, so a dropped SSH connection does not stop it.
    ssh.run(
        "cd /root/Amoeba && nohup setsid bash -c "
        f"'{settings} benches/run.sh > /root/bench.log 2>&1; echo $? > /root/bench.exit' "
        "> /dev/null 2>&1 &",
        timeout=30,
    )
    shown = 0
    deadline = time.time() + args.timeout
    while time.time() < deadline:
        time.sleep(20)
        try:
            new = ssh.run(f"tail -n +{shown + 1} /root/bench.log 2>/dev/null || true", timeout=30)
            if new:
                print(new, end="", flush=True)
                shown += new.count("\n")
            done = ssh.run("cat /root/bench.exit 2>/dev/null || true", timeout=30).strip()
        except Exception as e:  # a flaky connection; the run goes on
            print(f"(ssh: {e})", flush=True)
            continue
        if done:
            return int(done)
    raise RuntimeError(f"the benchmark did not finish in {args.timeout} s")


def fetch_results(ssh: SshClient, name: str, out: Path) -> Path:
    ssh.run(f"mkdir -p /root/results/{name}/raw && cp /root/bench.log /root/results/{name}/raw/", timeout=30)
    blob = ssh.run(f"tar czf - -C /root/results {name} | base64 -w0", timeout=120)
    out.mkdir(parents=True, exist_ok=True)
    with tarfile.open(fileobj=io.BytesIO(base64.b64decode(blob)), mode="r:gz") as tar:
        try:
            tar.extractall(out, filter="data")
        except TypeError:  # Python before 3.11.4 has no extraction filters
            tar.extractall(out)
    return out / name


def main() -> int:
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("--ref", default=os.environ.get("BENCH_REF") or git_head(), help="commit to benchmark (pushed)")
    p.add_argument("--repo", default="https://github.com/dickyj-grc/Amoeba.git")
    p.add_argument("--size", default="s-2vcpu-4gb")
    p.add_argument("--region", default=None, help="one region; default tries DO_REGIONS in order")
    p.add_argument("--version", default="0.1", help="Amoeba image tag (AMOEBA_VERSION)")
    p.add_argument("--density", type=int, default=20)
    p.add_argument("--cold-runs", type=int, default=10)
    p.add_argument("--out", type=Path, default=ROOT / "benches" / "results")
    p.add_argument("--timeout", type=int, default=3 * 3600, help="seconds the run may take")
    p.add_argument("--keep", action="store_true", help="do not destroy the droplet")
    args = p.parse_args()

    stamp = datetime.now(timezone.utc).strftime("%Y-%m-%d-%H%M")
    name = f"{stamp}-do-{args.size}-{args.ref[:7]}"
    private_key = env("DO_SSH_PRIVATE_KEY")
    do = DigitalOceanClient()
    key_id = do.create_or_reuse_ssh_key("amoeba-bench", env("DO_SSH_PUBLIC_KEY"))
    droplet = do.create_droplet(
        f"amoeba-bench-{args.ref[:7]}", key_id, USER_DATA,
        region=args.region, size=args.size, image="ubuntu-24-04-x64", tags=[TAG],
    )
    status = 1
    try:
        ip = do.wait_for_droplet(droplet)
        wait_for_ssh(ip, private_key)
        ssh = SshClient(ip, private_key)
        print("Waiting for Docker to be installed (cloud-init)")
        wait_until(ssh, "test -f /root/bench-ready", 900, "cloud-init")
        status = run_benchmark(ssh, args, name)
        results = fetch_results(ssh, name, args.out)
        print(f"\nResults: {results}")
        summary = os.environ.get("GITHUB_STEP_SUMMARY")
        md = results / "results.md"
        if summary and md.exists():
            with open(summary, "a") as f:
                f.write(md.read_text())
        if status != 0:
            print(f"benches/run.sh exited {status}; see {results}/raw/bench.log", file=sys.stderr)
    finally:
        if args.keep:
            print(f"--keep: droplet {droplet} is still running; delete it when done")
        else:
            do.destroy_droplet(droplet)
    return status


if __name__ == "__main__":
    sys.exit(main())
