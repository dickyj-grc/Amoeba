# Contributing to Amoeba

Thanks for helping. This page covers running Amoeba locally, the checks a pull
request must pass, and how pull requests are written and merged.

Questions and ideas go to [GitHub Discussions](https://github.com/dickyj-grc/Amoeba/discussions).
A good first contribution is a new app for the App library:
[docs/library-apps.md](docs/library-apps.md) shows how, in one page.

## Prerequisites

- Rust (stable; the crate uses edition 2024) and `cargo`
- Node.js 22 and npm, for the web console in `web/`
- Docker, for docker mode and for compose apps
- On macOS, optionally Apple's [`container`](https://github.com/apple/container) CLI for native mode
- [`lat`](https://www.npmjs.com/package/lat.md) for the knowledge graph: `npm i -g lat.md`

## Run it locally

`scripts/dev.sh` starts the API on <http://localhost:8064> and the web console on
<http://localhost:3064>. The first run creates `.env` with a random JWT secret, an
empty service catalog and an `admin` user, and prints the admin password.

```bash
scripts/dev.sh               # auto: native on macOS with `container` + cargo, docker elsewhere
scripts/dev.sh --native      # macOS: amoeba runs as a native binary, apps run as Apple container micro-VMs
scripts/dev.sh --docker      # orchestrator in Docker Compose, apps as Docker containers
scripts/dev.sh --docker --build  # docker mode with an image built from this checkout
scripts/dev.sh --down        # stop everything
scripts/dev.sh --help        # all flags
```

Native mode keeps its state in `.dev/native/`, docker mode in `config/`, so the two
never share a catalog. Compose apps (`app.type: compose`) need docker mode.
See `lat.md/dev.md` for the details.

## Checks

Run these before you open a pull request. CI runs formatting, clippy and the
tests on every pull request, into any branch, for the gateway and for each
service crate in `services/`.

```bash
cargo fmt --check             # formatting
cargo clippy --all-targets -- -D warnings
cargo test                    # Rust unit and integration tests
cd web && npm ci && npm test  # web console (vitest)
lat check                     # lat.md links and code refs
```

For a library app, also run the manifest checker and the sandbox run
(`scripts/check-library-app.sh` needs Docker; CI runs it on pull requests that
change `library/`):

```bash
cargo run --bin amoeba-admin -- check-app library/<id>
scripts/check-library-app.sh <id>
```

The database service has its own crate and needs Postgres:

```bash
cd services/amoeba-db
AMOEBA_DB_TEST_URL=postgres://postgres:test@localhost:5432/postgres cargo test
```

The end-to-end suite in `scripts/e2e/` runs nightly against a DigitalOcean droplet
(`.github/workflows/nightly-e2e.yml`); you can run it on a branch with
`gh workflow run nightly-e2e.yml --ref <branch>` if you have access.

One part of it runs on every pull request (`.github/workflows/security-e2e.yml`):
the security fixes of 0.2.4, against real Docker. To run it yourself, on a machine
without a quick start (the container name `amoeba` must be free):

```bash
docker build -t amoeba:security-e2e .
python3 scripts/e2e/security_fixes.py --image amoeba:security-e2e
```

## lat.md

`lat.md/` describes what Amoeba does and why, linked to the code. Before you
start, `lat search "<topic>"` (or `lat locate "<section>"`) finds the relevant
sections. When you change behaviour, architecture or tests, update the matching
section in the same pull request and make sure `lat check` passes. Each section
needs a short leading paragraph (250 characters at most).

## Pull requests

- **Branch** from `main`; one topic per pull request.
- **Title** in [Conventional Commits](https://www.conventionalcommits.org/) style,
  because it becomes the squash commit on `main`: `feat: ...`, `fix: ...`,
  `docs: ...`, `chore: ...`, with an optional scope such as `feat(console): ...`.
  Releases are `chore: release X.Y.Z`.
- **Body** with two sections:
  - `## Summary`: what changed and why, as a few bullets. Call out upgrade notes
    (renamed settings, changed defaults) explicitly.
  - `## Test plan`: a checklist of what you ran and what it showed, for example
    `- [x] cargo test`, `- [x] vitest`, `- [x] lat check`, plus any manual checks
    against a running gateway. Say what you did not run.
- Update `CHANGELOG.md` under *Unreleased* for user-visible changes.
- `main` requires one approving review. Pull requests are **squash-merged**, so
  the title and body are what stays in history.

## Contributing with AI agents

Pull requests written with an AI agent are welcome, on the same terms as any
other: a person opens them and answers for them. Agents start from
[AGENTS.md](AGENTS.md), which points to `CLAUDE.md` and `lat.md/`.

- **Say who did the work.** End each commit message with trailers: `Done-by:`
  names the person who ran the agent and how (`Done-by: dickyj (Claude mode)`),
  and `Co-Authored-By:` names the agent when it wrote the code
  (`Co-Authored-By: Claude <noreply@anthropic.com>`).
- **A real test plan.** The `## Test plan` lists the commands the agent ran and
  what they showed: `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`,
  `cargo test` (and `npm test` for the console). Name anything not run and why.
  A failure that was there before the change is reported, not hidden.
- **`lat check` passes**, with `lat.md/` updated for the behaviour the change adds.
- **No changes outside the task.** Agents do not touch secrets, release
  workflows or other repositories unless the issue asks for it.

## Releases

A maintainer bumps the version in `Cargo.toml` and `CHANGELOG.md`
(`chore: release X.Y.Z`), tags `vX.Y.Z` and creates the GitHub release with
`gh release create vX.Y.Z`. The tag builds and signs the multi-arch images and
attaches the binaries to the release; see `lat.md/release.md`.

## Code of conduct

Everyone taking part follows the [Code of Conduct](CODE_OF_CONDUCT.md).

## Security

Please report vulnerabilities privately as described in [SECURITY.md](SECURITY.md),
not in a public issue.
