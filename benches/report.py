#!/usr/bin/env python3
"""Turns a benchmark run's raw output into results.json and results.md.

    report.py RESULTS_DIR

Reads RESULTS_DIR/raw (written by run.sh) and writes the two files next to
it. results.md is meant to be published as is.
"""

import json
import re
import statistics
import sys
from collections import defaultdict
from pathlib import Path

# The direct baseline Geekflare published with its gateway comparison
# (2 vCPU / 4 GB DigitalOcean droplet, tested 30 Oct 2026).
REFERENCE_DIRECT = {"median_ms": 5.7, "calls_per_s": 373}

UNITS = {"B": 1, "KiB": 1024, "MiB": 1024**2, "GiB": 1024**3,
         "kB": 1000, "KB": 1000, "MB": 1000**2, "GB": 1000**3}
APP = re.compile(r"^(everything|ev\d+)$")


def mem_bytes(usage):
    used = usage.split("/")[0].strip()
    m = re.match(r"([\d.]+)\s*([A-Za-z]+)", used)
    return float(m.group(1)) * UNITS.get(m.group(2), 1) if m else 0.0


def load_samples(raw):
    """One entry per sampling round: {ts, gateway, apps, direct} in MB."""
    rounds = defaultdict(lambda: {"gateway": 0.0, "apps": 0.0, "direct": 0.0})
    for line in (raw / "mem.tsv").read_text().splitlines():
        parts = line.split("\t")
        if len(parts) != 3:
            continue
        ts, name, usage = parts
        mb = mem_bytes(usage) / 1024**2
        r = rounds[float(ts)]
        if name == "amoeba":
            r["gateway"] += mb
        elif APP.match(name):
            r["apps"] += mb
        elif name == "bench-direct":
            r["direct"] += mb
    return [dict(ts=ts, **v) for ts, v in sorted(rounds.items())]


def load_phases(raw):
    phases, open_ = {}, {}
    for line in (raw / "phases.tsv").read_text().splitlines():
        ts, kind, name = line.split("\t")
        if kind == "start":
            open_[name] = float(ts)
        elif name in open_:
            phases[name] = (open_.pop(name), float(ts))
    return phases


def window(samples, phases, name):
    if name not in phases:
        return []
    start, end = phases[name]
    return [s for s in samples if start <= s["ts"] <= end]


def idle(rows, key):
    return round(statistics.median(r[key] for r in rows), 1) if rows else None


def peak(rows, key):
    return round(max(r[key] for r in rows), 1) if rows else None


def ratio(a, b):
    return round(a / b, 2) if a is not None and b else None


def load_json(path):
    return json.loads(path.read_text()) if path.exists() else None


def build(out):
    raw = out / "raw"
    run = load_json(raw / "run.json")
    samples, phases = load_samples(raw), load_phases(raw)
    gw_plus_app = [dict(r, total=r["gateway"] + r["apps"]) for r in samples]

    direct = load_json(raw / "direct.json")
    direct_rows = window(samples, phases, "direct")
    result = {
        "run": run,
        "ready": load_json(raw / "ready.json"),
        "direct": dict(direct or {}, peak_mb=peak(direct_rows, "direct")),
        "idle_mb": {
            "gateway_app_asleep": idle(window(samples, phases, "idle-asleep"), "gateway"),
            "gateway_app_awake": idle(window(samples, phases, "idle-awake"), "gateway"),
            "gateway_plus_app_awake": idle(window(gw_plus_app, phases, "idle-awake"), "total"),
        },
        "paths": {},
        "reference_direct": REFERENCE_DIRECT,
    }
    for name, path in [("proxy", "/v1/everything/mcp"), ("mcp", "/mcp"), ("hub", "/mcp/hub")]:
        r = load_json(raw / f"{name}.json")
        if r is None:
            continue
        rows = window(gw_plus_app, phases, name)
        result["paths"][name] = {
            "path": path,
            "median_ms": r["median_ms"],
            "p95_ms": r["p95_ms"],
            "calls_per_s": r["calls_per_s"],
            "peak_gateway_mb": peak(rows, "gateway"),
            "peak_gateway_plus_app_mb": peak(rows, "total"),
            "median_vs_direct": ratio(r["median_ms"], (direct or {}).get("median_ms")),
            "throughput_vs_direct": ratio(r["calls_per_s"], (direct or {}).get("calls_per_s")),
        }
    cold_file = raw / "cold.jsonl"
    if cold_file.exists():
        cold = sorted(json.loads(l)["first_call_ms"] for l in cold_file.read_text().splitlines() if l.strip())
        if cold:
            result["cold_start_ms"] = {
                "runs": len(cold),
                "p50": round(statistics.median(cold), 1),
                "p95": round(cold[max(0, -(-len(cold) * 95 // 100) - 1)], 1),
                "all": cold,
            }
    if "density-asleep" in phases:
        asleep = window(gw_plus_app, phases, "density-asleep")
        awake = window(gw_plus_app, phases, "density-awake")
        result["density"] = {
            "apps": run["density_apps"] + 1,
            "asleep_mb": idle(asleep, "total"),
            "awake_mb": idle(awake, "total"),
        }
    return result


def fmt(v, unit=""):
    return "n/a" if v is None else f"{v:g}{unit}"


def markdown(r):
    run, host = r["run"], r["run"]["host"]
    d, ready, idle_mb = r["direct"], r["ready"] or {}, r["idle_mb"]
    lines = [
        f"# Amoeba {run['amoeba_version']} benchmark",
        "",
        f"{run['date']}, commit `{run['commit']}`, image `{run['gateway_image']}`"
        + (" (already on the host, so \"ready in\" has no download)" if run["gateway_image_cached"] else "")
        + ".",
        f"Host: {host['cpus']} vCPU, {host['memory_mb']} MB, {host['cpu']}, {host['os']}, Docker {host['docker']}.",
        f"Backend: `@modelcontextprotocol/server-everything` {run['everything_version']} over Streamable HTTP; "
        f"client: Python `mcp` {run['mcp_client']}.",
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
            f"{fmt(idle_mb['gateway_app_awake'], ' MB')} | {fmt(p['median_ms'], ' ms')} | "
            f"{fmt(p['calls_per_s'])} | {fmt(p['peak_gateway_mb'], ' MB')} |"
        )
    lines += [
        "",
        "Memory is the gateway container alone; the app's own memory is listed below. "
        "Ready in runs from the quick-start one-liner on an empty host to the first "
        "working `echo` through the gateway, including installing the app.",
        "",
        "### Compared with calling the server directly",
        "",
        "Ratios hold across machines, unlike absolute numbers.",
        "",
        "| Path | Median call | p95 call | Latency vs direct | Throughput vs direct | Peak, gateway + app |",
        "| --- | --- | --- | --- | --- | --- |",
    ]
    for p in r["paths"].values():
        lines.append(
            f"| `{p['path']}` | {fmt(p['median_ms'], ' ms')} | {fmt(p['p95_ms'], ' ms')} | "
            f"{fmt(p['median_vs_direct'], '×')} | {fmt(p['throughput_vs_direct'], '×')} | "
            f"{fmt(p['peak_gateway_plus_app_mb'], ' MB')} |"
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
        f"| Gateway idle, app asleep | {fmt(idle_mb['gateway_app_asleep'], ' MB')} |",
        f"| Gateway idle, app awake | {fmt(idle_mb['gateway_app_awake'], ' MB')} |",
        f"| Gateway + app, idle and awake | {fmt(idle_mb['gateway_plus_app_awake'], ' MB')} |",
    ]
    if "density" in r:
        den = r["density"]
        lines.append(f"| Gateway + {den['apps']} apps, all asleep | {fmt(den['asleep_mb'], ' MB')} |")
        lines.append(f"| Gateway + {den['apps']} apps, all awake | {fmt(den['awake_mb'], ' MB')} |")
    if "cold_start_ms" in r:
        c = r["cold_start_ms"]
        lines += [
            "",
            f"Cold start (app asleep to the first `echo` result, new session, {c['runs']} runs): "
            f"p50 {fmt(c['p50'], ' ms')}, p95 {fmt(c['p95'], ' ms')}.",
        ]
    lines += [
        "",
        "## Method",
        "",
        "- Latency: median of 300 `echo` calls in one session, after one warm-up call. "
        "Throughput: 8 sessions calling `echo` for 15 seconds.",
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
        "- Memory comes from `docker stats`, sampled about once a second. Idle is the median over 20 s "
        "without traffic; peak is the highest sample during a path's run.",
        f"- Density installs {r['density']['apps'] - 1 if 'density' in r else 0} more copies of the same app "
        "with a 10 s idle timeout.",
        "- Raw output is in `raw/`. Reproduce with `benches/run.sh` (see `benches/README.md`).",
        "",
    ]
    return "\n".join(lines)


def main():
    out = Path(sys.argv[1])
    result = build(out)
    (out / "results.json").write_text(json.dumps(result, indent=2) + "\n")
    md = markdown(result)
    (out / "results.md").write_text(md)
    print(md)


if __name__ == "__main__":
    main()
