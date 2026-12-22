#!/usr/bin/env python3
"""Turns a benchmark run's raw output into results.json and results.md.

    report.py RESULTS_DIR

Reads RESULTS_DIR/raw (written by run.sh) and writes the two files next to
it. results.md is meant to be published as is. The raw files are only read.

Memory is in MiB (1024^2 bytes). A memory figure uses only accepted sampling
rounds. A round that crossed its phase's start or end is excluded; one inside
the phase is rejected if it did not finish cleanly, or did not see exactly the
containers the phase should run, each once with a readable figure. The report
counts the accepted, excluded and rejected rounds of each phase, with reasons.

A run is valid only if every raw file it needs is there and well formed,
every measurement in them is a finite number in its range (latency and
throughput above 0, p95 at least the median, the configured number of latency
calls and of cold starts), the installed and awake apps are the ones the run
asked for, by name, every memory phase declares the containers it is meant to
run and accepted at least one round, and no round inside a phase was rejected.
Otherwise both files are still written, results.md starting with INVALID and
the reasons, and the exit status is 2. A ratio to the direct baseline is
given only when that baseline is valid.

raw/run.json names the raw format: SCHEMA_VERSION for runs of this run.sh.
A run.json without schema_version is a run from before it (the saved run of
cac4299): it has no raw/rounds.tsv, so a round that ran past its phase cannot
be told apart, and the containers each phase should run come from
legacy_expected below. Its measurements are checked as above; what its format
did not record becomes a warning, not an error, so it can still be replayed.
A current run with missing files is never read as an old one.
"""

import json
import math
import re
import statistics
import sys
from collections import Counter, defaultdict
from pathlib import Path

# The direct baseline Geekflare published with its gateway comparison
# (2 vCPU / 4 GB DigitalOcean droplet, tested 30 Oct 2026).
REFERENCE_DIRECT = {"median_ms": 5.7, "calls_per_s": 373}

SCHEMA_VERSION = 2  # of raw/run.json and of results.json
MIB = 1024**2
UNITS = {"B": 1, "KiB": 1024, "MiB": 1024**2, "GiB": 1024**3,
         "kB": 1000, "KB": 1000, "MB": 1000**2, "GB": 1000**3}
APP = re.compile(r"^(everything|ev\d+)$")
GATEWAY, DIRECT = "amoeba", "bench-direct"
# bench.py's latency calls in runs from before they were recorded.
LEGACY_LATENCY_CALLS = 300

# Phases with a memory figure, and the sample each figure reads.
MEMORY_PHASES = ["direct", "idle-awake", "proxy", "mcp", "hub", "idle-asleep",
                 "density-asleep", "density-awake"]
IDLE_PHASES = {"idle-awake", "idle-asleep", "density-asleep", "density-awake"}
DENSITY_PHASES = {"density-asleep", "density-awake"}
WARM = [("proxy", "/v1/everything/mcp"), ("mcp", "/mcp"), ("hub", "/mcp/hub")]


# --- What a valid value looks like -------------------------------------------------

def is_number(v):
    if not isinstance(v, (int, float)) or isinstance(v, bool):
        return False
    try:
        return math.isfinite(v)
    except OverflowError:  # an integer too large for a float
        return False


def is_count(v):
    return isinstance(v, int) and not isinstance(v, bool) and v >= 0


def optional(check):
    test, what = check
    return (lambda v: v is None or test(v)), what + ", or null when unknown"


POSITIVE = (lambda v: is_number(v) and v > 0, "a finite number above 0")
COUNT = (is_count, "a whole number, 0 or more")
CALLS = (lambda v: is_count(v) and v > 0, "a whole number above 0")
TEXT = (lambda v: isinstance(v, str) and v.strip() != "", "a non-empty string")
FLAG = (lambda v: isinstance(v, bool), "true or false")
OBJECT = (lambda v: isinstance(v, dict), "an object")
COMMIT = (lambda v: isinstance(v, str) and re.fullmatch(r"[0-9a-f]{40}", v) is not None, "a full commit hash")
IMAGE_ID = (lambda v: isinstance(v, str) and re.fullmatch(r"sha256:[0-9a-f]{64}", v) is not None,
            "an image ID (sha256:<64 hex digits>)")
DIGESTS = (lambda v: isinstance(v, list)
           and all(isinstance(d, str) and re.fullmatch(r"\S+@sha256:[0-9a-f]{64}", d) for d in v),
           "a list of registry digests (name@sha256:<64 hex digits>)")
NAMES = (lambda v: isinstance(v, list) and all(isinstance(n, str) and n for n in v) and len(set(v)) == len(v),
         "a list of distinct app names")

RUN_FIELDS = {
    "schema_version": (lambda v: is_count(v) and v == SCHEMA_VERSION, str(SCHEMA_VERSION)),
    "date": TEXT, "commit": TEXT, "amoeba_version": TEXT, "gateway_image": TEXT,
    "gateway_image_cached": FLAG, "everything_version": TEXT, "mcp_client": TEXT, "host": OBJECT,
    "cold_runs": COUNT, "density_apps": COUNT, "settle_s": COUNT, "latency_calls": CALLS,
    "harness_commit": optional(COMMIT), "harness_dirty": optional(FLAG),
}
# What the report itself reads from an old run.json.
LEGACY_RUN_FIELDS = {"cold_runs": COUNT, "density_apps": COUNT}
READY_FIELDS = {"gateway_up_s": POSITIVE, "ready_in_s": POSITIVE}
WARM_FIELDS = {"median_ms": POSITIVE, "p95_ms": POSITIVE, "calls_per_s": POSITIVE}
IMAGE_FIELDS = {"ref": TEXT, "image_id": IMAGE_ID, "repo_digests": DIGESTS}
DENSITY_FIELDS = {"installed": NAMES, "awake_verified": NAMES}

ABSENT = object()  # a raw file that is not there, told apart from one that holds null


def show(v):
    text = json.dumps(v, default=str)
    return text if len(text) <= 40 else text[:37] + "..."


def read_json(raw, name, errors):
    """The parsed file; ABSENT when it is not there, None when it cannot be parsed."""
    path = raw / name
    if not path.exists():
        errors.append(f"raw/{name} is missing")
        return ABSENT
    try:
        return json.loads(path.read_text())
    except (ValueError, UnicodeDecodeError, RecursionError, OSError):
        errors.append(f"raw/{name} is not valid JSON")
        return ABSENT


def fields(name, obj, spec, errors):
    """obj if it is a JSON object whose every field in spec is as described, else None."""
    if obj is ABSENT:
        return None
    if not isinstance(obj, dict):
        errors.append(f"raw/{name} must be a JSON object, not {show(obj)}")
        return None
    bad = [f"raw/{name}: {key} is missing" if key not in obj
           else f"raw/{name}: {key} must be {what}, not {show(obj[key])}"
           for key, (test, what) in spec.items() if key not in obj or not test(obj[key])]
    errors += bad
    return None if bad else obj


def setting(run, key):
    """A whole-number setting from run.json, or None when it is not one."""
    v = run.get(key) if isinstance(run, dict) else None
    return v if is_count(v) else None


def app_names(density_apps):
    """The apps a run with this many density copies installs, named as run.sh names them (seq -w)."""
    return ["everything"] + [f"ev{i:0{len(str(density_apps))}d}" for i in range(1, density_apps + 1)]


# --- Sampling rounds and phases ------------------------------------------------------

def phase_contract(phase, density_apps):
    """The containers each memory phase of the current run.sh must run, or None when unknown."""
    if phase == "density-awake":
        return None if density_apps is None else {GATEWAY, *app_names(density_apps)}
    return {
        "direct": {DIRECT},
        "idle-awake": {GATEWAY, "everything"},
        "proxy": {GATEWAY, "everything"},
        "mcp": {GATEWAY, "everything"},
        "hub": {GATEWAY, "everything"},
        "idle-asleep": {GATEWAY},
        "density-asleep": {GATEWAY},
    }.get(phase)


def legacy_expected(phase, run):
    """Containers running in each phase under the run.sh of cac4299, which did
    not record them. Its density-awake phase woke only the copies, not the
    first app."""
    copies = set(app_names(setting(run, "density_apps") or 0)[1:])
    return {
        "direct": {DIRECT},
        "idle-awake": {GATEWAY, "everything"},
        "proxy": {GATEWAY, "everything"},
        "mcp": {GATEWAY, "everything"},
        "hub": {GATEWAY, "everything"},
        "idle-asleep": {GATEWAY},
        "density-asleep": {GATEWAY},
        "density-awake": {GATEWAY} | copies,
    }.get(phase)


def tracked(name):
    return name in (GATEWAY, DIRECT) or bool(APP.match(name))


def mem_mib(usage):
    """MiB used, from docker stats' "used / limit"; None when unreadable."""
    used = usage.split("/")[0].strip()
    m = re.fullmatch(r"(\d+(?:\.\d+)?)\s*([A-Za-z]+)", used)
    if not m or m.group(2) not in UNITS:
        return None
    value = float(m.group(1)) * UNITS[m.group(2)] / MIB
    return value if math.isfinite(value) else None


def number(text):
    """A finite float, or None."""
    try:
        value = float(text)
    except ValueError:
        return None
    return value if math.isfinite(value) else None


def lines(path):
    return [l for l in path.read_text().splitlines() if l.strip()] if path.exists() else []


def load_rounds(raw, legacy):
    """Sampling rounds, oldest first, and what could not be read."""
    rows, malformed = defaultdict(list), 0
    for line in lines(raw / "mem.tsv"):
        parts = line.split("\t")
        if len(parts) != 3 or number(parts[0]) is None:
            malformed += 1
            continue
        rows[parts[0]].append((parts[1], parts[2]))
    rounds, committed = [], set()
    if legacy:
        rounds = [dict(start=float(ts), end=None, status=None, declared=None, rows=r) for ts, r in rows.items()]
        committed = set(rows)
    else:
        for line in lines(raw / "rounds.tsv"):
            parts = line.split("\t")
            nums = [number(p) for p in parts]
            if (len(parts) != 4 or None in nums or parts[0] in committed
                    or not parts[2].isdigit() or not parts[3].isdigit() or nums[1] < nums[0]):
                malformed += 1
                continue
            committed.add(parts[0])
            rounds.append(dict(start=nums[0], end=nums[1], status=int(parts[2]),
                               declared=int(parts[3]), rows=rows.get(parts[0], [])))
    uncommitted = sum(len(r) for ts, r in rows.items() if ts not in committed)
    rounds.sort(key=lambda r: r["start"])
    return rounds, {"legacy": legacy, "uncommitted_rows": uncommitted, "malformed_lines": malformed}


def load_phases(raw):
    """{name: (start, end, expected containers or None)} for closed phases,
    the problems with the marks, and how many lines could not be read."""
    phases, open_, problems_, malformed = {}, {}, [], 0
    for line in lines(raw / "phases.tsv"):
        parts = line.split("\t")
        ts = number(parts[0]) if len(parts) in (3, 4) else None
        if ts is None or parts[1] not in ("start", "end") or (parts[1] == "end" and len(parts) != 3):
            malformed += 1
            continue
        kind, name = parts[1], parts[2]
        if kind == "start":
            if name in open_ or name in phases:
                problems_.append(f"phase {name} started twice")
                continue
            open_[name] = (ts, set(parts[3].split()) if len(parts) > 3 else None)
        elif name not in open_:
            problems_.append(f"phase {name}: end mark without a start")
        else:
            start, expected = open_.pop(name)
            if ts < start:
                problems_.append(f"phase {name} ends before it starts")
            phases[name] = (start, ts, expected)
    problems_ += [f"phase {name} has no end mark" for name in open_]
    return phases, problems_, malformed


def crossing(rnd, start, end):
    """Why a round that overlaps a phase lies partly outside it; None when it lies inside."""
    if rnd["end"] is None:  # an old run: its rounds have no end time
        return None
    if rnd["start"] < start:
        return "crossed the phase start"
    if rnd["end"] > end:
        return "crossed the phase end"
    return None


def problems(rnd, expected):
    """Why a round inside a phase cannot count for it; empty when it can."""
    why = []
    if rnd["status"]:
        why.append(f"docker stats exited {rnd['status']}")
    if rnd["declared"] is not None and rnd["declared"] != len(rnd["rows"]):
        why.append("rows differ from the round record")
    why += [f"unreadable memory for {n}" for n, u in rnd["rows"] if tracked(n) and mem_mib(u) is None]
    names = Counter(n for n, _ in rnd["rows"] if tracked(n))
    # The sum reads every row, so a container listed twice would count twice.
    why += [f"duplicate {n}" for n, c in sorted(names.items()) if c > 1]
    seen = set(names)
    missing, unexpected = sorted(expected - seen), sorted(seen - expected)
    if missing:
        why.append("missing " + ", ".join(missing))
    if unexpected:
        why.append("unexpected " + ", ".join(unexpected))
    return why


def sample(rnd):
    s = {"ts": rnd["start"], "gateway": 0.0, "apps": 0.0, "direct": 0.0, "app_names": set()}
    for name, usage in rnd["rows"]:
        mib = mem_mib(usage)
        if name == GATEWAY:
            s["gateway"] += mib
        elif name == DIRECT:
            s["direct"] += mib
        elif APP.match(name):
            s["apps"] += mib
            s["app_names"].add(name)
    s["total"] = s["gateway"] + s["apps"]
    return s


def select(rounds, phases, name, run):
    """Accepted samples of one phase, and a summary of the rounds it did not accept."""
    if name not in phases:
        return [], None
    start, end, expected = phases[name]
    if expected is None:  # only an old run's marks lack it; build() rejects that in a current run
        expected = legacy_expected(name, run) or set()
    accepted, excluded, rejected, reasons = [], Counter(), 0, Counter()
    for rnd in rounds:
        last = rnd["end"] if rnd["end"] is not None else rnd["start"]
        # Without an end time, the start must lie in the phase (the old rule).
        if rnd["start"] > end or last < start:
            continue
        cross = crossing(rnd, start, end)
        if cross:
            excluded[cross] += 1
            continue
        why = problems(rnd, expected)
        if why:
            rejected += 1
            reasons.update(why)
        else:
            accepted.append(sample(rnd))
    quality = {"accepted": len(accepted), "excluded": sum(excluded.values()), "excluded_reasons": dict(excluded),
               "rejected": rejected, "rejected_reasons": dict(reasons),
               "expected": sorted(expected), "boundary_checked": all(r["end"] is not None for r in rounds)}
    return accepted, quality


def idle(rows, key):
    return round(statistics.median(r[key] for r in rows), 1) if rows else None


def peak(rows, key):
    return round(max(r[key] for r in rows), 1) if rows else None


def drift_pct(rows, key):
    """Change from the first to the last accepted round, for judging whether an idle phase had settled."""
    if len(rows) < 2 or not rows[0][key]:
        return None
    return round((rows[-1][key] - rows[0][key]) / rows[0][key] * 100, 1)


def ratio(a, b):
    """a / b, only when both are valid figures (b is then above 0)."""
    return round(a / b, 2) if a is not None and b is not None else None


# --- The measurements ------------------------------------------------------------------

def check_warm(raw, name, run, legacy, errors, warnings):
    """A warm run's latency and throughput, or None when they cannot be used."""
    r = fields(f"{name}.json", read_json(raw, f"{name}.json", errors), WARM_FIELDS, errors)
    if r is None:
        return None
    ok = True
    if r["p95_ms"] < r["median_ms"]:
        errors.append(f"raw/{name}.json: p95_ms {r['p95_ms']} is below median_ms {r['median_ms']}")
        ok = False
    calls = r.get("latency_calls")
    if legacy and calls is None:
        warnings.append(f"raw/{name}.json does not record how many latency calls completed")
    elif not CALLS[0](calls):
        errors.append(f"raw/{name}.json: latency_calls must be {CALLS[1]}, not {show(calls)}")
        ok = False
    elif not legacy and setting(run, "latency_calls") is not None and calls != run["latency_calls"]:
        errors.append(f"raw/{name}.json: {calls} latency calls completed, {run['latency_calls']} configured")
        ok = False
    return {k: r[k] for k in WARM_FIELDS} if ok else None


def check_ready(raw, errors):
    r = fields("ready.json", read_json(raw, "ready.json", errors), READY_FIELDS, errors)
    if r is None:
        return None
    if r["gateway_up_s"] > r["ready_in_s"]:
        errors.append(f"raw/ready.json: gateway_up_s {r['gateway_up_s']} is after ready_in_s {r['ready_in_s']}")
        return None
    return {k: r[k] for k in READY_FIELDS}


def check_cold(raw, run, errors):
    """Cold-start times, when there are exactly as many valid ones as the run asked for."""
    expected = setting(run, "cold_runs")
    path = raw / "cold.jsonl"
    if not path.exists():
        if expected:
            errors.append("raw/cold.jsonl is missing")
        return None
    times, bad = [], []
    for i, line in enumerate(path.read_text().splitlines(), 1):
        if not line.strip():
            continue
        try:
            obj = json.loads(line)
        except ValueError:
            bad.append(f"line {i} is not JSON")
            continue
        v = obj.get("first_call_ms") if isinstance(obj, dict) else None
        if POSITIVE[0](v):
            times.append(v)
        else:
            bad.append(f"line {i}: first_call_ms must be {POSITIVE[1]}, not {show(v)}")
    errors += [f"raw/cold.jsonl {b}" for b in bad]
    if expected is not None and len(times) != expected:
        errors.append(f"raw/cold.jsonl has {len(times)} valid cold starts; the run asked for {expected}")
        return None
    return sorted(times) if times and not bad else None


def check_images(raw, run, errors):
    """The image ID and registry digests of the gateway and of the everything server."""
    images = read_json(raw, "images.json", errors)
    if images is ABSENT:
        return None
    if not isinstance(images, dict):
        errors.append(f"raw/images.json must be a JSON object, not {show(images)}")
        return None
    out = {}
    for which in ("gateway", "everything"):
        if which not in images:
            errors.append(f"raw/images.json: {which} is missing")
        else:
            out[which] = fields(f"images.json {which}", images[which], IMAGE_FIELDS, errors)
    gw = out.get("gateway")
    if gw and isinstance(run, dict) and gw["ref"] != run.get("gateway_image"):
        errors.append(f"raw/images.json: gateway image {gw['ref']} is not run.json's {show(run.get('gateway_image'))}")
    return out


def check_density(raw, phases, awake_rows, legacy, density_apps, errors, warnings):
    """The density figures' app counts and names, adding what is wrong with them."""
    expected = app_names(density_apps) if density_apps is not None else None
    awake_names = sorted(awake_rows[0]["app_names"]) if awake_rows else None
    out = {"installed_apps": len(expected) if expected else None,
           "awake_apps": len(awake_names) if awake_names is not None else None,
           "awake_verified_after_phase": None}
    if legacy:
        if out["awake_apps"] is not None and out["installed_apps"] and out["awake_apps"] != out["installed_apps"]:
            warnings.append(f"density: only {out['awake_apps']} of the {out['installed_apps']} installed apps "
                            "were awake in density-awake")
        return out
    recorded = fields("density.json", read_json(raw, "density.json", errors), DENSITY_FIELDS, errors)
    if recorded is None or expected is None:
        return out
    installed, verified = set(recorded["installed"]), set(recorded["awake_verified"])
    out.update(installed=sorted(installed), awake_verified_after_phase=len(verified & installed),
               not_awake_after_phase=sorted(installed - verified))
    wrong = [f"{word} {', '.join(sorted(names))}" for word, names in
             (("missing", set(expected) - installed), ("unexpected", installed - set(expected))) if names]
    if wrong:
        errors.append("density: installed apps are not the ones the run asked for: " + "; ".join(wrong))
    if verified - installed:
        errors.append("density: density.json lists awake apps that are not installed: "
                      + ", ".join(sorted(verified - installed)))
    if out["not_awake_after_phase"]:
        errors.append("density: not awake after density-awake: " + ", ".join(out["not_awake_after_phase"]))
    phase = phases.get("density-awake")
    if phase and phase[2] is not None and phase[2] != {GATEWAY} | installed:
        errors.append("density: phase density-awake does not list the gateway and exactly the installed apps")
    if awake_names is not None and set(awake_names) != installed:
        errors.append(f"density: {len(awake_names)} of the {len(installed)} installed apps were awake in "
                      "density-awake")
    return out


# --- The report --------------------------------------------------------------------------

def required_phases(density_apps, phases):
    if density_apps is None:
        return [n for n in MEMORY_PHASES if n not in DENSITY_PHASES or n in phases]
    return [n for n in MEMORY_PHASES if n not in DENSITY_PHASES or density_apps > 0]


def is_legacy(raw, run):
    """Whether this is a run from before schema_version. Never just a missing or
    unreadable run.json: such a run has nothing an old run.sh never wrote (rounds.tsv,
    images.json, density.json, containers in its phase marks, the newer run.json
    fields), so any of those makes it a current run that lost something."""
    if not isinstance(run, dict) or "schema_version" in run:
        return False
    if any(k in run for k in ("latency_calls", "harness_commit", "harness_dirty", "settle_s")):
        return False
    if any((raw / f).exists() for f in ("rounds.tsv", "images.json", "density.json")):
        return False
    return not any(len(l.split("\t")) > 3 for l in lines(raw / "phases.tsv"))


def build(out):
    raw = out / "raw"
    errors, warnings = [], []
    run = read_json(raw, "run.json", errors)
    legacy = is_legacy(raw, run)
    fields("run.json", run, LEGACY_RUN_FIELDS if legacy else RUN_FIELDS, errors)
    run = run if isinstance(run, dict) else None
    density_apps = setting(run, "density_apps")

    rounds, read = load_rounds(raw, legacy)
    phases, phase_problems, malformed_phases = load_phases(raw)
    read["malformed_lines"] += malformed_phases
    if legacy:
        warnings += phase_problems
    else:
        errors += [f"raw/{f} is missing" for f in ("phases.tsv", "mem.tsv", "rounds.tsv") if not (raw / f).exists()]
        errors += phase_problems
        if read["malformed_lines"]:
            errors.append(f"{read['malformed_lines']} lines in the raw files could not be read")
    for name in required_phases(density_apps, phases):
        if name not in phases:
            (warnings if legacy else errors).append(f"missing phase {name}")
        elif not phases[name][2] and not legacy:
            errors.append(f"phase {name} does not say which containers it should see")
        elif not legacy:
            # What phases.tsv declares must be what the phase is meant to run, not just
            # what it happened to see: an idle-awake phase without the app is not one.
            contract = phase_contract(name, density_apps)
            if contract is not None and phases[name][2] != contract:
                errors.append(f"phase {name} lists {' '.join(sorted(phases[name][2]))}, "
                              f"not {' '.join(sorted(contract))}")

    rows, quality = {}, {}
    for name in MEMORY_PHASES:
        rows[name], q = select(rounds, phases, name, run)
        if q is not None:
            # Only idle phases should hold still; under load memory is meant to move.
            q["drift_pct"] = drift_pct(rows[name], "total") if name in IDLE_PHASES else None
            quality[name] = q
            # A round inside the phase that could not be used means the phase was not
            # measured as it should have been. An old run only gets a warning, so it can
            # be replayed; a round across a boundary is excluded, not rejected.
            if q["rejected"]:
                why = "; ".join(f"{k} ({v})" for k, v in sorted(q["rejected_reasons"].items()))
                (warnings if legacy else errors).append(
                    f"phase {name}: {q['rejected']} round(s) inside the phase rejected: {why}")

    ready = check_ready(raw, errors)
    direct = check_warm(raw, "direct", run, legacy, errors, warnings)
    warm = {name: check_warm(raw, name, run, legacy, errors, warnings) for name, _ in WARM}
    cold = check_cold(raw, run, errors)
    images = None if legacy else check_images(raw, run, errors)

    starts = [r["start"] for r in rounds]
    durations = [r["end"] - r["start"] for r in rounds if r["end"] is not None]
    result = {
        "schema_version": SCHEMA_VERSION,
        "valid": None,
        "errors": errors,
        "warnings": warnings,
        "run": run,
        "images": images,
        "memory_unit": "MiB",
        "ready": ready,
        "direct": dict(direct or {}, peak_mib=peak(rows["direct"], "direct")),
        "idle_mib": {
            "gateway_app_asleep": idle(rows["idle-asleep"], "gateway"),
            "gateway_app_awake": idle(rows["idle-awake"], "gateway"),
            "gateway_plus_app_awake": idle(rows["idle-awake"], "total"),
        },
        "paths": {},
        "reference_direct": REFERENCE_DIRECT,
        "sample_quality": {
            **read,
            "rounds": len(rounds),
            "sample_interval_s": round(statistics.median(b - a for a, b in zip(starts, starts[1:])), 2)
            if len(starts) > 1 else None,
            "round_duration_s": round(statistics.median(durations), 2) if durations else None,
            "phases": quality,
            "phases_without_accepted_rounds": [n for n in MEMORY_PHASES
                                               if n in quality and not quality[n]["accepted"]],
        },
    }
    for name, path in WARM:
        r = warm[name] or {}
        result["paths"][name] = {
            "path": path,
            "median_ms": r.get("median_ms"),
            "p95_ms": r.get("p95_ms"),
            "calls_per_s": r.get("calls_per_s"),
            "peak_gateway_mib": peak(rows[name], "gateway"),
            "peak_gateway_plus_app_mib": peak(rows[name], "total"),
            "median_vs_direct": ratio(r.get("median_ms"), (direct or {}).get("median_ms")),
            "throughput_vs_direct": ratio(r.get("calls_per_s"), (direct or {}).get("calls_per_s")),
        }
    if cold:
        result["cold_start_ms"] = {
            "runs": len(cold),
            "p50": round(statistics.median(cold), 1),
            "p95": round(cold[max(0, -(-len(cold) * 95 // 100) - 1)], 1),
            "all": cold,
        }
    if (density_apps or 0) > 0 or "density-asleep" in phases or "density-awake" in phases:
        den = check_density(raw, phases, rows["density-awake"], legacy, density_apps, errors, warnings)
        den["asleep_mib"] = idle(rows["density-asleep"], "total")
        den["awake_mib"] = idle(rows["density-awake"], "total")
        result["density"] = den
    errors += [f"no accepted memory round in phase {n}"
               for n in result["sample_quality"]["phases_without_accepted_rounds"]]
    result["valid"] = not errors
    return result


def fmt(v, unit=""):
    return "n/a" if v is None else f"{v:g}{unit}"


def text(v):
    return "unknown" if v is None or v == "" or isinstance(v, (dict, list)) else str(v)


def invalid_header(errors):
    return ["INVALID: these results are not valid, for these reasons:", ""] + [f"- {e}" for e in errors] + [""]


def provenance(r, run, legacy):
    """Which harness and which images made the run, as far as the run recorded them."""
    if legacy:
        return [f"Harness: commit `{text(run['commit'])}` (short, as recorded). The image ID and registry digest "
                "were not recorded."]
    commit = run["harness_commit"] if COMMIT[0](run["harness_commit"]) else None
    dirty = run["harness_dirty"]
    state = (", with uncommitted changes in benches/" if dirty is True else ", benches/ unchanged" if dirty is False
             else ", unknown whether benches/ had changes")
    out = [f"Harness: raw format {SCHEMA_VERSION}, commit `{commit}`{state}." if commit
           else f"Harness: raw format {SCHEMA_VERSION}, commit unknown (not recorded as a full hash)."]
    for which, label in (("gateway", "Gateway image"), ("everything", "Server image")):
        img = (r.get("images") or {}).get(which)
        if not img:
            continue
        digest = (", registry digest " + ", ".join(f"`{x}`" for x in img["repo_digests"]) if img["repo_digests"]
                  else ", no registry digest (not pulled from a registry)")
        out.append(f"{label}: `{img['ref']}`, image ID `{img['image_id']}`{digest}.")
    return out


def markdown(r):
    # A missing or broken run.json still gets a report, so its problems can be read.
    run = defaultdict(lambda: None, r["run"] or {})
    host = defaultdict(lambda: None, run["host"] if isinstance(run["host"], dict) else {})
    d, ready, idle_mib = r["direct"], r["ready"] or {}, r["idle_mib"]
    q = r["sample_quality"]
    legacy = q["legacy"]
    host_mib = host["memory_mib"] if "memory_mib" in host else host["memory_mb"]  # memory_mb: older runs, also MiB
    lines = invalid_header(r["errors"]) if not r["valid"] else []
    lines += [
        f"# Amoeba {text(run['amoeba_version'])} benchmark",
        "",
        f"{text(run['date'])}, commit `{text(run['commit'])}`, image `{text(run['gateway_image'])}`"
        + (" (already on the host, so \"ready in\" has no download)" if run["gateway_image_cached"] is True else "")
        + ".",
        f"Host: {text(host['cpus'])} vCPU, {text(host_mib)} MiB, {text(host['cpu'])}, {text(host['os'])}, "
        f"Docker {text(host['docker'])}.",
        f"Backend: `@modelcontextprotocol/server-everything` {text(run['everything_version'])} over Streamable "
        f"HTTP; client: Python `mcp` {text(run['mcp_client'])}.",
    ]
    lines += provenance(r, run, legacy)
    lines += [
        "",
        "## Results",
        "",
        "| Path | Ready in | Idle memory | Median call | Calls/s | Peak memory |",
        "| --- | --- | --- | --- | --- | --- |",
        f"| Direct (no gateway) | – | – | {fmt(d.get('median_ms'), ' ms')} | {fmt(d.get('calls_per_s'))} | – |",
    ]
    for p in r["paths"].values():
        lines.append(
            f"| Amoeba `{p['path']}` | {fmt(ready.get('ready_in_s'), ' s')} | "
            f"{fmt(idle_mib['gateway_app_awake'], ' MiB')} | {fmt(p['median_ms'], ' ms')} | "
            f"{fmt(p['calls_per_s'])} | {fmt(p['peak_gateway_mib'], ' MiB')} |"
        )
    lines += [
        "",
        "Memory is the gateway container alone; the app's own memory is listed below. "
        "Ready in runs from the quick-start one-liner on an empty host to the first "
        "working `echo` through the gateway, including installing the app.",
        "",
        "### Compared with calling the server directly",
        "",
        "Ratios hold across machines, unlike absolute numbers. They are given only when this run's direct "
        "baseline is valid.",
        "",
        "| Path | Median call | p95 call | Latency vs direct | Throughput vs direct | Peak, gateway + app |",
        "| --- | --- | --- | --- | --- | --- |",
    ]
    for p in r["paths"].values():
        lines.append(
            f"| `{p['path']}` | {fmt(p['median_ms'], ' ms')} | {fmt(p['p95_ms'], ' ms')} | "
            f"{fmt(p['median_vs_direct'], '×')} | {fmt(p['throughput_vs_direct'], '×')} | "
            f"{fmt(p['peak_gateway_plus_app_mib'], ' MiB')} |"
        )
    ref = r["reference_direct"]
    lines += [
        "",
        f"This host's direct baseline: {fmt(d.get('median_ms'), ' ms')} and {fmt(d.get('calls_per_s'))} calls/s "
        f"(Geekflare's 2 vCPU / 4 GB droplet: {ref['median_ms']} ms and {ref['calls_per_s']} calls/s). "
        "The closer these are, the more directly the numbers above sit beside theirs.",
        "",
        "### Scale to zero",
        "",
        "| | Memory |",
        "| --- | --- |",
        f"| Gateway idle, app asleep | {fmt(idle_mib['gateway_app_asleep'], ' MiB')} |",
        f"| Gateway idle, app awake | {fmt(idle_mib['gateway_app_awake'], ' MiB')} |",
        f"| Gateway + app, idle and awake | {fmt(idle_mib['gateway_plus_app_awake'], ' MiB')} |",
    ]
    den = r.get("density")
    if den:
        lines.append(f"| Gateway + {fmt(den['installed_apps'])} apps installed, all asleep | "
                     f"{fmt(den['asleep_mib'], ' MiB')} |")
        lines.append(f"| Gateway + {fmt(den['awake_apps'])} apps awake ({fmt(den['installed_apps'])} installed) | "
                     f"{fmt(den['awake_mib'], ' MiB')} |")
    if "cold_start_ms" in r:
        c = r["cold_start_ms"]
        lines += [
            "",
            f"Cold start (app asleep to the first `echo` result, new session, {c['runs']} runs): "
            f"p50 {fmt(c['p50'], ' ms')}, p95 {fmt(c['p95'], ' ms')}.",
        ]
    settle = run["settle_s"]
    calls = run["latency_calls"] if CALLS[0](run["latency_calls"]) else LEGACY_LATENCY_CALLS
    lines += [
        "",
        "## Method",
        "",
        f"- Latency: median of {calls} `echo` calls in one session, after one warm-up call"
        + (" (the script's setting then; how many completed was not recorded)" if legacy
           else "; each run is checked to have completed all of them")
        + ". Throughput: 8 sessions calling `echo` for 15 seconds.",
        "- Paths: `/v1/everything/mcp` is the per-app proxy; `/mcp` is the one endpoint for all apps "
        "(tool `everything__echo`); `/mcp/hub` calls through its `call_tool` tool.",
        "- `/mcp` answers in plain JSON and keeps one session on the app per caller. The server itself answers "
        "every call as an SSE stream, which the client parses more slowly, so `/mcp` can come out faster than "
        "calling the server directly: the difference is in the client, not less work at the gateway.",
        "- `/mcp/hub` opens a new session on the app for every `call_tool` (initialize, initialized, then the "
        "call), and this server keeps each session, so the app's memory grows during the hub run.",
        "- The app is installed as a package in the default sandbox. Rate limits are off "
        "(`AMOEBA_RATE_LIMIT_PER_MINUTE=0`), since the default 600 calls a minute per caller would cap "
        "the throughput runs.",
        "- The server image is built on the host before timing starts, so \"ready in\" covers the gateway's "
        "download and start, the app install and the first call, but not the server image download.",
        f"- Memory comes from `docker stats`, in MiB (1024² bytes). A sampling round started every "
        f"{fmt(q['sample_interval_s'], ' s')} on this host (median). Idle is the median of the accepted rounds "
        "over 20 s without traffic"
        + (f", after {settle} s for memory to settle" if is_count(settle) and settle else "")
        + "; peak is the highest accepted round during a path's run.",
        "- A round is accepted only if it finished without error and saw exactly the containers its phase should "
        "run, each once"
        + ("" if legacy else "; one that crossed its phase's start or end is excluded")
        + ". The sample quality table counts the rest.",
    ]
    if den and den["installed_apps"]:
        line = (f"- Density installs {den['installed_apps'] - 1} more copies of the same app with a 10 s idle "
                f"timeout, {den['installed_apps']} apps in all.")
        if den["awake_apps"] is not None and den["awake_apps"] < den["installed_apps"]:
            line += (f" Only {den['awake_apps']} of them were awake in the awake phase; the others stayed asleep "
                     "and are not in that figure.")
        if den.get("not_awake_after_phase"):
            line += " Not awake after the awake phase: " + ", ".join(den["not_awake_after_phase"]) + "."
        lines.append(line)
    lines += [
        "- Raw output is in `raw/`. Reproduce with `benches/run.sh` (see `benches/README.md`).",
        "",
        "## Sample quality",
        "",
        "| Phase | Accepted | Excluded | Rejected | Why not accepted | Idle drift, first to last |",
        "| --- | --- | --- | --- | --- | --- |",
    ]
    for name, pq in q["phases"].items():
        why = "; ".join(f"{k} ({v})" for k, v in sorted({**pq["excluded_reasons"], **pq["rejected_reasons"]}.items()))
        drift = fmt(pq["drift_pct"], "%") if name in IDLE_PHASES else "–"
        lines.append(f"| {name} | {pq['accepted']} | {pq['excluded']} | {pq['rejected']} | {why or '–'} | {drift} |")
    notes = []
    if legacy:
        notes.append("This run predates round records (`raw/rounds.tsv`): a round's end time is unknown, so a "
                     "round that ran past its phase could not be excluded, and the containers each phase should "
                     "run are those the benchmark script of that time left running.")
        notes.append("It was made with the benchmark script of its time: no settling wait before idle phases, and "
                     "no record of the latency calls completed, of the image ID or registry digest, or of which "
                     "apps were awake after the awake phase. Its figures are not directly comparable with runs of "
                     "the current script.")
    if q["uncommitted_rows"]:
        notes.append(f"{q['uncommitted_rows']} rows in `mem.tsv` belong to no recorded round (cut short) and "
                     "were left out.")
    if q["malformed_lines"]:
        notes.append(f"{q['malformed_lines']} lines in the raw files could not be read and were left out.")
    if q["phases_without_accepted_rounds"]:
        notes.append("No accepted round in: " + ", ".join(q["phases_without_accepted_rounds"])
                     + "; those figures are n/a.")
    if r["warnings"]:
        notes.append("Not checked or not as expected (a run from before these checks): "
                     + "; ".join(r["warnings"]) + ".")
    if notes:
        lines += [""] + notes
    lines.append("")
    return "\n".join(lines)


def finite(v):
    """v with every non-finite float replaced by None, sets as sorted lists."""
    if isinstance(v, float):
        return v if math.isfinite(v) else None
    if isinstance(v, dict):
        return {k: finite(x) for k, x in v.items()}
    if isinstance(v, (list, tuple, set)):
        return [finite(x) for x in (sorted(v) if isinstance(v, set) else v)]
    return v


def main(argv=None):
    out = Path((argv if argv is not None else sys.argv[1:])[0])
    try:
        result = build(out)
        md = markdown(result)
        # Strict JSON: a NaN or infinity copied from a raw file becomes null.
        text = json.dumps(finite(result), indent=2, allow_nan=False)
    except (ValueError, TypeError, KeyError, AttributeError, IndexError, ArithmeticError, RecursionError,
            OSError) as e:
        # A safety net: raw data the checks above did not foresee still gives
        # an invalid report, not a traceback and no report.
        result = {"schema_version": SCHEMA_VERSION, "valid": False, "warnings": [],
                  "errors": [f"the raw data could not be read: {e.__class__.__name__}: {str(e)[:200]}"]}
        md = "\n".join(invalid_header(result["errors"]))
        text = json.dumps(result, indent=2)
    (out / "results.json").write_text(text + "\n")
    (out / "results.md").write_text(md)
    print(md)
    if not result["valid"]:
        for error in result["errors"]:
            print(f"report: {error}", file=sys.stderr)
        return 2
    return 0


if __name__ == "__main__":
    sys.exit(main())
