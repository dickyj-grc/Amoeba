// A tiny reverse proxy that adds `Authorization: Bearer <token>` to every
// request. The conformance suite has no option for auth headers, and
// Amoeba's /mcp and /mcp/hub require a token.
//
//   node scripts/conformance/auth-proxy.mjs <listen-port> <target-origin> <token-file>
//
// Everything else passes through unchanged, Host and Origin included, so the
// suite's DNS-rebinding checks still reach the gateway as sent.
import http from "node:http";
import { readFileSync } from "node:fs";

const [port, target, tokenFile] = process.argv.slice(2);
if (!port || !target || !tokenFile) {
  console.error("usage: auth-proxy.mjs <listen-port> <target-origin> <token-file>");
  process.exit(2);
}
const token = readFileSync(tokenFile, "utf8").trim();
const upstream = new URL(target);

http
  .createServer((req, res) => {
    const headers = { ...req.headers, authorization: `Bearer ${token}` };
    const out = http.request(
      { hostname: upstream.hostname, port: upstream.port, path: req.url, method: req.method, headers },
      (reply) => {
        res.writeHead(reply.statusCode, reply.headers);
        reply.pipe(res);
      },
    );
    out.on("error", (err) => {
      res.writeHead(502, { "content-type": "text/plain" });
      res.end(`proxy error: ${err.message}`);
    });
    req.pipe(out);
  })
  .listen(Number(port), "127.0.0.1", () => {
    console.log(`auth proxy on http://127.0.0.1:${port} -> ${upstream.origin}`);
  });
