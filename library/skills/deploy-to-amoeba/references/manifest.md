---
title: amoeba.yaml manifest reference
description: The app package manifest that tells Amoeba how to run an app and how callers use it. Field reference, validation rules and examples.
---

# `amoeba.yaml` manifest reference

`amoeba.yaml` describes one app for [Amoeba](../README.md): which image or compose stack to run, the port it listens on, who may call it, which settings and secrets it needs, and how callers use its API. Amoeba reads it when the app is installed, from an uploaded package, from the console's App library, or (planned) from the root of a GitHub repository.

- **Schema for editors and AI tools:** [`amoeba.schema.json`](amoeba.schema.json) (JSON Schema 2020-12). Add `# yaml-language-server: $schema=https://raw.githubusercontent.com/dickyj-grc/Amoeba/main/docs/amoeba.schema.json` as the first line of a manifest for completion and checks in VS Code.
- **Examples:** [`library/`](../library) and [`examples/app-packages/`](../examples/app-packages).
- **Package format:** a `.zip` with `amoeba.yaml` at its root, plus the compose file for compose apps and any age-encrypted secret files. Upload it with `POST /admin/apps` (multipart field `package`, optional `values` JSON).

## Minimal example

```yaml
api_version: v1
name: my-api
app:
  type: image
  image: ghcr.io/me/my-api:1.0
placement:
  port: 8080
permissions:
  read: [admin, analyst]
```

The app is then reachable at `https://<amoeba>/v1/my-api/...`. Callers send an Amoeba token; `GET` needs a role listed under `read`.

## Complete example: an MCP server from a published image

```yaml
api_version: v1
name: lightpanda
version: 1.0.0
description: Lightpanda headless browser for AI agents, over MCP.
app:
  type: image
  image: lightpanda/browser:latest
  # Runs the image's MCP mode instead of its default command. No build needed.
  # ${PORT} is placement.port, so the port is written once.
  command: ["/bin/lightpanda", "mcp", "--host", "0.0.0.0", "--port", "${PORT}"]
placement:
  port: 9222
  cooldown_seconds: 300
local_upstream: true
permissions:
  read: [admin, mcp:lightpanda]
  add: [admin, mcp:lightpanda]
  delete: [admin, mcp:lightpanda]
resources:
  memory: 1Gi
interface:
  type: mcp
  path: /mcp
  summary: MCP over HTTP at /mcp. Tools include goto, markdown, click, fill and extract.
  docs: https://lightpanda.io/docs/open-source/guides/mcp-server
  try:
    method: POST
    path: /mcp
    body: {jsonrpc: "2.0", id: 1, method: tools/list}
```

## Top-level fields

| Field | Type | Required | Meaning |
|---|---|---|---|
| `api_version` | string | yes | Always `v1`. |
| `name` | string | yes | Service name and URL segment: `/v1/<name>/`. Must not be empty or contain `/` or `\`. Use lowercase letters, digits, `.`, `_` and `-`: the console and the App library require that. Both can rename the app at install. |
| `version` | string | no | The app's version, shown in the console. |
| `description` | string | no | One or two sentences on what the app does. |
| `author` | string | no | Who maintains the package. |
| `app` | object | yes | What to run. See [`app`](#app). |
| `placement` | object | yes | Port and lifecycle. See [`placement`](#placement). |
| `permissions` | map | no | Operation to the roles allowed to perform it. See [Permissions](#permissions). Missing or empty grants nobody, unless `public` is true. |
| `operation_rules` | list | no | Names operations by path and method. See [`operation_rules`](#operation_rules). |
| `tenant` | string | no | Only this org may call; uses `permissions`. Not with `tenant_permissions` or `public`. |
| `tenant_permissions` | map | no | Org to its own permissions map. Replaces `permissions`; not with `tenant` or `public`. |
| `public` | bool | no | `true` skips authentication entirely. Default `false`. |
| `upstream_auth` | object | no | A credential Amoeba sends to the app on every request. See [`upstream_auth`](#upstream_auth). |
| `local_upstream` | bool | no | Call the app as a local client: drop the browser's `Origin`, send `Host: localhost:<port>`. For apps that refuse remote or browser callers, such as many MCP servers. Default `false`. |
| `resources` | object | no | Footprint while running, for capacity checks. See [`resources`](#resources). |
| `schema` | object | no | Settings and secrets the installer provides. See [`schema`](#schema). |
| `interface` | object | no | How callers use the app, shown by the console. See [`interface`](#interface). |
| `calls` | list | no | Other services this app calls on behalf of its caller. See [Calling other services](#calling-other-services). |
| `sandbox` | object | no | How the app's containers are confined; safe defaults apply when absent. See [`sandbox`](#sandbox). |
| `rate_limit_per_minute` | integer | no | Requests each caller may make per minute; `0` is unlimited. Default: the gateway's (600). |
| `flow` | object | no | What calls to the app can do with data, for the flow guard. See [`flow`](#flow). |
| `files` | list | no | Folders Amoeba keeps and mounts read-only into the container. See [`files`](#files). |
| `data` | list | no | Writable folders kept across restarts and upgrades. See [`data`](#data). |

## `app`

Exactly one form, chosen by `type`.

**Single image**

| Field | Type | Meaning |
|---|---|---|
| `type` | `image` | |
| `image` | string | Image reference, e.g. `lightpanda/browser:latest` or `ghcr.io/org/app@sha256:...`. |
| `command` | list of strings | Replaces the image's `CMD`; its `ENTRYPOINT` stays, as with the arguments after the image in `docker run`. Use it to run a published image in another mode instead of building a new one. Each entry must be non-empty. Write `${PORT}` where the app needs its port (`["--port", "${PORT}"]` or `["--port=${PORT}"]`): it becomes `placement.port`, so the number appears once. No other `${...}` is allowed. |

The container also gets the env var `PORT` set to `placement.port`, so apps that read `PORT` need no command at all. Because of that, an image app's `schema` must not declare `PORT`.

**Compose stack**

| Field | Type | Meaning |
|---|---|---|
| `type` | `compose` | |
| `compose_file` | string | Path of the compose file inside the package, e.g. `compose.yaml`. Amoeba checks it at install, see [below](#what-a-compose-file-may-not-do). |
| `primary_service` | string | The compose service Amoeba routes to. Defaults to `name`. |

Environment values from `schema.env` are available to the compose file as `${KEY}`, and secrets under a service's `environment` by name (`- KEY`). No other variable of the gateway is.

#### What a compose file may not do

Whoever may deploy an app must not get the Docker host with it, so an install is refused (400) when the compose file reaches outside the app's own containers. The error names the service, the setting and what to write instead. `amoeba-admin check-app` reports the same.

| Refused | Use instead |
|---|---|
| `privileged`, `devices`, `gpus`, `runtime`, `use_api_socket`, `provider` | Nothing: compose apps get no host devices or Docker access. |
| `cap_add` beyond Docker's default capabilities | `CHOWN`, `NET_BIND_SERVICE`, `SETUID` and the other defaults, after `cap_drop: [ALL]`. |
| `security_opt` other than `no-new-privileges:true` | Leave Docker's seccomp and AppArmor profiles on. |
| Host paths and the Docker socket in `volumes`, `volumes_from` | A named volume declared as `data: {}`, without `external`, `name`, `driver_opts` or another driver. |
| `network_mode`, `pid` and `ipc` of the host or another container; `uts`, `userns_mode`, `cgroup`, `cgroup_parent` | `service:<name>` for another service of the same file. |
| Networks with `external`, `name`, `ipam`, `driver_opts` or a driver other than `bridge` | `amoeba-net` (`external: true`), and plain networks between the app's own services. |
| `build`, `env_file`, `label_file`, `extends`, `include`, `secrets`, `configs` other than `content` | A published image, `environment`, `schema.secrets`, and one complete file. |
| `post_start`, `pre_start`, `pre_stop`, a `logging` driver other than `json-file`, `local` or `none` | The image's own command. |
| `container_name`, `hostname`, a network alias or a service named like one of Amoeba's own containers (`amoeba`, `orchestrator`, `socket-proxy`, `amoeba-caddy` and the like) | Another name, written without a variable. |
| `${VAR}` in any setting above | The value itself. Variables are fine in `image`, `command`, `environment` and the like. |
| YAML tags (`!reset`, `!override`), duplicate keys, more than one document | Plain YAML. Anchors and `<<` work. |

A setting not known to Amoeba is refused too. In `schema`, a compose app cannot use names Docker reads itself, such as `PATH`, `HTTPS_PROXY`, `DOCKER_*` and `COMPOSE_*`, and its `env` values are one line each.

Amoeba stores the checked file, not the original, and uses nothing else from the package beside it: a `.env` or override file is ignored. Apps installed before this check keep running as they are. To apply it, uninstall the app and install it again: installing over a running stack starts its existing containers.

## `placement`

| Field | Type | Meaning |
|---|---|---|
| `port` | integer | **Required.** The port the app listens on inside its container, and the value of `${PORT}` and the `PORT` env var. If nothing answers there, the install fails with "nothing answered on port N", plus the port the image suggests when it differs. |
| `cooldown_seconds` | integer | Idle time before Amoeba stops the app (scale to zero). Omit to keep it running. The next request starts it again. |
| `startup_timeout_seconds` | integer | How long a start waits for `port` to open before the app counts as not ready. Omit for the gateway default (30 s, `AMOEBA_READINESS_TIMEOUT_MS`). Set it for apps that take minutes to boot, such as large JVM apps. |
| `machine` | string | Machine to place it on, when the gateway manages several. |
| `runtime` | string | OCI runtime for the Docker driver, e.g. `runsc` (gVisor). Must be installed on the host. |

## Permissions

Every request maps to one operation name; `permissions` lists the roles allowed to perform it. Without `operation_rules`, the operation comes from the HTTP method:

| Method | Operation |
|---|---|
| `GET`, `HEAD` | `read` |
| `POST` | `add` |
| `PUT`, `PATCH` | `update` |
| `DELETE` | `delete` |

```yaml
permissions:
  read: [admin, analyst]
  add: [admin]
```

**MCP tools.** For an MCP app, `tool:<name>` lists the roles that may call that tool, on top of the request's own operation (`add` for MCP). `tool:*` covers tools without their own entry. A batch of calls needs every one allowed.

```yaml
permissions:
  add: [analyst, admin]           # use the MCP server at all
  tool:delete_invoice: [admin]    # only admins may delete
```

The gateway also pins an MCP app's tools: it records each tool's definition when the app is first ready, reads them again after each start and every five minutes, and refuses calls to a tool that is new or changed since (`403`, reason `tool-not-approved`) until an admin approves the current list. That stops a server from quietly rewording a tool to steer agents. Approve with the console's *Approve current tools* button or `POST /admin/apps/<name>/tools/approve`. Reinstalling the app re-pins its tools.

Tokens issued from the console's Token dialog carry the role `mcp:<name>`. List it to let those tokens call the app. MCP over HTTP posts every call, so MCP servers need `add` (and `read` for the event stream, `delete` to end a session).

## `operation_rules`

Ordered rules that name operations, so `permissions` can grant them separately. The first match wins; no match falls back to the method mapping above.

| Field | Type | Meaning |
|---|---|---|
| `operation` | string | The name to use in `permissions`, e.g. `loans.read`. |
| `match_type` | `path` or `http_method` | Default `http_method`. |
| `path` | string | For `path` rules: the subpath after `/v1/<name>/`. `{id}` and `*` match one segment; a trailing `**` matches the rest. |
| `values` | list | For `path` rules, the methods it applies to (empty means any). For `http_method` rules, the methods. |

```yaml
operation_rules:
  - operation: loans.read
    match_type: path
    path: tables/loans/**
    values: [GET]
permissions:
  loans.read: [analyst]
```

## `upstream_auth`

For apps that require a credential on every request. Callers never see it: they authenticate to Amoeba with their own token, and Amoeba adds this one.

| Field | Type | Meaning |
|---|---|---|
| `type` | `bearer_static` or `custom_header` | `bearer_static` sends `Authorization: Bearer <secret>`. |
| `secret` | string | A key declared in `schema.secrets`. |
| `header_name` | string | Required for `custom_header`. |

## `resources`

| Field | Type | Meaning |
|---|---|---|
| `memory` | string | e.g. `512Mi`, `1Gi`. |
| `cpu_cores` | integer | |
| `gpu_vram` | string | e.g. `8Gi`. |

## `schema`

The inputs an installer fills in. The console's deploy form shows exactly these.

**`schema.env`**: non-secret settings, passed to the app as environment variables. Declare every variable the app reads that an installer may need to set; the install refuses keys it does not declare.

| Field | Type | Meaning |
|---|---|---|
| `description` | string | Shown next to the input. |
| `type` | `string`, `number`, `integer` or `boolean` | Default `string`. Values are checked against it; `boolean` means `true` or `false`. |
| `required` | bool | Default `false`. When `true` and there is no `default`, the install fails unless the installer gives a value. |
| `default` | string | Used when the installer leaves it empty. Must itself match `type` and `options`. |
| `options` | list | Allowed values; the console shows a dropdown. Must not be empty. |

An empty value counts as not given: the default applies, or the variable is left unset.

```yaml
schema:
  env:
    REGION:
      description: Region to serve
      required: true              # no default: the installer must choose
      options: [eu, us, ap]
    LOG_LEVEL:
      default: info
      options: [debug, info, warn]
    WORKERS:
      type: integer
      default: "4"
```

**`schema.secrets`**: sensitive values, stored in Amoeba's secrets directory, never in the catalog or package.

| Field | Type | Meaning |
|---|---|---|
| `description` | string | Shown next to the input. |
| `required` | bool | Default `true`. An optional secret left empty is not set in the app's environment. |
| `validation_pattern` | string | Regex the value must match, e.g. `^postgres(ql)?://`. |
| `inject` | `env` or `proxy` | `env` (default) sets it in the container environment. `proxy` keeps it on the gateway and sends it as `X-Amoeba-Secret-<KEY>` per request. |
| `file` | string | Path in the package of an age-encrypted file holding the value, decrypted at install. |

Secret keys become file names and header suffixes: letters, digits, `_`, `-` and `.`, starting with a letter, digit or `_`.

## `interface`

How callers use the app. The console shows it after deploy, starts its Test dialog with `try`, and uses `path` in the MCP client config it generates with a token.

| Field | Type | Meaning |
|---|---|---|
| `type` | `mcp`, `openapi`, `http` or `cdp` | The protocol. `cdp` is browser automation over a WebSocket: Playwright's `connectOverCDP("wss://<amoeba>/v1/<name>/", { headers: { Authorization: "Bearer <token>" } })`. |
| `path` | string | Where the API lives under `/v1/<name>`, starting with `/`, e.g. `/mcp`. |
| `summary` | string | One or two sentences on how to call it. |
| `docs` | URL | Documentation for the API. |
| `try` | object | A sample request: `method` (`GET`, `POST`, `PUT`, `PATCH`, `DELETE`), `path` (starts with `/`) and optional JSON `body`. |

## `sandbox`

An app installed from a package runs confined, so code an AI just wrote can't do much harm if it is wrong or tricked. The defaults:

| Field | Default | Meaning |
|---|---|---|
| `read_only_root` | `true` | Root filesystem read-only. `/tmp`, `/run` and `/var/tmp` stay writable by any user (in memory, 64 MB each, files there cannot be executed directly). Point caches at them with env defaults in `schema.env` (e.g. `HOME: {default: /tmp}`), or mount config with [`files`](#files). |
| `egress` | `false` | Outbound connections. Off, the app reaches only the gateway: no internet, no other apps. Turn on for apps that call outside APIs, browse the web, or use a database elsewhere. |
| `run_as_root` | `false` | An image that runs as root runs as user 65534 (nobody) instead. Images with their own non-root user keep it. |
| `pids_limit` | `256` | Most processes and threads. |
| `capabilities` | `[]` | Linux capabilities added back after all are dropped, e.g. `NET_BIND_SERVICE` to listen below port 1024. `ALL` and `SYS_ADMIN` are refused. |
| `networks` | `[]` | Other Docker networks to join, by name, e.g. the one your PostgreSQL container is on. An admin must have [registered](#networks-an-app-may-join) each one. |

Apps also get `no-new-privileges` and, without `resources.memory`, a 1 GiB memory limit.

```yaml
sandbox:
  egress: true                 # it browses the web
  capabilities: [NET_BIND_SERVICE]
```

**Its own network.** On Docker, each app gets a network shared only with the gateway (`amoeba-app-<name>`), so no app can reach another app's port and skip the gateway's checks. Apps with `egress` also join `amoeba-egress`, where containers cannot reach each other.

Amoeba gives each network a small address range of its own from `10.213.0.0/16`: a /28 for a single container, a /26 for a compose app. That fits thousands of apps per host, with no change to Docker's settings. If that range is already in use on your network (a VPN, say), set `AMOEBA_APP_SUBNET_POOL` on the gateway to another one, such as `10.250.0.0/16`. Networks made before this keep the range Docker gave them.

Compose apps' `amoeba-net` network is renamed to it at install, and the primary service and every service that names no network join it. Without `egress`, the stack's own networks are internal too, so its services reach each other but not the internet. On a Mac with Apple containers, each app gets a host-only network. Services written by hand into `services.json`, and apps installed before this, keep the shared network and no sandbox until reinstalled.

### Networks an app may join

An app joins only the networks an admin lists in `AMOEBA_APP_NETWORKS` in the gateway's environment, as names separated by commas. With the Compose files of this repository, put it in `.env` and run `docker compose up -d` again:

```bash
AMOEBA_APP_NETWORKS=crm-db,reports-db
```

An install that asks for another network is refused, and the error names it. An app installed before this keeps running on its network, with a warning in the gateway's log at each start, but cannot be installed again until the network is registered.

Networks of Amoeba and of other apps are refused even when they are listed: `amoeba-net`, `amoeba-egress`, `amoeba-app-*`, those of other compose apps and stacks, and every network the gateway's own container is on. An installed app that uses one is stopped. To share a database, give it a Docker network of its own that the gateway is not on, and register that one. Apps on the same network can reach each other there.

A compose app cannot be named `amoeba`, like the Compose project the gateway itself runs in, or `amoeba-app-...`: Docker would give it Amoeba's own networks. One installed before this is stopped; uninstall it and install it under another name.

### Names an app may not use

An app cannot be named like one of Amoeba's own containers, and a compose app cannot give that name to a service, `container_name`, `hostname` or network alias: Docker would let its container answer in their place. These are `amoeba`, `orchestrator`, `socket-proxy`, the `container_name`s in this repository's Compose files (`amoeba-caddy`, `amoeba-orchestrator`, `amoeba-socket-proxy`, `amoeba-cloudflared`, `amoeba-openai-tunnel`, `amoeba-prometheus`, `amoeba-grafana`, `amoeba-jaeger`), and the name of the gateway's container if you gave it another one. Other names that start with `amoeba-` are free.

An app installed before this keeps running, with a warning in the gateway's log at each start: uninstall it and install it under another name. An image app named like an existing container of Amoeba does not start, and the container is left alone.

## `files`

Folders of files the app reads but cannot change: scripts, SQL definitions, prompts, report templates. Amoeba keeps them and mounts each one read-only into the container, and an admin changes them over the API without rebuilding the image. Image apps only.

| Field | Required | Meaning |
|---|---|---|
| `mount` | yes | Absolute path inside the container, e.g. `/scripts`. Not `/`, and not on or under `/proc`, `/sys`, `/dev`, `/tmp`, `/run` or `/var/tmp`. |
| `description` | no | What the folder holds, shown to admins. |
| `seed` | no | A folder in the package copied in on first install. |
| `max_bytes` | no | Most bytes the folder may hold. Default 1 MiB, at most 64 MiB. |

```yaml
files:
  - mount: /scripts
    description: Lightpanda replay scripts
    seed: scripts            # scripts/ in this package
```

Each folder's name in the API is the mount path's parts joined by `-` (`/app/sql` is `app-sql`). An admin token, or a Deploy token for an app its user deployed, can then:

```bash
curl -H "Authorization: Bearer $TOKEN" $AMOEBA/admin/apps/replay/files                       # folders and files, with sizes and SHA-256
curl -H "Authorization: Bearer $TOKEN" $AMOEBA/admin/apps/replay/files/scripts/compare.js    # one file
curl -X PUT --data-binary @compare.js -H "Authorization: Bearer $TOKEN" \
     $AMOEBA/admin/apps/replay/files/scripts/compare.js                                       # write it
curl -X DELETE -H "Authorization: Bearer $TOKEN" $AMOEBA/admin/apps/replay/files/scripts/old.js
curl -H "Authorization: Bearer $TOKEN" $AMOEBA/admin/apps/replay/file-history                 # who changed what
```

- **The app sees a change at once.** Each write replaces the file in one step, so the app never reads half of it. Nothing restarts; an app that loads its files only at start needs a restart (`docker restart <name>`) to pick them up.
- **Upgrades keep the files.** Reinstalling the same app keeps what is there, so an admin's edits survive; the seed is only copied into a folder that does not exist yet. Another app taking the name starts from its own seed. Uninstalling deletes them.
- **Every change is recorded** in `/etc/amoeba/audit/files.jsonl`: who, when, the file, and its SHA-256 before and after. Seeded files are recorded as made by `install`.
- **Not for secrets.** The files are readable by the app's user; use [`schema.secrets`](#schema) for credentials.
- **Names**: letters, digits, `_`, `-` and `.`, up to 8 folders deep. Names starting with `.` are refused.

**Docker 26 or newer** is needed when Amoeba keeps its state in a Docker volume (the quick start, the public setup and the hardened setup), because each app's folder is mounted as a subpath of that volume. Older Docker refuses to start the app with a message saying so. With `./config` bind-mounted (`docker-compose.yml`) or Amoeba running natively, the folder is bind-mounted and any Docker version works. Apple containers bind-mount it too.

## `flow`

Labels for the **flow guard**, which stops prompt-injection leaks. An agent that reads a web page with a hidden instruction, then reads your database, could be told to send the data out. Once a user's recent calls (the last 60 minutes) have read both untrusted input and private data, Amoeba refuses calls to anything that sends data out, with a message naming why.

| Field | Meaning |
|---|---|
| `private_data` | Returns data that must not leak: a database, private files or repositories. |
| `untrusted_input` | Returns content someone outside could have written: web pages, search results, issues, emails. |
| `sends_out` | Can send data outside: fetch any URL, send a message, post publicly. |
| `confirm` | Ask the user to confirm each call before it runs (see below). Not a flow label: the guard ignores it. |
| `tools` | Labels for single MCP tools, replacing the app's for that tool. |

```yaml
flow:
  private_data: true
  tools:
    create_issue: { sends_out: true }      # posting is a way out
    search_issues: { untrusted_input: true, private_data: true }
    delete_repo: { private_data: true, confirm: true }   # ask first, every time
```

Without `flow`, labels are derived: declared secrets mean `private_data`, and `sandbox.egress: true` means `untrusted_input` and `sends_out`. Set `flow: {}` for an egress app that does neither, such as one that only calls a fixed internal API.

`AMOEBA_FLOW_GUARD=monitor` logs and records what would be refused without refusing; `off` turns it off. `GET /admin/flow` shows sessions, refused calls and confirmations; `POST /admin/flow/clear` with `{"session": "<org>/<user>"}` lets a user's agent continue.

**Confirm before write.** Through `/mcp` or `/mcp/hub`, a call the guard would refuse, or a tool marked `confirm: true`, is put to the user before it runs and before its app wakes, when the client speaks MCP 2026-07-28 and declared elicitation. The form names the app, the tool, the arguments and why; a yes runs that one call, anything else is a tool error. Other clients, and plain `/v1` callers, are refused as before (`/v1` answers 403 `flow-blocked` or `confirmation-required`). `AMOEBA_CONFIRM=refuse` never asks. MCP tool annotations such as `destructiveHint` are not used: mark the tools that delete, pay or publish. See [MCP server](mcp-server.md#confirm-before-write) for the details and the trust assumption.

## `data`

Writable folders the app keeps across restarts, recreations and upgrades. An app's container is recreated when its settings change, and its root filesystem and `/tmp` are thrown away each time; anything it must keep goes here: downloaded models, installed packages, files its users save. Image apps only.

| Field | Required | Meaning |
|---|---|---|
| `mount` | yes | Absolute path inside the container, e.g. `/root/.ollama`. Same rules as `files`; parts may start with `.`. It may not overlap a `files` or another `data` mount. |
| `description` | no | What it holds. |
| `backup` | no | Default `true`. Set `false` for what downloads again (models, package caches): `amoeba-admin backup` then leaves it out. |

```yaml
data:
  - mount: /root/.ollama       # pulled models, GBs
    backup: false
  - mount: /files              # what users save
```

- **Kept:** across restarts, sleeps, recreations and upgrades of the same app.
- **Removed:** when the app is uninstalled, or another app is installed under its name.
- **Writable by any user** of the container, so an image's own user, 65534 or root all work.
- **No size limit:** it uses the host's disk.
- Mounted the same way as `files`, so it also needs Docker 26 or newer when Amoeba keeps its state in a Docker volume.

## Verifying the caller

The gateway sends an app the caller's identity as `x-amoeba-user`, `x-amoeba-org` and `x-amoeba-roles`, and signed, as `x-amoeba-identity`: an EdDSA (Ed25519) JWT with `sub`, `org_id`, `roles`, `aud` (the app's service name), `iss: amoeba` and a five-minute `exp`. An app that makes access decisions should verify it rather than trust the plain headers, which anyone who reaches the app directly could send. Every app container has what it needs:

- `AMOEBA_IDENTITY_PUBLIC_KEY`: the gateway's Ed25519 public key, base64url without padding.
- `AMOEBA_SERVICE_NAME`: the app's own name, the expected `aud`.

```js
import { jwtVerify, importJWK } from 'jose';
const key = await importJWK({ kty: 'OKP', crv: 'Ed25519', x: process.env.AMOEBA_IDENTITY_PUBLIC_KEY }, 'EdDSA');
const { payload } = await jwtVerify(req.headers['x-amoeba-identity'], key, {
  audience: process.env.AMOEBA_SERVICE_NAME, issuer: 'amoeba',
});
// payload.sub, payload.org_id, payload.roles
```

The database service does this and refuses requests without a valid token.

## Calling other services

An app that uses another Amoeba service, such as a Playwright or Stagehand scraper that drives a hosted Lightpanda browser, should call it through the gateway as the person or agent that called the app:

```yaml
name: scraper
calls: [lightpanda]
permissions:
  read: [analyst]
```

Every request from a signed-in caller then carries the header `x-amoeba-caller-token`. The app sends it on, as `Authorization: Bearer <token>`, when it calls a listed service through the gateway:

```js
const browser = await chromium.connectOverCDP('ws://amoeba:8080/v1/lightpanda/', {
  headers: { Authorization: `Bearer ${req.headers['x-amoeba-caller-token']}` },
});
```

- **The called service checks the original caller's roles**, so both `scraper` and `lightpanda` must grant them. An analyst who may use the scraper but not the browser is refused by the browser.
- **The token works only on the services in `calls`**, lasts at most an hour (never past the caller's own token), and is revoked with the caller's token. The usage log shows such calls as `alice via scraper`.
- **Callers cannot send their own** `x-amoeba-caller-token`; the gateway drops it. Apps without `calls` never receive one, and neither do public apps.
- From inside an app container the gateway is `amoeba:8080` with the quick-start compose file, or `amoeba-orchestrator:8080` with `docker-compose.yml`.

## Validation

An install is refused, with a `400` naming the problem, when:

- `api_version` is not `v1`, `name` is empty or contains `/`, or `placement.port` is missing or `0`;
- `public` is combined with `tenant` or `tenant_permissions`, or `tenant` with `tenant_permissions`, or `tenant_permissions` with `permissions`;
- a secret key is unsafe, or `upstream_auth.secret` is not declared in `schema.secrets`, or `custom_header` has no `header_name`;
- a resource quantity cannot be parsed;
- an env field has an unknown `type`, empty `options`, or a `default` that does not match its `type` or `options`;
- an `interface` path does not start with `/`, `try.method` is not an HTTP method, or `docs` is not an http(s) URL;
- a `calls` entry is empty, contains `/`, or names the app itself;
- a `sandbox` field is unknown, `pids_limit` is outside 16 to 65536, or `capabilities` adds `ALL`, `SYS_ADMIN` or a malformed name;
- an `app.command` entry is empty or has a `${...}` other than `${PORT}`, or an image app's `schema` declares `PORT`;
- an `operation_rules` path pattern is invalid (for example `**` not at the end);
- a required secret is missing, a secret fails its `validation_pattern`, a required env value without a default is missing, an env value does not match its `type` or `options`, or the installer sends an env value or secret the manifest does not declare.

## Manifests generated from a name

The console's **MCP server by name** tab (and `POST /admin/by-name/preview` and `/admin/by-name/install`) writes a manifest for you from a name, in the same shape as the library's `mcp-fetch` and `mcp-filesystem`:

| You type | Looked up in | Runs as |
|---|---|---|
| `io.github.owner/server` (a reverse-DNS namespace, then `/`) | the [MCP Registry](https://registry.modelcontextprotocol.io) (`/v0/servers`), then its `packages` | its npm package, else its PyPI package, else an OCI image that serves HTTP |
| `npm:<pkg>` or a bare npm name such as `@scope/pkg` | npm | `npx --yes <pkg>@<version>` in `supercorp/supergateway:latest` |
| `pypi:<pkg>` | PyPI | `uvx <pkg>==<version>` in `supercorp/supergateway:uvx` |

Add `@<version>` (or `==<version>` for PyPI) to choose one. Without it the newest is used, and the manifest always pins the exact version npm or PyPI reports, so reinstalling runs the same code. What the generated manifest sets:

- `app.command`: Supergateway serving the stdio server over streamable HTTP at `/mcp` on port 3001, one process per MCP session.
- `placement.cooldown_seconds: 300`, so it scales to zero, and `local_upstream: true`.
- `permissions`: `admin` and the console token role `mcp:<name>`.
- `sandbox.egress: true` so the package can be downloaded; PyPI servers also get `run_as_root` and a writable root, as `mcp-fetch` does. `flow` marks it `untrusted_input` and `sends_out`.
- `data`: the npm or uv cache (`/cache` or `/root/.cache`, not backed up), so a restart does not download it again.
- `schema`: the registry's `environmentVariables`; `isSecret` ones go to `schema.secrets`. A required argument with no value becomes a required setting `MCP_ARG_<NAME>`, passed as `"$MCP_ARG_<NAME>"`.
- `version`, `description`, `author` and `interface` from the package.

Servers the registry lists only as hosted `remotes`, packages on another npm or PyPI registry, and images that speak only stdio are refused. `AMOEBA_MCP_REGISTRY_URL`, `AMOEBA_NPM_REGISTRY_URL` and `AMOEBA_PYPI_URL` point the lookups at a mirror.

## Adding an app to the App library

The console's App library lists ready-made packages for known images, so users can deploy them without knowing their port, command or API. To add one:

1. Create `library/<id>/amoeba.yaml` with an `interface` block.
2. Add an entry to [`library/index.json`](../library/index.json): `id`, `title`, `summary`, `tags`, the `images` (without tags) and GitHub `repos` that should find it, and `package`. `build.rs` bundles the folder.
3. Run `cargo run --bin amoeba-admin -- check-app library/<id>` and `scripts/check-library-app.sh <id>`.

[Adding a library app](library-apps.md) walks through an example, the sandbox and what reviewers look for.
