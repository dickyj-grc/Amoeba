This directory defines the high-level concepts, business logic, and architecture of this project using markdown. It is managed by [lat.md](https://www.npmjs.com/package/lat.md) — a tool that anchors source code to these definitions. Install the `lat` command with `npm i -g lat.md` and run `lat --help`.

- [[gateway]] — How the proxy names operations, forwards caller identity, and injects upstream credentials.
- [[secrets]] — How app secrets are declared, stored, validated, and sent from the web console.
- [[deploy]] — Console deploy flow and building images from a Git repo or Dockerfile on the Amoeba host.
- [[install-by-name]] — Install any MCP server from an MCP Registry, npm or PyPI name as a pinned, sandboxed, scale-to-zero app.
- [[release]] — Release pipeline: multi-arch signed images, static binaries on the GitHub release, and the install scripts.
- [[e2e]] — How the nightly DigitalOcean e2e picks the commit and orchestrator image it tests.
- [[bench]] — Benchmarks: latency, throughput, memory, cold starts and density against the reference MCP server, locally or on a DigitalOcean droplet, with a report to publish.
- [[dev]] — Running Amoeba locally with `scripts/dev.sh`: native mode on macOS with Apple containers, or Docker Compose.
- [[oauth]] — Amoeba as its own OAuth server: one-URL sign-in for ChatGPT and Claude, per-service tokens, connected apps.
- [[users]] — Managing users and roles from the console: listing, what each can reach, and the rules that prevent lockout.
- [[security]] — Shared safeguards, such as the URL guard for fetching URLs others chose.
- [[security-classes]] — Attack classes on MCP gateways (SSRF, tool poisoning, OverReach and more): the incident, Amoeba's defence, what is left open, one test each.
- [[database]] — The database service: approved tables and queries over PostgreSQL with per-role column masking, guardrails and MCP tools.
- [[ops]] — Running a gateway for real: encrypted backup and restore of its state, and `amoeba-admin doctor`.
- [[ledger]] — an optional append-only SQLite record of hub tool calls (SQLite only), grouped into works, with gaps, coverage, file protection and schema versioning.
- [[activity]] — The console's Activity page and its admin read API over the ledger: requests, tool outcomes, wakes, lifecycle and recording gaps, per organisation.
- [[conformance]] — The official MCP conformance suite in CI against `/mcp` and `/mcp/hub`: baseline, auth proxy, published results.
- [[access-catalog]] — Planned: a generic who × resource × action editor fed by per-service catalogs (static, endpoint, query, OpenAPI, MCP), external services and per-role credentials.
