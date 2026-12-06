"""DigitalOcean API client for the Amoeba e2e tests."""

from __future__ import annotations

import hashlib
import os
import time
from typing import Any

import requests

DO_API = "https://api.digitalocean.com/v2"


def _token() -> str:
    token = os.environ.get("DIGITALOCEAN_TOKEN")
    if not token:
        raise RuntimeError("Environment variable DIGITALOCEAN_TOKEN is required")
    return token


def _headers() -> dict[str, str]:
    return {
        "Authorization": f"Bearer {_token()}",
        "Content-Type": "application/json",
    }


def _error_message(resp: requests.Response) -> str:
    """DigitalOcean's reason for a refused request, e.g. a size not available in a region."""
    try:
        return resp.json().get("message") or resp.text
    except ValueError:
        return resp.text


def env(name: str, default: str | None = None) -> str:
    value = os.environ.get(name, default)
    if value is None:
        raise RuntimeError(f"Environment variable {name} is required")
    return value


class DigitalOceanClient:
    """Thin wrapper around the DigitalOcean v2 API."""

    def __init__(self) -> None:
        self.session = requests.Session()
        self.session.headers.update(_headers())

    def create_or_reuse_ssh_key(self, name: str, public_key: str) -> int:
        """Register or reuse a public SSH key in DO. Returns the key ID.

        Matches by key *content*, not name: whoever runs the e2e suite (a
        developer's laptop, a CI runner, ...) passes in their own
        DO_SSH_PUBLIC_KEY, and different callers must not collide on the
        shared droplet_name-derived key name and silently reuse someone
        else's key (which would seed the droplet's authorized_keys with a
        key the caller doesn't hold the private half of).
        """
        normalized = public_key.strip()
        resp = self.session.get(f"{DO_API}/account/keys")
        resp.raise_for_status()
        for key in resp.json().get("ssh_keys", []):
            if key["public_key"].strip() == normalized:
                print(f"Reusing existing SSH key '{key['name']}' id={key['id']} (matched by content)")
                return key["id"]

        # No registered key has this content. Suffix the name with a hash of the
        # key so it can't collide with an existing, differently-keyed entry still
        # sitting under the plain `name` (e.g. registered by another machine).
        suffix = hashlib.sha256(normalized.encode()).hexdigest()[:8]
        unique_name = f"{name}-{suffix}"
        resp = self.session.post(
            f"{DO_API}/account/keys",
            json={"name": unique_name, "public_key": public_key},
        )
        resp.raise_for_status()
        key_id = resp.json()["ssh_key"]["id"]
        print(f"Created SSH key '{unique_name}' id={key_id}")
        return key_id

    def create_droplet(
        self,
        name: str,
        ssh_key_id: int,
        user_data: str,
        *,
        region: str | None = None,
        size: str | None = None,
        image: str | None = None,
        tags: list[str] | None = None,
    ) -> int:
        """Create the droplet and return its ID.

        `tags` defaults to amoeba-e2e, which the nightly's sweep deletes;
        other users (the benchmark) pass their own so the sweep spares them.

        DigitalOcean answers 422 when a region can't take the size right now,
        which made nightlies fail intermittently. On a 422 the next region in
        DO_REGIONS is tried; every refusal's reason is printed and kept in the
        final error, since `raise_for_status` alone hides it.
        """
        regions = [region] if region else [
            r.strip() for r in env("DO_REGIONS", env("DO_REGION", "nyc3,nyc1,sfo3,tor1")).split(",") if r.strip()
        ]
        refusals: list[str] = []
        for candidate in regions:
            payload: dict[str, Any] = {
                "name": name,
                "region": candidate,
                "size": size or env("DO_SIZE", "s-4vcpu-8gb"),
                "image": image or env("DO_IMAGE", "ubuntu-24-04-x64"),
                "ssh_keys": [ssh_key_id],
                "user_data": user_data,
                "backups": False,
                "ipv6": False,
                "monitoring": False,
                "tags": tags or ["amoeba-e2e"],
            }
            resp = self.session.post(f"{DO_API}/droplets", json=payload)
            if resp.status_code == 422:
                reason = _error_message(resp)
                print(f"DigitalOcean refused a droplet in {candidate}: {reason}")
                refusals.append(f"{candidate}: {reason}")
                continue
            if not resp.ok:
                raise requests.HTTPError(
                    f"{resp.status_code} creating droplet in {candidate}: {_error_message(resp)}",
                    response=resp,
                )
            droplet_id = resp.json()["droplet"]["id"]
            print(f"Created droplet '{name}' id={droplet_id} in {candidate}")
            return droplet_id
        raise RuntimeError("DigitalOcean refused the droplet in every region: " + "; ".join(refusals))

    def wait_for_droplet(self, droplet_id: int, timeout: int = 300) -> str:
        """Poll until the droplet is active and return its public IPv4."""
        deadline = time.time() + timeout
        while time.time() < deadline:
            resp = self.session.get(f"{DO_API}/droplets/{droplet_id}")
            resp.raise_for_status()
            droplet = resp.json()["droplet"]
            if droplet["status"] == "active":
                for net in droplet.get("networks", {}).get("v4", []):
                    if net["type"] == "public":
                        ip = net["ip_address"]
                        print(f"Droplet is active at {ip}")
                        return ip
            time.sleep(5)
        raise RuntimeError("Timed out waiting for droplet to become active")

    def destroy_droplet(self, droplet_id: int) -> None:
        """Delete the droplet, retrying transient API/network failures.

        Called from the fixture's `finally` block, so it must never raise:
        a single network flake would otherwise mask the real test failure
        and leave the metered droplet running.
        """
        for attempt in range(3):
            try:
                resp = self.session.delete(f"{DO_API}/droplets/{droplet_id}", timeout=30)
            except requests.RequestException as e:
                print(f"Destroy attempt {attempt + 1}/3 for droplet {droplet_id} failed: {e}")
                time.sleep(5 * (attempt + 1))
                continue
            if resp.status_code == 204:
                print(f"Destroyed droplet {droplet_id}")
                return
            print(
                f"Destroy attempt {attempt + 1}/3 for droplet {droplet_id} "
                f"returned {resp.status_code}: {resp.text}"
            )
            time.sleep(5 * (attempt + 1))
        print(
            f"WARNING: could not destroy droplet {droplet_id} after 3 attempts; "
            "delete it manually in the DigitalOcean console to stop billing."
        )
