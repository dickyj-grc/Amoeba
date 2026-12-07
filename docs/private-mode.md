# Private mode: reach Amoeba with no open ports

ChatGPT, Claude and other AI clients call your MCP servers from the internet. There are three ways to let them reach Amoeba. Two of them open no inbound port at all.

| | Public domain, built-in HTTPS | Cloudflare Tunnel | OpenAI Secure MCP Tunnel |
| --- | --- | --- | --- |
| Inbound ports | 80 and 443 | none | none |
| You need | a DNS name pointing at the host | a Cloudflare account and a domain on it | an OpenAI organization with Tunnels access |
| Works with | any client | any client | ChatGPT and the OpenAI API only |
| Sign-in | Amoeba's OAuth, as is | Amoeba's OAuth, as is | a token, or your company's IdP (see [Sign-in through the OpenAI tunnel](#sign-in-through-the-openai-tunnel)) |
| Reaches | the console, `/v1/<app>/`, `/mcp/hub` | the console, `/v1/<app>/`, `/mcp/hub` | `/mcp/hub` only |
| Request limit | none from Amoeba's side | about 100 s on Cloudflare's free plans (check your plan) | 120 s, 10 MiB |

Pick the public domain if the host already has a public address. Pick Cloudflare Tunnel if it doesn't and you want every client and the console. Pick the OpenAI tunnel if only ChatGPT or the OpenAI API needs it and nothing at all may be exposed on the internet.

## Public domain with built-in HTTPS

Amoeba gets a certificate for your domain itself.

1. Point a DNS `A` (or `AAAA`) record for your domain at the host.
2. Open ports 80 (certificate challenge, redirect) and 443 (HTTPS).
3. Set `AMOEBA_DOMAIN` (for example `amoeba.example.com`) and `AMOEBA_ACME_EMAIL` (where the certificate authority sends expiry notices) on the `amoeba` service, and publish ports 80 and 443.

The README's quick start shows the exact command.

## Cloudflare Tunnel

`cloudflared` runs next to Amoeba and opens an outbound connection to Cloudflare. Cloudflare serves your hostname with HTTPS and sends the requests down that connection.

1. In the Cloudflare dashboard, go to **Zero Trust > Networks > Tunnels** and create a tunnel of type **Cloudflared**. Copy its token (the long string after `--token` in the install command it shows).
2. On the tunnel's **Public Hostname** tab, add a hostname (for example `amoeba.example.com`) with service type **HTTP** and URL `amoeba:8080`.
3. Start Amoeba with the tunnel:

   ```bash
   export TUNNEL_TOKEN=eyJ...
   docker compose -p amoeba -f docker-compose.quickstart.yml \
     -f docker-compose.tunnel.yml --profile cloudflare up -d
   ```

4. Set `AMOEBA_OAUTH_PUBLIC_URL=https://amoeba.example.com` on the `amoeba` service, so OAuth sign-in and the MCP discovery documents name the public address.
5. Add `https://amoeba.example.com/mcp/hub` (or `/v1/<app>/...`) to your AI client.

The overlay binds Amoeba's port 8080 to `127.0.0.1` only, so you can still open the console on the host itself, but nothing else on the network can reach it.

Cloudflare's docs: [Create a tunnel (dashboard)](https://developers.cloudflare.com/cloudflare-one/connections/connect-networks/get-started/create-remote-tunnel/).

## OpenAI Secure MCP Tunnel

OpenAI's `tunnel-client` runs next to Amoeba, long-polls OpenAI over HTTPS, and forwards each MCP request to the hub at `http://amoeba:8080/mcp/hub`. Only ChatGPT and the OpenAI API can use it. OpenAI's guide: [Secure MCP Tunnel](https://developers.openai.com/api/docs/guides/secure-mcp-tunnels); the client's [onboarding guide](https://github.com/openai/tunnel-client/blob/master/docs/onboarding.md).

1. On the OpenAI Platform, open [Settings > Organization > Tunnels](https://platform.openai.com/settings/organization/tunnels). Create a tunnel and note its id (`tunnel_...`). You need the Tunnels **Read** and **Use** permissions; an organization owner grants them.
2. Create a runtime API key for the client.
3. Download the **Linux** build of `tunnel-client` for your host's CPU from the same page, save it next to the compose files as `./tunnel-client`, and make it executable (`chmod +x tunnel-client`). OpenAI publishes no container image, so the overlay mounts this file into a minimal image (`gcr.io/distroless/base-debian12`).
4. Start Amoeba with the tunnel:

   ```bash
   export CONTROL_PLANE_API_KEY=sk-...
   export CONTROL_PLANE_TUNNEL_ID=tunnel_...
   docker compose -p amoeba -f docker-compose.quickstart.yml \
     -f docker-compose.tunnel.yml --profile openai up -d
   docker logs -f amoeba-openai-tunnel
   ```

   The overlay runs `tunnel-client run` and passes `MCP_SERVER_URL=http://amoeba:8080/mcp/hub`, `CONTROL_PLANE_API_KEY` and `CONTROL_PLANE_TUNNEL_ID` as environment variables, which the onboarding guide lists. If your client version wants them as flags or a profile instead (`tunnel-client init` / `--profile`), check the onboarding guide; `tunnel-client doctor --explain` diagnoses a setup.
5. In ChatGPT, add a custom MCP server, choose **Tunnel** under **Connection**, and pick the tunnel. With the OpenAI API, pass the id as `tunnel_id` in the MCP tool definition instead of a `server_url`.

### Sign-in through the OpenAI tunnel

The tunnel forwards `Authorization` headers to Amoeba, and MCP sign-in discovery travels through it. But OpenAI says the authorization server itself is not tunneled: the browser and the OAuth client go straight to it. Amoeba's own sign-in page sits on the private host, so OAuth against Amoeba fails here. Two options:

**A token.** Send a fixed bearer token, where the client lets you set one (the OpenAI API's MCP tool takes headers; for ChatGPT, check what the tunnel connection offers).

- A **service token** works on the hub. `POST /admin/apps/<app>/token` mints a JWT whose only role is `mcp:<app>`, lasting up to a year, listed and revocable by `jti`. The hub accepts it, but `search_tools` and `call_tool` then see only the apps whose permissions grant that role. To reach several apps with one token, issue it for one app and add `mcp:<that-app>` to the permissions of the others.
- A **user's token** from `/auth/login` reaches every app that user may use, but lasts an hour by default (`AMOEBA_TOKEN_TTL_SECONDS`). That suits a test, not an integration that must keep working.

**Your company's IdP (JWKS mode).** Set `auth.mode = "jwks"` with your IdP's `issuer` and `jwks_url`, and list the IdP in `auth.authorization_servers`. The discovery document the tunnel passes on then names the IdP, which ChatGPT reaches directly on the internet, and each person signs in as themselves. Set `auth.audience` to Amoeba's ID at the IdP, and `auth.preset` (`entra`, `keycloak`, `okta`) so Amoeba finds roles where your IdP puts them; `[auth.claims]` adjusts the mapping, and `GET /auth/me` shows what Amoeba read from a token.

## Cold starts

An app that scaled to zero has to start before it can answer. Clients and tunnels give up after about two minutes (the OpenAI tunnel at 120 s, queue time included). So no request waits for a cold start longer than `AMOEBA_COLD_START_MAX_WAIT_SECS` (default 100). Past that:

- a plain HTTP request gets `503` with `Retry-After: 5` and `x-amoeba-rejection-reason: cold-start-pending`;
- a hub `call_tool` gets JSON-RPC error `-32001` with `data: {"retryable": true, "retryAfterSeconds": 5}`.

The app keeps starting in the background, and requests in the meantime wait on that same start, so the retry gets through. Most apps start in seconds and never hit this.

## Ports, keys and limits

| What | Where | Notes |
| --- | --- | --- |
| `8080/tcp` | `amoeba` container | Gateway, console and hub. Published on `127.0.0.1` only with the tunnel overlay; on all interfaces in the plain quick start. |
| `80/tcp`, `443/tcp` | host, built-in HTTPS only | Certificate challenge and HTTPS. |
| Outbound `443/tcp` (and `7844` TCP/UDP) | `cloudflared` | To Cloudflare's edge. No inbound port. |
| Outbound `443/tcp` | `tunnel-client` | To `api.openai.com` (`mtls.api.openai.com` with a client certificate). No inbound port. |
| `127.0.0.1:8080` inside the `tunnel-client` container | `tunnel-client` | Its health and admin UI listener (`HEALTH_LISTEN_ADDR`); private to that container. |
| `TUNNEL_TOKEN` | Cloudflare dashboard | Anyone with it can run your tunnel. Keep it out of git. |
| `CONTROL_PLANE_API_KEY` | OpenAI Platform | Runtime key with Tunnels Read and Use. |
| `CONTROL_PLANE_TUNNEL_ID` | OpenAI Platform, Tunnels page | `tunnel_...`. |
| `AMOEBA_DOMAIN`, `AMOEBA_ACME_EMAIL` | you | Built-in HTTPS only. |
| `AMOEBA_OAUTH_PUBLIC_URL` | you | The public HTTPS address, for OAuth and discovery. |
| `AMOEBA_COLD_START_MAX_WAIT_SECS` | you | Default 100. Keep it below your tunnel's deadline. |
| `AMOEBA_READINESS_TIMEOUT_MS` | you | How long a started app gets to open its port (default 30 000). |
| OpenAI tunnel request deadline | OpenAI | 120 s from queueing to the final response. |
| OpenAI tunnel message size | OpenAI | 10 MiB for the whole envelope, headers included, so a little less for MCP content. The hub reads at most 10 MiB from an app too. |
