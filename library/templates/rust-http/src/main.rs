//! __APP_NAME__: a small HTTP API, on the standard library and serde_json.
//!
//! GET /hello?name=Ada answers {"message": "Hello, Ada!"}; GET /healthz
//! answers 200. Add routes in `route`.

use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};

/// The value of `key` in a query string, percent-decoded (`+` is a space).
fn query_value(query: &str, key: &str) -> Option<String> {
    query.split('&').find_map(|pair| {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        (k == key).then(|| decode(v))
    })
}

fn decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
                match u8::from_str_radix(hex, 16) {
                    Ok(b) => {
                        out.push(b);
                        i += 2;
                    }
                    Err(_) => out.push(b'%'),
                }
            }
            b => out.push(b),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn route(method: &str, target: &str) -> (u16, Value) {
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    match (method, path) {
        ("GET", "/hello") => {
            let who = query_value(query, "name").unwrap_or_default();
            let who = who.trim();
            let who = if who.is_empty() { "world" } else { who };
            (200, json!({"message": format!("Hello, {who}!")}))
        }
        ("GET", "/healthz") => (200, json!({"status": "ok"})),
        _ => (404, json!({"error": "not found"})),
    }
}

fn answer(stream: TcpStream) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    // Headers are not used; read them so the client sees a clean close.
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header)? == 0 || header.trim().is_empty() {
            break;
        }
    }
    let mut parts = line.split_whitespace();
    let (status, body) = route(parts.next().unwrap_or(""), parts.next().unwrap_or(""));
    let data = body.to_string();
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
    use std::io::Read;

    /// Starts the server on a free port and sends one GET.
    fn get(path: &str) -> (u16, Value) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || serve(listener));
        let mut stream = TcpStream::connect(addr).unwrap();
        write!(stream, "GET {path} HTTP/1.1\r\nHost: x\r\n\r\n").unwrap();
        let mut raw = String::new();
        stream.read_to_string(&mut raw).unwrap();
        let status = raw[9..12].parse().unwrap();
        let body = raw.split_once("\r\n\r\n").unwrap().1;
        (status, serde_json::from_str(body).unwrap())
    }

    #[test]
    fn hello() {
        assert_eq!(
            get("/hello?name=Ada%20L"),
            (200, json!({"message": "Hello, Ada L!"}))
        );
    }

    #[test]
    fn hello_without_a_name() {
        assert_eq!(get("/hello"), (200, json!({"message": "Hello, world!"})));
    }

    #[test]
    fn healthz() {
        assert_eq!(get("/healthz").0, 200);
    }

    #[test]
    fn unknown_path() {
        assert_eq!(get("/nope").0, 404);
    }
}
