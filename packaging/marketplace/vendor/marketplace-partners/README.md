# DigitalOcean Marketplace image validator

`99-img-check.sh` is DigitalOcean's Marketplace image validator, copied unmodified. `scripts/do-img-check.sh` runs it as the last step of the DigitalOcean build.

| | |
|---|---|
| Source | <https://github.com/digitalocean/marketplace-partners>, `scripts/99-img-check.sh` |
| Copied at | commit `fb9f872e7ade13b530da5ef2b7a3e7938c0f3774` (2026-11-05) |
| Last change to the file | commit `735b351eb3aa244b610287ef17d9e70b002f83a1` (2026-07-16, "Support Ubuntu 26.04 Resolute"); the script reports `v. 1.8.1` |
| Git blob | `43998e348b5d2819c8a4404fcff07e9e83c1dcda` |
| SHA-256 | `91ff2b1880439c97ccdc49554c5ed8901b89ef250c8ac5fffe52811c68abac49` (`99-img-check.sh.sha256`) |
| License | Apache 2.0, `LICENSE.md` from the same commit |

The build checks the SHA-256 on the build VM before running the script. A copy changed in any way fails the build, including a checkout that turned its line endings into CRLF.

## Updating

1. Copy the file from a newer commit unchanged: `git show <commit>:scripts/99-img-check.sh > 99-img-check.sh`.
2. Write its checksum: `sha256sum 99-img-check.sh > 99-img-check.sh.sha256`.
3. Update the table above.
4. Run `python3 -m unittest discover -s packaging/marketplace/tests`. The tests check the checksum, and check that the summary lines `do-img-check.sh` reads are still in the script.

## How the build reads it

The validator exits 0 when it finds only warnings. It also undercounts in two places:
- `checkFirewall` adds a warning to the count but does not change the exit status.
- `checkUsers` runs in a pipeline subshell, so its `[FAIL]` and `[WARN]` lines are printed but are not counted in the summary or the exit status.

So `do-img-check.sh` fails the build if any of these holds:
- the validator exits non-zero;
- the summary is missing;
- the summary counts any failure or warning;
- any `[FAIL]` or `[WARN]` line was printed.
