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

Each skill is then its own hub tool (`amoeba-skills__<name>_read`), granted per role in the access grid, and the ledger names the skill fetched; one generic `get_skill` tool would hide which skill was used. Without a grant a new skill is invisible.

[[services/amoeba-skills/src/catalog.rs#description]] ends each description with a hash of every file in the skill ([[services/amoeba-skills/src/validate.rs#content_hash]]). Approval pins the description, so any edit needs approval again. Drafts never appear, so a working skill does not vanish from search while a revision waits.

## Required access

Using a skill needs two grants, both checked by the gateway on every call: reading the skill, and each operation its steps call. `requires` lets the console show which are missing before publishing.

`requires` is text from the author, so it never grants anything and the gateway never reads it when authorizing a call. The publish check in the console (granted, missing or unknown per role) and one-step publish with grants are follow-up gateway work; until then an admin grants access in the access grid.

## Imported skills

Admins can import skills from other Git repos, such as `mattpocock/skills`, read-only and pinned to a commit ([[services/amoeba-skills/src/import.rs]]). Staff keep the last published version until an admin publishes a newer one.

`POST /imports/preview` fetches a repo and lists every `SKILL.md` at any depth with its suggested type, scripts and problems; nothing goes live. Skills listed in `.claude-plugin/plugin.json` are preselected. `POST /imports` copies the previewed commit exactly, licence and folder structure included, into `imported/<owner>/<repo>/` and publishes the chosen skills, each with a confirmed type. Amoeba's own values (type, triggers, requires, held) live apart in `amoeba/<owner>/<repo>.yaml` and win over `SKILL.md`.

Each imported skill is its own catalog action and tool, `amoeba-skills__<owner>-<repo>_<name>_read`, so two sources can both have a `tdd` skill. A candidate whose tool name would pass 96 characters is refused. A skill with `disable-model-invocation: true` gets "Use only when the user asks for it." in its description, since hub search does not read that field.

### Links between imported skills

A file argument such as `../to-spec/SKILL.md` resolves inside the same imported repo ([[services/amoeba-skills/src/import.rs#resolve_link]]). A file that belongs to another skill is refused with that skill's tool name, so the gateway checks the caller's access to it.

### Sync and publish

`POST /imports/<id>/sync` fetches the source into `refs/amoeba/upstream/<id>`; the old version stays live. `GET /imports/<id>/pending` is one combined diff per source, and `POST /imports/<id>/publish` publishes some or all skills.

Each pending skill says why it needs review: new skill, `requires` changed, scripts added or changed, suggested type changed, or failing validation. A third-party update is never published automatically. A rolled-back skill is held until an admin publishes with `release: true`; rewritten upstream history needs the same. A skill deleted or renamed upstream is flagged, not removed. If the Git host is down, sync fails and the local copy keeps serving.

### Fetching safely

Fetching runs the `git` command over HTTPS only, with no hooks, submodules, LFS, redirects or prompts. Nothing from the repo is ever run.

[[services/amoeba-skills/src/import.rs#check_url]] refuses user info in the URL and hosts that resolve to internal addresses, unless listed in `SKILLS_GIT_ALLOWED_HOSTS`.

A private repo names an app secret (`token_secret`), never a token. The token reaches `git` through its environment only, so it is never in the URL, the arguments, the stored Git config, logs or errors. Links, oversized repos and fetches over the time limit are refused.

Not built yet: connected mode for the company's own repo (proposals as pull requests), auto-publish, checks on wake, webhooks. The flow guard question is open: sync needs egress, and an app with egress is labelled `untrusted_input` and `sends_out` by default, which could refuse skill reads after a user touched private data. That needs a test on a live gateway, or a separate sync app.
