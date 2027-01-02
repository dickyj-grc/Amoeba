---
title: Amoeba documentation
description: Amoeba is a gateway that exposes internal systems to AI agents without exposing their secrets, and deploys AI-built apps as containers.
---

# Amoeba documentation

- [`amoeba.yaml` manifest reference](manifest.md): how to describe an app so Amoeba can run it and show callers how to use it. Machine-readable as [`amoeba.schema.json`](amoeba.schema.json).
- [Adding a library app](library-apps.md): add a ready-made app to the App library, check it locally, and what reviewers look for.
- [amoeba-mcp](mcp-server.md): an MCP server that lets AI agents deploy and manage services on Amoeba.
- [Malicious AI skills and what stops them](malicious-agent-skills.md): the LeaderboardCoup campaign, what does and doesn't protect a team, a checklist, and how Amoeba's skill library handles it.
- [MCP compatibility](compatibility.md): which MCP spec revisions each endpoint speaks, conformance results, and supported AI clients.
- [Install and run](install.md): quick start, public HTTPS, VMs, 1-click images, releases, private mode, Docker Compose, backups, running from a checkout.
- [Why Amoeba](why-amoeba.md): highlights, how it compares, who it is for.
- [Skill library](skills.md): hosting skills safely for the whole company, and importing them from Git.
- [Database service](database.md): approved queries and per-role column masking for PostgreSQL.
- [Settings reference](settings.md): every `AMOEBA_*` environment variable, its default and what it changes.
- [Architecture](architecture.md): request flow, routing, workload types, capacity, operation rules.
- [Sign-in and users](auth.md): local JWT and JWKS, the built-in OAuth server, users and tokens.
- [App packages](app-packages.md): package layout, install, encrypted secrets, lifecycle.
- [Status and roadmap](status.md): what is shipped and what is next.
- [End-to-end tests](testing.md): the nightly test on DigitalOcean.
- [Project README](https://github.com/dickyj-grc/Amoeba#readme): what Amoeba gives you, in one page.

## Recipes

Complete first jobs, in 5 to 10 steps with the expected output. CI runs each one as written.

- [An agent reads PostgreSQL, with columns masked per role](https://github.com/dickyj-grc/Amoeba/tree/main/examples/recipes/postgres-masking): approved queries, masked columns, an audit record and the Activity page.
- [An agent deploys an app with amoeba-mcp](https://github.com/dickyj-grc/Amoeba/tree/main/examples/recipes/agent-deploy): a scoped Deploy token, `deploy_service` over stdio, per-role access and deployer limits.
- [A company skill library, with review and access per role](https://github.com/dickyj-grc/Amoeba/tree/main/examples/recipes/skill-library): a proposed skill, an admin's review, a grant to one role and the Activity page.
