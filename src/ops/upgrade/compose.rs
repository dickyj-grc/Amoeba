//! The Docker Compose install from `scripts/install.sh`: `docker-compose.yml`
//! and `.env` in `/opt/amoeba`, project `amoeba`, container `amoeba`, state
//! in the `amoeba-data` volume. The image tag is `AMOEBA_VERSION` in `.env`.

use super::shell::{Cmd, Shell, backup_name, private_dir, write_private};
use super::{BackupKey, Platform};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Name of the throwaway container that runs `amoeba --check-config`.
const CHECK_CONTAINER: &str = "amoeba-upgrade-check";
/// Where the age identity is mounted for a rollback restore.
const IDENTITY_MOUNT: &str = "/run/amoeba-upgrade-identity";

pub struct Compose<S: Shell> {
    pub shell: S,
    /// Holds `docker-compose.yml` and `.env` (`/opt/amoeba`).
    pub dir: PathBuf,
    pub container: String,
    pub backup_dir: PathBuf,
    pub key: BackupKey,
    pub probe: Box<dyn FnMut() -> bool>,
    pub check_timeout: Duration,
    prev: Option<Previous>,
}

/// What ran before the switch, to come back to.
#[derive(Debug, Clone)]
struct Previous {
    /// `ghcr.io/dickyj-grc/amoeba:0.1`, as the container was created with.
    image_ref: String,
    /// The image ID behind it, kept even when the tag moves (`0.1` → newer).
    image_id: String,
    repo: String,
    project: String,
    /// `.env` as it was; `None` when there was none.
    env_file: Option<Vec<u8>>,
}

impl<S: Shell> Compose<S> {
    pub fn new(
        shell: S,
        dir: PathBuf,
        container: String,
        backup_dir: PathBuf,
        key: BackupKey,
        probe: Box<dyn FnMut() -> bool>,
    ) -> Self {
        Self {
            shell,
            dir,
            container,
            backup_dir,
            key,
            probe,
            check_timeout: Duration::from_secs(60),
            prev: None,
        }
    }

    fn compose_file(&self) -> PathBuf {
        self.dir.join("docker-compose.yml")
    }

    fn env_path(&self) -> PathBuf {
        self.dir.join(".env")
    }

    fn compose(&self, project: &str) -> Cmd {
        Cmd::new("docker", &["compose", "-p", project, "--project-directory"])
            .arg(self.dir.display().to_string())
            .arg("-f")
            .arg(self.compose_file().display().to_string())
    }

    fn prev(&self) -> Result<&Previous, String> {
        self.prev
            .as_ref()
            .ok_or_else(|| "the running gateway was not inspected".to_string())
    }

    fn text(&mut self, cmd: &Cmd) -> Result<String, String> {
        let out = self.shell.run(cmd)?;
        Ok(String::from_utf8_lossy(&out).trim().to_string())
    }

    /// The running container's environment as an `--env-file`, so the check
    /// sees `AMOEBA_DOMAIN`, `AMOEBA_BOOTSTRAP` and the rest. Owner-only,
    /// since it may hold secrets.
    fn env_file(&mut self) -> Result<tempfile::NamedTempFile, String> {
        let json = self.text(&Cmd::new(
            "docker",
            &[
                "inspect",
                "--format",
                "{{json .Config.Env}}",
                &self.container,
            ],
        ))?;
        let vars: Vec<String> =
            serde_json::from_str(&json).map_err(|e| format!("container env: {e}"))?;
        let mut file = tempfile::NamedTempFile::new().map_err(|e| e.to_string())?;
        let body: String = vars
            .iter()
            .filter(|v| !v.starts_with("PATH=") && !v.starts_with("HOSTNAME="))
            .filter(|v| !v.contains('\n'))
            .map(|v| format!("{v}\n"))
            .collect();
        std::io::Write::write_all(&mut file, body.as_bytes()).map_err(|e| e.to_string())?;
        Ok(file)
    }
}

impl<S: Shell> Platform for Compose<S> {
    fn current(&mut self) -> Result<String, String> {
        if !self.compose_file().is_file() {
            return Err(format!(
                "{} not found: upgrade works on the install from scripts/install.sh; \
                 pass --compose-dir where docker-compose.yml and .env live",
                self.compose_file().display()
            ));
        }
        let fmt =
            "{{.Config.Image}}|{{.Image}}|{{index .Config.Labels \"com.docker.compose.project\"}}";
        let out = self.text(&Cmd::new(
            "docker",
            &["inspect", "--format", fmt, &self.container],
        ))?;
        let mut parts = out.split('|');
        let (Some(image_ref), Some(image_id)) = (parts.next(), parts.next()) else {
            return Err(format!("unexpected docker inspect output: {out}"));
        };
        let project = match parts.next() {
            Some(p) if !p.is_empty() && p != "<no value>" => p.to_string(),
            _ => {
                return Err(format!(
                    "container {} was not started by Docker Compose",
                    self.container
                ));
            }
        };
        let env_file = match std::fs::read(self.env_path()) {
            Ok(b) => Some(b),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(format!("cannot read {}: {e}", self.env_path().display())),
        };
        let label = format!("{image_ref} ({})", short_id(image_id));
        self.prev = Some(Previous {
            image_ref: image_ref.to_string(),
            image_id: image_id.to_string(),
            repo: repo_of(image_ref).to_string(),
            project,
            env_file,
        });
        Ok(label)
    }

    fn check_config(&mut self, target: &str) -> Result<(), String> {
        if !valid_tag(target) {
            return Err(format!("invalid image tag: {target}"));
        }
        let image = format!("{}:{target}", self.prev()?.repo);
        self.shell.run(&Cmd::new("docker", &["pull", &image]))?;
        let env = self.env_file()?;
        let volumes = format!("{}:ro", self.container);
        let cmd = Cmd::new(
            "docker",
            &[
                "run",
                "--rm",
                "--name",
                CHECK_CONTAINER,
                "--volumes-from",
                &volumes,
                "--env-file",
            ],
        )
        .arg(env.path().display().to_string())
        .arg("--entrypoint")
        .arg("amoeba")
        .arg(&image)
        .arg("--check-config")
        .timeout(self.check_timeout);
        match self.shell.run(&cmd) {
            Ok(_) => Ok(()),
            Err(e) => {
                // A timed-out check leaves its container behind.
                let _ = self
                    .shell
                    .run(&Cmd::new("docker", &["rm", "-f", CHECK_CONTAINER]));
                if e.contains("did not finish") {
                    Err(format!(
                        "{e}; {image} may be older than `amoeba --check-config`, \
                         which upgrade needs in the target version"
                    ))
                } else {
                    Err(e)
                }
            }
        }
    }

    fn backup(&mut self) -> Result<PathBuf, String> {
        let container = self.container.clone();
        let cmd = match &self.key {
            BackupKey::Passphrase(p) => Cmd::new(
                "docker",
                &[
                    "exec",
                    "-e",
                    "AMOEBA_BACKUP_PASSPHRASE",
                    &container,
                    "amoeba-admin",
                    "backup",
                    "-",
                ],
            )
            .env("AMOEBA_BACKUP_PASSPHRASE", p),
            BackupKey::Recipient { recipient, .. } => Cmd::new(
                "docker",
                &[
                    "exec",
                    &container,
                    "amoeba-admin",
                    "backup",
                    "-",
                    "--recipient",
                    recipient,
                ],
            ),
        };
        let bytes = self.shell.run(&cmd)?;
        if bytes.is_empty() {
            return Err("the backup came back empty".into());
        }
        private_dir(&self.backup_dir)?;
        let path = self
            .backup_dir
            .join(backup_name(&self.prev()?.image_ref.clone()));
        write_private(&path, &bytes)?;
        Ok(path)
    }

    fn switch(&mut self, target: &str) -> Result<(), String> {
        let prev = self.prev()?.clone();
        let old = prev
            .env_file
            .as_deref()
            .map(String::from_utf8_lossy)
            .unwrap_or_default();
        let new = set_env_var(&old, "AMOEBA_VERSION", target);
        write_private(&self.env_path(), new.as_bytes())?;
        let cmd = self.compose(&prev.project).arg("up").arg("-d");
        self.shell.run(&cmd).map(|_| ())
    }

    fn healthy(&mut self) -> bool {
        (self.probe)()
    }

    fn rollback(&mut self, backup: &Path) -> Result<(), String> {
        let prev = self.prev()?.clone();
        // Point the old tag at the old image again, in case the upgrade
        // pulled a newer image under the same tag.
        self.shell.run(&Cmd::new(
            "docker",
            &["tag", &prev.image_id, &prev.image_ref],
        ))?;
        match &prev.env_file {
            Some(b) => write_private(&self.env_path(), b)?,
            None => {
                let _ = std::fs::remove_file(self.env_path());
            }
        }
        // Stop the new gateway so it does not write while the state comes back.
        let _ = self
            .shell
            .run(&Cmd::new("docker", &["stop", &self.container]));

        let bytes =
            std::fs::read(backup).map_err(|e| format!("cannot read {}: {e}", backup.display()))?;
        let container = self.container.clone();
        let mut cmd = Cmd::new(
            "docker",
            &["run", "--rm", "-i", "--volumes-from", &container],
        );
        let mut restore_args = vec!["restore", "-", "--force"];
        match &self.key {
            BackupKey::Passphrase(p) => {
                cmd = cmd
                    .arg("-e")
                    .arg("AMOEBA_BACKUP_PASSPHRASE")
                    .env("AMOEBA_BACKUP_PASSPHRASE", p);
            }
            BackupKey::Recipient { identity, .. } => {
                cmd = cmd
                    .arg("-v")
                    .arg(format!("{}:{IDENTITY_MOUNT}:ro", identity.display()));
                restore_args.extend(["--identity", IDENTITY_MOUNT]);
            }
        }
        cmd = cmd
            .arg("--entrypoint")
            .arg("amoeba-admin")
            .arg(&prev.image_id);
        for a in restore_args {
            cmd = cmd.arg(a);
        }
        self.shell.run(&cmd.stdin(bytes))?;

        let up = self
            .compose(&prev.project)
            .arg("up")
            .arg("-d")
            .arg("--force-recreate");
        self.shell.run(&up).map(|_| ())
    }

    fn sleep(&mut self, d: Duration) {
        std::thread::sleep(d);
    }
}

/// `ghcr.io/x/amoeba:0.1` → `ghcr.io/x/amoeba`; a registry port is kept.
pub fn repo_of(image_ref: &str) -> &str {
    let no_digest = image_ref.split('@').next().unwrap_or(image_ref);
    match no_digest.rfind(':') {
        Some(i) if !no_digest[i..].contains('/') => &no_digest[..i],
        _ => no_digest,
    }
}

fn short_id(id: &str) -> &str {
    let hex = id.strip_prefix("sha256:").unwrap_or(id);
    &hex[..hex.len().min(12)]
}

/// The same rule as `scripts/install.sh` for `AMOEBA_VERSION`.
pub fn valid_tag(tag: &str) -> bool {
    !tag.is_empty()
        && tag.len() <= 128
        && tag
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

/// Sets `KEY=value` in a `.env` body, replacing the line that sets it or
/// adding one; every other line is kept as it was.
pub fn set_env_var(body: &str, key: &str, value: &str) -> String {
    let mut found = false;
    let mut out: Vec<String> = body
        .lines()
        .map(|line| {
            let is_key = line
                .trim_start()
                .strip_prefix(key)
                .is_some_and(|rest| rest.trim_start().starts_with('='));
            if is_key && !found {
                found = true;
                format!("{key}={value}")
            } else {
                line.to_string()
            }
        })
        .collect();
    if !found {
        out.push(format!("{key}={value}"));
    }
    out.join("\n") + "\n"
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    #[test]
    fn env_file_keeps_other_lines() {
        let body = "AMOEBA_VERSION=0.1\nAMOEBA_DOMAIN=mcp.example.com\n";
        assert_eq!(
            set_env_var(body, "AMOEBA_VERSION", "0.2.0"),
            "AMOEBA_VERSION=0.2.0\nAMOEBA_DOMAIN=mcp.example.com\n"
        );
        assert_eq!(
            set_env_var("AMOEBA_DOMAIN=x", "AMOEBA_VERSION", "0.2"),
            "AMOEBA_DOMAIN=x\nAMOEBA_VERSION=0.2\n"
        );
        // A longer name that starts the same is not the variable.
        assert_eq!(
            set_env_var("AMOEBA_VERSION_OLD=1\n", "AMOEBA_VERSION", "2"),
            "AMOEBA_VERSION_OLD=1\nAMOEBA_VERSION=2\n"
        );
    }

    #[test]
    fn repo_and_tags() {
        assert_eq!(
            repo_of("ghcr.io/dickyj-grc/amoeba:0.1"),
            "ghcr.io/dickyj-grc/amoeba"
        );
        assert_eq!(repo_of("localhost:5000/amoeba"), "localhost:5000/amoeba");
        assert_eq!(repo_of("amoeba@sha256:abc"), "amoeba");
        assert!(valid_tag("0.1.11-rc.1"));
        assert!(!valid_tag("0.1; rm -rf /"));
        assert!(!valid_tag(""));
    }

    /// Answers `docker` commands like a host running the quick start, and
    /// records them.
    #[derive(Clone, Default)]
    struct FakeDocker {
        log: Rc<RefCell<Vec<Cmd>>>,
    }

    impl Shell for FakeDocker {
        fn run(&mut self, cmd: &Cmd) -> Result<Vec<u8>, String> {
            self.log.borrow_mut().push(cmd.clone());
            let a: Vec<&str> = cmd.args.iter().map(String::as_str).collect();
            Ok(match a.as_slice() {
                ["inspect", "--format", f, _] if f.contains("json") => {
                    br#"["PATH=/usr/bin","AMOEBA_BOOTSTRAP=1","AMOEBA_SELF_CONTAINER=amoeba"]"#
                        .to_vec()
                }
                ["inspect", ..] => {
                    b"ghcr.io/dickyj-grc/amoeba:0.1|sha256:1111aaaa2222bbbb|amoeba\n".to_vec()
                }
                ["exec", ..] => b"age-encrypted-bytes".to_vec(),
                _ => Vec::new(),
            })
        }
    }

    fn setup() -> (tempfile::TempDir, Compose<FakeDocker>, FakeDocker) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("docker-compose.yml"), "services: {}\n").unwrap();
        std::fs::write(
            dir.path().join(".env"),
            "AMOEBA_VERSION=0.1\nAMOEBA_DOMAIN=\n",
        )
        .unwrap();
        let shell = FakeDocker::default();
        let c = Compose::new(
            shell.clone(),
            dir.path().to_path_buf(),
            "amoeba".into(),
            dir.path().join("backups"),
            BackupKey::Passphrase("correct horse battery".into()),
            Box::new(|| true),
        );
        (dir, c, shell)
    }

    fn lines(shell: &FakeDocker) -> Vec<String> {
        shell.log.borrow().iter().map(Cmd::line).collect()
    }

    #[test]
    fn check_runs_the_new_image_read_only_with_the_container_env() {
        let (_dir, mut c, shell) = setup();
        c.current().unwrap();
        c.check_config("0.2.0").unwrap();
        let log = lines(&shell);
        assert!(log.contains(&"docker pull ghcr.io/dickyj-grc/amoeba:0.2.0".to_string()));
        let run = log.iter().find(|l| l.starts_with("docker run")).unwrap();
        assert!(run.contains("--volumes-from amoeba:ro"), "{run}");
        assert!(
            run.ends_with("--entrypoint amoeba ghcr.io/dickyj-grc/amoeba:0.2.0 --check-config"),
            "{run}"
        );
    }

    #[test]
    fn backup_keeps_the_passphrase_off_the_command_line() {
        let (_dir, mut c, shell) = setup();
        c.current().unwrap();
        let path = c.backup().unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"age-encrypted-bytes");
        let log = shell.log.borrow();
        let exec = log.iter().find(|c| c.args[0] == "exec").unwrap();
        assert!(!exec.line().contains("correct horse"));
        assert_eq!(
            exec.env,
            vec![(
                "AMOEBA_BACKUP_PASSPHRASE".to_string(),
                "correct horse battery".to_string()
            )]
        );
    }

    // @lat: [[ops#Upgrade#Compose rollback]]
    #[test]
    fn rollback_restores_the_old_image_env_and_state() {
        let (dir, mut c, shell) = setup();
        c.current().unwrap();
        let backup = c.backup().unwrap();
        c.switch("0.2.0").unwrap();
        let env = std::fs::read_to_string(dir.path().join(".env")).unwrap();
        assert!(env.contains("AMOEBA_VERSION=0.2.0"), "{env}");

        shell.log.borrow_mut().clear();
        c.rollback(&backup).unwrap();
        let env = std::fs::read_to_string(dir.path().join(".env")).unwrap();
        assert_eq!(env, "AMOEBA_VERSION=0.1\nAMOEBA_DOMAIN=\n");

        let log = lines(&shell);
        let compose = format!(
            "docker compose -p amoeba --project-directory {d} -f {d}/docker-compose.yml",
            d = dir.path().display()
        );
        assert_eq!(
            log,
            vec![
                "docker tag sha256:1111aaaa2222bbbb ghcr.io/dickyj-grc/amoeba:0.1".to_string(),
                "docker stop amoeba".to_string(),
                "docker run --rm -i --volumes-from amoeba -e AMOEBA_BACKUP_PASSPHRASE \
                 --entrypoint amoeba-admin sha256:1111aaaa2222bbbb restore - --force"
                    .to_string(),
                format!("{compose} up -d --force-recreate"),
            ]
        );
        // The backup goes in on stdin.
        let restore = &shell.log.borrow()[2];
        assert_eq!(restore.stdin.as_deref(), Some(&b"age-encrypted-bytes"[..]));
    }

    #[test]
    fn refuses_a_host_without_the_compose_install() {
        let (dir, mut c, _shell) = setup();
        std::fs::remove_file(dir.path().join("docker-compose.yml")).unwrap();
        let err = c.current().unwrap_err();
        assert!(err.contains("--compose-dir"), "{err}");
    }
}
