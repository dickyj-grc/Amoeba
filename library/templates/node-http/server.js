// __APP_NAME__: a small HTTP API, Node built-ins only.
//
// GET /hello?name=Ada answers {"message": "Hello, Ada!"}; GET /healthz answers
// 200. Add routes in ROUTES.

import { createServer } from "node:http";

const ROUTES = {
  "/hello": (query) => {
    const who = (query.get("name") ?? "").trim() || "world";
    return [200, { message: `Hello, ${who}!` }];
  },
  "/healthz": () => [200, { status: "ok" }],
};

export function serve(port) {
  return createServer((req, res) => {
    const url = new URL(req.url, "http://localhost");
    const route = req.method === "GET" ? ROUTES[url.pathname] : undefined;
    const [status, body] = route ? route(url.searchParams) : [404, { error: "not found" }];
    res.writeHead(status, { "Content-Type": "application/json" });
    res.end(JSON.stringify(body));
  }).listen(port, "0.0.0.0");
}

if (import.meta.url === `file://${process.argv[1]}`) {
  const port = Number(process.env.PORT ?? 8080);
  serve(port).on("listening", () => console.log(`__APP_NAME__ listening on :${port}`));
}
