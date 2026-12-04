# Conformance

CI runs the official MCP conformance suite against the gateway's own MCP servers, [[gateway#Installed-service MCP]] and [[gateway#Zero-idle tool hub]], on every pull request and push to `main`.

The workflow is `.github/workflows/conformance.yml`; how to run it locally is in `conformance/README.md`. Results and supported clients are published in `docs/compatibility.md`.

## Gateway without Docker

The run starts the native `amoeba` binary with an empty catalog and one local user, then signs in through `POST /auth/login` for a real token.

`scripts/conformance/start-gateway.sh` writes the config, catalog and user, starts the gateway, waits for `/healthz` and saves the token. With no machines in the catalog nothing needs Docker ([[gateway#Health checks#Docker only when used]]). No app is installed, so `/mcp` lists only its built-in tool.

## Auth proxy

The suite cannot send auth headers, so `scripts/conformance/auth-proxy.mjs` sits in front of the gateway and adds `Authorization: Bearer <token>` to every request.

It passes `Host` and `Origin` through unchanged, so the suite's DNS-rebinding scenario reaches [[gateway#MCP Origin check]] as sent.

## Revisions and baseline

2025-11-25 is blocking, with a checked baseline of expected failures. 2026-07-28 runs with `continue-on-error`, so the gap stays visible without failing pull requests.

`scripts/conformance/suite.sh` runs `--requirements <revision>` against both endpoints with a pinned suite version. `conformance/baseline-2025-11-25.yml` lists failures per check, each with its reason: capabilities the endpoints do not offer, the suite's fixture tools, and mid-call messages that need an SSE stream. The suite fails the run on a new failure and on a baseline entry that starts passing. `scripts/conformance/summarize.mjs` reads each scenario's `checks.json` and writes the pass/fail table to the job summary; the results directory is uploaded as an artifact.
