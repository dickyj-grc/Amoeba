# Deploy

How a service gets from the web console to the catalog: optionally build an image from source, then install it as an image app package.

Installing the package and handling its secrets is covered in [[secrets#Console deploy]].

## Source builds

The console's Git and Dockerfile tabs have no image yet, so Amoeba builds one on its own host and the deploy then runs that tag.

`POST /admin/apps/:name/build` (admin only) is [[src/routing/apps_admin.rs#build_app_image]]; the work is [[src/apps/build.rs#build_image]]. It returns `{image, log}`, or `422` with `{error, log}` when the clone or build fails. The log keeps the last 500 lines.

- `{"source":"git","url","ref"?}`: shallow-clone the repo and build with its root `Dockerfile`, or with nixpacks when there is none and nixpacks is installed ([[src/apps/build.rs#choose_builder]]).
- `{"source":"dockerfile","dockerfile","context_url"?,"context_ref"?}`: build the pasted Dockerfile. If `context_url` is set, the repo is cloned as the build context and the pasted file replaces its Dockerfile.

The tag comes from [[src/apps/deploy.rs#image_reference]]: `amoeba/<name>:latest`, or `<AMOEBA_REGISTRY>/<name>:latest` with a push when that variable is set. Each build runs in a fresh temp directory. Clone times out after 2 minutes, build after 15 ([[src/apps/build.rs#build_timeout]]: `AMOEBA_BUILD_TIMEOUT_SECS` overrides it, for large projects). The request blocks until the build finishes; [[deploy#Source builds#Live progress]] shows what it is doing meanwhile.

The MCP server's `deploy_service` tool has its own build code in `src/bin/amoeba-mcp.rs`; it does not call this endpoint.

### Live progress

A build can take many minutes, so its output is visible while it runs, and it can be stopped.

[[src/apps/build.rs#BuildProgress]] collects each command's output line by line as it arrives (BuildKit in plain mode), keeping the last 500 lines. The gateway keeps the latest build per app name in memory.

- `GET /admin/apps/<name>/build` ([[src/routing/apps_admin.rs#build_status]]): `{state, step, elapsed_seconds, log}`, where `state` is `running`, `succeeded`, `failed` or `cancelled`, and `log` is the newest 200 lines. 404 when there has been no build since the gateway started.
- `DELETE /admin/apps/<name>/build` ([[src/routing/apps_admin.rs#cancel_build]]): stops the running build. Each command runs in its own process group and the whole group is killed, so `docker` helpers stop too. The pending build request answers 422 `cancelled`.
- A second build for the same name while one runs is 409.

The console's deploy dialog polls the status every 2 seconds ([[web/src/lib/deployPackage.ts#fetchBuildStatus]]) while its build request is pending, showing elapsed time, the current command, the log tail and a "Stop build" button.

### Input checks

Everything a caller sends is checked before any command runs, because the values become `git` and `docker` arguments.

- Service name: lowercase `[a-z0-9][a-z0-9._-]*`, since it becomes the image tag ([[src/apps/build.rs#validate_image_name]]).
- Git URLs: `https://` only, which rules out `file://`, `ext::` and option-looking values ([[src/apps/build.rs#validate_git_url]]). The URL is passed after `--`.
- Refs: no leading `-`, no `..`, only `[A-Za-z0-9._/-]` ([[src/apps/build.rs#validate_git_ref]]).
- Dockerfile: non-empty, at most 64 KiB.

Git runs with `GIT_TERMINAL_PROMPT=0` so a private repo fails instead of hanging.

### Apple container builds

On a gateway whose machines all use `apple-container` (native mode on macOS), source builds use Apple's `container build`, so the image lands where Apple containers run from.

[[src/config/watcher.rs#catalog_uses_apple_container]] picks the engine; [[src/apps/build.rs#choose_builder]] then builds a repository's Dockerfile with `container build` and refuses a repository without one, since nixpacks drives Docker. With `AMOEBA_REGISTRY` set the tag is pushed with `container image push`.

- **Native architecture only:** `--platform linux/<host arch>`; an emulated build is many times slower.
- **Builder size:** `AMOEBA_BUILD_CPUS` and `AMOEBA_BUILD_MEMORY` (e.g. `8G`), else every host CPU and half the host's memory ([[src/apps/build.rs#default_build_memory]]). The builder's own default is small. Sizes apply only when the builder VM starts; `container builder delete` resizes it.
- **Warm cache:** the builder VM keeps running between builds, so its layer cache survives; an unchanged rebuild takes well under a second.
- **No pull of a local build:** the readiness probe skips `container image pull` when `container image inspect` finds the tag, as the Docker path does; pulling a tag built only on this host fails at Docker Hub.

### Console flow

The deploy form builds first for the Git and Dockerfile tabs, then installs the returned tag exactly like the Docker image tab.

[[web/src/lib/deployPackage.ts#buildRequestFor]] maps the tab to a build request and [[web/src/lib/deployPackage.ts#requestBuild]] posts it. On failure the modal shows the error and the last 40 log lines. The button reads "Building image..." and then "Deploying...".

## Service tokens

The console's token dialog issues a scoped JWT (role `mcp:<service>`) for one service. The token is shown once; the user keeps it in their AI app's MCP settings, like an API key.

[[web/src/lib/serviceToken.ts#mcpClientConfig]] builds an `mcpServers` entry pointing at `<console origin>/v1/<service>/<mcp path>` with the token as a bearer header. Copy falls back to a selected textarea where the Clipboard API is unavailable (plain-http consoles reached by IP).

### Lifetime, list and revoke

`POST /admin/apps/<name>/token` takes `ttl_seconds` (1 minute to 366 days, default 1 hour), a `label`, `org_id` and, from an admin only, `request_id_authority` ([[gateway#Request records#Issuing a trusted token]]) ([[src/routing/apps_admin.rs#issue_service_token]]). The console defaults to 30 days because AI clients keep the token in their config.

`GET /admin/apps/<name>/tokens` lists unexpired tokens for the service, metadata only. `DELETE /admin/apps/<name>/tokens/<jti>` adds the `jti` to the persisted revocation list, so the token is rejected from then on ([[src/routing/apps_admin.rs#revoke_service_token]]).

### Registry

[[src/auth/issued.rs#IssuedTokenStore]] records each issued token's `jti`, label, org, role and expiry in `issued_tokens.json` next to the catalog, never the token, so the file cannot be replayed. Expired entries are dropped on the next write.

## Console refresh

The service list refreshes every 3 seconds without visible churn: background refreshes do not show a loading state, and an unchanged result keeps the old list so nothing re-renders.

The list is sorted by name on the server ([[src/apps/manager.rs#AppManager#list_installed]]) and in the console. The catalog is a map, so before sorting the rows changed order on every refresh. [[web/src/lib/services.ts#sameServices]] decides whether a refresh changed anything. Refreshes pause while the browser tab is hidden.

Between refreshes only the sleep countdown moves: the table ticks once a second while a service counts down (see [[gateway#Gateway#Service status#Sleep countdown]]), and the countdown's time is kept stable across refreshes so it does not defeat the unchanged-list check.

## App library

Ready-made app packages for known images, so a user deploys one without knowing its port, start command or API. The console's first deploy tab searches it.

`library/index.json` lists each app's title, summary, tags, the image names and GitHub repos that find it, and its package folder. `build.rs` embeds each package's `amoeba.yaml` and compose file, and [[src/apps/library.rs]] serves that bundle, so the library works offline and ships with each release. The Dockerfile copies `build.rs`, `library/` and `examples/app-packages/` for that.

A mock API is the same kind of package. `library/twilio-preview` runs `mockoon/cli` against Mockoon's Twilio Preview sample, with `sandbox.egress` so the container can download that file. The responses are sample data, not Twilio's.

- `GET /admin/library` ([[src/routing/apps_admin.rs#list_library]]) lists entries with what the console needs: image, command, port, interface, and the env and secret inputs from the manifest's `schema`.
- `GET /admin/library/<id>` returns one entry.
- `POST /admin/library/<id>/install` ([[src/routing/apps_admin.rs#install_from_library]]) takes `{name?, public?, env, secrets, replace?, overrides?}`.

Servers not in the library can be installed by their MCP Registry, npm or PyPI name instead ([[install-by-name]]).

### Install from the library

The install builds the package zip from the bundled files and installs it exactly like an upload, through the same readiness probe.

[[src/apps/library.rs#package_zip]] applies the installer's name and `public` choice to the manifest. A rename also renames the console token role `mcp:<old>` in its permissions, so tokens issued for the new name work. Names follow the image-name rule (lowercase), as in the deploy form. The install records `source: {kind: library, id}`; a name already in use needs `replace` ([[deploy#App library#Name conflicts and settings]]). The console's "Adjust" changes go as `overrides`, with a renamed app's `mcp:<old>` grants rewritten by [[web/src/lib/settings.ts#renameTokenRole]].

### Start command

`app.command` in a manifest replaces the image's `CMD` (the entrypoint stays), so a published image can run in another mode without a build, e.g. Lightpanda's MCP server instead of its CDP server.

`${PORT}` in it becomes `placement.port` ([[src/apps/schema.rs#expand_command]]), so the port is written once; any other `${...}` fails the install. Image apps also get `PORT` in their env, so their `schema` must not declare it.

It is stored, expanded, as `container.command` in the catalog. The Docker driver sets it as the container's `Cmd`; the Apple driver appends it after the image in `container run` ([[src/lifecycle/apple_container.rs#AppleContainerDriver#run_args]]).

### Name conflicts and settings

An install onto a name another service holds is refused with 409, unless `replace` is set, so a deploy never silently replaces a working service.

Each service records where it came from as `source` ([[src/config/schema.rs#AppSource]]): `library` with the app's id, or `package` for uploads and the console's other tabs. Reinstalling the same source is an upgrade; [[src/apps/manager.rs#check_name_free]] words the refusal with the existing source.

`overrides` ([[src/config/schema.rs#AppOverrides]]) hold how a site runs an app: permissions, public, memory, CPU and idle stop (`0` keeps it running). They are applied over the manifest at install, kept when the same source is reinstalled, and dropped when another app replaces the name. `PATCH /admin/apps/<name>/settings` ([[src/routing/apps_admin.rs#update_app_settings]]) changes them later; a memory or CPU change stops a running container so the next request recreates it. A permission change through `PATCH /admin/apps/<name>` is recorded as an override too. `GET /admin/apps/<name>` reports `source`, the current `settings` and the `overrides`.

The console shows the same form ([[web/src/components/SettingsFields.tsx#SettingsFields]]) as "Adjust" before a library deploy and as each service's Settings dialog, sending only changed fields ([[web/src/lib/settings.ts#changedSettings]]). Typing a taken name shows who holds it, with "Use <name>-2" and "Replace it"; the Git and Dockerfile tabs check before building.

### Pulls have a time limit

An image pull that outlasts `AMOEBA_PULL_TIMEOUT_SECS` (default 15 minutes) is stopped, and the app reports the error instead of staying "being prepared" forever.

[[src/apps/manager.rs#run_pull]] runs the `docker pull`, `container image pull` or `docker compose pull` and kills it at the limit. A pull from a registry that stalled once kept an app waiting for over ten minutes with no error.

### Changed specs recreate the container

Reinstalling an app (e.g. Lightpanda from the Docker Image tab, then from the library) must run the new spec, not restart the old container under the same name.

Both drivers label each container `amoeba.spec` with a fingerprint ([[src/lifecycle/driver.rs#spec_fingerprint]]) of its image, command, env (secrets included), memory, CPU, runtime and network. On start, a container whose label differs or is missing is deleted and recreated. Anything kept only in the container's own filesystem is lost then, as it is on any reinstall.

### Declared settings

`schema.env` lists every setting an installer may set; install refuses undeclared keys, a missing `required` value without a default, and values that miss their `type` or `options`.

Types are `string`, `number`, `integer` and `boolean` ([[src/apps/schema.rs#EnvField#check]]). An empty value counts as not given, so the default applies ([[src/apps/manager.rs#resolved_env]]); compose apps get the same values in their `.env`. Manifests are checked too: unknown types, empty `options` and defaults that fail their own rules are refused. The library tab shows `options` (and booleans) as a dropdown and marks required settings.

### Bundled packages

A test keeps the library honest: every index entry is bundled, its manifest validates, declares an `interface`, lists its image, and each bundled file equals the file on disk.

Every folder under `library/` must be in the index. Example packages are reused from `examples/app-packages/` rather than copied.

### Extra catalog

Further one-click apps live under `library/`. Each is a published HTTP image with its port, command and secrets filled in. Apps that need a host folder, a GPU, or have no such image are left out.

Each runs under the default sandbox ([[gateway#Sandbox]]) and relaxes only what it needs, with a comment saying why: `egress` for apps that browse, call a SaaS API or a database elsewhere, or download models; env defaults or `files` that move writes into `/tmp`; `run_as_root` or a writable root only where an image keeps its files under `/root` or needs more than 64 MB. Stdio-only MCP images (fetch, filesystem) run behind Supergateway. MCP apps whose reads are both private and untrusted (GitHub, Atlassian) label only their writing tools `sends_out`, so the flow guard does not refuse their handshake. Piston needs a privileged container and does not start.

### Manifest reference

`docs/manifest.md` documents every `amoeba.yaml` field for people and AI tools, with `docs/amoeba.schema.json` as its machine-readable form, linked from the README and listed in `llms.txt`.

A test walks every bundled manifest against the schema ([[src/apps/check.rs#schema_problems]], shared with the checker) and fails when a manifest uses a key the schema lacks, so new fields cannot ship undocumented. `docs/index.md` makes `docs/` ready to serve with GitHub Pages.

### Settings reference

`docs/settings.md` lists every `AMOEBA_*` variable with its default and effect, grouped by topic, with the security ones marked, linked from the README and listed in `llms.txt`.

`tests/settings_reference.rs` collects what Amoeba reads: string literals in `src/`, `${AMOEBA_…}` in the Compose files (not the nightly test's) and `${AMOEBA_…:-default}` in the install scripts. It fails when one is not on the page, or the page lists one nothing reads. The backup marker `AMOEBA_BACKUP` and names with `_TEST_` are not settings.

### Checking a library app

`amoeba-admin check-app library/<id>` (or `--all`) checks a package before review, with errors that exit 1 and warnings that only print. `docs/library-apps.md` is the contributor guide.

[[src/apps/check.rs#check_package]] reads the folder from disk, so a new app is checked without a rebuild. In this repository it also finds the package's index entry ([[src/apps/check.rs#find_repo_root]]). [[src/apps/check.rs#check_all]] checks every index entry plus the library as a whole.

#### Errors

What an install, the build or the library test would refuse: the manifest does not parse, fails [[src/apps/manager.rs#validate_manifest]] or uses a key missing from `docs/amoeba.schema.json`.

Seed folders are read with the install's own [[src/apps/files.rs#seed_files]] and must hold files; a compose app's compose file must exist.

#### Index entry

A folder under `library/` needs an index entry whose `package` names it and whose `id` is the folder name. Its manifest needs an `interface`, a lowercase name, and an image listed in the entry's `images`.

A library compose app must name its file `compose.yaml`, the only one `build.rs` bundles. `--all` also reports duplicate ids and folders missing from the index.

`library/skills/` and `library/templates/` hold agent skills and the [[deploy#New-app scaffold]] templates, not apps, so [[src/apps/check.rs#NON_APP_FOLDERS]] keeps them out of the folder-in-index rule.

#### Warnings

What a reviewer would ask about: an image with no tag or `:latest`, `sandbox.egress` without a `flow` block, and no `interface.try`.

`read_only_root: false` or `run_as_root: true` without a YAML comment on the line or above it in its block ([[src/apps/check.rs#has_comment_for]]) also warns. Most library apps use `:latest` today, so that stays a warning.

#### Whole library

A test runs the checker over the real library, so every bundled app passes it with at most warnings.

### Sandbox run in CI

`.github/workflows/library-apps.yml` runs on pull requests that touch `library/`. It checks the changed apps, then runs each one in the sandbox with `scripts/check-library-app.sh`.

The script builds the gateway image from the checkout and starts it like the quick start (container `amoeba-libcheck`, volume `amoeba-libcheck-data`, the Docker socket, `AMOEBA_BOOTSTRAP=1`, `AMOEBA_SELF_CONTAINER`). It signs in as admin with `/etc/amoeba/admin-password` and installs each app from the library under its id, with dummy values for required settings and secrets.

It sends the app's `interface.try` through `/v1/<id>/…`, retrying while it answers 503 (up to 300 s). An app passes when the answer is not a 5xx and its container is still running; a failure prints `GET /admin/apps/<id>` and `docker logs <id>`. Images over 2 GB compressed (`docker manifest inspect`) are skipped with a notice. It removes only what it created: apps, gateway, volume, networks and images it pulled or built.

### Console library tab

The deploy dialog opens on "App library": search by name, tag, image (any tag or digest) or GitHub URL, pick an app, and fill only its declared inputs.

[[web/src/lib/library.ts#searchLibrary]] ranks exact image or repo matches first; [[web/src/lib/library.ts#normalizeQuery]] strips schemes, `.git`, tags, digests and `docker.io/`. When an image or repo typed in the Docker Image or Git tab is a library app ([[web/src/lib/library.ts#libraryMatch]]), the tab offers its library setup. After deploy, the service's `interface` shows in the table, starts the Test dialog with its sample request, and sets the MCP path in the token dialog.


### Slow start hint

A library app that sets `placement.startup_timeout_seconds` is marked "Slow to start: up to N min" in the library search and on its deploy card, so a long first start is expected.

The library index carries the value ([[src/apps/library.rs#LibraryEntry]]); [[web/src/lib/library.ts#slowStartLabel]] words it. Apps on the gateway default show nothing. While such an app boots, the services table shows its progress ([[gateway#Cold start cap#Per-app startup timeout]]).

## App files

Folders Amoeba keeps for an app and mounts read-only into its container: scripts, SQL definitions, prompts. An admin or the app's deployer changes them without a rebuild, and each change is recorded.

The app reads them but cannot change them, so changed logic is a person's decision (an admin's, or the deployer's for its own app), not the app's. [[src/apps/files.rs]] holds the storage, checks and audit log; [[src/apps/manager.rs#AppManager]] ties them to install, uninstall and the admin API.

### Declaring files

A manifest's `files` lists up to 8 folders by `mount` path, each with an optional `seed` folder from the package and a `max_bytes` limit (default 1 MiB, at most 64 MiB). Image apps only.

[[src/apps/files.rs#validate_manifest_files]] refuses a relative mount, `/`, anything on or under `/proc`, `/sys`, `/dev`, `/tmp`, `/run` or `/var/tmp`, two mounts stored under the same folder name, and unknown keys. A folder's name is the mount's parts joined by `-` ([[src/config/schema.rs#FileMount#id]]). The catalog keeps the list as `files` on the service; [[src/config/watcher.rs#validate_files]] refuses it on compose services.

### Seeded at install

Each folder lives at `<config dir>/files/<app>/<id>/`. On install, a folder that does not exist yet is created and its seed copied in; one that exists is kept.

So an upgrade of the same app keeps an admin's edits, while another app taking the name (a different [[src/config/schema.rs#AppSource]]) starts from its own seed: [[src/apps/manager.rs#AppManager#materialize_files]] removes the old folders first. Seeds are read and checked before anything is written, so a refused install leaves nothing behind. Uninstall deletes the app's folders.

The `files` root is `0700`, its folders `0755` and files `0644`: the container's user (often 65534) must read them, and the root keeps other host users out. `build.rs` embeds library packages' seed folders.

### Mounted read-only

Both container drivers mount each folder read-only at its path. The gateway may itself run in a container, so Docker is told where the folder really is.

[[src/lifecycle/sandbox.rs#files_source]] inspects the gateway's own container and finds the mount holding `<config dir>/files` ([[src/lifecycle/sandbox.rs#files_source_from_mounts]]). A named volume (`amoeba-data`) is mounted with a volume subpath, which needs Docker 26 (API 1.45); older Docker gets a clear refusal. A bind-mounted config dir, or a gateway running natively, gives a bind mount of the host path. Mounts are part of the container's spec label, so adding files recreates it. Apple containers get `--mount type=bind,…,readonly`.

Mounts are set when a container is created, which the hardened setup's socket proxy already allows; the volumes API stays blocked.

### Changing a file

`PUT` writes a whole file through a temporary file and one rename, so the app never reads half of it; the running app sees it at once and nothing restarts.

[[src/apps/files.rs#write]] refuses names that are hidden or leave the folder, a folder over its limit, and more than 1000 files. Writes are serialized with the catalog lock. Each write, delete and seeded file appends a line to `<config dir>/audit/files.jsonl` ([[src/apps/files.rs#AuditRecord]]): when, who (the token's subject, or `install`), the app, folder and path, and SHA-256 before and after.

### Admin API

Routes under `/admin/apps/<name>` for admins and the app's deployer ([[gateway#Personal tokens#Deploy tokens#Deployers change their own app files]]): `files` lists folders, `files/<folder>/<path>` reads, writes and deletes one file, and `file-history` returns the audit records.

[[src/routing/apps_admin.rs#list_app_files]] shows each folder's mount, limit, bytes used and files with SHA-256. Reading returns the bytes with `x-amoeba-sha256`. A missing app, folder or file is 404; a bad name or full folder is 400. The write route accepts bodies up to 64 MiB.

## App data folders

Writable folders an app keeps across restarts, recreations and upgrades: downloaded models, installed packages, files its users save. Each says whether backups include it.

A manifest's `data` lists up to 8 folders by `mount` (image apps only), with `backup` (default true). They live at `<config dir>/data/<app>/<id>`, or `cache/<app>/<id>` when `backup` is false, and `amoeba-admin backup` skips `cache/` ([[src/ops/backup.rs#CACHE_DIR]]). Each folder is `0777`, since the container's user may be the image's own, 65534 or root; its root (`data`, `cache`) is owner-only. Both drivers mount them writable from the same place as app files ([[src/lifecycle/docker_container.rs#AppFilesMounts#docker_mounts]]), so the hardened setup needs no Docker volumes API.

An upgrade of the same app keeps them; another app taking the name, and uninstall, remove them. A mount may not be on, inside or around another `data` or `files` mount ([[src/apps/files.rs#validate_data]]); parts may start with `.` (`/root/.ollama`). There is no size limit: they use the host's disk.

Library apps that download models or packages keep them this way: libretranslate, whisper-asr, ollama and mcp-fetch (not backed up), and mcp-filesystem, whose served `/files` is backed up.

## Deploy to Amoeba skill

`library/skills/deploy-to-amoeba/` is an agent skill that chains amoeba-mcp's tools: scaffold, manifest, check-app, `deploy_service`, boot advice, cooldown.

amoeba-mcp already builds and deploys (source, image or Dockerfile), reads build and runtime logs and measures the first boot ([[src/apps/deploy.rs#advise_boot]]); agents lacked the order to call them in and a starting point. The skill is a plain folder in the Agent Skills format (`SKILL.md` with `name` and `description` frontmatter, `references/`), so Claude Code, Codex and Cursor load it as is. It keeps deploys behind the deployer's scoped role (`mcp:<service>`) and asks the user before `deploy_service`. It sets `cooldown_seconds` only when the boot profile says scale-to-zero is appropriate.

### Help topics

amoeba-mcp's `get_amoeba_help` returns the files in the skill's `references/help/`, embedded at build time, so the skill and the tool read one source.

[[src/bin/amoeba-mcp.rs#help_topic]] maps each topic (scale-to-zero, auth, permissions, secrets, resources, dockerfile-tips, overview) to one of those files with `include_str!`.

### References stay in step

`references/manifest.md` is a copy of `docs/manifest.md`, and a test fails when they differ, so the skill never describes an older manifest.

The same test parses the `SKILL.md` frontmatter (name `deploy-to-amoeba`, a description of at most 1024 characters) and checks that the three worked examples and the help folder exist.

## New-app scaffold

`amoeba-admin new-app <name> --kind mcp|http --lang python|node|rust` writes a starter package, then runs check-app on it and exits 1 on errors.

[[src/apps/scaffold.rs#render]] fills the templates in `library/templates/`: one shared `amoeba.yaml` per kind and a README, plus per language a `Dockerfile`, a server with one `hello` tool (`POST /mcp`, stateless JSON-RPC) or `GET /hello` route, `GET /healthz`, and a test. The templates are embedded with `include_str!`, so an installed `amoeba-admin` needs no checkout. They use only the standard library (Node built-ins; Rust with `serde_json`) and run as a non-root user. [[src/apps/scaffold.rs#validate_name]] takes lowercase letters, digits and single dashes, since the name is also the image tag and the `mcp:<name>` role. [[src/apps/scaffold.rs#write]] refuses a folder that has files.

The manifest pins the image as `<name>:0.1.0`, permits `admin` and `mcp:<name>`, declares `flow: {}`, a 300 s cooldown and an `interface.try` request.

### Every template passes check-app

A test renders all six kind and language pairs, checks no placeholder is left, writes each to a folder and runs [[src/apps/check.rs#check_package]], which must report no errors and no warnings.

`.github/workflows/app-templates.yml` also scaffolds each pair with the built `amoeba-admin`, runs the generated test (`python -m unittest`, `npm test`, `cargo test`), builds the `Dockerfile`, and checks the image answers `GET /healthz`. It runs on pushes to `main` and on pull requests that touch the templates or the scaffold code.
