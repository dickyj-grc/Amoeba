---
lat:
  require-code-mention: true
---
# Benchmark tests

Regression tests for the benchmark's sampler, report and `run.sh`, in `benches/tests/`, run with `python3 -m unittest discover -s benches/tests`; no Docker or network needed.

They guard the fixes in [[bench#What one run does#The sampler]], [[bench#What one run does#What the run owns]], [[bench#What one run does#What the run records]], [[bench#Report#Valid rounds]] and [[bench#Report#Valid runs]]. Report tests write a synthetic `raw/`; sampler tests put a fake `docker` on `PATH`; `run.sh` tests use `benches/tests/fakes.py`. `jq` must be installed.

## Report

Tests of [[benches/report.py#build]] and [[benches/report.py#markdown]] on synthetic raw folders, plus a replay of the saved DigitalOcean run.

### Complete and incomplete rounds

A density-awake round missing one app is rejected, reported as `missing ev01`, and the median comes from the complete rounds only.

### Missing container

An idle-awake round without the app's container is rejected, so the gateway-plus-app figure is not understated by a round that saw only the gateway.

### Rounds across a phase boundary

A round that started before its phase, or was stamped inside it but ended after it, is excluded, counted apart from rejected rounds with its reason, in `results.json` and the `results.md` table.

### Late and uncommitted rows

`mem.tsv` rows with no `rounds.tsv` line are left out of every figure, counted in `sample_quality`, and mentioned in `results.md`.

### MiB conversion

`docker stats` units (B, KiB, MiB, GiB, kB, MB) convert to MiB, an unreadable value is `None` rather than zero, and `results.md` labels memory MiB.

### Installed and awake app counts

The density rows take installed apps from `density.json` (or the settings for older runs) and awake apps from the containers seen in accepted rounds, so a run that left the first app asleep reports 20 awake of 21.

### Zero valid samples

A phase whose rounds are all rejected reports `n/a`, is listed in `phases_without_accepted_rounds`, and `report.py` still writes both files but exits 2.

### Duplicate containers

A round that lists a tracked container twice, even with a matching row count, is rejected as `duplicate <name>`, so its memory is not counted twice.

### Row count mismatch

A round whose rows in `mem.tsv` differ from the count its `rounds.tsv` line declares is rejected.

### Malformed memory values

Values such as `1..2MiB`, `nan`, `inf`, an overflow, a negative number or an unknown unit read as unreadable (`None`) and reject the round, without an exception.

### Malformed raw lines

Unreadable lines in `mem.tsv`, `rounds.tsv` or `phases.tsv` are counted and make a current run invalid.

### Missing metadata

A current run without `phases.tsv`, `rounds.tsv`, `mem.tsv`, `density.json`, `run.json` or its `schema_version` is invalid, never read as an older run, and still gets both report files and exit 2.

### Phase marks

A phase with no end mark, started twice, an end mark without a start, or a required phase missing each make the run invalid with that reason.

### Density verification

An app not still awake after density-awake, by name in `density.json`, or fewer apps seen awake in its rounds than installed, make the run invalid.

### Zero density

With `density_apps` 0, a run without density phases or `density.json` is valid and has no density figures.

### Measurement values

`null`, `{}`, `[]`, unparsable JSON, a missing field, a string, a boolean, NaN, infinity, zero or negative figures, p95 below the median, and a gateway up after ready each make the run invalid, naming the file and field.

### Latency call count

A warm run whose completed `latency_calls` differ from `run.json`'s configured 300, or that does not record them, makes the run invalid, as does a `run.json` without `latency_calls`.

### Cold-start count

With `cold_runs` 10, zero, one or eleven valid cold starts, a line that is not JSON, a non-positive time or a missing `cold.jsonl` make the run invalid; exactly ten valid ones pass.

### Density app identities

Installed apps other than the ones asked for (`ev99` for `ev01`), a missing or non-list `installed` or `awake_verified`, duplicated names, or a density-awake phase listing other apps make the run invalid, naming the apps.

### Malformed run.json

A `run.json` that does not parse, is `null` or a list, or has a field of the wrong type gives `valid: false`, `INVALID` first in `results.md` and exit 2, never a traceback.

### Ratios need a valid baseline

When `direct.json` is empty or holds zeros, no path gets a latency or throughput ratio, and the run is invalid.

### Image provenance

`results.md` shows each image's ID and registry digests from `images.json`, says when an image has none and when the harness commit is unknown; a missing, incomplete or mismatched `images.json` is invalid.

### Rejected rounds inside a phase

In a current run, one in-phase round of idle-awake missing `everything`, or of density-awake missing `ev01`, makes the run invalid beside an accepted round; a round across the phase end is only excluded.

### Phase contract

An idle-awake phase that declares and measures only `amoeba` is invalid, naming what it should have listed, so 2 MiB cannot pass for the 32 MiB of gateway plus app.

### Raw files are only read

`report.py` writes `results.json` and `results.md` and leaves every file in `raw/` byte for byte as it was, even for an invalid run.

### Historical replay

The saved run is replayed from a copy: 9 accepted density-awake rounds and one rejected without `ev01`, 819.5 MiB for 20 of 21 awake as a warning, its latency, ready and cold-start figures, a 2 s interval, its limits stated, unchanged hashes.

A missing archive fails the test; it is not skipped.

## Sampler

Tests of `benches/sampler.sh` with a fake `docker stats` that takes a set time and marks when it starts and ends.

### Graceful shutdown

`stop_sampler` called while a round is inside `docker stats` returns only after that round is finished and recorded and the sampler process has exited.

### No late writes

Once `stop_sampler` returns, `mem.tsv` and `rounds.tsv` do not change, every row belongs to a recorded round, and no temporary file is left behind.

### Round timestamps

A round's start is taken before `docker stats` and its end after it, so the recorded span covers the whole measurement.

### Hung docker stats

A `docker stats` call that hangs is cut off by `BENCH_STATS_TIMEOUT`, recorded with exit status 124 and no rows, and stopping stays bounded.

### Docker stats that ignores TERM

A `docker stats` that ignores TERM, with a child that does too, is killed by `timeout -k` with both, and the round is recorded with status 137 and no rows.

### Forced stop

If a round never finishes and ignores TERM, `stop_sampler` kills the sampler and every process under it, returns 0 under `set -e`, and leaves no `rounds.tsv` line, rows or temporary file.

### Cleanup when not running

`stop_sampler` is safe to call before the sampler starts and twice in a row, as the exit trap may.

## run.sh end to end

`benches/run.sh`, `sampler.sh` and `report.py` run unchanged against fake `docker`, `curl` and client, with `sleep` sped up; the fakes keep Docker state, labels included, in a file.

### Full run with 21 apps

A full run exits 0 and is valid, records 300 latency calls, the 21 apps by name, image IDs and digests, and an unknown harness commit outside git, and leaves no container, network or volume behind.

### Raw files are not rewritten

The SHA-256 of `mem.tsv` and `rounds.tsv` when `report.py` starts equals their SHA-256 after `run.sh` has finished.

### Earlier results are never reused

A second run into a `BENCH_OUT` holding a valid report fails before any `docker` call and leaves every file as it was; an empty `BENCH_OUT` is used as before.

### No density

With `BENCH_DENSITY=0` the run is valid, has no density phases or figures, and cleans up.

### Density verification failure

An app asleep again right after density-awake makes `run.sh` fail; `density.json` leaves out `ev07`, and both report files are written, `results.md` starting with `INVALID`.

### Pre-existing resources are refused and kept

A container (`bench-direct`, `everything`, `ev05`) or network (`amoeba-app-ev09`, `amoeba-net`) that exists, even stopped, stops the run at preflight, is named in the error, and is not removed.

### Foreign resources made after the preflight

A container `amoeba`, the volume `amoeba_amoeba-data` or an app container `ev05` made by someone else after the preflight fails the run and is kept, never removed; what the run itself made is removed.

### Replaced during the run

When `bench-direct` is replaced by someone else's container of that name, the run fails, saying so, and the replacement is kept.

### Failure before anything is created

A failure before any resource exists (the client install) removes nothing, not even other containers or an existing `amoeba-egress`.

### Failed creation

A `docker run` that fails without creating its container leads to no `rm` call; one that created it and failed before printing its ID has it removed by its label.

### Partial initialization

When compose creates the gateway container, volume and network and then fails, cleanup removes those by their label and keeps a pre-existing `amoeba-egress` and other containers.

### Cleanup failure fails the run

A volume that cannot be removed, or an app the gateway fails to uninstall, is left in place and listed, and the run exits non-zero although its measurements were valid.

### BENCH_KEEP leaves Amoeba running

With `BENCH_KEEP=1` the run exits 0, leaves the gateway, its volume and network and the app running, and removes only `bench-direct`.

### Settings are checked first

A non-numeric, negative, empty or fractional setting (`BENCH_STATS_TIMEOUT` must be at least 1) stops the run, naming the setting, before any `docker` call.
