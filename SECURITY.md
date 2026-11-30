# Security Policy

Amoeba sits between AI agents and a company's internal systems, so we treat security reports as the most important issues we get.

## Supported versions

Amoeba is pre-1.0. Security fixes go into the latest release only. Please upgrade to it before you report a problem.

| Version | Supported |
| ------- | --------- |
| 0.1.x (latest release) | :white_check_mark: |
| Anything older | :x: |

Once 1.0 ships, the latest minor release and the one before it will both get fixes.

## Reporting a vulnerability

**Don't open a public issue.** Report it privately through GitHub instead:

1. Go to the repository's **Security** tab, then **Report a vulnerability**:
   <https://github.com/dickyj-grc/Amoeba/security/advisories/new>
2. Include the Amoeba version (or commit), how you run it (Docker, compose or native; `local_jwt` or `jwks` mode), steps to reproduce, and the impact you expect.

What to expect from us:

- **Acknowledgement within 3 business days.**
- **An initial assessment within 7 days:** whether we can reproduce it, how severe we think it is, and the plan.
- **A fix or a mitigation** for critical and high-severity issues as soon as we can, usually within 30 days. We'll keep you updated at least every two weeks until then.
- **Coordinated disclosure:** we publish a GitHub Security Advisory (with a CVE when it applies) once a fixed release is out, and credit you unless you'd rather stay anonymous.

If we decide something is not a vulnerability, we'll tell you why. You're welcome to disagree and send more detail.

## Scope

In scope:

- The gateway (`amoeba`): authentication, the role and per-tool permission checks, OAuth endpoints, token issuing and revocation, credential injection, the signed identity header, rate limits, and the SSRF URL guard.
- App isolation: the sandbox, per-app networks, gateway-only access.
- The admin API and web console, source builds and app installs.
- `amoeba-mcp`, `amoeba-admin`, and the database service (`amoeba-db`).
- The official container images and compose files in this repository.

Out of scope:

- Vulnerabilities in apps you deploy behind Amoeba, unless Amoeba makes them exploitable.
- Attacks that need an admin token or shell access on the host. An admin can deploy anything by design.
- Denial of service from sheer request volume beyond the documented rate limits.
- Findings from automated scanners that come with no proof of impact.

## How Amoeba is hardened

This is a summary. `lat.md/` has the design notes and the tests that cover each point.

- **Fails closed.** A missing signing secret, a missing upstream credential, or a service without permissions means refusal, never a default.
- **Short-lived, scoped tokens.** Console tokens last an hour by default and can be revoked by `jti`; the list survives restarts. OAuth access tokens work on one service only, use PKCE `S256`, and come with rotating refresh tokens. Reusing a refresh token revokes the whole connection.
- **Backend credentials stay at the gateway.** They're injected per request and never reach callers or AI-built code.
- **Apps can't impersonate callers.** Each app has its own network, and the gateway signs the caller's identity (`x-amoeba-identity`, EdDSA) for apps to verify.
- **AI-built apps are sandboxed** by default: read-only root, no capabilities, non-root, no outbound network, and process and memory limits.
- **Pinned MCP tools.** A tool that changes after an admin approved it is blocked.
- **One SSRF guard** (`src/net/url_guard.rs`) for every URL someone else chooses, such as OAuth client metadata and Git build sources. It allows only HTTPS to public addresses, pins the connection to the address it checked, and follows no redirects.
- **Rate limits** on failed sign-ins (per account and per address) and on requests per caller per service.

## Deployment checklist

- Put Amoeba behind TLS. Set `oauth.public_url` to the HTTPS address users reach.
- Supply `auth.jwt_secret` as `env:VAR_NAME`, at least 32 random bytes, so it never sits in a file.
- Change the first-run `admin` password right away.
- Keep `/etc/amoeba` (users, revocation list, grants, secrets) readable only by the Amoeba user.
- Leave `oauth.allow_any_client` and `oauth.dynamic_client_registration` off unless you need them.
- List an internal Git server in `AMOEBA_PRIVATE_HOSTS_ALLOWED` only if builds must reach it.
