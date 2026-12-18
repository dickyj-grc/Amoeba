# Ledger

An optional, append-only SQLite record of hub `tools/call` events, grouped into works per owner, and of HTTP request records. SQLite is its only database (settled); other choices stay provisional.

The ledger is off unless the config has a `[ledger]` table ([[src/ledger.rs#LedgerSettings]]); without it the hub, its tool schemas and its replies are as before. It reuses the request ID middleware and the JWT checks as they are: it adds no second request ID and no identity of its own.

## Decisions

SQLite-only is settled; identity, acknowledgement, hashing and the dependency pin are provisional, each in one place.

- Store (settled): SQLite is the only database engine for the ledger and its query API; no DuckDB, JSONL store or second database. The file has audit-chain columns, but `prev_hash` and `hash` stay empty: tamper evidence is not implemented, so the ledger claims none. Retention and archival are open too.
- Application identity: none is verified. `credential_ref` is `tok:<jti>` or `oauth:<client_id>`, an attribute of the row only. Works are keyed by organisation and owner; a token's `jti` is never part of a Work ID.
- Acknowledgement: the hub waits for the commit up to `durable_wait_ms`, then answers `pending`. The tool result is never held back or changed.
- Hashes: no hashes of arguments or results are stored.
- Dependency: the `rusqlite` dependency (and the `thiserror` bump it brings) is new here; its exact pin is provisional.

## Store file protection

Before SQLite opens the store, [[src/ledger.rs#secure_store]] checks its directory and files on Unix and keeps the database, `-wal` and `-shm` at mode 0600.

- The directory must be a real directory that neither group nor others can write; one that is readable by them only draws a warning.
- A new database is created 0600 with `O_EXCL`, which never follows a symlink. An existing one, or an existing `-wal`, `-shm` or `-journal`, must be a regular file with a single link; [[src/ledger.rs#tighten]] then sets 0600 through its open descriptor, which only the owner can do.
- SQLite creates new `-wal` and `-shm` files with the database file's mode.

This works for the non-root gateway container, whose user owns the run directory. Left over: between the checks and SQLite's own open, only the directory's owner or root can change its entries. Other platforms have no such checks.

## Schema version

The store records its schema in `PRAGMA user_version` ([[src/ledger.rs#SCHEMA_VERSION]], now 4), and [[src/ledger.rs#ensure_schema]] settles it in one IMMEDIATE transaction at start.

- An empty store gets schema 4 ([[src/ledger.rs#schema_sql]]). Schema 4 adds only indexes for the [[activity]] reads.
- An unversioned store is adopted only if its tables, indexes and triggers are exactly schema 1, as stores written by pre-release builds of this ledger are, and is then migrated to 4; [[src/ledger.rs#check_shape]] compares them with a fresh in-memory copy. An older pre-release store without `ingress_high`, or any other database, is refused.
- A store at version 1, 2 or 3 must match that schema and is migrated to 4; a store at 4 must match schema 4; a newer or invalid version is refused.

Refused stores are not changed: the version is read before anything is written, and the journal mode (which writes the file header) is switched only after the schema is settled. Each forward step runs in the same transaction, only adds objects, and never drops or recreates data; the result must match a fresh schema 4 before the version is set.

## Test-only controls

The test clock offset (`AMOEBA_LEDGER_TEST_CLOCK_OFFSET_MS`, `allow_test_clock`) and the slowed writer (`allow_test_hooks`, `test_writer_delay_ms`) exist only in builds with the `ledger-test-hooks` feature.

In any other build, [[src/ledger.rs#test_controls]] refuses to open the ledger, before touching the store, if any of them is set, so a release gateway cannot run with a shifted clock or a slowed writer. The acceptance harness and the saturation test need a binary or test run built with `--features ledger-test-hooks`.

## Recording a call

[[src/routing/hub.rs#note_in_ledger]] records every hub `tools/call` once, after its result, with an `ingress_seq` taken before anything else happens to the call.

[[src/ledger.rs#call_event]] takes the organisation, owner and credential from the verified claims only, and the request IDs from the request log. Arguments, queries and results are never stored; only service and tool names are.

The `outcome` tells a witnessed call from a refused one. `ok` and `tool_error` mean the app itself answered the tools/call, as marked where its reply arrives; `upstream_rpc_error` means it answered with a JSON-RPC error. A result the gateway made itself (unknown service, app not running, refused) is `gateway_refused`, and an error before dispatch is `rpc_error`. A mark that cannot be seen reads as `gateway_refused`, never as witnessed.

The result's `_meta` carries `amoeba/ledger` (`ack`, `event_id`, `work_id`, `reason`), `amoeba/work_id` and `amoeba/work_resolution`; the response has an `x-amoeba-ledger` header with the ack.

## Writer and acknowledgement

[[src/ledger.rs#Ledger#record]] queues the event on a bounded channel for one writer thread, which commits in batches with WAL and `synchronous=FULL`.

The ack is `durable` after the commit, `pending` when the wait ran out, or `not_recorded` with `queue_full`, `writer_down` or `commit_failed`. A full queue never blocks the call.

## Gaps and coverage

Calls the ledger could not store are counted outside the queue, so a full queue or a crash is visible in what is stored and in each work's coverage.

- Each refusal is added to [[src/ledger.rs#GapBook]] per owner (bounded; overflow is unattributed) and written as a `ledger.gap` row with the next commit.
- A clean stop writes `ledger.stopped` with `ingress_high`, the last number issued. Stored numbers below it that are missing are the calls never stored, including refusals after the last stored call.
- A stop without that marker (a crash) makes [[src/ledger.rs#start_instance]] write `ledger.recovered` over the interval from shortly before the last stored event to the restart. Calls in flight at the crash, and gaps not yet written, fall in it. Their number is unknown.

A work's coverage is `possibly_incomplete` when its window, from opening to last activity plus the idle gap, touches the owner's gaps, an unattributed gap or a recovered interval. `own_unrecorded_calls` counts the owner's own known gaps; `own_unrecorded_calls_exact` is false when uncounted losses may exist, so the count is then a lower bound.

## Works and token rotation

A call continues the latest work of the same credential within the idle gap; anything else opens a work and says why in `work_resolution`.

A new credential of the same owner opens a new work (`opened_new_credential_changed`, with `predecessor_work_id`) rather than joining silently. A `work_id` echoed by the same owner under another credential is accepted and labelled `requested_accepted_cross_credential`. Sign-in, service and delegated tokens are recorded but join no work.

## Reading

`GET /ledger?work_id=…` ([[src/routing/ledger_routes.rs#read_work]]) returns one work's events in keyset pages to its owner, or to an admin of the same organisation.

A missing work, another owner's and another organisation's all get the same 404. Unknown or repeated parameters are refused. Queue and instance counters are only at `/admin/ledger/status`, behind the admin role; an ordinary user sees only the coverage of their own work.

## HTTP request records

Schema 2 adds `http_requests`: each record of the request log, stored by the same writer through the same bounded queue. It is not work evidence and never joins a work.

The four things stay apart: one HTTP request (`http_requests`), its MCP tool-call events (`ledger_events`, kind `tool_call`), their Work ID (`work_orders`), and the store's own markers. Application lifecycle events have their own table ([[ledger#Application lifecycle events]]). A request and its tool events share `request_id`, so they can be joined; nothing else ties them.

Only names and numbers are stored: request IDs, method, route kind, caller, organisation, subject, acting app, services, operation, tool names, status, outcome, reason, timings, call count, `mcp_check` and the MCP reply counts. No bodies, arguments, results, prompts, queries, headers or tokens. `mcp_check` says what the gateway read of an MCP reply; it is not verification of a business outcome. No retention, pruning or backup exists: production policy is undecided.

### Migration

A schema 1 store (versioned, or an unversioned pre-release store) gets `http_requests` added in place, keeping every row; a store already at 2 is checked and left as it is.

The file stays owner-only, as do its WAL and SHM, through [[src/ledger.rs#tighten]] as before. Migration changes the store file in place: migrate a copy first when the original must be kept.

### One row per record

A row is unique by `(instance_id, record_seq)`: the gateway process and its own number for the record ([[src/metering/request_log.rs#RequestLog#next_record_seq]]). The same record handed over twice is stored once.

`request_id` is indexed but not unique: a trusted service may send the same ID again, and a retry is a new request with a new row. The request log writes each record once ([[src/metering/request_log.rs#Recorder#write]]), so a request gets one row whether it was answered, refused or dropped.

### Recorded at the gateway

[[src/metering/request_log.rs#Recorder#write]] hands each record to [[src/ledger.rs#Ledger#record_request]] as it is written: hub, `/mcp`, direct `/v1` MCP calls, refusals and incomplete requests alike. No second recorder or request ID exists.

The handover never waits, so no response is held for the store. Identity comes only from verified claims ([[src/metering/request_log.rs#note_caller]]): a request refused before a token was checked has NULL `caller`, `org_id`, `sub` and `via`. A caller-sent `x-request-id` is kept as `client_request_id` only. The record's `ledger` field says `queued`, `queue_full` or `writer_down`; with the ledger off it is absent and nothing else changes.

### Drops and failures are counted

Request records may hold at most half the queue, so they cannot crowd out tool-call evidence. A record that does not fit, finds the writer gone, or is in a batch that fails to commit is not stored, and is counted.

Each drop is counted by reason in `/admin/ledger/status` (`http_requests`: queued, accepted, committed, duplicates ignored, dropped by reason, commit failed) and written as a `ledger.request_gap` row with its count and time range. These rows are kept apart from `ledger.gap`, so a work's coverage counts tool calls only. A record is pending from `queued` until its batch commits (durable); after a crash, pending records are unknown and the next start writes `ledger.recovered`. A drop after the writer stopped is only in the counters (`dropped_not_yet_written`). Coverage is never claimed complete for request records.

### Reading and isolation

[[src/ledger.rs#Ledger#read_requests]] returns keyset pages of stored records. It is not mounted on any route: who may read which records is not decided yet (whether users may read their own records and deployers their apps' records). The admin-only [[activity]] API is the one mounted reader.

The organisation is always the token's. A user gets only its own `(org, sub)` rows, and an admin its organisation's rows. Rows without a verified identity are instance-wide and returned only to an admin that asks for them; nobody else sees them.

## Application lifecycle events

Schema 3 adds `app_lifecycle_events`: what the gateway did to an app and saw happen, as a timeline that answers why a call was slow. Same writer, same bounded queue; not work evidence, never joined to a work.

Each row has the app, the organisations it belongs to (`orgs`, empty for an app every organisation may use), `kind`, `phase`, an `operation_id` shared by the events of one operation, `cause`, a fixed `reason` word on failure, `duration_ms`, and for upgrades the two package versions. [[src/ledger.rs#LifecycleEvent]] builds them; [[src/ledger.rs#note_lifecycle]] does nothing with the ledger off.

Phases keep apart what was asked (`requested`), what finished (`completed`), what failed (`failed`) and what was only seen (`observed`, as `app.observed_down` after a refused connection). A `requested` with no later `completed` or `failed` is an unknown outcome, as after a crash (`ledger.recovered`). No event says a business outcome happened, and `app.stop` with cause `idle` (asleep) is not a measurement of memory freed or money saved.

No image reference, command, argument, environment value, secret or driver output is stored; failures carry only `start_failed`, `stop_failed`, `not_ready`, `pull_failed`, `pull_timeout`, `pull_not_run`, `not_in_catalog`, `driver_not_built` or `connect_failed`.

What is not recorded: application rollback (none exists), gateway upgrades and rollbacks (another process, `amoeba-admin`, see [[ops#Upgrade]]), pulls a driver makes inside its own start, and the state of apps already running when the gateway starts.

### Migration from schema 2

A schema 2 store gets the table, its indexes and append-only triggers, and two `http_requests` columns (`wake_id`, `wake_joined`), in the same transaction; every row is kept and the result must equal a fresh schema 3.

A store marked 2 that already holds schema 3 objects is refused, unchanged. The file, WAL and SHM stay owner-only.

### Stored once, in order

A row is unique by `(instance_id, instance_seq)`: the gateway process and the order it emitted events in; `seq` is commit order. Rows cannot be updated or deleted, and a clean restart leaves them as they were.

### Wakes

A request that finds its app asleep starts one shared wake ([[src/lifecycle/container.rs#begin_or_join_wake]]): `app.wake` requested, `app.start` requested and completed or failed, `app.ready`, then `app.wake` completed or failed, all with one `operation_id` and cause `request`.

`app.wake requested` names the request that started it (`request_id`, and `request_org`, the caller's verified organisation). Requests that arrive meanwhile join it and add no events; each request's row in `http_requests` carries the wake's `wake_id`, with `wake_joined` 0 for the one that began it and 1 for the others. `wake_ms` stays the time that request waited. With the ledger off the in-memory record still carries `wake_id`.

### Image pulls and preparation

The readiness probe ([[src/apps/manager.rs#spawn_readiness_probe]]) records `image.pull` only when a pull actually starts, then `app.start` and `app.ready`, with cause `install`, `gateway_start` or `retry`. A pull that fails or times out records why, never the image or the error text.

An app missing from the catalog or without a driver records `app.prepare failed`.

### Sleep and stops

Every stop the gateway makes goes through [[src/lifecycle/reaper.rs#stop_recorded]]: `app.stop` requested, then completed or failed, with cause `idle` (the reaper putting an app to sleep) or `settings_changed`.

### Installs and upgrades

Installs and uninstalls through the app routes record `app.install`, `app.upgrade`, `app.replace` or `app.uninstall`, phase `completed`, cause `catalog_updated`.

An upgrade is the same app from the same source and carries `version_from` and `version_to`. These are application upgrades, never the gateway's own.

### Reading and isolation

[[src/ledger.rs#Ledger#read_lifecycle]] returns keyset pages; no route serves it yet. Only an admin with an organisation reads anything: events of apps in that organisation, and of shared apps when asked.

A triggering `request_id` is shown only to the organisation it came from; another tenant reading a shared app's wake sees no request ID.

### Drops and failures are counted

Lifecycle events may hold at most a quarter of the queue, so with request records (half) they cannot crowd out tool-call evidence.

Drops and failed commits are counted under `lifecycle` in `/admin/ledger/status` and written as `ledger.lifecycle_gap` rows.
