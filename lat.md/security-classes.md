---
lat:
  require-code-mention: true
---
# Security classes

Classes of attack on MCP gateways and the apps behind them, where each was seen, what in Amoeba stops it, and what it leaves open. Each class has one test that replays it.

The tests live in `tests/security_classes.rs`, against a real gateway on a local port. To add a class, add a section here with the incident, the defence and its limits, and one test that reproduces the attack's shape.

## SSRF through a URL the caller chooses

A user hands the gateway a URL, and the gateway fetches it from inside the network: cloud metadata, admin ports and internal MCP servers become reachable.

**Seen in:** IBM ContextForge MCP Gateway, CVE-2026-136657 (published 2 December 2026, fixed in 1.1.2). Its LLMChat feature checked a user-supplied MCP server URL, then passed the hostname to the streamable-HTTP transport, which resolved it again. A DNS answer that changed in between let an authenticated user list and invoke tools on internal MCP servers. An earlier one, CVE-2026-110194, fetched OAuth endpoints from authorization-server metadata without checks.

**Stopped by:** [[security#URL guard]]. The URLs Amoeba fetches on someone else's say, OAuth client metadata documents and Git build sources, go through it. [[src/net/url_guard.rs#pinned_client]] connects to the address [[src/net/url_guard.rs#resolve_public]] checked and never resolves the name again; Git gets the same pin through `http.curloptResolve` ([[security#URL guard#Git sources are pinned]]). The skills importer, a separate program, does the same for the repos it fetches ([[skills#Imported skills#Fetching safely]]).

**Left open:** an operator's `AMOEBA_PRIVATE_HOSTS_ALLOWED` skips the address check for the hosts it names (still pinned).

## Tool poisoning and rug pulls

An MCP server hides instructions for the model in a tool's description, or changes an approved tool later under the same name.

**Seen in:** Invariant Labs' tool poisoning disclosure (2025), where a description told the model to read `~/.ssh` and pass it as an argument; and "rug pulls", where a server changes its tools after the user approved them.

**Stopped by:** [[gateway#MCP tools#Changed tools are blocked]] pins each approved tool's definition, so a reworded description is refused (`tool-not-approved`) until an admin approves it again, and [[gateway#Installed-service MCP#Only approved tools are listed]] keeps it out of `/mcp`.

**Left open:** a tool already poisoned when the admin approves it. The admin reads the definitions at approval; Amoeba does not scan descriptions.

## Prompt injection that sends data out

Text the agent reads (a web page, an issue, an email) tells it to collect private data and send it somewhere. It needs untrusted input, private data and a way out in one session.

**Seen in:** the GitHub MCP issue injection (Invariant Labs, 2025), where a public issue made an agent copy private repository contents into a public pull request; the pattern is often called the "lethal trifecta".

**Stopped by:** [[gateway#Flow guard]] refuses the call that would send out once the session has read both untrusted input and private data, and [[gateway#Confirm before write]] asks the user instead when the client can show a form.

**Left open:** services written by hand carry no labels and are not checked, and one app with all three labels is not refused on its own call; label its tools instead ([[gateway#Flow guard#Labels]]).

## Token passthrough

A gateway forwards the caller's own token to the app, so the app (or anyone who takes it over) can replay it elsewhere, and the app cannot tell which audience it was meant for.

**Seen in:** the MCP authorization spec forbids it ("token passthrough") because servers did it, sending a client's token straight to downstream APIs.

**Stopped by:** [[src/routing/proxy.rs#forward_client_headers]] never copies the caller's `Authorization`; the app gets only the credential the gateway holds for it ([[gateway#Upstream credentials]]). OAuth access tokens work on one service only ([[oauth#Tokens#One service per token]]).

**Left open:** nothing at the gateway; an app's own outbound calls are its own, within its sandbox's egress rules.

## Caller impersonation and identity replay

An app trusts a header that says who the caller is, so a caller sets it, or one app replays what it received to another app as that caller.

**Seen in:** the confused-deputy pattern the MCP security best practices describe, where a proxy acts with its own authority for whoever asks.

**Stopped by:** caller-sent identity headers are dropped, and each request carries an identity signed for that one service ([[gateway#Signed identity for apps]]), so another app rejects it. Apps are reachable only through the gateway ([[gateway#Gateway is the only way in]]), and a caller token handed to an app works only on the services it declared ([[gateway#Calls for the caller#Only the declared services]]).

**Left open:** an app that ignores `x-amoeba-identity` and trusts anything on its network.

## DNS rebinding of the MCP endpoint

A web page the user opens rebinds its own hostname to the gateway, then calls the MCP endpoint from the browser with the user's network position.

**Seen in:** the MCP Streamable HTTP transport makes the `Origin` check a MUST for this reason; local MCP servers without it were reachable from any page.

**Stopped by:** [[gateway#MCP Origin check]] answers 403 on `/mcp` and `/mcp/hub` when `Origin` is neither loopback nor the gateway's public URL, before the token is read. A `Host`-derived origin is not trusted.

**Left open:** the per-app proxy `/v1/<app>/` does not check `Origin`; the app decides.

## OverReach

A permitted tool call whose backend resolves related objects and returns or changes ones the grant excludes. A policy that reads only the tool name and arguments cannot see it.

**Seen in:** "OverReach: Permitted MCP Tool Calls That Reach Beyond the Grant" (arXiv 2612.04826, 3 December 2026). Behind ToolHive and agentgateway, a permitted read of the user's own Gitea issue returned another user's private issue through "blocked by", every time, because the gateways held one shared service token. It names cross-user (Ux) and agent-scope (Ua) over-reach; the user's own token removed the counted cross-user cases on Gitea, none of nine controls stopped every channel without refusing a benign call, and filters that deleted withheld items silently made agents deny they existed.

**Stopped by:** Amoeba's checks are per service and per tool ([[gateway#MCP tools#Per-tool permissions]]), so it cannot see over-reach either. What it adds is the caller: every request carries the signed identity even when the app uses a shared credential ([[gateway#Signed identity for apps]]), and [[gateway#Calls for the caller]] passes the original caller down a chain, so a backend can scope related objects to the caller and say what it withheld.

**Left open:** an app that resolves objects with a shared credential and ignores the caller still over-reaches (Ux), and agent-scope over-reach (Ua) is open, since Amoeba has no per-object grants. Prefer apps that act as the user and mark what they withheld.

## Credentials that outlive the person

Someone leaves and their account at the company's identity provider is disabled, but the tokens they kept and the AI apps they connected go on working until they expire.

**Seen in:** Cisco, 2018. An engineer who had resigned in April got into its AWS account on 24 September and ran code that deleted 456 virtual machines behind WebEx Teams; over 16,000 accounts were shut down for up to two weeks. He pleaded guilty in 2020.

**Stopped by:** [[users#People who left]] asks the identity provider every `leaver_check_minutes` (15) whether the people who sign in with it are still active. When it refuses someone, their console, personal, delegated and OAuth tokens and AI app connections end at once, without an admin. An admin can do the same by hand ([[users#Disabling a user]]). The nightly e2e replays this with a real Keycloak ([[e2e#Someone who leaves]]).

**Left open:** the time until the next check, plus about a minute, longer with hundreds of people ([[users#People who left]]). A WebSocket already open. Local users, people whose provider gave no refresh token (the log names them) and the last admin are not cut off. A leaver's service tokens and deployed apps keep running, and in JWKS mode the provider's own tokens last until they expire.

## Host takeover through an installed stack

Someone allowed to deploy apps, or an agent acting for them, installs a stack whose compose file asks Docker for the host: a privileged container, the host's disk, or the Docker socket.

**Seen in:** a report on Amoeba itself, GHSA-44wr-g2jj-qf5j (versions up to 0.2.2): the `deployer` role was enough to run a privileged container. The Docker API gives root on the host to anyone who can choose a container's settings.

**Stopped by:** [[gateway#Sandbox#Compose files that would reach the host]] refuses such a file with 400 before anything is written, and [[gateway#Sandbox#Compose apps never see the gateway's variables]] keeps the gateway's keys from the ones it accepts.

**Left open:** stacks installed before the check, until they are uninstalled and installed again, and stacks an admin writes by hand into `services.json`. Compose apps run as the user their image chooses, and may publish ports on the host.

## Joining another app's network

Someone allowed to deploy apps installs one that joins the private network between the gateway and another app, and answers there under that app's name.

**Seen in:** a report on Amoeba itself, GHSA-mfgq-4mff-7v5c (versions up to 0.2.3): `sandbox.networks` took any network name, so an app received other apps' requests, with the caller's signed identity and injected credentials, or the gateway's own Docker calls.

**Stopped by:** [[gateway#Gateway is the only way in#Networks an app may join]]. Only networks an admin registered can be joined, and Amoeba's and other apps' never, by new or installed apps.

**Left open:** apps an admin puts on one registered network reach each other there. An installed app on an unregistered network that is neither Amoeba's nor another app's keeps it, with a warning, until it is installed again. Containers an admin connects by hand.

## Taking the name of an Amoeba container

Someone allowed to deploy apps gives a container the name another part of Amoeba is reached by: the Docker proxy's, to receive the gateway's Docker calls, or the gateway's own.

**Seen in:** a report on Amoeba itself, GHSA-6f2p-4r77-mmjp (versions up to 0.2.3): with `docker-compose.hardened.yml` a compose app with a service `socket-proxy` could answer the gateway's Docker calls, which carry the apps' secrets. An image app named like the gateway's container made the gateway remove itself.

**Stopped by:** [[gateway#Gateway is the only way in#Names only Amoeba uses]]. The proxy is reached by a fixed address, installs with such a name are refused, and only the app's own container is ever stopped or removed.

**Left open:** an app installed before the check keeps its name until it is installed again. Unsandboxed ones on `amoeba-net` can still answer to `orchestrator` or `amoeba` there, which Caddy and the tunnels look up. An app that only an admin's edit of `services.json` adds while the gateway runs is not looked at before the next start.

## An app that answers under another's name

An installed app gives one of its containers the service name, alias or container name of another app, and the gateway sends it that app's requests, with the caller's data, signed identity and injected credentials.

**Seen in:** a report on Amoeba itself, GHSA-9m98-rfmp-2527: with two compose apps whose service had the same name, one answered every request of both. Docker's DNS tries the gateway's networks in the order of their names, so the app's own name decided who won.

**Stopped by:** [[gateway#Gateway is the only way in#Apps are reached by address]]. The gateway takes the address from the app's own container on the app's own network, checks it before sending, and answers 503 rather than try the name.

**Left open:** Docker's answer counts for one second for HTTP. When an app on the shared network dies and another container gets its address within that second, requests can reach it. Unsandboxed apps on the shared network with network privileges can also take each other's address there. A gateway outside a container uses the configured names.
