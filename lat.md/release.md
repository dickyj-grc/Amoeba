# Release

How a `vX.Y.Z` tag becomes signed multi-arch images on GHCR, static binaries on the GitHub release and a Homebrew formula, and how users install and verify them.

A maintainer tags the release commit and runs `gh release create vX.Y.Z`. Two workflows run on the tag: `docker-release.yml` (images, also on every push to `main`) and `release-binaries.yml` (binaries).

## Images

`ghcr.io/dickyj-grc/amoeba` (gateway and console), `amoeba-mcp` (MCP server, from `Dockerfile.mcp`), `amoeba-db` and `amoeba-skills` are each published for `linux/amd64` and `linux/arm64`.

Each platform builds natively: amd64 on `ubuntu-24.04`, arm64 on `ubuntu-24.04-arm`. QEMU was rejected because emulated release builds of the Rust crate take far too long. Each build pushes by digest only; a merge job per image then joins the two digests into one manifest list with `docker buildx imagetools create` and applies the tags.

Base images are pinned (`rust:1.100-alpine3.22`, `alpine:3.22`) and kept current by Dependabot (`.github/dependabot.yml`). The gateway image has a `HEALTHCHECK` on `/healthz` using busybox `wget`.

### Tags

A `v1.2.3` tag pushes `:1.2.3`, `:1.2` and `:latest`; a push to `main` moves `:latest`. Pre-release tags (`v1.2.3-rc.1`) get only their exact tag.

`:1.2` follows the newest patch of that minor, so deployments should pin it (the installer defaults to `0.2`). The nightly e2e builds its own `:sha-<commit>` image instead of using these (see [[e2e#What runs on the droplet]]).

### Signing, SBOM and provenance

Every per-platform image carries a BuildKit SBOM and `mode=max` SLSA provenance attestation, and the manifest list is signed with keyless cosign using the workflow's GitHub OIDC identity.

The signature covers the manifest list digest, so it holds for every tag that points at it. Verify with:

```bash
cosign verify ghcr.io/dickyj-grc/amoeba:0.2 \
  --certificate-identity-regexp '^https://github\.com/dickyj-grc/Amoeba/\.github/workflows/docker-release\.yml@refs/(heads/main|tags/v.*)$' \
  --certificate-oidc-issuer https://token.actions.githubusercontent.com
```

The SBOM and provenance can be read with `docker buildx imagetools inspect ghcr.io/dickyj-grc/amoeba:0.2 --format '{{ json .SBOM }}'` (or `.Provenance`).

### Re-running a release

A tag whose image run failed is finished with a manual run of the workflow on `main` (`gh workflow run docker-release.yml -f tag=v0.1.8`), never by moving the tag.

Re-running the failed jobs would reuse the workflow file as it was at the tag, bug included. The manual run checks out the tag's code, builds it with the current workflow, and pushes `:X.Y.Z`, `:X.Y` and `:latest`, signed. Its certificate names `refs/heads/main`, which the verify pattern above already allows. Action versions must exist as tags: `sigstore/cosign-installer` publishes only full versions (`v4.1.4`), not a floating `v4`, which is what broke the first 0.1.8 run. The second broke on the digest download: `digests-amoeba-*` also matched `amoeba-mcp`'s and `amoeba-db`'s artifacts, so the gateway's merge job asked for their digests under its own name; the pattern now includes the platform (`digests-<image>-linux-*`).

## Binaries

`amoeba`, `amoeba-mcp` and `amoeba-admin` are attached to the GitHub release as one tarball per target: `x86_64-unknown-linux-musl`, `aarch64-unknown-linux-musl` and `aarch64-apple-darwin`.

The crate uses rustls and pure-Rust crypto (no OpenSSL), so the Linux builds are fully static musl binaries. Each target builds on a runner of its own architecture with the distro's `musl-gcc`, so neither `cross` nor cargo-dist is needed; the matrix is plain `cargo build`.

Assets are `amoeba-<target>.tar.gz` (a directory with the three binaries, LICENSE and README) with a `.sha256` next to each, plus `sha256sums.txt` and `install-binaries.sh`. Every tarball also gets a GitHub build provenance attestation (`gh attestation verify amoeba-<target>.tar.gz --repo dickyj-grc/Amoeba`).

If the release does not exist yet when the builds finish, the workflow creates it with generated notes; otherwise it uploads to it, replacing assets of the same name. `workflow_dispatch` with a `tag` input rebuilds an existing tag.

## Installers

Two scripts in `scripts/` install Amoeba without a checkout, one for a server and one for the binaries, and a Homebrew tap installs the binaries too.

### Server install

`scripts/install.sh` sets up an Ubuntu or Debian VM in one command and also works as cloud-init user data.

It installs Docker from Docker's apt repository when `docker compose` is missing, downloads `docker-compose.quickstart.yml` from `main` into `/opt/amoeba`, pins its image to `AMOEBA_VERSION` (default `0.2`), writes `AMOEBA_VERSION` and `AMOEBA_DOMAIN` to `/opt/amoeba/.env`, then pulls and runs `docker compose -p amoeba up -d`. It waits for `:8080` and prints how to read the admin password rather than the password itself. Running it again upgrades in place; state stays in the `amoeba-data` volume. Rerunning does no config check, backup or rollback; `amoeba-admin upgrade` on the same layout does ([[ops#Upgrade]]). It is the e2e cloud-init without the test parts (no clone, test Caddyfile or fixed secrets).

`--no-start` stops after pulling the image, leaving no container, volume or secret; `--start-only` later starts that install without downloading or pulling. `AMOEBA_COMPOSE_URL` replaces the compose file from `main` (a `file://` URL works). The [[release#Installers#1-Click images]] use all three.

### 1-Click images

`packaging/marketplace/amoeba.pkr.hcl` builds a VM image for the DigitalOcean Marketplace, and the same image as a Hetzner or Vultr snapshot, from Ubuntu 24.04 with one shared provisioning.

The layout follows DigitalOcean's marketplace-partners conventions. `packaging/marketplace/README.md` covers building each image and submitting the DigitalOcean one in the Vendor Portal. No CI builds images: a build creates a billed VM and snapshot.

#### Install modes

The image is built with `install.sh --no-start` and each VM's first boot runs `install.sh --start-only`, so the installer stays the one place that installs Amoeba.

`scripts/provision.sh` upgrades packages, runs the installer with the checkout's `docker-compose.quickstart.yml`, copies `install.sh` to `/opt/amoeba`, and enables ufw (22 limited, 80, 443, 8080). Docker's published ports bypass ufw, so the rules document what is open rather than close it.

The cloud-init per-instance script `/var/lib/cloud/scripts/per-instance/001_amoeba` starts the container, which creates a fresh `amoeba-data` volume and generates the signing secret and `admin` password there ([[src/bootstrap.rs#ensure_admin]]). No secret is ever in the image. `/etc/update-motd.d/99-one-click` shows the console URL (the domain from `.env`, else the VM's address on `:8080`) and how to read the password.

`packaging/marketplace/tests/test_install_modes.py` runs the installer with Docker stubbed out and checks that `--no-start` pulls without `up` and `--start-only` starts without a pull.

#### Image check

`scripts/cleanup.sh` scrubs the build VM like DigitalOcean's cleanup script, and `img_check.py` then fails the build if anything a VM must not share is left.

Failures: an authorized SSH key, SSH host keys, an account with a password, cloud-init instance state, cached `.deb` files, any Docker container or volume (Amoeba state), a secret-like key in `/opt/amoeba/.env`, a missing first-boot or motd script, ufw disabled or missing a port, or a DigitalOcean agent (its files, package or apt repository). Leftover logs, history, apt lists, `/tmp` files and a set machine-id only warn, since the running build VM writes some after cleanup.

Cleanup does not use `cloud-init clean`: it deletes all of `/var/lib/cloud`, the per-instance script included. It removes only `instances/`. It also locks root's password, which Vultr sets on the build VM. Like DigitalOcean's cleanup, it removes everything named `/var/log/*-????????`, directories included: the validator takes Ubuntu's `/var/log/unattended-upgrades` for a log archive, which failed the first live build.

The DigitalOcean source sets `droplet_agent = false` and `monitoring = false`, since DigitalOcean installs its droplet agent by default and its validator fails an image with `/opt/digitalocean`. Cleanup purges the agents anyway if they are there, by the names DigitalOcean's installers use; on other providers that is a no-op.

#### Marketplace validator

On DigitalOcean only, the last step runs DigitalOcean's own `99-img-check.sh`, vendored unmodified and checksummed in `packaging/marketplace/vendor/marketplace-partners`, through `scripts/do-img-check.sh`.

The build fails unless it reports 0 failures and 0 warnings, stricter than the validator, which exits 0 on warnings. The script also counts printed `[FAIL]` and `[WARN]` lines, because the validator prints its user-account findings (and a missing firewall) without counting them in its exit status.

Before the validator runs, the script stops rsyslog (it stays enabled, so each VM starts it) and empties `/var/log` again, because ufw and sshd log to `kern.log` and `auth.log` after cleanup. Afterwards it deletes the apt lists the validator's `apt-get update` wrote.

`tests/test_do_img_check.py` runs the script with stub validators and with the real one on fake images. Like `tests/test_cleanup_do_agents.py`, it does this in a user and mount namespace with the system paths bind-mounted from a temporary tree (`tests/sandbox.py`), and skips where unprivileged namespaces are not allowed.

### Binary install

`scripts/install-binaries.sh` is a POSIX `sh` installer that picks the target from `uname`, downloads the tarball and its `.sha256`, checks it and installs the three binaries.

`AMOEBA_VERSION` selects the release (`latest` by default, or an exact version such as `0.1.8`) and `AMOEBA_INSTALL_DIR` the directory (default `/usr/local/bin` if writable, else `~/.local/bin`).

### Homebrew tap

`brew install dickyj-grc/tap/amoeba` installs the same three binaries from the release tarballs, on Apple Silicon Macs and on Linux (x86_64 and aarch64).

The formula lives in the separate repository `dickyj-grc/homebrew-tap` as `Formula/amoeba.rb`, and nobody edits it by hand. `packaging/homebrew/render-formula.sh` prints it from a version and that release's `sha256sums.txt`, so the formula's URLs and checksums always match the assets [[release#Binaries]] uploaded. Intel Macs get `depends_on arch: :arm64` and the `cargo install` hint, since no Intel macOS build is published. The formula's test checks that `amoeba --version` prints its version.

The `homebrew` job of `release-binaries.yml` runs after `publish`: it downloads `sha256sums.txt` from the release, renders the formula, checks it with `ruby -c` and pushes it to the tap. It needs the `HOMEBREW_TAP_TOKEN` secret, a fine-grained token with contents write on the tap only; without it the job leaves a notice and passes, so forks and first runs never fail. Prereleases (tags with a `-`) are skipped, so `brew` users get only full releases. `homebrew-test` then installs the formula with `brew` on macOS and Ubuntu and runs its test. A manual run of the workflow for an existing tag also updates the tap.

## Quick start smoke test

Every pull request and push to `main` runs the README's quick-start one-liner against the gateway image built from that commit, then calls an app through `/mcp`.

`.github/workflows/quickstart.yml` builds the image with Buildx (GitHub Actions cache, also reading the release build's amd64 cache), loads it as `ghcr.io/dickyj-grc/amoeba:smoke` and runs `scripts/smoke-quickstart.sh`. A developer runs the same script against local Docker; without `SMOKE_SKIP_BUILD=1` it builds the image itself.

### Same command as the README

The script reads the one-liner from `README.md` and changes only its URL, to `file://` of the checkout's `docker-compose.quickstart.yml`. So a broken README line or compose file fails the job.

It sets `AMOEBA_VERSION=smoke`, the pin the compose file already documents. Compose pulls only missing images and this tag exists only locally, so the published image is never used. No README or compose change was needed.

### Steps

What the script checks, in order, as a user would do it.

1. Wait for `/healthz` and `/readyz`.
2. Read the admin password with `docker logs amoeba 2>&1 | grep password` and sign in (`POST /auth/login`).
3. Install `lightpanda-mcp` from the library as `smoke-lightpanda` (its own name, so a local `lightpanda` is never touched). Wait until `GET /admin/apps/<name>` says `ready`.
4. Set the app's cooldown to 10 s (`PATCH /admin/apps/<name>/settings`) and wait until it sleeps.
5. Give `admin` the role `mcp:smoke-lightpanda` and sign in again, so the token reaches the app through its own role rather than through `admin`.
6. Make a `use` token (`POST /auth/mcp-token`) and check it carries the app role. It keeps `admin` too ([[gateway#Personal tokens]]), so also check the admin API answers it 403.
7. Over `POST /mcp`: `initialize`, then `tools/list` until `smoke-lightpanda__*` tools appear. This list wakes the sleeping app: the cold start.
8. `tools/call smoke-lightpanda__markdown` on `https://example.com/` and check the page text came back (it links to `iana.org/`).

The flow guard stays at its default (`enforce`): Lightpanda reads untrusted input and sends out but holds no private data, so its calls are never refused. Install pins the app's tools, so they are listed as approved; no approval step is needed.

The app is put to sleep first because install already starts it once, to pin its tools. A `tools/list` sent while install is still preparing the app gets a 503, and the gateway keeps that failed list for about a minute.

### Cleanup

On failure it prints `docker logs` of the gateway and the app. It always uninstalls the app, then removes the containers, the data volume and the app network.

It refuses to start when an `amoeba` container or the `amoeba_amoeba-data` volume exists, so it never touches a real install. The `amoeba-net` network, the Lightpanda image and the gateway image are removed only if the script created them. `SMOKE_KEEP=1` leaves everything running.

## Client configs

The docs connect Claude with released artifacts and the narrowest token, never a source build or a full admin token.

`docs/mcp-server.md` and `examples/claude-desktop-mcp-config.json` run `amoeba-mcp` from the binary installer or the `ghcr.io/dickyj-grc/amoeba-mcp` image, with a Deploy token ([[gateway#Personal tokens#Deploy tokens]]). The image joins `amoeba-net`, where the gateway is its default `http://amoeba:8080`.

To use the apps, Claude connects to `/mcp` with a Use apps token: Claude Code with `claude mcp add --transport http`, Claude Desktop through the `mcp-remote` stdio bridge. A public HTTPS gateway can be a Claude custom connector at `/mcp/hub` with OAuth instead. The console's [[gateway#Built-in HTTPS#Connect card#Client picker]] and `docs/mcp-server.md` give the same choice for Gemini CLI, VS Code, Cursor and Codex, with a Use apps token placeholder wherever OAuth does not apply.
