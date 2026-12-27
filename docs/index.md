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
- [Project README](https://github.com/dickyj-grc/Amoeba#readme): what Amoeba does, running it locally, and the roadmap.
