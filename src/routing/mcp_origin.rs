//! `Origin` checks for the gateway's own MCP servers (`/mcp`, `/mcp/hub`).
//!
//! The MCP transport spec says a server MUST validate `Origin` and answer 403
//! when it is present and not trusted, against DNS rebinding. Native and
//! server-side clients (Claude Desktop, Claude Code, ChatGPT and Claude
//! connectors) send no `Origin`, so they are never affected. A browser page
//! is trusted only from a loopback origin or from the gateway's fixed public
//! origin (`oauth.public_url`, which a domain also sets). A `Host`-derived
//! origin is not trusted: under DNS rebinding the attacker controls it.

use axum::{
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};

/// `None` when the request may go on, else the 403 to send.
pub fn reject_untrusted(headers: &HeaderMap, public_origin: Option<&str>) -> Option<Response> {
    let origin = headers.get(header::ORIGIN)?;
    let trusted = origin
        .to_str()
        .is_ok_and(|o| origin_trusted(o, public_origin));
    (!trusted).then(|| (StatusCode::FORBIDDEN, "origin not allowed").into_response())
}

fn origin_trusted(origin: &str, public_origin: Option<&str>) -> bool {
    let origin = origin.trim().trim_end_matches('/');
    if public_origin.is_some_and(|p| p.trim_end_matches('/').eq_ignore_ascii_case(origin)) {
        return true;
    }
    let Some(rest) = origin
        .strip_prefix("http://")
        .or_else(|| origin.strip_prefix("https://"))
    else {
        return false;
    };
    // Host without the port; IPv6 literals keep their brackets.
    let host = if rest.starts_with('[') {
        rest.split_inclusive(']').next().unwrap_or(rest)
    } else {
        rest.split(':').next().unwrap_or(rest)
    };
    matches!(
        host.to_ascii_lowercase().as_str(),
        "localhost" | "127.0.0.1" | "[::1]"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    fn with_origin(origin: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(header::ORIGIN, HeaderValue::from_str(origin).unwrap());
        headers
    }

    // @lat: [[gateway#MCP Origin check]]
    #[test]
    fn rejects_foreign_origins_and_keeps_clients_without_one() {
        // Native and server-side clients send no Origin.
        assert!(reject_untrusted(&HeaderMap::new(), None).is_none());
        // DNS rebinding: Host and Origin both name the attacker's domain.
        let mut evil = with_origin("http://evil.example.com");
        evil.insert(header::HOST, HeaderValue::from_static("evil.example.com"));
        let response = reject_untrusted(&evil, None).expect("rejected");
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert!(reject_untrusted(&evil, Some("https://gw.example.com")).is_some());
        // Loopback pages and the configured public origin are trusted.
        for ok in [
            "http://localhost:6274",
            "http://127.0.0.1:18065",
            "https://[::1]:8443",
            "http://LOCALHOST",
        ] {
            assert!(reject_untrusted(&with_origin(ok), None).is_none(), "{ok}");
        }
        assert!(
            reject_untrusted(
                &with_origin("https://gw.example.com"),
                Some("https://gw.example.com")
            )
            .is_none()
        );
        // Look-alikes are not loopback.
        for bad in [
            "http://localhost.evil.com",
            "http://127.0.0.1.evil.com",
            "null",
        ] {
            assert!(reject_untrusted(&with_origin(bad), None).is_some(), "{bad}");
        }
    }
}
