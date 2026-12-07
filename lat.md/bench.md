# Benchmarks

`benches/` measures Amoeba in front of the reference MCP server the way a published gateway comparison measured other gateways, on any Linux host or a fresh DigitalOcean droplet, and writes a report to publish.

`benches/README.md` is the user guide. The run produces `results.md` (to publish as is), `results.json` and the raw output, under `benches/results/<name>/`.

## What one run does

`benches/run.sh` runs the phases in order on one host, marking each phase's start and end while a sampler records `docker stats` about once a second.

1. Direct baseline: the everything server's `echo`, with no gateway.
2. Ready in: the README's quick-start one-liner (from the checkout's compose file, like the smoke test), install the app as a package, first `echo` through the gateway.
3. Idle with the app awake, then latency and throughput on `/v1/everything/mcp`, `/mcp` and `/mcp/hub`.
4. Idle with the app asleep, then cold starts: the app sleeps (10 s idle), one new session calls `echo`, repeated.
5. Density: more copies of the app, all asleep, then all awake.

It uses the quick start's container and volume names, so it refuses to run next to an install, and removes what it made.

### The same client everywhere

[[benches/bench.py#warm]] times 300 sequential `echo` calls in one session and counts calls by 8 sessions over 15 s; [[benches/bench.py#cold]] times one new session's first call.

The hub path wraps each call in the hub's `call_tool`. The client is the Python MCP SDK, pinned (`mcp==2.3.0`) because 2.x renamed its client API.

### The app under test

The server is `@modelcontextprotocol/server-everything`, built into a local image (`benches/everything/Dockerfile`) before timing, so the direct and gateway runs use the same image and no start downloads anything.

It is installed from `benches/everything/amoeba.yaml` as a package in the default sandbox. Amoeba does not pull an image it already has.

The image runs the server under `tini`. Node as process 1 ignores SIGTERM, so each stop waited out Docker's 10 s timeout, and [[src/lifecycle/reaper.rs#spawn_reaper_thread]] stops idle apps one at a time: 21 apps took over 200 s to fall asleep and the density wait timed out. The wait now also grows with the number of apps.

### Rate limits off

The run starts the gateway with `AMOEBA_RATE_LIMIT_PER_MINUTE=0`; the default 600 calls a minute per caller would cap every throughput run.

The hub checks its own per-caller limit with the gateway default, not the app's `rate_limit_per_minute`, so an app setting is not enough. `docker-compose.quickstart.yml` passes the variable through, empty (the default) unless set.

## Report

[[benches/report.py#build]] joins the phase marks with the memory samples and the client's output; [[benches/report.py#markdown]] writes `results.md`.

Memory counts the `amoeba` container and the app containers by name, so other containers on the host do not count. Idle is the median over a quiet phase; peak is the highest sample during a path's run. Each path is also reported as a ratio of the direct baseline, which holds across machines.

### Effects the report explains

`/mcp` can beat the direct baseline, and the app's memory grows during the hub run; both come from how the paths talk to the server, and the report says so.

The server answers each call as an SSE stream, which the client parses more slowly than `/mcp`'s plain JSON over one kept upstream session. The hub opens a new session on the app for every `call_tool`, and the server keeps each one.

## On DigitalOcean

[[benches/do-bench.py#main]] creates an Ubuntu 24.04 droplet (2 vCPU / 4 GB by default), installs Docker by cloud-init, runs `run.sh` at a pushed commit and copies the results back. The droplet is destroyed at the end, also on failure.

The run is detached on the droplet (`nohup setsid`) and polled over SSH, so a dropped connection does not end it. Droplets are tagged `amoeba-bench` ([[scripts/e2e/do_client.py#DigitalOceanClient#create_droplet]] takes the tags), so the nightly e2e's sweep of `amoeba-e2e` droplets never deletes a running benchmark.

### On demand in GitHub Actions

`.github/workflows/bench.yml` runs only by hand (`workflow_dispatch`) with the nightly e2e's `DIGITALOCEAN_TOKEN` and SSH key secrets.

Inputs pick the Amoeba image tag, droplet size, region, density and cold-start count. It uploads `bench-results` (kept 90 days), puts `results.md` in the run summary, and sweeps leftover `amoeba-bench` droplets.

## Saved results

Runs worth keeping are committed under `benches/results/<name>/`, next to the code they measured.

`2026-12-06-0902-do-s-2vcpu-4gb-cac4299` is the first full DigitalOcean run. Its `page/` folder holds the comparison page made from it, placed beside Geekflare's published numbers: `index.html` runs only as a claude.ai page (it draws with that page's runtime), and the CSV files are its data. It stays unpublished until other gateways are measured on the same droplet.
