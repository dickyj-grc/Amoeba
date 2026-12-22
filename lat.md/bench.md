# Benchmarks

`benches/` measures Amoeba in front of the reference MCP server the way a published gateway comparison measured other gateways, on any Linux host or a fresh DigitalOcean droplet, and writes a report to publish.

`benches/README.md` is the user guide. The run produces `results.md` (to publish as is), `results.json` and the raw output, under `benches/results/<name>/`.

## What one run does

`benches/run.sh` runs the phases in order on one host, marking each phase's start, end and expected containers while a sampler records `docker stats` rounds.

1. Direct baseline: the everything server's `echo`, with no gateway.
2. Ready in: the README's quick-start one-liner (from the checkout's compose file, like the smoke test), install the app as a package, first `echo` through the gateway.
3. Idle with the app awake, then latency and throughput on `/v1/everything/mcp`, `/mcp` and `/mcp/hub`.
4. Idle with the app asleep, then cold starts: the app sleeps (10 s idle), one new session calls `echo`, repeated.
5. Density: 20 more copies of the app, all 21 asleep, then all 21 awake.

Each idle measurement follows a marked, unmeasured settle phase (`BENCH_SETTLE`, 30 s): in the saved run the gateway plus app fell 21 % during the first idle phase. In density the first app is woken with the copies, every app is checked awake before the phase, and the count still awake after it goes to `raw/density.json`.

### The sampler

`benches/sampler.sh` runs one `docker stats` round at a time and records it in two steps: its rows to `mem.tsv`, then a line with start, end, exit status and row count to `rounds.tsv`.

The run stops it through a stop file, so the round in flight finishes and is recorded, and `stop_sampler` returns only after the process exits; the report and the cleanup run after it, so no row is written late. Each `docker stats` call has a timeout, with KILL after TERM, and a sampler that still will not stop is killed with every process it started. The sampler it replaced was stopped with `kill` while `docker stats` could still run, so rows could reach `mem.tsv` after the report had begun; the saved run looks like that happened (see [[bench#Report#Older runs]]).

### What the run owns

`run.sh` checks its settings before touching Docker, then refuses to start if any container, network or volume name it would create already exists, stopped or not.

It uses the quick start's container and volume names, so this also keeps it away from a quick-start install. `amoeba-net` must be free too, since compose may recreate one whose settings differ from its file; `amoeba-egress`, which the gateway makes only for an app that needs it, may exist.

Ownership takes evidence, never a free name or a creation time. What `run.sh` creates carries the label `amoeba.bench.run=<run ID>`, unique to the run: `bench-direct` through `docker run`, whose printed ID is kept too, and the gateway's container, `amoeba-net` and volume through a labels file added to the README's compose command. A resource is removed only if Docker shows that label on it right before: containers and networks by ID, the volume by name, the only identity a volume has.

The apps' containers and networks are the gateway's. Cleanup uninstalls the apps through its admin API, and only while the gateway is the run's labeled, running container; the run talks to the gateway only after its container and volume are shown to be the run's. Anything else, such as a same-named resource someone made after the preflight, or `amoeba-egress`, which the gateway never removes, is left alone. What cleanup could not remove is listed and fails the run. With `BENCH_KEEP=1` only `bench-direct` is removed. `BENCH_OUT` must be new or empty: earlier results are refused before anything is written, so an old report is never left beside new raw files.

### What the run records

`run.json` records the harness: the full commit and whether tracked files under `benches/` differ from it, both `null` when git cannot say. The raw format's version is `schema_version`; it is the harness version the report checks.

`images.json` records, for the gateway (the image its container runs) and the everything server, the local image ID and the registry digests. An image built locally has no registry digest, and the report says so rather than make one up.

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

### Valid rounds

[[benches/report.py#select]] accepts a round for a phase only if it lay inside the phase, `docker stats` succeeded, and it saw exactly the containers the phase's start mark names, each once.

A round that crossed the phase's start or end is excluded; one inside it that fails a check is rejected. Both are counted with their reasons in `results.json` (`sample_quality`) and in the sample quality table of `results.md`; rows without a `rounds.tsv` line are left out and counted. A round that lists a container twice is rejected, since every row is summed, and a malformed memory value is unreadable, never an error. In a current run any rejected round makes the run invalid, as does a phase with no accepted round (its figure is `n/a`); an older run only gets a warning. There is no percentage threshold. Each phase must also declare the containers it is meant to run ([[benches/report.py#phase_contract]]), so a phase that saw only the gateway cannot stand in for gateway plus app. The report also gives the measured sampling interval (about 2 s on a 2 vCPU droplet) and each idle phase's drift from its first to its last round.

Memory is MiB (1024² bytes), named so in both files (`*_mib` keys, `memory_unit`). The density row names apps installed and apps seen awake in the valid rounds, not a count derived from settings.

### Valid runs

`raw/run.json` carries `schema_version` 2, and [[benches/report.py#build]] holds such a run to its configuration: required files, every phase it should have run, marks that open and close once.

Each raw JSON file must parse, be an object, and have every field its table in `report.py` names, of that type: `null`, `{}` and a missing field all fail. `density.json` and `cold.jsonl` are needed when density and cold starts ran.

Measurements must be finite and in range. [[benches/report.py#check_warm]] wants latency and throughput above 0, p95 at least the median, and as many completed latency calls as `run.json`'s `latency_calls` (bench.py's `LATENCY_CALLS`, 300). [[benches/report.py#check_cold]] wants exactly `cold_runs` valid cold starts. [[benches/report.py#check_density]] compares names, not counts: the installed apps must be the ones asked for, all still awake after density-awake, and the phase must list exactly them. A ratio to direct needs a valid direct baseline.

Any failure sets `valid: false` with the reasons in `errors`; `results.md` then starts with `INVALID` and them. Both files are still written, `report.py` exits 2 and `run.sh` fails; raw data the checks did not foresee gives the same, not a traceback. The raw files are only read. `results.json` also carries `schema_version`, `valid`, `errors` and `warnings`.

### Older runs

Only a `run.json` without `schema_version` and no `rounds.tsv` is read as an older run, never a current run missing something; what it cannot check, or what is off, becomes a warning, not an error.

Its rounds have no end, so phase boundaries cannot be checked, and expected containers come from [[benches/report.py#legacy_expected]], which records what that run.sh left running.

Its latency, throughput, ready and cold-start figures are checked like a current run's. What it never recorded (completed latency calls, image IDs, apps awake after the phase) is a warning or a note, and `results.md` says it predates the settling wait and is not directly comparable with current runs. Settling applies to new runs only; its phase times are read as they are.

Replayed this way, the saved run's density-awake phase has nine complete rounds and a tenth without `ev01`, at 819.5 MiB for 20 awake apps of 21 installed: the first app had stayed asleep. Its `results.md` says 819.5 MB for 21 awake apps, the median of nine rounds, while the old report reading the archived rows gives 815.0 from all ten. The likely cause, inferred and not proven, is that the tenth round reached `mem.tsv` after the report ran; why it lacks `ev01` is not known either. The saved files are kept unchanged.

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

`2026-12-06-0902-do-s-2vcpu-4gb-cac4299` is the first full DigitalOcean run, made before the sampler and report fixes above; see [[bench#Report#Older runs]] for how its density figure should be read. Its `page/` folder holds the comparison page made from it, placed beside Geekflare's published numbers: `index.html` runs only as a claude.ai page (it draws with that page's runtime), and the CSV files are its data. It stays unpublished until other gateways are measured on the same droplet.
