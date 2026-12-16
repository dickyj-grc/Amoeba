# Ledger

An optional, append-only SQLite record of hub `tools/call` events, grouped into works per owner. SQLite is its only database (settled); other choices stay provisional.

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

The store records its schema in `PRAGMA user_version` ([[src/ledger.rs#SCHEMA_VERSION]], now 1), and [[src/ledger.rs#ensure_schema]] settles it in one IMMEDIATE transaction at start.

- An empty store gets schema 1.
- An unversioned store is adopted only if its tables, indexes and triggers are exactly schema 1, as stores written by pre-release builds of this ledger are; [[src/ledger.rs#check_shape]] compares them with a fresh in-memory copy. An older pre-release store without `ingress_high`, or any other database, is refused.
- A store at version 1 must still match; a newer or invalid version is refused.

Refused stores are not changed: the version is read before anything is written, and the journal mode (which writes the file header) is switched only after the schema is settled. A later schema adds one forward step per version in the same transaction and never drops or recreates data.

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
