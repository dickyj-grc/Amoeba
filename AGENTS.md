# AGENTS.md

Instructions for AI coding agents (Codex, Cursor, Copilot, Claude Code and others) working in this repository.

- **[CLAUDE.md](CLAUDE.md)**: the working rules for every agent, not only Claude. Search `lat.md/` before you start, update it when behaviour changes, and run `lat check` before you finish.
- **[lat.md/](lat.md/)**: what Amoeba does and why, linked to the code. Start with `lat search "<topic>"` or `lat locate "<section>"`.
- **[CONTRIBUTING.md](CONTRIBUTING.md)**: the checks a pull request must pass, how pull requests are written, and the section *Contributing with AI agents* (commit trailers and the required test plan).

Checks to run before you open a pull request:

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
lat check
```

The service crates in `services/` have their own `Cargo.lock`; run the same commands inside each one you changed.
