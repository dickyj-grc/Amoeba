---
title: App packages
description: Package structure, installing and uninstalling, encrypted secrets with age, and the app lifecycle.
---

# App packages

## Amoeba App Packages

Amoeba supports a self-contained app package format so any open-source project can ship a deployable bundle. A package is a zip file containing an `amoeba.yaml` manifest and a standard `compose.yaml` (or image reference). Install and uninstall are token-gated admin API calls; Amoeba hot-reloads `services.json` without a restart.

Every manifest field is documented in the [**`amoeba.yaml` manifest reference**](manifest.md), with a [JSON Schema](amoeba.schema.json) for editors and AI tools.

See `examples/app-packages/hello-world/` for a working example, `examples/app-packages/streaming-echo/` for an SSE streaming example, `examples/app-packages/obscura/` for a headless-browser package, and `library/` for the apps in the console's App library ([adding one](library-apps.md)).

### Package structure

```text
hello-world.amoeba.zip
└── amoeba.yaml      # metadata, image, routing, permissions, form schema

obscura.amoeba.zip   # a multi-service app adds a compose file
├── amoeba.yaml
└── compose.yaml     # standard Docker Compose file (Docker only)
```

### Install and uninstall via curl

```bash
# Install
curl -X POST http://localhost:8080/admin/apps \
  -H "Authorization: Bearer $ADMIN_JWT" \
  -F "package=@hello-world.amoeba.zip" \
  -F 'values={"env":{"ECHO_TEXT":"Hello!"}};type=application/json'

# List installed apps
curl http://localhost:8080/admin/apps \
  -H "Authorization: Bearer $ADMIN_JWT"

# Check app readiness state (installed / pulling / ready / error)
curl http://localhost:8080/admin/apps/hello-world \
  -H "Authorization: Bearer $ADMIN_JWT"

# Uninstall
curl -X DELETE http://localhost:8080/admin/apps/hello-world \
  -H "Authorization: Bearer $ADMIN_JWT"
```

### Encrypted secrets with age

Packages can include age-encrypted secret files. The target Amoeba instance decrypts them at install time using `AMOEBA_AGE_SECRET_KEY`.

#### Install age-keygen

`age-keygen` is shipped with the `age` CLI tool.

- **macOS**: `brew install age`
- **Debian/Ubuntu**: `sudo apt install age`
- **Fedora**: `sudo dnf install age`
- **Arch**: `sudo pacman -S age`
- **Pre-built binaries**: [github.com/FiloSottile/age/releases](https://github.com/FiloSottile/age/releases)
- **Go**: `go install filippo.io/age/cmd/age-keygen@latest`
- **Rust alternative**: `cargo install rage` (uses `rage-keygen` instead of `age-keygen`)

#### Generate and configure the age key

On the Amoeba server:

```bash
age-keygen -o amoeba.age.key
export AMOEBA_AGE_SECRET_KEY=$(grep AGE-SECRET-KEY amoeba.age.key)
```

#### Declare and encrypt a package secret

In `amoeba.yaml`:

```yaml
schema:
  secrets:
    API_KEY:
      description: API key
      required: true
      file: secrets/api_key.age
```

Encrypt the secret to the server's public key:

```bash
age -r age1... -o secrets/api_key.age < api_key.txt
```

Include `secrets/api_key.age` in the zip. Amoeba decrypts it at install time and writes the plaintext to `/etc/amoeba/secrets/<app>/API_KEY`. User-provided secret values in the install payload still take precedence over encrypted files.

### App lifecycle state

After install Amoeba does not immediately return the app to callers. Instead it runs a background readiness probe:

```
installed -> pulling -> ready
                     -> error
```

- `installed`: catalog updated, probe not started yet.
- `pulling`: `docker pull` or `docker compose pull` is running.
- `ready`: image is present and the app's TCP port responds.
- `error`: pull or readiness probe failed; `message` contains the error.

Check state at any time:

```bash
curl http://localhost:8080/admin/apps/hello-world \
  -H "Authorization: Bearer $ADMIN_JWT"
```

Response:

```json
{
  "name": "hello-world",
  "state": {
    "state": "ready",
    "message": null,
    "updated_at": 1712345678
  }
}
```

Until the app is `ready`, the proxy rejects requests with `503 Service Unavailable` and `x-amoeba-rejection-reason: app-not-ready` (or `app-error`). This prevents the first API call from blocking on a slow registry download or a broken image, and gives the operator a clear signal when something is wrong. A request at least 30 seconds after a failed start starts the app again, so a passing failure (a registry outage, a lost container network) does not keep it down.

The proxy also supports **streaming responses** (SSE, MCP Streamable HTTP, and any chunked body). It does not buffer the response body; instead it forwards headers and streams chunks to the client while keeping `active_connections` open until the stream finishes or the client disconnects. A read (inactivity) timeout on the upstream client ensures silent streams can still scale to zero once they end.
