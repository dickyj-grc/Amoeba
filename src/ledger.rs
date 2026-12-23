//! One canonical work ledger for hub `tools/call`.
//!
//! SQLite, one writer thread, WAL + `synchronous=FULL`, keyset reads. Off unless `[ledger]` is configured, so
//! a gateway without it behaves exactly as before.
//!
//! Design choice: SQLite is the only database engine for this ledger and its
//! query API (no second store). Audit-chain columns `prev_hash` / `hash`
//! exist and stay NULL: tamper evidence is not implemented, and none is
//! claimed.
//!
//! Hardening: the store's files are checked and kept at mode
//! 0600 before SQLite opens them ([`secure_store`]); the schema is versioned
//! with `PRAGMA user_version` ([`SCHEMA_VERSION`]); test-only controls exist
//! only in builds with the `ledger-test-hooks` feature ([`test_controls`]).
//!
//! Provisional choices (reversible):
//! - Application identity: none is verified. `credential_ref` records which
//!   credential was used (`tok:<jti>` for a `use` personal token,
//!   `oauth:<client_id>`); it is never part of a Work ID, and works are keyed
//!   by `(org_id, sub)`.
//! - Acknowledgement: the hub waits for the commit for at most `durable_wait_ms`, then
//!   answers `pending`. The tool result is never withheld or changed.
//! - Hashes: no argument or result hashes; neither is stored in any form.
//!
//! Schema 2 adds `http_requests`: the request log's one
//! record per HTTP request ([`crate::metering::request_log::Record`]), stored
//! by the same writer thread through the same bounded queue. It is kept apart
//! from `ledger_events` (tool calls, Work IDs, markers): a request record is
//! not evidence of work, and its rows never join a work. No retention or
//! pruning exists yet (production policy is undecided).
//!
//! Schema 3 adds `app_lifecycle_events`: what the gateway
//! did to an app or saw happen to it (image pull, start, ready, wake, stop,
//! catalog install or upgrade), through the same writer and queue. A
//! lifecycle event is not evidence of work either, and it is not a measure
//! of memory or money saved.
//!
//! Evidence gaps do not depend on the queue alone: every hub call gets an
//! `ingress_seq` before it is queued (holes in the store are calls that were
//! not recorded), refused calls are counted per `(org, sub)` outside the queue
//! and written as `ledger.gap` rows, and a start after an unclean stop writes
//! a `ledger.recovered` row covering the time in which trailing events may
//! have been lost.

use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::oneshot;

use crate::auth::Claims;

pub mod activity;

pub const SCOPE: &str = "hub_tools_call_only";
const MAX_BATCH: usize = 256;
/// Distinct `(org, sub)` keys kept for refused calls between two commits;
/// beyond this, refusals are still counted, but without attribution.
const MAX_GAP_KEYS: usize = 10_000;
const MAX_WORK_ARG_LEN: usize = 128;
pub const TEST_CLOCK_ENV: &str = "AMOEBA_LEDGER_TEST_CLOCK_OFFSET_MS";
/// The schema this build writes, kept in `PRAGMA user_version`. A store with
/// a higher version is refused untouched; a lower one is migrated forward
/// in one transaction, step by step, never by dropping or recreating data.
pub const SCHEMA_VERSION: i64 = 4;
/// Mode of the database and of its `-wal` / `-shm` files (SQLite creates
/// those with the database file's mode).
pub const STORE_FILE_MODE: u32 = 0o600;

/// `[ledger]` in `config.toml`.
#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct LedgerSettings {
    pub path: String,
    pub environment: String,
    pub data_class: String,
    #[serde(default = "default_capacity")]
    pub queue_capacity: usize,
    #[serde(default = "default_durable_wait")]
    pub durable_wait_ms: u64,
    #[serde(default = "default_idle_gap")]
    pub idle_gap_ms: i64,
    /// Test only (`ledger-test-hooks` builds): honour
    /// `AMOEBA_LEDGER_TEST_CLOCK_OFFSET_MS`; rows written with an offset say
    /// `time_trust = "test_clock"`. Other builds refuse to start when set.
    #[serde(default)]
    pub allow_test_clock: bool,
    /// Test only (`ledger-test-hooks` builds): allow `test_writer_delay_ms`.
    #[serde(default)]
    pub allow_test_hooks: bool,
    #[serde(default)]
    pub test_writer_delay_ms: u64,
}

fn default_capacity() -> usize {
    1024
}
fn default_durable_wait() -> u64 {
    1000
}
fn default_idle_gap() -> i64 {
    1_800_000
}

/// Schema 1: tool-call events, works and markers.
const SCHEMA_V1: &str = r#"
CREATE TABLE IF NOT EXISTS ledger_events (
    seq                 INTEGER PRIMARY KEY,
    event_id            TEXT    NOT NULL UNIQUE,
    kind                TEXT    NOT NULL,
    instance_id         TEXT    NOT NULL,
    ingress_seq         INTEGER,
    request_id          TEXT,
    client_request_id   TEXT,
    request_id_source   TEXT,
    request_event_index INTEGER,
    org_id              TEXT,
    sub                 TEXT,
    via                 TEXT,
    token_kind          TEXT,
    credential_ref      TEXT,
    work_id             TEXT,
    work_resolution     TEXT,
    occurred_at_ms      INTEGER NOT NULL,
    time_trust          TEXT    NOT NULL,
    service             TEXT,
    tool                TEXT,
    outcome             TEXT,
    reason              TEXT,
    gap_count           INTEGER,
    gap_from_ms         INTEGER,
    gap_to_ms           INTEGER,
    ingress_high        INTEGER,
    content_trust       TEXT    NOT NULL,
    environment         TEXT    NOT NULL,
    data_class          TEXT    NOT NULL,
    prev_hash           TEXT,
    hash                TEXT
) STRICT;
CREATE INDEX IF NOT EXISTS ix_events_work ON ledger_events (org_id, work_id, seq);
CREATE INDEX IF NOT EXISTS ix_events_cred ON ledger_events (org_id, sub, credential_ref, seq);
CREATE INDEX IF NOT EXISTS ix_events_kind ON ledger_events (kind, org_id, sub);
CREATE UNIQUE INDEX IF NOT EXISTS ux_events_ingress ON ledger_events (instance_id, ingress_seq) WHERE ingress_seq IS NOT NULL;
CREATE TRIGGER IF NOT EXISTS ledger_events_no_update BEFORE UPDATE ON ledger_events
    BEGIN SELECT RAISE(ABORT, 'ledger_events is append-only'); END;
CREATE TRIGGER IF NOT EXISTS ledger_events_no_delete BEFORE DELETE ON ledger_events
    BEGIN SELECT RAISE(ABORT, 'ledger_events is append-only'); END;

CREATE TABLE IF NOT EXISTS work_orders (
    work_id              TEXT    PRIMARY KEY,
    org_id               TEXT    NOT NULL,
    owner_sub            TEXT    NOT NULL,
    credential_ref       TEXT    NOT NULL,
    opened_at_ms         INTEGER NOT NULL,
    last_activity_at_ms  INTEGER NOT NULL,
    opened_by_request_id TEXT    NOT NULL,
    predecessor_work_id  TEXT
) STRICT;
CREATE INDEX IF NOT EXISTS ix_work_owner ON work_orders (org_id, owner_sub, last_activity_at_ms);

CREATE TABLE IF NOT EXISTS ledger_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL) STRICT;
"#;

/// Schema 2 adds the HTTP request records, one row per record the request
/// log writes. `request_id` is not unique: a trusted service may send the
/// same ID again, and a retry is a new request. What makes a row unique is
/// `(instance_id, record_seq)`: the gateway process and its own number for
/// the record. Identity columns are NULL when no token was verified; nothing
/// is ever inferred for them. Names only: no bodies, arguments, results,
/// queries, headers or tokens.
const SCHEMA_V2_ADD: &str = r#"
CREATE TABLE IF NOT EXISTS http_requests (
    seq                 INTEGER PRIMARY KEY,
    instance_id         TEXT    NOT NULL,
    record_seq          INTEGER NOT NULL,
    request_id          TEXT    NOT NULL,
    client_request_id   TEXT,
    request_id_source   TEXT    NOT NULL,
    occurred_at_ms      INTEGER NOT NULL,
    time_trust          TEXT    NOT NULL,
    method              TEXT    NOT NULL,
    route               TEXT    NOT NULL,
    caller              TEXT,
    org_id              TEXT,
    sub                 TEXT,
    via                 TEXT,
    services            TEXT    NOT NULL,
    operation           TEXT,
    tools               TEXT    NOT NULL,
    status              INTEGER NOT NULL,
    outcome             TEXT    NOT NULL,
    reason              TEXT,
    wake_ms             INTEGER,
    upstream_ms         INTEGER,
    total_ms            INTEGER NOT NULL,
    calls               INTEGER NOT NULL,
    mcp_check           TEXT,
    mcp_batch           INTEGER,
    mcp_replies         INTEGER,
    mcp_jsonrpc_errors  INTEGER,
    mcp_tool_errors     INTEGER,
    environment         TEXT    NOT NULL,
    data_class          TEXT    NOT NULL
) STRICT;
CREATE UNIQUE INDEX IF NOT EXISTS ux_requests_record ON http_requests (instance_id, record_seq);
CREATE INDEX IF NOT EXISTS ix_requests_owner ON http_requests (org_id, sub, seq);
CREATE INDEX IF NOT EXISTS ix_requests_request_id ON http_requests (request_id);
CREATE TRIGGER IF NOT EXISTS http_requests_no_update BEFORE UPDATE ON http_requests
    BEGIN SELECT RAISE(ABORT, 'http_requests is append-only'); END;
CREATE TRIGGER IF NOT EXISTS http_requests_no_delete BEFORE DELETE ON http_requests
    BEGIN SELECT RAISE(ABORT, 'http_requests is append-only'); END;
"#;

/// Schema 3 adds application lifecycle events, one row per transition the
/// gateway requested, completed, failed or observed, and on request records
/// the wake they waited on. `orgs` are the app's tenants when the event was
/// written (JSON array; empty for an app shared by all). `request_id` is the
/// request that started a wake, with its org kept beside it so another
/// tenant never sees it. Names, phases, short reason codes and versions
/// only: no image references, error text, environment, arguments or output.
const SCHEMA_V3_ADD: &str = r#"
CREATE TABLE IF NOT EXISTS app_lifecycle_events (
    seq             INTEGER PRIMARY KEY,
    instance_id     TEXT    NOT NULL,
    instance_seq    INTEGER NOT NULL,
    occurred_at_ms  INTEGER NOT NULL,
    time_trust      TEXT    NOT NULL,
    app             TEXT    NOT NULL,
    orgs            TEXT    NOT NULL,
    kind            TEXT    NOT NULL,
    phase           TEXT    NOT NULL,
    operation_id    TEXT,
    cause           TEXT,
    reason          TEXT,
    duration_ms     INTEGER,
    request_id      TEXT,
    request_org     TEXT,
    version_from    TEXT,
    version_to      TEXT,
    environment     TEXT    NOT NULL,
    data_class      TEXT    NOT NULL
) STRICT;
CREATE UNIQUE INDEX IF NOT EXISTS ux_lifecycle_event ON app_lifecycle_events (instance_id, instance_seq);
CREATE INDEX IF NOT EXISTS ix_lifecycle_app ON app_lifecycle_events (app, seq);
CREATE INDEX IF NOT EXISTS ix_lifecycle_operation ON app_lifecycle_events (operation_id);
CREATE TRIGGER IF NOT EXISTS app_lifecycle_events_no_update BEFORE UPDATE ON app_lifecycle_events
    BEGIN SELECT RAISE(ABORT, 'app_lifecycle_events is append-only'); END;
CREATE TRIGGER IF NOT EXISTS app_lifecycle_events_no_delete BEFORE DELETE ON app_lifecycle_events
    BEGIN SELECT RAISE(ABORT, 'app_lifecycle_events is append-only'); END;
ALTER TABLE http_requests ADD COLUMN wake_id TEXT;
ALTER TABLE http_requests ADD COLUMN wake_joined INTEGER;
"#;

/// Schema 4 adds indexes only, for the Activity reads: a
/// page of an organisation's request records or tool calls newest first, and
/// a lookup by request ID. No table or row changes.
const SCHEMA_V4_ADD: &str = r#"
CREATE INDEX IF NOT EXISTS ix_requests_org_seq ON http_requests (org_id, seq);
CREATE INDEX IF NOT EXISTS ix_events_kind_org_seq ON ledger_events (kind, org_id, seq);
CREATE INDEX IF NOT EXISTS ix_events_request ON ledger_events (request_id);
CREATE INDEX IF NOT EXISTS ix_lifecycle_request ON app_lifecycle_events (request_id);
"#;

/// The SQL that creates schema `version` from nothing, as this build knows
/// it; `None` for a version it does not know. Public for migration tests.
pub fn schema_sql(version: i64) -> Option<String> {
    match version {
        1 => Some(SCHEMA_V1.to_string()),
        2 => Some(format!("{SCHEMA_V1}{SCHEMA_V2_ADD}")),
        3 => Some(format!("{SCHEMA_V1}{SCHEMA_V2_ADD}{SCHEMA_V3_ADD}")),
        4 => Some(format!(
            "{SCHEMA_V1}{SCHEMA_V2_ADD}{SCHEMA_V3_ADD}{SCHEMA_V4_ADD}"
        )),
        _ => None,
    }
}

/// Lifecycle events may hold at most this share of the queue; with request
/// records (half) that always leaves a quarter for hub tool calls.
fn lifecycle_capacity(queue_capacity: usize) -> i64 {
    (queue_capacity / 4).max(1) as i64
}

/// One application lifecycle transition, as the gateway saw it. Build it
/// with [`LifecycleEvent::new`]; record it with [`note_lifecycle`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LifecycleEvent {
    pub app: String,
    pub orgs: Vec<String>,
    /// `image.pull`, `app.prepare`, `app.start`, `app.ready`, `app.wake`,
    /// `app.stop`, `app.observed_down`, `app.install`, `app.upgrade`,
    /// `app.replace` or `app.uninstall`.
    pub kind: &'static str,
    /// `requested` (asked, outcome not known yet), `completed`, `failed`,
    /// or `observed` (seen, not caused by the gateway).
    pub phase: &'static str,
    /// Ties the events of one operation (one prepare, wake or stop).
    pub operation_id: Option<String>,
    pub cause: Option<&'static str>,
    pub reason: Option<&'static str>,
    pub duration_ms: Option<u64>,
    pub request_id: Option<String>,
    pub request_org: Option<String>,
    pub version_from: Option<String>,
    pub version_to: Option<String>,
}

/// Versions are labels from a package manifest: kept short and printable.
fn version_label(v: Option<&str>) -> Option<String> {
    v.map(|v| {
        v.chars()
            .filter(|c| c.is_ascii_graphic())
            .take(64)
            .collect::<String>()
    })
    .filter(|v| !v.is_empty())
}

impl LifecycleEvent {
    pub fn new(app: &str, orgs: &[&str], kind: &'static str, phase: &'static str) -> Self {
        LifecycleEvent {
            app: app.to_string(),
            orgs: orgs.iter().map(|o| o.to_string()).collect(),
            kind,
            phase,
            operation_id: None,
            cause: None,
            reason: None,
            duration_ms: None,
            request_id: None,
            request_org: None,
            version_from: None,
            version_to: None,
        }
    }
    pub fn op(mut self, id: &str) -> Self {
        self.operation_id = Some(id.to_string());
        self
    }
    pub fn cause(mut self, cause: &'static str) -> Self {
        self.cause = Some(cause);
        self
    }
    pub fn reason(mut self, reason: &'static str) -> Self {
        self.reason = Some(reason);
        self
    }
    pub fn took(mut self, d: Duration) -> Self {
        self.duration_ms = Some(u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
        self
    }
    pub fn request(mut self, id: Option<String>, org: Option<String>) -> Self {
        self.request_id = id;
        self.request_org = org;
        self
    }
    pub fn versions(mut self, from: Option<&str>, to: Option<&str>) -> Self {
        self.version_from = version_label(from);
        self.version_to = version_label(to);
        self
    }
}

/// Records `event` when the ledger is on; does nothing when it is off.
/// Never waits, so no start, stop or request is held for the store.
pub fn note_lifecycle(ledger: Option<&Arc<Ledger>>, event: LifecycleEvent) {
    if let Some(ledger) = ledger {
        ledger.record_lifecycle(event);
    }
}

/// A fresh ID for one lifecycle operation.
pub fn new_operation_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

/// Request records may take at most this share of the queue, so a burst of
/// HTTP requests cannot push hub tool calls (Work ID evidence) out of it.
fn request_capacity(queue_capacity: usize) -> i64 {
    (queue_capacity / 2).max(1) as i64
}

/// One hub `tools/call` as the gateway saw it: names and outcome only, never
/// arguments, results, prompts or tokens.
#[derive(Debug, Clone)]
pub struct CallEvent {
    pub ingress_seq: u64,
    pub request_id: Option<String>,
    pub client_request_id: Option<String>,
    pub request_id_source: Option<&'static str>,
    pub org_id: Option<String>,
    pub sub: String,
    pub via: Option<String>,
    pub token_kind: Option<String>,
    pub credential_ref: Option<String>,
    /// `Some("new")` opens a work; any other value asks for that work.
    pub requested_work: Option<String>,
    pub requested_invalid: bool,
    pub service: String,
    pub tool: String,
    pub outcome: &'static str,
    pub reason: Option<String>,
}

#[derive(Debug, Clone)]
pub struct Committed {
    pub event_id: String,
    pub work_id: Option<String>,
    pub work_resolution: &'static str,
    pub predecessor_work_id: Option<String>,
}

/// What the hub tells the caller about its call (`_meta amoeba/ledger`).
#[derive(Debug, Clone)]
pub struct Ack {
    pub ack: &'static str,
    pub event_id: Option<String>,
    pub reason: Option<&'static str>,
    pub committed: Option<Committed>,
}

impl Ack {
    pub fn header_value(&self) -> &'static str {
        self.ack
    }

    /// Adds the ledger outcome to a tool result's `_meta`.
    pub fn add_to_result(&self, result: &mut Value) {
        let Some(meta) = result
            .as_object_mut()
            .map(|r| r.entry("_meta").or_insert_with(|| json!({})))
            .and_then(Value::as_object_mut)
        else {
            return;
        };
        let work_id = self.committed.as_ref().and_then(|c| c.work_id.clone());
        meta.insert(
            "amoeba/ledger".into(),
            json!({"ack": self.ack, "event_id": self.event_id, "work_id": work_id, "reason": self.reason}),
        );
        if let Some(c) = &self.committed {
            meta.insert("amoeba/work_id".into(), json!(c.work_id));
            meta.insert("amoeba/work_resolution".into(), json!(c.work_resolution));
            if let Some(p) = &c.predecessor_work_id {
                meta.insert("amoeba/predecessor_work_id".into(), json!(p));
            }
        }
    }
}

struct Submission {
    event_id: String,
    occurred_at_ms: i64,
    time_trust: &'static str,
    event: CallEvent,
    reply: oneshot::Sender<Result<Committed, String>>,
}

/// One HTTP request record on its way to `http_requests`.
struct RequestSubmission {
    record_seq: u64,
    occurred_at_ms: i64,
    time_trust: &'static str,
    record: crate::metering::request_log::Record,
    sub: Option<String>,
    via: Option<String>,
}

/// One lifecycle event on its way to `app_lifecycle_events`.
struct LifecycleSubmission {
    instance_seq: u64,
    occurred_at_ms: i64,
    time_trust: &'static str,
    event: LifecycleEvent,
}

enum Msg {
    Call(Box<Submission>),
    Request(Box<RequestSubmission>),
    Lifecycle(Box<LifecycleSubmission>),
    Shutdown,
}

/// HTTP request records that were not stored, by reason, outside the queue.
/// Written as `ledger.request_gap` rows: kept apart from `ledger.gap`, which
/// counts tool calls and decides a work's coverage.
#[derive(Default)]
struct RequestGaps(HashMap<&'static str, GapAcc>);

impl RequestGaps {
    fn add(&mut self, reason: &'static str, at_ms: i64) {
        let acc = self.0.entry(reason).or_insert(GapAcc {
            count: 0,
            first_ms: at_ms,
            last_ms: at_ms,
        });
        acc.count += 1;
        acc.first_ms = acc.first_ms.min(at_ms);
        acc.last_ms = acc.last_ms.max(at_ms);
    }

    fn merge(&mut self, other: RequestGaps) {
        for (reason, acc) in other.0 {
            let e = self.0.entry(reason).or_insert(GapAcc { count: 0, ..acc });
            e.count += acc.count;
            e.first_ms = e.first_ms.min(acc.first_ms);
            e.last_ms = e.last_ms.max(acc.last_ms);
        }
    }

    fn total(&self) -> u64 {
        self.0.values().map(|a| a.count).sum()
    }
}

#[derive(Clone, Copy)]
struct GapAcc {
    count: u64,
    first_ms: i64,
    last_ms: i64,
}

/// Calls that reached the hub but not the store, outside the queue.
#[derive(Default)]
struct GapBook {
    by_owner: HashMap<(String, String), (GapAcc, &'static str)>,
    unattributed: Option<GapAcc>,
}

impl GapBook {
    fn add(&mut self, org: Option<&str>, sub: &str, reason: &'static str, at_ms: i64) {
        let bump = |acc: &mut GapAcc| {
            acc.count += 1;
            acc.first_ms = acc.first_ms.min(at_ms);
            acc.last_ms = acc.last_ms.max(at_ms);
        };
        let fresh = GapAcc {
            count: 0,
            first_ms: at_ms,
            last_ms: at_ms,
        };
        match org {
            Some(org)
                if self.by_owner.len() < MAX_GAP_KEYS
                    || self
                        .by_owner
                        .contains_key(&(org.to_string(), sub.to_string())) =>
            {
                let entry = self
                    .by_owner
                    .entry((org.to_string(), sub.to_string()))
                    .or_insert((fresh, reason));
                bump(&mut entry.0);
            }
            _ => bump(self.unattributed.get_or_insert(fresh)),
        }
    }

    fn merge(&mut self, other: GapBook) {
        for (k, (acc, reason)) in other.by_owner {
            let e = self
                .by_owner
                .entry(k)
                .or_insert((GapAcc { count: 0, ..acc }, reason));
            e.0.count += acc.count;
            e.0.first_ms = e.0.first_ms.min(acc.first_ms);
            e.0.last_ms = e.0.last_ms.max(acc.last_ms);
        }
        if let Some(acc) = other.unattributed {
            let e = self.unattributed.get_or_insert(GapAcc { count: 0, ..acc });
            e.count += acc.count;
            e.first_ms = e.first_ms.min(acc.first_ms);
            e.last_ms = e.last_ms.max(acc.last_ms);
        }
    }

    fn is_empty(&self) -> bool {
        self.by_owner.is_empty() && self.unattributed.is_none()
    }

    fn owner_count(&self, org: &str, sub: &str) -> u64 {
        self.by_owner
            .get(&(org.to_string(), sub.to_string()))
            .map_or(0, |(a, _)| a.count)
    }
}

#[derive(Default)]
struct Counters {
    accepted: AtomicU64,
    rejected_queue_full: AtomicU64,
    rejected_writer_down: AtomicU64,
    durable_timeouts: AtomicU64,
    committed: AtomicU64,
    failed: AtomicU64,
    gap_rows: AtomicU64,
    batches: AtomicU64,
    requests_accepted: AtomicU64,
    requests_committed: AtomicU64,
    requests_duplicate: AtomicU64,
    requests_queue_full: AtomicU64,
    requests_writer_down: AtomicU64,
    requests_commit_failed: AtomicU64,
    request_gap_rows: AtomicU64,
    lifecycle_accepted: AtomicU64,
    lifecycle_committed: AtomicU64,
    lifecycle_duplicate: AtomicU64,
    lifecycle_queue_full: AtomicU64,
    lifecycle_writer_down: AtomicU64,
    lifecycle_commit_failed: AtomicU64,
    lifecycle_gap_rows: AtomicU64,
}

pub struct Ledger {
    tx: SyncSender<Msg>,
    ingress: Arc<AtomicU64>,
    queued: Arc<AtomicI64>,
    instance_id: String,
    settings: LedgerSettings,
    clock_offset_ms: i64,
    writer_delay_ms: u64,
    gaps: Arc<Mutex<GapBook>>,
    request_gaps: Arc<Mutex<RequestGaps>>,
    requests_queued: Arc<AtomicI64>,
    lifecycle_gaps: Arc<Mutex<RequestGaps>>,
    lifecycle_queued: Arc<AtomicI64>,
    lifecycle_seq: AtomicU64,
    counters: Arc<Counters>,
    readers: Mutex<Vec<Connection>>,
    writer: Mutex<Option<std::thread::JoinHandle<()>>>,
    durability: (String, i64),
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or_default()
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Ledger {
    /// Opens (or creates) the store and starts the writer thread.
    pub fn open(settings: LedgerSettings) -> Result<Arc<Self>, String> {
        if settings.queue_capacity == 0 || settings.idle_gap_ms <= 0 {
            return Err("ledger: queue_capacity and idle_gap_ms must be positive".into());
        }
        let (clock_offset_ms, writer_delay_ms) =
            test_controls(&settings, std::env::var(TEST_CLOCK_ENV).ok())?;
        secure_store(&settings.path)?;
        let instance_id = uuid::Uuid::new_v4().to_string();
        let conn = Connection::open(&settings.path).map_err(|e| format!("ledger: open: {e}"))?;
        let durability = prepare(&conn)?;
        if durability != ("wal".to_string(), 2) {
            return Err(format!(
                "ledger: expected WAL + synchronous=FULL, got {durability:?}"
            ));
        }
        let ledger_now = now_ms() + clock_offset_ms;
        start_instance(&conn, &instance_id, &settings, ledger_now, clock_offset_ms)
            .map_err(|e| format!("ledger: start: {e}"))?;
        let (tx, rx) = std::sync::mpsc::sync_channel(settings.queue_capacity);
        let queued = Arc::new(AtomicI64::new(0));
        let gaps = Arc::new(Mutex::new(GapBook::default()));
        let request_gaps = Arc::new(Mutex::new(RequestGaps::default()));
        let requests_queued = Arc::new(AtomicI64::new(0));
        let lifecycle_gaps = Arc::new(Mutex::new(RequestGaps::default()));
        let lifecycle_queued = Arc::new(AtomicI64::new(0));
        let counters = Arc::new(Counters::default());
        let ingress = Arc::new(AtomicU64::new(0));
        let writer = {
            let w = Writer {
                conn,
                rx,
                queued: queued.clone(),
                gaps: gaps.clone(),
                request_gaps: request_gaps.clone(),
                requests_queued: requests_queued.clone(),
                lifecycle_gaps: lifecycle_gaps.clone(),
                lifecycle_queued: lifecycle_queued.clone(),
                counters: counters.clone(),
                instance_id: instance_id.clone(),
                ingress: ingress.clone(),
                settings: settings.clone(),
                clock_offset_ms,
                writer_delay_ms,
            };
            std::thread::Builder::new()
                .name("ledger-writer".into())
                .spawn(move || w.run())
                .map_err(|e| format!("ledger: writer thread: {e}"))?
        };
        let readers = (0..4)
            .map(|_| open_reader(&settings.path))
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|e| format!("ledger: reader: {e}"))?;
        Ok(Arc::new(Ledger {
            tx,
            ingress,
            queued,
            instance_id,
            settings,
            clock_offset_ms,
            writer_delay_ms,
            gaps,
            request_gaps,
            requests_queued,
            lifecycle_gaps,
            lifecycle_queued,
            lifecycle_seq: AtomicU64::new(0),
            counters,
            readers: Mutex::new(readers),
            writer: Mutex::new(Some(writer)),
            durability,
        }))
    }

    /// Numbers a hub call before anything else happens to it, so a call that
    /// never reaches the store leaves a hole.
    pub fn ingress(&self) -> u64 {
        self.ingress.fetch_add(1, Ordering::SeqCst) + 1
    }

    fn ledger_now(&self) -> (i64, &'static str) {
        (
            now_ms() + self.clock_offset_ms,
            if self.clock_offset_ms == 0 {
                "witnessed"
            } else {
                "test_clock"
            },
        )
    }

    /// Queues the event and waits at most `durable_wait_ms` for its commit.
    pub async fn record(&self, event: CallEvent) -> Ack {
        let (occurred_at_ms, time_trust) = self.ledger_now();
        let event_id = uuid::Uuid::new_v4().to_string();
        let (reply, rx) = oneshot::channel();
        let org = event.org_id.clone();
        let sub = event.sub.clone();
        let msg = Msg::Call(Box::new(Submission {
            event_id: event_id.clone(),
            occurred_at_ms,
            time_trust,
            event,
            reply,
        }));
        self.queued.fetch_add(1, Ordering::SeqCst);
        match self.tx.try_send(msg) {
            Ok(()) => {}
            Err(e) => {
                self.queued.fetch_sub(1, Ordering::SeqCst);
                let reason = match e {
                    TrySendError::Full(_) => {
                        self.counters
                            .rejected_queue_full
                            .fetch_add(1, Ordering::Relaxed);
                        "queue_full"
                    }
                    TrySendError::Disconnected(_) => {
                        self.counters
                            .rejected_writer_down
                            .fetch_add(1, Ordering::Relaxed);
                        "writer_down"
                    }
                };
                lock(&self.gaps).add(org.as_deref(), &sub, reason, occurred_at_ms);
                return Ack {
                    ack: "not_recorded",
                    event_id: None,
                    reason: Some(reason),
                    committed: None,
                };
            }
        }
        self.counters.accepted.fetch_add(1, Ordering::Relaxed);
        match tokio::time::timeout(Duration::from_millis(self.settings.durable_wait_ms), rx).await {
            Ok(Ok(Ok(committed))) => Ack {
                ack: "durable",
                event_id: Some(event_id),
                reason: None,
                committed: Some(committed),
            },
            // The commit failed: rolled back, and counted as a gap by the writer.
            Ok(Ok(Err(_))) | Ok(Err(_)) => Ack {
                ack: "not_recorded",
                event_id: None,
                reason: Some("commit_failed"),
                committed: None,
            },
            Err(_) => {
                self.counters
                    .durable_timeouts
                    .fetch_add(1, Ordering::Relaxed);
                Ack {
                    ack: "pending",
                    event_id: Some(event_id),
                    reason: None,
                    committed: None,
                }
            }
        }
    }

    /// Queues one HTTP request record for `http_requests`, without waiting:
    /// the response is never held for the store. Returns what happened to it
    /// here: `queued` (pending; `durable` once the writer commits, see
    /// `/admin/ledger/status`), or `queue_full` / `writer_down` (dropped and
    /// counted as a `ledger.request_gap`). `sub` and `via` come from verified
    /// claims only; `None` when no token was verified.
    pub fn record_request(
        &self,
        record_seq: u64,
        record: &crate::metering::request_log::Record,
        sub: Option<String>,
        via: Option<String>,
    ) -> &'static str {
        let (occurred_at_ms, time_trust) = (
            i64::try_from(record.at_ms).unwrap_or(i64::MAX) + self.clock_offset_ms,
            self.ledger_now().1,
        );
        let cap = request_capacity(self.settings.queue_capacity);
        let drop = |reason: &'static str, counter: &AtomicU64| {
            counter.fetch_add(1, Ordering::Relaxed);
            lock(&self.request_gaps).add(reason, occurred_at_ms);
            reason
        };
        if self.requests_queued.fetch_add(1, Ordering::SeqCst) >= cap {
            self.requests_queued.fetch_sub(1, Ordering::SeqCst);
            return drop("queue_full", &self.counters.requests_queue_full);
        }
        let msg = Msg::Request(Box::new(RequestSubmission {
            record_seq,
            occurred_at_ms,
            time_trust,
            record: record.clone(),
            sub,
            via,
        }));
        match self.tx.try_send(msg) {
            Ok(()) => {
                self.counters
                    .requests_accepted
                    .fetch_add(1, Ordering::Relaxed);
                "queued"
            }
            Err(e) => {
                self.requests_queued.fetch_sub(1, Ordering::SeqCst);
                match e {
                    TrySendError::Full(_) => drop("queue_full", &self.counters.requests_queue_full),
                    TrySendError::Disconnected(_) => {
                        drop("writer_down", &self.counters.requests_writer_down)
                    }
                }
            }
        }
    }

    /// Queues one lifecycle event without waiting. Returns `queued`
    /// (pending until the writer commits it), or `queue_full` /
    /// `writer_down` (dropped, counted as a `ledger.lifecycle_gap`).
    pub fn record_lifecycle(&self, event: LifecycleEvent) -> &'static str {
        let (occurred_at_ms, time_trust) = self.ledger_now();
        let instance_seq = self.lifecycle_seq.fetch_add(1, Ordering::SeqCst) + 1;
        let drop = |reason: &'static str, counter: &AtomicU64| {
            counter.fetch_add(1, Ordering::Relaxed);
            lock(&self.lifecycle_gaps).add(reason, occurred_at_ms);
            tracing::warn!(reason, "lifecycle event not recorded");
            reason
        };
        let cap = lifecycle_capacity(self.settings.queue_capacity);
        if self.lifecycle_queued.fetch_add(1, Ordering::SeqCst) >= cap {
            self.lifecycle_queued.fetch_sub(1, Ordering::SeqCst);
            return drop("queue_full", &self.counters.lifecycle_queue_full);
        }
        let msg = Msg::Lifecycle(Box::new(LifecycleSubmission {
            instance_seq,
            occurred_at_ms,
            time_trust,
            event,
        }));
        match self.tx.try_send(msg) {
            Ok(()) => {
                self.counters
                    .lifecycle_accepted
                    .fetch_add(1, Ordering::Relaxed);
                "queued"
            }
            Err(e) => {
                self.lifecycle_queued.fetch_sub(1, Ordering::SeqCst);
                match e {
                    TrySendError::Full(_) => {
                        drop("queue_full", &self.counters.lifecycle_queue_full)
                    }
                    TrySendError::Disconnected(_) => {
                        drop("writer_down", &self.counters.lifecycle_writer_down)
                    }
                }
            }
        }
    }

    /// One keyset page of stored lifecycle events for an admin of the org
    /// in `claims`, optionally for one app. Not mounted on any route yet
    /// (who may see which timeline is not decided yet). Only events of apps the
    /// org is a tenant of are returned, plus, with `include_shared`, those of
    /// apps shared by every org. A wake's `request_id` is only shown to the
    /// org that sent the request. Non-admins and tokens without an org get
    /// nothing.
    pub fn read_lifecycle(
        &self,
        claims: &Claims,
        is_admin: bool,
        include_shared: bool,
        app: Option<&str>,
        after: i64,
        limit: usize,
    ) -> Result<Value, String> {
        let org = match (is_admin, claims.org_id.clone()) {
            (true, Some(org)) => org,
            _ => return Ok(json!({"items": [], "next_after": null})),
        };
        let mut items = self
            .with_reader(|conn| {
                let mut stmt = conn.prepare_cached(
                    "SELECT seq, instance_id, instance_seq, occurred_at_ms, time_trust, app, orgs, kind,
                            phase, operation_id, cause, reason, duration_ms, request_id, request_org,
                            version_from, version_to
                     FROM app_lifecycle_events
                     WHERE seq > ?1 AND (?2 IS NULL OR app = ?2)
                       AND (EXISTS (SELECT 1 FROM json_each(orgs) WHERE value = ?3)
                            OR (?4 AND orgs = '[]'))
                     ORDER BY seq LIMIT ?5",
                )?;
                stmt.query_map(
                    params![after, app, org, include_shared, (limit + 1) as i64],
                    |r| {
                        let seq: i64 = r.get(0)?;
                        let request_org: Option<String> = r.get(14)?;
                        let same_org = request_org.as_deref() == Some(org.as_str());
                        let request_id: Option<String> = r.get(13)?;
                        Ok((
                            seq,
                            json!({
                                "seq": seq, "instance_id": r.get::<_, String>(1)?,
                                "instance_seq": r.get::<_, i64>(2)?,
                                "occurred_at_ms": r.get::<_, i64>(3)?, "time_trust": r.get::<_, String>(4)?,
                                "app": r.get::<_, String>(5)?,
                                "orgs": serde_json::from_str::<Value>(&r.get::<_, String>(6)?).unwrap_or(Value::Null),
                                "kind": r.get::<_, String>(7)?, "phase": r.get::<_, String>(8)?,
                                "operation_id": r.get::<_, Option<String>>(9)?,
                                "cause": r.get::<_, Option<String>>(10)?, "reason": r.get::<_, Option<String>>(11)?,
                                "duration_ms": r.get::<_, Option<i64>>(12)?,
                                "request_id": if same_org { request_id } else { None },
                                "version_from": r.get::<_, Option<String>>(15)?,
                                "version_to": r.get::<_, Option<String>>(16)?,
                            }),
                        ))
                    },
                )?
                .collect::<rusqlite::Result<Vec<(i64, Value)>>>()
            })
            .map_err(|e| format!("ledger read: {e}"))?;
        let next_after = if items.len() > limit {
            items.truncate(limit);
            items.last().map(|(s, _)| *s)
        } else {
            None
        };
        Ok(json!({
            "items": items.into_iter().map(|(_, v)| v).collect::<Vec<_>>(),
            "next_after": next_after,
        }))
    }

    /// One keyset page of stored HTTP request records for the caller in
    /// `claims`. Not mounted on any route yet: who may read which records is
    /// not decided yet. The org is always the token's; a
    /// non-admin gets only rows of its own `(org, sub)`; an admin gets its
    /// org's rows. Rows without a verified identity (`org_id` NULL: refusals
    /// before a token was checked) are instance-wide and only returned to an
    /// admin that asks for them with `include_unattributed`.
    pub fn read_requests(
        &self,
        claims: &Claims,
        is_admin: bool,
        include_unattributed: bool,
        after: i64,
        limit: usize,
    ) -> Result<Value, String> {
        let Some(org) = claims.org_id.clone() else {
            return Ok(json!({"items": [], "next_after": null}));
        };
        let owner = (!is_admin).then(|| claims.sub.clone());
        let unattributed = is_admin && include_unattributed;
        let items = self
            .with_reader(|conn| {
                let mut stmt = conn.prepare_cached(
                    "SELECT seq, request_id, client_request_id, request_id_source, occurred_at_ms, time_trust,
                            method, route, caller, org_id, sub, via, services, operation, tools, status, outcome,
                            reason, wake_ms, upstream_ms, total_ms, calls, mcp_check, mcp_batch, mcp_replies,
                            mcp_jsonrpc_errors, mcp_tool_errors, instance_id, record_seq
                     FROM http_requests
                     WHERE seq > ?1
                       AND ((org_id = ?2 AND (?3 IS NULL OR sub = ?3)) OR (?4 AND org_id IS NULL))
                     ORDER BY seq LIMIT ?5",
                )?;
                stmt.query_map(
                    params![after, org, owner, unattributed, (limit + 1) as i64],
                    |r| {
                        let list = |i: usize| -> rusqlite::Result<Value> {
                            Ok(serde_json::from_str(&r.get::<_, String>(i)?).unwrap_or(Value::Null))
                        };
                        let seq: i64 = r.get(0)?;
                        Ok((
                            seq,
                            json!({
                                "seq": seq, "request_id": r.get::<_, String>(1)?,
                                "client_request_id": r.get::<_, Option<String>>(2)?,
                                "request_id_source": r.get::<_, String>(3)?,
                                "occurred_at_ms": r.get::<_, i64>(4)?, "time_trust": r.get::<_, String>(5)?,
                                "method": r.get::<_, String>(6)?, "route": r.get::<_, String>(7)?,
                                "caller": r.get::<_, Option<String>>(8)?, "org_id": r.get::<_, Option<String>>(9)?,
                                "sub": r.get::<_, Option<String>>(10)?, "via": r.get::<_, Option<String>>(11)?,
                                "services": list(12)?, "operation": r.get::<_, Option<String>>(13)?,
                                "tools": list(14)?, "status": r.get::<_, i64>(15)?,
                                "outcome": r.get::<_, String>(16)?, "reason": r.get::<_, Option<String>>(17)?,
                                "wake_ms": r.get::<_, Option<i64>>(18)?, "upstream_ms": r.get::<_, Option<i64>>(19)?,
                                "total_ms": r.get::<_, i64>(20)?, "calls": r.get::<_, i64>(21)?,
                                "mcp_check": r.get::<_, Option<String>>(22)?,
                                "mcp_batch": r.get::<_, Option<i64>>(23)?.map(|b| b != 0),
                                "mcp_replies": r.get::<_, Option<i64>>(24)?,
                                "mcp_jsonrpc_errors": r.get::<_, Option<i64>>(25)?,
                                "mcp_tool_errors": r.get::<_, Option<i64>>(26)?,
                                "instance_id": r.get::<_, String>(27)?, "record_seq": r.get::<_, i64>(28)?,
                            }),
                        ))
                    },
                )?
                .collect::<rusqlite::Result<Vec<(i64, Value)>>>()
            })
            .map_err(|e| format!("ledger read: {e}"))?;
        let mut items = items;
        let next_after = if items.len() > limit {
            items.truncate(limit);
            items.last().map(|(s, _)| *s)
        } else {
            None
        };
        Ok(json!({
            "items": items.into_iter().map(|(_, v)| v).collect::<Vec<_>>(),
            "next_after": next_after,
        }))
    }

    /// Drains the queue, writes the clean-shutdown marker and stops the writer.
    pub fn shutdown(&self) {
        let _ = self.tx.send(Msg::Shutdown);
        if let Some(handle) = lock(&self.writer).take() {
            let _ = handle.join();
        }
    }

    fn with_reader<T>(
        &self,
        f: impl FnOnce(&Connection) -> rusqlite::Result<T>,
    ) -> rusqlite::Result<T> {
        let conn = match lock(&self.readers).pop() {
            Some(c) => c,
            None => open_reader(&self.settings.path)?,
        };
        let out = f(&conn);
        lock(&self.readers).push(conn);
        out
    }

    /// Records of every kind waiting for the writer, for `/metrics`.
    pub fn queue_depth(&self) -> i64 {
        [&self.queued, &self.requests_queued, &self.lifecycle_queued]
            .iter()
            .map(|q| q.load(Ordering::SeqCst).max(0))
            .sum()
    }

    /// Records of every kind dropped (queue full, writer down) or whose
    /// commit failed since start, for `/metrics`: each one a gap.
    pub fn gaps_total(&self) -> u64 {
        let c = &self.counters;
        [
            &c.rejected_queue_full,
            &c.rejected_writer_down,
            &c.failed,
            &c.requests_queue_full,
            &c.requests_writer_down,
            &c.requests_commit_failed,
            &c.lifecycle_queue_full,
            &c.lifecycle_writer_down,
            &c.lifecycle_commit_failed,
        ]
        .iter()
        .map(|a| a.load(Ordering::Relaxed))
        .sum()
    }

    /// Instance-wide state: admin only (`/admin/ledger/status`).
    pub fn admin_status(&self) -> Value {
        let g = |a: &AtomicU64| a.load(Ordering::Relaxed);
        let c = &self.counters;
        let book = lock(&self.gaps);
        let in_memory: u64 = book.by_owner.values().map(|(a, _)| a.count).sum::<u64>()
            + book.unattributed.map_or(0, |a| a.count);
        json!({
            "instance_id": self.instance_id,
            "ingress_seq": self.ingress.load(Ordering::SeqCst),
            "queue": {"queued": self.queued.load(Ordering::SeqCst).max(0), "capacity": self.settings.queue_capacity},
            "counters": {
                "accepted": g(&c.accepted), "rejected_queue_full": g(&c.rejected_queue_full),
                "rejected_writer_down": g(&c.rejected_writer_down), "durable_timeouts": g(&c.durable_timeouts),
                "committed": g(&c.committed), "commit_failed": g(&c.failed), "gap_rows_written": g(&c.gap_rows),
                "batches": g(&c.batches), "unrecorded_not_yet_written": in_memory,
            },
            "http_requests": {
                "queued": self.requests_queued.load(Ordering::SeqCst).max(0),
                "capacity": request_capacity(self.settings.queue_capacity),
                "accepted": g(&c.requests_accepted), "committed": g(&c.requests_committed),
                "duplicates_ignored": g(&c.requests_duplicate),
                "dropped_queue_full": g(&c.requests_queue_full), "dropped_writer_down": g(&c.requests_writer_down),
                "commit_failed": g(&c.requests_commit_failed), "gap_rows_written": g(&c.request_gap_rows),
                "dropped_not_yet_written": lock(&self.request_gaps).total(),
            },
            "lifecycle": {
                "queued": self.lifecycle_queued.load(Ordering::SeqCst).max(0),
                "capacity": lifecycle_capacity(self.settings.queue_capacity),
                "accepted": g(&c.lifecycle_accepted), "committed": g(&c.lifecycle_committed),
                "duplicates_ignored": g(&c.lifecycle_duplicate),
                "dropped_queue_full": g(&c.lifecycle_queue_full), "dropped_writer_down": g(&c.lifecycle_writer_down),
                "commit_failed": g(&c.lifecycle_commit_failed), "gap_rows_written": g(&c.lifecycle_gap_rows),
                "dropped_not_yet_written": lock(&self.lifecycle_gaps).total(),
            },
            "durability": {"journal_mode": self.durability.0, "synchronous": self.durability.1},
            "scope": SCOPE,
            "test_clock_offset_ms": self.clock_offset_ms,
            "test_writer_delay_ms": self.writer_delay_ms,
        })
    }

    /// One keyset page of a work, for the caller in `claims`.
    /// `None`: unknown, other tenant, or another owner's work (one answer).
    pub fn read_work(
        &self,
        claims: &Claims,
        is_admin: bool,
        work_id: &str,
        after: i64,
        limit: usize,
    ) -> Result<Option<Value>, String> {
        let Some(org) = claims.org_id.clone() else {
            return Ok(None);
        };
        let idle_gap = self.settings.idle_gap_ms;
        let page = self
            .with_reader(|conn| {
                let work: Option<(String, i64, i64)> = conn
                    .prepare_cached(
                        "SELECT owner_sub, opened_at_ms, last_activity_at_ms FROM work_orders WHERE work_id = ?1 AND org_id = ?2",
                    )?
                    .query_row(params![work_id, org], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                    .optional()?;
                let Some((owner, opened, last)) = work else {
                    return Ok(None);
                };
                if !(owner == claims.sub || is_admin) {
                    return Ok(None);
                }
                // org is bound from the verified token; non-admins get the owner filter in SQL too.
                let owner_filter = if is_admin { None } else { Some(claims.sub.as_str()) };
                let mut stmt = conn.prepare_cached(
                    "SELECT seq, event_id, request_id, client_request_id, request_id_source, request_event_index,
                            instance_id, ingress_seq, occurred_at_ms, time_trust, sub, via, token_kind, credential_ref,
                            work_resolution, service, tool, outcome, reason, content_trust, environment, data_class
                     FROM ledger_events
                     WHERE org_id = ?1 AND work_id = ?2 AND kind = 'tool_call' AND seq > ?3 AND (?4 IS NULL OR sub = ?4)
                     ORDER BY seq LIMIT ?5",
                )?;
                let mut items: Vec<(i64, Value)> = stmt
                    .query_map(params![org, work_id, after, owner_filter, (limit + 1) as i64], |r| {
                        let seq: i64 = r.get(0)?;
                        let at: i64 = r.get(8)?;
                        Ok((
                            seq,
                            json!({
                                "seq": seq, "event_id": r.get::<_, String>(1)?, "request_id": r.get::<_, Option<String>>(2)?,
                                "client_request_id": r.get::<_, Option<String>>(3)?, "request_id_source": r.get::<_, Option<String>>(4)?,
                                "request_event_index": r.get::<_, Option<i64>>(5)?, "instance_id": r.get::<_, String>(6)?,
                                "ingress_seq": r.get::<_, Option<i64>>(7)?, "occurred_at_ms": at, "occurred_at": iso_utc(at),
                                "time_trust": r.get::<_, String>(9)?, "sub": r.get::<_, Option<String>>(10)?,
                                "via": r.get::<_, Option<String>>(11)?, "token_kind": r.get::<_, Option<String>>(12)?,
                                "credential_ref": r.get::<_, Option<String>>(13)?, "work_resolution": r.get::<_, Option<String>>(14)?,
                                "service": r.get::<_, Option<String>>(15)?, "tool": r.get::<_, Option<String>>(16)?,
                                "outcome": r.get::<_, Option<String>>(17)?, "reason": r.get::<_, Option<String>>(18)?,
                                "content_trust": r.get::<_, String>(19)?, "environment": r.get::<_, String>(20)?,
                                "data_class": r.get::<_, String>(21)?,
                            }),
                        ))
                    })?
                    .collect::<rusqlite::Result<_>>()?;
                let next_after = if items.len() > limit {
                    items.truncate(limit);
                    items.last().map(|(s, _)| *s)
                } else {
                    None
                };
                // Evidence for this work only: gaps of its owner, and unclean
                // intervals or unattributed gaps, that touch its time window.
                let (from, to) = (opened, last + idle_gap);
                let own: i64 = conn
                    .prepare_cached(
                        "SELECT coalesce(sum(gap_count), 0) FROM ledger_events
                         WHERE kind = 'ledger.gap' AND org_id = ?1 AND sub = ?2 AND gap_to_ms >= ?3 AND gap_from_ms <= ?4",
                    )?
                    .query_row(params![org, owner, from, to], |r| r.get(0))?;
                let other: i64 = conn
                    .prepare_cached(
                        "SELECT count(*) FROM ledger_events
                         WHERE ((kind = 'ledger.gap' AND org_id IS NULL) OR kind = 'ledger.recovered')
                           AND gap_to_ms >= ?1 AND gap_from_ms <= ?2",
                    )?
                    .query_row(params![from, to], |r| r.get(0))?;
                Ok(Some((items, next_after, owner, own, other)))
            })
            .map_err(|e| format!("ledger read: {e}"))?;
        let Some((items, next_after, owner, own, other)) = page else {
            return Ok(None);
        };
        let pending_own = lock(&self.gaps).owner_count(&org, &owner) as i64;
        let pending_unattributed = lock(&self.gaps).unattributed.is_some();
        let own_unrecorded = own + pending_own;
        let complete = own_unrecorded == 0 && other == 0 && !pending_unattributed;
        // A crash or an unattributed gap loses calls nobody counted: then
        // `own_unrecorded_calls` is only a lower bound.
        let exact = other == 0 && !pending_unattributed;
        Ok(Some(json!({
            "work_id": work_id,
            "items": items.into_iter().map(|(_, v)| v).collect::<Vec<_>>(),
            "next_after": next_after,
            "evidence": {
                "coverage": if complete { "complete" } else { "possibly_incomplete" },
                "scope": SCOPE,
                "own_unrecorded_calls": own_unrecorded,
                "own_unrecorded_calls_exact": exact,
                "classes": {"witnessed": "this_ledger", "client_logged": "not_ingested", "verified": "not_available"},
                "environment": self.settings.environment,
                "data_class": self.settings.data_class,
            },
        })))
    }
}

fn db_err(e: rusqlite::Error) -> String {
    format!("ledger: prepare: {e}")
}

fn user_version(conn: &Connection) -> Result<i64, String> {
    conn.query_row("PRAGMA user_version", [], |r| r.get(0))
        .map_err(db_err)
}

fn prepare(conn: &Connection) -> Result<(String, i64), String> {
    conn.busy_timeout(Duration::from_secs(5)).map_err(db_err)?;
    // The schema is settled before the journal mode is switched (that writes
    // the file header): a store that is refused is left exactly as it was.
    refuse_newer(user_version(conn)?)?;
    conn.pragma_update(None, "synchronous", "FULL")
        .map_err(db_err)?;
    ensure_schema(conn)?;
    let mode: String = conn
        .query_row("PRAGMA journal_mode = WAL", [], |r| r.get(0))
        .map_err(db_err)?;
    let sync: i64 = conn
        .query_row("PRAGMA synchronous", [], |r| r.get(0))
        .map_err(db_err)?;
    Ok((mode, sync))
}

fn refuse_newer(version: i64) -> Result<(), String> {
    if version > SCHEMA_VERSION {
        return Err(format!(
            "ledger: the store has schema version {version}, newer than this build supports \
             ({SCHEMA_VERSION}); it was not changed"
        ));
    }
    Ok(())
}

/// Creates schema [`SCHEMA_VERSION`] in an empty store, adopts an unversioned
/// store only if it is exactly schema 1 (pre-release stores), migrates a
/// schema 1 store forward, checks a current one, and refuses anything else
/// without changing it. All of it in one IMMEDIATE transaction, so two starts
/// cannot race and a failed step leaves the store as it was.
fn ensure_schema(conn: &Connection) -> Result<(), String> {
    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)
        .map_err(db_err)?;
    let version = user_version(&tx)?;
    refuse_newer(version)?;
    let from = match version {
        0 => {
            let objects: i64 = tx
                .query_row(
                    "SELECT count(*) FROM sqlite_master WHERE name NOT LIKE 'sqlite_%'",
                    [],
                    |r| r.get(0),
                )
                .map_err(db_err)?;
            if objects == 0 {
                tx.execute_batch(&schema_sql(SCHEMA_VERSION).expect("current schema"))
                    .map_err(db_err)?;
                SCHEMA_VERSION
            } else {
                check_shape(&tx, 1).map_err(|d| {
                    format!(
                        "ledger: the existing unversioned store does not match schema \
                         1 ({d}); it was not changed"
                    )
                })?;
                tracing::info!("ledger: unversioned store matches schema 1; adopting it");
                1
            }
        }
        1..=SCHEMA_VERSION => {
            check_shape(&tx, version).map_err(|d| {
                format!(
                    "ledger: the store says schema {version} but its objects differ ({d}); \
                     it was not changed"
                )
            })?;
            version
        }
        other => {
            return Err(format!(
                "ledger: the store has an invalid schema version {other}; it was not changed"
            ));
        }
    };
    // Forward steps, one per version, never dropping or recreating data.
    if from < 2 {
        tx.execute_batch(SCHEMA_V2_ADD).map_err(db_err)?;
        tracing::info!("ledger: schema 1 migrated to 2 (http_requests added)");
    }
    if from < 3 {
        tx.execute_batch(SCHEMA_V3_ADD).map_err(db_err)?;
        tracing::info!("ledger: schema 2 migrated to 3 (app_lifecycle_events added)");
    }
    if from < 4 {
        tx.execute_batch(SCHEMA_V4_ADD).map_err(db_err)?;
        tracing::info!("ledger: schema 3 migrated to 4 (Activity read indexes added)");
    }
    if from != SCHEMA_VERSION || version != SCHEMA_VERSION {
        check_shape(&tx, SCHEMA_VERSION).map_err(|d| {
            format!("ledger: migration to schema {SCHEMA_VERSION} did not give its shape ({d}); it was not changed")
        })?;
        tx.pragma_update(None, "user_version", SCHEMA_VERSION)
            .map_err(db_err)?;
    }
    tx.commit().map_err(db_err)
}

/// Every table, index and trigger with its stored SQL, plus column details.
fn schema_shape(conn: &Connection) -> rusqlite::Result<Vec<String>> {
    let mut out = Vec::new();
    let mut objects = conn.prepare(
        "SELECT type, name, tbl_name, coalesce(sql, '') FROM sqlite_master
         WHERE name NOT LIKE 'sqlite_%' ORDER BY type, name",
    )?;
    let rows = objects
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (kind, name, table, sql) in rows {
        out.push(format!("{kind} {name} on {table}: {sql}"));
        if kind == "table" {
            let mut cols = conn.prepare(&format!(
                "PRAGMA table_info(\"{}\")",
                name.replace('"', "\"\"")
            ))?;
            let c = cols
                .query_map([], |r| {
                    Ok(format!(
                        "  {} {} notnull={} pk={}",
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, i64>(3)?,
                        r.get::<_, i64>(5)?
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            out.extend(c);
        }
    }
    Ok(out)
}

/// `Ok` when `conn` holds exactly the objects schema `version` creates
/// ([`schema_sql`]); otherwise the first difference, for the error message.
fn check_shape(conn: &Connection, version: i64) -> Result<(), String> {
    let sql = schema_sql(version).ok_or_else(|| format!("unknown schema {version}"))?;
    let fresh = Connection::open_in_memory().map_err(|e| e.to_string())?;
    fresh.execute_batch(&sql).map_err(|e| e.to_string())?;
    let want = schema_shape(&fresh).map_err(|e| e.to_string())?;
    let have = schema_shape(conn).map_err(|e| e.to_string())?;
    if want == have {
        return Ok(());
    }
    let first = want
        .iter()
        .zip(have.iter())
        .find(|(w, h)| w != h)
        .map(|(w, h)| format!("expected `{}`, found `{}`", first_line(w), first_line(h)))
        .unwrap_or_else(|| {
            format!(
                "{} schema entries expected, {} found",
                want.len(),
                have.len()
            )
        });
    Err(first)
}

fn first_line(s: &str) -> &str {
    s.lines().next().unwrap_or(s)
}

/// Test-only controls: the clock offset (from [`TEST_CLOCK_ENV`]) and the
/// writer delay. Only `ledger-test-hooks` builds accept them.
#[cfg(feature = "ledger-test-hooks")]
fn test_controls(s: &LedgerSettings, clock_env: Option<String>) -> Result<(i64, u64), String> {
    if s.test_writer_delay_ms > 0 && !s.allow_test_hooks {
        return Err("ledger: test_writer_delay_ms needs allow_test_hooks = true".into());
    }
    let offset = match clock_env {
        Some(v) if s.allow_test_clock => v
            .parse::<i64>()
            .map_err(|_| format!("ledger: {TEST_CLOCK_ENV} is not an integer"))?,
        Some(_) => {
            return Err(format!(
                "ledger: {TEST_CLOCK_ENV} is set but allow_test_clock is false"
            ));
        }
        None => 0,
    };
    Ok((offset, s.test_writer_delay_ms))
}

/// Release builds: any test-only control is a configuration error, so a
/// production gateway never runs with a shifted clock or a slowed writer.
#[cfg(not(feature = "ledger-test-hooks"))]
fn test_controls(s: &LedgerSettings, clock_env: Option<String>) -> Result<(i64, u64), String> {
    let mut used = Vec::new();
    if s.allow_test_clock {
        used.push("allow_test_clock");
    }
    if s.allow_test_hooks {
        used.push("allow_test_hooks");
    }
    if s.test_writer_delay_ms > 0 {
        used.push("test_writer_delay_ms");
    }
    if clock_env.is_some() {
        used.push(TEST_CLOCK_ENV);
    }
    if used.is_empty() {
        Ok((0, 0))
    } else {
        Err(format!(
            "ledger: test-only controls are not available in this build ({}); \
             they need the `ledger-test-hooks` feature, which release builds do not enable",
            used.join(", ")
        ))
    }
}

/// Checks the store's directory and files before SQLite opens them.
///
/// - The directory must be a real directory (not a symlink) that neither the
///   group nor others can write, so nobody else can add, swap or link files.
/// - The database is created with mode 0600 (`O_EXCL`, which never follows a
///   symlink), or, if it exists, must be a regular file with one link; it is
///   then set to 0600 through its open descriptor (only the owner can).
/// - Existing `-wal`, `-shm` and `-journal` files get the same checks; new
///   ones are created by SQLite with the database file's mode.
///
/// What remains: between these checks and SQLite's own open, only the
/// directory's owner (or root) can change the entries.
#[cfg(unix)]
fn secure_store(path: &str) -> Result<(), String> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let db = std::path::Path::new(path);
    let dir = match db.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => std::path::Path::new("."),
    };
    let dm = std::fs::symlink_metadata(dir)
        .map_err(|e| format!("ledger: store directory {}: {e}", dir.display()))?;
    if dm.file_type().is_symlink() || !dm.is_dir() {
        return Err(format!(
            "ledger: store directory {} must be a directory, not a symlink",
            dir.display()
        ));
    }
    if dm.mode() & 0o022 != 0 {
        return Err(format!(
            "ledger: store directory {} is writable by group or others (mode {:o}); use 0700",
            dir.display(),
            dm.mode() & 0o7777
        ));
    }
    if dm.mode() & 0o077 != 0 {
        tracing::warn!(
            "ledger: store directory {} is readable by group or others (mode {:o}); 0700 is recommended",
            dir.display(),
            dm.mode() & 0o7777
        );
    }
    match std::fs::symlink_metadata(db) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(STORE_FILE_MODE)
                .open(db)
                .map_err(|e| format!("ledger: create {}: {e}", db.display()))?;
        }
        Err(e) => return Err(format!("ledger: {}: {e}", db.display())),
        Ok(m) => tighten(db, &m)?,
    }
    for suffix in ["-wal", "-shm", "-journal"] {
        let side = std::path::PathBuf::from(format!("{path}{suffix}"));
        match std::fs::symlink_metadata(&side) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("ledger: {}: {e}", side.display())),
            Ok(m) => tighten(&side, &m)?,
        }
    }
    Ok(())
}

/// An existing store file: a regular file with one link, the same file once
/// opened, then mode 0600 through the descriptor.
#[cfg(unix)]
fn tighten(path: &std::path::Path, seen: &std::fs::Metadata) -> Result<(), String> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    if seen.file_type().is_symlink() || !seen.is_file() {
        return Err(format!(
            "ledger: {} must be a regular file, not a symlink",
            path.display()
        ));
    }
    if seen.nlink() != 1 {
        return Err(format!(
            "ledger: {} has {} hard links; the store must have exactly one",
            path.display(),
            seen.nlink()
        ));
    }
    let f = std::fs::File::open(path).map_err(|e| format!("ledger: {}: {e}", path.display()))?;
    let now = f
        .metadata()
        .map_err(|e| format!("ledger: {}: {e}", path.display()))?;
    if (now.dev(), now.ino()) != (seen.dev(), seen.ino()) {
        return Err(format!(
            "ledger: {} changed while it was being checked",
            path.display()
        ));
    }
    if now.mode() & 0o7777 != STORE_FILE_MODE {
        f.set_permissions(std::fs::Permissions::from_mode(STORE_FILE_MODE))
            .map_err(|e| {
                format!(
                    "ledger: cannot set {} to mode {STORE_FILE_MODE:o} (is it owned by another user?): {e}",
                    path.display()
                )
            })?;
    }
    Ok(())
}

/// No POSIX modes here: the deployment must protect the store's directory.
#[cfg(not(unix))]
fn secure_store(_path: &str) -> Result<(), String> {
    Ok(())
}

fn open_reader(path: &str) -> rusqlite::Result<Connection> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(Duration::from_secs(5))?;
    conn.pragma_update(None, "query_only", "ON")?;
    Ok(conn)
}

#[allow(clippy::too_many_arguments)]
fn insert_marker(
    tx: &Connection,
    kind: &str,
    instance_id: &str,
    s: &LedgerSettings,
    at_ms: i64,
    time_trust: &str,
    org: Option<&str>,
    sub: Option<&str>,
    reason: Option<&str>,
    gap: Option<GapAcc>,
    ingress_high: Option<i64>,
) -> rusqlite::Result<()> {
    tx.prepare_cached(
        "INSERT INTO ledger_events (event_id, kind, instance_id, occurred_at_ms, time_trust, org_id, sub, reason,
            gap_count, gap_from_ms, gap_to_ms, ingress_high, content_trust, environment, data_class)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, 'witnessed', ?13, ?14)",
    )?
    .execute(params![
        uuid::Uuid::new_v4().to_string(),
        kind,
        instance_id,
        at_ms,
        time_trust,
        org,
        sub,
        reason,
        gap.map(|g| g.count as i64),
        gap.map(|g| g.first_ms),
        gap.map(|g| g.last_ms),
        ingress_high,
        s.environment,
        s.data_class,
    ])?;
    Ok(())
}

/// Start of a gateway process: an unclean previous stop becomes a
/// `ledger.recovered` row spanning from the last stored event to now, the
/// window in which queued or pending events may have been lost.
/// Whether the app answered the hub's tools/call, for the current call only.
/// The hub marks it where the app's reply arrives. A mark made on another
/// task is lost, which errs on the safe side: the call reads as not answered
/// (`gateway_refused`), never as witnessed without proof.
pub mod upstream {
    use std::cell::Cell;
    use std::future::Future;

    tokio::task_local! {
        static ANSWERED: Cell<Option<&'static str>>;
    }

    /// Runs `work`, returning its output and the mark it left, if any.
    pub async fn observe<F: Future>(work: F) -> (F::Output, Option<&'static str>) {
        ANSWERED
            .scope(Cell::new(None), async {
                let out = work.await;
                (out, ANSWERED.with(Cell::get))
            })
            .await
    }

    /// `result` (the app returned a result) or `rpc_error` (a JSON-RPC error).
    pub fn mark(kind: &'static str) {
        let _ = ANSWERED.try_with(|c| c.set(Some(kind)));
    }
}

/// Time between taking an event's timestamp and the writer storing it, so a
/// call in flight at a crash may carry a time slightly before the last stored
/// one. The recovered interval starts this much earlier to cover it.
const RECOVERY_SLACK_MS: i64 = 5_000;

fn start_instance(
    conn: &Connection,
    instance_id: &str,
    s: &LedgerSettings,
    now: i64,
    offset: i64,
) -> rusqlite::Result<()> {
    let trust = if offset == 0 {
        "witnessed"
    } else {
        "test_clock"
    };
    let clean: Option<String> = conn
        .query_row(
            "SELECT value FROM ledger_meta WHERE key = 'clean_shutdown'",
            [],
            |r| r.get(0),
        )
        .optional()?;
    if clean.as_deref() == Some("0") {
        let last: Option<i64> =
            conn.query_row("SELECT max(occurred_at_ms) FROM ledger_events", [], |r| {
                r.get(0)
            })?;
        let from = last.map_or(now, |l| l - RECOVERY_SLACK_MS).min(now);
        insert_marker(
            conn,
            "ledger.recovered",
            instance_id,
            s,
            now,
            trust,
            None,
            None,
            Some("previous_shutdown_unclean"),
            Some(GapAcc {
                count: 0,
                first_ms: from,
                last_ms: now,
            }),
            None,
        )?;
    }
    insert_marker(
        conn,
        "ledger.started",
        instance_id,
        s,
        now,
        trust,
        None,
        None,
        None,
        None,
        None,
    )?;
    conn.execute(
        "INSERT INTO ledger_meta (key, value) VALUES ('clean_shutdown', '0')
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        [],
    )?;
    Ok(())
}

/// Puts one queued message where the writer handles it.
fn sort(m: Msg, batch: &mut Vec<Submission>, side: &mut Side, stopping: &mut bool) {
    match m {
        Msg::Call(s) => batch.push(*s),
        Msg::Request(r) => side.requests.push(*r),
        Msg::Lifecycle(l) => side.lifecycle.push(*l),
        Msg::Shutdown => *stopping = true,
    }
}

/// Request records and lifecycle events of one batch: written in the same
/// transaction as the tool calls, kept apart from them.
#[derive(Default)]
struct Side {
    requests: Vec<RequestSubmission>,
    lifecycle: Vec<LifecycleSubmission>,
}

impl Side {
    fn len(&self) -> usize {
        self.requests.len() + self.lifecycle.len()
    }
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

struct Writer {
    conn: Connection,
    rx: Receiver<Msg>,
    queued: Arc<AtomicI64>,
    gaps: Arc<Mutex<GapBook>>,
    request_gaps: Arc<Mutex<RequestGaps>>,
    requests_queued: Arc<AtomicI64>,
    lifecycle_gaps: Arc<Mutex<RequestGaps>>,
    lifecycle_queued: Arc<AtomicI64>,
    counters: Arc<Counters>,
    instance_id: String,
    ingress: Arc<AtomicU64>,
    settings: LedgerSettings,
    clock_offset_ms: i64,
    /// Always 0 outside `ledger-test-hooks` builds ([`test_controls`]).
    writer_delay_ms: u64,
}

impl Writer {
    fn run(mut self) {
        let mut stopping = false;
        while !stopping {
            let mut batch = Vec::new();
            let mut side = Side::default();
            match self.rx.recv_timeout(Duration::from_secs(1)) {
                Ok(m) => sort(m, &mut batch, &mut side, &mut stopping),
                Err(RecvTimeoutError::Timeout) => {}
                // Every sender is gone without a Shutdown: not a clean stop,
                // so the marker stays "0" and the next start records it.
                Err(RecvTimeoutError::Disconnected) => {
                    self.commit(batch, side);
                    return;
                }
            }
            while batch.len() + side.len() < MAX_BATCH {
                match self.rx.try_recv() {
                    Ok(m) => sort(m, &mut batch, &mut side, &mut stopping),
                    Err(_) => break,
                }
            }
            if batch.is_empty() && side.is_empty() && self.no_gaps() {
                continue;
            }
            if self.writer_delay_ms > 0 && !(batch.is_empty() && side.is_empty()) {
                std::thread::sleep(Duration::from_millis(self.writer_delay_ms));
            }
            self.commit(batch, side);
        }
        // Anything queued after Shutdown is still written before the marker.
        let mut rest = Vec::new();
        let mut rest_side = Side::default();
        let mut ignored = false;
        for m in self.rx.try_iter() {
            sort(m, &mut rest, &mut rest_side, &mut ignored);
        }
        self.commit(rest, rest_side);
        // The last ingress number issued: refused calls after the last stored
        // one are holes below this mark (a crash leaves no mark; the
        // ledger.recovered row covers that interval instead).
        let trust = if self.clock_offset_ms == 0 {
            "witnessed"
        } else {
            "test_clock"
        };
        let high = self.ingress.load(Ordering::SeqCst) as i64;
        if let Err(e) = insert_marker(
            &self.conn,
            "ledger.stopped",
            &self.instance_id,
            &self.settings,
            now_ms() + self.clock_offset_ms,
            trust,
            None,
            None,
            Some("clean_shutdown"),
            None,
            Some(high),
        ) {
            tracing::error!(error = %e, "ledger stop marker not written");
        }
        let clean = if self.no_gaps() { "1" } else { "0" };
        let _ = self.conn.execute(
            "UPDATE ledger_meta SET value = ?1 WHERE key = 'clean_shutdown'",
            params![clean],
        );
        let _ = self.conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)");
    }

    /// No tool-call, request or lifecycle gap waits to be written.
    fn no_gaps(&self) -> bool {
        lock(&self.gaps).is_empty()
            && lock(&self.request_gaps).0.is_empty()
            && lock(&self.lifecycle_gaps).0.is_empty()
    }

    fn commit(&mut self, batch: Vec<Submission>, side: Side) {
        let gaps = std::mem::take(&mut *lock(&self.gaps));
        let request_gaps = std::mem::take(&mut *lock(&self.request_gaps));
        let lifecycle_gaps = std::mem::take(&mut *lock(&self.lifecycle_gaps));
        if batch.is_empty()
            && gaps.is_empty()
            && side.is_empty()
            && request_gaps.0.is_empty()
            && lifecycle_gaps.0.is_empty()
        {
            return;
        }
        let result = commit_batch(
            &mut self.conn,
            &batch,
            &gaps,
            &side,
            (&request_gaps, &lifecycle_gaps),
            &self.instance_id,
            &self.settings,
            self.clock_offset_ms,
        );
        self.counters.batches.fetch_add(1, Ordering::Relaxed);
        self.queued.fetch_sub(batch.len() as i64, Ordering::SeqCst);
        self.requests_queued
            .fetch_sub(side.requests.len() as i64, Ordering::SeqCst);
        self.lifecycle_queued
            .fetch_sub(side.lifecycle.len() as i64, Ordering::SeqCst);
        let requests = &side.requests;
        match result {
            Ok((done, inserted, lifecycle_inserted)) => {
                self.counters
                    .lifecycle_gap_rows
                    .fetch_add(lifecycle_gaps.0.len() as u64, Ordering::Relaxed);
                self.counters
                    .lifecycle_committed
                    .fetch_add(lifecycle_inserted, Ordering::Relaxed);
                self.counters.lifecycle_duplicate.fetch_add(
                    side.lifecycle.len() as u64 - lifecycle_inserted,
                    Ordering::Relaxed,
                );
                let rows = gaps.by_owner.len() as u64 + u64::from(gaps.unattributed.is_some());
                self.counters.gap_rows.fetch_add(rows, Ordering::Relaxed);
                self.counters
                    .request_gap_rows
                    .fetch_add(request_gaps.0.len() as u64, Ordering::Relaxed);
                self.counters
                    .requests_committed
                    .fetch_add(inserted, Ordering::Relaxed);
                self.counters
                    .requests_duplicate
                    .fetch_add(requests.len() as u64 - inserted, Ordering::Relaxed);
                for (s, c) in batch.into_iter().zip(done) {
                    self.counters.committed.fetch_add(1, Ordering::Relaxed);
                    let _ = s.reply.send(Ok(c));
                }
            }
            Err(e) => {
                // Rolled back as a whole: nothing of it is stored. Every call in it
                // becomes a gap of its owner, and every request record a request
                // gap, written with the next commit.
                {
                    let mut life_book = lock(&self.lifecycle_gaps);
                    life_book.merge(lifecycle_gaps);
                    for l in &side.lifecycle {
                        self.counters
                            .lifecycle_commit_failed
                            .fetch_add(1, Ordering::Relaxed);
                        life_book.add("commit_failed", l.occurred_at_ms);
                    }
                }
                {
                    let mut req_book = lock(&self.request_gaps);
                    req_book.merge(request_gaps);
                    for r in requests {
                        self.counters
                            .requests_commit_failed
                            .fetch_add(1, Ordering::Relaxed);
                        req_book.add("commit_failed", r.occurred_at_ms);
                    }
                }
                let mut book = lock(&self.gaps);
                book.merge(gaps);
                for s in batch {
                    self.counters.failed.fetch_add(1, Ordering::Relaxed);
                    book.add(
                        s.event.org_id.as_deref(),
                        &s.event.sub,
                        "commit_failed",
                        s.occurred_at_ms,
                    );
                    let _ = s.reply.send(Err(format!("commit failed: {e}")));
                }
                tracing::error!(error = %e, "ledger commit failed; counted as an evidence gap");
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn commit_batch(
    conn: &mut Connection,
    batch: &[Submission],
    gaps: &GapBook,
    side: &Side,
    (request_gaps, lifecycle_gaps): (&RequestGaps, &RequestGaps),
    instance_id: &str,
    s: &LedgerSettings,
    offset: i64,
) -> rusqlite::Result<(Vec<Committed>, u64, u64)> {
    let tx = conn.transaction()?;
    let trust = if offset == 0 {
        "witnessed"
    } else {
        "test_clock"
    };
    let now = now_ms() + offset;
    for ((org, sub), (acc, reason)) in &gaps.by_owner {
        insert_marker(
            &tx,
            "ledger.gap",
            instance_id,
            s,
            now,
            trust,
            Some(org),
            Some(sub),
            Some(reason),
            Some(*acc),
            None,
        )?;
    }
    if let Some(acc) = gaps.unattributed {
        insert_marker(
            &tx,
            "ledger.gap",
            instance_id,
            s,
            now,
            trust,
            None,
            None,
            Some("unattributed"),
            Some(acc),
            None,
        )?;
    }
    let mut out = Vec::with_capacity(batch.len());
    for sub in batch {
        let e = &sub.event;
        let (work_id, resolution, predecessor) = resolve_work(&tx, sub, s.idle_gap_ms)?;
        tx.prepare_cached(
            "INSERT INTO ledger_events (event_id, kind, instance_id, ingress_seq, request_id, client_request_id,
                request_id_source, request_event_index, org_id, sub, via, token_kind, credential_ref, work_id,
                work_resolution, occurred_at_ms, time_trust, service, tool, outcome, reason, content_trust,
                environment, data_class)
             VALUES (?1, 'tool_call', ?2, ?3, ?4, ?5, ?6, 0, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19,
                'witnessed', ?20, ?21)",
        )?
        .execute(params![
            sub.event_id,
            instance_id,
            e.ingress_seq as i64,
            e.request_id,
            e.client_request_id,
            e.request_id_source,
            e.org_id,
            e.sub,
            e.via,
            e.token_kind,
            e.credential_ref,
            work_id,
            resolution,
            sub.occurred_at_ms,
            sub.time_trust,
            e.service,
            e.tool,
            e.outcome,
            e.reason,
            s.environment,
            s.data_class,
        ])?;
        out.push(Committed {
            event_id: sub.event_id.clone(),
            work_id,
            work_resolution: resolution,
            predecessor_work_id: predecessor,
        });
    }
    for (kind, book) in [
        ("ledger.request_gap", request_gaps),
        ("ledger.lifecycle_gap", lifecycle_gaps),
    ] {
        for (reason, acc) in &book.0 {
            insert_marker(
                &tx,
                kind,
                instance_id,
                s,
                now,
                trust,
                None,
                None,
                Some(reason),
                Some(*acc),
                None,
            )?;
        }
    }
    let mut inserted = 0u64;
    for r in &side.requests {
        inserted += insert_request(&tx, r, instance_id, s)? as u64;
    }
    let mut lifecycle_inserted = 0u64;
    for l in &side.lifecycle {
        lifecycle_inserted += insert_lifecycle(&tx, l, instance_id, s)? as u64;
    }
    tx.commit()?;
    Ok((out, inserted, lifecycle_inserted))
}

/// One `app_lifecycle_events` row; 0 when this `(instance_id,
/// instance_seq)` is already stored, else 1.
fn insert_lifecycle(
    tx: &Connection,
    l: &LifecycleSubmission,
    instance_id: &str,
    s: &LedgerSettings,
) -> rusqlite::Result<usize> {
    let e = &l.event;
    tx.prepare_cached(
        "INSERT INTO app_lifecycle_events (instance_id, instance_seq, occurred_at_ms, time_trust, app, orgs,
            kind, phase, operation_id, cause, reason, duration_ms, request_id, request_org, version_from,
            version_to, environment, data_class)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18)
         ON CONFLICT (instance_id, instance_seq) DO NOTHING",
    )?
    .execute(params![
        instance_id,
        as_i64(l.instance_seq),
        l.occurred_at_ms,
        l.time_trust,
        e.app,
        serde_json::to_string(&e.orgs).unwrap_or_else(|_| "[]".into()),
        e.kind,
        e.phase,
        e.operation_id,
        e.cause,
        e.reason,
        e.duration_ms.map(as_i64),
        e.request_id,
        e.request_org,
        e.version_from,
        e.version_to,
        s.environment,
        s.data_class,
    ])
}

fn as_i64(v: u64) -> i64 {
    i64::try_from(v).unwrap_or(i64::MAX)
}

/// One `http_requests` row; 0 when this `(instance_id, record_seq)` is
/// already stored (never twice), else 1.
fn insert_request(
    tx: &Connection,
    r: &RequestSubmission,
    instance_id: &str,
    s: &LedgerSettings,
) -> rusqlite::Result<usize> {
    let rec = &r.record;
    let names = |v: &[String]| serde_json::to_string(v).unwrap_or_else(|_| "[]".into());
    let replies = rec.mcp_replies;
    tx.prepare_cached(
        "INSERT INTO http_requests (instance_id, record_seq, request_id, client_request_id, request_id_source,
            occurred_at_ms, time_trust, method, route, caller, org_id, sub, via, services, operation, tools,
            status, outcome, reason, wake_ms, upstream_ms, total_ms, calls, mcp_check, mcp_batch, mcp_replies,
            mcp_jsonrpc_errors, mcp_tool_errors, environment, data_class, wake_id, wake_joined)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20,
            ?21, ?22, ?23, ?24, ?25, ?26, ?27, ?28, ?29, ?30, ?31, ?32)
         ON CONFLICT (instance_id, record_seq) DO NOTHING",
    )?
    .execute(params![
        instance_id,
        as_i64(r.record_seq),
        rec.request_id,
        rec.client_request_id,
        rec.request_id_source.as_str(),
        r.occurred_at_ms,
        r.time_trust,
        rec.method,
        rec.route,
        rec.caller,
        rec.org,
        r.sub,
        r.via,
        names(&rec.services),
        rec.operation,
        names(&rec.tools),
        i64::from(rec.status),
        rec.outcome.as_str(),
        rec.reason,
        rec.wake_ms.map(as_i64),
        rec.upstream_ms.map(as_i64),
        as_i64(rec.total_ms),
        i64::from(rec.calls),
        rec.mcp_check.map(|c| c.as_str()),
        replies.map(|m| i64::from(m.batch)),
        replies.map(|m| i64::from(m.replies)),
        replies.map(|m| i64::from(m.jsonrpc_errors)),
        replies.map(|m| i64::from(m.tool_errors)),
        s.environment,
        s.data_class,
        rec.wake_id,
        rec.wake_joined.map(i64::from),
    ])
}

/// Work association, in the writer so concurrent calls cannot race.
/// Works belong to `(org_id, sub)`; a credential only decides whether a call
/// continues a work without being told to.
fn resolve_work(
    tx: &rusqlite::Transaction<'_>,
    s: &Submission,
    idle_gap_ms: i64,
) -> rusqlite::Result<(Option<String>, &'static str, Option<String>)> {
    let e = &s.event;
    let Some(org) = e.org_id.as_deref() else {
        return Ok((None, "not_associated_no_org", None));
    };
    let Some(cred) = e.credential_ref.as_deref() else {
        return Ok((None, "not_associated_no_app_credential", None));
    };
    let now = s.occurred_at_ms;
    let touch = |work_id: &str| {
        tx.prepare_cached("UPDATE work_orders SET last_activity_at_ms = MAX(last_activity_at_ms, ?2) WHERE work_id = ?1")?
            .execute(params![work_id, now])
    };
    let open = |resolution: &'static str,
                predecessor: Option<String>|
     -> rusqlite::Result<(Option<String>, &'static str, Option<String>)> {
        let work_id = format!("w_{}_{}", utc_minute(now), uuid::Uuid::new_v4().simple());
        tx.prepare_cached(
            "INSERT INTO work_orders (work_id, org_id, owner_sub, credential_ref, opened_at_ms, last_activity_at_ms,
                opened_by_request_id, predecessor_work_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?5, ?6, ?7)",
        )?
        .execute(params![work_id, org, e.sub, cred, now, e.request_id.as_deref().unwrap_or(""), predecessor])?;
        Ok((Some(work_id), resolution, predecessor))
    };
    if e.requested_invalid {
        return open("requested_not_accepted_opened_new", None);
    }
    match e.requested_work.as_deref() {
        Some("new") => return open("opened_new_on_request", None),
        Some(requested) => {
            let owned: Option<String> = tx
                .prepare_cached("SELECT credential_ref FROM work_orders WHERE work_id = ?1 AND org_id = ?2 AND owner_sub = ?3")?
                .query_row(params![requested, org, e.sub], |r| r.get(0))
                .optional()?;
            return match owned {
                Some(_) => {
                    touch(requested)?;
                    // Same owner; a call through another credential is accepted but labelled.
                    let used_before: bool = tx
                        .prepare_cached(
                            "SELECT EXISTS(SELECT 1 FROM ledger_events WHERE org_id = ?1 AND work_id = ?2 AND credential_ref = ?3)",
                        )?
                        .query_row(params![org, requested, cred], |r| r.get(0))?;
                    let opener: String = tx
                        .prepare_cached(
                            "SELECT credential_ref FROM work_orders WHERE work_id = ?1",
                        )?
                        .query_row(params![requested], |r| r.get(0))?;
                    let label = if used_before || opener == cred {
                        "requested_accepted"
                    } else {
                        "requested_accepted_cross_credential"
                    };
                    Ok((Some(requested.to_string()), label, None))
                }
                None => open("requested_not_accepted_opened_new", None),
            };
        }
        None => {}
    }
    // No echo: continue only the latest work this same credential used.
    let latest_same: Option<(String, i64)> = tx
        .prepare_cached(
            "SELECT work_id, occurred_at_ms FROM ledger_events
             WHERE org_id = ?1 AND sub = ?2 AND credential_ref = ?3 AND kind = 'tool_call' AND work_id IS NOT NULL
             ORDER BY seq DESC LIMIT 1",
        )?
        .query_row(params![org, e.sub, cred], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?;
    let credential_seen_before = latest_same.is_some();
    if let Some((work_id, last)) = latest_same
        && now - last <= idle_gap_ms
        && now >= last - idle_gap_ms
    {
        touch(&work_id)?;
        return Ok((Some(work_id), "continued_within_idle_gap", None));
    }
    // Recent work of the same person under another credential: never merged
    // silently; a new work names it as predecessor.
    let other: Option<(String, i64)> = tx
        .prepare_cached(
            "SELECT work_id, last_activity_at_ms FROM work_orders
             WHERE org_id = ?1 AND owner_sub = ?2 ORDER BY last_activity_at_ms DESC LIMIT 1",
        )?
        .query_row(params![org, e.sub], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?;
    if !credential_seen_before
        && let Some((work_id, last)) = other
        && now - last <= idle_gap_ms
    {
        return open("opened_new_credential_changed", Some(work_id));
    }
    open("opened_new", None)
}

/// Builds the ledger event for one hub `tools/call` from verified claims only.
pub fn call_event(
    ingress_seq: u64,
    claims: &Claims,
    tool_name: &str,
    args: &Value,
    outcome: &'static str,
    reason: Option<String>,
) -> CallEvent {
    let (service, tool) = if tool_name == "call_tool" {
        (
            args.get("service")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .chars()
                .take(128)
                .collect(),
            args.get("tool")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .chars()
                .take(128)
                .collect(),
        )
    } else {
        ("hub".to_string(), tool_name.chars().take(64).collect())
    };
    // A credential that can carry a work: a `use` personal token or an OAuth
    // client. Sign-in, deploy/admin, service and delegated tokens record the
    // call but join no work.
    let credential_ref = if claims.via.is_some() {
        None
    } else if let Some(client) = &claims.client_id {
        Some(format!("oauth:{client}"))
    } else if claims.kind.as_deref() == Some("use") {
        Some(format!("tok:{}", claims.jti))
    } else {
        None
    };
    let (requested_work, requested_invalid) = match args.get("work_id") {
        None | Some(Value::Null) => (None, false),
        Some(Value::String(w)) if !w.is_empty() && w.len() <= MAX_WORK_ARG_LEN => {
            (Some(w.clone()), false)
        }
        Some(_) => (None, true),
    };
    CallEvent {
        ingress_seq,
        request_id: crate::metering::request_log::current_request_id(),
        client_request_id: crate::metering::request_log::current_client_request_id(),
        request_id_source: crate::metering::request_log::current_request_id_source(),
        org_id: claims.org_id.clone(),
        sub: claims.sub.clone(),
        via: claims.via.clone(),
        token_kind: claims.kind.clone(),
        credential_ref,
        requested_work,
        requested_invalid,
        service,
        tool,
        outcome,
        reason,
    }
}

/// `yyyymmddThhmm` (UTC).
pub fn utc_minute(ms: i64) -> String {
    let (y, m, d, h, mi, _, _) = civil(ms);
    format!("{y:04}{m:02}{d:02}T{h:02}{mi:02}")
}

/// RFC 3339 UTC with milliseconds.
pub fn iso_utc(ms: i64) -> String {
    let (y, m, d, h, mi, s, milli) = civil(ms);
    format!("{y:04}-{m:02}-{d:02}T{h:02}:{mi:02}:{s:02}.{milli:03}Z")
}

fn civil(ms: i64) -> (i64, i64, i64, i64, i64, i64, i64) {
    let secs = ms.div_euclid(1000);
    let days = secs.div_euclid(86_400);
    let sod = secs.rem_euclid(86_400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    (
        y,
        m,
        d,
        sod / 3600,
        (sod % 3600) / 60,
        sod % 60,
        ms.rem_euclid(1000),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn time_formats() {
        assert_eq!(utc_minute(0), "19700101T0000");
        assert_eq!(iso_utc(951_782_400_123), "2000-02-29T00:00:00.123Z");
    }

    fn test_settings(clock: bool, hooks: bool, delay: u64) -> LedgerSettings {
        LedgerSettings {
            path: String::new(),
            environment: "t".into(),
            data_class: "synthetic_test".into(),
            queue_capacity: 1,
            durable_wait_ms: 1,
            idle_gap_ms: 1,
            allow_test_clock: clock,
            allow_test_hooks: hooks,
            test_writer_delay_ms: delay,
        }
    }

    // @lat: [[ledger#Test-only controls]]
    #[cfg(not(feature = "ledger-test-hooks"))]
    #[test]
    fn release_builds_refuse_every_test_control() {
        assert_eq!(
            test_controls(&test_settings(false, false, 0), None),
            Ok((0, 0))
        );
        for (s, env, named) in [
            (test_settings(true, false, 0), None, "allow_test_clock"),
            (test_settings(false, true, 0), None, "allow_test_hooks"),
            (
                test_settings(false, true, 250),
                None,
                "test_writer_delay_ms",
            ),
            (
                test_settings(false, false, 0),
                Some("86400000".to_string()),
                TEST_CLOCK_ENV,
            ),
            (
                test_settings(true, true, 250),
                Some("1".to_string()),
                TEST_CLOCK_ENV,
            ),
        ] {
            let e = test_controls(&s, env).unwrap_err();
            assert!(e.contains(named) && e.contains("ledger-test-hooks"), "{e}");
        }
    }

    #[cfg(feature = "ledger-test-hooks")]
    #[test]
    fn test_builds_accept_controls_only_when_allowed() {
        assert_eq!(
            test_controls(&test_settings(true, true, 250), Some("5".into())),
            Ok((5, 250))
        );
        assert!(test_controls(&test_settings(false, false, 250), None).is_err());
        assert!(test_controls(&test_settings(false, false, 0), Some("5".into())).is_err());
        assert!(test_controls(&test_settings(true, false, 0), Some("x".into())).is_err());
    }

    #[test]
    fn gap_book_attributes_and_bounds() {
        let mut b = GapBook::default();
        b.add(Some("org-a"), "alice", "queue_full", 10);
        b.add(Some("org-a"), "alice", "queue_full", 5);
        b.add(None, "x", "queue_full", 7);
        assert_eq!(b.owner_count("org-a", "alice"), 2);
        assert_eq!(b.owner_count("org-a", "bob"), 0);
        assert_eq!(b.unattributed.unwrap().count, 1);
        let (acc, _) = b.by_owner[&("org-a".into(), "alice".into())];
        assert_eq!((acc.first_ms, acc.last_ms), (5, 10));
    }
}
