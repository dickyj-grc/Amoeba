//! Read side of the ledger for the console's Activity page.
//!
//! Every read is for one organisation: the reading admin's own, which the
//! route takes from the verified token and this module only ever filters by.
//! Who may read at all is decided by the route (admin rights, as for the rest
//! of `/admin`); finer reader scopes are not decided yet.
//!
//! Units are never mixed: HTTP request records, hub tool calls and lifecycle
//! operations are counted apart. Reads are bounded: a list page looks through
//! at most [`SCAN_WINDOW`] rows and returns a cursor to look further back; a
//! summary reads at most [`SUMMARY_ROWS`] rows per source and says when it
//! stopped early. Nothing here infers a missing value: absent timings stay
//! absent and a wake without a recorded end stays unknown.

use std::collections::{BTreeMap, HashMap};

use rusqlite::{Connection, Row, params};
use serde_json::{Value, json};

use super::Ledger;

/// Rows one list page looks through at most.
pub const SCAN_WINDOW: i64 = 2_000;
/// Rows one summary reads at most from each source.
pub const SUMMARY_ROWS: usize = 10_000;
/// Items one list page returns at most.
pub const MAX_PAGE: usize = 100;
/// Rows reach the store in commit order, and their stored time can trail it
/// slightly; a summary keeps reading this far past its window start.
const ORDER_SLACK_MS: i64 = 60_000;
/// Items one lookup returns at most from each source.
const LOOKUP_ROWS: i64 = 20;
/// Items a summary ranks.
const TOP: usize = 10;

/// One page of request records, newest first. Only rows whose verified
/// organisation is `org`: rows refused before any token was checked carry a
/// caller-chosen request ID and path, belong to no tenant, and are not read.
#[derive(Clone, Debug)]
pub struct RequestQuery {
    pub org: String,
    /// Only rows older than this `seq` (the previous page's cursor).
    pub before: Option<i64>,
    pub limit: usize,
    pub outcome: Option<String>,
    pub app: Option<String>,
    pub tool: Option<String>,
    /// Only MCP replies the gateway could not read in full.
    pub uninspected_only: bool,
    /// Successful admin API reads (the console's own polling) are left out
    /// unless asked for; they are still stored.
    pub include_console_reads: bool,
}

const REQUEST_COLS: &str = "seq, request_id, request_id_source, occurred_at_ms, time_trust, method, route, caller,
    org_id, sub, via, services, operation, tools, status, outcome, reason, wake_ms, upstream_ms, total_ms, calls,
    mcp_check, mcp_batch, mcp_replies, mcp_jsonrpc_errors, mcp_tool_errors, instance_id, record_seq, wake_id,
    wake_joined";

/// A request row as the Activity API returns it. The caller-sent
/// `client_request_id` is left out: it is a caller's label, still under
/// security review, and never an identity.
fn request_row(r: &Row) -> rusqlite::Result<(i64, Value)> {
    let list = |i: usize| -> rusqlite::Result<Value> {
        Ok(serde_json::from_str(&r.get::<_, String>(i)?).unwrap_or(Value::Null))
    };
    let seq: i64 = r.get(0)?;
    Ok((
        seq,
        json!({
            "seq": seq,
            "request_id": r.get::<_, String>(1)?,
            "request_id_source": r.get::<_, String>(2)?,
            "occurred_at_ms": r.get::<_, i64>(3)?,
            "time_trust": r.get::<_, String>(4)?,
            "method": r.get::<_, String>(5)?,
            "route": r.get::<_, String>(6)?,
            "caller": r.get::<_, Option<String>>(7)?,
            "sub": r.get::<_, Option<String>>(9)?,
            "via": r.get::<_, Option<String>>(10)?,
            "services": list(11)?,
            "operation": r.get::<_, Option<String>>(12)?,
            "tools": list(13)?,
            "status": r.get::<_, i64>(14)?,
            "outcome": r.get::<_, String>(15)?,
            "reason": r.get::<_, Option<String>>(16)?,
            "wake_ms": r.get::<_, Option<i64>>(17)?,
            "upstream_ms": r.get::<_, Option<i64>>(18)?,
            "total_ms": r.get::<_, i64>(19)?,
            "calls": r.get::<_, i64>(20)?,
            "mcp_check": r.get::<_, Option<String>>(21)?,
            "mcp_batch": r.get::<_, Option<i64>>(22)?.map(|b| b != 0),
            "mcp_replies": r.get::<_, Option<i64>>(23)?,
            "mcp_jsonrpc_errors": r.get::<_, Option<i64>>(24)?,
            "mcp_tool_errors": r.get::<_, Option<i64>>(25)?,
            "instance_id": r.get::<_, String>(26)?,
            "record_seq": r.get::<_, i64>(27)?,
            "wake_id": r.get::<_, Option<String>>(28)?,
            "wake_joined": r.get::<_, Option<i64>>(29)?.map(|j| j != 0),
        }),
    ))
}

const LIFECYCLE_COLS: &str = "seq, instance_id, instance_seq, occurred_at_ms, time_trust, app, orgs, kind,
    phase, operation_id, cause, reason, duration_ms, request_id, request_org, version_from, version_to";

/// Apps this org may see events of: its own, and apps shared by all.
const LIFECYCLE_VISIBLE: &str =
    "(EXISTS (SELECT 1 FROM json_each(orgs) WHERE value = :org) OR orgs = '[]')";

/// A lifecycle row; the request that began a wake is shown only to the
/// organisation that request came from.
fn lifecycle_row(r: &Row, org: &str) -> rusqlite::Result<(i64, Value)> {
    let seq: i64 = r.get(0)?;
    let request_org: Option<String> = r.get(14)?;
    let request_id: Option<String> = r.get(13)?;
    let shown = request_org.as_deref() == Some(org);
    Ok((
        seq,
        json!({
            "seq": seq,
            "instance_id": r.get::<_, String>(1)?,
            "instance_seq": r.get::<_, i64>(2)?,
            "occurred_at_ms": r.get::<_, i64>(3)?,
            "time_trust": r.get::<_, String>(4)?,
            "app": r.get::<_, String>(5)?,
            "shared": r.get::<_, String>(6)? == "[]",
            "kind": r.get::<_, String>(7)?,
            "phase": r.get::<_, String>(8)?,
            "operation_id": r.get::<_, Option<String>>(9)?,
            "cause": r.get::<_, Option<String>>(10)?,
            "reason": r.get::<_, Option<String>>(11)?,
            "duration_ms": r.get::<_, Option<i64>>(12)?,
            "request_id": if shown { request_id } else { None },
            "version_from": r.get::<_, Option<String>>(15)?,
            "version_to": r.get::<_, Option<String>>(16)?,
        }),
    ))
}

/// The rows a page looked through: how many, and the lowest and highest
/// `seq` and the oldest time among them.
struct Window {
    count: i64,
    low: i64,
    high: i64,
    oldest_ms: Option<i64>,
}

impl Window {
    fn read(conn: &Connection, sql: &str, args: &[&dyn rusqlite::ToSql]) -> rusqlite::Result<Self> {
        conn.prepare_cached(sql)?.query_row(args, |r| {
            Ok(Window {
                count: r.get(0)?,
                low: r.get::<_, Option<i64>>(1)?.unwrap_or(0),
                high: r.get::<_, Option<i64>>(2)?.unwrap_or(0),
                oldest_ms: r.get(3)?,
            })
        })
    }

    /// Where the next page starts: after the last item shown when the page
    /// is full, else below this window when it was full (older rows may
    /// still match), else nowhere.
    fn next_before(&self, items: &mut Vec<(i64, Value)>, limit: usize) -> Option<i64> {
        if items.len() > limit {
            items.truncate(limit);
            items.last().map(|(s, _)| *s)
        } else if self.count >= SCAN_WINDOW {
            Some(self.low)
        } else {
            None
        }
    }

    fn page(self, mut items: Vec<(i64, Value)>, limit: usize) -> Value {
        let next_before = self.next_before(&mut items, limit);
        json!({
            "items": items.into_iter().map(|(_, v)| v).collect::<Vec<_>>(),
            "next_before": next_before,
            "rows_searched": self.count,
            "searched_back_to_ms": self.oldest_ms,
        })
    }
}

/// Nearest-rank percentile of sorted values.
fn percentile(sorted: &[i64], p: usize) -> Option<i64> {
    if sorted.is_empty() {
        return None;
    }
    let rank = (p * sorted.len()).div_ceil(100).max(1);
    sorted.get(rank - 1).copied()
}

fn names(text: &str) -> Vec<String> {
    serde_json::from_str::<Vec<String>>(text).unwrap_or_default()
}

fn bump(map: &mut BTreeMap<String, i64>, key: &str) {
    *map.entry(key.to_string()).or_insert(0) += 1;
}

impl Ledger {
    /// One page of request records, newest first.
    pub fn activity_requests(&self, q: &RequestQuery) -> Result<Value, String> {
        let org = &q.org;
        let before = q.before.unwrap_or(i64::MAX);
        let limit = q.limit.clamp(1, MAX_PAGE);
        self.with_reader(|conn| {
            let window = Window::read(
                conn,
                "SELECT count(*), min(seq), max(seq), min(occurred_at_ms) FROM (
                    SELECT seq, occurred_at_ms FROM http_requests
                    WHERE org_id = ?1 AND seq < ?2 ORDER BY seq DESC LIMIT ?3)",
                &[org, &before, &SCAN_WINDOW],
            )?;
            let items = if window.count == 0 {
                Vec::new()
            } else {
                conn.prepare_cached(&format!(
                    "SELECT {REQUEST_COLS} FROM http_requests
                     WHERE org_id = ?1 AND seq BETWEEN ?2 AND ?3
                       AND (?4 IS NULL OR outcome = ?4)
                       AND (?5 IS NULL OR EXISTS (SELECT 1 FROM json_each(services) WHERE value = ?5))
                       AND (?6 IS NULL OR EXISTS (SELECT 1 FROM json_each(tools) WHERE value = ?6))
                       AND (NOT ?7 OR (mcp_check IS NOT NULL AND mcp_check <> 'checked'))
                       AND (?8 OR NOT (route = 'admin' AND method = 'GET' AND outcome = 'ok'))
                     ORDER BY seq DESC LIMIT ?9"
                ))?
                .query_map(
                    params![
                        org,
                        window.low,
                        window.high,
                        q.outcome,
                        q.app,
                        q.tool,
                        q.uninspected_only,
                        q.include_console_reads,
                        (limit + 1) as i64
                    ],
                    request_row,
                )?
                .collect::<rusqlite::Result<Vec<_>>>()?
            };
            Ok(window.page(items, limit))
        })
        .map_err(|e| format!("ledger read: {e}"))
    }

    /// Everything stored under one request ID for this org: its request
    /// records (a reused ID gives several, never merged), the hub tool calls
    /// made with it, and wakes it began. A caller may send its own ID and
    /// reuse it, so nothing here is tied to one record: the three lists are
    /// returned side by side, with how many records share the ID.
    pub fn activity_lookup(&self, org: &str, request_id: &str) -> Result<Value, String> {
        self.with_reader(|conn| {
            let requests = conn
                .prepare_cached(&format!(
                    "SELECT {REQUEST_COLS} FROM http_requests
                     WHERE request_id = ?1 AND org_id = ?2
                     ORDER BY seq LIMIT ?3"
                ))?
                .query_map(params![request_id, org, LOOKUP_ROWS + 1], request_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let tool_calls = conn
                .prepare_cached(
                    "SELECT seq, instance_id, occurred_at_ms, time_trust, service, tool, outcome, reason, work_id
                     FROM ledger_events
                     WHERE request_id = ?1 AND kind = 'tool_call' AND org_id = ?2
                     ORDER BY seq LIMIT ?3",
                )?
                .query_map(params![request_id, org, LOOKUP_ROWS + 1], |r| {
                    Ok(json!({
                        "seq": r.get::<_, i64>(0)?,
                        "instance_id": r.get::<_, String>(1)?,
                        "occurred_at_ms": r.get::<_, i64>(2)?,
                        "time_trust": r.get::<_, String>(3)?,
                        "service": r.get::<_, Option<String>>(4)?,
                        "tool": r.get::<_, Option<String>>(5)?,
                        "outcome": r.get::<_, Option<String>>(6)?,
                        "reason": r.get::<_, Option<String>>(7)?,
                        "work_id": r.get::<_, Option<String>>(8)?,
                    }))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            // Wakes this org's request began, with every event of each.
            let ops: Vec<String> = conn
                .prepare_cached(
                    "SELECT DISTINCT operation_id FROM app_lifecycle_events
                     WHERE request_id = ?1 AND request_org = ?2 AND operation_id IS NOT NULL
                     LIMIT ?3",
                )?
                .query_map(params![request_id, org, LOOKUP_ROWS], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            let mut lifecycle = Vec::new();
            for op in &ops {
                let mut stmt = conn.prepare_cached(&format!(
                    "SELECT {LIFECYCLE_COLS} FROM app_lifecycle_events
                     WHERE operation_id = :op AND {LIFECYCLE_VISIBLE} ORDER BY seq"
                ))?;
                let rows = stmt.query_map(
                    rusqlite::named_params! {":op": op, ":org": org},
                    |r| lifecycle_row(r, org),
                )?;
                for row in rows {
                    lifecycle.push(row?.1);
                }
            }
            Ok((requests, tool_calls, lifecycle))
        })
        .map(|(mut requests, mut tool_calls, lifecycle)| {
            let truncated = requests.len() as i64 > LOOKUP_ROWS || tool_calls.len() as i64 > LOOKUP_ROWS;
            requests.truncate(LOOKUP_ROWS as usize);
            tool_calls.truncate(LOOKUP_ROWS as usize);
            let correlation = match requests.len() {
                0 => "none",
                1 => "single_record",
                _ => "ambiguous",
            };
            json!({
                "request_id": request_id,
                "correlation": correlation,
                "requests": requests.into_iter().map(|(_, v)| v).collect::<Vec<_>>(),
                "tool_calls": tool_calls,
                "lifecycle": lifecycle,
                "truncated": truncated,
            })
        })
        .map_err(|e| format!("ledger read: {e}"))
    }

    /// One page of lifecycle events this org may see, newest first.
    pub fn activity_lifecycle(
        &self,
        org: &str,
        app: Option<&str>,
        before: Option<i64>,
        limit: usize,
    ) -> Result<Value, String> {
        let before = before.unwrap_or(i64::MAX);
        let limit = limit.clamp(1, MAX_PAGE);
        self.with_reader(|conn| {
            let window = Window::read(
                conn,
                "SELECT count(*), min(seq), max(seq), min(occurred_at_ms) FROM (
                    SELECT seq, occurred_at_ms FROM app_lifecycle_events
                    WHERE seq < ?1 AND (?2 IS NULL OR app = ?2) ORDER BY seq DESC LIMIT ?3)",
                &[&before, &app, &SCAN_WINDOW],
            )?;
            let items = if window.count == 0 {
                Vec::new()
            } else {
                let mut stmt = conn.prepare_cached(&format!(
                    "SELECT {LIFECYCLE_COLS} FROM app_lifecycle_events
                     WHERE seq BETWEEN :low AND :high AND (:app IS NULL OR app = :app) AND {LIFECYCLE_VISIBLE}
                     ORDER BY seq DESC LIMIT :limit"
                ))?;
                stmt.query_map(
                    rusqlite::named_params! {
                        ":low": window.low, ":high": window.high, ":app": app, ":org": org,
                        ":limit": (limit + 1) as i64,
                    },
                    |r| lifecycle_row(r, org),
                )?
                .collect::<rusqlite::Result<Vec<_>>>()?
            };
            Ok(window.page(items, limit))
        })
        .map_err(|e| format!("ledger read: {e}"))
    }

    /// Counts for this org since `since_ms`: request outcomes and MCP
    /// inspection, hub tool-call outcomes, the slowest single-tool requests,
    /// wakes per app, and what is known to be missing.
    pub fn activity_summary(
        &self,
        org: &str,
        since_ms: i64,
        until_ms: i64,
    ) -> Result<Value, String> {
        self.with_reader(|conn| {
            Ok(json!({
                "window": {"since_ms": since_ms, "until_ms": until_ms},
                "requests": request_summary(conn, org, since_ms)?,
                "tool_calls": tool_summary(conn, org, since_ms)?,
                "wakes": wake_summary(conn, org, since_ms)?,
                "coverage": coverage(conn, org, since_ms)?,
            }))
        })
        .map_err(|e| format!("ledger read: {e}"))
    }
}

/// Reads rows newest first until `SUMMARY_ROWS` or rows older than the
/// window (plus slack); `keep` gets rows inside the window. Returns how many
/// rows were kept, whether it stopped at the cap, and the oldest time kept.
fn scan_newest(
    conn: &Connection,
    sql: &str,
    args: &[&dyn rusqlite::ToSql],
    since_ms: i64,
    time_col: usize,
    mut keep: impl FnMut(&Row) -> rusqlite::Result<()>,
) -> rusqlite::Result<(usize, bool, Option<i64>)> {
    let mut stmt = conn.prepare_cached(sql)?;
    let mut rows = stmt.query(args)?;
    let (mut kept, mut oldest) = (0usize, None);
    while let Some(row) = rows.next()? {
        let at: i64 = row.get(time_col)?;
        if at < since_ms - ORDER_SLACK_MS {
            break;
        }
        if at < since_ms {
            continue;
        }
        if kept == SUMMARY_ROWS {
            return Ok((kept, true, oldest));
        }
        keep(row)?;
        kept += 1;
        oldest = Some(oldest.map_or(at, |o: i64| o.min(at)));
    }
    Ok((kept, false, oldest))
}

#[derive(Default)]
struct Slow {
    upstream: Vec<i64>,
    mcp_checked: i64,
    mcp_with_tool_errors: i64,
    mcp_uninspected: i64,
}

/// Request outcomes and MCP inspection, and per single-tool request the
/// upstream time. A request naming several tools has no per-tool time, so it
/// is left out of the slowest tools and counted as such.
fn request_summary(conn: &Connection, org: &str, since_ms: i64) -> rusqlite::Result<Value> {
    let mut by_outcome = BTreeMap::new();
    let mut by_mcp_check = BTreeMap::new();
    let (mut total, mut console_reads, mut uninspected) = (0i64, 0i64, 0i64);
    let (mut multi_tool, mut no_upstream) = (0i64, 0i64);
    let mut slow: HashMap<(String, String), Slow> = HashMap::new();
    let (rows, truncated, oldest) = scan_newest(
        conn,
        "SELECT occurred_at_ms, method, route, outcome, mcp_check, services, tools, calls, upstream_ms,
                mcp_tool_errors
         FROM http_requests WHERE org_id = ?1 ORDER BY seq DESC",
        &[&org],
        since_ms,
        0,
        |r| {
            let (method, route, outcome): (String, String, String) = (r.get(1)?, r.get(2)?, r.get(3)?);
            if route == "admin" && method == "GET" && outcome == "ok" {
                console_reads += 1;
                return Ok(());
            }
            total += 1;
            bump(&mut by_outcome, &outcome);
            let check: Option<String> = r.get(4)?;
            bump(&mut by_mcp_check, check.as_deref().unwrap_or("not_mcp"));
            let unread = check.as_deref().is_some_and(|c| c != "checked");
            if unread {
                uninspected += 1;
            }
            let (services, tools) = (names(&r.get::<_, String>(5)?), names(&r.get::<_, String>(6)?));
            if tools.is_empty() {
                return Ok(());
            }
            // Several tools or calls in one request: no per-tool time. A
            // request refused before any call (calls 0) has no upstream time.
            if tools.len() != 1 || services.len() != 1 || r.get::<_, i64>(7)? > 1 {
                multi_tool += 1;
                return Ok(());
            }
            let Some(upstream) = r.get::<_, Option<i64>>(8)?.filter(|_| r.get::<_, i64>(7).ok() == Some(1)) else {
                no_upstream += 1;
                return Ok(());
            };
            let s = slow
                .entry((services[0].clone(), tools[0].clone()))
                .or_default();
            s.upstream.push(upstream);
            match check.as_deref() {
                Some("checked") => {
                    s.mcp_checked += 1;
                    if r.get::<_, Option<i64>>(9)?.unwrap_or(0) > 0 {
                        s.mcp_with_tool_errors += 1;
                    }
                }
                Some(_) => s.mcp_uninspected += 1,
                None => {}
            }
            Ok(())
        },
    )?;
    let mut slowest: Vec<Value> = slow
        .into_iter()
        .map(|((service, tool), mut s)| {
            s.upstream.sort_unstable();
            json!({
                "service": service, "tool": tool, "requests": s.upstream.len(),
                "p50_ms": percentile(&s.upstream, 50), "p95_ms": percentile(&s.upstream, 95),
                "max_ms": s.upstream.last(),
                "mcp_checked": s.mcp_checked, "mcp_with_tool_errors": s.mcp_with_tool_errors,
                "mcp_uninspected": s.mcp_uninspected,
            })
        })
        .collect();
    slowest.sort_by(|a, b| {
        b["p95_ms"]
            .as_i64()
            .cmp(&a["p95_ms"].as_i64())
            .then_with(|| a["service"].as_str().cmp(&b["service"].as_str()))
            .then_with(|| a["tool"].as_str().cmp(&b["tool"].as_str()))
    });
    slowest.truncate(TOP);
    Ok(json!({
        "unit": "http_request",
        "rows_read": rows, "truncated": truncated, "oldest_ms": oldest,
        "total": total, "console_reads": console_reads,
        "by_outcome": by_outcome, "by_mcp_check": by_mcp_check,
        "incomplete": by_outcome.get("incomplete").copied().unwrap_or(0),
        "mcp_uninspected": uninspected,
        "slowest_tools": {
            "unit": "single_tool_request", "measure": "upstream_ms",
            "excluded_multi_tool": multi_tool, "excluded_no_upstream_time": no_upstream,
            "items": slowest,
        },
    }))
}

const TOOL_OUTCOMES: [&str; 5] = [
    "ok",
    "tool_error",
    "upstream_rpc_error",
    "gateway_refused",
    "rpc_error",
];

/// Hub `tools/call` outcomes per tool, one count per witnessed call. `ok`
/// means the app answered without an error; it is not verified business work.
fn tool_summary(conn: &Connection, org: &str, since_ms: i64) -> rusqlite::Result<Value> {
    let mut per: BTreeMap<(String, String), BTreeMap<String, i64>> = BTreeMap::new();
    let mut by_outcome = BTreeMap::new();
    let (rows, truncated, oldest) = scan_newest(
        conn,
        "SELECT occurred_at_ms, service, tool, outcome FROM ledger_events
         WHERE kind = 'tool_call' AND org_id = ?1 ORDER BY seq DESC",
        &[&org],
        since_ms,
        0,
        |r| {
            let service: Option<String> = r.get(1)?;
            let tool: Option<String> = r.get(2)?;
            let outcome: Option<String> = r.get(3)?;
            let outcome = outcome
                .filter(|o| TOOL_OUTCOMES.contains(&o.as_str()))
                .unwrap_or_else(|| "other".into());
            bump(&mut by_outcome, &outcome);
            let key = (
                service.unwrap_or_else(|| "(none)".into()),
                tool.unwrap_or_else(|| "(none)".into()),
            );
            bump(per.entry(key).or_default(), &outcome);
            Ok(())
        },
    )?;
    let get = |m: &BTreeMap<String, i64>, k: &str| m.get(k).copied().unwrap_or(0);
    let mut failing: Vec<Value> = per
        .iter()
        .map(|((service, tool), m)| {
            let app_failures = get(m, "tool_error") + get(m, "upstream_rpc_error");
            json!({
                "service": service, "tool": tool, "calls": m.values().sum::<i64>(),
                "ok": get(m, "ok"), "tool_error": get(m, "tool_error"),
                "upstream_rpc_error": get(m, "upstream_rpc_error"),
                "gateway_refused": get(m, "gateway_refused"), "rpc_error": get(m, "rpc_error"),
                "other": get(m, "other"), "app_failures": app_failures,
            })
        })
        .filter(|v| v["app_failures"].as_i64() > Some(0) || v["gateway_refused"].as_i64() > Some(0))
        .collect();
    failing.sort_by(|a, b| {
        b["app_failures"]
            .as_i64()
            .cmp(&a["app_failures"].as_i64())
            .then_with(|| {
                b["gateway_refused"]
                    .as_i64()
                    .cmp(&a["gateway_refused"].as_i64())
            })
            .then_with(|| a["service"].as_str().cmp(&b["service"].as_str()))
            .then_with(|| a["tool"].as_str().cmp(&b["tool"].as_str()))
    });
    failing.truncate(TOP);
    Ok(json!({
        "unit": "hub_tool_call",
        "rows_read": rows, "truncated": truncated, "oldest_ms": oldest,
        "total": rows, "by_outcome": by_outcome, "most_failing": failing,
    }))
}

#[derive(Default)]
struct Wake {
    app: String,
    requested: bool,
    end: Option<(String, Option<i64>)>,
}

/// Wakes per app this org may see: begun, completed, failed, and those with
/// no recorded end (unknown: still running, or the gateway stopped first).
fn wake_summary(conn: &Connection, org: &str, since_ms: i64) -> rusqlite::Result<Value> {
    let mut ops: HashMap<String, Wake> = HashMap::new();
    let (rows, truncated, oldest) = scan_newest(
        conn,
        &format!(
            "SELECT occurred_at_ms, app, phase, operation_id, duration_ms FROM app_lifecycle_events
             WHERE kind = 'app.wake' AND {LIFECYCLE_VISIBLE} ORDER BY seq DESC"
        ),
        &[&org],
        since_ms,
        0,
        |r| {
            let Some(op) = r.get::<_, Option<String>>(3)? else {
                return Ok(());
            };
            let w = ops.entry(op).or_default();
            w.app = r.get(1)?;
            match r.get::<_, String>(2)?.as_str() {
                "requested" => w.requested = true,
                phase @ ("completed" | "failed") => {
                    w.end = Some((phase.to_string(), r.get(4)?));
                }
                _ => {}
            }
            Ok(())
        },
    )?;
    let mut per: BTreeMap<String, (i64, i64, i64, i64, Vec<i64>)> = BTreeMap::new();
    for w in ops.into_values().filter(|w| w.requested) {
        let e = per.entry(w.app).or_default();
        e.0 += 1;
        match w.end {
            Some((phase, took)) if phase == "completed" => {
                e.1 += 1;
                e.4.extend(took);
            }
            Some(_) => e.2 += 1,
            None => e.3 += 1,
        }
    }
    let items: Vec<Value> = per
        .into_iter()
        .map(|(app, (wakes, completed, failed, unknown, mut took))| {
            took.sort_unstable();
            json!({
                "app": app, "wakes": wakes, "completed": completed, "failed": failed,
                "unknown": unknown, "p50_ms": percentile(&took, 50), "max_ms": took.last(),
            })
        })
        .collect();
    Ok(json!({
        "unit": "wake_operation",
        "rows_read": rows, "truncated": truncated, "oldest_ms": oldest, "items": items,
    }))
}

/// What is known to be missing. This org's own tool-call gaps carry their
/// counts. Markers that belong to no tenant (unattributed tool-call gaps,
/// request and lifecycle gaps, unclean stops) are listed with their time
/// only: their counts may include other tenants' records.
fn coverage(conn: &Connection, org: &str, since_ms: i64) -> rusqlite::Result<Value> {
    let own: Vec<Value> = conn
        .prepare_cached(
            "SELECT reason, coalesce(sum(gap_count), 0), count(*), min(gap_from_ms), max(gap_to_ms)
             FROM ledger_events
             WHERE kind = 'ledger.gap' AND org_id = ?1 AND coalesce(gap_to_ms, occurred_at_ms) >= ?2
             GROUP BY reason ORDER BY reason",
        )?
        .query_map(params![org, since_ms], |r| {
            Ok(json!({
                "reason": r.get::<_, Option<String>>(0)?, "dropped": r.get::<_, i64>(1)?,
                "markers": r.get::<_, i64>(2)?, "from_ms": r.get::<_, Option<i64>>(3)?,
                "to_ms": r.get::<_, Option<i64>>(4)?,
            }))
        })?
        .collect::<rusqlite::Result<_>>()?;
    const INSTANCE: &str = "((kind = 'ledger.gap' AND org_id IS NULL)
        OR kind IN ('ledger.request_gap', 'ledger.lifecycle_gap', 'ledger.recovered'))
        AND coalesce(gap_to_ms, occurred_at_ms) >= ?1";
    let count: i64 = conn
        .prepare_cached(&format!(
            "SELECT count(*) FROM ledger_events WHERE {INSTANCE}"
        ))?
        .query_row(params![since_ms], |r| r.get(0))?;
    let markers: Vec<Value> = conn
        .prepare_cached(&format!(
            "SELECT kind, reason, gap_from_ms, gap_to_ms, occurred_at_ms FROM ledger_events
             WHERE {INSTANCE} ORDER BY seq DESC LIMIT 50"
        ))?
        .query_map(params![since_ms], |r| {
            Ok(json!({
                "kind": r.get::<_, String>(0)?, "reason": r.get::<_, Option<String>>(1)?,
                "from_ms": r.get::<_, Option<i64>>(2)?, "to_ms": r.get::<_, Option<i64>>(3)?,
                "written_at_ms": r.get::<_, i64>(4)?,
            }))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let recording_since: Option<i64> = conn
        .prepare_cached(
            "SELECT min(occurred_at_ms) FROM ledger_events WHERE kind = 'ledger.started'",
        )?
        .query_row([], |r| r.get(0))?;
    Ok(json!({
        "org_tool_call_gaps": own,
        "instance_markers": {"count": count, "items": markers},
        "recording_since_ms": recording_since,
        "tool_calls_recorded_for": "hub tools/call only",
    }))
}
