//! The flow guard: stops the call that would complete a prompt-injection
//! leak.
//!
//! A leak needs three things in one agent's session: content from outside
//! (where an injected instruction hides), private data, and a way to send
//! data out. Amoeba deployed the apps, so it knows which do what
//! ([`FlowLabels`]). Per user, it remembers when calls last brought in
//! untrusted input and private data; once both are in the window, a call
//! to anything that sends out is refused (or only logged in `monitor` mode).
// @lat: [[gateway#Flow guard]]

use crate::config::schema::{FlowFlags, FlowLabels, ServiceConfig};
use serde::Serialize;
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// How long a session remembers what it read, when unset.
const DEFAULT_WINDOW_MINUTES: u64 = 60;
/// Most sessions kept; the oldest go first.
const MAX_SESSIONS: usize = 10_000;
/// Most recent decisions kept for `GET /admin/flow`.
const MAX_EVENTS: usize = 200;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    /// Refuse the call (the default).
    Enforce,
    /// Let it through but log and record what would have been refused.
    Monitor,
    /// No checks.
    Off,
}

impl Mode {
    /// `AMOEBA_FLOW_GUARD`: `enforce` (default), `monitor` or `off`.
    pub fn from_env() -> Self {
        match std::env::var("AMOEBA_FLOW_GUARD").as_deref() {
            Ok("off") => Mode::Off,
            Ok("monitor") => Mode::Monitor,
            Ok("enforce") | Err(_) => Mode::Enforce,
            Ok(other) => {
                tracing::warn!(
                    "AMOEBA_FLOW_GUARD={other} is not enforce, monitor or off; enforcing"
                );
                Mode::Enforce
            }
        }
    }
}

/// Where a session's untrusted input or private data came from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Mark {
    /// `service` or `service tool`.
    pub source: String,
    /// Unix seconds.
    pub at: u64,
    #[serde(skip)]
    instant: Instant,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct Session {
    pub untrusted: Option<Mark>,
    pub private: Option<Mark>,
    #[serde(skip)]
    last_seen: Option<Instant>,
}

/// A refused (or, in monitor mode, logged) call.
#[derive(Debug, Clone, Serialize)]
pub struct Event {
    pub at: u64,
    pub session: String,
    pub target: String,
    pub untrusted_from: String,
    pub private_from: String,
    /// `blocked`, or `would_block` in monitor mode.
    pub outcome: &'static str,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Decision {
    Allow,
    /// Refused, with the message for the caller.
    Block(String),
}

pub struct FlowGuard {
    mode: Mode,
    window: Duration,
    inner: Mutex<Inner>,
}

#[derive(Default)]
struct Inner {
    sessions: HashMap<String, Session>,
    events: Vec<Event>,
}

impl Default for FlowGuard {
    fn default() -> Self {
        let minutes = std::env::var("AMOEBA_FLOW_WINDOW_MINUTES")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .filter(|m| *m > 0)
            .unwrap_or(DEFAULT_WINDOW_MINUTES);
        Self::new(Mode::from_env(), Duration::from_secs(minutes * 60))
    }
}

/// The session a call belongs to: the user (with their org), so a refreshed
/// token, a second token, or an app calling for the user (`calls`) all count
/// as the same agent's session.
pub fn session_key(org: Option<&str>, sub: &str) -> String {
    format!("{}/{sub}", org.unwrap_or(""))
}

/// What a call can do with data: the labels of each tool it calls (falling
/// back to the app's), or the app's own when it names no tool. `None` when
/// the service has no labels at all.
pub fn call_flags(service: &ServiceConfig, tools: &[String]) -> Option<(FlowFlags, String)> {
    let labels: &FlowLabels = service.flow.as_ref()?;
    if tools.is_empty() {
        return Some((labels.app, String::new()));
    }
    let mut flags = FlowFlags::default();
    for tool in tools {
        let one = labels.tools.get(tool).copied().unwrap_or(labels.app);
        flags.private_data |= one.private_data;
        flags.untrusted_input |= one.untrusted_input;
        flags.sends_out |= one.sends_out;
    }
    Some((flags, tools.join(",")))
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

impl FlowGuard {
    pub fn new(mode: Mode, window: Duration) -> Self {
        Self {
            mode,
            window,
            inner: Mutex::new(Inner::default()),
        }
    }

    pub fn mode(&self) -> Mode {
        self.mode
    }

    pub fn window(&self) -> Duration {
        self.window
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Checks one call and, when it goes ahead, remembers what it reads.
    /// A call that sends out is refused when earlier calls in the window
    /// brought in both untrusted input and private data.
    pub fn check(&self, session: &str, target: &str, flags: FlowFlags) -> Decision {
        self.check_at(session, target, flags, Instant::now())
    }

    fn check_at(&self, session: &str, target: &str, flags: FlowFlags, now: Instant) -> Decision {
        if self.mode == Mode::Off || flags.is_empty() {
            return Decision::Allow;
        }
        let window = self.window;
        let mut inner = self.lock();
        let entry = inner.sessions.entry(session.to_string()).or_default();
        entry.last_seen = Some(now);
        let fresh = |mark: &Option<Mark>| {
            mark.as_ref()
                .filter(|m| now.duration_since(m.instant) < window)
                .cloned()
        };
        entry.untrusted = fresh(&entry.untrusted);
        entry.private = fresh(&entry.private);

        if flags.sends_out
            && let (Some(untrusted), Some(private)) = (&entry.untrusted, &entry.private)
        {
            let minutes = window.as_secs() / 60;
            let message = format!(
                "flow guard: '{target}' can send data out, and in the last {minutes} minutes this session read untrusted content (from '{}') and private data (from '{}'). A prompt hidden in that content could make the agent leak the data, so the call is refused. Start a new task later, or ask an admin to clear the session.",
                untrusted.source, private.source
            );
            let event = Event {
                at: unix_now(),
                session: session.to_string(),
                target: target.to_string(),
                untrusted_from: untrusted.source.clone(),
                private_from: private.source.clone(),
                outcome: if self.mode == Mode::Enforce {
                    "blocked"
                } else {
                    "would_block"
                },
            };
            tracing::warn!(
                session = %event.session,
                target = %event.target,
                untrusted_from = %event.untrusted_from,
                private_from = %event.private_from,
                outcome = event.outcome,
                "flow guard: send after untrusted input and private data"
            );
            inner.events.push(event);
            let excess = inner.events.len().saturating_sub(MAX_EVENTS);
            inner.events.drain(..excess);
            if self.mode == Mode::Enforce {
                return Decision::Block(message);
            }
        }

        let entry = inner.sessions.get_mut(session).expect("inserted above");
        let mark = || Mark {
            source: target.to_string(),
            at: unix_now(),
            instant: now,
        };
        if flags.untrusted_input {
            entry.untrusted = Some(mark());
        }
        if flags.private_data {
            entry.private = Some(mark());
        }
        if inner.sessions.len() > MAX_SESSIONS {
            let window = self.window;
            inner
                .sessions
                .retain(|_, s| s.last_seen.is_some_and(|t| now.duration_since(t) < window));
        }
        Decision::Allow
    }

    /// Sessions holding untrusted input or private data, and recent
    /// decisions, for `GET /admin/flow`.
    pub fn snapshot(&self) -> (Vec<(String, Session)>, Vec<Event>) {
        let now = Instant::now();
        let inner = self.lock();
        let mut sessions: Vec<(String, Session)> = inner
            .sessions
            .iter()
            .filter_map(|(key, s)| {
                let fresh = |m: &Option<Mark>| {
                    m.as_ref()
                        .filter(|m| now.duration_since(m.instant) < self.window)
                        .cloned()
                };
                let session = Session {
                    untrusted: fresh(&s.untrusted),
                    private: fresh(&s.private),
                    last_seen: s.last_seen,
                };
                (session.untrusted.is_some() || session.private.is_some())
                    .then(|| (key.clone(), session))
            })
            .collect();
        sessions.sort_by(|a, b| a.0.cmp(&b.0));
        (sessions, inner.events.clone())
    }

    /// Forgets what a session read. Returns whether it had anything.
    pub fn clear(&self, session: &str) -> bool {
        self.lock().sessions.remove(session).is_some()
    }
}

/// `GET /admin/flow`: the mode, the window, sessions holding untrusted
/// input or private data, and the latest refused (or would-be) calls.
#[derive(Serialize)]
pub struct FlowStatus {
    pub mode: Mode,
    pub window_minutes: u64,
    pub sessions: Vec<SessionStatus>,
    pub events: Vec<Event>,
}

#[derive(Serialize)]
pub struct SessionStatus {
    /// `<org>/<user>`.
    pub session: String,
    pub untrusted: Option<Mark>,
    pub private: Option<Mark>,
}

pub async fn flow_status(
    axum::extract::State(state): axum::extract::State<std::sync::Arc<crate::state::AppState>>,
) -> axum::Json<FlowStatus> {
    let (sessions, events) = state.flow.snapshot();
    axum::Json(FlowStatus {
        mode: state.flow.mode(),
        window_minutes: state.flow.window().as_secs() / 60,
        sessions: sessions
            .into_iter()
            .map(|(session, s)| SessionStatus {
                session,
                untrusted: s.untrusted,
                private: s.private,
            })
            .collect(),
        events,
    })
}

#[derive(serde::Deserialize)]
pub struct ClearRequest {
    /// `<org>/<user>`, as `GET /admin/flow` lists it.
    pub session: String,
}

/// `POST /admin/flow/clear`: forgets what a session read, e.g. after an
/// admin checked the task. Admin only: an agent must not clear its own.
pub async fn clear_flow_session(
    axum::extract::State(state): axum::extract::State<std::sync::Arc<crate::state::AppState>>,
    axum::Json(body): axum::Json<ClearRequest>,
) -> axum::http::StatusCode {
    if state.flow.clear(&body.session) {
        axum::http::StatusCode::NO_CONTENT
    } else {
        axum::http::StatusCode::NOT_FOUND
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const UNTRUSTED: FlowFlags = FlowFlags {
        private_data: false,
        untrusted_input: true,
        sends_out: false,
    };
    const PRIVATE: FlowFlags = FlowFlags {
        private_data: true,
        untrusted_input: false,
        sends_out: false,
    };
    const SEND: FlowFlags = FlowFlags {
        private_data: false,
        untrusted_input: false,
        sends_out: true,
    };
    // A fetch tool: reads the web, and its URL can carry data out.
    const FETCH: FlowFlags = FlowFlags {
        private_data: false,
        untrusted_input: true,
        sends_out: true,
    };

    fn guard() -> FlowGuard {
        FlowGuard::new(Mode::Enforce, Duration::from_secs(3600))
    }

    // @lat: [[gateway#Flow guard#The rule]]
    #[test]
    fn a_send_after_untrusted_input_and_private_data_is_refused() {
        let g = guard();
        let t = Instant::now();
        assert_eq!(
            g.check_at("o/ana", "crawl4ai", UNTRUSTED, t),
            Decision::Allow
        );
        // Sending is fine while only one of the two is in the session.
        assert_eq!(g.check_at("o/ana", "mailer", SEND, t), Decision::Allow);
        assert_eq!(
            g.check_at("o/ana", "finance-db", PRIVATE, t),
            Decision::Allow
        );
        let Decision::Block(message) = g.check_at("o/ana", "mcp-fetch", FETCH, t) else {
            panic!("expected a block");
        };
        assert!(message.contains("crawl4ai") && message.contains("finance-db"));
        // Reading still works, and other users are unaffected.
        assert_eq!(
            g.check_at("o/ana", "finance-db", PRIVATE, t),
            Decision::Allow
        );
        assert_eq!(g.check_at("o/bob", "mcp-fetch", FETCH, t), Decision::Allow);
        assert_eq!(g.snapshot().1.len(), 1);
    }

    #[test]
    fn order_does_not_matter_and_the_window_ends_it() {
        let g = guard();
        let t = Instant::now();
        g.check_at("s", "finance-db", PRIVATE, t);
        // The first fetch reads the web: allowed, but now both are in.
        assert_eq!(g.check_at("s", "mcp-fetch", FETCH, t), Decision::Allow);
        assert!(matches!(
            g.check_at("s", "mcp-fetch", FETCH, t),
            Decision::Block(_)
        ));
        let later = t + Duration::from_secs(3601);
        assert_eq!(g.check_at("s", "mcp-fetch", FETCH, later), Decision::Allow);
    }

    #[test]
    fn monitor_mode_lets_it_through_and_records_it() {
        let g = FlowGuard::new(Mode::Monitor, Duration::from_secs(3600));
        let t = Instant::now();
        g.check_at("s", "web", UNTRUSTED, t);
        g.check_at("s", "db", PRIVATE, t);
        assert_eq!(g.check_at("s", "mailer", SEND, t), Decision::Allow);
        assert_eq!(g.snapshot().1[0].outcome, "would_block");
        let off = FlowGuard::new(Mode::Off, Duration::from_secs(3600));
        off.check_at("s", "web", UNTRUSTED, t);
        off.check_at("s", "db", PRIVATE, t);
        assert_eq!(off.check_at("s", "mailer", SEND, t), Decision::Allow);
    }

    #[test]
    fn clearing_a_session_forgets_what_it_read() {
        let g = guard();
        let t = Instant::now();
        g.check_at("s", "web", UNTRUSTED, t);
        g.check_at("s", "db", PRIVATE, t);
        assert_eq!(g.snapshot().0.len(), 1);
        assert!(g.clear("s"));
        assert_eq!(g.check_at("s", "mailer", SEND, t), Decision::Allow);
    }

    // @lat: [[gateway#Flow guard#Labels]]
    #[test]
    fn tool_labels_replace_the_apps_for_that_tool() {
        let mut service: ServiceConfig = serde_json::from_value(serde_json::json!({
            "placement": {"type": "vm", "ip": "gh", "port": 80},
            "container": {"image": "x"},
            "flow": {"private_data": true, "tools": {"create_issue": {"sends_out": true}}}
        }))
        .unwrap();
        let (flags, _) = call_flags(&service, &["get_file".into()]).unwrap();
        assert_eq!(flags, PRIVATE);
        let (flags, _) = call_flags(&service, &["create_issue".into()]).unwrap();
        assert_eq!(flags, SEND);
        let (flags, _) = call_flags(&service, &[]).unwrap();
        assert_eq!(flags, PRIVATE);
        service.flow = None;
        assert!(call_flags(&service, &[]).is_none());
        // A misspelt label is refused.
        assert!(
            serde_json::from_value::<FlowLabels>(serde_json::json!({"sends_outt": true})).is_err()
        );
    }
}
