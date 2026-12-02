# Lokal Drive: notes for Claude

Commands live in two places only: docs/manual.md (install, start, use, configuration) and
CONTRIBUTING.md (the mise tasks, from source, release). Don't copy them here. Both, like
README.md, are in Simplified Technical English (ASD-STE100): short sentences, active voice,
one instruction per step. The design is in PLAN.md (in French): a local file only, not in
git. Don't link to it from tracked files.

## Rules

- Tool versions come from `mise.toml` only (local and CI): to upgrade Rust, change it there.
- Lokal Drive's own version is the last git tag `v<version>`: no file holds it (`Cargo.toml`
  says `0.0.0`). `mise-tasks/version` alone computes it (`git describe`), for the packages and
  for builds from source (`crates/lokaldrive/build.rs`).
- `mise run check` must pass before a commit; `mise run fuse` too when the FUSE layer or the
  mount changes. The CI runs the same tasks.
- Packages with `mise run package rpm` (or `deb`). `mise run install` needs sudo: the user
  runs it.
- Never print or commit the Google login (`credentials.json`, the keyring entry) nor the
  OAuth client secret, nor the repository signing key (`REPO_SIGNING_KEY`).
- Each user-visible change gets a line in CHANGELOG.md, under Unreleased. Tag (`v<version>`),
  push and release (`mise run release`) only when the user asks.

## Conventions

- Tests next to each change; clippy (pedantic) stays clean.
- Window and notification text in English and French (`tr(en, fr)`).
