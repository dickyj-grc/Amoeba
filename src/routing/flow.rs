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

/// A refused (or, in monitor mode, logged) call, or a step of asking the
/// user to confirm one ([`crate::routing::confirm`]).
#[derive(Debug, Clone, Serialize)]
pub struct Event {
    pub at: u64,
    pub session: String,
    pub target: String,
    /// Empty when the call was marked `confirm` rather than caught by the
    /// flow rule.
    pub untrusted_from: String,
    pub private_from: String,
    /// `blocked`, or `would_block` in monitor mode. For a call that needs
    /// confirmation: `asked`, `pending`, `confirmed` or `declined`, and
    /// `blocked` when the client could not be asked.
    pub outcome: &'static str,
    /// `flow` (the rule) or `confirm` (the tool or app is marked `confirm`).
    pub reason: &'static str,
    /// Who decided a confirmation, such as `self`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub approver: Option<String>,
    /// The request this happened in ([`crate::metering::request_log`]), so
    /// an approval can be matched to the call it was for.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    /// On the retry that answered a confirmation: the request that asked.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub asked_request_id: Option<String>,
}

impl Event {
    pub fn new(session: &str, target: &str, outcome: &'static str, reason: &'static str) -> Self {
        Event {
            at: unix_now(),
            session: session.to_string(),
            target: target.to_string(),
            untrusted_from: String::new(),
            private_from: String::new(),
            outcome,
            reason,
            approver: None,
            request_id: crate::metering::request_log::current_request_id(),
            asked_request_id: None,
        }
    }
}

/// The refusal text for a send after untrusted input and private data.
pub fn block_message(
    target: &str,
    window: Duration,
    untrusted_from: &str,
    private_from: &str,
) -> String {
    let minutes = window.as_secs() / 60;
    format!(
        "flow guard: '{target}' can send data out, and in the last {minutes} minutes this session read untrusted content (from '{untrusted_from}') and private data (from '{private_from}'). A prompt hidden in that content could make the agent leak the data, so the call is refused. Start a new task later, or ask an admin to clear the session."
    )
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

impl Inner {
    fn push(&mut self, event: Event) {
        self.events.push(event);
        let excess = self.events.len().saturating_sub(MAX_EVENTS);
        self.events.drain(..excess);
    }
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
/// the service has no labels, and for MCP protocol messages (`initialize`,
/// `tools/list`, notifications) to an MCP app's endpoint: only `tools/call`
/// reads or sends data there.
pub fn call_flags(
    service: &ServiceConfig,
    subpath: &str,
    tools: &[String],
) -> Option<(FlowFlags, String)> {
    let labels: &FlowLabels = service.flow.as_ref()?;
    if tools.is_empty() {
        if is_mcp_endpoint(service, subpath) {
            return None;
        }
        return Some((labels.app, String::new()));
    }
    let mut flags = FlowFlags::default();
    for tool in tools {
        let one = labels.tools.get(tool).copied().unwrap_or(labels.app);
        flags.private_data |= one.private_data;
        flags.untrusted_input |= one.untrusted_input;
        flags.sends_out |= one.sends_out;
        flags.confirm |= one.confirm;
    }
    Some((flags, tools.join(",")))
}

/// Whether `subpath` is the MCP app's MCP endpoint (its `interface.path`).
/// An MCP app may serve other paths too, such as REST routes.
pub fn is_mcp_endpoint(service: &ServiceConfig, subpath: &str) -> bool {
    let Some(interface) = &service.interface else {
        return false;
    };
    interface.r#type == crate::config::schema::InterfaceType::Mcp
        && interface
            .path
            .as_deref()
            .unwrap_or("/mcp")
            .trim_matches('/')
            == subpath.trim_matches('/')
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

    /// Checks one call before it is forwarded. A call that sends out is
    /// refused when earlier calls in the window brought in both untrusted
    /// input and private data. What it reads is remembered only by
    /// [`Self::record`], once the app answered with success.
    pub fn check(&self, session: &str, target: &str, flags: FlowFlags) -> Decision {
        self.check_at(session, target, flags, Instant::now())
    }

    /// Remembers what a call that went through and succeeded read, so a
    /// failed or refused call (an upstream error, an unapproved tool) does
    /// not count.
    pub fn record(&self, session: &str, target: &str, flags: FlowFlags) {
        self.record_at(session, target, flags, Instant::now())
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
            let message = block_message(target, window, &untrusted.source, &private.source);
            let event = Event {
                untrusted_from: untrusted.source.clone(),
                private_from: private.source.clone(),
                ..Event::new(
                    session,
                    target,
                    if self.mode == Mode::Enforce {
                        "blocked"
                    } else {
                        "would_block"
                    },
                    "flow",
                )
            };
            tracing::warn!(
                session = %event.session,
                target = %event.target,
                untrusted_from = %event.untrusted_from,
                private_from = %event.private_from,
                outcome = event.outcome,
                "flow guard: send after untrusted input and private data"
            );
            inner.push(event);
            if self.mode == Mode::Enforce {
                return Decision::Block(message);
            }
        }
        Decision::Allow
    }

    /// What the flow rule would refuse this call for, without recording
    /// anything: the earlier untrusted and private sources. `None` unless
    /// the guard enforces and the call sends out after both. Used to ask
    /// for confirmation before a call wakes its app.
    pub fn would_block(&self, session: &str, flags: FlowFlags) -> Option<(String, String)> {
        self.would_block_at(session, flags, Instant::now())
    }

    fn would_block_at(
        &self,
        session: &str,
        flags: FlowFlags,
        now: Instant,
    ) -> Option<(String, String)> {
        if self.mode != Mode::Enforce || !flags.sends_out {
            return None;
        }
        let inner = self.lock();
        let entry = inner.sessions.get(session)?;
        let fresh = |mark: &Option<Mark>| {
            mark.as_ref()
                .filter(|m| now.duration_since(m.instant) < self.window)
                .map(|m| m.source.clone())
        };
        Some((fresh(&entry.untrusted)?, fresh(&entry.private)?))
    }

    /// Adds an event to the admin view, such as a confirmation asked for,
    /// given or declined.
    pub fn log(&self, event: Event) {
        tracing::info!(
            session = %event.session,
            target = %event.target,
            outcome = event.outcome,
            reason = event.reason,
            approver = ?event.approver,
            "confirm before write"
        );
        self.lock().push(event);
    }

    fn record_at(&self, session: &str, target: &str, flags: FlowFlags, now: Instant) {
        if self.mode == Mode::Off || !(flags.untrusted_input || flags.private_data) {
            return;
        }
        let mut inner = self.lock();
        let entry = inner.sessions.entry(session.to_string()).or_default();
        entry.last_seen = Some(now);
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
    /// Confirm before write: `ask` or `refuse`, the approver, and how many
    /// confirmations wait for an answer.
    pub confirm: crate::routing::confirm::Status,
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
        confirm: state.confirm.status(),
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
        confirm: false,
    };
    const PRIVATE: FlowFlags = FlowFlags {
        private_data: true,
        untrusted_input: false,
        sends_out: false,
        confirm: false,
    };
    const SEND: FlowFlags = FlowFlags {
        private_data: false,
        untrusted_input: false,
        sends_out: true,
        confirm: false,
    };
    // A fetch tool: reads the web, and its URL can carry data out.
    const FETCH: FlowFlags = FlowFlags {
        private_data: false,
        untrusted_input: true,
        sends_out: true,
        confirm: false,
    };

    /// A call as the proxy makes it: check, then record when it went ahead
    /// (the app is taken to answer with success).
    fn call(
        g: &FlowGuard,
        session: &str,
        target: &str,
        flags: FlowFlags,
        now: Instant,
    ) -> Decision {
        let decision = g.check_at(session, target, flags, now);
        if decision == Decision::Allow {
            g.record_at(session, target, flags, now);
        }
        decision
    }

    fn guard() -> FlowGuard {
        FlowGuard::new(Mode::Enforce, Duration::from_secs(3600))
    }

    // @lat: [[gateway#Flow guard#The rule]]
    #[test]
    fn a_send_after_untrusted_input_and_private_data_is_refused() {
        let g = guard();
        let t = Instant::now();
        assert_eq!(call(&g, "o/ana", "crawl4ai", UNTRUSTED, t), Decision::Allow);
        // Sending is fine while only one of the two is in the session.
        assert_eq!(call(&g, "o/ana", "mailer", SEND, t), Decision::Allow);
        assert_eq!(call(&g, "o/ana", "finance-db", PRIVATE, t), Decision::Allow);
        let Decision::Block(message) = call(&g, "o/ana", "mcp-fetch", FETCH, t) else {
            panic!("expected a block");
        };
        assert!(message.contains("crawl4ai") && message.contains("finance-db"));
        // Reading still works, and other users are unaffected.
        assert_eq!(call(&g, "o/ana", "finance-db", PRIVATE, t), Decision::Allow);
        assert_eq!(call(&g, "o/bob", "mcp-fetch", FETCH, t), Decision::Allow);
        assert_eq!(g.snapshot().1.len(), 1);
    }

    #[test]
    fn would_block_peeks_without_recording() {
        let g = guard();
        let t = Instant::now();
        call(&g, "s", "web", UNTRUSTED, t);
        assert_eq!(g.would_block_at("s", SEND, t), None);
        call(&g, "s", "db", PRIVATE, t);
        assert_eq!(
            g.would_block_at("s", SEND, t),
            Some(("web".into(), "db".into()))
        );
        assert_eq!(
            g.would_block_at("s", PRIVATE, t),
            None,
            "reads are never refused"
        );
        assert!(g.snapshot().1.is_empty(), "peeking logs nothing");
        let monitor = FlowGuard::new(Mode::Monitor, Duration::from_secs(3600));
        call(&monitor, "s", "web", UNTRUSTED, t);
        call(&monitor, "s", "db", PRIVATE, t);
        assert_eq!(monitor.would_block_at("s", SEND, t), None);
    }

    #[test]
    fn order_does_not_matter_and_the_window_ends_it() {
        let g = guard();
        let t = Instant::now();
        call(&g, "s", "finance-db", PRIVATE, t);
        // The first fetch reads the web: allowed, but now both are in.
        assert_eq!(call(&g, "s", "mcp-fetch", FETCH, t), Decision::Allow);
        assert!(matches!(
            call(&g, "s", "mcp-fetch", FETCH, t),
            Decision::Block(_)
        ));
        let later = t + Duration::from_secs(3601);
        assert_eq!(call(&g, "s", "mcp-fetch", FETCH, later), Decision::Allow);
    }

    #[test]
    fn monitor_mode_lets_it_through_and_records_it() {
        let g = FlowGuard::new(Mode::Monitor, Duration::from_secs(3600));
        let t = Instant::now();
        call(&g, "s", "web", UNTRUSTED, t);
        call(&g, "s", "db", PRIVATE, t);
        assert_eq!(call(&g, "s", "mailer", SEND, t), Decision::Allow);
        assert_eq!(g.snapshot().1[0].outcome, "would_block");
        let off = FlowGuard::new(Mode::Off, Duration::from_secs(3600));
        call(&off, "s", "web", UNTRUSTED, t);
        call(&off, "s", "db", PRIVATE, t);
        assert_eq!(call(&off, "s", "mailer", SEND, t), Decision::Allow);
    }

    #[test]
    fn a_call_that_failed_is_not_remembered() {
        let g = guard();
        let t = Instant::now();
        // Checked but never recorded: the app answered with an error.
        assert_eq!(g.check_at("s", "web", UNTRUSTED, t), Decision::Allow);
        call(&g, "s", "db", PRIVATE, t);
        assert_eq!(call(&g, "s", "mailer", SEND, t), Decision::Allow);
    }

    #[test]
    fn clearing_a_session_forgets_what_it_read() {
        let g = guard();
        let t = Instant::now();
        call(&g, "s", "web", UNTRUSTED, t);
        call(&g, "s", "db", PRIVATE, t);
        assert_eq!(g.snapshot().0.len(), 1);
        assert!(g.clear("s"));
        assert_eq!(call(&g, "s", "mailer", SEND, t), Decision::Allow);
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
        let (flags, _) = call_flags(&service, "api", &["get_file".into()]).unwrap();
        assert_eq!(flags, PRIVATE);
        let (flags, _) = call_flags(&service, "api", &["create_issue".into()]).unwrap();
        assert_eq!(flags, SEND);
        let (flags, _) = call_flags(&service, "api", &[]).unwrap();
        assert_eq!(flags, PRIVATE);
        // MCP protocol messages to the MCP endpoint carry no labels; a tool
        // call there, or another path, does.
        service.interface =
            serde_json::from_value(serde_json::json!({"type": "mcp", "path": "/mcp"})).unwrap();
        assert!(call_flags(&service, "mcp", &[]).is_none());
        assert!(call_flags(&service, "mcp", &["get_file".into()]).is_some());
        assert!(call_flags(&service, "tables/x", &[]).is_some());
        service.flow = None;
        assert!(call_flags(&service, "api", &[]).is_none());
        // A misspelt label is refused.
        assert!(
            serde_json::from_value::<FlowLabels>(serde_json::json!({"sends_outt": true})).is_err()
        );
    }
}
