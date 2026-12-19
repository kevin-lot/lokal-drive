# Lokal Drive: notes for Claude

The commands are in doc/manual.md (install, use, build from source) and design/development.md
(tasks, packages). Do not copy them here. The release and the maintainer tasks are local only,
in `.memory/` (see Memory below).

The design docs and the decision records are in [design/INDEX.md](design/INDEX.md). The
plan is in PLAN.md, in French. This file is local only, not in git. Do not link to it
from tracked files.

## Rules

- Do not add Python to `mise.toml`. The Nautilus/Nemo extension runs in the Python of the file
  manager. The CI tests it with the python3 of each distribution.
- Only `generated:hardening:create-tag` chooses the version of a release. `release.yml` gives it
  to the tasks in `RELEASE_VERSION`. No task looks for a git tag. No file holds the version:
  `Cargo.toml` shows `0.0.0`.
- Write the mise tasks (`mise-tasks/`) in bash, like the other tasks. Not in Python.
- Only `mise-tasks/local/version` writes the version of a build: `RELEASE_VERSION`, else `0.0.0`.
  The packages use it, and `crates/lokaldrive/build.rs` uses it for builds from source
  (`lokaldrive-gui` too).
- After a change, run `mise run local:check`.
- When you change the FUSE layer or the mount, make sure that `mise run local:test-fuse` passes.
- Run `mise run local:test-install` only in a container or in the CI.
- `mise run generated:hardening:audit` (OSV) and `mise run local:audit` (RustSec) are the `audit`
  job of the CI, apart from `check`. They fail on:
  - a new advisory, also for an unmaintained crate;
  - an accepted advisory after its `effectiveUntil` date, or that no longer applies;
  - different IDs in `.cargo/audit.toml` and `osv-scanner.toml`.
- Accept an advisory without a fix only in `.cargo/audit.toml` and `osv-scanner.toml`. Use the
  same ID in the two files. Give the reason and a review date (`effectiveUntil`).
- Do not run `mise run local:install`: it needs sudo. The user runs it.
- Never show or commit these secrets: the Google login (`credentials.json`, the keyring
  entry), the OAuth client secret and the signing key (`REPO_SIGNING_KEY`). The repository and
  its CI logs are public.
- The title of a pull request is a Conventional Commit that the user understands: the notes of
  the next GitHub release list these titles.
- Each merge to `main` publishes a release, and the CI creates its tag: never push a tag. `feat`
  gives a minor version, a breaking change (`!`) a major version, the other types a patch.
- Push or merge only when the user asks for it.
- Keep the test hooks (`LOKALDRIVE_TEST_GOOGLE`, `LOKALDRIVE_TEST_CALL_TIMEOUT_MS`,
  `LOKALDRIVE_TEST_UPGRADE_MS`) in debug builds only.
- In GitHub Actions, use the official `actions/*` actions. The only other actions are those of
  the vendors: `github/gh-aw-actions` and `jdx/mise-action`.

## Memory

@.memory/MEMORY.md

## Conventions

- Keep clippy clean: all its groups are on (`Cargo.toml`), and the code has no exception.
- Each `?` follows `.or_error()` or `.or_none()` (`lokaldrive-exit`): the reader of one line
  knows what leaves the function. Keep a `match` when a case does something different.
- Write the text of the window and of the notifications in English and in French
  (`tr(en, fr)`).
- Put test code under `#[cfg(test)]`: a `mod tests`, or the full file `tests/daemon.rs`.
