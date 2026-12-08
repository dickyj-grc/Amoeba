//! The binary install from `scripts/install-binaries.sh`: `amoeba` in a
//! directory such as `/usr/local/bin`, run by whatever service manager the
//! operator chose. Amoeba ships no unit file, so the operator names the
//! restart (and optionally stop) command.

use super::shell::{Cmd, Shell, backup_name, private_dir, write_private};
use super::{BackupKey, Platform};
use std::path::{Path, PathBuf};
use std::time::Duration;

pub struct Binary<S: Shell> {
    pub shell: S,
    /// The installed `amoeba` that the service runs.
    pub installed: PathBuf,
    /// The state directory (`/etc/amoeba`).
    pub state_dir: PathBuf,
    pub backup_dir: PathBuf,
    pub key: BackupKey,
    /// Run with `sh -c` to (re)start the gateway, e.g. `systemctl restart amoeba`.
    pub restart_cmd: String,
    /// Run with `sh -c` before the state is restored, e.g. `systemctl stop amoeba`.
    pub stop_cmd: Option<String>,
    /// `KEY=value` lines the service runs with (a systemd `EnvironmentFile`),
    /// given to the config check.
    pub env_file: Option<PathBuf>,
    pub probe: Box<dyn FnMut() -> bool>,
    pub check_timeout: Duration,
}

impl<S: Shell> Binary<S> {
    /// `<installed>.previous`: the binary from before the switch.
    pub fn previous_path(&self) -> PathBuf {
        let mut name = self.installed.as_os_str().to_owned();
        name.push(".previous");
        PathBuf::from(name)
    }

    fn sh(&mut self, script: &str) -> Result<(), String> {
        self.shell.run(&Cmd::new("sh", &["-c", script])).map(|_| ())
    }

    fn service_env(&self) -> Result<Vec<(String, String)>, String> {
        let Some(path) = &self.env_file else {
            return Ok(Vec::new());
        };
        let text = std::fs::read_to_string(path)
            .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        Ok(parse_env_file(&text))
    }
}

/// Reads `KEY=value` lines as systemd's `EnvironmentFile` does: blank lines
/// and `#` comments are skipped, an optional `export ` and surrounding quotes
/// are dropped.
pub fn parse_env_file(text: &str) -> Vec<(String, String)> {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .filter_map(|l| {
            let l = l.strip_prefix("export ").unwrap_or(l);
            let (k, v) = l.split_once('=')?;
            let v = v.trim();
            let v = v
                .strip_prefix('"')
                .and_then(|v| v.strip_suffix('"'))
                .or_else(|| v.strip_prefix('\'').and_then(|v| v.strip_suffix('\'')))
                .unwrap_or(v);
            Some((k.trim().to_string(), v.to_string()))
        })
        .collect()
}

/// Replaces `dest` with a copy of `src` through a temporary file and a
/// rename, so a running binary is never overwritten in place.
fn install_file(src: &Path, dest: &Path) -> Result<(), String> {
    let mut tmp = dest.as_os_str().to_owned();
    tmp.push(".new");
    let tmp = PathBuf::from(tmp);
    std::fs::copy(src, &tmp).map_err(|e| format!("cannot copy {}: {e}", src.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755))
            .map_err(|e| e.to_string())?;
    }
    std::fs::rename(&tmp, dest).map_err(|e| format!("cannot replace {}: {e}", dest.display()))
}

impl<S: Shell> Platform for Binary<S> {
    fn current(&mut self) -> Result<String, String> {
        if !self.installed.is_file() {
            return Err(format!(
                "{} not found; pass --installed with the amoeba binary the service runs",
                self.installed.display()
            ));
        }
        if !self.state_dir.is_dir() {
            return Err(format!(
                "{} not found; pass --dir",
                self.state_dir.display()
            ));
        }
        Ok(self.installed.display().to_string())
    }

    fn check_config(&mut self, target: &str) -> Result<(), String> {
        let mut cmd = Cmd::new(target, &["--check-config"]).timeout(self.check_timeout);
        cmd.env = self.service_env()?;
        match self.shell.run(&cmd) {
            Ok(_) => Ok(()),
            Err(e) if e.contains("did not finish") => Err(format!(
                "{e}; {target} may be older than `amoeba --check-config`, \
                 which upgrade needs in the target version"
            )),
            Err(e) => Err(e),
        }
    }

    fn backup(&mut self) -> Result<PathBuf, String> {
        let (bytes, _) = crate::ops::backup::create(&self.state_dir, None, self.key.key()?)?;
        private_dir(&self.backup_dir)?;
        let path = self.backup_dir.join(backup_name("binary"));
        write_private(&path, &bytes)?;
        Ok(path)
    }

    fn switch(&mut self, target: &str) -> Result<(), String> {
        let previous = self.previous_path();
        install_file(&self.installed, &previous)?;
        install_file(Path::new(target), &self.installed)?;
        let restart = self.restart_cmd.clone();
        self.sh(&restart)
    }

    fn healthy(&mut self) -> bool {
        (self.probe)()
    }

    fn rollback(&mut self, backup: &Path) -> Result<(), String> {
        if let Some(stop) = self.stop_cmd.clone() {
            // A gateway that never came up may already be stopped.
            let _ = self.sh(&stop);
        }
        let previous = self.previous_path();
        if previous.is_file() {
            std::fs::rename(&previous, &self.installed)
                .map_err(|e| format!("cannot put {} back: {e}", self.installed.display()))?;
        }
        let bytes =
            std::fs::read(backup).map_err(|e| format!("cannot read {}: {e}", backup.display()))?;
        crate::ops::backup::restore(&bytes, self.key.unlock()?, &self.state_dir, true)?;
        let restart = self.restart_cmd.clone();
        self.sh(&restart)
    }

    fn sleep(&mut self, d: Duration) {
        std::thread::sleep(d);
    }
}

#[cfg(test)]
mod tests {
    use super::super::shell::RealShell;
    use super::super::{HealthWait, Outcome, run};
    use super::*;
    use std::cell::Cell;
    use std::rc::Rc;

    #[test]
    fn env_file_lines() {
        let env = parse_env_file("# c\n\nexport A=1\nB=\"two words\"\nC='x'\nbad\n");
        assert_eq!(
            env,
            vec![
                ("A".into(), "1".into()),
                ("B".into(), "two words".into()),
                ("C".into(), "x".into())
            ]
        );
    }

    /// Real files, real backup and restore, scripts standing in for the
    /// binaries and `true` for the service manager; the health probe answers
    /// by which binary is installed.
    // @lat: [[ops#Upgrade#Binary rollback]]
    #[cfg(unix)]
    #[test]
    fn failed_health_check_puts_the_old_binary_and_state_back() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path().join("bin");
        let state = tmp.path().join("state");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(&state).unwrap();
        std::fs::write(state.join("users.json"), "old users").unwrap();

        let script = |name: &str, body: &str| {
            let p = tmp.path().join(name);
            std::fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
            p
        };
        let installed = bin.join("amoeba");
        std::fs::copy(script("old", "# old\nexit 0"), &installed).unwrap();
        // The new version passes its config check but never gets healthy,
        // and changes the state on its way.
        let new = script("new", "# new\nexit 0");

        let new_running = Rc::new(Cell::new(false));
        let seen = new_running.clone();
        let installed_probe = installed.clone();
        let state_probe = state.clone();
        let probe = Box::new(move || {
            let text = std::fs::read_to_string(&installed_probe).unwrap();
            if text.contains("# new") {
                seen.set(true);
                std::fs::write(state_probe.join("users.json"), "migrated").unwrap();
                false
            } else {
                true
            }
        });
        let mut p = Binary {
            shell: RealShell,
            installed: installed.clone(),
            state_dir: state.clone(),
            backup_dir: tmp.path().join("backups"),
            key: BackupKey::Passphrase("a long enough passphrase".into()),
            restart_cmd: "true".into(),
            stop_cmd: Some("true".into()),
            env_file: None,
            probe,
            check_timeout: Duration::from_secs(10),
        };
        let wait = HealthWait {
            timeout: Duration::from_millis(30),
            interval: Duration::from_millis(10),
            streak: 2,
        };
        let out = run(&mut p, new.to_str().unwrap(), wait).unwrap();
        assert!(new_running.get(), "the new binary was installed");
        match out {
            Outcome::RolledBack {
                healthy, backup, ..
            } => {
                assert!(healthy);
                assert!(backup.is_file());
            }
            other => panic!("{other:?}"),
        }
        assert!(
            std::fs::read_to_string(&installed)
                .unwrap()
                .contains("# old")
        );
        assert_eq!(
            std::fs::read_to_string(state.join("users.json")).unwrap(),
            "old users"
        );
        assert!(!p.previous_path().exists());
    }

    #[cfg(unix)]
    #[test]
    fn rejected_config_leaves_the_binary_alone() {
        let tmp = tempfile::tempdir().unwrap();
        let installed = tmp.path().join("amoeba");
        std::fs::write(&installed, "old").unwrap();
        let new = tmp.path().join("new");
        std::fs::write(
            &new,
            "#!/bin/sh\necho 'config error: bad toml' >&2\nexit 1\n",
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&new, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut p = Binary {
            shell: RealShell,
            installed: installed.clone(),
            state_dir: tmp.path().to_path_buf(),
            backup_dir: tmp.path().join("backups"),
            key: BackupKey::Passphrase("a long enough passphrase".into()),
            restart_cmd: "exit 1".into(),
            stop_cmd: None,
            env_file: None,
            probe: Box::new(|| true),
            check_timeout: Duration::from_secs(10),
        };
        let err = run(&mut p, new.to_str().unwrap(), HealthWait::default()).unwrap_err();
        assert!(err.to_string().contains("bad toml"), "{err}");
        assert_eq!(std::fs::read_to_string(&installed).unwrap(), "old");
        assert!(!tmp.path().join("backups").exists());
    }
}
