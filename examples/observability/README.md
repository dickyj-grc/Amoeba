# Observability example

Prometheus, Grafana (one dashboard) and Jaeger next to the Compose stack, scraping Amoeba's `/metrics`.

```bash
echo "AMOEBA_METRICS_TOKEN=$(openssl rand -hex 24)" >> .env
docker compose -f docker-compose.yml \
  -f examples/observability/docker-compose.observability.yml up -d
```

- Grafana: <http://localhost:3000> (admin / admin on first start), dashboard *Amoeba / Amoeba overview*
- Prometheus: <http://localhost:9090>
- Jaeger: <http://localhost:16686>, ready for traces; Amoeba does not export them yet

The overlay turns `/metrics` on with `AMOEBA_METRICS_BIND_ADDR` and `AMOEBA_METRICS_BEARER_TOKEN`, the environment form of this `config.toml` table:

```toml
[metrics]
bind_addr = "127.0.0.1:9464"   # its own listener, never the API's
bearer_token = "..."           # optional; at least 16 characters
```

The metrics port is not published; Prometheus reaches it on `amoeba-net` with the token, which keeps app containers on that network out.

| Metric | Labels |
| --- | --- |
| `mcp_server_operation_duration_seconds` | `mcp_method_name`, `gen_ai_tool_name`, `outcome` |
| `amoeba_requests_total` | `via` (route), `outcome`, `reason` |
| `amoeba_wake_duration_seconds` | `service`, `result` (`ok`, `failed`, `pending`) |
| `amoeba_apps_awake`, `amoeba_apps_installed` | none |
| `amoeba_ledger_queue_depth`, `amoeba_ledger_gaps_total` | none (ledger on only) |

Outcomes are `success`, `tool_error`, `protocol_error`, `gateway_error` and `rejected`, and count the same requests as the console's Activity page. No label carries a user, organisation, token or argument; a tool name is a label only once an admin approved that tool (else `_unapproved`).
