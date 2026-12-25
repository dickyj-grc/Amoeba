// Starts the server on a free port and talks MCP to it: npm test
import { test, before, after } from "node:test";
import assert from "node:assert/strict";
import { once } from "node:events";
import { serve } from "./server.js";

let server;
let base;

before(async () => {
  server = serve(0);
  await once(server, "listening");
  base = `http://127.0.0.1:${server.address().port}`;
});

after(() => server.close());

async function rpc(method, params = {}, id = 1) {
  const body = { jsonrpc: "2.0", method, params };
  if (id !== null) body.id = id;
  const res = await fetch(`${base}/mcp`, {
    method: "POST",
    headers: { "Content-Type": "application/json", Accept: "application/json, text/event-stream" },
    body: JSON.stringify(body),
  });
  const text = await res.text();
  return { status: res.status, reply: text ? JSON.parse(text) : null };
}

test("initialize", async () => {
  const { status, reply } = await rpc("initialize", { protocolVersion: "2025-06-18", capabilities: {} });
  assert.equal(status, 200);
  assert.equal(reply.result.protocolVersion, "2025-06-18");
  assert.ok(reply.result.capabilities.tools);
});

test("a notification is accepted", async () => {
  const { status, reply } = await rpc("notifications/initialized", {}, null);
  assert.equal(status, 202);
  assert.equal(reply, null);
});

test("lists and calls hello", async () => {
  const listed = await rpc("tools/list");
  assert.deepEqual(listed.reply.result.tools.map((t) => t.name), ["hello"]);
  const called = await rpc("tools/call", { name: "hello", arguments: { name: "Ada" } });
  assert.equal(called.reply.result.content[0].text, "Hello, Ada!");
  assert.equal(called.reply.result.isError, false);
});

test("unknown method", async () => {
  const { reply } = await rpc("nope");
  assert.equal(reply.error.code, -32601);
});

test("healthz", async () => {
  const res = await fetch(`${base}/healthz`);
  assert.equal(res.status, 200);
});
