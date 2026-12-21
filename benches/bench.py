#!/usr/bin/env python3
"""MCP load client, used unchanged against the server itself and Amoeba.

    bench.py warm URL TOKEN TOOL [--hub SERVICE]   # latency + throughput
    bench.py cold URL TOKEN TOOL [--hub SERVICE]   # one session, first call

TOKEN is "-" for none. With --hub, URL is Amoeba's /mcp/hub and TOOL is the
app's own tool name: each call goes through the hub's call_tool. Prints one
JSON line. Needs `pip install mcp==2.3.0` (run.sh installs it).
"""

import argparse
import asyncio
import json
import statistics
import time

import httpx2
from mcp import ClientSession
from mcp.client.streamable_http import streamable_http_client

LATENCY_CALLS = 300
SESSIONS = 8
LOAD_SECONDS = 15


def caller(tool, hub_service):
    """A coroutine that makes one echo call in an open session."""

    async def call(s):
        if hub_service:
            args = {"service": hub_service, "tool": tool, "arguments": {"message": "hi"}}
            result = await s.call_tool("call_tool", args)
        else:
            result = await s.call_tool(tool, {"message": "hi"})
        if result.is_error:
            raise RuntimeError(f"tool error: {result.content}")
        return result

    return call


async def session(url, headers, fn):
    # The SDK's default timeouts: a cold start may hold the first call.
    timeout = httpx2.Timeout(30, read=300)
    async with httpx2.AsyncClient(headers=headers, timeout=timeout) as client:
        async with streamable_http_client(url, http_client=client) as streams:
            async with ClientSession(streams[0], streams[1]) as s:
                await s.initialize()
                return await fn(s)


async def warm(url, headers, call):
    async def latency(s):
        await call(s)  # one warm-up call, not counted
        times = []
        for _ in range(LATENCY_CALLS):
            t0 = time.perf_counter()
            await call(s)
            times.append((time.perf_counter() - t0) * 1000)
        times.sort()
        return {
            "median_ms": round(statistics.median(times), 2),
            "p95_ms": round(times[int(len(times) * 0.95) - 1], 2),
            # Calls that completed; report.py checks it against LATENCY_CALLS.
            "latency_calls": len(times),
        }

    async def load(s, end):
        n = 0
        while time.perf_counter() < end:
            await call(s)
            n += 1
        return n

    result = await session(url, headers, latency)
    started = time.time()
    end = time.perf_counter() + LOAD_SECONDS
    counts = await asyncio.gather(
        *[session(url, headers, lambda s: load(s, end)) for _ in range(SESSIONS)]
    )
    result.update(
        calls_per_s=round(sum(counts) / LOAD_SECONDS, 1),
        load_started=started,
        load_ended=time.time(),
    )
    return result


async def cold(url, headers, call):
    t0 = time.perf_counter()
    await session(url, headers, call)
    return {"first_call_ms": round((time.perf_counter() - t0) * 1000, 1)}


def main():
    p = argparse.ArgumentParser()
    p.add_argument("mode", choices=["warm", "cold"])
    p.add_argument("url")
    p.add_argument("token")
    p.add_argument("tool")
    p.add_argument("--hub", metavar="SERVICE")
    a = p.parse_args()
    headers = {"Authorization": f"Bearer {a.token}"} if a.token != "-" else {}
    call = caller(a.tool, a.hub)
    run = warm if a.mode == "warm" else cold
    print(json.dumps(asyncio.run(run(a.url, headers, call))))


if __name__ == "__main__":
    main()
