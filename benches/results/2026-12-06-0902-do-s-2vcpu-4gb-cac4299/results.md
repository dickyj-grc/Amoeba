# Amoeba 0.1 benchmark

2026-12-06T09:05:47Z, commit `cac4299`, image `ghcr.io/dickyj-grc/amoeba:0.1`.
Host: 2 vCPU, 3915 MB, DO-Regular, Ubuntu 24.04.5 LTS, Docker 29.10.1.
Backend: `@modelcontextprotocol/server-everything` 2.4.1 over Streamable HTTP; client: Python `mcp` 2.3.0.

## Results

| Path | Ready in | Idle memory | Median call | Calls/s | Peak memory |
| --- | --- | --- | --- | --- | --- |
| Direct (no gateway) | – | – | 11.9 ms | 151.3 | – |
| Amoeba `/v1/everything/mcp` | 9.3 s | 1.8 MB | 13.29 ms | 123.3 | 3.5 MB |
| Amoeba `/mcp` | 9.3 s | 1.8 MB | 8.74 ms | 193.4 | 3.1 MB |
| Amoeba `/mcp/hub` | 9.3 s | 1.8 MB | 16.66 ms | 79.7 | 3.3 MB |

Memory is the gateway container alone; the app's own memory is listed below. Ready in runs from the quick-start one-liner on an empty host to the first working `echo` through the gateway, including installing the app.

### Compared with calling the server directly

Ratios hold across machines, unlike absolute numbers.

| Path | Median call | p95 call | Latency vs direct | Throughput vs direct | Peak, gateway + app |
| --- | --- | --- | --- | --- | --- |
| `/v1/everything/mcp` | 13.29 ms | 21.4 ms | 1.12× | 0.81× | 58.8 MB |
| `/mcp` | 8.74 ms | 16.34 ms | 0.73× | 1.28× | 65.9 MB |
| `/mcp/hub` | 16.66 ms | 24.79 ms | 1.4× | 0.53× | 204.8 MB |

This host's direct baseline: 11.9 ms and 151.3 calls/s (Geekflare's 2 vCPU / 4 GB droplet: 5.7 ms and 373 calls/s). The closer these are, the more directly the numbers above sit beside theirs.

### Scale to zero

| | Memory |
| --- | --- |
| Gateway idle, app asleep | 2.6 MB |
| Gateway idle, app awake | 1.8 MB |
| Gateway + app, idle and awake | 34.4 MB |
| Gateway + 21 apps, all asleep | 3.5 MB |
| Gateway + 21 apps, all awake | 819.5 MB |

Cold start (app asleep to the first `echo` result, new session, 10 runs): p50 1790.9 ms, p95 1981.3 ms.

## Method

- Latency: median of 300 `echo` calls in one session, after one warm-up call. Throughput: 8 sessions calling `echo` for 15 seconds.
- Paths: `/v1/everything/mcp` is the per-app proxy; `/mcp` is the one endpoint for all apps (tool `everything__echo`); `/mcp/hub` calls through its `call_tool` tool.
- `/mcp` answers in plain JSON and keeps one session on the app per caller. The server itself answers every call as an SSE stream, which the client parses more slowly, so `/mcp` can come out faster than calling the server directly: the difference is in the client, not less work at the gateway.
- `/mcp/hub` opens a new session on the app for every `call_tool` (initialize, initialized, then the call), and this server keeps each session, so the app's memory grows during the hub run.
- The app is installed as a package in the default sandbox. Rate limits are off (`AMOEBA_RATE_LIMIT_PER_MINUTE=0`), since the default 600 calls a minute per caller would cap the throughput runs.
- The server image is built on the host before timing starts, so "ready in" covers the gateway's download and start, the app install and the first call, but not the server image download.
- Memory comes from `docker stats`, sampled about once a second. Idle is the median over 20 s without traffic; peak is the highest sample during a path's run.
- Density installs 20 more copies of the same app with a 10 s idle timeout.
- Raw output is in `raw/`. Reproduce with `benches/run.sh` (see `benches/README.md`).
