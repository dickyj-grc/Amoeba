//! Prometheus metrics on a listener of their own (`[metrics]`).
//!
//! Every number comes from the one [`Record`] the request log writes for a
//! request ([`crate::metering::request_log`]), the one the Activity page
//! reads too. The totals differ, because `/metrics` covers the whole
//! gateway: every organisation, requests without a sign-in, and the
//! console's own reads, which Activity counts apart. Gauges are read from
//! the gateway's state when `/metrics` is scraped.
//!
//! Labels never carry a user, organisation, token, request ID or argument.
//! Tool names become label values only when an admin approved that tool on
//! the service the request reached ([`crate::apps::tools::is_approved`]);
//! MCP method names only from the fixed list in [`MCP_METHODS`]. Everything
//! else collapses to a fixed placeholder, so the label sets stay bounded.

// @lat: [[gateway#Metrics]]

use crate::metering::request_log::{Outcome, Record, Wake, WakeResult};
use crate::state::AppState;
use axum::{
    extract::State,
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use metrics::{Unit, counter, describe_counter, describe_gauge, describe_histogram, gauge};
use metrics_exporter_prometheus::{
    Matcher, PrometheusBuilder, PrometheusHandle, PrometheusRecorder,
};
use std::sync::Arc;
use std::time::Duration;

/// OpenTelemetry's MCP semantic conventions: `mcp.server.operation.duration`.
pub const MCP_DURATION: &str = "mcp_server_operation_duration_seconds";
/// Requests by route (`via`), agentgateway-style outcome and reason.
pub const REQUESTS_TOTAL: &str = "amoeba_requests_total";
/// Time a request spent waking (cold-starting) a sleeping app.
pub const WAKE_DURATION: &str = "amoeba_wake_duration_seconds";
pub const APPS_AWAKE: &str = "amoeba_apps_awake";
pub const APPS_INSTALLED: &str = "amoeba_apps_installed";
pub const LEDGER_QUEUE_DEPTH: &str = "amoeba_ledger_queue_depth";
pub const LEDGER_GAPS_TOTAL: &str = "amoeba_ledger_gaps_total";

/// The bucket boundaries OpenTelemetry recommends for
/// `mcp.server.operation.duration`, 10 ms to 300 s; wakes use them too.
pub const DURATION_BUCKETS: &[f64] = &[
    0.01, 0.02, 0.05, 0.1, 0.2, 0.5, 1.0, 2.0, 5.0, 10.0, 30.0, 60.0, 120.0, 300.0,
];

/// How often recorded samples are folded into their buckets; the exporter's
/// own installer, which this gateway does not use, does it every 5 s too.
const UPKEEP_INTERVAL: Duration = Duration::from_secs(5);

/// MCP methods that may appear as `mcp_method_name`; any other is `other`.
pub const MCP_METHODS: &[&str] = &[
    "initialize",
    "ping",
    "tools/list",
    "tools/call",
    "resources/list",
    "resources/templates/list",
    "resources/read",
    "resources/subscribe",
    "resources/unsubscribe",
    "prompts/list",
    "prompts/get",
    "completion/complete",
    "logging/setLevel",
    "tasks/get",
    "tasks/list",
    "tasks/result",
    "tasks/cancel",
    "server/discover",
];

/// `gen_ai_tool_name` for a request that called several tools.
pub const TOOL_BATCH: &str = "_batch";
/// `gen_ai_tool_name` for a tool not approved on the service it reached.
pub const TOOL_UNAPPROVED: &str = "_unapproved";

/// The five agentgateway outcomes, from the record's own outcome. An HTTP
/// error from the app is the server's answer to the protocol, so it is a
/// `protocol_error`; a gateway failure or a request that ended before its
/// answer is a `gateway_error`.
pub fn outcome_label(outcome: Outcome, record: &Record) -> &'static str {
    match outcome {
        Outcome::Ok => "success",
        Outcome::Rejected => "rejected",
        Outcome::McpError => match record.mcp_replies {
            Some(r) if r.jsonrpc_errors == 0 && r.tool_errors > 0 => "tool_error",
            _ if record.reason.as_deref() == Some("tool-error") => "tool_error",
            _ => "protocol_error",
        },
        Outcome::AppError => "protocol_error",
        Outcome::Error | Outcome::Incomplete => "gateway_error",
    }
}

/// The MCP method as a bounded label value.
pub fn method_label(method: &str) -> &'static str {
    MCP_METHODS
        .iter()
        .find(|m| **m == method)
        .copied()
        .unwrap_or("other")
}

/// The tool label: empty with no tool, the tool's name only when
/// `approved` says so, else a fixed placeholder.
pub fn tool_label(tools: &[String], approved: impl Fn(&str) -> bool) -> String {
    match tools {
        [] => String::new(),
        [tool] if approved(tool) => tool.clone(),
        [_] => TOOL_UNAPPROVED.to_string(),
        _ => TOOL_BATCH.to_string(),
    }
}

/// A gateway-made reason as a label: short kebab-case words, or `other`.
fn reason_label(reason: Option<&str>) -> String {
    match reason {
        None => String::new(),
        Some(r)
            if r.len() <= 48
                && r.bytes().all(|b| {
                    b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_'
                }) =>
        {
            r.to_string()
        }
        Some(_) => "other".to_string(),
    }
}

fn wake_label(result: WakeResult) -> &'static str {
    match result {
        WakeResult::Ok => "ok",
        WakeResult::Failed => "failed",
        WakeResult::Pending => "pending",
    }
}

/// What the request log knows about a request beyond its [`Record`].
#[derive(Debug, Default, Clone)]
pub struct Extra {
    /// The JSON-RPC method of an MCP request.
    pub mcp_method: Option<String>,
    /// Each wake the request waited on.
    pub wakes: Vec<Wake>,
}

/// The metrics recorder and its renderer, local to this gateway (no
/// process-global recorder, so tests and several states never mix).
pub struct Metrics {
    recorder: PrometheusRecorder,
    handle: PrometheusHandle,
}

impl Default for Metrics {
    fn default() -> Self {
        Self::new()
    }
}

impl Metrics {
    pub fn new() -> Self {
        let builder =
            [MCP_DURATION, WAKE_DURATION]
                .into_iter()
                .fold(PrometheusBuilder::new(), |b, name| {
                    b.set_buckets_for_metric(Matcher::Full(name.to_string()), DURATION_BUCKETS)
                        .expect("the bucket list is not empty")
                });
        let recorder = builder.build_recorder();
        let handle = recorder.handle();
        let metrics = Metrics { recorder, handle };
        metrics.with(|| {
            describe_histogram!(
                MCP_DURATION,
                Unit::Seconds,
                "MCP request duration until the response headers"
            );
            describe_counter!(
                REQUESTS_TOTAL,
                "External requests by route, outcome and reason"
            );
            describe_histogram!(
                WAKE_DURATION,
                Unit::Seconds,
                "Time a request spent waking a sleeping app"
            );
            describe_gauge!(APPS_AWAKE, "Installed apps running now");
            describe_gauge!(APPS_INSTALLED, "Installed apps");
            describe_gauge!(LEDGER_QUEUE_DEPTH, "Ledger records waiting for the writer");
            describe_counter!(
                LEDGER_GAPS_TOTAL,
                "Ledger records dropped or not committed since start"
            );
        });
        metrics
    }

    fn with<T>(&self, f: impl FnOnce() -> T) -> T {
        metrics::with_local_recorder(&self.recorder, f)
    }

    /// Counts one finished request. `approved` says whether a tool name
    /// may be a label value.
    pub fn observe(&self, record: &Record, extra: &Extra, approved: impl Fn(&str) -> bool) {
        let outcome = outcome_label(record.outcome, record);
        let reason = reason_label(record.reason.as_deref());
        self.with(|| {
            counter!(
                REQUESTS_TOTAL,
                "via" => record.route,
                "outcome" => outcome,
                "reason" => reason,
            )
            .increment(1);
            if let Some(method) = extra.mcp_method.as_deref() {
                metrics::histogram!(
                    MCP_DURATION,
                    "mcp_method_name" => method_label(method),
                    "gen_ai_tool_name" => tool_label(&record.tools, &approved),
                    "outcome" => outcome,
                )
                .record(record.total_ms as f64 / 1000.0);
            }
            // One sample per wake: a request that joined another's wake
            // waited on it but did not begin it.
            for wake in extra.wakes.iter().filter(|w| !w.joined) {
                metrics::histogram!(
                    WAKE_DURATION,
                    "service" => wake.service.clone(),
                    "result" => wake_label(wake.result),
                )
                .record(wake.ms as f64 / 1000.0);
            }
        });
    }

    /// Folds the recorded histogram samples into their buckets. A scrape
    /// does this as well; without one they would all stay in memory.
    pub fn upkeep(&self) {
        self.handle.run_upkeep();
    }

    /// Reads the gauges from `state` and renders the text exposition.
    pub fn render(&self, state: &AppState) -> String {
        let catalog = state.catalog.load();
        let apps: Vec<&String> = catalog
            .services
            .iter()
            .filter(|(_, s)| s.external.is_none())
            .map(|(name, _)| name)
            .collect();
        let runtimes = state.runtime_states.load();
        let awake = apps
            .iter()
            .filter(|name| {
                runtimes
                    .get(name.as_str())
                    .is_some_and(|r| r.is_running() == Some(true))
            })
            .count();
        self.with(|| {
            gauge!(APPS_INSTALLED).set(apps.len() as f64);
            gauge!(APPS_AWAKE).set(awake as f64);
            if let Some(ledger) = state.ledger.get() {
                gauge!(LEDGER_QUEUE_DEPTH).set(ledger.queue_depth() as f64);
                counter!(LEDGER_GAPS_TOTAL).absolute(ledger.gaps_total());
            }
        });
        self.handle.render()
    }
}

/// Runs [`Metrics::upkeep`] on a timer for as long as the gateway runs.
pub fn spawn_upkeep(state: Arc<AppState>) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(UPKEEP_INTERVAL);
        loop {
            tick.tick().await;
            if let Some(metrics) = state.metrics.get() {
                metrics.upkeep();
            }
        }
    })
}

/// `GET /metrics` on the metrics listener. With `bearer_token` set, only a
/// request carrying it is answered.
pub async fn metrics_handler(
    State((state, token)): State<(Arc<AppState>, Option<Arc<str>>)>,
    headers: HeaderMap,
) -> Response {
    if let Some(token) = token {
        let sent = headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .unwrap_or("");
        if !crate::oauth::pkce::constant_time_eq(sent.as_bytes(), token.as_bytes()) {
            return (
                StatusCode::UNAUTHORIZED,
                [(header::WWW_AUTHENTICATE, "Bearer")],
            )
                .into_response();
        }
    }
    let Some(metrics) = state.metrics.get() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    (
        [(
            header::CONTENT_TYPE,
            "text/plain; version=0.0.4; charset=utf-8",
        )],
        metrics.render(&state),
    )
        .into_response()
}

/// The metrics listener's router: `/metrics` and nothing else.
pub fn router(state: Arc<AppState>, bearer_token: Option<String>) -> axum::Router {
    axum::Router::new()
        .route("/metrics", axum::routing::get(metrics_handler))
        .with_state((state, bearer_token.map(Arc::from)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn method_and_tool_labels_are_bounded() {
        assert_eq!(method_label("tools/call"), "tools/call");
        assert_eq!(method_label("x/../../etc"), "other");
        let approved = |t: &str| t == "search";
        assert_eq!(tool_label(&[], approved), "");
        assert_eq!(tool_label(&["search".into()], approved), "search");
        assert_eq!(tool_label(&["evil-name".into()], approved), TOOL_UNAPPROVED);
        assert_eq!(
            tool_label(&["search".into(), "search2".into()], approved),
            TOOL_BATCH
        );
    }

    #[test]
    fn reasons_are_short_kebab_words() {
        assert_eq!(reason_label(None), "");
        assert_eq!(reason_label(Some("rate-limit")), "rate-limit");
        assert_eq!(reason_label(Some("Has Spaces")), "other");
        assert_eq!(reason_label(Some(&"a".repeat(49))), "other");
    }
}
