# Access catalog

The access catalog describes what a service offers. Admins can read static or endpoint suggestions and choose role × resource × action in the Console.

Services without a catalog keep the Console's free-text "Who can call it" form ([[web/src/components/SettingsFields.tsx#SettingsFields]]).

## Principle: the catalog only suggests

A catalog is advisory data for the editor. Saving compiles the admin's choices into the existing `operation_rules` and `permissions`; the gateway never enforces from the catalog.

So enforcement stays in [[gateway#Operation resolution]] and the permission check, and a missing, stale or wrong catalog changes nothing at request time: access still fails closed. Catalog text comes from upstreams and is untrusted, like MCP tool text ([[gateway#MCP tools#Changed tools are blocked]]); suggested patterns pass [[src/routing/operation.rs#validate_operation_rules]] before they are saved.

## Catalog shape

Every source returns the same shape: resources, each with actions; each action has an operation name and a match. The console sees only this shape.

```yaml
resources:
  - id: sale.order          # stable key
    label: Sales Order      # display only
    actions:
      - id: write
        operation: sale.order.write
        kind: update        # read | add | update | delete | other, for grouping
        match: { path: "json/2/sale.order/write", methods: [POST] }
```

Actions may also carry `description` and `input` (JSON Schema for the body or query), used only to generate tools ([[access-catalog#Tools from the catalog]]).

`match` is what the editor turns into an `operation_rules` entry. An action without a `match` maps to an operation the gateway already resolves, such as `read` or `tool:<name>`.

## Sources

A manifest's optional `catalog` block names one source. Amoeba needs new code only for a new protocol, never for a new vendor.

| Source | For | Catalog comes from |
|---|---|---|
| none | anything | the current free-text form: `read/add/update/delete` plus existing custom operations |
| `static` | apps that cannot describe themselves | resources and actions written in the manifest |
| `endpoint` | own services and adapter apps | the app answers `GET <path>` in the catalog shape |
| `query` | APIs with a "list my objects" call | one declared request, mapped with JSONPath and templates |
| `openapi` | most SaaS APIs | paths × methods of a spec, from a URL or bundled |
| `mcp` | MCP servers | the approved `tools/list`, one action per tool |

### Static source and read API

Declare `catalog: {source: static, resources: [...]}` in the app manifest or service configuration. A static catalog is optional and does not change permissions or operation rules.

`GET /admin/services/<name>/catalog` returns `{"resources":[...]}`, `{"resources":null}` when the service has no catalog, or `404` for an unknown service. Static data is cached in the gateway's active configuration snapshot and follows existing config reloads. The HTTP response uses `Cache-Control: no-store`. Reading a static catalog never contacts or wakes the app.

App installation and configuration load reject duplicate or empty IDs and invalid path rules. The same action ID can be reused across distinct resources.

### Query source

A declarative request plus mapping: call this, take items from here, build a resource from each, attach these action templates. Odoo, Airtable, Notion and Salesforce fit it without Rust code.

```yaml
catalog:
  source: query
  request: { method: POST, path: /json/2/ir.model/search_read,
             body: { domain: [["transient","=",false]], fields: ["model","name"] } }
  items: "$[*]"
  resource: { id: "{model}", label: "{name}" }
  actions:
    - { id: read,  operation: "{model}.read",  kind: read,   match: { path: "json/2/{model}/search_read", methods: [POST] } }
    - { id: write, operation: "{model}.write", kind: update, match: { path: "json/2/{model}/write",       methods: [POST] } }
```

The request uses the normal proxy and must match an explicit `catalog.read` operation granted to the admin. External destinations also pass the [[security#URL guard]] and role credential selection. Items supports `$[*]` and nested field paths like `$.data.models[*]`; placeholder values used in paths must be safe identifiers.

### OpenAPI source

Use `catalog: {source: openapi, path: /openapi.json}` or embed a `spec` object. Supported JSON OpenAPI 3 documents map paths and HTTP methods to suggestions. Server URLs and reference URLs in a spec are not fetched.

An action without an `operationId` is named `openapi.<method>.<path>`; an `operationId` that is reserved or collides with another action's name is reported, not renamed (see [[access-catalog#Console flow#Editing access#Refused suggestions]]).

For any configured source, `GET /admin/services/<name>/catalog` tests its resolution. `POST /admin/services/catalog/preview` maps a Query or OpenAPI draft against sample JSON without connecting or writing settings.

### MCP source

One resource per MCP app, one action per approved tool, with operation `tool:<name>`. It reuses the per-tool permissions that already exist ([[gateway#MCP tools#Per-tool permissions]]); no new matcher is needed.

Set `catalog: {source: mcp}` on a service with an MCP interface. The read API uses the existing tool index and returns only fingerprints that still match approval, without waking the app. A tool grant still requires the normal MCP transport grant. Revoking the last tool role keeps an explicit empty permission so it cannot fall through to `tool:*` or the transport role.

### Endpoint source and adapter apps

Use `catalog: {source: endpoint, path: /access-catalog}` to read a catalog from the service through the existing proxy and ACL. The gateway accepts only app-relative paths, bounds and validates the JSON, and never saves the suggestions as policy.

`amoeba-db` derives metadata from approved definitions and requires a gateway-signed admin identity ([[database#Access catalog endpoint]]). The service needs a gateway rule for `GET access-catalog` granted to `admin`. Endpoint reads can wake the service and are refreshed on demand to avoid serving another caller's response or stale definitions.

### Resources are found, actions often are not

Introspection usually lists resources but not every action; Odoo's `ir.model` lists models, not methods like `action_confirm`. Standard actions come from templates; others are added per resource in the manifest or typed in the editor.

The editor therefore always allows custom actions, because no source is complete.

## Templated operations

A `path` rule can use named captures in its operation, so one rule can cover many concrete model and method combinations.

```yaml
operation_rules:
  - { operation: "{model}.{method}", match_type: path, path: "json/2/{model}/{method}", values: [POST] }
```

[[src/routing/operation.rs#resolve_operation]] expands only a matching rule. Validation rejects missing or duplicate capture names, and a matched rule with unsafe path values fails closed instead of falling through to a broader grant. Literal rules retain first-match behavior.

## Body matchers per protocol

Path rules cover REST and Odoo 19 JSON-2. Protocols that put the target in the body need a matcher written once per protocol: MCP has one already; JSON-RPC (older Odoo) and GraphQL do not.

## External services

An external service points at an HTTPS API Amoeba does not run. It has no workload, Docker driver, capacity check, wake, or idle stop.

Admins can register a private service through `POST /admin/services/external` with `name`, `external: {url, credentials}`, and an optional `catalog`. The API checks the destination before saving, then the proxy uses the [[security#URL guard]] on each connection with pinned DNS and no redirects, proxy settings, or WebSocket upgrades. Gateway identity headers and client credentials are not forwarded. URL-only services bypass managed-workload host resolution; an absent role credential or secret rejects the proxy call before an outbound connection.

## Per-role upstream credentials

External services can map roles to separate bearer secrets, so each role acts under its own upstream identity and its permissions remain subject to the upstream.

`external.credentials` is an ordered list of `{role, secret}` entries; each secret refers to a local key in that service's existing secret directory. The first matching role wins; a configured map never falls back to anonymous access when no role or secret is available. Managed workloads still use [[gateway#Upstream credentials]].

### Credential selection and header isolation

The external proxy uses the first configured matching role and carries only its own bearer credential. A request-builder test verifies that caller authorization, identity headers, cookies, and request IDs are excluded without sending the request.
## Tools from the catalog

An approved, granted HTTP catalog action with one method and a concrete or named path can appear on `/mcp` and in the existing hub index.

Non-MCP services without a catalog keep the generic HTTP tool ([[gateway#Installed-service MCP]]). Native MCP apps retain their existing discovery, approval and routing.

### Naming and listing

A tool is named `<service>__<resource>_<action>` with dots as underscores, e.g. `odoo__sale_order_write`. A caller is listed only the actions their roles grant, by the same check as the call.

Description and input schema come from the catalog action. Arguments have an optional `body` (or `query` for GET/HEAD) and a `path` object when named segments are required. Name collisions are omitted rather than sending a caller to the wrong action.

### Calls go through the proxy

A generated tool resolves to its action's `match` (path with captures filled, method) and is sent through [[src/routing/proxy.rs#proxy_handler]], like the hub's `call_tool`.

So operation rules, permissions, per-role upstream credentials, rate limits, the flow guard and the usage log apply unchanged. For Odoo the call runs as the role's integration user, and Odoo's record rules still pick the rows.

### Hub index

Generated tools are added to the hub's tool index when the catalog is refreshed, so a hub search finds them without waking anything; an external service has nothing to wake.

Catalog text is untrusted like MCP tool text: after refresh, a changed description, schema or route needs approval again. Settings shows the action definitions and the explicit approval action. The approval endpoint compares the reviewed revision, and listing and calls enforce existing pins and grants ([[gateway#Installed-service MCP#Only approved tools are listed]]).

## Console flow

All in the console, nothing deployed: Connect existing service → pick a template (Odoo, OpenAPI, Custom) → URL and one key per role → Test → grant in the grid → Save.

1. Connect existing service, separate from Deploy. Templates are library entries with `catalog` pre-filled.
2. URL and credentials; keys are stored as secrets like the deploy form does ([[secrets#Console deploy]]).
3. Test runs the catalog source and shows what it found, or the upstream's error.
4. A grid of roles or tokens × resources × actions, with search and custom actions.
5. Save writes `operation_rules`, `permissions` and the credential map; the gateway reloads them.

A Custom template exposes the `query` fields with a Preview button, for an IT admin defining a new API without code.

### Editing access

In installed-service Settings, choose a role or scoped token role, search actions, select grants, and click Save access. Custom operations remain available. The grid edits private services with a single permission map.

The grid keeps role and search controls above the Resource, Action, and Grant columns. The Grant column reflects the selected role, while Save access keeps policy changes separate from runtime settings.

The admin-only `PATCH /admin/services/<name>/catalog` checks current suggestions and the expected roles before saving. It preserves unrelated rules and grants, rejects ambiguous or overlapping rules, and stores new rules alongside the existing permission settings. Revoking the last grant keeps the rule to prevent a fall-through to a broader default permission. Existing per-org policies continue to use the policy API.

#### Select many and copy a role

**Select all shown** and **Clear all shown** act on the rows that match the search, for the selected role. **Copy from role** adds another role's grants on the open service.

All three only change pending edits; nothing is sent until Save access. [[web/src/lib/catalogEdits.ts#selectShown]] skips refused suggestions and Existing access rows, which can hold admin permissions such as `skills.admin`, so each of those needs its own tick; the grid says so. [[web/src/lib/catalogEdits.ts#clearShown]] includes Existing access, so an admin never believes access is gone while a tick remains. [[web/src/lib/catalogEdits.ts#copyRole]] copies what the grid shows for the source role, saved or pending, on every row whatever the search. It never removes a grant and never copies [[access-catalog#Per-role upstream credentials]].

Above Save, [[web/src/lib/catalogEdits.ts#summarizeEdits]] counts the pending changes by role, direction and kind, such as `staff: grant 12 read, 1 add; remove 2 read`. The kind is what the catalog declares; MCP tools are always `other`.

#### Current grants

The grid opens only after it has read the service's current grants from the gateway, so it never edits or copies what was stored before the last Save.

[[web/src/components/ServiceSettingsModal.tsx#ServiceSettingsModal]] reads them with [[web/src/api/client.ts#AmoebaApiClient#getApp]] each time Settings opens, because the list behind it reloads a moment after a Save. Until they arrive there is no grid, so nothing can be selected, copied or saved. If they cannot be read it says so and offers **Try again**; it never falls back to the older grants.

#### Refused suggestions

A suggestion that cannot be granted as offered is listed in `invalid` with its operation, methods, path and reason, and is shown without a checkbox.

[[src/config/access_catalog.rs#catalog_diagnostics]] refuses a path-bound action named after a method-wide operation (`read`, `add`, `update`, `delete`) or a `tool:` name, and every action of an operation bound to more than one path or method set: one permission would otherwise look granted on paths it does not cover. Actions sharing an operation without a matcher, or with the same matcher, stay valid, and unrelated suggestions stay usable. Save refuses a refused suggestion with 400 and writes nothing. A stored permission whose only suggestion is refused stays editable as Existing access ([[web/src/lib/catalogEdits.ts#catalogRows]]). Refused actions are never catalog tools: the catalog read and the tool approval both use [[src/routing/catalog_mcp.rs#eligible_definitions]], so the revision shown is the one approval checks. The `suggestion` field is an example name for a custom action and is never applied. Stored rules and permissions are never renamed: a changed or removed upstream `operationId` only changes what is suggested.

#### Editor limits

Save access sends 1 to 128 edits in one request, matching the gateway's limit; above that the grid explains the limit and keeps Save disabled.

[[web/src/lib/catalogEdits.ts#catalogSaveBlock]] decides this. Edits are never split across requests, so one Save stays all or nothing.

## Odoo template

The bundled `library/odoo-json2.template.json` targets Odoo 19 JSON-2. It discovers models via `ir.model.search_read` and supplies typed `search_read`, `create`, `write`, and `unlink` actions.

In **Connect service**, select Odoo, OpenAPI, or Custom query. Preview accepts sample JSON and makes no network request. Connecting writes the configured service and its role keys to the service secret store; it grants only admin catalog discovery. **Test catalog** in Settings reads the registered source. The instance's Odoo account still decides which models and records each role can access.

## Build order

Each step is usable alone, and Odoo comes last because it is only a template once the rest exists.

1. Implemented: catalog shape, `GET /admin/services/<name>/catalog` with caching, and the `static` source.
2. Implemented: `endpoint` source, served by `amoeba-db`.
3. Implemented: grid editor in installed-service Settings for private services with a single permission map.
4. Implemented: `mcp` source over `tool:<name>`.
5. Implemented: templated operations.
6. Implemented: guarded external services and per-role bearer credentials (configuration and admin API).
7. Implemented: Query and OpenAPI sources with Test and fixture Preview.
8. Implemented: typed HTTP catalog tools on `/mcp` and in the hub index.
9. Implemented: Odoo 19 JSON-2 template with input schemas for the standard methods.

Out of Amoeba's scope: business-language policies and approvals (AptiWise), and an Odoo module showing agent access per model.
