---
title: Adding a library app
description: How to add a ready-made app to Amoeba's App library, check it locally, and what reviewers look for.
---

# Adding a library app

The App library is the list of ready-made apps in the console. A user picks one and it runs, with its port, start command and API already set up. Each app is a published image plus a short `amoeba.yaml`. Adding one is a good first pull request.

## What you add

```
library/<id>/amoeba.yaml     the manifest (required)
library/<id>/compose.yaml    only for app.type: compose
library/<id>/<seed folder>/  only for files a `files` entry seeds
```

And one entry in [`library/index.json`](../library/index.json). `build.rs` bundles the folder into the gateway, so there is no Rust to write.

## Worked example: IT Tools

[`library/it-tools/amoeba.yaml`](../library/it-tools/amoeba.yaml):

```yaml
api_version: v1
name: it-tools
description: "IT Tools static web app."
author: Amoeba app library
app:
  type: image
  image: corentinth/it-tools:latest
placement:
  port: 80                # the port the app listens on in the container
  cooldown_seconds: 300   # stop after 5 idle minutes
permissions:
  read: [admin, mcp:it-tools]
  add: [admin, mcp:it-tools]
  delete: [admin, mcp:it-tools]
# nginx in this image writes temp files under /var/cache/nginx, which the
# read-only root refuses. This config moves them to /tmp.
files:
  - mount: /etc/nginx/conf.d
    description: nginx site config with temp paths in /tmp
    seed: nginx-conf
interface:
  type: http
  path: /
  summary: "Browser tools for encoding, hashing, tokens and other small developer jobs."
  docs: https://github.com/CorentinTh/it-tools
  try:
    method: GET
    path: /
```

`nginx-conf/default.conf` sits next to it. The index entry:

```json
{
  "id": "it-tools",
  "title": "IT Tools",
  "summary": "Browser tools for encoding, hashing, tokens and other small developer jobs.",
  "tags": ["tools", "http"],
  "images": ["corentinth/it-tools"],
  "repos": ["github.com/CorentinTh/it-tools"],
  "package": "library/it-tools"
}
```

- `id` is the folder name. Use lowercase letters, digits and `-`.
- `images` lists the image names without tags. The manifest's image must start with one of them.
- `repos` lets a pasted GitHub URL find the app.

Every field is in the [manifest reference](manifest.md).

## The sandbox, and relaxing it the least

Every app runs confined by default:

- read-only root filesystem; only `/tmp`, `/run` and `/var/tmp` are writable (64 MB each);
- no outbound network: it talks only to the gateway;
- an image that runs as root runs as user 65534 instead;
- no Linux capabilities, at most 256 processes, 1 GiB of memory.

Many images work as they are. If yours does not, relax only what it needs, in this order:

1. **Point writes at `/tmp`** with an env default or a config file in `files`, like IT Tools above.
2. **Keep data in `data`** folders when the app must keep it, such as downloaded models (`mount: /root/.ollama`, `backup: false`).
3. **`sandbox.egress: true`** only if the app must reach the internet or another host: it fetches pages, calls a SaaS API or downloads models.
4. **`sandbox.read_only_root: false` or `sandbox.run_as_root: true`** only when nothing above works.

Put a YAML comment above the `sandbox` block that says why. The checker warns when one is missing. See [`library/mcp-fetch/amoeba.yaml`](../library/mcp-fetch/amoeba.yaml) for a good example.

## Flow labels

The flow guard stops a prompt-injection chain: untrusted input, then private data, then a way out. Say what your app does with a `flow` block:

```yaml
flow:
  untrusted_input: true   # it reads web pages or other outside content
  sends_out: true         # it can post or fetch anywhere
```

Use `private_data: true` for databases, file servers and dashboards. An app with `egress` and no `flow` block gets labels derived for it; the checker asks you to set them on purpose (`flow: {}` if it does neither). See the [`flow` reference](manifest.md#flow).

## `interface.try`

`interface.try` is a sample request: a method, a path and an optional JSON body. The console's Test button sends it, and CI sends it to check the app starts. Pick a cheap request that needs no real data, such as `GET /` or an MCP `initialize`.

## Image tags

A pinned tag (`:1.4.2`) or a digest is preferred over `:latest`, so a new upstream release cannot break the app unseen. Most apps in the library still use `:latest` today, so the checker shows it as a warning, not an error. For a new app, pin a version if the project publishes one.

## Check it locally

```bash
cargo run --bin amoeba-admin -- check-app library/<id>   # the manifest checker
cargo run --bin amoeba-admin -- check-app --all          # the whole library
scripts/check-library-app.sh <id>                        # run it in the sandbox
cargo test library                                       # the library tests
```

The checker fails on what an install would refuse: a manifest that does not parse or validate, a field missing from [`amoeba.schema.json`](amoeba.schema.json), no index entry, a wrong id, a missing seed folder or compose file. It warns about an unpinned image, `egress` without `flow`, a relaxed sandbox without a comment, and no `interface.try`.

`scripts/check-library-app.sh` needs Docker. It builds the gateway from your checkout, starts it like the quick start (container `amoeba-libcheck`, port 18080), installs the app from the library with dummy secrets, sends its `try` request, and removes everything it made. CI runs the same script on every pull request that changes `library/`. Images over 2 GB (compressed) are skipped there, with a notice.

## What reviewers look for

- The checker shows no errors, and the CI run passes.
- The image is the project's official one, and the app is useful behind a gateway.
- The sandbox is relaxed only as far as needed, with a comment saying why.
- `flow` labels match what the app does.
- Secrets are declared in `schema.secrets`, never written into the manifest.
- `summary` and `description` are short, plain sentences.

Questions? Ask in [Discussions](https://github.com/dickyj-grc/Amoeba/discussions), or open a "New library app" issue first.
