## Summary

<!-- What changed and why, as a few bullets. Call out upgrade notes. -->

## Test plan

- [ ] `cargo test`
- [ ] `cd web && npm test` (if the console changed)
- [ ] `lat check`, with `lat.md/` updated for changed behaviour
- [ ] Library apps: `cargo run --bin amoeba-admin -- check-app library/<id>` shows no errors, and `scripts/check-library-app.sh <id>` passes (or say why it cannot run)
- [ ] `CHANGELOG.md` updated under *Unreleased* for user-visible changes
