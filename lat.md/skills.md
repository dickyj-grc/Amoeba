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

## Sandboxed scripts

`sandbox` skills have scripts Amoeba runs itself, such as extracting data from text or cleaning a CSV, so it can truthfully record "ok" and "failed" ([[services/amoeba-skills/src/run.rs]]). This is the service side; the isolated runner is gateway work still to do.

A script qualifies when it works only on its input, asks no questions, needs nothing from the user's computer, and its packages are in the approved image. Sandboxing is set per script: when publishing a `sandbox` skill, the admin approves each script's runtime (`python` or `node`), input schema, `timeout_seconds` (up to 300) and `memory_mb` (64 to 2048) ([[services/amoeba-skills/src/run.rs#validate_scripts]]). Values from the author are only suggestions.

Each approved script is its own catalog action and hub tool, `amoeba-skills__<name>_run-<file stem>`, granted apart from reading the skill. Its description carries a hash of the script and its settings, so changing either needs approval again.

`POST /skills/<name>/run/<action>` takes only JSON input, checked against the approved schema ([[services/amoeba-skills/src/run.rs#check_input]]); the script and its hash come from the live version, never from the caller. Input goes to the script on standard input, never through a shell. The answer has the outcome, exit code, output (cut at 256 KiB) and a shortened error.

### Every run has one record

[[services/amoeba-skills/src/run.rs#RunLog]] writes a "started" line and a finished one per run: user, skill, version, script hash, start, duration, exit code and outcome (`ok`, `failed`, `timed_out`, `out_of_memory`, `refused`). No input, output or error text.

On start, a run that never finished, because the service or gateway stopped, is closed as `failed` with a note, so every run has exactly one outcome. "OK" means the script finished without an error, not that its answer is right. `GET /runs` lists them for admins.

### Isolation is the gateway's job

The service calls a [[services/amoeba-skills/src/run.rs#Runner]] and never gets the Docker socket. Until the gateway offers a run-once container, no runner is set, so publishing a `sandbox` skill and running scripts are refused.

The runner to build in the container driver: a new container per run (one run never sees another's files, memory or processes), no network, no root, no capabilities, read-only root, process and memory limits, no secrets, data folders or `skills.git`, a 64 MB `noexec` `/tmp`, the whole run stopped at the timeout with its children, and limits on runs at once per user and in total. It needs a pinned Python and Node image with a short approved package list, and no installs at run time. The library's Piston app is not an option: it needs a privileged container.

Open: files. v1 is JSON and text only. PDF and spreadsheet input needs a short-lived upload link tied to the user, tested before PDF skills are promised.
