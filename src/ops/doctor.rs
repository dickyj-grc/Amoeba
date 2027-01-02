//! `amoeba-admin doctor`: checks a gateway's setup the way a reviewer would,
//! without starting it: config, signing secret, file permissions, Docker
//! access and version, and the HTTPS certificate cache.

use crate::config::settings::{AUTH_MODE_LOCAL_JWT, AmoebaConfig, TlsSettings};
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Ok,
    Warn,
    Fail,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Finding {
    pub level: Level,
    pub check: &'static str,
    pub detail: String,
}

fn finding(level: Level, check: &'static str, detail: impl Into<String>) -> Finding {
    Finding {
        level,
        check,
        detail: detail.into(),
    }
}

/// Reads one environment variable.
pub type EnvLookup = Box<dyn Fn(&str) -> Option<String>>;

/// Where the checks look: the state directory and the environment the
/// gateway runs with.
pub struct Setup {
    pub state_dir: PathBuf,
    pub config_path: PathBuf,
    pub env: EnvLookup,
    pub docker_socket: PathBuf,
}

impl Setup {
    /// The gateway's defaults: `/etc/amoeba`, `AMOEBA_CONFIG`, the process
    /// environment and `/var/run/docker.sock`.
    pub fn from_env(state_dir: PathBuf) -> Self {
        let config_path = std::env::var("AMOEBA_CONFIG")
            .map(PathBuf::from)
            .unwrap_or_else(|_| state_dir.join("config.toml"));
        Self {
            state_dir,
            config_path,
            env: Box::new(|k| std::env::var(k).ok()),
            docker_socket: PathBuf::from("/var/run/docker.sock"),
        }
    }
}

/// Runs every check that needs no network; `docker` adds the Docker Engine
/// check, which runs the `docker` CLI.
// @lat: [[ops#Doctor]]
pub fn run(setup: &Setup, docker: bool) -> Vec<Finding> {
    let mut out = Vec::new();
    let config = config_check(setup, &mut out);
    secret_check(setup, config.as_ref(), &mut out);
    out.push(permissions_check(&setup.state_dir));
    out.push(saved_keys_check(setup));
    out.push(socket_check(setup));
    if docker {
        out.push(docker_version_check());
    }
    let tls = config
        .as_ref()
        .and_then(|c| c.server.tls.clone())
        .or_else(|| TlsSettings::from_env(|k| (setup.env)(k)));
    if let Some(tls) = tls {
        out.push(certificate_check(
            &tls,
            crate::lifecycle::container::now_unix() as i64,
        ));
    }
    out
}

fn config_check(setup: &Setup, out: &mut Vec<Finding>) -> Option<AmoebaConfig> {
    if !setup.config_path.is_file() {
        out.push(finding(
            Level::Ok,
            "config",
            format!(
                "no {}; the gateway uses environment defaults (quick start)",
                setup.config_path.display()
            ),
        ));
        return None;
    }
    match AmoebaConfig::load(&setup.config_path.to_string_lossy()) {
        Ok(config) => {
            out.push(finding(
                Level::Ok,
                "config",
                format!("{} is valid", setup.config_path.display()),
            ));
            Some(config)
        }
        Err(e) => {
            out.push(finding(Level::Fail, "config", e));
            None
        }
    }
}

/// HMAC secrets shorter than 32 bytes can be brute-forced offline from any
/// token a user holds.
fn secret_check(setup: &Setup, config: Option<&AmoebaConfig>, out: &mut Vec<Finding>) {
    let secret = match config {
        Some(c) if c.auth.mode != AUTH_MODE_LOCAL_JWT => return,
        Some(c) => c.auth.resolve_jwt_secret(),
        None => (setup.env)("AMOEBA_LOCAL_JWT_SECRET")
            .map(String::into_bytes)
            .or_else(|| {
                std::fs::read_to_string(setup.state_dir.join("jwt_secret"))
                    .ok()
                    .map(|s| s.trim().as_bytes().to_vec())
            })
            .ok_or_else(|| {
                "no signing secret: set AMOEBA_LOCAL_JWT_SECRET or AMOEBA_BOOTSTRAP=1".to_string()
            }),
    };
    out.push(match secret {
        Err(e) => finding(Level::Fail, "signing secret", e),
        Ok(s) if s.len() < 32 => finding(
            Level::Warn,
            "signing secret",
            format!(
                "only {} bytes; use at least 32 (openssl rand -hex 32)",
                s.len()
            ),
        ),
        Ok(s) => finding(Level::Ok, "signing secret", format!("{} bytes", s.len())),
    });
}

/// Whether the apps' keys are encrypted, and the key at hand opens them.
fn saved_keys_check(setup: &Setup) -> Finding {
    const CHECK: &str = "saved keys";
    let key_file = (setup.env)(crate::sealed::KEY_FILE_ENV).filter(|f| !f.is_empty());
    let Some(key_file) = key_file else {
        return match crate::sealed::census(&setup.state_dir, None) {
            Err(e) => finding(Level::Fail, CHECK, e),
            Ok(c) if c.sealed > 0 => finding(
                Level::Fail,
                CHECK,
                format!("encrypted, but {} is not set", crate::sealed::KEY_FILE_ENV),
            ),
            Ok(_) => finding(
                Level::Warn,
                CHECK,
                "not encrypted; use the current Compose file (docs/install.md)",
            ),
        };
    };
    match crate::sealed::check(&setup.state_dir, Path::new(&key_file)) {
        Err(e) => finding(Level::Fail, CHECK, e),
        Ok(None) => finding(Level::Ok, CHECK, "the first start makes the encryption key"),
        Ok(Some(ring)) => finding(
            Level::Ok,
            CHECK,
            format!(
                "encrypted with key {}; keep a copy of it elsewhere",
                ring.current()
            ),
        ),
    }
}

/// Every file under the state directory holds credentials or keys, so none
/// should be readable by other users of the host.
fn permissions_check(dir: &Path) -> Finding {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut open = Vec::new();
        // A directory others cannot enter (no o+x) hides what is inside it.
        for entry in walkdir::WalkDir::new(dir)
            .into_iter()
            .filter_entry(|e| {
                !e.file_type().is_dir()
                    || e.metadata()
                        .is_ok_and(|m| m.permissions().mode() & 0o001 != 0)
            })
            .filter_map(Result::ok)
        {
            let Ok(meta) = entry.metadata() else { continue };
            if meta.is_file() && meta.permissions().mode() & 0o004 != 0 {
                open.push(
                    entry
                        .path()
                        .strip_prefix(dir)
                        .unwrap_or(entry.path())
                        .display()
                        .to_string(),
                );
            }
        }
        if open.is_empty() {
            return finding(
                Level::Ok,
                "file permissions",
                format!("nothing in {} is world-readable", dir.display()),
            );
        }
        open.sort();
        let shown: Vec<_> = open.iter().take(5).cloned().collect();
        finding(
            Level::Warn,
            "file permissions",
            format!(
                "world-readable: {}{} (chmod o-rwx)",
                shown.join(", "),
                if open.len() > 5 {
                    format!(" and {} more", open.len() - 5)
                } else {
                    String::new()
                }
            ),
        )
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
        finding(
            Level::Ok,
            "file permissions",
            "not checked on this platform",
        )
    }
}

/// The raw Docker socket is root on the host; a socket proxy narrows it.
// @lat: [[ops#Doctor#Raw socket warning]]
fn socket_check(setup: &Setup) -> Finding {
    match (setup.env)("DOCKER_HOST").filter(|h| !h.is_empty()) {
        // By name, a container that takes the name gets the Docker calls.
        Some(host)
            if crate::lifecycle::names::docker_host_name(&host)
                .is_some_and(|name| name != "localhost") =>
        {
            finding(
                Level::Warn,
                "docker access",
                format!(
                    "through {host}, a name a container could answer to; fetch the new \
                     docker-compose.hardened.yml, or put the address in DOCKER_HOST"
                ),
            )
        }
        Some(host) if host.starts_with("tcp://") || host.starts_with("http") => finding(
            Level::Ok,
            "docker access",
            format!("through {host} (a socket proxy can limit what the gateway may do)"),
        ),
        Some(host) if !host.starts_with("unix://") => {
            finding(Level::Ok, "docker access", format!("through {host}"))
        }
        _ if setup.docker_socket.exists() => finding(
            Level::Warn,
            "docker access",
            format!(
                "the gateway can use the raw Docker socket {}, which is root on the host; \
                 use docker-compose.hardened.yml to go through a socket proxy",
                setup.docker_socket.display()
            ),
        ),
        _ => finding(
            Level::Ok,
            "docker access",
            "no Docker socket (native mode, or apps run elsewhere)",
        ),
    }
}

fn docker_version_check() -> Finding {
    let output = Command::new("docker")
        .args([
            "version",
            "--format",
            "{{.Client.APIVersion}} {{.Server.APIVersion}} {{.Server.Version}}",
        ])
        .output();
    match output {
        Err(_) => finding(Level::Ok, "docker engine", "no docker CLI here; skipped"),
        Ok(o) if !o.status.success() => finding(
            Level::Fail,
            "docker engine",
            format!("unreachable: {}", String::from_utf8_lossy(&o.stderr).trim()),
        ),
        Ok(o) => docker_version_finding(String::from_utf8_lossy(&o.stdout).trim()),
    }
}

/// `"<client api> <server api> <server version>"` from `docker version`. A
/// CLI newer than the engine's API refuses commands the gateway runs.
// @lat: [[ops#Doctor#Docker version skew]]
pub fn docker_version_finding(line: &str) -> Finding {
    let parts: Vec<&str> = line.split_whitespace().collect();
    let [client, server, version] = parts[..] else {
        return finding(
            Level::Warn,
            "docker engine",
            format!("unexpected `docker version` output: {line}"),
        );
    };
    let api = |v: &str| -> Option<(u32, u32)> {
        let (a, b) = v.split_once('.')?;
        Some((a.parse().ok()?, b.parse().ok()?))
    };
    match (api(client), api(server)) {
        (Some(c), Some(s)) if c > s => finding(
            Level::Warn,
            "docker engine",
            format!(
                "Docker {version} speaks API {server}, older than the CLI's {client}; update Docker on the host"
            ),
        ),
        _ => finding(
            Level::Ok,
            "docker engine",
            format!("Docker {version}, API {server}"),
        ),
    }
}

/// The certificate rustls-acme cached for the domain: present and not near
/// its end. Without one the gateway asks Let's Encrypt at start.
// @lat: [[ops#Doctor#Certificate cache]]
pub fn certificate_check(tls: &TlsSettings, now: i64) -> Finding {
    let dir = Path::new(&tls.acme_cache_dir);
    let certs: Vec<PathBuf> = std::fs::read_dir(dir)
        .map(|d| {
            d.filter_map(Result::ok)
                .map(|e| e.path())
                .filter(|p| {
                    p.file_name()
                        .is_some_and(|n| n.to_string_lossy().starts_with("cached_cert_"))
                })
                .collect()
        })
        .unwrap_or_default();
    let mut best: Option<i64> = None;
    for path in &certs {
        if let Some(not_after) = std::fs::read(path).ok().and_then(|b| cert_not_after(&b)) {
            best = Some(best.map_or(not_after, |b| b.max(not_after)));
        }
    }
    match best {
        None => finding(
            Level::Warn,
            "certificate",
            format!(
                "none cached in {} for {}; the gateway requests one at start (needs DNS and port 443)",
                dir.display(),
                tls.domain
            ),
        ),
        Some(t) if t <= now => finding(
            Level::Fail,
            "certificate",
            format!("{} expired; check renewal in the log", tls.domain),
        ),
        Some(t) => {
            let days = (t - now) / 86_400;
            let level = if days < 14 { Level::Warn } else { Level::Ok };
            finding(
                level,
                "certificate",
                format!(
                    "{} valid for {days} more days (renews automatically)",
                    tls.domain
                ),
            )
        }
    }
}

/// The leaf certificate's end of validity from a rustls-acme cache file
/// (private key PEM, then the chain).
fn cert_not_after(pem_bytes: &[u8]) -> Option<i64> {
    let pems = pem::parse_many(pem_bytes).ok()?;
    let leaf = pems.iter().find(|p| p.tag() == "CERTIFICATE")?;
    let (_, cert) = x509_parser::parse_x509_certificate(leaf.contents()).ok()?;
    Some(cert.validity().not_after.timestamp())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup(dir: &Path, env: &'static [(&'static str, &'static str)]) -> Setup {
        Setup {
            state_dir: dir.to_path_buf(),
            config_path: dir.join("config.toml"),
            env: Box::new(move |k| {
                env.iter()
                    .find(|(n, _)| *n == k)
                    .map(|(_, v)| v.to_string())
            }),
            docker_socket: dir.join("docker.sock"),
        }
    }

    fn level_of(findings: &[Finding], check: &str) -> Level {
        findings.iter().find(|f| f.check == check).unwrap().level
    }

    // @lat: [[ops#Doctor#Raw socket warning]]
    #[test]
    fn warns_about_the_raw_socket_but_not_a_proxy() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("docker.sock"), "").unwrap();
        assert_eq!(socket_check(&setup(dir.path(), &[])).level, Level::Warn);
        let proxied = setup(dir.path(), &[("DOCKER_HOST", "tcp://10.214.213.2:2375")]);
        assert_eq!(socket_check(&proxied).level, Level::Ok);
        let by_name = setup(dir.path(), &[("DOCKER_HOST", "tcp://socket-proxy:2375")]);
        assert_eq!(socket_check(&by_name).level, Level::Warn);
        let none = tempfile::tempdir().unwrap();
        assert_eq!(socket_check(&setup(none.path(), &[])).level, Level::Ok);
    }

    #[test]
    fn says_whether_saved_keys_are_encrypted_and_open() {
        let dir = tempfile::tempdir().unwrap();
        let keys = tempfile::tempdir().unwrap();
        let file = keys.path().join("key");
        std::fs::create_dir_all(dir.path().join("secrets/app")).unwrap();
        std::fs::write(dir.path().join("secrets/app/KEY"), "v").unwrap();
        let level = |key_file: Option<&Path>| {
            let key_file = key_file.map(|f| f.to_string_lossy().into_owned());
            let setup = Setup {
                env: Box::new(move |k| {
                    key_file
                        .clone()
                        .filter(|_| k == crate::sealed::KEY_FILE_ENV)
                }),
                ..setup(dir.path(), &[])
            };
            saved_keys_check(&setup).level
        };
        assert_eq!(level(None), Level::Warn);
        crate::sealed::prepare(dir.path(), &file).unwrap();
        assert_eq!(level(Some(&file)), Level::Ok);
        assert_eq!(level(None), Level::Fail);
        std::fs::remove_file(&file).unwrap();
        assert_eq!(level(Some(&file)), Level::Fail);
    }

    #[test]
    fn checks_the_secret_and_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let short = run(
            &setup(dir.path(), &[("AMOEBA_LOCAL_JWT_SECRET", "short")]),
            false,
        );
        assert_eq!(level_of(&short, "signing secret"), Level::Warn);
        let missing = run(&setup(dir.path(), &[]), false);
        assert_eq!(level_of(&missing, "signing secret"), Level::Fail);
        std::fs::write(dir.path().join("jwt_secret"), "a".repeat(64)).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(
                dir.path().join("jwt_secret"),
                std::fs::Permissions::from_mode(0o644),
            )
            .unwrap();
            let open = run(&setup(dir.path(), &[]), false);
            assert_eq!(level_of(&open, "signing secret"), Level::Ok);
            let perms = open.iter().find(|f| f.check == "file permissions").unwrap();
            assert_eq!(perms.level, Level::Warn);
            assert!(perms.detail.contains("jwt_secret"));
            std::fs::set_permissions(
                dir.path().join("jwt_secret"),
                std::fs::Permissions::from_mode(0o600),
            )
            .unwrap();
            assert_eq!(
                level_of(&run(&setup(dir.path(), &[]), false), "file permissions"),
                Level::Ok
            );
            // A readable file in a directory others cannot enter is fine.
            let acme = dir.path().join("acme");
            std::fs::create_dir(&acme).unwrap();
            std::fs::write(acme.join("cached_cert_x"), "k").unwrap();
            std::fs::set_permissions(
                acme.join("cached_cert_x"),
                std::fs::Permissions::from_mode(0o644),
            )
            .unwrap();
            std::fs::set_permissions(&acme, std::fs::Permissions::from_mode(0o700)).unwrap();
            assert_eq!(
                level_of(&run(&setup(dir.path(), &[]), false), "file permissions"),
                Level::Ok
            );
        }
    }

    #[test]
    fn a_broken_config_fails() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("config.toml"), "[auth]\nmode = \"nope\"\n").unwrap();
        assert_eq!(
            level_of(&run(&setup(dir.path(), &[]), false), "config"),
            Level::Fail
        );
    }

    // @lat: [[ops#Doctor#Docker version skew]]
    #[test]
    fn notices_a_cli_newer_than_the_engine() {
        assert_eq!(docker_version_finding("1.47 1.47 27.3.1").level, Level::Ok);
        assert_eq!(
            docker_version_finding("1.47 1.43 24.0.7").level,
            Level::Warn
        );
        assert_eq!(docker_version_finding("garbage").level, Level::Warn);
    }

    // @lat: [[ops#Doctor#Certificate cache]]
    #[test]
    fn reads_the_cached_certificate_expiry() {
        let dir = tempfile::tempdir().unwrap();
        let mut tls = TlsSettings::for_domain("mcp.example.com", None);
        tls.acme_cache_dir = dir.path().to_string_lossy().into_owned();
        assert_eq!(
            certificate_check(&tls, 0).level,
            Level::Warn,
            "nothing cached"
        );

        let cert = rcgen::generate_simple_self_signed(vec!["mcp.example.com".into()]).unwrap();
        let pem = format!("{}{}", cert.signing_key.serialize_pem(), cert.cert.pem());
        std::fs::write(dir.path().join("cached_cert_abc"), pem).unwrap();
        let not_after = cert_not_after(
            std::fs::read(dir.path().join("cached_cert_abc"))
                .unwrap()
                .as_slice(),
        )
        .unwrap();
        assert_eq!(
            certificate_check(&tls, not_after - 30 * 86_400).level,
            Level::Ok
        );
        assert_eq!(
            certificate_check(&tls, not_after - 3 * 86_400).level,
            Level::Warn
        );
        assert_eq!(certificate_check(&tls, not_after + 1).level, Level::Fail);
    }
}
