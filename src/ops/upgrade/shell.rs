//! Running commands and probing health for the upgrade platforms. Commands go
//! through [`Shell`] so tests can check what would run without running it.

use std::io::{Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// One command: program, arguments, optional stdin, extra environment.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Cmd {
    pub program: String,
    pub args: Vec<String>,
    pub stdin: Option<Vec<u8>>,
    pub env: Vec<(String, String)>,
    /// Killed after this long; `None` waits.
    pub timeout: Option<Duration>,
}

impl Cmd {
    pub fn new(program: &str, args: &[&str]) -> Self {
        Self {
            program: program.to_string(),
            args: args.iter().map(|a| a.to_string()).collect(),
            ..Default::default()
        }
    }

    pub fn arg(mut self, a: impl Into<String>) -> Self {
        self.args.push(a.into());
        self
    }

    pub fn env(mut self, k: &str, v: &str) -> Self {
        self.env.push((k.to_string(), v.to_string()));
        self
    }

    pub fn stdin(mut self, bytes: Vec<u8>) -> Self {
        self.stdin = Some(bytes);
        self
    }

    pub fn timeout(mut self, d: Duration) -> Self {
        self.timeout = Some(d);
        self
    }

    /// The command line, for messages (never holds secrets: they go in `env`).
    pub fn line(&self) -> String {
        std::iter::once(self.program.as_str())
            .chain(self.args.iter().map(String::as_str))
            .collect::<Vec<_>>()
            .join(" ")
    }
}

pub trait Shell {
    /// Runs `cmd` and returns its stdout, or an error with its stderr when it
    /// exits non-zero, cannot start or runs past its timeout.
    fn run(&mut self, cmd: &Cmd) -> Result<Vec<u8>, String>;
}

/// Runs commands for real. `AMOEBA_VERSION` is removed from every child's
/// environment, so the one in the Compose `.env` file is the one used.
pub struct RealShell;

impl Shell for RealShell {
    fn run(&mut self, cmd: &Cmd) -> Result<Vec<u8>, String> {
        let mut child = Command::new(&cmd.program)
            .args(&cmd.args)
            .envs(cmd.env.iter().map(|(k, v)| (k, v)))
            .env_remove("AMOEBA_VERSION")
            .stdin(if cmd.stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("cannot run {}: {e}", cmd.program))?;

        let stdin = child.stdin.take();
        let input = cmd.stdin.clone();
        let writer = std::thread::spawn(move || {
            if let (Some(mut pipe), Some(bytes)) = (stdin, input) {
                let _ = pipe.write_all(&bytes);
            }
        });
        let mut out_pipe = child.stdout.take().expect("piped");
        let reader = std::thread::spawn(move || {
            let mut out = Vec::new();
            let _ = out_pipe.read_to_end(&mut out);
            out
        });
        let mut err_pipe = child.stderr.take().expect("piped");
        let err_reader = std::thread::spawn(move || {
            let mut err = Vec::new();
            let _ = err_pipe.read_to_end(&mut err);
            err
        });

        let start = Instant::now();
        let status = loop {
            if let Some(status) = child.try_wait().map_err(|e| e.to_string())? {
                break status;
            }
            if cmd.timeout.is_some_and(|t| start.elapsed() > t) {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!(
                    "{} did not finish within {} s",
                    cmd.line(),
                    cmd.timeout.unwrap_or_default().as_secs()
                ));
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        let _ = writer.join();
        let out = reader.join().unwrap_or_default();
        let err = err_reader.join().unwrap_or_default();
        if status.success() {
            Ok(out)
        } else {
            let err = String::from_utf8_lossy(&err);
            let out_text = String::from_utf8_lossy(&out);
            let detail = [err.trim(), out_text.trim()]
                .into_iter()
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join("\n  ");
            Err(format!("{} failed ({status}): {detail}", cmd.line()))
        }
    }
}

/// `GET <url>` answering 2xx within a few seconds.
pub struct HttpProbe {
    url: String,
    rt: tokio::runtime::Runtime,
    client: reqwest::Client,
}

impl HttpProbe {
    pub fn new(url: &str) -> Result<Self, String> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| e.to_string())?;
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(3))
            .build()
            .map_err(|e| e.to_string())?;
        Ok(Self {
            url: url.to_string(),
            rt,
            client,
        })
    }

    pub fn check(&self) -> bool {
        self.rt.block_on(async {
            self.client
                .get(&self.url)
                .send()
                .await
                .is_ok_and(|r| r.status().is_success())
        })
    }
}

/// Writes `bytes` readable by the owner only.
pub fn write_private(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(path)
        .map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    file.write_all(bytes)
        .map_err(|e| format!("cannot write {}: {e}", path.display()))
}

/// Creates `dir` (owner only) for backups.
pub fn private_dir(dir: &Path) -> Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
            .map_err(|e| format!("cannot restrict {}: {e}", dir.display()))?;
    }
    Ok(())
}

/// A backup file name with the time and what it was taken from.
pub fn backup_name(label: &str) -> String {
    let safe: String = label
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '-' {
                c
            } else {
                '-'
            }
        })
        .collect();
    format!(
        "amoeba-pre-upgrade-{}-{safe}.age",
        crate::lifecycle::container::now_unix()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn real_shell_reports_failure_and_timeout() {
        let mut sh = RealShell;
        let out = sh
            .run(&Cmd::new("sh", &["-c", "cat"]).stdin(b"hi".to_vec()))
            .unwrap();
        assert_eq!(out, b"hi");
        let err = sh
            .run(&Cmd::new("sh", &["-c", "echo nope >&2; exit 3"]))
            .unwrap_err();
        assert!(err.contains("nope"), "{err}");
        let err = sh
            .run(&Cmd::new("sleep", &["5"]).timeout(Duration::from_millis(200)))
            .unwrap_err();
        assert!(err.contains("did not finish"), "{err}");
    }

    #[test]
    fn backup_names_are_safe_file_names() {
        let n = backup_name("ghcr.io/dickyj-grc/amoeba:0.1");
        assert!(n.starts_with("amoeba-pre-upgrade-"));
        assert!(!n.contains('/') && !n.contains(':'), "{n}");
    }
}
