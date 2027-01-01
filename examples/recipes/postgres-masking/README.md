# An agent reads PostgreSQL, with columns masked per role

Two people ask the same question through the same agent URL. The support agent gets ID numbers masked and no balances, the compliance officer gets everything, and nobody sends SQL or holds the database password. Each call ends up in an audit record and on the Activity page.

The commands take about a minute, plus your reading. All names, numbers and balances are made up.

**You need** Docker with Compose, `git`, `curl`, `jq`, `zip` and `openssl`, on Linux, macOS or WSL. Port 8080 and the container name `amoeba` must be free: use a machine without an Amoeba quick start. Run every step in the same terminal.

## 1. Get the files

```bash
git clone --depth 1 https://github.com/dickyj-grc/Amoeba.git
cd Amoeba
```

## 2. Start Amoeba and a demo database

The first command makes random passwords. The second starts the quick start with [`compose.override.yml`](compose.override.yml) on top: a PostgreSQL with [demo customers](../../app-packages/finance-db/demo.sql), on a network the gateway is not on, and a [`config.toml`](config.toml) that turns on the ledger behind the Activity page.

```bash
RECIPE=examples/recipes/postgres-masking
(umask 077 && cat > "$RECIPE/.env" <<EOF
AMOEBA_LOCAL_JWT_SECRET=$(openssl rand -hex 32)
RECIPE_DB_PASSWORD=$(openssl rand -hex 16)
RECIPE_READER_PASSWORD=$(openssl rand -hex 16)
RECIPE_USER_PASSWORD=$(openssl rand -hex 16)
EOF
)
set -a && . "$RECIPE/.env" && set +a

docker compose -p amoeba-recipe -f docker-compose.quickstart.yml \
  -f "$RECIPE/compose.override.yml" up -d --wait
```

## 3. Sign in as the admin

The first start created `admin` with a random password, kept in the container.

```bash
URL=http://localhost:8080
sign_in() {
  curl -fsS "$URL/auth/login" -H "Content-Type: application/json" \
    -d "{\"username\": \"$1\", \"password\": \"$2\"}" | jq -r .token
}
ADMIN=$(sign_in admin "$(docker exec amoeba cat /etc/amoeba/admin-password)")
```

## 4. Install the database service

[`finance-db`](../../app-packages/finance-db) is the only app that gets the connection string, here for an account that can only read. Its [`definitions.json`](../../app-packages/finance-db/defs/definitions.json) lists the approved tables and queries, and who sees which column. `sed` puts it on the database's network instead of giving it internet access.

```bash
WORK=$(mktemp -d)
cp -R examples/app-packages/finance-db/defs "$WORK/defs"
sed 's/^  egress: true$/  networks: [recipe-postgres]/' \
  examples/app-packages/finance-db/amoeba.yaml > "$WORK/amoeba.yaml"
(cd "$WORK" && zip -qr finance-db.zip amoeba.yaml defs)

DATABASE_URL="postgres://finance_reader:$RECIPE_READER_PASSWORD@bank-db:5432/postgres"
curl -fsS "$URL/admin/apps" -H "Authorization: Bearer $ADMIN" \
  -F "package=@$WORK/finance-db.zip" \
  -F "values={\"secrets\": {\"DATABASE_URL\": \"$DATABASE_URL\"}}" | jq -r .state.state

until curl -fsS "$URL/admin/apps/finance-db" -H "Authorization: Bearer $ADMIN" \
  | jq -e '.state.state == "ready"' > /dev/null; do sleep 2; done
```

```text
installed
```

The last command waits until the app is ready, usually a few seconds. If it goes on for minutes, stop it and read `docker logs amoeba`.

## 5. Add the people

Sari works in support, Hadi in compliance, and Dewi is the bank's admin. All three are in `org_bank_a`, like two of the three demo customers. Dewi is there because an admin sees only the activity of their own organisation, and `admin` is in another one.

```bash
add_user() {
  curl -fsS -o /dev/null -w "$1: %{http_code}\n" "$URL/admin/users" \
    -H "Authorization: Bearer $ADMIN" -H "Content-Type: application/json" \
    -d "{\"username\": \"$1\", \"password\": \"$RECIPE_USER_PASSWORD\", \"roles\": [\"$2\"], \"org_id\": \"org_bank_a\"}"
}
add_user sari cs_agent
add_user hadi compliance
add_user dewi admin
```

```text
sari: 201
hadi: 201
dewi: 201
```

## 6. Ask as each role

An agent gets a **Use apps** token, which carries its owner's roles and never opens the admin API. `ask` does what an AI client does: it calls one tool through the tool hub, `/mcp/hub`.

```bash
agent_token() {
  curl -fsS "$URL/auth/mcp-token" -H "Content-Type: application/json" \
    -H "Authorization: Bearer $(sign_in "$1" "$RECIPE_USER_PASSWORD")" \
    -d '{"kind": "use", "ttl_seconds": 86400, "label": "recipe"}' | jq -r .token
}
ask() {
  curl -fsS "$URL/mcp/hub" -H "Authorization: Bearer $1" \
    -H "Content-Type: application/json" -H "Accept: application/json, text/event-stream" \
    -d "{\"jsonrpc\": \"2.0\", \"id\": 1, \"method\": \"tools/call\", \"params\": {\"name\": \"call_tool\",
         \"arguments\": {\"service\": \"finance-db\", \"tool\": \"$2\", \"arguments\": $3}}}" \
    | jq -r '.result.content[0].text'
}
SARI=$(agent_token sari)
HADI=$(agent_token hadi)

ask "$SARI" customers_list '{}'
ask "$HADI" customers_list '{}'
ask "$SARI" customers_update '{"key": "1", "values": {"name": "Changed"}}'
```

```text
{"rows":[{"id":1,"name":"Ani Wijaya","nik":"************8901"},{"id":2,"name":"Budi Santoso","nik":"************3210"}],"truncated":false}
{"rows":[{"balance":15000000.0,"id":1,"name":"Ani Wijaya","nik":"3174012345678901"},{"balance":2500000.0,"id":2,"name":"Budi Santoso","nik":"3174019876543210"}],"truncated":false}
forbidden: your roles may not update table 'customers'
```

Sari gets the ID number (`nik`) masked and no balance. The masking happens inside PostgreSQL, so the full number never leaves it. The third customer belongs to another bank and is in neither answer.

**With Claude Code**, connect as Sari and ask "List the customers in finance-db with their NIK":

```sh
claude mcp add --transport http amoeba-sari "$URL/mcp/hub" --header "Authorization: Bearer $SARI"
```

## 7. Read the audit record

The database service writes one record per call: who, which definition, how many rows, and the status.

```bash
docker logs finance-db 2>&1 | jq -rR 'fromjson? | select(.target == "amoeba_db_audit")
  | .fields | "\(.user) \(.operation) \(.definition): \(.rows) rows, \(.status)"'
```

```text
sari select tables/customers: 2 rows, 200
hadi select tables/customers: 2 rows, 200
sari update tables/customers: 0 rows, 403
```

## 8. See it on the Activity page

Open <http://localhost:8080>, sign in as `dewi` with the password that `echo "$RECIPE_USER_PASSWORD"` prints, and open **Activity**. Type `finance-db` under **App** and choose **Apply**:

![The Activity page with the three calls: two read, one refused](activity.png)

The same list from the command line, newest first:

```bash
curl -fsS "$URL/admin/activity/requests?app=finance-db" \
  -H "Authorization: Bearer $(sign_in dewi "$RECIPE_USER_PASSWORD")" \
  | jq -r '.items[] | "\(.sub) \(.tools[0]): \(.outcome)"'
```

```text
sari customers_update: mcp_error
hadi customers_list: ok
sari customers_list: ok
```

## 9. Clean up

This removes the app, the gateway, the database and all their data.

```bash
curl -fsS -X DELETE "$URL/admin/apps/finance-db" -H "Authorization: Bearer $ADMIN"
docker compose -p amoeba-recipe -f docker-compose.quickstart.yml \
  -f "$RECIPE/compose.override.yml" down -v
rm -r "$WORK" "$RECIPE/.env"
```

If you connected Claude Code, also run `claude mcp remove amoeba-sari`.

## Use it with your own database

- Edit `definitions.json`: the tables and queries you approve, and `show` or `mask` per role for each column. A column you do not list stays hidden. [Database service](../../../docs/database.md) explains every field.
- Give the service an account with only the rights it needs, as [`reader.sh`](reader.sh) does here.
- Keep the database on a private network: the service does not use TLS to it yet.
- For people outside this machine, put Amoeba [on a domain with HTTPS](../../../docs/install.md#on-a-public-domain-with-https).
