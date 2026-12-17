//! `amoeba-admin upgrade`: check the config against the new version, back
//! up, switch, wait for health, and roll back on its own when the new
//! gateway does not come up.
//!
//! [`run`] holds the decisions and talks to the install only through
//! [`Platform`], so tests drive it without Docker or a service manager.
//! [`compose::Compose`] and [`binary::Binary`] are the two installs that
//! exist: `scripts/install.sh` (Docker Compose) and `install-binaries.sh`.

pub mod binary;
pub mod compose;
pub mod shell;

use std::path::{Path, PathBuf};
use std::time::Duration;

/// How the pre-upgrade backup is encrypted, and so how a rollback opens it.
#[derive(Clone)]
pub enum BackupKey {
    Passphrase(String),
    /// An age public key, with the identity file that opens it again.
    Recipient {
        recipient: String,
        identity: PathBuf,
    },
}

impl BackupKey {
    pub fn key(&self) -> Result<crate::ops::backup::Key, String> {
        use crate::ops::backup::Key;
        Ok(match self {
            BackupKey::Passphrase(p) => Key::Passphrase(p.clone()),
            BackupKey::Recipient { recipient, .. } => Key::Recipient(
                recipient
                    .parse()
                    .map_err(|e| format!("--recipient is not an age public key: {e}"))?,
            ),
        })
    }

    pub fn unlock(&self) -> Result<crate::ops::backup::Unlock, String> {
        use crate::ops::backup::Unlock;
        Ok(match self {
            BackupKey::Passphrase(p) => Unlock::Passphrase(p.clone()),
            BackupKey::Recipient { identity, .. } => {
                let path = identity.display();
                let text = std::fs::read_to_string(identity)
                    .map_err(|e| format!("cannot read {path}: {e}"))?;
                let key = text
                    .lines()
                    .map(str::trim)
                    .find(|l| l.starts_with("AGE-SECRET-KEY-"))
                    .ok_or_else(|| format!("{path} holds no AGE-SECRET-KEY"))?;
                Unlock::Identity(key.parse().map_err(|e| format!("{path}: {e}"))?)
            }
        })
    }
}

/// One install of the gateway, as the upgrade sees it. Each step either
/// works or says why not; the platform keeps what it needs to roll back.
pub trait Platform {
    /// What runs now, for the report (an image and its ID, or a binary).
    fn current(&mut self) -> Result<String, String>;
    /// Runs the target version's `amoeba --check-config` against the current
    /// config and state, changing nothing.
    fn check_config(&mut self, target: &str) -> Result<(), String>;
    /// Writes an encrypted backup of the state and returns where.
    fn backup(&mut self) -> Result<PathBuf, String>;
    /// Installs the target version and restarts the gateway on it.
    fn switch(&mut self, target: &str) -> Result<(), String>;
    /// One health probe.
    fn healthy(&mut self) -> bool;
    /// Puts the previous version back, restores `backup` and restarts.
    fn rollback(&mut self, backup: &Path) -> Result<(), String>;
    fn sleep(&mut self, d: Duration);
    /// Progress for the operator.
    fn note(&mut self, msg: &str) {
        eprintln!("upgrade: {msg}");
    }
}

/// How long to wait for the new gateway, and how sure to be.
#[derive(Debug, Clone, Copy)]
pub struct HealthWait {
    /// Give up (and roll back) after this long without a healthy streak.
    pub timeout: Duration,
    pub interval: Duration,
    /// Healthy probes in a row needed, so a gateway that answers once and
    /// then crashes in a restart loop does not count as up.
    pub streak: u32,
}

impl Default for HealthWait {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(120),
            interval: Duration::from_secs(2),
            streak: 3,
        }
    }
}

#[derive(Debug, PartialEq)]
pub enum Outcome {
    /// The new version is up and healthy.
    Upgraded {
        from: String,
        to: String,
        backup: PathBuf,
    },
    /// The new version failed; the previous one and its state are back.
    /// `healthy` says whether the restored gateway passed its health check.
    RolledBack {
        from: String,
        to: String,
        backup: PathBuf,
        reason: String,
        healthy: bool,
    },
}

#[derive(Debug, PartialEq)]
pub enum Failure {
    /// Could not tell what runs now; nothing was changed.
    Inspect(String),
    /// The target version refused the current config; nothing was changed.
    ConfigRejected { target: String, error: String },
    /// No backup, so no switch; nothing was changed.
    Backup(String),
    /// The new version failed and so did the rollback: the operator must act.
    RollbackFailed {
        reason: String,
        error: String,
        backup: PathBuf,
    },
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Failure::Inspect(e) => write!(
                f,
                "cannot inspect the running gateway: {e}; nothing was changed"
            ),
            Failure::ConfigRejected { target, error } => write!(
                f,
                "{target} refuses the current config, so nothing was changed. Fix it first:\n  {error}"
            ),
            Failure::Backup(e) => write!(f, "backup failed, so nothing was changed: {e}"),
            Failure::RollbackFailed {
                reason,
                error,
                backup,
            } => write!(
                f,
                "the new version failed ({reason}) and the rollback failed too ({error}). \
                 The state from before the upgrade is in {}; restore it with \
                 `amoeba-admin restore {} --force` and start the previous version by hand",
                backup.display(),
                backup.display()
            ),
        }
    }
}

/// The upgrade, in order: inspect, check config, back up, switch, wait for
/// health; on a failed switch or health wait, roll back and wait again.
// @lat: [[ops#Upgrade]]
pub fn run(p: &mut dyn Platform, target: &str, wait: HealthWait) -> Result<Outcome, Failure> {
    let from = p.current().map_err(Failure::Inspect)?;
    p.note(&format!("running: {from}"));

    p.note(&format!("checking the current config with {target}"));
    p.check_config(target)
        .map_err(|error| Failure::ConfigRejected {
            target: target.to_string(),
            error,
        })?;

    p.note("backing up the state");
    let backup = p.backup().map_err(Failure::Backup)?;
    p.note(&format!("backup written to {}", backup.display()));

    p.note(&format!("switching to {target}"));
    let reason = match p.switch(target) {
        Err(e) => format!("switch failed: {e}"),
        Ok(()) => {
            if wait_healthy(p, wait) {
                return Ok(Outcome::Upgraded {
                    from,
                    to: target.to_string(),
                    backup,
                });
            }
            format!("not healthy within {} s", wait.timeout.as_secs())
        }
    };

    p.note(&format!("{target}: {reason}; rolling back to {from}"));
    if let Err(error) = p.rollback(&backup) {
        return Err(Failure::RollbackFailed {
            reason,
            error,
            backup,
        });
    }
    let healthy = wait_healthy(p, wait);
    Ok(Outcome::RolledBack {
        from,
        to: target.to_string(),
        backup,
        reason,
        healthy,
    })
}

/// Polls until `wait.streak` probes in a row pass, or `wait.timeout` passes.
fn wait_healthy(p: &mut dyn Platform, wait: HealthWait) -> bool {
    let mut waited = Duration::ZERO;
    let mut streak = 0;
    loop {
        if p.healthy() {
            streak += 1;
            if streak >= wait.streak.max(1) {
                return true;
            }
        } else {
            streak = 0;
        }
        if waited >= wait.timeout {
            return false;
        }
        p.sleep(wait.interval);
        waited += wait.interval;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A platform whose steps succeed or fail as told, and that records the
    /// calls. Health answers depend on which version runs ("old" or "new").
    struct Fake {
        calls: Vec<String>,
        check: Result<(), String>,
        backup: Result<PathBuf, String>,
        switch: Result<(), String>,
        rollback: Result<(), String>,
        /// Answers for the new version, one per probe; when they run out it
        /// answers `new_steady`.
        new_probes: Vec<bool>,
        new_steady: bool,
        old_steady: bool,
        running: &'static str,
        slept: Duration,
    }

    impl Default for Fake {
        fn default() -> Self {
            Self {
                calls: Vec::new(),
                check: Ok(()),
                backup: Ok(PathBuf::from("/backups/b.age")),
                switch: Ok(()),
                rollback: Ok(()),
                new_probes: Vec::new(),
                new_steady: true,
                old_steady: true,
                running: "old",
                slept: Duration::ZERO,
            }
        }
    }

    impl Platform for Fake {
        fn current(&mut self) -> Result<String, String> {
            self.calls.push("current".into());
            Ok("amoeba:old".into())
        }
        fn check_config(&mut self, target: &str) -> Result<(), String> {
            self.calls.push(format!("check {target}"));
            self.check.clone()
        }
        fn backup(&mut self) -> Result<PathBuf, String> {
            self.calls.push("backup".into());
            self.backup.clone()
        }
        fn switch(&mut self, target: &str) -> Result<(), String> {
            self.calls.push(format!("switch {target}"));
            self.running = "new";
            self.switch.clone()
        }
        fn healthy(&mut self) -> bool {
            if self.running == "new" {
                if self.new_probes.is_empty() {
                    self.new_steady
                } else {
                    self.new_probes.remove(0)
                }
            } else {
                self.old_steady
            }
        }
        fn rollback(&mut self, backup: &Path) -> Result<(), String> {
            self.calls.push(format!("rollback {}", backup.display()));
            self.running = "old";
            self.rollback.clone()
        }
        fn sleep(&mut self, d: Duration) {
            self.slept += d;
        }
        fn note(&mut self, _: &str) {}
    }

    fn wait() -> HealthWait {
        HealthWait {
            timeout: Duration::from_secs(10),
            interval: Duration::from_secs(1),
            streak: 3,
        }
    }

    // @lat: [[ops#Upgrade#Healthy upgrade]]
    #[test]
    fn healthy_upgrade_checks_then_backs_up_then_switches() {
        let mut p = Fake::default();
        let out = run(&mut p, "0.2.0", wait()).unwrap();
        assert_eq!(
            out,
            Outcome::Upgraded {
                from: "amoeba:old".into(),
                to: "0.2.0".into(),
                backup: "/backups/b.age".into()
            }
        );
        assert_eq!(
            p.calls,
            vec!["current", "check 0.2.0", "backup", "switch 0.2.0"]
        );
    }

    // @lat: [[ops#Upgrade#Config check]]
    #[test]
    fn rejected_config_changes_nothing() {
        let mut p = Fake {
            check: Err("failed to parse '/etc/amoeba/config.toml'".into()),
            ..Default::default()
        };
        let err = run(&mut p, "0.2.0", wait()).unwrap_err();
        assert!(matches!(err, Failure::ConfigRejected { .. }));
        assert!(err.to_string().contains("nothing was changed"), "{err}");
        assert!(err.to_string().contains("config.toml"), "{err}");
        assert_eq!(p.calls, vec!["current", "check 0.2.0"]);
    }

    #[test]
    fn failed_backup_stops_before_the_switch() {
        let mut p = Fake {
            backup: Err("set AMOEBA_BACKUP_PASSPHRASE".into()),
            ..Default::default()
        };
        let err = run(&mut p, "0.2.0", wait()).unwrap_err();
        assert_eq!(err, Failure::Backup("set AMOEBA_BACKUP_PASSPHRASE".into()));
        assert!(!p.calls.iter().any(|c| c.starts_with("switch")));
    }

    // @lat: [[ops#Upgrade#Rollback on a failed health check]]
    #[test]
    fn unhealthy_new_version_is_rolled_back_with_the_backup() {
        let mut p = Fake {
            new_steady: false,
            ..Default::default()
        };
        let out = run(&mut p, "0.2.0", wait()).unwrap();
        assert_eq!(
            out,
            Outcome::RolledBack {
                from: "amoeba:old".into(),
                to: "0.2.0".into(),
                backup: "/backups/b.age".into(),
                reason: "not healthy within 10 s".into(),
                healthy: true,
            }
        );
        assert_eq!(
            p.calls,
            vec![
                "current",
                "check 0.2.0",
                "backup",
                "switch 0.2.0",
                "rollback /backups/b.age"
            ]
        );
        assert_eq!(p.running, "old");
        // The whole timeout was waited, and no longer.
        assert_eq!(p.slept, Duration::from_secs(10) + Duration::from_secs(2));
    }

    #[test]
    fn a_flapping_gateway_is_not_healthy() {
        // Up, down, up, down...: never three in a row.
        let mut p = Fake {
            new_probes: [true, false].repeat(20),
            ..Default::default()
        };
        let out = run(&mut p, "0.2.0", wait()).unwrap();
        assert!(matches!(out, Outcome::RolledBack { .. }), "{out:?}");
    }

    #[test]
    fn slow_start_within_the_timeout_is_fine() {
        let mut p = Fake {
            new_probes: vec![false, false, false, false, true, true, true],
            ..Default::default()
        };
        assert!(matches!(
            run(&mut p, "0.2.0", wait()).unwrap(),
            Outcome::Upgraded { .. }
        ));
    }

    #[test]
    fn failed_switch_rolls_back() {
        let mut p = Fake {
            switch: Err("pull failed".into()),
            ..Default::default()
        };
        match run(&mut p, "0.2.0", wait()).unwrap() {
            Outcome::RolledBack { reason, .. } => assert!(reason.contains("pull failed")),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn rollback_that_leaves_the_old_version_unhealthy_says_so() {
        let mut p = Fake {
            new_steady: false,
            old_steady: false,
            ..Default::default()
        };
        match run(&mut p, "0.2.0", wait()).unwrap() {
            Outcome::RolledBack { healthy, .. } => assert!(!healthy),
            other => panic!("{other:?}"),
        }
    }

    /// Runs the upgrade against a real `/readyz` probe on a scripted
    /// server; `old` answers the probes after a rollback.
    fn upgrade_against(new: Vec<(u64, u16)>, old: Vec<(u64, u16)>) -> Outcome {
        use super::shell::{HttpProbe, tests::scripted_server};
        struct Probed {
            fake: Fake,
            new: HttpProbe,
            old: HttpProbe,
        }
        impl Platform for Probed {
            fn current(&mut self) -> Result<String, String> {
                self.fake.current()
            }
            fn check_config(&mut self, t: &str) -> Result<(), String> {
                self.fake.check_config(t)
            }
            fn backup(&mut self) -> Result<PathBuf, String> {
                self.fake.backup()
            }
            fn switch(&mut self, t: &str) -> Result<(), String> {
                self.fake.switch(t)
            }
            fn healthy(&mut self) -> bool {
                if self.fake.running == "new" {
                    self.new.check()
                } else {
                    self.old.check()
                }
            }
            fn rollback(&mut self, b: &Path) -> Result<(), String> {
                self.fake.rollback(b)
            }
            fn sleep(&mut self, d: Duration) {
                self.fake.sleep(d)
            }
            fn note(&mut self, _: &str) {}
        }
        let mut p = Probed {
            fake: Fake::default(),
            new: HttpProbe::new(&scripted_server(new)).unwrap(),
            old: HttpProbe::new(&scripted_server(old)).unwrap(),
        };
        run(&mut p, "0.2.1", wait()).unwrap()
    }

    #[test]
    fn readiness_decides_the_upgrade() {
        // Ready only after two not-ready answers: kept.
        let out = upgrade_against(vec![(0, 503), (0, 503), (0, 200)], vec![(0, 200)]);
        assert!(matches!(out, Outcome::Upgraded { .. }), "{out:?}");
        // Process up but never ready (503 throughout): rolled back.
        let out = upgrade_against(vec![(0, 503)], vec![(0, 200)]);
        assert!(
            matches!(out, Outcome::RolledBack { healthy: true, .. }),
            "{out:?}"
        );
        // Not ready, and the old version not ready either after the rollback.
        let out = upgrade_against(vec![(0, 503)], vec![(0, 503)]);
        assert!(
            matches!(out, Outcome::RolledBack { healthy: false, .. }),
            "{out:?}"
        );
    }

    #[test]
    fn failed_rollback_names_the_backup() {
        let mut p = Fake {
            new_steady: false,
            rollback: Err("docker: no such image".into()),
            ..Default::default()
        };
        let err = run(&mut p, "0.2.0", wait()).unwrap_err();
        let msg = err.to_string();
        assert!(matches!(err, Failure::RollbackFailed { .. }));
        assert!(msg.contains("/backups/b.age"), "{msg}");
        assert!(msg.contains("no such image"), "{msg}");
    }
}
