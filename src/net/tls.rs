//! Built-in HTTPS for a public domain: certificates from Let's Encrypt over
//! TLS-ALPN-01, so only port 443 must be reachable. Certificates and the ACME
//! account are cached on disk and reused across restarts.

use crate::config::settings::TlsSettings;
use axum::{
    Router,
    extract::{ConnectInfo, Request},
    http::{HeaderValue, Uri},
    response::Redirect,
};
use futures_util::StreamExt;
use hyper_util::{
    rt::{TokioExecutor, TokioIo},
    server::{conn::auto, graceful::GracefulShutdown},
    service::TowerToHyperService,
};
use rustls_acme::{AcmeConfig, caches::DirCache, is_tls_alpn_challenge};
use std::net::SocketAddr;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio_rustls::LazyConfigAcceptor;
use tower::ServiceExt;
use tracing::{debug, error, info, warn};

/// A client that opens a connection and never finishes the TLS handshake
/// must not hold a task forever.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// Installs ring as rustls's process-wide crypto provider. Several crates in
/// the tree enable rustls; naming one up front avoids a panic at first use.
pub fn install_crypto_provider() {
    // rustls 0.23.4x deprecates ring because it has no post-quantum key
    // exchange. aws-lc-rs has it but needs a C toolchain, which would end
    // the pure-Rust static musl builds; moving is a decision of its own.
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
}

/// Serves `app` over HTTPS on `listener` until `shutdown` flips to true,
/// then waits for open connections to finish. The caller bounds that wait.
// @lat: [[gateway#Gateway#Built-in HTTPS]]
pub async fn serve(
    listener: TcpListener,
    tls: TlsSettings,
    app: Router,
    mut shutdown: watch::Receiver<bool>,
) {
    if let Err(e) = private_dir(std::path::Path::new(&tls.acme_cache_dir)) {
        error!(
            "cannot prepare the certificate cache {}: {e}",
            tls.acme_cache_dir
        );
    }
    let mut state = AcmeConfig::new([tls.domain.clone()])
        .contact(tls.acme_email.iter().map(|e| format!("mailto:{e}")))
        .cache(DirCache::new(tls.acme_cache_dir.clone()))
        .directory_lets_encrypt(!tls.staging)
        .state();
    let challenge_config = state.challenge_rustls_config();
    let default_config = state.default_rustls_config();

    // Drives issuance and renewal; logs each event.
    let domain = tls.domain.clone();
    tokio::spawn(async move {
        while let Some(event) = state.next().await {
            match event {
                Ok(ok) => info!(domain = %domain, "🔒 certificate: {ok:?}"),
                Err(err) => error!(domain = %domain, "certificate: {err:?}"),
            }
        }
    });

    let graceful = GracefulShutdown::new();
    loop {
        let (tcp, peer) = tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok(pair) => pair,
                Err(e) => {
                    warn!("https accept failed: {e}");
                    continue;
                }
            },
            _ = shutdown.wait_for(|stop| *stop) => break,
        };

        let challenge_config = challenge_config.clone();
        let default_config = default_config.clone();
        let app = app.clone();
        let watcher = graceful.watcher();
        tokio::spawn(async move {
            let handshake = async {
                let start = LazyConfigAcceptor::new(Default::default(), tcp).await?;
                if is_tls_alpn_challenge(&start.client_hello()) {
                    debug!("answering a TLS-ALPN-01 challenge");
                    let mut tls = start.into_stream(challenge_config).await?;
                    let _ = tokio::io::AsyncWriteExt::shutdown(&mut tls).await;
                    return Ok::<_, std::io::Error>(None);
                }
                Ok(Some(start.into_stream(default_config).await?))
            };
            let stream = match tokio::time::timeout(HANDSHAKE_TIMEOUT, handshake).await {
                Ok(Ok(Some(stream))) => stream,
                Ok(Ok(None)) => return,
                Ok(Err(e)) => {
                    debug!(%peer, "tls handshake failed: {e}");
                    return;
                }
                Err(_) => {
                    debug!(%peer, "tls handshake timed out");
                    return;
                }
            };

            let service = app.map_request(move |mut req: Request<hyper::body::Incoming>| {
                mark_https(&mut req, peer);
                req
            });
            let builder = auto::Builder::new(TokioExecutor::new());
            let conn = builder.serve_connection_with_upgrades(
                TokioIo::new(stream),
                TowerToHyperService::new(service),
            );
            if let Err(e) = watcher.watch(conn.into_owned()).await {
                debug!(%peer, "https connection ended: {e}");
            }
        });
    }

    graceful.shutdown().await;
}

/// Creates the certificate cache readable by its owner only: it holds the
/// certificate's private key and the ACME account key, which rustls-acme
/// writes with the default umask.
// @lat: [[gateway#Gateway#Built-in HTTPS#Certificate cache]]
pub fn private_dir(dir: &std::path::Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// What the plain listener's `into_make_service_with_connect_info` gives a
/// request, plus `X-Forwarded-Proto: https`, which this listener is the
/// authority on; a value the client sent is replaced.
fn mark_https<B>(req: &mut Request<B>, peer: SocketAddr) {
    req.extensions_mut().insert(ConnectInfo(peer));
    req.headers_mut()
        .insert("x-forwarded-proto", HeaderValue::from_static("https"));
}

/// Plain HTTP on port 80 that sends every request to `https://<domain>`,
/// keeping the path and query. The domain comes from settings, never from
/// the request's `Host`, so it cannot be used as an open redirect.
// @lat: [[gateway#Gateway#Built-in HTTPS#Port 80 redirects]]
pub fn redirect_router(domain: String) -> Router {
    Router::new().fallback(move |uri: Uri| {
        let domain = domain.clone();
        async move { Redirect::permanent(&redirect_target(&domain, &uri)) }
    })
}

fn redirect_target(domain: &str, uri: &Uri) -> String {
    let path = uri.path_and_query().map_or("/", |p| p.as_str());
    format!("https://{domain}{path}")
}

#[cfg(test)]
mod tests {
    use super::*;

    // @lat: [[gateway#Gateway#Built-in HTTPS#Port 80 redirects]]
    #[test]
    fn redirects_keep_the_path_and_ignore_the_host() {
        let uri: Uri = "http://evil.example/mcp/hub?x=1".parse().unwrap();
        assert_eq!(
            redirect_target("mcp.example.com", &uri),
            "https://mcp.example.com/mcp/hub?x=1"
        );
        let bare: Uri = "/".parse().unwrap();
        assert_eq!(
            redirect_target("mcp.example.com", &bare),
            "https://mcp.example.com/"
        );
    }

    // @lat: [[gateway#Gateway#Built-in HTTPS#Certificate cache]]
    #[cfg(unix)]
    #[test]
    fn the_certificate_cache_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("acme");
        private_dir(&dir).unwrap();
        let mode = std::fs::metadata(&dir).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
    }

    #[test]
    fn https_requests_carry_the_peer_and_the_scheme() {
        let mut req = Request::builder()
            .header("x-forwarded-proto", "http")
            .body(())
            .unwrap();
        let peer: SocketAddr = "203.0.113.9:4000".parse().unwrap();
        mark_https(&mut req, peer);
        assert_eq!(req.headers()["x-forwarded-proto"], "https");
        assert_eq!(
            req.extensions().get::<ConnectInfo<SocketAddr>>().unwrap().0,
            peer
        );
    }
}
