# MCP conformance

CI runs the official [MCP conformance suite](https://github.com/modelcontextprotocol/conformance) against the gateway's two MCP servers, `POST /mcp` and `/mcp/hub`, on every pull request ([workflow](../.github/workflows/conformance.yml)). Results and what they mean: [docs/compatibility.md](../docs/compatibility.md).

Both revisions are blocking, each with its own baseline of the failures we checked and expect: [`baseline-2025-11-25.yml`](baseline-2025-11-25.yml) and [`baseline-2026-07-28.yml`](baseline-2026-07-28.yml). A new failure fails the run, and so does a baseline entry that starts passing (delete it then).

- **2025-11-25** is the handshake revision: `initialize`, then requests.
- **2026-07-28** is stateless: no handshake, `_meta` on every request, `server/discover`. The endpoints answer both, chosen per request (see `src/routing/mcp_protocol.rs`).

The suite has no option for auth headers, so a small proxy ([`auth-proxy.mjs`](../scripts/conformance/auth-proxy.mjs)) adds `Authorization: Bearer <token>` and passes everything else through unchanged.

## Run it locally

Needs cargo, Node 22, curl and openssl. No Docker.

```bash
cargo build --bin amoeba --bin amoeba-admin

# Gateway on 127.0.0.1:18064 with an empty catalog and one user; token in /tmp/amoeba-conf/token.
scripts/conformance/start-gateway.sh target/debug /tmp/amoeba-conf

# Proxy on 127.0.0.1:18065 that adds the token.
node scripts/conformance/auth-proxy.mjs 18065 http://127.0.0.1:18064 /tmp/amoeba-conf/token &

# Both endpoints, one revision each. Results go to conformance-results/<revision>/.
scripts/conformance/suite.sh 2025-11-25 http://127.0.0.1:18065 conformance-results conformance/baseline-2025-11-25.yml
scripts/conformance/suite.sh 2026-07-28 http://127.0.0.1:18065 conformance-results conformance/baseline-2026-07-28.yml

# The Markdown summary CI shows.
node scripts/conformance/summarize.mjs conformance-results \
  conformance/baseline-2025-11-25.yml conformance/baseline-2026-07-28.yml

# Stop both.
kill %1 "$(cat /tmp/amoeba-conf/amoeba.pid)"
```

One scenario against one endpoint:

```bash
npx @modelcontextprotocol/conformance@0.2.0-alpha.12 server \
  --url http://127.0.0.1:18065/mcp/hub --requirements 2025-11-25 --scenario tools-list --verbose
```

A 2026-07-28 request by hand needs the `_meta` fields and the mirrored headers:

```bash
curl -s http://127.0.0.1:18065/mcp/hub -H 'content-type: application/json' \
  -H 'MCP-Protocol-Version: 2026-07-28' -H 'Mcp-Method: server/discover' \
  -d '{"jsonrpc":"2.0","id":1,"method":"server/discover","params":{"_meta":{
    "io.modelcontextprotocol/protocolVersion":"2026-07-28",
    "io.modelcontextprotocol/clientCapabilities":{}}}}'
```

`suite.sh` pins the suite version; set `CONFORMANCE_VERSION` to try another. The workflow sets it too.

## Skills extension

The official suite does not cover the MCP Skills extension (SEP-2640) yet. [`skills/check_skills.py`](skills/check_skills.py) acts as a Skills-capable client against one endpoint: it lists, gets and reads every skill file, verifies digests, sizes and frontmatter, and checks that a skill the caller may not read is absent and errors like an unknown one. `cargo test --test skills_mcp` runs it against `/mcp` and `/mcp/hub` of an in-process gateway. Against a real gateway with amoeba-skills installed:

```bash
python3 conformance/skills/check_skills.py --endpoint https://amoeba.example.com/mcp/hub \
  --token-file reader.token --hidden skill://some-ungranted-skill/SKILL.md
```

