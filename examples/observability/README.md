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
bearer_token = "..."           # required beyond loopback; at least 16 characters
```

The gateway reads these variables only when it has no `config.toml`. If yours has one, they are ignored and `/metrics` stays off: put the table in that file instead, with `bind_addr = "0.0.0.0:9464"` and the value of `AMOEBA_METRICS_TOKEN` as `bearer_token`.

Prometheus has no login, so it runs on a network of its own, `observability`, which only the gateway and Grafana join: containers on `amoeba-net` cannot reach it directly. Keep app containers off that network, and change Grafana's default password on first start: Grafana is also on `amoeba-net`, and anyone who signs in to it can query Prometheus. The metrics port is not published, but it listens on every network the gateway joins; the token stops other containers from scraping it.

| Metric | Labels |
| --- | --- |
| `mcp_server_operation_duration_seconds` | `mcp_method_name`, `gen_ai_tool_name`, `outcome` |
| `amoeba_requests_total` | `via` (route), `outcome`, `reason` |
| `amoeba_wake_duration_seconds` | `service`, `result` (`ok`, `failed`, `pending`) |
| `amoeba_apps_awake`, `amoeba_apps_installed` | none |
| `amoeba_ledger_queue_depth`, `amoeba_ledger_gaps_total` | none (ledger on only) |

Outcomes are `success`, `tool_error`, `protocol_error`, `gateway_error` and `rejected`, and come from the same request records as the console's Activity page. The totals still differ from Activity's: `/metrics` counts since the gateway started and covers every organisation, requests without a sign-in, and the console's own reads. No label carries a user, organisation, token or argument; a tool name is a label only once an admin approved that tool (else `_unapproved`).
