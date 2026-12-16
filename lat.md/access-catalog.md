# Access catalog

Planned, not built: one generic rule editor that lists what each service offers, so admins grant who × resource × action by picking, not typing operation names.

Status: design only. Today the console's "Who can call it" form edits operation-to-roles as free text ([[web/src/components/SettingsFields.tsx#SettingsFields]]), with no list of what the upstream offers.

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

The request goes out with the service's own upstream credential and through the [[security#URL guard]].

### MCP source

One resource per MCP app, one action per approved tool, with operation `tool:<name>`. It reuses the per-tool permissions that already exist ([[gateway#MCP tools#Per-tool permissions]]); no new matcher is needed.

### Endpoint source and adapter apps

`amoeba-db` should serve its tables × CRUD and named queries this way ([[database#Definitions]]). For APIs too odd for `query` (SOAP, OData `$metadata`, multi-step), an adapter is a small app deployed on Amoeba that serves the catalog shape.

### Resources are found, actions often are not

Introspection usually lists resources but not every action; Odoo's `ir.model` lists models, not methods like `action_confirm`. Standard actions come from templates; others are added per resource in the manifest or typed in the editor.

The editor therefore always allows custom actions, because no source is complete.

## Templated operations

Planned engine change: a `path` rule whose operation uses captures from its pattern, so one rule covers every model and method.

```yaml
operation_rules:
  - { operation: "{model}.{method}", match_type: path, path: "json/2/{model}/{method}", values: [POST] }
```

Without it an Odoo service needs one rule per model and method. Change goes in [[src/routing/operation.rs#resolve_operation]], which would return an owned name; validation rejects a template that names a capture the pattern lacks.

## Body matchers per protocol

Path rules cover REST and Odoo 19 JSON-2. Protocols that put the target in the body need a matcher written once per protocol: MCP has one already; JSON-RPC (older Odoo) and GraphQL do not.

## External services

Planned: a service that points at a URL Amoeba does not run, for SaaS and existing Odoo. Today every service needs a `container` or `stack_spec` ([[src/config/schema.rs#ServiceConfig]]).

An external service has no lifecycle (no deploy, idle stop or capacity check), forwards to `https://` only, and checks its host with the [[security#URL guard]] at save and on each connection. Odoo then is proxy only: Amoeba decides models and methods, Odoo decides rows.

## Per-role upstream credentials

Planned: map a caller's role to its own upstream credential, so each agent role acts as its own Odoo integration user and Odoo's record rules and company limits still apply.

Today `upstream_auth` sends one credential per service ([[gateway#Upstream credentials]]). The extension is a role-to-secret map, first match in a declared order, failing closed when no role matches.

## Tools from the catalog

Planned: each granted resource × action becomes a typed MCP tool on `/mcp` and in the hub index, so one MCP server per user combines Odoo, databases, REST apps and MCP apps.

Today a non-MCP service appears on `/mcp` as one generic HTTP tool ([[gateway#Installed-service MCP]]), and `/mcp/hub` indexes only MCP apps ([[gateway#Zero-idle tool hub]]). For Odoo that means one "call any path" tool: safe, because rules still apply per call, but the model must guess paths and bodies and learns its limits from 403s.

### Naming and listing

A tool is named `<service>__<resource>_<action>` with dots as underscores, e.g. `odoo__sale_order_write`. A caller is listed only the actions their roles grant, by the same check as the call.

Description and input schema come from the catalog action. An action without an `input` gets a free-form object body. The generic HTTP tool stays for services with no catalog.

### Calls go through the proxy

A generated tool resolves to its action's `match` (path with captures filled, method) and is sent through [[src/routing/proxy.rs#proxy_handler]], like the hub's `call_tool`.

So operation rules, permissions, per-role upstream credentials, rate limits, the flow guard and the usage log apply unchanged. For Odoo the call runs as the role's integration user, and Odoo's record rules still pick the rows.

### Hub index

Generated tools are added to the hub's tool index when the catalog is refreshed, so a hub search finds them without waking anything; an external service has nothing to wake.

Catalog text is untrusted like MCP tool text: a changed description or schema needs approval again before it is listed, as with pinned MCP tools ([[gateway#Installed-service MCP#Only approved tools are listed]]).

## Console flow

All in the console, nothing deployed: Connect existing service → pick a template (Odoo, OpenAPI, Custom) → URL and one key per role → Test → grant in the grid → Save.

1. Connect existing service, separate from Deploy. Templates are library entries with `catalog` pre-filled.
2. URL and credentials; keys are stored as secrets like the deploy form does ([[secrets#Console deploy]]).
3. Test runs the catalog source and shows what it found, or the upstream's error.
4. A grid of roles or tokens × resources × actions, with search and custom actions.
5. Save writes `operation_rules`, `permissions` and the credential map; the gateway reloads them.

A Custom template exposes the `query` fields with a Preview button, for an IT admin defining a new API without code.

## Build order

Each step is usable alone, and Odoo comes last because it is only a template once the rest exists.

1. Catalog shape, `GET /admin/services/<name>/catalog` with caching, and the `static` source.
2. `endpoint` source, served by `amoeba-db`.
3. Grid editor in the console, replacing the free-text form when a catalog exists.
4. `mcp` source over `tool:<name>`.
5. Templated operations.
6. External services and per-role credentials.
7. `query` and `openapi` sources, Test and Preview.
8. Tools from the catalog on `/mcp` and in the hub index.
9. Odoo template in `library/`, with input schemas for its standard methods.

Out of Amoeba's scope: business-language policies and approvals (AptiWise), and an Odoo module showing agent access per model.
