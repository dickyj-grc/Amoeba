// Starts the server on a free port and calls it: npm test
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

async function get(path) {
  const res = await fetch(base + path);
  return [res.status, await res.json()];
}

test("hello", async () => {
  assert.deepEqual(await get("/hello?name=Ada"), [200, { message: "Hello, Ada!" }]);
});

test("hello without a name", async () => {
  assert.deepEqual(await get("/hello"), [200, { message: "Hello, world!" }]);
});

test("healthz", async () => {
  assert.equal((await get("/healthz"))[0], 200);
});

test("unknown path", async () => {
  assert.equal((await get("/nope"))[0], 404);
});
