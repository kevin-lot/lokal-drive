# Lokal Drive: notes for Claude

Commands live in the README, the one reference: "Install" (packages, from source) and
"Development" (the mise tasks). Don't copy them here. The design is in PLAN.md (in French).

## Rules

- Tool versions come from `mise.toml` only (local and CI): to upgrade Rust, change it there.
- Lokal Drive's own version is the last git tag `v<version>`: no file holds it (`Cargo.toml`
  says `0.0.0`); `mise run package` derives it with `git describe`.
- `mise run check` must pass before a commit; `mise run fuse` too when the FUSE layer or the
  mount changes. The CI runs the same tasks.
- Packages with `mise run package rpm` (or `deb`). `mise run install` needs sudo: the user
  runs it.
- Never print or commit the Google login (`credentials.json`, the keyring entry) nor the
  OAuth client secret.
- Each user-visible change gets a line in CHANGELOG.md, under Unreleased. Tag (`v<version>`),
  push and release (`mise run release`) only when the user asks.

## Conventions

- Tests next to each change; clippy (pedantic) stays clean.
- Window and notification text in English and French (`tr(en, fr)`).
