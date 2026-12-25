//! __APP_NAME__: an MCP server over streamable HTTP, on the standard library
//! and serde_json.
//!
//! POST /mcp takes one JSON-RPC message and answers with JSON (no sessions, no
//! server-sent events), which is all a scale-to-zero tool needs. GET /healthz
//! answers 200. Add tools to `tools()` and an arm to `call_tool`.

use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};

const PROTOCOL_VERSIONS: [&str; 3] = ["2025-11-25", "2025-06-18", "2025-03-26"];

fn tools() -> Value {
    json!([{
        "name": "hello",
        "description": "Say hello to someone by name.",
        "inputSchema": {
            "type": "object",
            "properties": {"name": {"type": "string", "description": "Who to greet."}},
            "required": ["name"]
        }
    }])
}

/// Runs a tool: its text, and whether it failed.
fn call_tool(name: &str, args: &Value) -> (String, bool) {
    match name {
        "hello" => {
            let who = args["name"].as_str().unwrap_or("").trim();
            let who = if who.is_empty() { "world" } else { who };
            (format!("Hello, {who}!"), false)
        }
        other => (format!("Unknown tool: {other}"), true),
    }
}

/// Answers one JSON-RPC message; `None` for a notification.
pub fn handle(message: &Value) -> Option<Value> {
    let id = message.get("id").filter(|id| !id.is_null())?.clone();
    let method = message["method"].as_str().unwrap_or("");
    let params = &message["params"];
    let result = match method {
        "initialize" => {
            let asked = params["protocolVersion"].as_str().unwrap_or("");
            let version = if PROTOCOL_VERSIONS.contains(&asked) {
                asked
            } else {
                PROTOCOL_VERSIONS[0]
            };
            json!({
                "protocolVersion": version,
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "__APP_NAME__", "version": "0.1.0"}
            })
        }
        "ping" => json!({}),
        "tools/list" => json!({"tools": tools()}),
        "tools/call" => {
            let (text, is_error) =
                call_tool(params["name"].as_str().unwrap_or(""), &params["arguments"]);
            json!({"content": [{"type": "text", "text": text}], "isError": is_error})
        }
        other => {
            return Some(json!({
                "jsonrpc": "2.0", "id": id,
                "error": {"code": -32601, "message": format!("Method not found: {other}")}
            }));
        }
    };
    Some(json!({"jsonrpc": "2.0", "id": id, "result": result}))
}

fn route(method: &str, path: &str, body: &[u8]) -> (u16, Option<Value>) {
    match (method, path) {
        ("GET", "/healthz") => (200, Some(json!({"status": "ok"}))),
        ("POST", "/mcp") => match serde_json::from_slice::<Value>(body) {
            Ok(message) if message.is_object() => match handle(&message) {
                Some(reply) => (200, Some(reply)),
                None => (202, None),
            },
            Ok(_) => (
                400,
                Some(json!({"jsonrpc": "2.0", "id": null,
                    "error": {"code": -32600, "message": "Invalid request"}})),
            ),
            Err(_) => (
                400,
                Some(json!({"jsonrpc": "2.0", "id": null,
                    "error": {"code": -32700, "message": "Parse error"}})),
            ),
        },
        (_, "/mcp") => (405, Some(json!({"error": "use POST"}))),
        _ => (404, Some(json!({"error": "not found"}))),
    }
}

fn answer(stream: TcpStream) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    let mut parts = line.split_whitespace();
    let (method, path) = (
        parts.next().unwrap_or("").to_string(),
        parts.next().unwrap_or("").to_string(),
    );
    let mut length = 0usize;
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header)? == 0 || header.trim().is_empty() {
            break;
        }
        if let Some((k, v)) = header.split_once(':')
            && k.eq_ignore_ascii_case("content-length")
        {
            length = v.trim().parse().unwrap_or(0);
        }
    }
    let mut body = vec![0; length.min(1 << 20)];
    reader.read_exact(&mut body)?;
    let (status, reply) = route(&method, &path, &body);
    let data = reply.map(|r| r.to_string()).unwrap_or_default();
    let mut out = stream;
    write!(
        out,
        "HTTP/1.1 {status} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{data}",
        if status < 300 { "OK" } else { "Error" },
        data.len()
    )
}

/// Serves connections one thread each, until the listener closes.
pub fn serve(listener: TcpListener) {
    for stream in listener.incoming().flatten() {
        std::thread::spawn(move || {
            let _ = answer(stream);
        });
    }
}

fn main() {
    let port = std::env::var("PORT").unwrap_or_else(|_| "8080".into());
    let listener = TcpListener::bind(format!("0.0.0.0:{port}")).expect("bind");
    println!("__APP_NAME__ listening on :{port}");
    serve(listener);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Starts the server on a free port and sends one request.
    fn request(method: &str, path: &str, body: &str) -> (u16, String) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || serve(listener));
        let mut stream = TcpStream::connect(addr).unwrap();
        write!(
            stream,
            "{method} {path} HTTP/1.1\r\nHost: x\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
        let mut raw = String::new();
        stream.read_to_string(&mut raw).unwrap();
        let status = raw[9..12].parse().unwrap();
        let body = raw.split_once("\r\n\r\n").unwrap().1.to_string();
        (status, body)
    }

    fn rpc(method: &str, params: Value) -> Value {
        let (status, body) = request(
            "POST",
            "/mcp",
            &json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}).to_string(),
        );
        assert_eq!(status, 200);
        serde_json::from_str(&body).unwrap()
    }

    #[test]
    fn initialize() {
        let reply = rpc("initialize", json!({"protocolVersion": "2025-06-18"}));
        assert_eq!(reply["result"]["protocolVersion"], "2025-06-18");
        assert!(reply["result"]["capabilities"]["tools"].is_object());
    }

    #[test]
    fn notification_is_accepted() {
        let (status, body) = request(
            "POST",
            "/mcp",
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
        );
        assert_eq!((status, body.as_str()), (202, ""));
    }

    #[test]
    fn lists_and_calls_hello() {
        let listed = rpc("tools/list", json!({}));
        assert_eq!(listed["result"]["tools"][0]["name"], "hello");
        let called = rpc(
            "tools/call",
            json!({"name": "hello", "arguments": {"name": "Ada"}}),
        );
        assert_eq!(called["result"]["content"][0]["text"], "Hello, Ada!");
        assert_eq!(called["result"]["isError"], false);
    }

    #[test]
    fn unknown_method() {
        assert_eq!(rpc("nope", json!({}))["error"]["code"], -32601);
    }

    #[test]
    fn healthz() {
        assert_eq!(request("GET", "/healthz", "").0, 200);
    }
}
