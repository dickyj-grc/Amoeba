---
lat:
  require-code-mention: true
---
# Activity

The console's Activity page and its read API: stored HTTP requests, hub tool-call outcomes, wakes, lifecycle and recording gaps of one organisation, read from the [[ledger]].

Everything comes from the one SQLite ledger; nothing is exported or kept elsewhere. Units are never mixed: HTTP request records, hub tool calls and wake operations are counted apart, each answer says its unit, and a missing timing or outcome stays missing. An `ok` request whose MCP reply was not read (stream, too large, not JSON-RPC) is "answered, not inspected", never a success; an answered tool call is a witnessed call, not verified business work.

Not in scope and not built: shareable reports, public links, savings figures, metrics exporters. The page shows the limits that still hold: SSE replies are not inspected, there is no retention, backup or rollback policy for the ledger, no audit integrity (no hash chain, no tamper evidence), and application identity is not verified.

## Activity read API

Four admin GETs under `/admin/activity/` in [[src/routing/ledger_routes.rs]], reading through [[src/ledger/activity.rs]]. All are bounded, keyset-paged or windowed, and scoped to the admin token's organisation.

Who else may read request records (users their own, deployers their apps' requests) is undecided, so the routes sit behind `require_admin_role` like the rest of `/admin`, and the organisation always comes from the verified token. Rows refused before any token was checked carry no tenant and are never read here.

- `requests`: request records newest first ([[src/ledger/activity.rs#Ledger#activity_requests]]); filters `outcome`, `app`, `tool`, `uninspected`, `console_reads`; `before`, `limit` ≤ 100.
- `request?request_id=`: every record, hub tool call and wake stored under one ID ([[src/ledger/activity.rs#Ledger#activity_lookup]]).
- `lifecycle`: lifecycle events of the organisation's and shared apps, newest first ([[src/ledger/activity.rs#Ledger#activity_lifecycle]]).
- `summary?window_hours=`: counts for 1–720 hours ([[src/ledger/activity.rs#Ledger#activity_summary]]).

### Admin only, per organisation

No token gives 401; a non-admin or a `use` token gives 403; an admin token without an organisation gets 403 `no_organisation`; without a ledger every route is 404. An admin of `org-a` sees only `org-a`.

### Bounded parameters

Unknown, repeated or out-of-range parameters get 400, including any attempt to name an organisation: `limit` 1–100, `before` positive, known outcomes only, names of printable ASCII up to 128 bytes, valid request IDs, `window_hours` 1–720.

### Newest-first keyset pages

A page reads at most 2,000 rows of the organisation by `seq`, filters them, and returns `next_before`; with no match in its window it still returns a cursor, so a rare filter never scans the whole table in one call.

Pages of any size give the same rows, newest first, with no repeats, and the console's own successful admin reads are left out unless asked for.

### Request ID lookup

A request ID may be reused by a trusted service. The lookup returns every record with it side by side, never merged, with `correlation` `none`, `single_record` or `ambiguous`, and ties no tool call to one record.

Another organisation's records, tool calls and wakes under the same ID are never returned; each list stops at 20 and says when it did.

### Skill reads are named

A request row carries `skill` (`name`, `version`) when it read a skill, so an admin sees which skill and version without opening the Request ID ([[src/ledger/activity.rs#skill_read]]). A read is not a run.

It is worked out when the page is read, from what is already stored: the `skill.activated:<name>` or `<name>_read` call event, and the `skill.<name>.read` operation on the request record. Both must agree, the call must have been answered, and the request ID must belong to that record alone. A caller chooses the tool name `call_tool` records, so a made-up `skill.activated:x` names nothing; listing skills leaves the operation but no event, so it is not a read. Nothing new is recorded: no arguments and no skill content.

Limits: a read through the hub's `call_tool` has no version, and may have been of a supporting file, since the file name is an argument and is not stored. A `tools/call` of a skill tool on `/mcp` is not named: that endpoint records no call event, and its request record looks like a listing.

### Skill reads in real traffic

Real requests through both endpoints, with their records stored by the gateway: only `SKILL.md` reads and the hub's `call_tool` read are named; listings, searches, supporting files, made-up names and failed reads are not.

### Skill reads use the request ID index

Finding a row's skill goes through the `request_id` indexes, never through all the organisation's rows. SQLite would otherwise prefer `(kind, org_id, seq)`, so the queries rule the other columns out as index terms.

### Lifecycle timeline

Lifecycle events come newest first, for the organisation's apps and apps shared by all. The request that began a wake is shown only when that request came from the reader's organisation.

### Summary keeps units apart

Requests are counted by outcome and MCP inspection; hub tool calls by outcome per tool, ranked by app-reported failures with gateway refusals apart; wakes per app as completed, failed or unknown (begun with no recorded end).

Slowest tools use the upstream time of requests that named one tool and made one call; requests naming several tools and those with no upstream time are counted as left out. Bounds are in the next section.

### Coverage and gaps

The organisation's own dropped tool-call records show their counts. Gaps that belong to no tenant (request and lifecycle gaps, unattributed drops, unclean stops) are listed with kind, reason and time only, as their counts may include other tenants.

### Summaries are bounded by rows examined

Each summary source examines at most 10,000 rows, matching or not, and coverage at most 1,000 markers per kind; past a bound it says so and from when its counts are complete.

The bound is on work, not only on the answer: every query ends in a `LIMIT` one past its bound, so the store stops there. Requests and tool calls walk their `(org_id, seq)` and `(kind, org_id, seq)` indexes, so each examined row is the organisation's own. No index leads with `kind` on lifecycle rows, so the wake summary walks the table by its primary key and counts every row it passes, wake or not ([[src/ledger/activity.rs#wake_summary]]); a wake whose start lies past the bound is left out, never shown as unknown.

Each source returns `rows_examined`, `scan_limit`, `truncated` and `complete_since_ms`: the window start, or, when truncated, the oldest time examined. Coverage reads each marker kind newest first through `(kind, org_id, seq)` ([[src/ledger/activity.rs#newest_markers]]) and flags `org_tool_call_gaps_truncated` and `instance_markers.truncated`; "recording since" reads the first start marker only. The console shows each cut. Nothing is pruned.

### Schema 4 indexes

Schema 4 adds only indexes for these reads: `http_requests (org_id, seq)`, `ledger_events (kind, org_id, seq)`, `ledger_events (request_id)`, `app_lifecycle_events (request_id)`. A schema 3 store migrates in place and keeps every row.

## Activity console

The Activity dialog ([[web/src/components/ActivityModal.tsx]]) opens from the header like Users, with tabs for requests, tools and wakes, lifecycle, and coverage and limits. Labels come from [[web/src/lib/activity.ts]].

Each tab has loading, empty and error states and newest-first paging with "Load older". It reuses the console's dialog, table and badge styles and adds no dependency. A savings card and an exposure view are not built: they need decisions and data this ledger does not hold.

### HTTP 200 is not MCP success

An `ok` request whose MCP reply was read is "OK, MCP read"; one whose reply was not inspected is "Answered, not inspected" in amber; a request that was not MCP is plain "OK".

### Missing evidence stays missing

A duration that was not recorded shows `—`, never zero; an unknown tool outcome is "Unknown"; an inspection status that does not apply is `—`.

### Skill reads stand apart

A skill read shows a "Skill: <name>" badge and its version where a tool call shows the tool's name; with none stored it says "version not recorded". The hover text says the skill was read, not necessarily run ([[web/src/lib/activity.ts#describeSkill]]).

### Filters and pages

Only the filters set are sent, with the cursor and a page of 50; request IDs are checked against the gateway's own rule before a lookup is sent.

### Error states

The page tells apart admins-only (403), a sign-in without an organisation, a gateway without a ledger (404), refused filters (400) and other failures, each with its own message.

### Reads use the admin API

The client reads only `/admin/activity/...` with the console token, and a failed call keeps its HTTP status ([[web/src/api/client.ts#ApiError]]).
