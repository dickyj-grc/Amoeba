# 1-Click VM images

One Packer template builds an Amoeba image for the DigitalOcean Marketplace and the same image as a Hetzner Cloud or Vultr snapshot. A VM made from it starts Amoeba on its first boot, with secrets of its own.

## What is in the image

Ubuntu 24.04 with security updates, Docker, the pulled `ghcr.io/dickyj-grc/amoeba:<amoeba_version>` image and `/opt/amoeba` (the quick-start compose file, `.env`, `install.sh`). There is no container, data volume or secret: `scripts/install.sh --no-start` installs everything without starting it.

| File | Role |
|---|---|
| `amoeba.pkr.hcl` | The `digitalocean`, `hcloud` and `vultr` sources and one shared build |
| `scripts/provision.sh` | `apt upgrade`, `install.sh --no-start`, ufw (22 limited, 80, 443, 8080) |
| `scripts/cleanup.sh` | Removes SSH keys, host keys, the root password, history, logs, cloud-init state, apt caches and any DigitalOcean agent; zero-fills free space |
| `img_check.py` | Runs on the build VM after cleanup and fails the build if anything above is left, or if Amoeba state or a secret got into the image |
| `scripts/do-img-check.sh` | DigitalOcean only, last: runs DigitalOcean's Marketplace validator and fails the build on any failure or warning |
| `vendor/marketplace-partners/` | That validator, `99-img-check.sh`, unmodified, with its checksum, license and source |
| `files/var/lib/cloud/scripts/per-instance/001_amoeba` | First boot: `install.sh --start-only`. The container makes a fresh `amoeba-data` volume and generates the signing secret and the `admin` password in it |
| `files/etc/update-motd.d/99-one-click` | Login message: console URL, how to read the admin password, how to add a domain |

On the VM, the admin password is `docker exec amoeba cat /etc/amoeba/admin-password` and the first boot's log is `/var/log/amoeba-first-boot.log`. To serve HTTPS on a domain, point its DNS at the VM and run `AMOEBA_DOMAIN=mcp.example.com /opt/amoeba/install.sh`.

Docker publishes container ports through its own iptables rules, ahead of ufw, so the ufw rules say what is open rather than close anything. The public setup binds 8080 to `127.0.0.1` itself.

## Build

Needs [Packer](https://developer.hashicorp.com/packer/install) 1.10 or newer. Building creates a billed VM for about 10 to 15 minutes and keeps a billed snapshot.

```bash
cd packaging/marketplace
packer init .
packer validate -var do_token=x -var hcloud_token=x -var vultr_api_key=x .

DIGITALOCEAN_TOKEN=... packer build -only=digitalocean.amoeba .
HCLOUD_TOKEN=...       packer build -only=hcloud.amoeba .
VULTR_API_KEY=...      packer build -only=vultr.amoeba .
```

Variables (`-var name=value`): `amoeba_version` (default `0.1`, which follows 0.1.x patches; pin `0.1.10` for a fixed release), `do_region`, `do_size`, `hcloud_location`, `hcloud_server_type`, `vultr_region`, `vultr_plan`, `vultr_os_id`. Each image builds on its provider's smallest disk, because a snapshot runs only on sizes with at least that disk. For a Hetzner arm64 image, pass an Arm type such as `-var hcloud_server_type=cax11`.

The snapshot is named `amoeba-<version>-<date>`; `manifest.json` records its ID. A Hetzner snapshot is used with `hcloud server create --image <id>`, a Vultr one with `--snapshot <id>`.

Before publishing, create a VM from the snapshot and check: the login message shows, `/var/log/amoeba-first-boot.log` ends with `done`, the console answers on `:8080`, the admin password signs in, and a second VM from the same snapshot has a different password.

## Submit to the DigitalOcean Marketplace

1. Build with `-only=digitalocean.amoeba` in the DigitalOcean team that is registered as the Marketplace vendor. The snapshot must stay in that team.
2. The build ran DigitalOcean's validator ([`99-img-check.sh`](https://github.com/digitalocean/marketplace-partners/tree/master/scripts), the copy in `vendor/marketplace-partners`) as its last step and stops on any failure or warning, so a finished build has passed it with 0 and 0; its output is in the build log. Run it there rather than on a droplet made from the snapshot: a booted droplet has written logs, which the validator warns about. Then do the VM checks above on a droplet from the snapshot, and destroy it.
3. In the [Vendor Portal](https://cloud.digitalocean.com/vendorportal), create a 1-Click App (or a new version of it) and pick the snapshot.
4. Fill in the listing: name *Amoeba*, version (the Amoeba release), OS *Ubuntu 24.04*, software included (Amoeba and the Docker CE version), a recommended size of at least 2 GB RAM, and the getting-started text below.
5. Submit for review. DigitalOcean emails the result; a new image version is submitted the same way.

Getting-started text for the listing:

> Open `http://<droplet-ip>:8080` and sign in as `admin`. Read the password over SSH with `docker exec amoeba cat /etc/amoeba/admin-password`. To serve HTTPS on your own domain, point an A record at the droplet and run `AMOEBA_DOMAIN=mcp.example.com /opt/amoeba/install.sh`. Connect ChatGPT or Claude at `https://<domain>/mcp/hub`.

## Tests

```bash
python3 -m unittest discover -s packaging/marketplace/tests
```

They check `img_check.py` against fake image trees and run `scripts/install.sh --no-start` and `--start-only` with Docker stubbed out. They need no cloud account.

They also run `scripts/do-img-check.sh`, with stub validators and with DigitalOcean's real one, and the agent removal and log cleanup in `scripts/cleanup.sh`, on fake trees. These change `/var/log`, `/opt` and other system paths, so they run only in a user and mount namespace (`unshare -rm`) with those paths bind-mounted from a temporary directory (`tests/sandbox.py`). Where unprivileged namespaces are not allowed they are skipped.
