---
title: Database service
description: amoeba-db: approved queries and table access to PostgreSQL, guardrails, and column masking per role.
---

# Database service

The database is the system agents most often need and the one a security team is least willing to open. The usual choices are to hand a service the database password, or to write and review a new API for every question someone wants to ask.

The database service (`amoeba-db`, in `services/amoeba-db/`) is a third option: one generic, reviewed service holds the connection, and everything callers can do is an **approved definition**, either a named query or a table opened for specific operations. No caller ever sends SQL, and no other service ever holds the password. It supports PostgreSQL.

## How it works

```
agent ──► Amoeba ──► database service ──► PostgreSQL
           │              │
           │              ├─ runs only approved definitions, with bound parameters
           │              ├─ applies the column policy for the caller's roles
           │              └─ scopes rows to the caller's organization
           └─ checks the caller's roles for this table or query
```

- **Definitions are data, not code.** They are a JSON document (`DB_DEFINITIONS_FILE`, re-read when it changes, or `DB_DEFINITIONS`). The service binary is reviewed once; each definition is a few lines that a data owner can approve. An invalid edit is logged and the previous definitions stay in force.
- **One service per database credential, not per query.** Separate databases get separate services, so a fault in one cannot reach another's connection.
- **It scales to zero** like any other Amoeba service.
- **It is an installable app package** (image `ghcr.io/dickyj-grc/amoeba-db`), not part of the gateway binary.

## Routes

```
GET    /v1/<db>/tables/loans?status=overdue    select (equality filters, limit, offset)
GET    /v1/<db>/tables/loans/42                select one by key
POST   /v1/<db>/tables/loans                   insert   (JSON body)
PATCH  /v1/<db>/tables/loans/42                update   (JSON body)
DELETE /v1/<db>/tables/loans/42                delete

POST   /v1/<db>/queries/overdue-loans          run a named query (JSON parameters)
POST   /v1/<db>/mcp                            MCP: the definitions above as tools
```

For plain table access nobody writes SQL: you open a table for the operations you want and the service generates the statements. Named queries cover reports and joins. Every definition the caller's roles may use is also an MCP tool (`query_<name>`, `<table>_list`, `_get`, `_insert`, `_update`, `_delete`), so an agent sees only the tools it may use.

## Definitions

```json
{
  "schema": "public",
  "statement_timeout_ms": 5000,
  "tables": {
    "customers": {
      "key": "id",
      "org_column": "org_id",
      "operations": { "select": ["cs_agent", "compliance"], "update": ["compliance"] },
      "columns": {
        "id":      { "default": "show" },
        "name":    { "default": "show" },
        "nik":     { "mask": ["cs_agent"], "show": ["compliance"] },
        "balance": { "show": ["compliance"] }
      }
    }
  },
  "queries": {
    "overdue-loans": {
      "mode": "read",
      "sql": "SELECT id, branch, amount, due_date FROM loans WHERE status = 'overdue' AND branch = $1",
      "params": [{ "name": "branch", "type": "text" }],
      "row_limit": 500,
      "roles": ["analyst"],
      "columns": { "id": { "default": "show" }, "branch": { "default": "show" }, "amount": { "mask": ["analyst"], "show": ["finance"] }, "due_date": { "default": "show" } }
    }
  }
}
```

```bash
curl -X POST https://gateway.example.com/v1/finance-db/queries/overdue-loans \
  -H "Authorization: Bearer $TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"branch": "JKT-01"}'
```

- **Tables:** `operations` maps each opened operation to roles (`"*"` means any caller). `key` addresses one row. `row_limit` caps a select (default 500), and `write_row_limit` caps an update or delete (default 1). `org_column` limits rows to the caller's organization: reads filter on it, inserts fill it in, and nobody can set it.
- **Queries:** `mode` is `read` or `write`. `params` (`text`, `integer`, `number` or `boolean`) bind to `$1..$n` in order and arrive as text, so cast where you need another type (`$1::int`). A read query must list its output `columns`, since columns are closed unless listed. A write query returns `rows_affected`.
- **Validation at load:** names must be lowercase identifiers, placeholders must match the declared params, and unknown fields are rejected.

## Guardrails

| Guardrail | What it prevents |
|---|---|
| Callers send a name and values, never SQL; values are always bound parameters | SQL injection |
| Read definitions run in a `READ ONLY` transaction, on `DATABASE_URL_READ` if set | A "read" that writes |
| Writes use `DATABASE_URL_WRITE` if set, so that account can have rights only on writable tables | Writes outside the approved tables |
| Row limit on every definition; a write that touches more rows than its limit is rolled back (409) | Bulk reads, and an update meant for one row that matches thousands |
| `statement_timeout` per transaction (504 when exceeded) | A query that ties up the database |
| The caller's organization, from the verified token, is set as `app.org` for `org_column` filters and row-level security policies | One tenant reading or writing another tenant's rows |
| Tables and columns are closed until explicitly opened | A new column becoming visible by accident |
| One audit record per call (log target `amoeba_db_audit`): user, org, roles, definition, parameters, rows, status | Untraceable access |

Values written to a table are left out of the audit record (only their column names are kept), since those are often the sensitive part.

## Column policy: show, mask, or hide per role

Access to an endpoint and access to a column are separate decisions. The gateway decides whether a caller may use `tables/customers` at all; the database service decides which columns that caller gets back.

With the [definitions above](#definitions), a `cs_agent` calling `GET /v1/finance-db/tables/customers/1` gets `id`, `name`, and `nik` as `************8901`. A `compliance` caller using the same URL gets every column. Masking is applied in the SQL the service generates (all but the last four characters are starred), so a value the caller is not entitled to never leaves the database.

- The default is `hide`.
- When a caller has several roles, the most permissive one applies.
- Writes may name only columns the caller sees in full.
- Filters are allowed only on columns the caller sees in full, since filtering on a masked column would reveal it one guess at a time.

## Installing it

`examples/app-packages/finance-db` is a working package with demo data (`demo.sql`). To try it from start to finish, database included, follow the [PostgreSQL recipe](https://github.com/dickyj-grc/Amoeba/tree/main/examples/recipes/postgres-masking). What the package sets up:

- **Connection string:** a secret, `DATABASE_URL`, so only the database service's container receives it.
- **Definitions:** shipped in the package as `defs/definitions.json` and kept by Amoeba as an [app file](manifest.md#files). Edit it before you zip the package, or change it later without a reinstall: `PUT /admin/apps/finance-db/files/defs/definitions.json`.
- **Gateway access rules:** `operation_rules` give each table and query its own operation name, and `permissions` map those names to roles:

```yaml
operation_rules:
  - { operation: customers.read,  match_type: path, path: "tables/customers/**", values: [GET] }
  - { operation: customers.write, match_type: path, path: "tables/customers/**", values: [POST, PATCH, DELETE] }
  - { operation: reports.run,     match_type: path, path: "queries/**",          values: [POST] }
  - { operation: mcp,             match_type: path, path: mcp,                   values: [POST] }
permissions:
  customers.read:  [cs_agent, compliance]
  customers.write: [compliance]
  reports.run:     [analyst, compliance]
  mcp:             [analyst, cs_agent, compliance]
```

```bash
cd examples/app-packages/finance-db && zip -r /tmp/finance-db.zip amoeba.yaml defs && cd -
curl -X POST http://localhost:8080/admin/apps \
  -H "Authorization: Bearer $ADMIN_JWT" \
  -F package=@/tmp/finance-db.zip \
  -F 'values={"secrets":{"DATABASE_URL":"postgres://reader:...@db-host:5432/finance"}}'
```

The service reads the caller's verified identity from `x-amoeba-user`, `x-amoeba-org`, and `x-amoeba-roles`, which the gateway sets from the token and a client cannot forge. Keep the service reachable only through the gateway: a request without those headers has no roles.

**Current limits:** PostgreSQL only; connections are unencrypted (no TLS to the database yet), so keep the database on a private network; filters are equality only.
