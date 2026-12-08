---
lat:
  require-code-mention: true
---
# Install by name

Type an MCP Registry name, an npm package or a PyPI package and get a sandboxed, scale-to-zero remote MCP server, from a manifest generated like the library's stdio apps.

[[src/apps/by_name.rs]] resolves the name and writes the manifest; [[src/routing/apps_admin.rs#preview_by_name]] and [[src/routing/apps_admin.rs#install_by_name]] serve it as deploy routes. The console's "MCP server by name" tab is [[web/src/components/ByNameDeploy.tsx#ByNameDeploy]].

## Names

[[src/apps/by_name.rs#parse_query]] reads `io.github.owner/server[@v]` as an MCP Registry name, `npm:<pkg>[@v]` and bare npm names as npm, and `pypi:<pkg>[==v]` as PyPI.

A registry name has a reverse-DNS namespace (a dot before the first `/`), so `@scope/pkg` stays npm. Names and versions are checked character by character before they reach a URL or the start command; anything else is a 400.

## Resolution

[[src/apps/by_name.rs#resolve]] looks the name up and pins an exact version, so a reinstall runs the same code.

npm answers `/<pkg>/<version or latest>`; PyPI answers `/pypi/<pkg>[/<version>]/json`. The MCP Registry is asked `/v0/servers?search=<name>&version=<v or latest>` and the exact name is picked from the answer. Its first npm package, else PyPI package, else OCI image with an HTTP transport, is used; an npm or PyPI package is pinned again through npm or PyPI. Hosted `remotes` only, another npm or PyPI registry, and stdio-only images are refused with 422.

## Generated manifest

[[src/apps/by_name.rs#generate]] writes the same shape as `library/mcp-filesystem` (npm) and `library/mcp-fetch` (PyPI): Supergateway over stdio, `/mcp`, port 3001, `cooldown_seconds: 300`, `egress`, a cache data folder.

The registry's `environmentVariables` become `schema.env`, or `schema.secrets` when `isSecret`. A required argument with no value becomes a required setting `MCP_ARG_<NAME>`, passed as `"$MCP_ARG_<NAME>"` because a manifest command may hold no `${...}` but `${PORT}`. Every literal word is shell-quoted. The result goes through [[src/apps/manager.rs#validate_manifest]] before a preview shows it.

## Routes and access

`POST /admin/by-name/preview {query, name?}` returns the manifest, pinned query, settings, secrets and warnings; `POST /admin/by-name/install` adds `public`, `env`, `secrets` and `replace`.

Both sit behind `require_deploy_access`, so `admin` and `deployer` may use them. The install resolves the name again on the gateway and never takes a manifest from the caller, so a caller cannot widen the sandbox. It then runs like a library install, recording `source: {kind: registry|npm|pypi, id, version}` and the installer; a deployer cannot replace another user's app.

## Sources

`AMOEBA_MCP_REGISTRY_URL`, `AMOEBA_NPM_REGISTRY_URL` and `AMOEBA_PYPI_URL` set where names are looked up ([[src/apps/by_name.rs#PackageSources]]); `AppState::package_sources` overrides them in tests.

Fetches go only to these bases: registry answers name packages, never URLs to fetch. Redirects are followed only on the same host, answers are capped at 8 MiB and 15 s.

## Tests

Resolver and route tests run against a mock registry, npm and PyPI on localhost, so they need no network.

### Parses names

Registry, npm (scoped, with version, with prefix) and PyPI names parse; names with shell or path characters are refused as bad requests.

### npm pinned and bridged

An npm package without a version is pinned to npm's `latest`, run as `npx --yes <pkg>@<version>` behind Supergateway with egress, `/cache` and scale-to-zero; a missing exact version is a 404.

### PyPI pinned with uvx

A PyPI package is pinned to PyPI's latest release or the asked version and run with `uvx <pkg>==<version>` in the uvx image, as root with a writable root like `mcp-fetch`.

### Registry package with inputs

A registry server's npm package surfaces secret and plain env vars (with defaults and choices), drops `PORT`, turns a required argument into `MCP_ARG_*` and quotes literal arguments.

### Registry version pinned through npm

A registry package with no version is pinned through npm's `latest`.

### Registry refusals

An unknown name is a 404; a remote-only server and a package on another npm registry are refused as unsupported.

### OCI image over HTTP

A registry OCI image with a streamable HTTP transport runs as the image itself, with the port and path from its transport URL.

### Install route with a mocked registry

Preview returns the pinned manifest and installs nothing; install without the required secret is a 400, with it a 201 whose catalog entry has the pinned command, source and installer.

### Who may install

A viewer gets 403; an admin and a deployer install; a deployer replacing an app another user deployed gets 403.
