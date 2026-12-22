# Benchmarks

How fast Amoeba is in front of an MCP server, how much memory it takes, and what scale to zero saves, measured the same way a published gateway comparison measured other gateways, so the numbers can sit beside theirs.

One command runs it on your own Linux machine; a GitHub Action runs it on a fresh DigitalOcean droplet. Either way you get `results.md`, ready to publish, and `results.json` with the raw output behind them.

## What it measures

The backend is the reference MCP server, `@modelcontextprotocol/server-everything`, over Streamable HTTP. Its `echo` tool is called directly, then through Amoeba installed with the README's quick start.

| Measurement | How |
| --- | --- |
| Ready in | From the quick-start one-liner on an empty host to the first working `echo` through the gateway, including the app install |
| Median call | Median of 300 `echo` calls in one session |
| Calls/s | 8 sessions calling `echo` for 15 seconds |
| Idle memory | `docker stats` with no traffic, app awake and app asleep, after 30 s to settle |
| Peak memory | Highest valid sample during each path's run |
| Cold start | App asleep to the first `echo` result, p50 and p95 over 10 runs |
| Density | Memory with 21 copies of the app asleep, then all 21 awake (checked before and after) |

Memory is in MiB (1024² bytes). A sampling round is one `docker stats` call plus a 0.5 s pause; on the saved 2 vCPU droplet run a round started about every 2 s, and each report gives its own measured interval. A round counts only if it lay inside its phase, finished without error and saw exactly the containers that phase should run; one that crossed the phase's start or end is excluded. `results.md` ends with a sample quality table that counts the accepted, excluded and rejected rounds of each phase, and why. If a phase keeps no round at all, its figure is `n/a`.

A run is valid only if its raw files and phase marks are complete and well formed, every figure is a finite number in range (latency and throughput above 0, p95 at least the median, all 300 latency calls and exactly `BENCH_COLD_RUNS` cold starts), every memory phase declared the containers it is meant to run and kept a round, no round inside a phase was rejected, and the installed apps, by name, were all awake through the density phase. Ratios to direct need a valid direct baseline. Otherwise `results.md` opens with `INVALID` and the reasons, `results.json` has `"valid": false` and `errors`, `report.py` exits 2 and `run.sh` fails. `raw/run.json` and `results.json` carry `schema_version` 2; a run without it (the saved run below) is read as an older run, whose figures are not directly comparable with a current run's. `raw/run.json` also records the harness commit and whether `benches/` had changes (`null` when unknown), and `raw/images.json` each image's ID and registry digest (none for a locally built image).

Each of Amoeba's three MCP paths is measured: `/v1/everything/mcp` (the per-app proxy), `/mcp` (one endpoint for every app) and `/mcp/hub` (calls through `call_tool`).

## Run it on your machine

Needs Linux with Docker (and compose), `curl`, `jq` and `python3` with `venv`. Stop any quick-start install first; the script uses the same container and volume names. It refuses to start if any container, network or volume it would create already exists, stopped or not, Everything it creates carries a label unique to the run, and at the end it removes only what shows that label (containers and networks by ID, the volume by name), also after a failed start; the apps it uninstalls through its own gateway's API. A resource someone else made under one of its names is left alone, and anything cleanup could not remove is listed and fails the run.

```bash
git clone https://github.com/dickyj-grc/Amoeba.git && cd Amoeba
benches/run.sh
```

It takes about 30 minutes and cleans up after itself. Results land in `benches/results/<date>-<host>-<commit>/`.

| Setting | Default | |
| --- | --- | --- |
| `AMOEBA_VERSION` | `0.2` | Gateway image tag to install |
| `BENCH_COLD_RUNS` | `10` | Cold starts to time |
| `BENCH_DENSITY` | `20` | Extra apps for the density test; `0` skips it |
| `BENCH_SETTLE` | `30` | Seconds to wait before each idle measurement |
| `BENCH_STATS_TIMEOUT` | `15` | Seconds one `docker stats` round may take (whole, at least 1) |
| `BENCH_SAMPLE_PAUSE` | `0.5` | Seconds between sampling rounds |
| `BENCH_OUT` | `benches/results/...` | Where results go; must be new or empty, earlier results are refused, never overwritten |
| `BENCH_KEEP` | `0` | `1` leaves Amoeba and its apps running; only `bench-direct` is removed |

Use a machine that is otherwise idle. A laptop's numbers will differ from a 2 vCPU droplet's; the report divides each result by the direct baseline, and those ratios compare across machines.

## Run it on DigitalOcean

The same run on a fresh Ubuntu 24.04 droplet, 2 vCPU / 4 GB by default (the size the published comparison used), destroyed afterwards. A run costs a few cents.

**From GitHub:** Actions → *Benchmark on DigitalOcean* → *Run workflow*. It uses the repository's `DIGITALOCEAN_TOKEN`, `DO_SSH_PRIVATE_KEY` and `DO_SSH_PUBLIC_KEY` secrets (the nightly e2e's), benchmarks the commit of the branch you pick, and uploads `bench-results` as an artifact; `results.md` also appears in the run summary.

**From your machine**, with your own DigitalOcean account:

```bash
pip install requests paramiko
export DIGITALOCEAN_TOKEN=...              # a DO API token
export DO_SSH_PRIVATE_KEY=~/.ssh/id_ed25519
export DO_SSH_PUBLIC_KEY="$(cat ~/.ssh/id_ed25519.pub)"
python benches/do-bench.py                  # --size, --region, --version, --keep
```

The commit must be pushed: the droplet clones it from GitHub.

## Tests

The sampler, the report and `run.sh` itself have regression tests that need only Python 3, bash and `jq` (fake `docker`, `curl` and client stand in, so no container runs and nothing goes over the network):

```bash
python3 -m unittest discover -s benches/tests
```

They include a replay of the saved DigitalOcean run, read from a temporary copy; the test fails if that run is missing. Numeric settings are checked before anything starts: counts and seconds are whole numbers (`BENCH_SAMPLE_PAUSE` may be a decimal).

## Publishing results

`results.md` is written to be published as is: the table, the comparison with the direct baseline, scale to zero and cold starts, and the method. Commit the run's folder under `benches/results/` to keep it with the code it measured.

## Fair comparison

- The direct baseline runs first on the same host. Geekflare's 2 vCPU / 4 GB droplet measured 5.7 ms and 373 calls/s; the closer yours is, the more directly your numbers sit beside theirs.
- Rate limits are off (`AMOEBA_RATE_LIMIT_PER_MINUTE=0` on the quick start's compose side); Amoeba's default of 600 calls a minute per caller would cap the throughput runs.
- The server image is built before timing starts, so "ready in" excludes its download but includes the gateway's.
- Memory counts the gateway container; the app's memory is reported next to it.
