//! Running approved scripts from `sandbox` skills (AMOEBA-20). This is the
//! one case where Amoeba runs a skill's code itself, so it can truthfully
//! record "ok" and "failed".
//!
//! An admin approves each script with its runtime, input schema and
//! limits. The script and its hash come from the published version; the
//! caller sends only JSON input, never code, a command or a path. Input
//! goes to the script on standard input. Each run gets one record with
//! its outcome, never its input, output or error text.
//!
//! The isolation itself belongs to the gateway, behind [`Runner`]: a new
//! container per run, no network, no secrets or data folders. The skills
//! service never gets the Docker socket. Until the gateway offers that,
//! no runner is configured and runs are refused.

use crate::validate::SkillFile;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;

pub const MAX_TIMEOUT_SECONDS: u32 = 300;
pub const MIN_MEMORY_MB: u32 = 64;
pub const MAX_MEMORY_MB: u32 = 2048;
/// Input larger than this is refused before anything starts.
pub const MAX_INPUT_BYTES: usize = 256 * 1024;
/// Output past this is cut off, like catalog tool responses.
pub const MAX_OUTPUT_BYTES: usize = 256 * 1024;
const MAX_ERROR_BYTES: usize = 4 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Runtime {
    Python,
    Node,
}

/// What an admin approved for one script.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScriptSettings {
    pub runtime: Runtime,
    /// JSON Schema of the input object.
    #[serde(default = "object_schema")]
    pub input: Value,
    #[serde(default = "default_timeout")]
    pub timeout_seconds: u32,
    #[serde(default = "default_memory")]
    pub memory_mb: u32,
}

fn object_schema() -> Value {
    serde_json::json!({ "type": "object" })
}
fn default_timeout() -> u32 {
    60
}
fn default_memory() -> u32 {
    512
}

/// A script as the catalog lists it.
#[derive(Debug, Clone, Serialize)]
pub struct ScriptInfo {
    pub settings: ScriptSettings,
    /// Covers the script and its settings, so changing either needs
    /// approval again.
    pub hash: String,
    /// The action id, `run-<file stem>`.
    pub action: String,
}

/// `run-<stem>` for `scripts/extract.py`: lowercase letters, digits and
/// hyphens.
pub fn action_id(path: &str) -> String {
    let file = path.rsplit('/').next().unwrap_or(path);
    let stem = file.rsplit_once('.').map_or(file, |(s, _)| s);
    let stem: String = stem
        .to_ascii_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    format!("run-{}", stem.trim_matches('-'))
}

fn hash(content: &str, settings: &ScriptSettings) -> String {
    let mut h = Sha256::new();
    h.update(content.as_bytes());
    h.update([0]);
    h.update(serde_json::to_vec(settings).unwrap_or_default());
    h.finalize()
        .iter()
        .take(6)
        .map(|b| format!("{b:02x}"))
        .collect()
}

pub fn script_infos(
    files: &[SkillFile],
    scripts: &BTreeMap<String, ScriptSettings>,
) -> BTreeMap<String, ScriptInfo> {
    scripts
        .iter()
        .filter_map(|(path, settings)| {
            let file = files.iter().find(|f| &f.path == path)?;
            Some((
                path.clone(),
                ScriptInfo {
                    settings: settings.clone(),
                    hash: hash(&file.content, settings),
                    action: action_id(path),
                },
            ))
        })
        .collect()
}

/// Checks the admin's script settings against the skill's files.
pub fn validate_scripts(
    files: &[SkillFile],
    scripts: &BTreeMap<String, ScriptSettings>,
) -> Result<(), Vec<String>> {
    let mut errors = Vec::new();
    let mut actions = BTreeMap::new();
    for (path, s) in scripts {
        if !files.iter().any(|f| &f.path == path) {
            errors.push(format!("{path} is not a file of this skill"));
            continue;
        }
        let ext = path.rsplit_once('.').map(|(_, e)| e).unwrap_or_default();
        let fits = match s.runtime {
            Runtime::Python => ext == "py",
            Runtime::Node => matches!(ext, "js" | "mjs" | "cjs"),
        };
        if !fits {
            errors.push(format!(
                "{path} does not look like a {:?} script",
                s.runtime
            ));
        }
        if s.timeout_seconds == 0 || s.timeout_seconds > MAX_TIMEOUT_SECONDS {
            errors.push(format!(
                "{path}: timeout_seconds must be 1 to {MAX_TIMEOUT_SECONDS}"
            ));
        }
        if !(MIN_MEMORY_MB..=MAX_MEMORY_MB).contains(&s.memory_mb) {
            errors.push(format!(
                "{path}: memory_mb must be {MIN_MEMORY_MB} to {MAX_MEMORY_MB}"
            ));
        }
        if s.input.get("type").and_then(Value::as_str) != Some("object") {
            errors.push(format!("{path}: input must be an object schema"));
        }
        if let Some(other) = actions.insert(action_id(path), path) {
            errors.push(format!("{path} and {other} would get the same tool name"));
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

fn type_ok(kind: &str, v: &Value) -> bool {
    match kind {
        "string" => v.is_string(),
        "number" => v.is_number(),
        "integer" => v.is_i64() || v.is_u64(),
        "boolean" => v.is_boolean(),
        "object" => v.is_object(),
        "array" => v.is_array(),
        "null" => v.is_null(),
        _ => true,
    }
}

/// Checks input against the approved schema's top level: an object, the
/// `required` properties, each property's `type`, and no others when
/// `additionalProperties` is false.
pub fn check_input(schema: &Value, input: &Value) -> Result<(), String> {
    let Some(obj) = input.as_object() else {
        return Err("input must be a JSON object".into());
    };
    let props = schema.get("properties").and_then(Value::as_object);
    if let Some(required) = schema.get("required").and_then(Value::as_array) {
        for r in required.iter().filter_map(Value::as_str) {
            if !obj.contains_key(r) {
                return Err(format!("input is missing {r}"));
            }
        }
    }
    for (k, v) in obj {
        match props.and_then(|p| p.get(k)) {
            Some(p) => {
                if let Some(kind) = p.get("type").and_then(Value::as_str)
                    && !type_ok(kind, v)
                {
                    return Err(format!("input {k} must be a {kind}"));
                }
            }
            None if schema.get("additionalProperties") == Some(&Value::Bool(false)) => {
                return Err(format!("input has an unknown field {k}"));
            }
            None => {}
        }
    }
    Ok(())
}

/// What a runner is asked to do: one script, as published, with input.
#[derive(Debug, Clone)]
pub struct RunRequest {
    pub runtime: Runtime,
    pub file_name: String,
    pub script: String,
    /// Sent to the script on standard input, as JSON.
    pub input: Vec<u8>,
    pub timeout_seconds: u32,
    pub memory_mb: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// Finished with exit code 0. Not proof the answer is right.
    Ok,
    Failed,
    TimedOut,
    OutOfMemory,
    Refused,
}

#[derive(Debug, Clone)]
pub struct RunResult {
    pub outcome: Outcome,
    pub exit_code: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

/// Runs one script in isolation: a fresh environment per run with no
/// network, no secrets, no data folders and no access to `skills.git`,
/// stopped with its children at the timeout.
pub trait Runner: Send + Sync {
    fn run(&self, request: RunRequest) -> RunResult;
}

/// One record per run, without input, output or error text.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RunRecord {
    pub id: String,
    pub user: String,
    pub skill: String,
    pub version: String,
    pub script: String,
    pub script_hash: String,
    pub started_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    /// `None` while running.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<Outcome>,
    /// Why a run without a normal end got its outcome.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// Run records in a JSON-lines file: a "started" line, then a finished
/// one with the same id. On start, runs that never finished (the service
/// or gateway stopped) are closed as failed, so every run has an outcome.
pub struct RunLog {
    path: PathBuf,
    lock: Mutex<()>,
}

impl RunLog {
    pub fn open(path: impl Into<PathBuf>) -> std::io::Result<Self> {
        let log = RunLog {
            path: path.into(),
            lock: Mutex::new(()),
        };
        let open: Vec<RunRecord> = log.unfinished()?;
        for mut r in open {
            r.outcome = Some(Outcome::Failed);
            r.note = Some("interrupted: the service stopped during the run".into());
            log.append(&r)?;
        }
        Ok(log)
    }

    fn append(&self, r: &RunRecord) -> std::io::Result<()> {
        let _g = self.lock.lock().unwrap_or_else(|p| p.into_inner());
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)?;
        let mut line = serde_json::to_vec(r).map_err(std::io::Error::other)?;
        line.push(b'\n');
        f.write_all(&line)
    }

    /// The final state of each run, oldest first.
    pub fn records(&self) -> std::io::Result<Vec<RunRecord>> {
        let text = match std::fs::read_to_string(&self.path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e),
        };
        let mut order = Vec::new();
        let mut last: BTreeMap<String, RunRecord> = BTreeMap::new();
        for line in text.lines() {
            let Ok(r) = serde_json::from_str::<RunRecord>(line) else {
                continue;
            };
            if !last.contains_key(&r.id) {
                order.push(r.id.clone());
            }
            last.insert(r.id.clone(), r);
        }
        Ok(order
            .into_iter()
            .filter_map(|id| last.remove(&id))
            .collect())
    }

    fn unfinished(&self) -> std::io::Result<Vec<RunRecord>> {
        Ok(self
            .records()?
            .into_iter()
            .filter(|r| r.outcome.is_none())
            .collect())
    }

    pub fn start(&self, r: &RunRecord) -> std::io::Result<()> {
        self.append(r)
    }

    pub fn finish(&self, r: &RunRecord) -> std::io::Result<()> {
        self.append(r)
    }
}

/// Cuts text to `max` bytes on a character boundary.
pub fn cut(bytes: &[u8], max: usize) -> (String, bool) {
    let text = String::from_utf8_lossy(bytes);
    if text.len() <= max {
        return (text.into_owned(), false);
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    (text[..end].to_string(), true)
}

pub fn error_text(stderr: &[u8]) -> String {
    cut(stderr, MAX_ERROR_BYTES).0
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn settings(runtime: Runtime) -> ScriptSettings {
        ScriptSettings {
            runtime,
            input: json!({"type":"object","properties":{"text":{"type":"string"}},"required":["text"],"additionalProperties":false}),
            timeout_seconds: 60,
            memory_mb: 512,
        }
    }

    fn files() -> Vec<SkillFile> {
        vec![SkillFile {
            path: "scripts/extract.py".into(),
            content: "print(1)".into(),
        }]
    }

    #[test]
    fn validates_script_settings() {
        let mut ok = BTreeMap::new();
        ok.insert("scripts/extract.py".to_string(), settings(Runtime::Python));
        assert!(validate_scripts(&files(), &ok).is_ok());
        let mut bad = BTreeMap::new();
        bad.insert("scripts/extract.py".to_string(), settings(Runtime::Node));
        bad.insert("scripts/missing.py".to_string(), settings(Runtime::Python));
        let errs = validate_scripts(&files(), &bad).unwrap_err();
        assert_eq!(errs.len(), 2);
        let mut limits = settings(Runtime::Python);
        limits.timeout_seconds = 0;
        limits.memory_mb = 10_000;
        let mut m = BTreeMap::new();
        m.insert("scripts/extract.py".to_string(), limits);
        assert_eq!(validate_scripts(&files(), &m).unwrap_err().len(), 2);
    }

    #[test]
    fn checks_input_against_the_schema() {
        let s = settings(Runtime::Python).input;
        assert!(check_input(&s, &json!({"text":"a; rm -rf /"})).is_ok());
        assert!(check_input(&s, &json!({})).is_err());
        assert!(check_input(&s, &json!({"text": 1})).is_err());
        assert!(check_input(&s, &json!({"text":"a","x":1})).is_err());
        assert!(check_input(&s, &json!("text")).is_err());
    }

    #[test]
    fn hash_covers_script_and_settings() {
        let a = settings(Runtime::Python);
        let mut b = a.clone();
        b.timeout_seconds = 30;
        assert_ne!(hash("x", &a), hash("x", &b));
        assert_ne!(hash("x", &a), hash("y", &a));
        assert_eq!(
            action_id("scripts/Extract_Invoice.py"),
            "run-extract-invoice"
        );
    }

    // @lat: [[skills#Sandboxed scripts#Every run has one record]]
    #[test]
    fn interrupted_runs_are_closed_on_start() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("runs.jsonl");
        let log = RunLog::open(&path).unwrap();
        let mut r = RunRecord {
            id: "r1".into(),
            user: "alice".into(),
            skill: "extract".into(),
            version: "v".into(),
            script: "scripts/extract.py".into(),
            script_hash: "h".into(),
            started_at: 1,
            duration_ms: None,
            exit_code: None,
            outcome: None,
            note: None,
        };
        log.start(&r).unwrap();
        r.id = "r2".into();
        log.start(&r).unwrap();
        r.outcome = Some(Outcome::Ok);
        r.exit_code = Some(0);
        log.finish(&r).unwrap();
        drop(log);
        let log = RunLog::open(&path).unwrap();
        let records = log.records().unwrap();
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].outcome, Some(Outcome::Failed));
        assert!(records[0].note.as_deref().unwrap().contains("interrupted"));
        assert_eq!(records[1].outcome, Some(Outcome::Ok));
    }
}
