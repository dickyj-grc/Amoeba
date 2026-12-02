//! Task-aware scale-to-zero: the reaper never stops an MCP app while one of
//! its tasks is still running, or while a finished task's result has not
//! been collected yet.
//!
//! With MCP Tasks a `tools/call` can return at once with a task handle and
//! keep working in the background; the client polls `tasks/get` and fetches
//! the result later. Between polls no request is in flight, so an idle timer
//! alone would stop the container mid-task and the result would be lost.
//!
//! The gateway already sees every response, so [`TaskTap`] reads MCP
//! responses (JSON or SSE) as they stream past, without changing them, and
//! [`TaskTracker`] keeps the open task ids per service. Both shapes are
//! understood: the 2025-11-25 core spec (`result.task`, `ttl`) and the Tasks
//! extension (`resultType: "task"`, `ttlMs`).
//!
//! A task is held until it reaches a terminal state and its result has been
//! delivered, it is cancelled, or its TTL runs out (capped at
//! `AMOEBA_TASK_MAX_HOLD_SECONDS`, 24 h by default), so a client that walks
//! away cannot keep a container up forever. The list is persisted so a
//! gateway restart does not forget running tasks.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tracing::{info, warn};

const DEFAULT_MAX_HOLD_SECS: u64 = 24 * 3600;
/// How long a finished task's result is waited for, when the result is not
/// in the status response itself (the 2025-11-25 `tasks/result` flow).
const RESULT_GRACE_SECS: u64 = 600;
const MAX_TASKS_PER_SERVICE: usize = 1000;
/// Responses larger than this are not inspected (and pass through as is).
const MAX_INSPECTED_BYTES: usize = 1024 * 1024;
const RELATED_TASK_META: &str = "io.modelcontextprotocol/related-task";

fn max_hold_secs() -> u64 {
    std::env::var("AMOEBA_TASK_MAX_HOLD_SECONDS")
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|v| *v > 0)
        .unwrap_or(DEFAULT_MAX_HOLD_SECS)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Phase {
    /// `working` or `input_required`.
    Running,
    /// Terminal, result not collected yet.
    AwaitingResult,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenTask {
    pub phase: Phase,
    /// Unix seconds after which the task no longer holds the app.
    pub hold_until: u64,
}

/// What one MCP message says about a task.
#[derive(Debug, PartialEq, Eq)]
pub enum TaskEvent {
    /// Created or still running; `ttl_secs` when the server gave one.
    Running { id: String, ttl_secs: Option<u64> },
    /// Terminal, but the result still has to be fetched.
    Finished { id: String },
    /// Terminal with the result delivered, or cancelled: let go.
    Closed { id: String },
}

fn task_ttl_secs(task: &Value) -> Option<u64> {
    let ms = task
        .get("ttlMs")
        .or_else(|| task.get("ttl"))
        .and_then(Value::as_u64)?;
    Some(ms.div_ceil(1000))
}

/// Reads a task object (`taskId` + `status`), as in a CreateTaskResult,
/// a `tasks/get` or `tasks/cancel` result, or a status notification.
fn event_from_task(task: &Value) -> Option<TaskEvent> {
    let id = task.get("taskId")?.as_str()?.to_string();
    let status = task.get("status")?.as_str()?;
    Some(match status {
        "working" | "input_required" => TaskEvent::Running {
            id,
            ttl_secs: task_ttl_secs(task),
        },
        "cancelled" => TaskEvent::Closed { id },
        "completed" | "failed" => {
            // The extension returns the outcome with the terminal status.
            if task.get("result").is_some() || task.get("error").is_some() {
                TaskEvent::Closed { id }
            } else {
                TaskEvent::Finished { id }
            }
        }
        _ => return None,
    })
}

/// What a JSON-RPC message (response or notification) says about tasks.
pub fn events_in(message: &Value) -> Vec<TaskEvent> {
    match message {
        Value::Array(batch) => batch.iter().flat_map(events_in).collect(),
        Value::Object(obj) => {
            if obj.get("method").and_then(Value::as_str) == Some("notifications/tasks/status")
                || obj.get("method").and_then(Value::as_str) == Some("notifications/tasks")
            {
                return obj
                    .get("params")
                    .and_then(event_from_task)
                    .into_iter()
                    .collect();
            }
            let Some(result) = obj.get("result") else {
                return Vec::new();
            };
            // tasks/result (2025-11-25): the operation's own result, tagged
            // with the task it belongs to.
            if let Some(id) = result
                .get("_meta")
                .and_then(|m| m.get(RELATED_TASK_META))
                .and_then(|r| r.get("taskId"))
                .and_then(Value::as_str)
                && result.get("taskId").is_none()
                && result.get("task").is_none()
            {
                return vec![TaskEvent::Closed { id: id.to_string() }];
            }
            if let Some(task) = result.get("task") {
                return event_from_task(task).into_iter().collect();
            }
            event_from_task(result).into_iter().collect()
        }
        _ => Vec::new(),
    }
}

#[derive(Default)]
pub struct TaskTracker {
    open: Mutex<HashMap<String, HashMap<String, OpenTask>>>,
    persist_path: Option<PathBuf>,
}

impl TaskTracker {
    pub fn in_memory() -> Self {
        Self::default()
    }

    pub fn persistent(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        let open = std::fs::read_to_string(&path)
            .ok()
            .and_then(|c| serde_json::from_str(&c).ok())
            .unwrap_or_default();
        Self {
            open: Mutex::new(open),
            persist_path: Some(path),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, HashMap<String, OpenTask>>> {
        self.open.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Applies what a message said. Returns whether anything changed.
    pub fn apply(&self, service: &str, event: TaskEvent, now: u64) -> bool {
        let cap = now + max_hold_secs();
        let changed = {
            let mut open = self.lock();
            let tasks = open.entry(service.to_string()).or_default();
            match event {
                TaskEvent::Running { id, ttl_secs } => {
                    let hold_until = ttl_secs.map_or(cap, |t| (now + t).min(cap));
                    let full = tasks.len() >= MAX_TASKS_PER_SERVICE;
                    match tasks.get_mut(&id) {
                        Some(task) => {
                            task.phase = Phase::Running;
                            task.hold_until = task.hold_until.max(hold_until);
                            false
                        }
                        None if full => {
                            warn!(service, "too many open MCP tasks; not holding task {id}");
                            false
                        }
                        None => {
                            info!(service, task = %id, "🧵 MCP task started; holding the app until it finishes");
                            tasks.insert(
                                id,
                                OpenTask {
                                    phase: Phase::Running,
                                    hold_until,
                                },
                            );
                            true
                        }
                    }
                }
                TaskEvent::Finished { id } => {
                    let until = (now + RESULT_GRACE_SECS).min(cap);
                    let task = tasks.entry(id).or_insert(OpenTask {
                        phase: Phase::AwaitingResult,
                        hold_until: until,
                    });
                    let changed = task.phase != Phase::AwaitingResult;
                    task.phase = Phase::AwaitingResult;
                    task.hold_until = until;
                    changed
                }
                TaskEvent::Closed { id } => {
                    let removed = tasks.remove(&id).is_some();
                    if removed {
                        info!(service, task = %id, "MCP task done");
                    }
                    removed
                }
            }
        };
        if changed {
            self.persist();
        }
        changed
    }

    /// Whether `service` has a task that still holds it. Drops expired ones.
    pub fn holds(&self, service: &str, now: u64) -> bool {
        self.open_count(service, now) > 0
    }

    pub fn open_count(&self, service: &str, now: u64) -> usize {
        let (count, pruned) = {
            let mut open = self.lock();
            let Some(tasks) = open.get_mut(service) else {
                return 0;
            };
            let before = tasks.len();
            tasks.retain(|_, t| t.hold_until > now);
            (tasks.len(), tasks.len() != before)
        };
        if pruned {
            self.persist();
        }
        count
    }

    /// Writes the open tasks to disk now, e.g. on shutdown.
    pub fn flush(&self) {
        self.persist();
    }

    /// Forgets a service's tasks, e.g. when it is uninstalled.
    pub fn forget(&self, service: &str) {
        if self.lock().remove(service).is_some() {
            self.persist();
        }
    }

    fn persist(&self) {
        let Some(path) = &self.persist_path else {
            return;
        };
        let content = {
            let mut open = self.lock();
            open.retain(|_, tasks| !tasks.is_empty());
            serde_json::to_string_pretty(&*open)
        };
        let Ok(content) = content else {
            return;
        };
        let tmp = path.with_extension("tmp");
        if let Err(e) = std::fs::write(&tmp, content) {
            warn!("failed to write open MCP tasks {tmp:?}: {e}");
            return;
        }
        if let Err(e) = std::fs::rename(&tmp, path) {
            warn!("failed to replace open MCP tasks {path:?}: {e}");
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Format {
    Json,
    Sse,
}

/// Watches one response body as it streams to the client and reports task
/// events to the tracker. It never alters or delays the bytes.
pub struct TaskTap {
    tracker: Arc<TaskTracker>,
    service: String,
    format: Format,
    buffer: Vec<u8>,
    seen: usize,
    /// For JSON with a `Content-Length`: parse as soon as it is all here.
    expected: Option<usize>,
}

impl TaskTap {
    /// A tap for a response with this `Content-Type`, or `None` when the
    /// response cannot carry MCP messages.
    pub fn new(
        tracker: Arc<TaskTracker>,
        service: &str,
        content_type: Option<&str>,
        content_length: Option<u64>,
    ) -> Option<Self> {
        let ct = content_type?.to_ascii_lowercase();
        let format = if ct.starts_with("text/event-stream") {
            Format::Sse
        } else if ct.starts_with("application/json") {
            Format::Json
        } else {
            return None;
        };
        Some(Self {
            tracker,
            service: service.to_string(),
            format,
            buffer: Vec::new(),
            seen: 0,
            expected: content_length.map(|l| l as usize),
        })
    }

    pub fn feed(&mut self, chunk: &[u8]) {
        self.seen += chunk.len();
        if self.format == Format::Json {
            if self.seen <= MAX_INSPECTED_BYTES {
                self.buffer.extend_from_slice(chunk);
                if self.expected == Some(self.seen) {
                    let body = std::mem::take(&mut self.buffer);
                    self.message(&body);
                }
            } else {
                self.buffer = Vec::new();
            }
            return;
        }
        self.buffer.extend_from_slice(chunk);
        // One SSE event ends at a blank line.
        while let Some(end) = find_event_end(&self.buffer) {
            let event: Vec<u8> = self.buffer.drain(..end.0 + end.1).collect();
            self.sse_event(&event[..end.0]);
        }
        if self.buffer.len() > MAX_INSPECTED_BYTES {
            // An event this large is not a task message; skip it.
            self.buffer.clear();
        }
    }

    fn sse_event(&self, event: &[u8]) {
        let text = String::from_utf8_lossy(event);
        let data: Vec<&str> = text
            .lines()
            .filter_map(|l| l.strip_prefix("data:"))
            .map(|d| d.strip_prefix(' ').unwrap_or(d))
            .collect();
        if !data.is_empty() {
            self.message(data.join("\n").as_bytes());
        }
    }

    fn message(&self, bytes: &[u8]) {
        let Ok(value) = serde_json::from_slice::<Value>(bytes) else {
            return;
        };
        let now = crate::lifecycle::container::now_unix();
        for event in events_in(&value) {
            self.tracker.apply(&self.service, event, now);
        }
    }
}

impl Drop for TaskTap {
    fn drop(&mut self) {
        match self.format {
            Format::Json if !self.buffer.is_empty() && self.seen <= MAX_INSPECTED_BYTES => {
                let body = std::mem::take(&mut self.buffer);
                self.message(&body);
            }
            Format::Sse if !self.buffer.is_empty() => {
                let rest = std::mem::take(&mut self.buffer);
                self.sse_event(&rest);
            }
            _ => {}
        }
    }
}

/// `(index of the blank line, its length)` for the first complete event.
fn find_event_end(buf: &[u8]) -> Option<(usize, usize)> {
    let lf = buf.windows(2).position(|w| w == b"\n\n").map(|i| (i, 2));
    let crlf = buf
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|i| (i, 4));
    match (lf, crlf) {
        (Some(a), Some(b)) => Some(if a.0 <= b.0 { a } else { b }),
        (a, b) => a.or(b),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn reads_both_task_shapes() {
        // 2025-11-25 CreateTaskResult.
        let created = json!({"jsonrpc":"2.0","id":1,"result":{"task":{"taskId":"t1","status":"working","ttl":60000,"pollInterval":5000}}});
        assert_eq!(
            events_in(&created),
            vec![TaskEvent::Running {
                id: "t1".into(),
                ttl_secs: Some(60)
            }]
        );
        // Extension CreateTaskResult.
        let ext = json!({"jsonrpc":"2.0","id":1,"result":{"resultType":"task","taskId":"t2","status":"working","ttlMs":1500}});
        assert_eq!(
            events_in(&ext),
            vec![TaskEvent::Running {
                id: "t2".into(),
                ttl_secs: Some(2)
            }]
        );
        // tasks/get, terminal without the result, then tasks/result.
        let done = json!({"jsonrpc":"2.0","id":2,"result":{"taskId":"t1","status":"completed"}});
        assert_eq!(
            events_in(&done),
            vec![TaskEvent::Finished { id: "t1".into() }]
        );
        let result = json!({"jsonrpc":"2.0","id":3,"result":{"content":[],"_meta":{"io.modelcontextprotocol/related-task":{"taskId":"t1"}}}});
        assert_eq!(
            events_in(&result),
            vec![TaskEvent::Closed { id: "t1".into() }]
        );
        // Extension: terminal status carries the result.
        let ext_done = json!({"jsonrpc":"2.0","id":4,"result":{"taskId":"t2","status":"completed","result":{"content":[]}}});
        assert_eq!(
            events_in(&ext_done),
            vec![TaskEvent::Closed { id: "t2".into() }]
        );
        let note = json!({"jsonrpc":"2.0","method":"notifications/tasks/status","params":{"taskId":"t3","status":"cancelled"}});
        assert_eq!(
            events_in(&note),
            vec![TaskEvent::Closed { id: "t3".into() }]
        );
        // An ordinary tool result says nothing.
        assert!(events_in(&json!({"jsonrpc":"2.0","id":5,"result":{"content":[]}})).is_empty());
    }

    // @lat: [[gateway#Task-aware scale-to-zero#Running tasks hold the app]]
    #[test]
    fn holds_until_the_result_is_collected_or_the_ttl_ends() {
        let tracker = TaskTracker::in_memory();
        let now = 1_000;
        tracker.apply(
            "svc",
            TaskEvent::Running {
                id: "t".into(),
                ttl_secs: Some(3600),
            },
            now,
        );
        assert!(tracker.holds("svc", now + 100));
        assert!(!tracker.holds("other", now));

        tracker.apply("svc", TaskEvent::Finished { id: "t".into() }, now + 200);
        assert!(tracker.holds("svc", now + 300));
        // The result was never fetched: let go after the grace period.
        assert!(!tracker.holds("svc", now + 200 + RESULT_GRACE_SECS));

        tracker.apply(
            "svc",
            TaskEvent::Running {
                id: "u".into(),
                ttl_secs: Some(60),
            },
            now,
        );
        assert!(!tracker.holds("svc", now + 61), "TTL ends the hold");

        tracker.apply(
            "svc",
            TaskEvent::Running {
                id: "v".into(),
                ttl_secs: None,
            },
            now,
        );
        tracker.apply("svc", TaskEvent::Closed { id: "v".into() }, now + 1);
        assert!(!tracker.holds("svc", now + 2));
    }

    #[test]
    fn survives_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("open_tasks.json");
        let tracker = TaskTracker::persistent(&path);
        let now = crate::lifecycle::container::now_unix();
        tracker.apply(
            "svc",
            TaskEvent::Running {
                id: "t".into(),
                ttl_secs: Some(600),
            },
            now,
        );
        assert!(TaskTracker::persistent(&path).holds("svc", now + 1));
    }

    #[test]
    fn taps_sse_and_json_bodies() {
        let tracker = Arc::new(TaskTracker::in_memory());
        {
            let mut tap =
                TaskTap::new(tracker.clone(), "svc", Some("text/event-stream"), None).unwrap();
            let event = b"event: message\r\ndata: {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"task\":{\"taskId\":\"a\",\"status\":\"working\",\"ttl\":60000}}}\r\n\r\n";
            // Split mid-event, as the network would.
            tap.feed(&event[..30]);
            assert!(!tracker.holds("svc", crate::lifecycle::container::now_unix()));
            tap.feed(&event[30..]);
            assert!(tracker.holds("svc", crate::lifecycle::container::now_unix()));
        }
        {
            let mut tap =
                TaskTap::new(tracker.clone(), "svc", Some("application/json"), None).unwrap();
            tap.feed(br#"{"jsonrpc":"2.0","id":2,"result":{"taskId":"a","#);
            tap.feed(br#""status":"cancelled"}}"#);
        } // parsed when the body ends
        assert!(!tracker.holds("svc", crate::lifecycle::container::now_unix()));
        assert!(TaskTap::new(tracker, "svc", Some("text/html"), None).is_none());
    }
}
