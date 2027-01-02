# A company skill library, with review and access per role

A support agent writes an AI skill: how the shop answers refund requests. An admin reviews and publishes it, and grants it to support only. From then on a support agent's AI client finds and loads the skill, for a colleague in finance it does not exist, and each read is on the Activity page.

The commands take about a minute, plus your reading. The shop and its people are made up.

**You need** Docker with Compose, `git`, `curl`, `jq`, `zip` and `openssl`, on Linux, macOS or WSL. Port 8080 and the container name `amoeba` must be free: use a machine without an Amoeba quick start. Run every step in the same terminal.

## 1. Get the files

```bash
git clone --depth 1 https://github.com/dickyj-grc/Amoeba.git
cd Amoeba
```

## 2. Start Amoeba

The first command makes random passwords. The second starts the quick start with [`compose.override.yml`](compose.override.yml) on top, which adds a [`config.toml`](config.toml) that turns on the ledger behind the Activity page.

```bash
RECIPE=examples/recipes/skill-library
(umask 077 && cat > "$RECIPE/.env" <<EOF
AMOEBA_LOCAL_JWT_SECRET=$(openssl rand -hex 32)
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

## 4. Install the skill library

[`amoeba-skills`](../../app-packages/amoeba-skills) keeps the skills and their history in a Git repository of its own. Out of the box only admins may propose a skill. `sed` adds the role `support`.

```bash
WORK=$(mktemp -d)
cp -R examples/app-packages/amoeba-skills/seed "$WORK/seed"
sed 's/^  skill.propose: \[admin\]$/  skill.propose: [admin, support]/' \
  examples/app-packages/amoeba-skills/amoeba.yaml > "$WORK/amoeba.yaml"
(cd "$WORK" && zip -qr amoeba-skills.zip amoeba.yaml seed)

curl -fsS "$URL/admin/apps" -H "Authorization: Bearer $ADMIN" \
  -F "package=@$WORK/amoeba-skills.zip" | jq -r .state.state

until curl -fsS "$URL/admin/apps/amoeba-skills" -H "Authorization: Bearer $ADMIN" \
  | jq -e '.state.state == "ready"' > /dev/null; do sleep 2; done
```

```text
installed
```

The last command waits until the app is ready, usually a few seconds. If it goes on for minutes, stop it and read `docker logs amoeba`.

## 5. Add the people

Sari works in support, Hadi in finance. Each gets a **Use apps** token for their agent, which carries its owner's roles and never opens the admin API.

```bash
add_user() {
  curl -fsS -o /dev/null -w "$1: %{http_code}\n" "$URL/admin/users" \
    -H "Authorization: Bearer $ADMIN" -H "Content-Type: application/json" \
    -d "{\"username\": \"$1\", \"password\": \"$RECIPE_USER_PASSWORD\", \"roles\": [\"$2\"], \"org_id\": \"default\"}"
}
agent_token() {
  curl -fsS "$URL/auth/mcp-token" -H "Content-Type: application/json" \
    -H "Authorization: Bearer $(sign_in "$1" "$RECIPE_USER_PASSWORD")" \
    -d '{"kind": "use", "ttl_seconds": 86400, "label": "recipe"}' | jq -r .token
}
add_user sari support
add_user hadi finance
SARI=$(agent_token sari)
HADI=$(agent_token hadi)
```

```text
sari: 201
hadi: 201
```

## 6. Propose a skill, review it and publish it

Sari proposes [`refund-reply/SKILL.md`](refund-reply/SKILL.md). It is a draft that only Sari and the admins can see. Sari then tries to publish it too, which is refused.

```bash
SKILLS="$URL/v1/amoeba-skills"
DRAFT=$(jq -n --rawfile text "$RECIPE/refund-reply/SKILL.md" \
    '{name: "refund-reply", message: "How we answer refunds", files: [{path: "SKILL.md", content: $text}]}' \
  | curl -fsS "$SKILLS/proposals" -H "Authorization: Bearer $SARI" \
      -H "Content-Type: application/json" -d @- | jq -r .proposal.id)

publish() {
  curl -sS -o /dev/null -w "$1: %{http_code}\n" "$SKILLS/proposals/$DRAFT/publish" \
    -H "Authorization: Bearer $2" -H "Content-Type: application/json" -d '{"runs": "chat"}'
}
publish sari "$SARI"

curl -fsS "$SKILLS/proposals/$DRAFT" -H "Authorization: Bearer $ADMIN" \
  | jq -c '{author: .proposal.author, files: [.changes[].path], scripts, warnings}'
publish admin "$ADMIN"
```

```text
sari: 403
{"author":"sari","files":["SKILL.md"],"scripts":[],"warnings":[]}
admin: 200
```

The third command is the admin's review. It also returns the full text. `warnings` lists instructions to read twice, such as running a download or hiding something from the user; publishing a skill that has any needs an extra confirmation.

## 7. Grant it to support

A published skill is still invisible. The admin grants it to a role and approves its tool. The approval holds for this exact text: after an edit the skill is hidden from agents until an admin approves it again.

```bash
CATALOG="$URL/admin/services/amoeba-skills/catalog"
GRANT=$(curl -fsS "$CATALOG" -H "Authorization: Bearer $ADMIN" \
  | jq '[.resources[] | select(.id == "refund-reply")
      | {resource: .id, action: .actions[0], expected_roles: [], roles: ["support"]}]')
curl -fsS -X PATCH "$CATALOG" -H "Authorization: Bearer $ADMIN" \
  -H "Content-Type: application/json" -d "$GRANT"

REVIEW=$(curl -fsS "$CATALOG" -H "Authorization: Bearer $ADMIN" | jq -r .mcp_review)
curl -fsS -X POST "$URL/admin/apps/amoeba-skills/tools/approve" \
  -H "Authorization: Bearer $ADMIN" -H "x-amoeba-catalog-review: $REVIEW" \
  | jq -r '.approved[] | select(startswith("refund"))'
```

```text
refund-reply_read
```

## 8. Use it as each role

`hub` does what an AI client does, on the one URL that everyone uses. Each person searches for a tool, lists their skills and reads this one. Listing and reading use the MCP Skills extension (SEP-2640).

```bash
hub() {
  curl -fsS "$URL/mcp/hub" -H "Authorization: Bearer $1" \
    -H "Content-Type: application/json" -H "Accept: application/json, text/event-stream" \
    -d "{\"jsonrpc\": \"2.0\", \"id\": 1, \"method\": \"$2\", \"params\": $3}"
}
try_skill() {
  hub "$1" tools/call '{"name": "search_tools", "arguments": {"query": "customer wants money back"}}' \
    | jq -r '.result.content[0].text' | cut -d: -f1
  hub "$1" skills/list '{}' | jq -c '[.result.skills[].uri]'
  hub "$1" resources/read '{"uri": "skill://refund-reply/SKILL.md"}' \
    | jq -r '.error.message // .result.contents[0].text' | grep . | tail -n 4
}
echo "Sari:" && try_skill "$SARI"
echo "Hadi:" && try_skill "$HADI"
```

```text
Sari:
amoeba-skills / refund-reply_read
["skill://refund-reply/SKILL.md"]
1. Look for the order date. Ask for it if the customer did not give it.
2. Up to 30 days after the order: say yes, and that the money arrives within 5 working days.
3. After 30 days: say no, and offer a voucher of 10% instead.
4. Never promise an exact day, and never ask for a card number.
Hadi:
No tools you may use match that.
[]
Unknown resource: skill://refund-reply/SKILL.md
```

Hadi gets the same error as for a skill that does not exist.

This Claude Code section is optional. **With Claude Code**, connect as Sari and ask "A customer wants their money back for an order from last week. Use our company skill to draft the reply":

```sh
claude mcp add --transport http amoeba-sari "$URL/mcp/hub" --header "Authorization: Bearer $SARI"
```

Clients without the Skills extension use the tool `refund-reply_read` instead.

## 9. See it on the Activity page

Open <http://localhost:8080>, sign in as `admin` with the password that `docker exec amoeba cat /etc/amoeba/admin-password` prints, and open **Activity**. Type `amoeba-skills` under **App** and choose **Apply**:

![The Activity page with the proposal, the refused publish and the reads](activity.png)

The same from the command line, newest first:

```bash
curl -fsS "$URL/admin/activity/requests?app=amoeba-skills" -H "Authorization: Bearer $ADMIN" \
  | jq -r '.items[] | select(.sub != "admin") | "\(.sub) \(.operation): \(.outcome)"'
```

```text
sari skill.refund-reply.read: ok
sari skill.refund-reply.read: ok
sari skills.admin: rejected
sari skill.propose: ok
```

Two reads, because listing a skill also reads its files' sizes and digests. A read means the skill was fetched; Amoeba does not see what the AI client did with it.

## 10. Clean up

This removes the app, the gateway and all their data, the skills included.

```bash
curl -fsS -X DELETE "$URL/admin/apps/amoeba-skills" -H "Authorization: Bearer $ADMIN"
docker compose -p amoeba-recipe -f docker-compose.quickstart.yml \
  -f "$RECIPE/compose.override.yml" down -v
rm -r "$WORK" "$RECIPE/.env"
```

If you connected Claude Code, also run `claude mcp remove amoeba-sari`.

## Use it with your own skills

- Replace the folders in `seed` before you install: they are published once, when the library is created. Nobody sees them until you grant them.
- Admins can also [import skills from a Git repository](../../../docs/skills.md#importing-skills-from-git), pinned to a commit.
- Read [Malicious AI skills and what stops them](../../../docs/malicious-agent-skills.md) before you publish a skill from outside.
- For people outside this machine, put Amoeba [on a domain with HTTPS](../../../docs/install.md#on-a-public-domain-with-https).
