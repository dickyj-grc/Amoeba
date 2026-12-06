//! One place that decides whether Amoeba may fetch a URL someone else chose.
//!
//! A URL from a client, a manifest or a request can point the gateway at its
//! own network: `http://169.254.169.254/` (cloud metadata), `http://10.0.0.5/`
//! (an internal service), `http://localhost:2375/` (the Docker socket over
//! TCP). [`fetch`] refuses those: HTTPS only, every resolved address public,
//! the connection pinned to the address that was checked (so a DNS answer
//! that changes between the check and the connection cannot slip through),
//! no redirects, no proxy, a timeout and a size cap.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

/// Limits for one guarded fetch.
#[derive(Debug, Clone)]
pub struct Limits {
    pub timeout: Duration,
    pub max_bytes: usize,
    /// When non-empty, the host must be one of these or a subdomain of one.
    pub allowed_hosts: Vec<String>,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(5),
            max_bytes: 64 * 1024,
            allowed_hosts: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GuardError {
    /// The URL itself is unacceptable (scheme, shape, host list).
    Url(String),
    /// The host resolves to an address Amoeba must not reach.
    PrivateAddress(String),
    /// Resolving or fetching failed.
    Fetch(String),
    TooLarge,
}

impl std::fmt::Display for GuardError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            GuardError::Url(m) => write!(f, "{m}"),
            GuardError::PrivateAddress(m) => write!(f, "{m}"),
            GuardError::Fetch(m) => write!(f, "{m}"),
            GuardError::TooLarge => write!(f, "the response is larger than allowed"),
        }
    }
}

impl std::error::Error for GuardError {}

/// Whether `ip` is on the public internet: not loopback, private, link-local,
/// carrier-grade NAT, multicast, documentation, benchmarking, reserved or
/// unspecified, including IPv4 addresses written as IPv6.
pub fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_public_v4(v4),
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_public_v4(v4);
            }
            is_public_v6(v6)
        }
    }
}

fn is_public_v4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    !(ip.is_unspecified()
        || ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_multicast()
        || ip.is_documentation()
        || a == 0
        // 100.64.0.0/10, carrier-grade NAT (also Tailscale).
        || (a == 100 && (64..128).contains(&b))
        // 192.0.0.0/24, IETF protocol assignments.
        || (a == 192 && b == 0 && c == 0)
        // 198.18.0.0/15, benchmarking.
        || (a == 198 && (b == 18 || b == 19))
        // 240.0.0.0/4, reserved.
        || a >= 240)
}

fn is_public_v6(ip: Ipv6Addr) -> bool {
    let first = ip.segments()[0];
    !(ip.is_unspecified()
        || ip.is_loopback()
        || ip.is_multicast()
        // fc00::/7, unique local.
        || (first & 0xfe00) == 0xfc00
        // fe80::/10, link-local.
        || (first & 0xffc0) == 0xfe80
        // 2001:db8::/32, documentation.
        || (first == 0x2001 && ip.segments()[1] == 0x0db8)
        // 64:ff9b::/96 NAT64 can reach IPv4 private ranges.
        || (first == 0x0064 && ip.segments()[1] == 0xff9b)
        // ::ffff:0:0/96 handled by the caller; ::/96 IPv4-compatible.
        || ip.to_ipv4().is_some_and(|v4| !is_public_v4(v4)))
}

/// Whether `host` is one of `allowed` or a subdomain of one.
pub fn host_allowed(host: &str, allowed: &[String]) -> bool {
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    allowed.iter().any(|a| {
        let a = a.trim_end_matches('.').to_ascii_lowercase();
        host == a || host.ends_with(&format!(".{a}"))
    })
}

/// Parses `raw` and checks its shape: HTTPS, a host, no credentials, no
/// fragment, and (when given) a host on the allow list.
pub fn check_url(raw: &str, limits: &Limits) -> Result<reqwest::Url, GuardError> {
    let url = reqwest::Url::parse(raw).map_err(|e| GuardError::Url(format!("not a URL: {e}")))?;
    if url.scheme() != "https" {
        return Err(GuardError::Url("only https URLs are allowed".into()));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(GuardError::Url(
            "URLs with credentials are not allowed".into(),
        ));
    }
    if url.fragment().is_some() {
        return Err(GuardError::Url(
            "URLs with a fragment are not allowed".into(),
        ));
    }
    let host = url
        .host_str()
        .ok_or_else(|| GuardError::Url("the URL has no host".into()))?;
    if !limits.allowed_hosts.is_empty() && !host_allowed(host, &limits.allowed_hosts) {
        return Err(GuardError::Url(format!(
            "host '{host}' is not on the allow list"
        )));
    }
    Ok(url)
}

/// Resolves the URL's host and returns one address to connect to, refusing
/// the URL when any resolved address is not public.
pub async fn resolve_public(url: &reqwest::Url) -> Result<SocketAddr, GuardError> {
    let port = url.port_or_known_default().unwrap_or(443);
    let addrs: Vec<SocketAddr> = match url.host() {
        Some(url::Host::Ipv4(ip)) => vec![SocketAddr::new(IpAddr::V4(ip), port)],
        Some(url::Host::Ipv6(ip)) => vec![SocketAddr::new(IpAddr::V6(ip), port)],
        Some(url::Host::Domain(name)) => tokio::time::timeout(
            Duration::from_secs(3),
            tokio::net::lookup_host((name, port)),
        )
        .await
        .map_err(|_| GuardError::Fetch(format!("resolving '{name}' timed out")))?
        .map_err(|e| GuardError::Fetch(format!("could not resolve '{name}': {e}")))?
        .collect(),
        None => return Err(GuardError::Url("the URL has no host".into())),
    };
    if addrs.is_empty() {
        return Err(GuardError::Fetch("the host has no addresses".into()));
    }
    if let Some(bad) = addrs.iter().find(|a| !is_public_ip(a.ip())) {
        return Err(GuardError::PrivateAddress(format!(
            "the host resolves to {}, which is not a public address",
            bad.ip()
        )));
    }
    Ok(addrs[0])
}

/// Hosts an operator allows even though they resolve to private addresses,
/// e.g. an internal Git server: `AMOEBA_PRIVATE_HOSTS_ALLOWED=git.corp.local`.
pub fn operator_allowed_private_hosts() -> Vec<String> {
    std::env::var("AMOEBA_PRIVATE_HOSTS_ALLOWED")
        .unwrap_or_default()
        .split(',')
        .map(|h| h.trim().to_ascii_lowercase())
        .filter(|h| !h.is_empty())
        .collect()
}

/// For tools that make their own connection (git): the checked URL and
/// `git -c` options that pin the connection to the address that was checked
/// and turn off redirects. A host on [`operator_allowed_private_hosts`] skips
/// the address check but is still pinned.
pub async fn git_pinning_args(raw: &str) -> Result<Vec<String>, GuardError> {
    let url = check_url(raw, &Limits::default())?;
    let host = url.host_str().unwrap_or_default().to_string();
    let addr = if host_allowed(&host, &operator_allowed_private_hosts()) {
        let port = url.port_or_known_default().unwrap_or(443);
        tokio::net::lookup_host((host.as_str(), port))
            .await
            .map_err(|e| GuardError::Fetch(format!("could not resolve '{host}': {e}")))?
            .next()
            .ok_or_else(|| GuardError::Fetch("the host has no addresses".into()))?
    } else {
        resolve_public(&url).await?
    };
    let ip = match addr.ip() {
        IpAddr::V4(v4) => v4.to_string(),
        IpAddr::V6(v6) => format!("[{v6}]"),
    };
    let bare_host = host.trim_start_matches('[').trim_end_matches(']');
    Ok(vec![
        "-c".into(),
        "http.followRedirects=false".into(),
        "-c".into(),
        format!("http.curloptResolve={bare_host}:{}:{ip}", addr.port()),
        "-c".into(),
        "protocol.allow=never".into(),
        "-c".into(),
        "protocol.https.allow=always".into(),
    ])
}

/// A client that connects to `host` only at `addr`, the address that was
/// checked, and never resolves it again: a DNS answer that changes between
/// the check and the connection cannot move it.
pub fn pinned_client(
    host: &str,
    addr: SocketAddr,
    limits: &Limits,
) -> Result<reqwest::Client, GuardError> {
    reqwest::Client::builder()
        .https_only(true)
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(limits.timeout)
        .connect_timeout(limits.timeout)
        .resolve(host, addr)
        .build()
        .map_err(|e| GuardError::Fetch(e.to_string()))
}

/// Fetches `raw` with every check above and returns the body.
pub async fn fetch(raw: &str, limits: &Limits) -> Result<Vec<u8>, GuardError> {
    let url = check_url(raw, limits)?;
    let addr = resolve_public(&url).await?;
    let host = url.host_str().unwrap_or_default().to_string();
    let client = pinned_client(&host, addr, limits)?;
    let mut response = client
        .get(url)
        .header(reqwest::header::ACCEPT, "application/json")
        .send()
        .await
        .map_err(|e| GuardError::Fetch(format!("fetch failed: {e}")))?;
    if !response.status().is_success() {
        return Err(GuardError::Fetch(format!(
            "the server answered {}",
            response.status()
        )));
    }
    if response
        .content_length()
        .is_some_and(|len| len as usize > limits.max_bytes)
    {
        return Err(GuardError::TooLarge);
    }
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|e| GuardError::Fetch(format!("reading the response failed: {e}")))?
    {
        if body.len() + chunk.len() > limits.max_bytes {
            return Err(GuardError::TooLarge);
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

#[cfg(test)]
mod tests {
    use super::*;

    // @lat: [[security#URL guard#Private addresses are refused]]
    #[test]
    fn classifies_private_and_public_addresses() {
        for private in [
            "127.0.0.1",
            "10.1.2.3",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.169.254",
            "100.100.100.100",
            "0.0.0.0",
            "::1",
            "fd00::1",
            "fe80::1",
            "::ffff:10.0.0.1",
            "::ffff:127.0.0.1",
            "64:ff9b::a00:1",
        ] {
            assert!(!is_public_ip(private.parse().unwrap()), "{private}");
        }
        for public in ["1.1.1.1", "8.8.8.8", "2606:4700:4700::1111"] {
            assert!(is_public_ip(public.parse().unwrap()), "{public}");
        }
    }

    #[test]
    fn checks_the_url_shape_and_host_list() {
        let limits = Limits::default();
        assert!(check_url("http://example.com/x", &limits).is_err());
        assert!(check_url("https://user:pw@example.com/x", &limits).is_err());
        assert!(check_url("https://example.com/x#frag", &limits).is_err());
        assert!(check_url("https://example.com/x", &limits).is_ok());

        let limits = Limits {
            allowed_hosts: vec!["claude.ai".into()],
            ..Limits::default()
        };
        assert!(check_url("https://claude.ai/x", &limits).is_ok());
        assert!(check_url("https://api.claude.ai/x", &limits).is_ok());
        assert!(check_url("https://evilclaude.ai/x", &limits).is_err());
    }

    // @lat: [[security#URL guard#Git sources are pinned]]
    #[tokio::test]
    async fn git_urls_get_pinned_or_refused() {
        assert!(
            git_pinning_args("https://10.0.0.5/acme/api.git")
                .await
                .is_err()
        );
        assert!(git_pinning_args("file:///etc").await.is_err());
        let args = git_pinning_args("https://1.1.1.1/acme/api.git")
            .await
            .unwrap();
        assert!(args.contains(&"http.curloptResolve=1.1.1.1:443:1.1.1.1".to_string()));
        assert!(args.contains(&"http.followRedirects=false".to_string()));
    }

    #[tokio::test]
    async fn refuses_loopback_before_connecting() {
        let err = fetch("https://127.0.0.1/client.json", &Limits::default())
            .await
            .unwrap_err();
        assert!(matches!(err, GuardError::PrivateAddress(_)), "{err:?}");
        let err = fetch("https://[::1]/client.json", &Limits::default())
            .await
            .unwrap_err();
        assert!(matches!(err, GuardError::PrivateAddress(_)), "{err:?}");
    }
}
