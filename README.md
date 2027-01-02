<table border="0">
<tr>
<td width="90"><img src="images/amoeba%20square%20logo.png" alt="Amoeba logo" width="72" /></td>
<td>

# Amoeba
**One safe door between AI and your company's skills, APIs, data and apps. One binary, no Kubernetes, idle apps cost nothing.**

[![MCP conformance](https://github.com/dickyj-grc/Amoeba/actions/workflows/conformance.yml/badge.svg)](https://github.com/dickyj-grc/Amoeba/actions/workflows/conformance.yml)
[![OpenSSF Scorecard](https://api.scorecard.dev/projects/github.com/dickyj-grc/Amoeba/badge)](https://scorecard.dev/viewer/?uri=github.com/dickyj-grc/Amoeba)

Amoeba is a self-hosted gateway between AI and your company's systems. Agents and AI-built apps reach your tools, data and SaaS APIs through it, with your roles and your audit trail, and never hold the keys.

</td>
</tr>
</table>

## What Amoeba gives you

1. **Host skills safely for the whole company.** One skill library in Git: staff propose, admins review and publish, and each skill is granted per role. Approval pins a skill's content, so an edited skill is hidden from agents until it is approved again; imports from other repos are pinned to a commit. Agents load skills natively through `/mcp/hub`. [Skill library](docs/skills.md)
2. **Put SaaS and internal APIs behind one controlled door.** The gateway holds the integration credential, optionally one per role (an Odoo integration user per role, say), and people call through it with their own sign-in. Per-role and per-tool permissions narrow what each role may do, and every call shows on the Activity page and in the audit ledger, so you see which APIs and tools are actually used. [Architecture and operations](docs/architecture.md)
3. **Keep every API key and token in one place.** Secrets are declared by each app, stored once on the gateway and injected at start or per request; agents and AI-built code never see them, and a request fails closed when one is missing. [App packages and secrets](docs/app-packages.md)
4. **Scale to zero.** Internal tools and open-source apps sleep when idle and wake on the next request, each with a declared memory and CPU budget. One binary, no Kubernetes; install ready-made apps from the App library by name. [Install](docs/install.md)
5. **Let AI deploy what it builds.** With [amoeba-mcp](docs/mcp-server.md), Claude, ChatGPT or Gemini deploys the app it just wrote, reads the build log and fixes it; `amoeba-admin new-app` and the deploy-to-amoeba skill give it a starting point. Deployers manage only their own apps. [Why Amoeba](docs/why-amoeba.md#claude-deploys-the-app-it-just-wrote)
6. **Give agents your database, safely.** Approved queries and tables only, columns masked per role inside PostgreSQL, rows kept to the caller's organisation, and queries changed without a redeploy. [Database service](docs/database.md)
7. **Stop agent attacks at the gateway.** The flow guard refuses the call that would complete a leak (untrusted content, plus private data, plus a way out); changed tools and skills are blocked until re-approved; writes can ask the user first; every app runs sandboxed on its own network. [Security](SECURITY.md) and [malicious skills](docs/malicious-agent-skills.md)
8. **One sign-in for every AI client.** Amoeba is its own OAuth server: add one URL to ChatGPT or Claude and sign in. Apps receive a gateway-signed identity of the caller instead of headers anyone could forge. [Sign-in and users](docs/auth.md)
9. **See what happened.** A ledger of every request, the console's Activity page, Prometheus `/metrics` and a Grafana example. [Observability example](examples/observability/README.md)
10. **Easy to run anywhere.** One-command quick start, built-in HTTPS, private mode through a tunnel with no open ports, Homebrew, signed multi-arch images, and encrypted backups. [Install](docs/install.md)

## Quick start

One command, on any machine with Docker:

```bash
curl -fsSL https://raw.githubusercontent.com/dickyj-grc/Amoeba/main/docker-compose.quickstart.yml | docker compose -p amoeba -f - up -d
```

Open <http://localhost:8080> and sign in as `admin`. The first run creates that user with a random password and prints it once:

```bash
docker logs amoeba 2>&1 | grep password
```

<p align="center">
  <img src="images/amoeba-console-deploy.gif" alt="Deploying the hello-world app from the Amoeba console: pick it from the App library, it starts on demand, and answers at /v1/hello-world behind a login" width="800" />
  <br />
  <sub>Deploy from the App library, start on demand, call it behind a login. <a href="images/amoeba-console-deploy.mp4">Sharper MP4</a>.</sub>
</p>

From the console, deploy an app from the **App library**, a Docker image, a Git repo or a Dockerfile. Stop everything with `docker compose -p amoeba down` (add `-v` to delete its data too). To work on Amoeba itself, see [Run Locally](docs/install.md#run-locally).

## Documentation

| Page | What is in it |
|---|---|
| [Install and run](docs/install.md) | Public HTTPS, VMs and cloud-init, 1-click images, releases, private mode, Docker Compose with Caddy, health and backups, running from a checkout |
| [Why Amoeba](docs/why-amoeba.md) | Highlights, how it compares, who it is for |
| [Settings](docs/settings.md) | Every `AMOEBA_*` environment variable, its default and what it changes |
| [Architecture](docs/architecture.md) | Request flow, `services.json`, workload types, capacity, routing, operation rules |
| [Sign-in and users](docs/auth.md) | Local JWT and JWKS, OAuth for ChatGPT and Claude, users, tokens |
| [App packages](docs/app-packages.md) | Package layout, install, encrypted secrets, lifecycle |
| [`amoeba.yaml` reference](docs/manifest.md) | Every manifest field, with its [JSON Schema](docs/amoeba.schema.json) |
| [Skill library](docs/skills.md) | Hosting, reviewing and sharing skills |
| [Database service](docs/database.md) | Approved queries, masking, guardrails |
| [amoeba-mcp](docs/mcp-server.md) | Deploying and managing apps from an AI client |
| [MCP compatibility](docs/compatibility.md) | Spec revisions, conformance, supported clients |
| [Private mode](docs/private-mode.md) | Reaching Amoeba through a tunnel |
| [Library apps](docs/library-apps.md) | Adding an app to the App library |
| [Status and roadmap](docs/status.md) | What is shipped and what is next |
| [End-to-end tests](docs/testing.md) | The nightly test on DigitalOcean |

## Contributing

[CONTRIBUTING.md](CONTRIBUTING.md) covers the dev loop, the tests to run and the PR style; to run Amoeba from a checkout, see [Run Locally](docs/install.md#run-locally). Questions go to [Discussions](https://github.com/dickyj-grc/Amoeba/discussions), and security reports follow [SECURITY.md](SECURITY.md).

## License

[MIT](LICENSE)
