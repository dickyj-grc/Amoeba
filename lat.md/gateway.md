# Gateway

The proxy at `/v1/<service>/...` authenticates the caller, names the operation, checks it against the service's role map, and forwards with gateway-owned identity and credentials.

Request flow lives in [[src/routing/proxy.rs#proxy_handler]]. The authorization model is in [[src/routing/operation.rs#authorize]].

## Operation resolution

Each request maps to one operation name, which is the key looked up in `permissions` or `tenant_permissions`. Rules let a service name operations like `loans.create`.

[[src/routing/operation.rs#resolve_operation]] walks the service's `operation_rules` in order and takes the first match. With no match it falls back to [[src/routing/operation.rs#classify_operation]] (`read`/`add`/`update`/`delete`).

Two rule kinds:

- `http_method`: `values` lists methods (case-insensitive). Must not be empty.
- `path`: `path` is a pattern over the subpath after `/v1/<service>/`; `values` optionally narrows methods, empty means any.

Pattern syntax ([[src/routing/operation.rs#path_matches]]): `{name}` and `*` match exactly one segment, a final `**` matches zero or more segments, and slashes at either end are ignored. `**` anywhere but last is rejected.

Rules are validated at load by [[src/routing/operation.rs#validate_operation_rules]], called from [[src/config/watcher.rs#validate_service_access]], so a typo fails the reload rather than silently never matching. Order matters: put specific rules before broad ones.

### From an app package

An app manifest can declare `operation_rules` with the same shape. Install copies them into the service's catalog entry and validates them, so a bad pattern fails the install.

This is how the database service package gives each table and query its own operation name for `permissions`. See [[database#Gateway setup]].

## Caller identity

The gateway forwards who is calling as headers derived from the verified token, never from the client. Client-supplied copies are stripped.

[[src/routing/proxy.rs#apply_caller_identity]] sets `x-amoeba-user` (token `sub`), `x-amoeba-org` (when the token has an org), and `x-amoeba-roles` (roles joined with `,`; sent even when empty). [[src/routing/proxy.rs#is_gateway_identity_header]] lists these plus every `x-amoeba-secret-*` header, and the proxy drops matching inbound headers before forwarding.

Upstream services such as the database service rely on `x-amoeba-roles` for column policy and tool filtering, so it must only ever come from the token.

## Local upstreams

A service with `local_upstream: true` is called as a local client: the browser's `Origin` is dropped and `Host` is `localhost:<port>`.

Some upstreams refuse anything that looks like a browser or a remote name, for example Lightpanda's MCP server answers `403 Origin not allowed` to any request carrying `Origin`, as DNS-rebinding defense. Behind the gateway that check is moot, because the gateway is the public endpoint and authenticates the caller.

[[src/routing/proxy.rs#forward_client_headers]] applies it. It is off by default because apps that answer CORS themselves need the browser's `Origin`.

### From an app package

`local_upstream: true` in `amoeba.yaml` is copied to the catalog service. The console's deploy form sets it with "Call as a local client".

## Upstream credentials

`upstream_auth` injects a credential the caller never sees: `bearer_static` sets `Authorization: Bearer <token>`, `custom_header` sets `header_name: <token>`.

The token comes from `token_secret` (a `"<service>/<key>"` file in the secrets directory, read per request via [[src/lifecycle/driver.rs#resolve_secret_ref]]) when set, else from the `token_env_var` env var on the Amoeba process. App packages use `token_secret`; see [[secrets#Gateway credential from a secret]].

Implemented by [[src/routing/proxy.rs#apply_upstream_auth]]. Per-request secret headers from `header_from_secret` are applied right after it.

### Fails closed

A configured credential that cannot be produced rejects the request with `503` and `x-amoeba-rejection-reason: secret-unavailable` instead of forwarding.

This covers an unset or empty env var, a missing or empty `token_secret` file, a missing token source or `header_name`, an unknown `type`, or a value that is not a valid header. The old behaviour sent `Bearer ` with an empty token.

## Query strings reach the app

The caller's query string is passed to the app unchanged; before, the proxy sent only the path, so `?status=overdue` filters and URL tokens never arrived.

[[src/routing/proxy.rs#with_query]] appends it to the upstream URL, for plain requests and WebSocket handshakes alike.

## Signed identity for apps

Every authenticated request also carries `x-amoeba-identity`, an EdDSA token with the caller's user, org and roles for that one service, so an app can verify who is calling instead of trusting plain headers.

The plain `x-amoeba-user`/`-org`/`-roles` headers prove nothing to an app another app can reach directly: anyone can send them. [[src/auth/identity.rs#issue]] signs the token with an Ed25519 key kept in `/etc/amoeba/identity_key` (`AMOEBA_IDENTITY_KEY_FILE`), `aud` = the service, `iss` = `amoeba`, five minutes long. Every app container gets the public key as `AMOEBA_IDENTITY_PUBLIC_KEY` and its name as `AMOEBA_SERVICE_NAME` ([[src/lifecycle/sandbox.rs#identity_env]]). The database service requires the token once it has the key (see [[database#Gateway setup#Signed identity]]). A copy a caller sends is dropped.

### Apps verify the gateway's signature

A token verifies only with the gateway's public key and only for the service it names; one for another service, signed by another key, or made up with HMAC is refused.

### Every request carries it

Through the gateway an app receives a token naming the caller, not the forged copy the caller sent.

## Gateway is the only way in

Each sandboxed app gets a Docker network of its own, shared only with the gateway, so one app cannot reach another's port and skip the gateway's checks.

Before this, every app shared `amoeba-net`, so an AI-built app could call the database service directly with made-up identity headers. [[src/lifecycle/docker_container.rs#DockerContainerDriver]] creates `amoeba-app-<name>`, always internal, and attaches the gateway's container to it (`AMOEBA_SELF_CONTAINER`, else its hostname). An app with egress also joins the shared `amoeba-egress` network, whose bridge has inter-container traffic off; the gateway never joins it. An earlier draft made egress apps' own networks non-internal, and Docker then picked one as the gateway's default route, so removing it cut the gateway's connections. Without a gateway container to attach (native mode), it falls back to the shared network with a warning. Apple containers get a host-only network per app instead. Services without a sandbox (written by hand, or installed before this) stay on the shared network until reinstalled. Uninstalling removes the network. Each network gets a small address range from Amoeba, not Docker's pools (see below).

Rebuilding the gateway creates a new container, which is no longer on those networks. [[src/lifecycle/docker_container.rs#DockerContainerDriver#ensure_started]] attaches it again before the port is checked, including when the app container is already running.

### Networks an app may join

With `sandbox.networks` an app joins more Docker networks, such as its database's, but only ones an admin registered and never one of Amoeba or of another app.

The gateway calls its Docker proxy and its apps by name over the networks it is on, and anything on such a network can take the name. So an app on `amoeba-app-crm` could receive the requests meant for `crm`, and one on the Docker proxy's network the gateway's Docker calls. A `deployer` could ask for either.

[[src/lifecycle/sandbox.rs#NetworkRules]] decides, at install and at every start. The admin's list is `AMOEBA_APP_NETWORKS`: the environment, because a `deployer` cannot change it. Refused whatever the list says: `amoeba-net` or its override, `amoeba-egress`, `amoeba-app-*`, networks labelled `amoeba.app`, those of another service's compose project, and every network the gateway's container is on, which finds the Docker proxy's under any project name. Docker takes an id, or the start of one, for a name, so the name Docker answers with is checked, and the container is connected by the id that was checked.

An unregistered network of an app installed earlier is one constant in that file: today a warning at each start, so an upgrade does not cut apps off from their databases. Apple containers are checked by name only.

#### An installed app on a taken network is stopped

At gateway start an app found on a network of Amoeba or of another app is stopped, before any image pull, and no request starts it again; eight ways to name such a network are tried.

#### Installs join registered networks only

An install that names a network of Amoeba or another app, listed or not, or an unregistered one is refused; the error names the network and the setting, not the other registered networks.

#### A registered network works

An app whose network an admin registered runs on it and on its own network, without a warning.

#### An installed app keeps an unregistered network

After an upgrade, an app on an unregistered network of its database keeps the same running container and network, and the log says what an admin has to register.

#### Other apps start as before

An app without `sandbox.networks` costs exactly the Docker calls it did before the rules.

#### No stack takes the gateway's project

A compose app named like the gateway's Compose project, or `amoeba-app-*`, is refused, since its networks would be Amoeba's; one installed earlier is stopped and removed without touching the rest of the project.

An app's name is its Compose project ([[src/lifecycle/sandbox.rs#reserved_stack_name]]). `docker compose -p amoeba down`, the usual uninstall, would remove the gateway itself, so these apps' containers are found by their compose file's label instead ([[src/lifecycle/sandbox.rs#on_stack_containers]]).

#### Apple containers are refused by name

On a Mac an app that names another app's network does not start.

### Names only Amoeba uses

An app cannot take a name Amoeba's own containers answer to, and the gateway never stops, removes or replaces a container that is not the app's.

Docker lets any container on a network answer to any name. Caddy and the tunnels reach the gateway by name, and until the fixed address below the gateway reached its Docker proxy as `socket-proxy`, so a compose app with a service of that name could receive its Docker calls. An image app's container has the app's name, so one named like the gateway made the gateway remove itself.

[[src/lifecycle/names.rs#Reserved]] holds the names: every `container_name` in the repository's Compose files, the services one of those containers connects to, the host in `DOCKER_HOST`, and the gateway's own container as Docker names it. Checked at install and by `check-app`: the app's name, and a compose file's services, `container_name`, `hostname` and aliases, without case. A variable in one of these is refused, since only Docker Compose would know the name. Service names such as `grafana` or `caddy` stay free, because nothing of Amoeba's connects to them.

An app from before keeps running with a warning at each start ([[src/lifecycle/names.rs#check_start]]).

#### An app never removes Amoeba's containers

An installed image app named like the gateway, like another container of its Compose project, or like the start of the gateway's id leaves them running when it starts, goes idle or is uninstalled.

[[src/lifecycle/sandbox.rs#find_container]] decides whose container it is. Docker takes the start of an id for a name, so an app named `cafe` could find any container; one with another name does not count as the app's.

#### Every name in the Compose files is reserved

A new `container_name` in a Compose file of the repository fails the test until the list has it.

#### The hardened file uses one fixed address

In `docker-compose.hardened.yml` the gateway's `DOCKER_HOST` is the proxy's fixed address, in one range that `AMOEBA_SOCKET_PROXY_PREFIX` moves and that is outside the pool of the apps' networks.

The gateway's address is fixed too, or Docker could give it the proxy's when both start after a reboot. The network has a new name, `docker-engine`: an existing network keeps the range it was made with.

#### No Docker calls to a name an app uses

With `DOCKER_HOST` still a name, as in an older hardened file, a gateway with an app that has or may have that name makes no Docker call, over the API or the CLI, and logs which app and what to do.

[[src/lifecycle/names.rs#check_start]] runs before the gateway has a second thread and points `DOCKER_HOST` at nothing, so every path to Docker is covered at once. A compose file it cannot read, or that reads another file, counts as using the name. Installing and uninstalling are refused (409) meanwhile: either could take the app out of the catalog, where the next start looks, while its container runs on.

#### Docker works by address or a free name

By address, Docker is used even when an app has the proxy's name, with a warning; by a name no app uses, it works as before.

### Compose apps get their own network

At install, a compose app's external `amoeba-net` network is renamed to the app's own ([[src/lifecycle/sandbox.rs#isolate_compose_network]]); the compose driver creates it and attaches the gateway before `up`.

The primary service and every service that names no network join it, also when the file has no `networks` at all; before, such a stack ran on a Compose network with internet access that the gateway was not on. Services that name only the stack's own networks, such as a database, stay off it. Without egress the stack's own networks are made `internal`, or they would be a way out.

Networks a stack declares for itself are made by Compose and still take ranges from Docker's pools.

### Apps are reached by address

The gateway calls an app at its own container's address, never by service or container name: it sits on every app's network, and Docker's DNS answers a name from whichever network has it first.

Two stacks with a service `web` got each other's requests, and an app could take another's name on purpose, through a second service, an alias, a host name or a container name. [[src/lifecycle/address.rs#AppAddress]] asks the Docker Engine instead. Nothing in installed compose files changes, so apps installed before need no reinstall.

[[src/lifecycle/driver.rs#wait_until_ready]] looks the address up on every attempt after a start, for the proxy's cold start, the install probe and the tool-list fetch, and keeps it in [[src/lifecycle/container.rs#ServiceRuntimeState]] until the app stops. The app is still called by its configured name, so its `Host` and the redirects it answers with stay the same, but by a client of its own that has the address for that name and never asks DNS or an `HTTP_PROXY` ([[src/state.rs#AppState#app_client]]). When the gateway is not in a container, Docker's DNS never answers it, and the configured host is used as before; so is an IP address or `localhost` in a service written by hand.

#### Only the app's own containers count

A stack's containers are the running ones with its Compose project label and without Amoeba's spec label. Compose writes its labels over a file's, and an image app, whose image may carry any label, always has the spec label.

#### Only its own network counts

A sandboxed app's address is taken from `amoeba-app-<name>` only. Other services use the shared network, else another one the gateway is also on, never an app's own.

#### Which other network counts

A stack written by hand that is not on the shared network is reached on another one the gateway is on, first by name. A sandboxed app never is, and an app's own network is never used for another service.

#### An image app is the container Amoeba made

It must have exactly the app's name, Amoeba's spec label, and be running. Docker also finds a container by the start of its ID, so the name is compared.

#### One replica serves

A service with several replicas is reached at the first one by Compose's number, whatever order Docker lists them in, where Docker's DNS used to spread requests.

#### A primary service that is an alias

When no service of the stack has the configured name, a container name, host name or alias within the same stack is accepted, as before.

#### Never by name instead

An app without an address answers 503 and is looked up again on the next request. The configured name is not tried, even when something answers there.

#### An old address is not used

Docker gives a dead container's address to the next one that starts, so right before sending, [[src/lifecycle/driver.rs#ServiceDriver#still_at]] asks whether the app's container still runs there. If not, the caller gets 503 `app-restarting` and nothing is sent.

A WebSocket is checked with the connection already open and by a question asked from then on, which leaves no gap. An HTTP request may rely on an answer up to one second old. For that long after an app's container died, a request can go to another container that got its address at once. That needs the shared network: on an app's own network there is no other app.

A connection that fails forgets the address and all that is remembered about it; the caller retries, and the next request asks Docker anew.

#### Docker's answer counts for a second

HTTP requests to an app rely on Docker's last answer for one second, counted from when Docker was asked, so an app costs Docker about one question a second however busy it is.

Without this every request made a call. Through the hardened setup's socket proxy each call is a new connection, and at about 470 requests a second the gateway ran out of ports. [[src/lifecycle/address.rs#AddressMemory]] keeps the answer with the app's runtime state, so it outlives a catalog reload.

#### Requests share one question

An app has one question to Docker at a time. Requests that arrive meanwhile wait for its answer, which is kept even when the one who asked has gone.

A WebSocket does not take the answer to a question from before its connection opened; those that open together share the next one.

#### Another configuration

What is remembered belongs to one Compose project or container name and one network. After a reload that changed either, the container is looked up again.

#### When Docker does not answer

An app on its own network goes on at its last confirmed address. One on the shared network answers 503 `app-restarting`, since its address may be another app's by now, and is not marked stopped.

The first request waits 250 ms for Docker; while Docker is known to be failing, later ones do not wait, and one question a second goes on in the background. On the shared network a request waits up to 5 seconds, and those after it are refused at once for a second.

[[src/lifecycle/address.rs#AppAddress]] uses the last address only if nobody else can have it: Docker confirmed it, only the app's containers and the gateway were on the network then, [[gateway#Gateway is the only way in#Networks an app may join]] keeps others off it since, and the gateway's interface is the same. Without all of these the app answers 503. So does an app that sleeps, or that the gateway has not reached since it started: starting and finding it needs Docker.

##### Docker answers again

An answer that comes too late for its request still counts for the next: an app Docker then reports gone loses its address.

##### A start or stop

Starting, stopping or removing an app, or a failed connection, forgets the address and what Docker said about it. The answer to a question from before is not kept.

##### Someone else on the network

When the address is first confirmed, the containers on the app's network are listed. With a container that is neither the app's nor the gateway, the app needs Docker like one on the shared network.

The log names it. No app can join such a network, so it is one an admin connected by hand.

##### The gateway's interface changed

Docker can remove a network, once the gateway is off it, and give its range to another. The gateway's interface then has another index, which is read from `/proc` and `/sys` on each use, without Docker. Nothing remembered counts any more.

##### One look at the interface for many requests

The kernel answers such reads one at a time. Requests that wait together therefore share one that began after they came; a later request looks again, so none goes by an older state.

##### Which interface it is

The one in `/proc/net/route` whose directly connected network has the address, the narrowest if several do. A default route does not count.

### Small ranges from one pool

Amoeba picks each app network's address range itself, so hundreds of apps fit on a host with Docker's default settings.

Left to choose, Docker takes a /16 or /20 per network from its default pools, which run out after about 30 networks. [[src/lifecycle/subnet.rs#create_with_free_subnet]] instead takes the first free block of `10.213.0.0/16` (`AMOEBA_APP_SUBNET_POOL` overrides it): a /28 for a single container (13 hosts) and a /26 for a compose app (61 hosts). That gives 4096 single-container apps.

It lists the ranges Docker's networks hold, IPv4 only, and picks the first block that overlaps none ([[src/lifecycle/subnet.rs#next_free]]). If Docker refuses a block as overlapping, as when something else makes a network at the same moment, it tries the next, up to five times. When the pool is full, Docker picks the range, as before.

Existing networks are kept with whatever range they have; only new or recreated ones get a block. `amoeba-egress` is one network for all apps, so it still takes a range from Docker's pools.

### Many new apps at once

The gateway makes one app network at a time, from listing the ranges in use until Docker has the new one. Apps that start together would otherwise choose the same block, and some would fail after five attempts.

## Sandbox

Apps installed from a package run confined unless their manifest relaxes it: the settings suit code an AI just wrote and nobody has reviewed.

[[src/config/schema.rs#Sandbox]] holds them; both container drivers apply them. Apple containers get the same flags (`--read-only`, `--tmpfs`, `--cap-drop`, `--ulimit nproc`, `--user`) and a host-only network.

### Defaults for new installs

An install gets a read-only root, no outbound network, no root user and 256 processes unless the manifest's `sandbox` says otherwise; unsafe values (adding `ALL` or `SYS_ADMIN`, odd limits, unknown keys) are refused.

### What the container gets

A sandboxed Docker container has no capabilities beyond those listed, no privilege escalation, a read-only root and limits on processes and memory; a service without a sandbox gets none of this.

The only folders mounted in are app files ([[deploy#App files]]), read-only, and data folders ([[deploy#App data folders]]), writable.

Docker drops all capabilities, adds back only those listed, sets `no-new-privileges`, a read-only root with tmpfs `/tmp`, `/run` and `/var/tmp` (64 MB each, mode 1777 so user 65534 can write its pid files in `/run`, and `noexec`), a process limit, a 1 GiB memory limit when none is declared, and user 65534 for images that run as root ([[src/lifecycle/sandbox.rs#run_as_user]]).

### Compose files that would reach the host

A compose app is refused at install, before anything is written, when its file reaches past its own containers: the host, the gateway or another app.

[[src/lifecycle/sandbox.rs#check_compose]] works from lists of what is allowed, for service settings, volumes, networks and capabilities (Docker's own 14 defaults), so a setting Compose adds later is refused until someone has looked at it. `${VAR}` never matches such a list. Errors name the service, the setting and the fix, never the value. `check-app` runs the same check, and `docs/manifest.md` lists what is refused.

Volumes and networks Docker would name like another installed app's (`a` with `b_c`, `a_b` with `c`) are refused too. The check runs at install only: apps from before it keep running, except ones [[gateway#Gateway is the only way in#Networks an app may join#No stack takes the gateway's project]] stops, and hand-written stacks in `services.json` are the admin's own. Published `ports` are not refused.

### Only the checked compose file is used

What Amoeba writes is the checked document, not the package's text, so Docker cannot read duplicate keys, tags or merges differently from the check.

It is written as JSON ([[src/lifecycle/sandbox.rs#compose_text]]), which every YAML parser reads the same. Compose runs with `-f` on that file, so it loads no override file, and a `.env` in the package is never copied: the one beside it holds the app's declared settings only, and an old one goes when a new version declares none.

### Compose apps never see the gateway's variables

`docker compose` for an installed app runs without the gateway's environment, which holds the token signing key and would be readable as `${NAME}` from the compose file.

[[src/lifecycle/sandbox.rs#confine_compose_env]] keeps what Docker needs: `PATH`, `HOME`, `DOCKER_*` connection settings, certificates and proxies. Registry sign-ins are in Docker's config file, so private images still pull; a credential helper that reads its key from another variable needs a file instead. A proxy address may hold a password, so a file or setting that refers to one of these is refused ([[src/lifecycle/sandbox.rs#gateway_variable]]), as are settings and secrets named like them ([[src/lifecycle/sandbox.rs#steers_docker_compose]]).

### Only its own containers

Amoeba removes or replaces only containers it made: ones with its spec label, or on one of its networks (from before the label). Installing over any other container's name is refused (409).

Starting or uninstalling the app leaves such a container alone.

[[src/lifecycle/sandbox.rs#find_container]] decides; a container Docker Compose made is never an image app's. The Docker driver checks it before recreating or stopping a container (a settings change or an idle app's stop), and the app manager before installing and when uninstalling. Before this, a container someone made by hand with an app's name was force-removed the first time the app started.

### Volumes go with the container

Removing an app's container also removes the anonymous volumes its image declares (`VOLUME`), on uninstall and when a changed spec recreates it. A compose app's named volumes are kept; its anonymous ones go with `compose rm -v`.

## MCP sign-in discovery

A 401 from a service carries `WWW-Authenticate: Bearer resource_metadata="…"`, and the gateway serves OAuth Protected Resource Metadata (RFC 9728) per service, as the MCP authorization spec requires.

[[src/routing/resource_metadata.rs#metadata]] answers `/.well-known/oauth-protected-resource/v1/<service>/<path>` with the `resource`, `bearer_methods_supported` and `authorization_servers` (config `auth.authorization_servers`, else `auth.issuer`). The origin follows `X-Forwarded-Proto`/`-Host` ([[src/routing/resource_metadata.rs#public_origin]]) unless OAuth is on, when it is the fixed `oauth.public_url`. With `[oauth]` enabled Amoeba is its own authorization server ([[oauth]]); otherwise in local mode no servers are listed and clients use issued tokens.

## MCP tools

The gateway reads JSON-RPC `tools/call` requests to an MCP app, so permissions can differ per tool and a tool that changes after approval is blocked.

[[src/apps/tools.rs]] does both. The body is read early only for services with `tool:` permissions or pinned tools, and forwarded unchanged.

### Per-tool permissions

A call to tool `x` also needs the roles under `tool:x` (else `tool:*`), on top of the request's own operation, in one request or a batch; so analysts may search invoices while only admins delete them.

### Changed tools are blocked

The gateway fingerprints an MCP app's tools when it is first ready and reads them again after each start and every five minutes; a reworded or new tool is refused (403 `tool-not-approved`) until an admin approves the current list.

Fingerprints are SHA-256 of each tool's JSON ([[src/apps/tools.rs#fingerprint]]), kept in the catalog as [[src/config/schema.rs#ToolPins]]. `GET /admin/apps/<name>/tools` shows them and `POST /admin/apps/<name>/tools/approve` approves; the console shows changed tools with an Approve button. Reinstalling an app re-pins its tools, since a reinstall is itself an admin's decision.

## Rate limits

Failed sign-ins are limited per account and per client address, and requests per caller per service, in the gateway's memory.

[[src/routing/ratelimit.rs#Limits]] keeps both. The client address is the peer, or the first `X-Forwarded-For` entry when the peer is a local or private-network proxy ([[src/routing/ratelimit.rs#client_address]]).

### Per caller per service

Each signed-in user (or client address, for public services) may make 600 requests a minute to a service by default (`AMOEBA_RATE_LIMIT_PER_MINUTE`, or the service's `rate_limit_per_minute`; 0 is unlimited), then gets 429 with `Retry-After`.

### Failed sign-ins

After five failed sign-ins for an account (or twenty from one address) in fifteen minutes, `POST /auth/login` answers 429 with `Retry-After`, even for the right password; a success clears the account's count.

## Request records

Every external request gets an `x-request-id` on its response and, for the API, one record of who called what and how it ended, refusals included.

[[src/metering/request_log.rs#request_record]] is the outermost layer of the router. It runs the request with a task-local context that [[src/routing/proxy.rs#proxy_handler]] and the auth checks fill in, then sets the ID and writes the record to [[src/metering/request_log.rs#RequestLog]] and as an `amoeba_request` log line. The usage line of forwarded calls (`amoeba_usage_telemetry`) is kept and now carries `request_id`.

### Request IDs

Amoeba always makes its own request ID, a UUID v4. A caller's valid `x-request-id` cannot replace it and is kept apart as `client_request_id`.

[[src/metering/request_log.rs#assign_request_ids]] picks them. A caller's value counts only as exactly one header of 1 to 128 letters, digits, `.`, `_`, `:` or `-` ([[src/metering/request_log.rs#is_valid_request_id]]); an empty, long, oddly-charactered or repeated one is dropped. The main ID is the one every response carries (exactly once: an app's own `x-request-id` is replaced), the one sent to the app on every call made for the request (the caller's raw header is never forwarded), and the one in the record, the log line, the usage line and approvals. `client_request_id` is in the record, the log line and the MCP replies below, never upstream. Neither is checked for uniqueness or grants anything. The gateway has no CORS layer: the same-origin console reads the header, and cross-origin browsers stay unable to call the API, as before.

### Trusted services

Only a trusted service token, such as a trusted workflow service's, sets the main ID with its own `x-request-id`: a service token an admin issued with `request_id_authority`.

The request's bearer token must verify (signature, expiry, revocation) and pass [[src/auth/mod.rs#Claims#may_set_request_id]]: the signed `request_id_authority` claim on a `service` token that is not delegated, OAuth or limited to services. Nothing else makes a caller trusted: not a header, a token's label, an unverified identity, a personal or IdP token, or an app acting for a trusted caller. Without a valid ID of its own, a trusted service gets Amoeba's like anyone, and the record's `request_id_source` says which applied (`amoeba` or `trusted_service`).

### Issuing a trusted token

`POST /admin/apps/<name>/token` with `"request_id_authority": true` mints a trusted token; only an admin may ask, though a deployer may issue ordinary tokens for its own apps.

[[src/auth/jwt.rs#JwtEngine#issue_service_token]] signs the claim into the token, so a caller cannot add it; the token list shows which tokens hold it, and revoking one ends its trust at once. IdP (JWKS) mode issues no service tokens, so there no caller can set the main ID.

### IdP tokens cannot claim authority

In JWKS mode an IdP token that verifies still cannot set the main ID, even when it carries `request_id_authority` and `kind: "service"` claims.

[[src/auth/claims_map.rs#ClaimMapping#to_claims]] builds Amoeba's claims from the mapped subject, org, roles, expiry and token id only; every other claim is ignored, so the token authenticates with its own roles, and the caller's ID stays `client_request_id`. Amoeba's own service tokens, trusted ones included, are refused with 401 in this mode, because only keys from the IdP's JWKS verify. Tested with a synthetic key, not a real provider.

### IDs agents see

Besides the header, an agent sees the IDs in MCP replies: a JSON-RPC error's `data` on `/mcp` and the hub, and the `_meta` of every hub `tools/call` result.

The layer adds `request_id` and `client_request_id` to an error's `data` ([[src/metering/request_log.rs#add_ids_to_error]]), making it an object when absent and leaving a `data` of another shape as it is. The hub adds `amoeba/request_id` and `amoeba/client_request_id` to its results' `_meta` ([[src/metering/request_log.rs#add_ids_to_result]]), leaving the tool's content unchanged; `/mcp` results pass through untouched. Only JSON replies held in memory (up to 1 MiB) are changed; a streamed (SSE) reply has the header only.

### Approvals carry the ID

Confirm-before-write approvals carry the request ID, so an external approver, such as a workflow service, can show exactly which call it approved.

[[src/routing/confirm.rs#ApprovalRequest]] gives the approval hook `request_id`: in `begin`, the request that asked; in `decide`, the retry that runs the call once approved, which is the ID the app then receives. `decide` also gets `asked_request_id`, the asking request's ID, sealed into the `requestState` so a client cannot change it and kept across "still pending" rounds. The approval records of `GET /admin/flow` ([[src/routing/flow.rs#Event]]) carry the same two IDs.

### Refusals are recorded

A refusal gets the same header and one record as an answered request: 401, 403, 404, 429, a failed or pending cold start, and any other answer the gateway gives itself.

The record's `reason` is the proxy's existing `x-amoeba-rejection-reason` (`role`, `tool`, `rate-limit`, `driver-start-failed`, ...), else one named after the status (`unauthorized`, `not-found`). Health probes and the web console get the header but no record, so they cannot push requests out of the log.

### Outcomes

`outcome` is `ok`, `rejected` (by the gateway), `app_error` (the app answered 4xx or 5xx), `mcp_error` (a read MCP reply with a JSON-RPC error or `isError`), `error` or `incomplete` (no response was sent).

A rejection header on a response the app sent is the app's and does not count as the gateway's refusal. The record also holds the caller and org from the verified token, the services and MCP tool names (never arguments), the operation, `wake_ms` (time waking a sleeping app), `upstream_ms` (time until the app's response headers), `total_ms` and the number of proxy calls.

### One record for MCP and hub calls

`/mcp` and `/mcp/hub` call the proxy in-process for each app they reach, in the same task, so all those calls fill one record and send one ID upstream.

Their outcome is that of the reply the client got: an error reply after a refused call says why (`rejected`, `reason: tool`), and a `tools/list` that reached a failing app but answered still counts as `ok`. Their JSON reply is built in memory, so it is read to tell an MCP error, and `mcp_check` is `checked`.

### Streams are not held

The record is written when the response headers are ready, so an SSE or other streamed body passes through as before.

Its timings end at the headers: the bytes and how long a stream stays open are not recorded. The one exception, an MCP app's JSON reply through `/v1`, is below; its body is still passed on as it arrives.

### MCP replies through v1 are read

A `POST` to an MCP app through `/v1/<service>/...` that the app answers with HTTP success is read for JSON-RPC errors and `isError` results, without holding or changing its bytes.

[[src/metering/request_log.rs#request_record]] passes the body on chunk by chunk and keeps a copy of at most 1 MiB; when the body ends (or its declared `content-length` has passed), the copy is read and the record written: `mcp_error` with `reason` `jsonrpc-error` or `tool-error`, else `ok`. Unlike `/mcp` and the hub, no ID is added to the body. [[src/routing/proxy.rs#proxy_handler]] marks the call with [[src/metering/request_log.rs#note_mcp_call]].

`outcome` stays about HTTP and the gateway; `mcp_check` says whether the MCP result is known ([[src/metering/request_log.rs#McpCheck]]): `checked`, `no-reply` (202, 204 or an empty body), `stream` (SSE, unread), `too-large` (over 1 MiB), `over-budget` (passed on unread because the gateway-wide [[src/metering/request_log.rs#MAX_INSPECT_TOTAL_BYTES]], 32 MiB for all copies at once, was in use), `not-jsonrpc` (another content type, bad JSON, or another shape) or `incomplete` (the body did not reach its end). Only `checked` without errors is a verified success: an `ok` record with any other check is HTTP success with an unknown tool result. Refusals, app HTTP errors and non-MCP apps have no `mcp_check`.

`wake_ms`, `upstream_ms` and `total_ms` still end at the response headers; only the record's writing waits for the body.

### Batches

A JSON-RPC batch reply (an array) is counted response by response in `mcp_replies`: `replies`, `jsonrpc_errors`, `tool_errors` and `batch`.

[[src/metering/request_log.rs#McpReplies#error_reason]] names the outcome: `batch-partial` when some responses failed and some did not, `batch-error` when all failed with both kinds, else `jsonrpc-error` or `tool-error`. An empty array, or an element that is not a response object, makes the reply `not-jsonrpc`. Batches reach an app only through `/v1`: `/mcp` and the hub refuse them.

### Requests that end without a response

A request dropped before its response headers, because the client went away or the handler stopped, still gets exactly one record: `outcome` `incomplete`, `status` 499, `reason` `no-response`.

The record is owned by a guard; whichever comes first, the answer or the drop, writes it, and the other does nothing. The guard cannot tell a client that left from a handler that stopped, so the reason says only that no response was sent. The guard exists before the ID check, holding a fresh Amoeba ID until the check settles the real ones, so cancellation during the check is recorded once too (under that fresh ID, with no caller ID). This path has no test hook and is untested. A client that leaves while an MCP reply through `/v1` is being read gets one record with the response's status and `mcp_check` `incomplete`.

### Streamed MCP errors keep their bytes

An app's JSON-RPC error streamed as SSE through `/v1/<service>/mcp` reaches the client byte for byte; the request ID is in the response header only.

The gateway's own `/mcp` never streams to its client: it reads the app's stream to its end ([[src/routing/installed_mcp.rs#parse_rpc_body]] takes the last `data:` message) and answers in JSON, with the app's error as an `isError` tool result. That reply carries the same one ID in its header, the record says `mcp_error` with reason `tool-error`, and the app received the same ID.

### No secrets

The record has fields only for the values above: no headers, bodies, query strings, tool arguments or tokens can reach it or its log line. A read MCP reply leaves only counts in it, never the result's content or an error's message.

Tool names come from the caller's body and are capped in length and number.

### Bounded log

[[src/metering/request_log.rs#RequestLog]] keeps the newest 1,000 records in memory, oldest out first, for the Activity page and metrics to read later.

Nothing is written to disk; a restart empties it. The log line is the durable copy.

## Metrics

With `[metrics]` in `config.toml`, Prometheus `/metrics` is served on a listener of its own (default `127.0.0.1:9464`; a bearer token is required beyond loopback); without the table there is no listener.

[[src/metering/metrics.rs#Metrics#observe]] counts each finished request from the one record [[src/metering/request_log.rs#request_record]] writes, the one the [[activity]] page reads too. Gauges (apps awake and installed, ledger queue depth and gaps) are read from the state at scrape time by [[src/metering/metrics.rs#Metrics#render]].

The totals are not the Activity page's: `/metrics` covers the whole gateway, so it also counts other organisations, requests without a sign-in, and the console's own successful reads, which Activity counts apart.

[[src/metering/metrics.rs#spawn_upkeep]] folds histogram samples into their buckets every 5 s. A scrape does that too, but with `/metrics` on and nothing scraping it, memory would otherwise grow with every MCP request.

- `mcp_server_operation_duration_seconds{mcp_method_name, gen_ai_tool_name, outcome}`: OpenTelemetry MCP buckets, 10 ms to 300 s, time to the response headers.
- `amoeba_requests_total{via, outcome, reason}`: `via` is the route; outcome follows agentgateway ([[src/metering/metrics.rs#outcome_label]]): `ok` is `success`, `rejected` stays, an MCP error is `tool_error` or `protocol_error`, an app's HTTP error is `protocol_error`, a gateway failure or incomplete request is `gateway_error`.
- `amoeba_wake_duration_seconds{service, result}`: one sample per app woken, recorded by the request that began the wake once its wait ends; `result` is what came of that wait (`ok`, `failed` or `pending`), not of the request.
- `amoeba_apps_awake`, `amoeba_apps_installed`, `amoeba_ledger_queue_depth`, `amoeba_ledger_gaps_total`.

The wake metric can miss a wake or its end. If the caller that began a wake disconnects while waiting, the app still starts but no sample is recorded, not even by requests that joined it. After `pending`, how the wake ended is not recorded. The ledger, when on, notes both from the start itself ([[ledger#Application lifecycle events#Wakes]]).

`examples/observability/` adds Prometheus, Grafana with one dashboard, and Jaeger to the Compose stack. Prometheus has no login, so it is on a network only the gateway and Grafana join.

### Off unless configured

No `[metrics]` table (and no `AMOEBA_METRICS_BIND_ADDR` without a config file) means no listener. Its address may not be the API's, unknown keys are refused, and a bearer token is at least 16 characters.

`AMOEBA_METRICS_*` variables are read only without a `config.toml`, as `AMOEBA_DOMAIN` is; with a file they are ignored without a warning.

### An open listener needs a token

A `bind_addr` that is not loopback without a bearer token is a configuration error, so the gateway does not start and `amoeba --check-config` fails. Loopback addresses need none.

### A cold call shows its wake

After one call that wakes a sleeping MCP app, `/metrics` has an `amoeba_wake_duration_seconds` bucket for that app and one matching MCP duration count for the tool; a scrape without the bearer token gets 401.

### Every wake counts on its own

One `/mcp` `tools/list` that wakes three sleeping apps, one of which cannot start, gives each app its own `amoeba_wake_duration_seconds` sample: two `ok` and one `failed`, although the request itself succeeds.

### A joined wake is not counted again

A request that waited on a wake another request began adds no sample, and a wake that outlasted the wait is `pending`.

### Counts match the Activity summary

The same records of one organisation, fed to both the ledger and the metrics, give the same counts per outcome in `amoeba_requests_total` as the Activity summary of the same window, mapped to the five outcome labels.

### Bounded labels

A tool name is a label value only when approved on the service the request reached, else `_unapproved` (`_batch` for several); MCP methods outside a fixed list are `other`. No user, organisation, token, request ID or argument is a label.

## Calls for the caller

An app that declares `calls` gets `x-amoeba-caller-token` on each request: the caller's identity, usable only on those services, so a downstream service checks the original caller's roles.

The use is an app such as a Playwright or Stagehand scraper driving a hosted browser through the gateway: the browser should admit whoever may use it, not the scraper. [[src/auth/delegation.rs#issue]] signs the token with a key the gateway generates at startup (it cannot sign with an identity provider's key), carrying the caller's `sub`, org, roles and `jti`, `svc` (the declared services) and `via` (the app). It lasts at most an hour and never past the caller's token. [[src/auth/mod.rs#JwtEngine#verify_token]] picks that key by the token's `kid`, and [[src/routing/proxy.rs#proxy_handler]] refuses it outside `svc` ([[src/auth/delegation.rs#allows]]) and logs the caller as `alice via scraper`.

### Downstream checks the caller

Through the app, a service sees the caller's user and roles, and refuses a caller whose roles it does not grant, exactly as it would directly.

### Only the declared services

The token is refused (403) on a service the app did not list in `calls`, even one the caller may use directly.

### The admin API refuses it

An admin's token handed to an app gets 403 on every `/admin` route, so an app cannot read or create users or mint service tokens as the admin who called it.

[[src/auth/mod.rs#Claims#opens_admin_api]] refuses any token with `svc` or `via`, which covers both `/admin` gates and every other check of admin rights. `GET /auth/me` still answers, with `admin_api: false`.

### The deploy routes refuse it

A deployer's token handed to an app gets 403 on the deploy routes, also for an app that deployer owns.

### Refused tokens stay refused

A `use` personal token or an OAuth access token, which the admin API refuses, is not accepted there either after passing through an app, although the app's token no longer carries that `kind` or audience.

### Only for apps that declare calls

Apps without `calls` never receive the header, and a copy sent by the caller is dropped, so an app cannot be handed a forged token.

### Revoked with the caller

The token carries the caller's `jti`, so revoking the caller's token makes it fail with 401 too.

## WebSockets

A WebSocket handshake gets the same checks as any request, then the connection is handed to the app and passed through byte for byte, so browser automation (CDP), notebooks and terminals work behind Amoeba.

[[src/routing/websocket.rs#is_websocket_upgrade]] spots the handshake in [[src/routing/proxy.rs#proxy_handler]] after auth, the role check (a `GET`, so `read` unless an operation rule says otherwise), waking the app and header rewriting. [[src/routing/websocket.rs#tunnel]] sends the handshake to the app over TCP; on `101` it answers the caller and joins the two connections until either closes. Frames are not parsed, so any subprotocol works. The proxy's usual header rewriting applies: no caller token, verified `x-amoeba-*` identity, injected credentials.

### Messages pass both ways

Text and binary messages reach the app and come back unchanged, the app sees the path and query, and the open session counts as an active connection until it closes, so the reaper never stops the app under a caller.

### Same checks as any request

A handshake without a token gets 401 and one without a permitted role gets 403, and neither reaches the app.

### Local-only apps

With `local_upstream`, the app sees `Host: localhost:<port>` and no `Origin`, which Chrome's and Lightpanda's CDP servers require.

### Refused upgrades

When the app answers the handshake with anything but `101`, the caller gets that answer and the session slot is released.

## Service status

`GET /admin/apps/<name>` reports the install lifecycle (`installed`, `pulling`, `ready`, `error` with a message), a `runtime` block and the package's `interface`.

The `runtime` block has `running`, `active_requests`, `last_request_at`, `port`, `public`, and `sleeps_at`, `held_by_task` and `now` for the sleep countdown.

It also reports the app's `source`, current `settings` and `overrides` (see [[deploy#App library#Name conflicts and settings]]).

[[src/routing/apps_admin.rs#app_status]] builds it. The console's table maps it with [[web/src/lib/services.ts#toServiceItem]] to Running, Preparing, Idle or Error, and shows the error message and port. Each row's Settings button opens [[web/src/components/ServiceSettingsModal.tsx#ServiceSettingsModal]].

### Run state

The gateway records whether it last started or stopped each workload; `running` is `null` until it has done either, e.g. after a gateway restart.

[[src/lifecycle/container.rs#should_stop]] keeps the reaper from stopping a workload it already stopped. Before this, an idle service was "scaled to zero" again on every 10-second sweep.

The proxy starts a workload on a fresh activation, and also whenever the gateway knows it stopped it. Without the second case an always-on service (no idle stop) counts as active forever, so after a stop, such as a restart for a settings change, its requests got 502 instead of starting it.

#### Stops do not wait for each other

Each idle app's stop runs on its own task, so an app that ignores SIGTERM, and takes Docker's full stop timeout, does not delay every other app's sleep.

The reaper used to await each stop in turn. With 21 such apps the last one slept about 200 s late; a benchmark found it ([[bench#What one run does#The app under test]]). [[src/lifecycle/reaper.rs#spawn_reaper_thread]] now spawns each stop and keeps a list of the stops still running, so a later sweep skips an app whose stop has not finished instead of stopping it twice.

### Sleep countdown

The console shows how long an idle running service has before the gateway scales it to zero, so a coming cold start is visible.

The status's `runtime` block carries `sleeps_at` (Unix seconds), `held_by_task`, the gateway's `now`, and for a start in flight `starting_since` and `startup_timeout_seconds` ([[gateway#Cold start cap#Per-app startup timeout]]). [[src/lifecycle/container.rs#sleeps_at]] sets `sleeps_at` only for a service known to be running, with an idle shutdown, no requests in flight and no MCP task holding it, so the console never counts down to a stop the reaper would skip. The reaper sweeps every 10 seconds, so the stop lands up to 10 seconds late; the console says "Going to sleep…" meanwhile.

[[web/src/lib/services.ts#toLocalSeconds]] moves `sleeps_at` onto the browser's clock when the gateway's differs by 2 seconds or more; smaller gaps are rounding and delay, ignored so unchanged refreshes still skip a re-render. [[web/src/lib/services.ts#sleepLabel]] words it: "Sleeps in 4:32", "Held awake by a running task", or "Always on" when idle shutdown is off. The table ticks every second only while something counts down.

### Reloads keep app states

An install's lifecycle state must survive the catalog reloads it triggers, or the app reports "installed" forever while its readiness probe updates a state no one reads.

Each install reloads twice: the handler's reload, then the file watcher's. Both, and `set_app_state`, used to copy the state map, change it and store it, so the later writer dropped the other's change; a nightly e2e saw `streaming-echo` stuck that way. [[src/state.rs#AppState#apply_catalog]], `set_app_state` and `remove_app_state` now update with `ArcSwap::rcu`, which retries on a concurrent write.

### Failed apps are retried

A request to an app whose start failed at least 30 seconds earlier starts it again, so a passing failure does not keep the app down until the gateway restarts.

Starts fail for reasons that pass: the host lost its route to Apple containers, a registry was down. [[src/apps/state.rs#AppLifecycleState#claim_retry]] moves the app back to `installed` (message `starting again after: <error>`), and the proxy spawns [[src/apps/manager.rs#spawn_readiness_probe]]. Only one request wins the claim, so concurrent calls start one probe. That request and any during the probe get 503 `app-not-ready`. The 30-second pause (`RETRY_FAILED_APP_AFTER_SECS` in `src/routing/proxy.rs`) keeps a broken app from being restarted on every call.

### Not ready names the port

When nothing answers on the service's port, the error says which port and, if the image suggests another, which one to use instead.

The wait before this error is the app's startup timeout ([[gateway#Cold start cap#Per-app startup timeout]]); an app that is slow rather than on the wrong port needs a longer one. [[src/apps/manager.rs#ports_from_image_config]] reads `EXPOSE`d ports and `--port N`/`--port=N`/`-p N` from the image's entrypoint and command, since many images (Lightpanda's among them) skip `EXPOSE`. [[src/apps/manager.rs#not_ready_message]] words the error; [[src/apps/manager.rs#spawn_readiness_probe]] sets it on the app after inspecting the image with `docker image inspect` or, on Apple containers, `container image inspect`. The proxy returns these reasons as the 503 body, not just the `x-amoeba-rejection-reason` header, so the console's Test dialog and curl show them.

## Cold start cap

No request waits longer than `AMOEBA_COLD_START_MAX_WAIT_SECS` (default 100 s) for an app to start; past that it gets a retryable answer while the start goes on.

Tunnels and AI clients drop a request after about two minutes (OpenAI's tunnel at 120 s, queue included), so a slow start must answer before then. See `docs/private-mode.md`.

The proxy runs the driver start and the readiness wait as one shared start per service ([[src/lifecycle/container.rs#begin_or_join_start]]) on its own task, and waits on it with [[src/lifecycle/container.rs#wait_for_start]] for [[src/lifecycle/container.rs#cold_start_max_wait]]. A request arriving while a start runs joins it, even one that counts as active, and the reaper does not stop a service mid-start.

### Slow starts answer retryably

Past the cap, HTTP gets `503`, `Retry-After: 5` and reason `cold-start-pending`; the hub's `call_tool` gets JSON-RPC error `-32001` with `data.retryable`.

JSON-RPC leaves -32000..-32099 to servers; MCP SDKs already use -32001 for a request that timed out, which is safe to retry ([[src/routing/hub.rs#RETRY_LATER_CODE]]). The hub maps `app-not-ready` (still installing), which now also carries `Retry-After`, the same way. Other failures stay tool results with `isError`.

### Wait bound is configurable

`AMOEBA_COLD_START_MAX_WAIT_SECS` sets the cap in seconds; unset, zero or not a number means 100.

### Per-app startup timeout

An app's `placement.startup_timeout_seconds` sets how long a start waits for its port; unset falls back to `AMOEBA_READINESS_TIMEOUT_MS` (30 s).

[[src/lifecycle/container.rs#readiness_budget]] picks the budget for [[src/lifecycle/driver.rs#wait_until_ready]] in the proxy's cold start, the install probe and the tool-list fetch. A 30 s global budget ended slow starters such as Stirling PDF (a 2 GB JVM taking minutes on a small VPS) as `driver-not-ready` mid-boot; the library manifest now sets 600 s, so capped requests get `cold-start-pending` and a retry finds it ready.

The console shows a start in flight as "Starting 1:23 of 10:00", not "Idle". The status's `runtime` block carries `starting_since` ([[src/lifecycle/container.rs#ServiceRuntimeState#starting_since]], set when [[src/lifecycle/container.rs#begin_or_join_start]] begins one) and the effective `startup_timeout_seconds`; [[web/src/lib/services.ts#startLabel]] words it.

### Retry succeeds

The start keeps running after the capped request gives up, so the retry finds the app ready, and no second container is created.

### A finished start leaves its slot

A start that has ended, ready or failed, no longer counts as running, so the next request is not answered with a finished start's result.

The start clears its own slot in [[src/lifecycle/container.rs#begin_or_join_wake]] as it ends, before any waiter sees its result. Before, only a separately spawned task cleared it, and a request arriving before that task ran joined the finished start: after a failed start the next request got `driver-start-failed` again instead of going on to the app (`capacity_gating`, failing since v0.2.0). A start still running is joined as before.

### Concurrent first requests start or join

Concurrent first requests to a scale-to-zero app whose run state is unknown all start or join one wake; none is forwarded to an app that may not be up yet.

A request counts as occupying capacity as soon as it touches the app, before its wake begins. A second request in that window used to skip the cold start, find nothing listening and get 503 `app-restarting`: 1 to 12 of 192 such requests in the code before this fix.

[[src/routing/proxy.rs#proxy_handler]] now decides whether a request needs a start before it touches the app, and announces that start first ([[src/lifecycle/container.rs#ServiceRuntimeState#announce_start]]). A request that sees the touch also sees the announcement ([[src/lifecycle/container.rs#ServiceRuntimeState#start_pending]]) and starts or joins; the announcement is withdrawn when the start ends. The other start rules are unchanged.

## Task-aware scale-to-zero

The reaper never stops an MCP app while one of its tasks is running or a finished task's result is uncollected, so idle costs nothing and no task is dropped.

With MCP Tasks a `tools/call` can return a task handle at once and keep working; between `tasks/get` polls no request is in flight. [[src/lifecycle/tasks.rs#TaskTap]] reads MCP responses (JSON or SSE) as they stream through [[src/routing/proxy.rs#proxy_handler]], unchanged, and [[src/lifecycle/tasks.rs#TaskTracker]] keeps open task ids per service in `open_tasks.json`, so a gateway restart remembers them. [[src/lifecycle/reaper.rs#spawn_reaper_thread]] skips a service the tracker holds. Both the 2025-11-25 core shape (`result.task`, `ttl`) and the Tasks extension (`resultType: "task"`, `ttlMs`) are read ([[src/lifecycle/tasks.rs#events_in]]).

### Running tasks hold the app

A `working` or `input_required` task holds the app until its TTL (capped by `AMOEBA_TASK_MAX_HOLD_SECONDS`, 24 h); a finished one up to ten minutes until `tasks/result` is fetched; a cancelled or delivered one lets go at once.

## Zero-idle tool hub

`/mcp/hub` is one MCP server in front of every MCP app: `search_tools` searches all approved tools without starting anything, and only `call_tool` wakes the app it calls.

[[src/routing/hub.rs#handle]] serves it, stateless, JSON only. Search runs over [[src/apps/hub.rs#ToolIndex]], the tool definitions saved whenever the gateway reads an app's tool list anyway ([[src/apps/tools.rs#fetch]]), in `tool_index.json`. `call_tool` sends initialize and `tools/call` through [[src/routing/proxy.rs#proxy_handler]] with the caller attached as [[src/routing/hub.rs#HubCall]], so every proxy check, the usage log and task holding apply as for a direct call.

### Search shows only callable tools

A search lists only tools whose definition still matches its approved pin and that the caller's roles, `tool:<name>` rules and delegation allow ([[src/apps/hub.rs#may_call]]), with whether the app is awake.

### Search weighs rare words

Search drops stop words (English and Indonesian) and weighs each remaining word BM25-style by how many of the caller's callable tools it matches ([[src/apps/hub.rs#idf]]), so "the" or "for" add no noise and a rare word decides the order.

Weights come only from tools the caller may call, so other roles' tools never change a ranking. A query of only stop words still searches with them. [[src/apps/hub.rs#score]] keeps the field weights (name, title, description, service) and the bonus for matching every word.

### One sign-in for every app

An OAuth client can use `<public_url>/mcp/hub` as its resource: one consent covers the hub, and that token works only at the hub, never on an app directly.

## Health checks

`/healthz` says the process answers; `/readyz` says it can serve. Both are unauthenticated and routed before the console fallback, for Docker, Compose and load balancers.

[[src/routing/health.rs#healthz]] never looks at dependencies, so a Docker outage does not get the gateway restarted in a loop. [[src/routing/health.rs#readyz]] answers 200 only when the catalog file loads, JWKS keys are cached (JWKS mode), and the Docker Engine answers a ping within 3 seconds; otherwise 503 with each check in the body. The image's `HEALTHCHECK` and the Compose files probe `/healthz`; the nightly e2e and `amoeba-admin upgrade` wait on `/readyz` ([[ops#Upgrade#Readiness probe]]).

### Docker only when used

`/readyz` pings Docker only when a machine in the catalog uses the `docker` driver, so native mode on macOS (Apple containers) is ready without Docker.

[[src/routing/health.rs#needs_docker]] decides.

## Graceful shutdown

On SIGTERM or Ctrl-C the gateway stops accepting, gives open requests `AMOEBA_DRAIN_SECONDS` (default 25) to finish, then closes the rest and exits. App containers keep running.

Leaving apps up means a restart or upgrade does not cold-boot every app. Long SSE streams that outlast the drain are closed, which clients see as a clean end of stream rather than a 502. Open MCP tasks are written to `open_tasks.json` before exit ([[src/lifecycle/tasks.rs#TaskTracker#flush]]). Compose sets `stop_grace_period: 30s`, above the drain, so Docker never kills the process mid-drain. The signal handling lives in `shutdown_signal` in `src/main.rs`.

## Built-in HTTPS

With `AMOEBA_DOMAIN` (or `[server.tls] domain`) the gateway serves HTTPS for that name itself, with Let's Encrypt certificates over TLS-ALPN-01, so only port 443 must be reachable.

[[src/config/settings.rs#TlsSettings]] holds the domain, `acme_email`, `acme_cache_dir` (default `/etc/amoeba/acme`), `staging`, and the HTTPS (`0.0.0.0:443`) and redirect (`0.0.0.0:80`) addresses; each has an `AMOEBA_*` variable, and a domain from the environment applies when the config file names none. [[src/net/tls.rs#serve]] answers ACME challenges and serves the app with HTTP/1.1 and HTTP/2 (WebSocket upgrades included), sets `X-Forwarded-Proto: https`, and gives requests the client address like the plain listener. The plain listener on `bind_addr` (8080) stays on for internal traffic. TLS uses ring, like the rest of the stack.

`docker-compose.public.yml` is the one-command setup: ports 80 and 443, the same container and volume as the quick start. Without a domain nothing changes: no port 443, no Let's Encrypt. The Caddy setup (`docker-compose.yml`) stays for people who prefer it; there `AMOEBA_DOMAIN` goes to Caddy only, as its site name (`localhost` when unset), and the gateway stays on plain HTTP behind it.

### OAuth follows the domain

A domain makes `https://<domain>` the OAuth server's address and turns the server on in local JWT mode, so connectors sign in with one URL. An explicit `[oauth] enabled = false` (or `AMOEBA_OAUTH_ENABLED=false`) wins.

[[src/config/settings.rs#AmoebaConfig#apply_domain]] does this before validation, so the URL goes through the same `validated_public_url` checks as a hand-written one.

### Port 80 redirects

Plain HTTP on port 80 answers every request with a 308 to `https://<domain>` plus the same path and query. The target comes from settings, never from `Host`, so it cannot be an open redirect.

[[src/net/tls.rs#redirect_router]] serves it; `http_redirect_bind_addr = ""` turns it off.

### Certificate cache

Certificates and the ACME account key are cached on disk, so a restart serves the cached certificate without asking Let's Encrypt again. The directory is made owner-only because it holds private keys.

rustls-acme writes its files with the default umask, which left the certificate's private key world-readable; [[src/net/tls.rs#private_dir]] sets the directory to `0700` at startup.

### Connect card

The console's home shows "Connect any AI": a picker of clients, each with a ready-made config for the tool hub and a copy button, from `GET /admin/server`.

[[src/routing/admin.rs#server_info]] reports the version, the hub URL (from the OAuth issuer, else forwarded headers), and whether it is HTTPS and OAuth is on. [[web/src/lib/connect.ts#connectAdvice]] words the ChatGPT and Claude.ai advice: without HTTPS it points to `AMOEBA_DOMAIN` or a tunnel, since those connectors only connect over HTTPS.

#### Client picker

ChatGPT / Claude.ai, Claude Code, Gemini CLI, VS Code, Cursor and Codex each get the file to edit, the exact snippet for `/mcp/hub`, and the next step. Sign-in is the default where it works; otherwise a Use apps token placeholder.

[[web/src/lib/connect.ts#clientConfig]] builds them. OAuth needs HTTPS and Amoeba's OAuth server on. Claude Code, Gemini CLI and Codex sign in through loopback redirects ([[oauth#Clients#Loopback apps register by default]], [[oauth#Clients#Loopback redirects may use any port]]); VS Code's and Cursor's callbacks are not on loopback, so they always get a token, read from a hidden prompt or the environment rather than written into the file. Formats follow each client's docs: `claude mcp add --transport http`, `~/.gemini/settings.json` `mcpServers.<name>.httpUrl`, `.vscode/mcp.json` `servers` with `inputs`, `~/.cursor/mcp.json` `mcpServers` with `${env:...}`, and `~/.codex/config.toml` `[mcp_servers.<name>]` with `oauth_resource` (Codex sends no `resource` otherwise) or `bearer_token_env_var`.

## Installed-service MCP

`POST /mcp` is one MCP server for every service already installed. A client registers Amoeba once and then sees those services' tools.

[[src/routing/installed_mcp.rs#mcp_handler]] checks the bearer token, lists the MCP tools the caller may use (named `service__tool`), and offers one HTTP tool for each other service. `tools/call` goes through [[src/routing/proxy.rs#proxy_handler]], so the same role check and scale-to-zero wake apply. `GET /mcp` returns 405 because this server does not stream unsolicited messages.

It speaks 2026-07-28 per request and 2024-11-05 to 2025-11-25 through `initialize` ([[gateway#MCP protocol revisions]]); `initialize` answers with the client's handshake version, else 2025-11-25. Toward the apps the gateway still asks for 2025-03-26. Every server accepts it, and later versions need an extra header on each request.

### Only approved tools are listed

An upstream tool is listed only if its definition still matches the fingerprint an admin approved. A reworded or new tool stays hidden, so its text never reaches the model.

[[src/routing/installed_mcp.rs#allowed_tools]] applies the same rule as the tool hub. An app with no pins yet lists all its tools, as the hub does. Calls are checked again by the proxy.

### Lists follow per-tool permissions

Each caller sees only the tools their roles may call. Different users can get different lists.

The check is [[src/apps/hub.rs#may_call]]: delegation, the app's role for its MCP path, and any `tool:<name>` or `tool:*` entry.

### Per-caller cache

Upstream tool lists are cached for about a minute per caller and role set; a failed discovery only for 5 seconds. Pins and roles are applied on every `tools/list`, so an approval shows at once.

[[src/routing/installed_mcp.rs#McpCache]] lives in `AppState`. A list is keyed by the app (name, host, port, path), the caller, and their roles. Expired lists are dropped, and at most 1024 are kept.

### Sessions are per caller

Upstream MCP sessions are kept per app and per caller, so a stateful server such as a browser never shares state between users.

The caller is the token's org, subject and acting app, not its id, so a refreshed token keeps its session. A session idle for 30 minutes is dropped, and at most 1024 are kept; the oldest goes first.

### Tool names

Upstream tool `browser_navigate` on `playwright-mcp` is exposed as `playwright-mcp__browser_navigate`. A name with no separator is that service's HTTP tool.

### Responses

An upstream MCP reply may be a JSON object or an SSE `data:` line. The hub reads the last JSON message in the stream.

### Unknown tools

Calling a tool that does not exist, or one for a service that is not installed, is a JSON-RPC error -32602, as on the hub and as the MCP spec asks.

[[src/routing/installed_mcp.rs#call_tool]] returns it. A tool that exists but the caller may not call stays a tool result with `isError`, so the model reads why.

## MCP protocol revisions

`/mcp` and `/mcp/hub` are dual-era: a 2026-07-28 client sends no handshake and names its revision in each request's `_meta`; older clients still open with `initialize`.

[[src/routing/mcp_protocol.rs#negotiate]] decides per request, after the Origin and token checks; each endpoint names its revisions in a [[src/routing/mcp_protocol.rs#Server]] (`/mcp` also 2024-11-05). The hub's search still starts nothing in either era. Results, `docs/compatibility.md` and `conformance/baseline-2026-07-28.yml` describe what the suite checks.

### Legacy and modern requests

A request is 2026-07-28 when `_meta` names a protocol version, the `MCP-Protocol-Version` header names a non-handshake version, or it is `server/discover`. Anything else is served as before.

A client asking `initialize` for 2026-07-28 is a handshake client and gets 2025-11-25 ([[src/routing/mcp_protocol.rs#Server#initialize_version]]). On 2026-07-28, `initialize`, `ping` and any other missing method get HTTP 404 with -32601 ([[src/routing/mcp_protocol.rs#RpcError#method_not_found]]).

### Request checks

A 2026-07-28 request is checked in the spec's order, each failure HTTP 400: `_meta` fields (-32602), the version header (-32020), a version the endpoint speaks (-32022), then `Mcp-Method` and `Mcp-Name` (-32020).

`_meta` must hold `io.modelcontextprotocol/protocolVersion` and `clientCapabilities`. `Mcp-Name` mirrors the tool name on `tools/call` and may be `=?base64?…?=`. -32022 carries `supported` and the `requested` version, so a client can retry with one we speak.

### Results

Every 2026-07-28 result gets `resultType: "complete"` and the server's identity in `_meta`; `server/discover` and `tools/list` also get `ttlMs` and `cacheScope` ([[src/routing/mcp_protocol.rs#RequestContext#complete]]).

Discovery and the hub's two tools are `public` for an hour. `/mcp`'s list depends on the caller, so it is `private` for a minute, as long as upstream lists are reused. An app result that is not `complete` becomes a tool error ([[src/routing/mcp_protocol.rs#upstream_result]]): the gateway cannot relay an app's input request.

### Input required

[[src/routing/mcp_protocol.rs#input_required]] builds an `InputRequiredResult` for a tool that needs the user. Confirming a risky call is its one use ([[gateway#Confirm before write]]).

It refuses with -32021 (and `requiredCapabilities`) when the client did not declare the capability a request needs, and refuses a legacy request, which cannot retry with input. [[src/routing/mcp_protocol.rs#retry_of]] reads `inputResponses` and `requestState` and refuses malformed ones with -32602.

### Sealed request state

`requestState` is sealed with HMAC-SHA256 and bound to the caller, the method and a digest of the request, with an expiry; anything else is refused with -32602.

[[src/routing/mcp_protocol.rs#StateSigner]] keeps its key in memory, made at startup, so state does not survive a restart. Both endpoints run [[src/routing/mcp_protocol.rs#verified_retry]] on every `tools/call`. Only a confirmation seals state, so any other `requestState` is refused.

## MCP Origin check

`/mcp` and `/mcp/hub` answer 403 when a request's `Origin` is neither a loopback origin nor the gateway's public URL. This is the MCP spec's DNS-rebinding rule.

[[src/routing/mcp_origin.rs#reject_untrusted]] runs before the token check. The public URL is the OAuth issuer (`oauth.public_url`, which a domain also sets). An origin taken from `Host` is not trusted, since under DNS rebinding the attacker picks it. Requests without `Origin`, from native and server-side clients, pass. The per-app proxy `/v1/<app>/` does not check it; the app decides.

## Personal tokens

The console's CLI & MCP dialog makes a long-lived token for the CLI, `/mcp` or `amoeba-mcp`. Any signed-in user can make one; its kind decides which roles it carries.

`POST /auth/mcp-token` ([[src/routing/auth.rs#issue_mcp_token]]) takes `kind`, `ttl_seconds` and a `label`, and needs a console sign-in: a personal, OAuth, delegated or service token cannot mint another ([[src/auth/mod.rs#Claims#is_sign_in]]). The token carries its `kind` claim and is recorded in the issued-token registry with its owner. [[web/src/components/CliInfoModal.tsx#CliInfoModal]] offers only the kinds the user may make ([[web/src/lib/personalTokens.ts#kindsFor]]); the gateway enforces them. A service row's Token button stays limited to that one service.

| Kind | Roles | Who | Longest |
|---|---|---|---|
| `use` (default) | all of the user's; the admin API refuses it | everyone | 366 days |
| `deploy` | `deployer` only | admins and deployers | 90 days |
| `admin` | all of the user's | admins | 30 days |

A `use` token reaches the apps the user's roles unlock, `admin` included, so an admin's everyday token works with apps that grant `admin`. The admin API refuses it by its kind, not its roles ([[src/auth/mod.rs#Claims#opens_admin_api]], [[src/auth/middleware.rs#has_admin_rights]]), as do the token list's `?all=true` and revoking others' tokens. There is no never-expiring token ([[src/routing/auth.rs#TokenKind]]).

### Deploy tokens

The `deployer` role opens only the deploy routes under `/admin`, and only for apps its user deployed. This is the token `amoeba-mcp` gets.

Deploy routes: install (`POST /apps`, library install), `GET /apps`, `GET|PATCH|DELETE /apps/<name>`, `PATCH /apps/<name>/settings`, the build routes, `POST /apps/<name>/token`, and the app files routes (`files`, `files/<folder>/<path>`, `file-history`). Every other admin route (users, tool approval, service token lists, OAuth connections, server info) needs `admin`. [[src/auth/middleware.rs#require_deploy_access]] lets a deployer through for a name it deployed or one not in use yet.

Each install records the installing user as `deployed_by` on the service. An upgrade of the same app keeps the owner, so a deployer still manages an app an admin upgraded. A deployer cannot replace someone else's app by installing over its name (403), and `GET /apps` shows it only its own.

#### Deployers change their own app files

A deployer reads, writes and deletes the app files of apps it deployed, and reads their history, without reinstalling; on anyone else's app every files route answers 403.

It could already reset its app's files by uninstalling and reinstalling; single writes are smaller and each gets an audit line with the deployer as `who`. There is no approval step: a write goes live at once, and `amoeba-mcp` agents hold this role. A `use` token keeps the role but the admin API still refuses it.

### Full admin tokens

A `kind: admin` token keeps every role, `admin` included, for at most 30 days. Only admins may make one, and the console marks it as the choice to make on purpose.

### List and revoke

`GET /auth/mcp-tokens` lists the caller's unexpired personal tokens (metadata only); an admin adds `?all=true` for everyone's. `DELETE /auth/mcp-tokens/<jti>` revokes one: your own, or anyone's as an admin.

New roles, a new password, disabling ([[users#Disabling a user]]) or deleting the user ends all of that user's personal tokens at once ([[src/state.rs#AppState#revoke_personal_tokens_for_user]]), so no token keeps rights its user lost.

## Flow guard

An injected web page can make an agent read private data and send it out. Amoeba knows which apps read the open web, hold private data or can send out, so it refuses the call that would complete that chain.

A client that can show the user a form is asked to confirm that call instead of being refused ([[gateway#Confirm before write]]).

A leak needs all three in one agent's session: untrusted input (where the injected instruction hides), private data, and a way out. [[src/routing/flow.rs#FlowGuard]] remembers per user when calls last brought in the first two; once both are within the window, a call to anything that sends out is refused. `AMOEBA_FLOW_GUARD` is `enforce` (default), `monitor` (log and record only) or `off`; `AMOEBA_FLOW_WINDOW_MINUTES` sets the window (60).

### The rule

A call that `sends_out` is refused when earlier calls in the window read both `untrusted_input` and `private_data`. Order does not matter; reads are never refused.

A call's reads are remembered only once the app answered with success ([[src/routing/flow.rs#FlowGuard#record]]): a call that failed upstream, or was refused later (an unapproved tool), never brought anything in. So a fetch tool (untrusted and sends out) right after a database read is allowed once, and the next one is refused. A single call to an app with all three labels is not refused by itself; give its tools their own labels instead. The refusal (403, reason `flow-blocked`) names the app and the two earlier sources, so the agent can explain it.

### Labels

A manifest's `flow` block sets `private_data`, `untrusted_input` and `sends_out`, with `tools` giving single MCP tools labels that replace the app's ([[src/routing/flow.rs#call_flags]]).

On an MCP app's MCP endpoint only `tools/call` carries labels; protocol messages (`initialize`, `tools/list`, notifications) carry none ([[src/routing/flow.rs#is_mcp_endpoint]]), so an app with all three labels is not refused on its second message. Its other paths, such as REST routes, keep the app's labels.

Without a `flow` block, labels are derived at install ([[src/apps/schema.rs#AppManifest#flow_labels]]): declared secrets mean private data, and `sandbox.egress` means untrusted input and sending out, since such an app can fetch and post anywhere. Library apps declare theirs: fetchers, browsers and search read untrusted input and send out; databases, file servers and dashboards hold private data; GitHub and Atlassian do all three. Services written by hand have no labels and are not checked. An unknown label is refused.

### Enforced in the proxy

The check runs in [[src/routing/proxy.rs#proxy_handler]] after the role checks, so `/v1`, `/mcp`, the hub and calls an app makes for its caller are all covered.

The session is the user (`<org>/<user>`), not the token, so a new token or an app calling for the user (`calls`) counts as the same agent. Two chats by one user share it: the guard errs towards refusing. Public services are not checked: their callers carry no identity.

### Admin view

`GET /admin/flow` lists the mode, the window, sessions holding untrusted input or private data (with where each came from) and the last 200 refused calls. `POST /admin/flow/clear` with `{"session": "<org>/<user>"}` lets that user's agent continue.

Clearing is admin-only, so an injected agent cannot clear its own session ([[src/routing/flow.rs#clear_flow_session]]).

The same list holds confirmation steps ([[gateway#Confirm before write]]): `asked`, `pending`, `confirmed`, `declined`, and `blocked` when the client could not be asked. Each event's `reason` is `flow` or `confirm`; `confirm` in the response gives the mode, the approver and how many confirmations wait.

## Confirm before write

A risky tool call waits for the user's yes before it runs and before its app wakes. A call the flow guard would refuse is asked about instead, when the client can show the user a form.

[[src/routing/confirm.rs#gate]] runs in `/mcp` and `/mcp/hub` on every `tools/call` that names an app, after the role and pin checks, so no one is asked to confirm a call they may not make. It asks through MCP 2026-07-28's input-required round trip ([[gateway#MCP protocol revisions#Input required]]).

### What is risky

Two things make a call need confirmation: the flow rule would refuse it, or the manifest marks the tool (or app) `confirm: true`. Tool annotations do not count.

[[src/routing/confirm.rs#assess]] reads the flow guard without recording anything ([[src/routing/flow.rs#FlowGuard#would_block]]), so the rule counts only in `enforce` mode; `monitor` and `off` behave as before. `confirm: true` sits in the `flow` block next to the labels and, like them, a tool's entry replaces the app's; it counts in every flow guard mode because an admin set it on purpose.

MCP `destructiveHint` and `readOnlyHint` are not used. They come from the app, and the spec makes a tool without annotations destructive, so honouring them would ask about almost every call and teach users to click yes. Marking the few tools that delete, pay or publish is the conservative default.

### Asking a capable client

A 2026-07-28 client that declared `elicitation` gets an `InputRequiredResult` with one form, `confirm`. On retry with the sealed state and an accepted form, the call runs; anything else is a tool error and nothing reaches the app.

Accepted means `action: "accept"` with `content.confirm: true`. Decline, cancel or an unticked box is a decline. The approved call carries a [[src/routing/confirm.rs#Confirmed]] request extension through the proxy, which then skips the flow rule and the `confirm` refusal for exactly that service and tool set ([[src/routing/confirm.rs#Confirmed#covers]]). Extensions cannot come from the network, so a client cannot claim one.

### The form

The form's message names the tool and app, a one-line argument summary (cut at 300 characters), and why it is risky. For the flow rule it names the two earlier sources, as the refusal does.

[[src/routing/confirm.rs#ApprovalRequest#prompt]] builds it; [[src/routing/confirm.rs#confirm_schema]] is one required boolean.

### Single use and short lived

A confirmation covers one call. Its `requestState` is sealed to the caller, `tools/call` and a digest of the tool name and arguments, expires after 5 minutes, and names an id that is used up on the first retry.

[[src/routing/confirm.rs#Confirmations]] keeps the open ids in memory (at most 10,000). A replay, a tampered state, the state on other arguments, or a retry without an answer to `confirm` is refused with -32602. A restart forgets the ids, so old states stop working.

### Clients that cannot be asked

A legacy client, a 2026-07-28 client without `elicitation`, and plain `/v1` callers are refused as before. The tool error says confirmation is needed and why; enforcement is not weakened.

On `/mcp` and the hub the refusal is a tool error with the flow guard message (or the `confirm` one) and the reason it could not ask. On `/v1` the flow rule answers 403 `flow-blocked` as before, and a marked tool answers 403 `confirmation-required`. `AMOEBA_CONFIRM` is `ask` (default) or `refuse`; `refuse` never asks and refuses every such call, as before this feature. An unknown value refuses.

### Before the app wakes

The decision is made before anything is sent to the app. The `/mcp` and hub paths would otherwise send `initialize` first, which wakes a sleeping app, so the gate runs before that.

The proxy's own checks stay before the cold start in [[src/routing/proxy.rs#proxy_handler]] as a second line. If the session changes between the gate and the proxy, the proxy still refuses.

### Approvers

Who decides is an [[src/routing/confirm.rs#Approver]]. [[src/routing/confirm.rs#SelfConfirm]] takes the calling user's answer; an external approver, such as a manager's sign-off in another product, plugs in behind the same trait.

An approver's `begin` asks the user, answers pending with a ticket, or denies. Its `decide` runs on each retry and returns approved, denied or pending; a pending one is sealed again with its ticket and the user is shown a "waiting" form to check again or withdraw. Withdrawing is always the user's. `AMOEBA_APPROVER` is `self` (default); any other name is an approver this build lacks ([[src/routing/confirm.rs#Unavailable]]), which refuses rather than falling back to self confirmation. Code embedding the gateway installs one with [[src/routing/confirm.rs#Confirmations#set_approver]]. No external approver ships here.

The trust assumption: the answer comes back in the client's `inputResponses`, filled from the client's UI, and no gateway endpoint or tool approves a call, so an injected agent cannot approve its own through a tool. A client that lets the model answer forms, or an agent holding the token and speaking MCP itself, can still say yes; an external approver covers that case, because it decides from its own records and treats the client's accept only as "check again".

## App stopped outside Amoeba

An app whose container was stopped or removed outside Amoeba, while the gateway still counted it as running, is started again on the next request instead of answering 502 until its idle timer ran out.

When forwarding, or opening a WebSocket, finds nothing listening at the app's address, [[src/routing/proxy.rs#proxy_handler]] marks the app stopped and answers 503 `app-restarting` with `Retry-After: 1`; the next request takes the cold-start path. The tool hub counts the reason as retryable, and `/mcp` retries a failed tool call once, which starts the app.

