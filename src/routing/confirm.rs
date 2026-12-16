//! Confirm before write: a risky tool call waits for a yes before it runs,
//! and before its app wakes.
//!
//! A call is risky when the flow guard would refuse it ([`crate::routing::flow`])
//! or when the manifest marks the tool (or app) `confirm: true`. On `/mcp`
//! and `/mcp/hub`, [`gate`] runs before anything is sent to the app, so an
//! unconfirmed call never starts a container. It asks through MCP
//! 2026-07-28's multi round-trip requests: an `InputRequiredResult` with an
//! elicitation form, and a sealed, single-use `requestState` bound to the
//! caller and to that exact call. A client that cannot be asked (an older
//! revision, no `elicitation` capability, plain HTTP on `/v1`) is refused,
//! as before.
//!
//! Who decides is an [`Approver`]. [`SelfConfirm`] (the built-in) takes the
//! calling user's answer to the form. An external approver, such as a
//! manager signing off elsewhere, plugs in behind the same trait and may
//! answer later ([`Verdict::Pending`]); none ships here.
//!
//! Trust: the answer comes back in the retried request's `inputResponses`,
//! which the MCP client fills from its own UI. No gateway endpoint or tool
//! approves a call, so an agent cannot approve its own through a tool call.
//! A client that lets the model answer elicitations itself, or an agent that
//! holds the token and speaks MCP directly, can still say yes: self
//! confirmation protects a user who reads the form, and an external
//! approver is the answer when that is not enough.
// @lat: [[gateway#Confirm before write]]

use crate::auth::Claims;
use crate::config::schema::ServiceConfig;
use crate::routing::flow::{self, Event};
use crate::routing::mcp_protocol::{
    self, INVALID_PARAMS, InputRequest, RequestContext, Retry, RpcError, StateBinding,
};
use crate::state::AppState;
use axum::body::Body;
use axum::http::Request;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use futures_util::future::BoxFuture;
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How long the user has to answer, and how long a confirmation is good
/// for: one retry within this time.
pub const CONFIRM_TTL: Duration = Duration::from_secs(5 * 60);
/// Most confirmations waiting for an answer; the oldest go first.
const MAX_OPEN: usize = 10_000;
/// The key of the one input request in an `InputRequiredResult`.
pub const INPUT_KEY: &str = "confirm";
/// Longest argument summary shown in the form.
const SUMMARY_MAX: usize = 300;

/// `AMOEBA_CONFIRM`: what happens to a call that needs confirmation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    /// Ask a client that can be asked; refuse the rest (the default).
    Ask,
    /// Never ask: refuse every call that needs confirmation, as the flow
    /// guard did before.
    Refuse,
}

impl Mode {
    pub fn from_env() -> Self {
        match std::env::var("AMOEBA_CONFIRM").as_deref() {
            Ok("refuse") => Mode::Refuse,
            Ok("ask") | Err(_) => Mode::Ask,
            Ok(other) => {
                tracing::warn!("AMOEBA_CONFIRM={other} is not ask or refuse; refusing");
                Mode::Refuse
            }
        }
    }
}

/// Why a call needs confirmation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reason {
    /// The flow guard would refuse it: it sends out after the session read
    /// untrusted content and private data.
    Flow {
        untrusted_from: String,
        private_from: String,
    },
    /// The manifest marks the tool or app `confirm: true`.
    Marked,
}

/// A call that needs confirmation, found by [`assess`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Risk {
    /// `service` or `service tool`, as the flow guard names it.
    pub target: String,
    /// `<org>/<user>`, the flow guard's session.
    pub session: String,
    pub reason: Reason,
    window: Duration,
}

impl Risk {
    /// One sentence for the user: why this call is risky.
    pub fn why(&self) -> String {
        match &self.reason {
            Reason::Flow {
                untrusted_from,
                private_from,
            } => format!(
                "It can send data out, and in the last {} minutes this session read untrusted content (from '{untrusted_from}') and private data (from '{private_from}'). A prompt hidden in that content could be making the agent leak the data.",
                self.window.as_secs() / 60
            ),
            Reason::Marked => {
                "The app marks this tool as needing your confirmation before each call.".into()
            }
        }
    }

    fn label(&self) -> &'static str {
        match self.reason {
            Reason::Flow { .. } => "flow",
            Reason::Marked => "confirm",
        }
    }

    /// The refusal for a caller that cannot be asked.
    fn refusal(&self, because: &str) -> String {
        let base = match &self.reason {
            Reason::Flow {
                untrusted_from,
                private_from,
            } => flow::block_message(&self.target, self.window, untrusted_from, private_from),
            Reason::Marked => format!(
                "'{}' needs the user to confirm each call before it runs, so the call is refused.",
                self.target
            ),
        };
        format!("{base} Confirmation is needed to run it, and {because}")
    }

    fn event(&self, outcome: &'static str) -> Event {
        let mut event = Event::new(&self.session, &self.target, outcome, self.label());
        if let Reason::Flow {
            untrusted_from,
            private_from,
        } = &self.reason
        {
            event.untrusted_from = untrusted_from.clone();
            event.private_from = private_from.clone();
        }
        event
    }
}

/// One tool call as the gateway is about to make it.
pub struct Call<'a> {
    pub service: &'a str,
    pub config: &'a ServiceConfig,
    /// The path under the app the call goes to, such as `mcp`.
    pub subpath: &'a str,
    /// The app's MCP tool; `None` for a plain HTTP call.
    pub tool: Option<&'a str>,
    pub arguments: &'a Value,
}

impl Call<'_> {
    fn tools(&self) -> Vec<String> {
        self.tool.map(str::to_string).into_iter().collect()
    }

    fn target(&self) -> String {
        match self.tool {
            Some(tool) => format!("{} {tool}", self.service),
            None => self.service.to_string(),
        }
    }
}

/// Whether `call` needs confirmation, and why. Reads the flow guard without
/// recording anything; the proxy makes the binding check when the call
/// runs. The flow rule counts only while the guard enforces
/// (`AMOEBA_FLOW_GUARD`); `confirm: true` counts in every mode.
pub fn assess(state: &AppState, claims: &Claims, call: &Call) -> Option<Risk> {
    let (flags, _) = flow::call_flags(call.config, call.subpath, &call.tools())?;
    let session = flow::session_key(claims.org_id.as_deref(), &claims.sub);
    let reason = match state.flow.would_block(&session, flags) {
        Some((untrusted_from, private_from)) => Reason::Flow {
            untrusted_from,
            private_from,
        },
        None if flags.confirm => Reason::Marked,
        None => return None,
    };
    Some(Risk {
        target: call.target(),
        session,
        reason,
        window: state.flow.window(),
    })
}

// ---------------------------------------------------------------------------
// Approvers
// ---------------------------------------------------------------------------

/// What an approver is asked to decide.
#[derive(Debug, Clone, Serialize)]
pub struct ApprovalRequest {
    /// `<org>/<user>`.
    pub session: String,
    pub service: String,
    pub tool: Option<String>,
    pub arguments: Value,
    /// Why the call is risky, as shown to the user.
    pub why: String,
    /// The request being decided ([`crate::metering::request_log`]): the one
    /// that asked in [`Approver::begin`], the retry that runs the call once
    /// approved in [`Approver::decide`]. The same ID the agent, the app and
    /// the request record see.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    /// In [`Approver::decide`]: the request that first asked, sealed into the
    /// state the client sent back, so an external approver can show exactly
    /// which call it approved.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub asked_request_id: Option<String>,
}

impl ApprovalRequest {
    /// The text of the confirmation form: the app, the tool, the
    /// arguments in short, and why.
    pub fn prompt(&self) -> String {
        let what = match &self.tool {
            Some(tool) => format!("Run '{tool}' on '{}'?", self.service),
            None => format!("Call '{}'?", self.service),
        };
        format!(
            "{what}\nArguments: {}\nWhy you are asked: {}\nAllow it only if you asked for this.",
            summarize(&self.arguments),
            self.why
        )
    }
}

/// A short, single-line rendering of a call's arguments.
pub fn summarize(arguments: &Value) -> String {
    let text = arguments.to_string();
    if text.chars().count() <= SUMMARY_MAX {
        return text;
    }
    let cut: String = text.chars().take(SUMMARY_MAX).collect();
    format!("{cut}…")
}

/// An approver's first answer to a risky call.
#[derive(Debug, Clone, PartialEq)]
pub enum Begin {
    /// Ask the calling user with this form (elicitation).
    AskUser { message: String, schema: Value },
    /// Approval was requested elsewhere. `ticket` is sealed into the
    /// request state and handed back to [`Approver::decide`] when the
    /// client retries; `message` tells the user what they are waiting for.
    Pending { ticket: String, message: String },
    /// Refused outright, with the reason.
    Denied(String),
}

/// An approver's decision when the client retries.
#[derive(Debug, Clone, PartialEq)]
pub enum Verdict {
    Approved,
    Denied(String),
    /// Not decided yet: the user is asked to wait and retry again.
    Pending {
        ticket: String,
        message: String,
    },
}

/// Decides whether a risky call may run. [`SelfConfirm`] is built in; an
/// external approver (a manager's sign-off in another product) implements
/// the same two steps and may answer [`Verdict::Pending`] until it knows.
///
/// `answer` is what the client sent back for the form: the user's own
/// reply. An external approver must decide from its own records and treat
/// `answer` only as "check again" (or as a withdrawal, which the gateway
/// handles before asking).
pub trait Approver: Send + Sync {
    /// Shown in the admin view, e.g. `self`.
    fn name(&self) -> &str;
    fn begin<'a>(&'a self, request: &'a ApprovalRequest) -> BoxFuture<'a, Begin>;
    fn decide<'a>(
        &'a self,
        request: &'a ApprovalRequest,
        ticket: Option<&'a str>,
        answer: &'a Value,
    ) -> BoxFuture<'a, Verdict>;
}

/// The form the user answers: one required yes/no.
pub fn confirm_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "confirm": {
                "type": "boolean",
                "title": "Run this call",
                "description": "Tick to let this one call run."
            }
        },
        "required": ["confirm"]
    })
}

/// Whether an elicitation answer accepts the form with `confirm: true`.
pub fn accepts(answer: &Value) -> bool {
    answer.get("action").and_then(Value::as_str) == Some("accept")
        && answer.pointer("/content/confirm") == Some(&Value::Bool(true))
}

/// The calling user confirms their own call.
pub struct SelfConfirm;

impl Approver for SelfConfirm {
    fn name(&self) -> &str {
        "self"
    }

    fn begin<'a>(&'a self, request: &'a ApprovalRequest) -> BoxFuture<'a, Begin> {
        Box::pin(async move {
            Begin::AskUser {
                message: request.prompt(),
                schema: confirm_schema(),
            }
        })
    }

    fn decide<'a>(
        &'a self,
        _request: &'a ApprovalRequest,
        _ticket: Option<&'a str>,
        answer: &'a Value,
    ) -> BoxFuture<'a, Verdict> {
        Box::pin(async move {
            if accepts(answer) {
                Verdict::Approved
            } else {
                Verdict::Denied("The user did not confirm the call.".into())
            }
        })
    }
}

/// Stands in for an approver this build does not have: every risky call is
/// refused, so a gateway meant to need a manager's sign-off never falls
/// back to the caller's own.
pub struct Unavailable(pub String);

impl Approver for Unavailable {
    fn name(&self) -> &str {
        &self.0
    }

    fn begin<'a>(&'a self, _request: &'a ApprovalRequest) -> BoxFuture<'a, Begin> {
        Box::pin(async move {
            Begin::Denied(format!(
                "The approver '{}' is not available on this gateway, so the call is refused.",
                self.0
            ))
        })
    }

    fn decide<'a>(
        &'a self,
        _request: &'a ApprovalRequest,
        _ticket: Option<&'a str>,
        _answer: &'a Value,
    ) -> BoxFuture<'a, Verdict> {
        Box::pin(
            async move { Verdict::Denied(format!("The approver '{}' is not available.", self.0)) },
        )
    }
}

/// `AMOEBA_APPROVER`: `self` (default). Any other name is an approver this
/// build lacks, and refuses every risky call.
fn approver_from_env() -> Arc<dyn Approver> {
    match std::env::var("AMOEBA_APPROVER").as_deref() {
        Ok("self") | Ok("") | Err(_) => Arc::new(SelfConfirm),
        Ok(other) => {
            tracing::error!(
                "AMOEBA_APPROVER={other} is not built in; calls that need confirmation are refused"
            );
            Arc::new(Unavailable(other.to_string()))
        }
    }
}

// ---------------------------------------------------------------------------
// Confirmations in flight
// ---------------------------------------------------------------------------

/// The confirmation mode, the approver, and the confirmations waiting for
/// an answer. Each sealed `requestState` names one of these; using it
/// removes it, so a confirmation works once.
pub struct Confirmations {
    mode: std::sync::RwLock<Mode>,
    approver: std::sync::RwLock<Arc<dyn Approver>>,
    open: Mutex<HashMap<String, Instant>>,
}

impl Default for Confirmations {
    fn default() -> Self {
        Self::new(Mode::from_env(), approver_from_env())
    }
}

/// `GET /admin/flow`'s view of confirmations.
#[derive(Debug, Serialize)]
pub struct Status {
    pub mode: Mode,
    pub approver: String,
    /// Confirmations waiting for an answer.
    pub waiting: usize,
}

impl Confirmations {
    pub fn new(mode: Mode, approver: Arc<dyn Approver>) -> Self {
        Confirmations {
            mode: std::sync::RwLock::new(mode),
            approver: std::sync::RwLock::new(approver),
            open: Mutex::new(HashMap::new()),
        }
    }

    pub fn mode(&self) -> Mode {
        *self.mode.read().unwrap_or_else(|e| e.into_inner())
    }

    pub fn set_mode(&self, mode: Mode) {
        *self.mode.write().unwrap_or_else(|e| e.into_inner()) = mode;
    }

    /// The approver deciding risky calls.
    pub fn approver(&self) -> Arc<dyn Approver> {
        self.approver
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Installs an approver, such as an external one, at startup. Only code
    /// in the gateway process can call this; no endpoint does.
    pub fn set_approver(&self, approver: Arc<dyn Approver>) {
        *self.approver.write().unwrap_or_else(|e| e.into_inner()) = approver;
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Instant>> {
        self.open.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn status(&self) -> Status {
        let now = Instant::now();
        Status {
            mode: self.mode(),
            approver: self.approver().name().to_string(),
            waiting: self.lock().values().filter(|e| **e > now).count(),
        }
    }

    /// A fresh id for one confirmation, open until [`CONFIRM_TTL`] passes.
    fn issue(&self) -> String {
        self.issue_at(Instant::now())
    }

    fn issue_at(&self, now: Instant) -> String {
        use rand_core::{OsRng, RngCore};
        let mut bytes = [0u8; 16];
        OsRng.fill_bytes(&mut bytes);
        let id = URL_SAFE_NO_PAD.encode(bytes);
        let mut open = self.lock();
        open.retain(|_, expires| *expires > now);
        if open.len() >= MAX_OPEN
            && let Some(oldest) = open.iter().min_by_key(|(_, e)| **e).map(|(k, _)| k.clone())
        {
            open.remove(&oldest);
        }
        open.insert(id.clone(), now + CONFIRM_TTL);
        id
    }

    /// Uses up confirmation `id`. False when it was used already, expired
    /// or never issued.
    fn take(&self, id: &str) -> bool {
        self.take_at(id, Instant::now())
    }

    fn take_at(&self, id: &str, now: Instant) -> bool {
        self.lock().remove(id).is_some_and(|expires| expires > now)
    }
}

// ---------------------------------------------------------------------------
// The gate
// ---------------------------------------------------------------------------

/// The request being gated: its revision and capabilities, what its
/// `requestState` must be bound to, and what a retry brought back.
pub struct Attempt<'a> {
    pub ctx: &'a RequestContext,
    pub binding: &'a StateBinding,
    pub retry: &'a Retry,
    /// The opened `requestState`, when the request carried one.
    pub sealed: Option<&'a Value>,
}

/// What to do with a call after [`gate`].
#[derive(Debug)]
pub enum Gate {
    /// Run it. With [`Confirmed`] when the user confirmed it; run the call
    /// inside [`run_confirmed`] so the proxy lets it through.
    Proceed(Option<Confirmed>),
    /// Answer the client with this result instead: an
    /// `InputRequiredResult`, or a tool error for a refused or declined call.
    Answer(Value),
}

fn tool_error(text: impl Into<String>) -> Value {
    json!({"content": [{"type": "text", "text": text.into()}], "isError": true})
}

/// Decides whether `call` may run now. Runs before anything is sent to the
/// app, so a call waiting for confirmation never wakes it.
///
/// First attempt: a risky call is refused when the client cannot be asked
/// or `AMOEBA_CONFIRM=refuse`; otherwise the approver begins and the client
/// gets an `InputRequiredResult` with a sealed, single-use state. Retry
/// with that state: anything but an accepted form is a decline; an accepted
/// one goes to the approver, whose approval lets this one call run.
/// A state already used is refused with -32602.
pub async fn gate(
    state: &AppState,
    claims: &Claims,
    attempt: &Attempt<'_>,
    call: &Call<'_>,
) -> Result<Gate, RpcError> {
    let confirmations = &state.confirm;
    if let Some(sealed) = attempt.sealed {
        return answer(state, claims, attempt, call, sealed).await;
    }
    let Some(risk) = assess(state, claims, call) else {
        return Ok(Gate::Proceed(None));
    };
    let because = if confirmations.mode() == Mode::Refuse {
        Some("this gateway refuses such calls instead of asking (AMOEBA_CONFIRM=refuse).")
    } else if !attempt.ctx.is_modern() || !attempt.ctx.client_has("elicitation") {
        Some(
            "this client cannot be asked: confirming needs MCP 2026-07-28 with the elicitation capability.",
        )
    } else {
        None
    };
    if let Some(because) = because {
        state.flow.log(risk.event("blocked"));
        return Ok(Gate::Answer(tool_error(risk.refusal(because))));
    }
    let request = ApprovalRequest {
        session: risk.session.clone(),
        service: call.service.to_string(),
        tool: call.tool.map(str::to_string),
        arguments: call.arguments.clone(),
        why: risk.why(),
        request_id: crate::metering::request_log::current_request_id(),
        asked_request_id: None,
    };
    let approver = confirmations.approver();
    let mut event = risk.event("asked");
    event.approver = Some(approver.name().to_string());
    let (input, ticket) = match approver.begin(&request).await {
        Begin::AskUser { message, schema } => (InputRequest::elicit(&message, schema), None),
        Begin::Pending { ticket, message } => {
            event.outcome = "pending";
            (waiting_form(&message), Some(ticket))
        }
        Begin::Denied(reason) => {
            event.outcome = "declined";
            state.flow.log(event);
            return Ok(Gate::Answer(tool_error(reason)));
        }
    };
    let result = ask(state, attempt, &request, risk.label(), input, ticket)?;
    state.flow.log(event);
    Ok(Gate::Answer(result))
}

/// The form for an approval decided elsewhere: nothing to fill in, just
/// "check again" or withdraw.
fn waiting_form(message: &str) -> InputRequest {
    InputRequest::elicit(
        &format!(
            "{message}\nAccept to check again and run the call once it is approved; decline to withdraw it."
        ),
        json!({"type": "object", "properties": {}}),
    )
}

/// Seals a new single-use state for `request` and builds the
/// `InputRequiredResult`.
fn ask(
    state: &AppState,
    attempt: &Attempt<'_>,
    request: &ApprovalRequest,
    reason: &str,
    input: InputRequest,
    ticket: Option<String>,
) -> Result<Value, RpcError> {
    let id = state.confirm.issue();
    let mut payload = json!({"confirm": id, "why": request.why, "reason": reason});
    if let Some(ticket) = ticket {
        payload["ticket"] = json!(ticket);
    }
    // The request that first asked, kept across "still pending" rounds. The
    // state is sealed, so a client cannot change which call it names.
    if let Some(asked) = request
        .asked_request_id
        .as_ref()
        .or(request.request_id.as_ref())
    {
        payload["request_id"] = json!(asked);
    }
    let sealed = state.mcp_state.seal(attempt.binding, &payload, CONFIRM_TTL);
    mcp_protocol::input_required(
        attempt.ctx,
        vec![(INPUT_KEY.to_string(), input)],
        Some(sealed),
    )
}

/// A retry carrying state the gateway sealed: use it up, then decide.
async fn answer(
    state: &AppState,
    claims: &Claims,
    attempt: &Attempt<'_>,
    call: &Call<'_>,
    sealed: &Value,
) -> Result<Gate, RpcError> {
    let invalid = |text: &str| RpcError::new(INVALID_PARAMS, format!("Invalid params: {text}"));
    let Some(id) = sealed.get("confirm").and_then(Value::as_str) else {
        return Err(invalid("requestState is not valid"));
    };
    let Some(reply) = attempt.retry.input_responses.get(INPUT_KEY) else {
        return Err(invalid("inputResponses must answer 'confirm'"));
    };
    if !state.confirm.take(id) {
        return Err(invalid(
            "requestState was already used or has expired; call again to be asked again",
        ));
    }
    let reason = match sealed.get("reason").and_then(Value::as_str) {
        Some("flow") => "flow",
        _ => "confirm",
    };
    let session = flow::session_key(claims.org_id.as_deref(), &claims.sub);
    let request = ApprovalRequest {
        session: session.clone(),
        service: call.service.to_string(),
        tool: call.tool.map(str::to_string),
        arguments: call.arguments.clone(),
        why: sealed
            .get("why")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        request_id: crate::metering::request_log::current_request_id(),
        asked_request_id: sealed
            .get("request_id")
            .and_then(Value::as_str)
            .map(str::to_string),
    };
    let approver = state.confirm.approver();
    let mut event = Event::new(&session, &call.target(), "declined", reason);
    event.approver = Some(approver.name().to_string());
    event.asked_request_id = request.asked_request_id.clone();

    // Withdrawing is always the user's to do, whoever approves.
    if reply.get("action").and_then(Value::as_str) != Some("accept") {
        state.flow.log(event);
        return Ok(Gate::Answer(tool_error(format!(
            "The user declined the call to '{}', so it did not run.",
            call.target()
        ))));
    }
    let ticket = sealed.get("ticket").and_then(Value::as_str);
    match approver.decide(&request, ticket, reply).await {
        Verdict::Approved => {
            event.outcome = "confirmed";
            state.flow.log(event);
            Ok(Gate::Proceed(Some(Confirmed {
                service: call.service.to_string(),
                tools: call.tools(),
            })))
        }
        Verdict::Denied(why) => {
            state.flow.log(event);
            Ok(Gate::Answer(tool_error(format!("{why} It did not run."))))
        }
        Verdict::Pending { ticket, message } => {
            event.outcome = "pending";
            let result = ask(
                state,
                attempt,
                &request,
                reason,
                waiting_form(&message),
                Some(ticket),
            )?;
            state.flow.log(event);
            Ok(Gate::Answer(result))
        }
    }
}

// ---------------------------------------------------------------------------
// Letting a confirmed call through the proxy
// ---------------------------------------------------------------------------

/// A confirmed call, set as a request extension on what `/mcp` and the hub
/// send through the proxy. Extensions cannot come from the network, and
/// only [`gate`] makes one, so a client cannot claim a confirmation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Confirmed {
    service: String,
    tools: Vec<String>,
}

impl Confirmed {
    /// Whether this confirmation is for a call to `service` naming exactly
    /// `tools`.
    pub fn covers(&self, service: &str, tools: &[String]) -> bool {
        let mut mine = self.tools.clone();
        let mut theirs = tools.to_vec();
        mine.sort();
        theirs.sort();
        self.service == service && mine == theirs
    }
}

tokio::task_local! {
    static CONFIRMED: Confirmed;
}

/// Runs `work` (the proxied call) with `confirmed`, if any, so the requests
/// it sends through the proxy carry it ([`attach`]).
pub async fn run_confirmed<F: Future>(confirmed: Option<Confirmed>, work: F) -> F::Output {
    match confirmed {
        Some(c) => CONFIRMED.scope(c, work).await,
        None => work.await,
    }
}

/// Adds the confirmation of the call in progress, if any, to a request
/// about to go through the proxy.
pub fn attach(request: &mut Request<Body>) {
    if let Ok(confirmed) = CONFIRMED.try_with(Clone::clone) {
        request.extensions_mut().insert(confirmed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routing::mcp_protocol::{MODERN, StateSigner};

    fn ctx(elicitation: bool) -> RequestContext {
        RequestContext {
            version: Some(MODERN.into()),
            client_capabilities: if elicitation {
                json!({"elicitation": {}})
            } else {
                json!({})
            },
        }
    }

    // @lat: [[gateway#Confirm before write#Single use and short lived]]
    #[test]
    fn a_confirmation_works_once_and_expires() {
        let c = Confirmations::new(Mode::Ask, Arc::new(SelfConfirm));
        let now = Instant::now();
        let id = c.issue_at(now);
        assert!(c.take_at(&id, now));
        assert!(!c.take_at(&id, now), "used up");
        let late = c.issue_at(now);
        assert!(!c.take_at(&late, now + CONFIRM_TTL), "expired");
        assert!(!c.take_at("never-issued", now));
    }

    // @lat: [[gateway#Confirm before write#The form]]
    #[test]
    fn the_form_names_the_app_tool_arguments_and_why() {
        let request = ApprovalRequest {
            session: "acme/ana".into(),
            service: "mailer".into(),
            tool: Some("send".into()),
            arguments: json!({"recipient": "x@example.com", "text": "a".repeat(1000)}),
            why: "It can send data out.".into(),
            request_id: None,
            asked_request_id: None,
        };
        let prompt = request.prompt();
        assert!(prompt.contains("'send' on 'mailer'"));
        assert!(prompt.contains("x@example.com"));
        assert!(prompt.contains("It can send data out."));
        assert!(prompt.len() < 600, "arguments are cut short");

        assert!(accepts(
            &json!({"action": "accept", "content": {"confirm": true}})
        ));
        assert!(!accepts(
            &json!({"action": "accept", "content": {"confirm": false}})
        ));
        assert!(!accepts(&json!({"action": "accept"})));
        assert!(!accepts(&json!({"action": "decline"})));
    }

    #[test]
    fn confirmed_covers_exactly_its_call() {
        let c = Confirmed {
            service: "mailer".into(),
            tools: vec!["send".into()],
        };
        assert!(c.covers("mailer", &["send".into()]));
        assert!(!c.covers("mailer", &["send".into(), "delete".into()]));
        assert!(!c.covers("mailer", &[]));
        assert!(!c.covers("other", &["send".into()]));
    }

    #[tokio::test]
    async fn self_confirm_asks_the_user_and_takes_their_answer() {
        let request = ApprovalRequest {
            session: "s".into(),
            service: "a".into(),
            tool: None,
            arguments: json!({}),
            why: "w".into(),
            request_id: None,
            asked_request_id: None,
        };
        assert!(matches!(
            SelfConfirm.begin(&request).await,
            Begin::AskUser { .. }
        ));
        let yes = json!({"action": "accept", "content": {"confirm": true}});
        assert_eq!(
            SelfConfirm.decide(&request, None, &yes).await,
            Verdict::Approved
        );
        let unticked = json!({"action": "accept", "content": {"confirm": false}});
        assert!(matches!(
            SelfConfirm.decide(&request, None, &unticked).await,
            Verdict::Denied(_)
        ));
        let unavailable = Unavailable("aptiwise".into());
        assert!(matches!(
            unavailable.begin(&request).await,
            Begin::Denied(_)
        ));
    }

    /// An approver that answers later, as an external one would: pending
    /// until its own record says yes, whatever the client sends.
    struct Later {
        approved: std::sync::atomic::AtomicBool,
    }

    impl Approver for Later {
        fn name(&self) -> &str {
            "later"
        }
        fn begin<'a>(&'a self, _r: &'a ApprovalRequest) -> BoxFuture<'a, Begin> {
            Box::pin(async {
                Begin::Pending {
                    ticket: "t-1".into(),
                    message: "Waiting for a manager.".into(),
                }
            })
        }
        fn decide<'a>(
            &'a self,
            _r: &'a ApprovalRequest,
            ticket: Option<&'a str>,
            _answer: &'a Value,
        ) -> BoxFuture<'a, Verdict> {
            Box::pin(async move {
                assert_eq!(ticket, Some("t-1"));
                if self.approved.load(std::sync::atomic::Ordering::SeqCst) {
                    Verdict::Approved
                } else {
                    Verdict::Pending {
                        ticket: "t-1".into(),
                        message: "Still waiting.".into(),
                    }
                }
            })
        }
    }

    fn marked_state(approver: Arc<dyn Approver>) -> (tempfile::TempDir, Arc<AppState>) {
        let dir = tempfile::tempdir().unwrap();
        let catalog = dir.path().join("services.json");
        std::fs::write(
            &catalog,
            json!({
                "version": 1,
                "machines": { "local": { "type": "vm", "drivers": ["docker"], "resources": {} } },
                "services": {
                    "bank": {
                        "placement": {"type": "vm", "ip": "127.0.0.1", "port": 9},
                        "container": {"image": "x"},
                        "flow": {"tools": {"pay": {"confirm": true}}}
                    }
                }
            })
            .to_string(),
        )
        .unwrap();
        let state = AppState::new(
            catalog.to_str().unwrap(),
            "/nonexistent/users.json",
            Arc::new(crate::auth::jwt::local_engine("confirm-test")),
            None,
        );
        state.confirm.set_mode(Mode::Ask);
        state.confirm.set_approver(approver);
        (dir, state)
    }

    // @lat: [[gateway#Confirm before write#Approvers]]
    #[tokio::test]
    async fn an_external_approver_can_answer_later() {
        let later = Arc::new(Later {
            approved: false.into(),
        });
        let (_dir, state) = marked_state(later.clone());
        assert_eq!(state.confirm.status().approver, "later");
        let config = state.catalog.load().services["bank"].clone();
        let claims = Claims {
            sub: "ana".into(),
            ..Default::default()
        };
        let args = json!({"amount": 5});
        let call = Call {
            service: "bank",
            config: &config,
            subpath: "mcp",
            tool: Some("pay"),
            arguments: &args,
        };
        let binding = StateBinding::new("ana", "tools/call", &json!(["pay", args]));
        let ctx = ctx(true);
        let first = Retry::default();
        let attempt = Attempt {
            ctx: &ctx,
            binding: &binding,
            retry: &first,
            sealed: None,
        };
        let Gate::Answer(asked) = gate(&state, &claims, &attempt, &call).await.unwrap() else {
            panic!("expected a question");
        };
        assert_eq!(asked["resultType"], "input_required");

        let signer: &StateSigner = &state.mcp_state;
        let round = |result: &Value| {
            let token = result["requestState"].as_str().unwrap().to_string();
            let sealed = signer.open(&token, &binding).unwrap();
            let mut retry = Retry::default();
            retry
                .input_responses
                .insert(INPUT_KEY.into(), json!({"action": "accept", "content": {}}));
            (retry, sealed)
        };
        let (retry, sealed) = round(&asked);
        let attempt = Attempt {
            ctx: &ctx,
            binding: &binding,
            retry: &retry,
            sealed: Some(&sealed),
        };
        let Gate::Answer(still) = gate(&state, &claims, &attempt, &call).await.unwrap() else {
            panic!("the client accepting is not an approval");
        };
        assert_eq!(still["resultType"], "input_required");

        later
            .approved
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let (retry, sealed) = round(&still);
        let attempt = Attempt {
            ctx: &ctx,
            binding: &binding,
            retry: &retry,
            sealed: Some(&sealed),
        };
        assert!(matches!(
            gate(&state, &claims, &attempt, &call).await.unwrap(),
            Gate::Proceed(Some(_))
        ));
        let outcomes: Vec<_> = state.flow.snapshot().1.iter().map(|e| e.outcome).collect();
        assert_eq!(outcomes, ["pending", "pending", "confirmed"]);
    }
}
