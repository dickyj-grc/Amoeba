// __APP_NAME__: an MCP server over streamable HTTP, Node built-ins only.
//
// POST /mcp takes one JSON-RPC message and answers with JSON (no sessions, no
// server-sent events), which is all a scale-to-zero tool needs. GET /healthz
// answers 200. Add tools to TOOLS and a case to callTool.

import { createServer } from "node:http";

const SERVER_INFO = { name: "__APP_NAME__", version: "0.1.0" };
const PROTOCOL_VERSIONS = ["2025-11-25", "2025-06-18", "2025-03-26"];

export const TOOLS = [
  {
    name: "hello",
    description: "Say hello to someone by name.",
    inputSchema: {
      type: "object",
      properties: { name: { type: "string", description: "Who to greet." } },
      required: ["name"],
    },
  },
];

function callTool(name, args) {
  if (name === "hello") {
    const who = String(args.name ?? "").trim() || "world";
    return { text: `Hello, ${who}!`, isError: false };
  }
  return { text: `Unknown tool: ${name}`, isError: true };
}

/** Answers one JSON-RPC message; null for a notification. */
export function handle(message) {
  const { id, method } = message;
  const params = message.params ?? {};
  if (id === undefined || id === null) return null;
  let result;
  switch (method) {
    case "initialize": {
      const asked = params.protocolVersion;
      result = {
        protocolVersion: PROTOCOL_VERSIONS.includes(asked) ? asked : PROTOCOL_VERSIONS[0],
        capabilities: { tools: {} },
        serverInfo: SERVER_INFO,
      };
      break;
    }
    case "ping":
      result = {};
      break;
    case "tools/list":
      result = { tools: TOOLS };
      break;
    case "tools/call": {
      const { text, isError } = callTool(params.name, params.arguments ?? {});
      result = { content: [{ type: "text", text }], isError };
      break;
    }
    default:
      return { jsonrpc: "2.0", id, error: { code: -32601, message: `Method not found: ${method}` } };
  }
  return { jsonrpc: "2.0", id, result };
}

function send(res, status, body) {
  const data = body === undefined ? "" : JSON.stringify(body);
  res.writeHead(status, body === undefined ? {} : { "Content-Type": "application/json" });
  res.end(data);
}

export function serve(port) {
  return createServer((req, res) => {
    if (req.method === "GET" && req.url === "/healthz") return send(res, 200, { status: "ok" });
    if (req.url !== "/mcp") return send(res, 404, { error: "not found" });
    if (req.method !== "POST") return send(res, 405, { error: "use POST" });
    let raw = "";
    req.on("data", (chunk) => (raw += chunk));
    req.on("end", () => {
      let message;
      try {
        message = JSON.parse(raw);
      } catch {
        return send(res, 400, { jsonrpc: "2.0", id: null, error: { code: -32700, message: "Parse error" } });
      }
      if (message === null || typeof message !== "object" || Array.isArray(message)) {
        return send(res, 400, { jsonrpc: "2.0", id: null, error: { code: -32600, message: "Invalid request" } });
      }
      const reply = handle(message);
      return reply === null ? send(res, 202) : send(res, 200, reply);
    });
  }).listen(port, "0.0.0.0");
}

if (import.meta.url === `file://${process.argv[1]}`) {
  const port = Number(process.env.PORT ?? 8080);
  serve(port).on("listening", () => console.log(`__APP_NAME__ listening on :${port}`));
}
