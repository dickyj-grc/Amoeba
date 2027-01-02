//! Lockdown: after a break-in, one action ends every token and stops all
//! traffic, and a checklist leads through renewing every saved key at its
//! vendor. And the decoy key: a token nobody should ever use, whose use says
//! someone is inside.
//!
//! The state is `lockdown.json` next to the catalog, written by the gateway
//! or by `amoeba-admin` on the server. The gateway restarts to apply a
//! lockdown, which also closes every open connection.

use crate::auth::issued::now_secs;
use crate::auth::users::{UsersFileLock, write_private};
use hmac::{Hmac, KeyInit, Mac};
use rand_core::{OsRng, RngCore};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, RwLock};
use std::time::{Duration, Instant};
use tokio::sync::Notify;
use tracing::{error, info, warn};

const FILE: &str = "lockdown.json";
/// The decoy, named like something worth stealing.
pub const DECOY_FILE: &str = "admin-token";
/// Where an alert is posted as JSON.
pub const ALERT_WEBHOOK_ENV: &str = "AMOEBA_ALERT_WEBHOOK_URL";
/// `1` starts a lockdown when the decoy is used. Off by default: whoever
/// finds the decoy could take the gateway down with it on purpose.
pub const DECOY_LOCKDOWN_ENV: &str = "AMOEBA_DECOY_LOCKDOWN";
/// One alert a minute is enough to wake someone.
const ALERT_EVERY: Duration = Duration::from_secs(60);
/// State files that hold access; a lockdown removes them.
const ACCESS_FILES: [&str; 3] = [
    "oauth_grants.json",
    "issued_tokens.json",
    crate::sealed::IDP_SESSIONS,
];

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Record {
    /// Mixed into the signing secret ([`Record::signing_secret`]). New with
    /// every lockdown, kept after it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    salt: Option<String>,
    /// Every token issued up to this Unix second is refused, whoever signed
    /// it: an identity provider's too.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens_valid_after: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub locked: Option<Locked>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Locked {
    /// Unix seconds.
    pub at: u64,
    pub by: String,
    #[serde(default)]
    pub reason: String,
    /// The stored sign-ins and connections are removed.
    #[serde(default)]
    cleaned: bool,
    /// Saved keys dealt with since, by `<app>/<key>`.
    #[serde(default)]
    pub done: BTreeMap<String, Done>,
}

/// How one key was dealt with.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Done {
    pub at: u64,
    pub by: String,
    pub how: How,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum How {
    /// A new value was saved.
    Renewed,
    /// The admin says the vendor no longer accepts it, and nothing replaced it.
    Revoked,
}

impl Record {
    /// No file is no lockdown. One that cannot be read is an error: the
    /// gateway may not open up because of it.
    pub fn load(dir: &Path) -> Result<Self, String> {
        let path = dir.join(FILE);
        match std::fs::read_to_string(&path) {
            Ok(text) => serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(format!("cannot read {}: {e}", path.display())),
        }
    }

    fn save(&self, dir: &Path) -> Result<(), String> {
        let path = dir.join(FILE);
        let text = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        let tmp = dir.join(format!("{FILE}.{}.tmp", std::process::id()));
        write_private(&tmp, &text)
            .and_then(|()| std::fs::rename(&tmp, &path))
            .map_err(|e| format!("cannot write {}: {e}", path.display()))
    }

    /// The secret that signs tokens: the configured one, changed by the last
    /// lockdown. So a stolen secret is useless afterwards without anyone
    /// editing the configuration.
    // @lat: [[lockdown#Every token ends]]
    pub fn signing_secret(&self, configured: Vec<u8>) -> Vec<u8> {
        let Some(salt) = &self.salt else {
            return configured;
        };
        let mut mac = Hmac::<Sha256>::new_from_slice(&configured).expect("any length works");
        mac.update(b"amoeba signing secret after lockdown ");
        mac.update(salt.as_bytes());
        mac.finalize().into_bytes().to_vec()
    }
}

/// Changes the record under the lock `amoeba-admin` and the gateway share.
fn change<T>(
    dir: &Path,
    edit: impl FnOnce(&mut Record) -> Result<T, String>,
) -> Result<(Record, T), String> {
    let lock_on = dir.join(FILE);
    let _lock = UsersFileLock::acquire(&lock_on.to_string_lossy()).map_err(|e| e.to_string())?;
    let mut record = Record::load(dir)?;
    let out = edit(&mut record)?;
    record.save(dir)?;
    Ok((record, out))
}

/// Locks the gateway whose state is in `dir`. Locking again keeps the first
/// lockdown's checklist but ends the tokens made since.
pub fn lock(dir: &Path, by: &str, reason: &str) -> Result<Record, String> {
    let (record, ()) = change(dir, |record| {
        let now = now_secs();
        let mut salt = [0u8; 32];
        OsRng.fill_bytes(&mut salt);
        record.salt = Some(salt.iter().map(|b| format!("{b:02x}")).collect());
        record.tokens_valid_after = Some(now);
        let done = record.locked.take().map(|l| l.done).unwrap_or_default();
        record.locked = Some(Locked {
            at: now,
            by: by.to_string(),
            reason: reason.chars().take(500).collect(),
            cleaned: false,
            done,
        });
        Ok(())
    })?;
    Ok(record)
}

/// Opens the gateway again. Refused while saved keys are not dealt with,
/// unless `force`. Only `amoeba-admin` calls this: someone with an admin's
/// session must not be able to.
// @lat: [[lockdown#Unlocking]]
pub fn unlock(dir: &Path, force: bool) -> Result<(), String> {
    let saved = crate::sealed::secret_names(dir)?;
    change(dir, |record| {
        let Some(locked) = &record.locked else {
            return Err("the gateway is not locked down".into());
        };
        let open: Vec<&String> = saved
            .iter()
            .filter(|name| !locked.done.contains_key(*name))
            .collect();
        if !open.is_empty() && !force {
            return Err(format!(
                "{} saved keys are neither renewed nor marked as revoked: {}. Do that in the \
                 console, or pass --force if they cannot have been seen",
                open.len(),
                open.iter()
                    .map(|s| s.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        record.locked = None;
        Ok(())
    })
    .map(|_| ())
}

/// The lockdown state of a running gateway.
pub struct Lockdown {
    dir: PathBuf,
    record: RwLock<Record>,
    /// SHA-256 of the decoy token.
    decoy: Option<[u8; 32]>,
    last_alert: Mutex<Option<Instant>>,
    /// Told when the gateway must restart to apply a lockdown.
    pub restart: Notify,
}

impl Lockdown {
    /// Reads the state, finishes a lockdown that began before this start, and
    /// makes the decoy. Call before the stores of sign-ins are read.
    pub fn open(dir: &Path) -> Result<Self, String> {
        let mut record = Record::load(dir)?;
        if record.locked.as_ref().is_some_and(|l| !l.cleaned) {
            for name in ACCESS_FILES {
                remove(&dir.join(name))?;
            }
            // Apps check callers with its public half; a new one is made.
            remove(&crate::auth::identity::key_file(dir))?;
            (record, _) = change(dir, |record| {
                if let Some(locked) = &mut record.locked {
                    locked.cleaned = true;
                }
                Ok(())
            })?;
            warn!("locked down: every sign-in, token and AI app connection is ended");
        }
        let decoy = decoy(dir)
            .inspect_err(|e| warn!("no decoy key: {e}"))
            .ok()
            .map(|token| Sha256::digest(token.as_bytes()).into());
        Ok(Self {
            dir: dir.to_path_buf(),
            record: RwLock::new(record),
            decoy,
            last_alert: Mutex::default(),
            restart: Notify::new(),
        })
    }

    /// Locked, for when the state cannot be read: the gateway may not open up
    /// because of it.
    pub fn closed(dir: &Path) -> Self {
        Self {
            dir: dir.to_path_buf(),
            record: RwLock::new(Record {
                locked: Some(Locked {
                    at: now_secs(),
                    by: "the gateway".into(),
                    reason: "the lockdown state could not be read".into(),
                    cleaned: true,
                    done: BTreeMap::new(),
                }),
                ..Default::default()
            }),
            decoy: None,
            last_alert: Mutex::default(),
            restart: Notify::new(),
        }
    }

    pub fn record(&self) -> Record {
        self.record
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn locked(&self) -> Option<Locked> {
        self.record().locked
    }

    fn set(&self, record: Record) {
        *self.record.write().unwrap_or_else(|e| e.into_inner()) = record;
    }

    /// Locks down: from now on requests are refused, and the gateway
    /// restarts to end every token and connection.
    pub async fn lock(&self, by: &str, reason: &str) -> Result<(), String> {
        let (dir, by, reason) = (self.dir.clone(), by.to_string(), reason.to_string());
        let record = tokio::task::spawn_blocking(move || lock(&dir, &by, &reason))
            .await
            .map_err(|e| e.to_string())??;
        self.apply(record);
        Ok(())
    }

    fn apply(&self, record: Record) {
        let new = match (&record.locked, self.locked()) {
            (Some(new), Some(old)) => new.at != old.at,
            (Some(_), None) => true,
            (None, _) => false,
        };
        self.set(record);
        if new {
            error!("🔒 LOCKDOWN: all traffic is stopped; restarting to end every token");
            self.restart.notify_one();
        }
    }

    /// Ticks one key off. `name` is `<app>/<key>`.
    pub async fn mark(&self, name: &str, by: &str, how: How) -> Result<(), String> {
        let (dir, name, by) = (self.dir.clone(), name.to_string(), by.to_string());
        let (record, ()) = tokio::task::spawn_blocking(move || {
            change(&dir, |record| {
                // Outside a lockdown there is no checklist.
                if let Some(locked) = &mut record.locked {
                    let at = now_secs();
                    locked.done.insert(name, Done { at, by, how });
                }
                Ok(())
            })
        })
        .await
        .map_err(|e| e.to_string())??;
        self.set(record);
        Ok(())
    }

    /// Follows `amoeba-admin lockdown` and `unlock`, for as long as the
    /// gateway runs.
    pub async fn follow(&self) {
        let modified = || {
            std::fs::metadata(self.dir.join(FILE))
                .and_then(|m| m.modified())
                .ok()
        };
        let mut seen = modified();
        loop {
            tokio::time::sleep(Duration::from_secs(1)).await;
            let now = modified();
            if now == seen {
                continue;
            }
            match Record::load(&self.dir) {
                Ok(record) => {
                    if self.locked().is_some() && record.locked.is_none() {
                        info!("🔓 unlocked on the server");
                    }
                    self.apply(record);
                    seen = now;
                }
                Err(e) => error!("{e}"),
            }
        }
    }

    pub fn is_decoy(&self, token: &str) -> bool {
        self.decoy
            .is_some_and(|d| d == <[u8; 32]>::from(Sha256::digest(token.as_bytes())))
    }

    /// Someone used the decoy: logs it and posts it to the webhook, at most
    /// once a minute, and locks down where that is asked for.
    // @lat: [[lockdown#Decoy key]]
    pub async fn decoy_used(&self, http: &reqwest::Client, address: Option<String>, path: &str) {
        let address = address.unwrap_or_else(|| "unknown".into());
        error!(
            address,
            path, "🚨 the decoy key was used: someone has read this gateway's files"
        );
        {
            let mut last = self.last_alert.lock().unwrap_or_else(|e| e.into_inner());
            if last.is_some_and(|at| at.elapsed() < ALERT_EVERY) {
                return;
            }
            *last = Some(Instant::now());
        }
        let var = |name: &str| std::env::var(name).ok().filter(|v| !v.trim().is_empty());
        if let Some(url) = var(ALERT_WEBHOOK_ENV) {
            let text = format!(
                "Amoeba: the decoy key was used from {address}. Someone has read this gateway's \
                 files. Lock it down: amoeba-admin lockdown"
            );
            // `text` is what Slack and similar tools show.
            let body = serde_json::json!({
                "event": "decoy_key_used",
                "text": text,
                "address": address,
                "path": path,
                "at": now_secs(),
            });
            let request = http.post(url).timeout(Duration::from_secs(10)).json(&body);
            tokio::spawn(async move {
                let sent = request.send().await.and_then(|r| r.error_for_status());
                if let Err(e) = sent {
                    error!("the alert was not delivered: {}", e.without_url());
                }
            });
        }
        if var(DECOY_LOCKDOWN_ENV).is_some_and(|v| v == "1" || v == "true")
            && self.locked().is_none()
            && let Err(e) = self.lock("decoy key", "the decoy key was used").await
        {
            error!("could not lock down: {e}");
        }
    }
}

fn remove(path: &Path) -> Result<(), String> {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            Err(format!("cannot remove {}: {e}", path.display()))
        }
        _ => Ok(()),
    }
}

/// The decoy token, made on first use. It looks like an admin's, but is
/// signed with a key that is thrown away, so it can never be a valid one.
fn decoy(dir: &Path) -> Result<String, String> {
    let path = dir.join(DECOY_FILE);
    if let Ok(token) = std::fs::read_to_string(&path)
        && !token.trim().is_empty()
    {
        return Ok(token.trim().to_string());
    }
    let mut thrown_away = [0u8; 32];
    OsRng.fill_bytes(&mut thrown_away);
    let (token, _) = crate::auth::jwt::local_engine(thrown_away).issue_personal_token(
        "backup-admin",
        Some("default"),
        &[crate::auth::middleware::ADMIN_ROLE.to_string()],
        Duration::from_secs(366 * 24 * 60 * 60),
        "admin",
    )?;
    write_private(&path, &token).map_err(|e| e.to_string())?;
    Ok(token)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_lockdown_changes_the_signing_secret_for_good() {
        let dir = tempfile::tempdir().unwrap();
        let secret = b"0123456789abcdef0123456789abcdef".to_vec();
        let signing = || {
            Record::load(dir.path())
                .unwrap()
                .signing_secret(secret.clone())
        };
        assert_eq!(signing(), secret);
        lock(dir.path(), "ana", "test").unwrap();
        let after = signing();
        assert_ne!(after, secret);
        unlock(dir.path(), false).unwrap();
        assert_eq!(signing(), after, "unlocking does not bring old tokens back");
        lock(dir.path(), "ana", "again").unwrap();
        assert_ne!(signing(), after);
    }

    #[tokio::test]
    async fn unlocking_waits_for_every_saved_key() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("secrets/stripe")).unwrap();
        for key in ["A", "B"] {
            std::fs::write(dir.path().join("secrets/stripe").join(key), "v").unwrap();
        }
        assert!(unlock(dir.path(), true).is_err(), "not locked");
        lock(dir.path(), "ana", "").unwrap();
        let gateway = Lockdown::open(dir.path()).unwrap();
        gateway.mark("stripe/A", "ana", How::Renewed).await.unwrap();
        let err = unlock(dir.path(), false).unwrap_err();
        assert!(
            err.contains("stripe/B") && !err.contains("stripe/A"),
            "{err}"
        );
        gateway.mark("stripe/B", "ana", How::Revoked).await.unwrap();
        unlock(dir.path(), false).unwrap();
        assert!(Record::load(dir.path()).unwrap().locked.is_none());
    }

    #[test]
    fn a_start_after_a_lockdown_removes_stored_access_once() {
        let dir = tempfile::tempdir().unwrap();
        let grants = dir.path().join("oauth_grants.json");
        std::fs::write(&grants, "[]").unwrap();
        Lockdown::open(dir.path()).unwrap();
        assert!(grants.exists());
        lock(dir.path(), "ana", "").unwrap();
        Lockdown::open(dir.path()).unwrap();
        assert!(!grants.exists());
        // Connections made after the lockdown survive the next start.
        std::fs::write(&grants, "[]").unwrap();
        Lockdown::open(dir.path()).unwrap();
        assert!(grants.exists());
    }

    #[test]
    fn a_damaged_file_does_not_open_the_gateway() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(FILE), "{").unwrap();
        assert!(Lockdown::open(dir.path()).is_err());
    }

    #[tokio::test]
    async fn the_decoy_is_known_and_never_valid() {
        let dir = tempfile::tempdir().unwrap();
        let gateway = Lockdown::open(dir.path()).unwrap();
        let token = std::fs::read_to_string(dir.path().join(DECOY_FILE)).unwrap();
        assert!(gateway.is_decoy(&token));
        assert!(!gateway.is_decoy("other"));
        let engine = crate::auth::jwt::local_engine("0123456789abcdef0123456789abcdef");
        assert!(engine.verify_token(&token).await.is_err());
        // The same one after a restart.
        assert!(Lockdown::open(dir.path()).unwrap().is_decoy(&token));
    }
}
