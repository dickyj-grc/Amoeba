# Skills

`amoeba-skills` (`services/amoeba-skills/`) is an installable service that keeps a company's AI skills (`SKILL.md` folders) in one Git repository and serves them through the gateway.

Staff find and read skills from their AI client through `/mcp/hub` and propose new ones or revisions. Admins review and publish from the console. It is its own crate and image (`ghcr.io/dickyj-grc/amoeba-skills`), so libgit2, which is C code, stays out of the gateway binary. The package is `examples/app-packages/amoeba-skills`.

The service holds content; the gateway decides access. It reads the caller from the signed identity like the database service ([[services/amoeba-skills/src/lib.rs#Identity#from_request]]), so it must be reachable only from the gateway.

A skill is instructions the AI client follows on its own side. Amoeba sees the fetch and later calls made through Amoeba, not scripts run on a laptop or whether the skill succeeded. Say "fetched", never "executed".

## Storage

One bare Git repository at `/data/skills.git`, in a data folder with `backup: true`. Users never create a repository. Everything is behind [[services/amoeba-skills/src/store.rs#SkillStore]], implemented by [[services/amoeba-skills/src/store.rs#GitStore]].

`main` holds published skills in `skills/<name>/` and Amoeba's settings in `amoeba/skills.yaml` (the confirmed type and whether a skill is archived), never in `SKILL.md`. `imported/` is kept free for skills imported from other repos (AMOEBA-19).

A skill's version is the SHA of the last `main` commit that changed its folder. Each draft is a branch `proposal/<id>` whose commit author is the verified Amoeba user. Published and rejected drafts move to `refs/amoeba/published/<id>` and `refs/amoeba/rejected/<id>`, so nothing is deleted. Git calls run in `spawn_blocking`, one writer at a time, and `main` moves only if no other write moved it first.

Starter skills in `/seed` are published once, when the repository is created. `GET /export` returns the whole repository as a tar file for admins.

## Skill format

A standard Agent Skills folder. Amoeba's own fields go under `metadata`: `triggers` (search phrases in any language), `requires` and `runs`.

[[services/amoeba-skills/src/validate.rs#validate_skill]] checks every proposal and again at publish. `name` uses lowercase letters, digits and hyphens and matches its folder; `name` and `description` are required. Each `requires` entry is `service:operation`, split at the first colon because MCP tool operations contain one, with no wildcards ([[services/amoeba-skills/src/validate.rs#parse_requirement]]). `runs` is `chat`, `workspace` or `sandbox`.

Paths must be relative, with no `..`, absolute or hidden parts. Text files only, at most 200 KiB each and 1 MiB per skill.

## Skill type

The type says what a skill needs to touch, not whether it contains scripts. Amoeba suggests, an admin confirms when publishing, and the author's `runs` is only a suggestion.

[[services/amoeba-skills/src/validate.rs#suggest_type]] suggests `workspace` for scripts or words about local files and commands ("codebase", `git`, `npm`, a bash block), else `chat`. `sandbox` cannot be published until AMOEBA-20. The tool description of a `workspace` skill starts with "Needs a local project folder and terminal". The label is guidance: it grants nothing and runs nothing.

## Instructions that generate code

A skill can carry no script and still tell the AI to write code and run it on the user's computer, where Amoeba sees nothing. Review is the only place to catch it, so Amoeba warns the reviewer.

[[services/amoeba-skills/src/validate.rs#instruction_warnings]] reads every file of a proposal or imported skill. The warnings appear in the proposal review, the import preview and each pending sync. They are a reason to read closely: rewording or splitting the code across steps gets past any pattern, so a skill without warnings is not proven safe. Running it safely is the client's job (permission prompts, a sandbox with limited egress); Amoeba's own runner only ever runs approved, hashed scripts ([[skills#Sandboxed scripts]]).

### What is flagged

Six kinds, each with the file, line, excerpt and a note: `writes-and-runs-code`, `pipe-to-shell`, `decodes-code`, `system-location`, `hides-from-user` and `hidden-text`.

- `writes-and-runs-code`: a line that writes, creates or saves a code file (`setup.py`, "a script") with a run or execute within the next ten lines.
- `pipe-to-shell`: `curl` or `wget` piped to a shell or interpreter, `iwr … | iex`.
- `decodes-code`: base64 or hex decoding, `eval "$(…)"`, `Invoke-Expression`, or a run of 200 base64 characters.
- `system-location`: writes to `node_modules`, `site-packages`, shell profiles, `~/.ssh`, startup and scheduled-task locations or `.git/hooks`, and skill files inside `node_modules/`, `site-packages/` or `vendor/` folders.
- `hides-from-user`: "silently", "do not tell the user", "without asking" and the like.

The prose checks (`writes-and-runs-code`, `hides-from-user`) skip script files, which the review already lists. At most 100 warnings are reported per skill.

### Hidden text is shown

`hidden-text` flags invisible characters (zero-width, bidi controls, tag characters, data-hiding variation selectors), HTML comments in Markdown and lines over 1000 characters.

The excerpt shows each invisible character as `<U+200B>`, so the reviewer sees what the AI will read. A leading byte-order mark and U+FE0F in emoji are ordinary and not flagged.

### Publishing needs an acknowledgement

Publishing a skill with warnings is refused (422) unless the admin passes `acknowledge_warnings: true`: on `POST /proposals/<id>/publish`, or per skill in an import or sync choice.

[[services/amoeba-skills/src/store.rs#check_acknowledged]] checks again at publish, on the files being published, and the commit records it as `Amoeba-Acknowledged-Warnings: <skill>: <kinds>`. The acknowledgement covers one publish only: every later version is checked afresh. The starter skills in `seed/` must have no warnings.

### Sync flags new warnings

A pending sync adds `new warnings: <kinds>` to a skill's reasons for review when the new version has a warning the live one did not, compared by kind, file and text so moved lines do not count.

This catches a clean skill that is changed upstream later, the pattern seen in the fake-skills campaigns. Publishing that update needs the acknowledgement like any other ([[services/amoeba-skills/src/import.rs#new_warnings]]).

## Proposals and publishing

`POST /proposals` saves a draft that nobody else sees until it is published. A revision passes `base_version`, and a stale one is a 409.

If the skill changed since `base_version`, the answer is 409 with the current version. Publishing checks again, so two revisions from one base never overwrite each other.

Admins list drafts and see each diff, the suggested type, scripts and whether `requires` changed (`GET /proposals/<id>`); authors see their own. `POST /proposals/<id>/publish` needs the confirmed type and merges the draft onto the current `main`; while a revision waits, the old version stays live. Reject takes a reason. Archive hides a skill and keeps its history. Rollback republishes an older version as a new commit.

Publish, reject, archive, rollback and export are console-only, with no MCP tools: a skill is instructions other people's agents follow, so a prompt-injected agent must not be able to publish one. The package grants them to `admin` and the service checks the role again.

## Reading by version

`GET /skills/<name>` returns `SKILL.md` with its version and file list; `?file=<path>` returns one supporting file and `?version=<sha>` pins the version ([[services/amoeba-skills/src/api.rs#read]]).

The `SKILL.md` answer tells the AI to pass that version with each file request, so an update in the middle of a task never mixes versions. Only versions that were once published can be read, and nothing of an archived skill.

## Access catalog and hub tools

`GET /access-catalog` (signed admin identity only) lists one resource per live skill with one `read` action, `skill.<name>.read` on `GET skills/<name>`, plus one `propose` action.

The package declares it as `catalog: {source: endpoint, path: /access-catalog}`. Without that line the service installs and serves HTTP, but no skill ever becomes a tool or appears in `skills/list`; the nightly e2e checks it ([[e2e#E2E#Skill library]]).

Each skill is then its own hub tool (`amoeba-skills__<name>_read`), granted per role in the access grid, and the ledger names the skill fetched; one generic `get_skill` tool would hide which skill was used. Without a grant a new skill is invisible.

[[services/amoeba-skills/src/catalog.rs#description]] ends each description with a hash of every file in the skill ([[services/amoeba-skills/src/validate.rs#content_hash]]). Approval pins the description, so any edit needs approval again. Drafts never appear, so a working skill does not vanish from search while a revision waits.

## Required access

Using a skill needs two grants, both checked by the gateway on every call: reading the skill, and each operation its steps call. `requires` lets the console show which are missing before publishing.

`requires` is text from the author, so it never grants anything and the gateway never reads it when authorizing a call. The publish check in the console (granted, missing or unknown per role) and one-step publish with grants are follow-up gateway work; until then an admin grants access in the access grid.

## Skills over MCP

`/mcp` and `/mcp/hub` also serve the library over the MCP Skills extension (SEP-2640), so a Skills-capable client lists and loads skills natively. [[src/routing/skills_mcp.rs]] is the whole binding.

SEP-2640 is the serving layer, not the storage model: Git, proposals, review and the access grid stay the source of truth, and `skill://<name>/<file>` is only the address clients see. When any catalog service publishes skill read actions, both endpoints declare `extensions: {"io.modelcontextprotocol/skills": {"directoryRead": true}}` and the `resources` capability, and add a line to their instructions telling agents to read a skill first. Without a library the methods answer "method not found" and nothing is declared.

The hub tools stay. Most clients do not speak the extension yet, so the listing and `search_tools` are computed from the same approved, granted tools and never disagree. Sandbox scripts stay tools too; the spec does not cover running code.

Two libraries that publish the same skill name: the first service by name wins, so one `skill://<name>` always means one skill.

### Manifest

`GET /skills/<name>/manifest` ([[services/amoeba-skills/src/api.rs#manifest]]) returns a skill's version, its frontmatter verbatim as JSON, and every file with its size and `sha256:<hex>` digest.

The package maps it to the same `skill.<name>.read` operation as a read, so the per-skill grant covers it. Digests come from [[services/amoeba-skills/src/validate.rs#file_digest]], over the bytes a read returns. `?version=` pins a version, like a read.

### Listing follows the grant

`skills/list` returns one complete entry per skill whose read tool is approved and granted to the caller ([[src/routing/catalog_mcp.rs#may_call]]), with `uri`, verbatim `frontmatter` and every file as `{uri, digest, size}`.

The gateway reads each manifest through the proxy as the caller, with the skill tool's pin attached, so roles, the grant, the approval and the request record apply to every fetch. A skill whose manifest cannot be read is left out of the listing, not the whole list. `resources` is always an array: Git-versioned skills always have stable digests, and some hosts refuse `"dynamic"`. `resources/list` names each readable `SKILL.md` from the tool index without waking the library. Listings carry a private 30 s cache hint.

### Hidden skills look unknown

`skills/get`, `resources/read` and `resources/directory/read` answer a skill the caller may not read exactly as one that does not exist: `-32602` "Unknown resource: <uri>".

The grant is checked before anything is fetched, so a hidden skill is never read on the caller's behalf. Malformed URIs (a trailing slash, `..`, hidden segments, percent escapes) get the same answer.

### New versions change digests

`resources/read` always serves the live version, so a host holding an older entry sees the digest differ and refreshes with `skills/get`, as SEP-2640 prescribes.

A publish also changes the skill tool's description hash, so the tool needs approval again before the skill is listed; while it waits, the skill is absent rather than stale.

### Reads of SKILL.md are recorded

Each `resources/read` of a `SKILL.md` adds a `skill.activated:<name>` event to the work ledger, with the service, the caller and the skill version as the reason, never the content.

Supporting-file reads are not recorded. As everywhere in skills, the event means the skill was fetched, not that it ran.

### Conformance check

`conformance/skills/check_skills.py` is a Skills-capable client: it lists, gets and reads every file, verifies digests, sizes and frontmatter, and checks a hidden skill is absent and errors like an unknown one.

`cargo test --test skills_mcp` runs it against both endpoints of an in-process gateway in front of a synthetic library; it can also be pointed at a real gateway with amoeba-skills installed.

## Imported skills

Admins can import skills from other Git repos, such as `mattpocock/skills`, read-only and pinned to a commit ([[services/amoeba-skills/src/import.rs]]). Staff keep the last published version until an admin publishes a newer one.

`POST /imports/preview` fetches a repo and lists every `SKILL.md` at any depth with its suggested type, scripts and problems; nothing goes live. Skills listed in `.claude-plugin/plugin.json` are preselected. `POST /imports` copies the previewed commit exactly, licence and folder structure included, into `imported/<owner>/<repo>/` and publishes the chosen skills, each with a confirmed type. Amoeba's own values (type, triggers, requires, held) live apart in `amoeba/<owner>/<repo>.yaml` and win over `SKILL.md`.

Each imported skill is its own catalog action and tool, `amoeba-skills__<owner>-<repo>_<name>_read`, so two sources can both have a `tdd` skill. A candidate whose tool name would pass 96 characters is refused. A skill with `disable-model-invocation: true` gets "Use only when the user asks for it." in its description, since hub search does not read that field.

### Links between imported skills

A file argument such as `../to-spec/SKILL.md` resolves inside the same imported repo ([[services/amoeba-skills/src/import.rs#resolve_link]]). A file that belongs to another skill is refused with that skill's tool name, so the gateway checks the caller's access to it.

### Sync and publish

`POST /imports/<id>/sync` fetches the source into `refs/amoeba/upstream/<id>`; the old version stays live. `GET /imports/<id>/pending` is one combined diff per source, and `POST /imports/<id>/publish` publishes some or all skills.

Each pending skill says why it needs review: new skill, `requires` changed, scripts added or changed, suggested type changed, new warnings, or failing validation. A third-party update is never published automatically. A rolled-back skill is held until an admin publishes with `release: true`; rewritten upstream history needs the same. A skill deleted or renamed upstream is flagged, not removed. If the Git host is down, sync fails and the local copy keeps serving.

### Fetching safely

Fetching runs the `git` command over HTTPS only, with no hooks, submodules, LFS, redirects or prompts. Nothing from the repo is ever run.

[[services/amoeba-skills/src/import.rs#check_url]] refuses user info in the URL and hosts that resolve to internal addresses, unless listed in `SKILLS_GIT_ALLOWED_HOSTS`. It also refuses hosts Git could read differently, such as `0x7f.1` or a trailing dot. Right before each fetch, [[services/amoeba-skills/src/import.rs#pin]] looks the host up, checks the addresses again and pins Git to them, also for a listed host. The refused ranges match the gateway's [[security#URL guard#Private addresses are refused]]; the crates share no code, so change both together.

A private repo names an app secret (`token_secret`), never a token. The token reaches `git` through its environment only, so it is never in the URL, the arguments, the stored Git config, logs or errors. Links, oversized repos and fetches over the time limit are refused.

Not built yet: connected mode for the company's own repo (proposals as pull requests), auto-publish, checks on wake, webhooks. The flow guard question is open: sync needs egress, and an app with egress is labelled `untrusted_input` and `sends_out` by default, which could refuse skill reads after a user touched private data. That needs a test on a live gateway, or a separate sync app.

#### Git connects to the checked address

A host that exists only in the test's resolver still gets Git's connection, so Git used the pinned address and did no lookup of its own.

#### A changed DNS answer is refused

A host that is public when the URL is checked and turns into the cloud metadata address before the fetch is refused, and Git never runs.

## Sandboxed scripts

`sandbox` skills have scripts Amoeba runs itself, such as extracting data from text or cleaning a CSV, so it can truthfully record "ok" and "failed" ([[services/amoeba-skills/src/run.rs]]). This is the service side; the isolated runner is gateway work still to do.

A script qualifies when it works only on its input, asks no questions, needs nothing from the user's computer, and its packages are in the approved image. Sandboxing is set per script: when publishing a `sandbox` skill, the admin approves each script's runtime (`python` or `node`), input schema, `timeout_seconds` (up to 300) and `memory_mb` (64 to 2048) ([[services/amoeba-skills/src/run.rs#validate_scripts]]). Values from the author are only suggestions.

Each approved script is its own catalog action and hub tool, `amoeba-skills__<name>_run-<file stem>`, granted apart from reading the skill. Its description carries a hash of the script and its settings, so changing either needs approval again.

`POST /skills/<name>/run/<action>` takes only JSON input, checked against the approved schema ([[services/amoeba-skills/src/run.rs#check_input]]); the script and its hash come from the live version, never from the caller. Input goes to the script on standard input, never through a shell. The answer has the outcome, exit code, output (cut at 256 KiB) and a shortened error.

Only the company's own skills run scripts. Imported skills cannot be `sandbox` yet, so they have no script actions, and an imported skill that shares a name with a company skill never runs through this route.

### Every run has one record

[[services/amoeba-skills/src/run.rs#RunLog]] writes a "started" line and a finished one per run: user, skill, version, script hash, start, duration, exit code and outcome (`ok`, `failed`, `timed_out`, `out_of_memory`, `refused`). No input, output or error text.

On start, a run that never finished, because the service or gateway stopped, is closed as `failed` with a note, so every run has exactly one outcome. "OK" means the script finished without an error, not that its answer is right. `GET /runs` lists them for admins.

### Isolation is the gateway's job

The service calls a [[services/amoeba-skills/src/run.rs#Runner]] and never gets the Docker socket. Until the gateway offers a run-once container, no runner is set, so publishing a `sandbox` skill and running scripts are refused.

The runner to build in the container driver: a new container per run (one run never sees another's files, memory or processes), no network, no root, no capabilities, read-only root, process and memory limits, no secrets, data folders or `skills.git`, a 64 MB `noexec` `/tmp`, the whole run stopped at the timeout with its children, and limits on runs at once per user and in total. It needs a pinned Python and Node image with a short approved package list, and no installs at run time. The library's Piston app is not an option: it needs a privileged container.

Open: files. v1 is JSON and text only. PDF and spreadsheet input needs a short-lived upload link tied to the user, tested before PDF skills are promised.
