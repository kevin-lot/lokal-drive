<!-- >>> hardening -->
Load the skill `/hardening` before you change code, and follow its last step when the change is done.
<!-- <<< hardening -->

# Lokal Drive: notes for Claude

The commands are in doc/manual.md (install, use) and doc/development.md (tasks, packages,
build from source). Do not copy them here. The release and the maintainer tasks are local only,
in `.memory/` (see Memory below).

The design docs and the decision records are in [design/DESIGN.md](design/DESIGN.md). The
plan is in PLAN.md, in French. This file is local only, not in git. Do not link to it
from tracked files.

## Rules

- Take the tool versions from `mise.toml` only, locally and in the CI. One exception: the tasks
  of Hardening pin their own tools. `mise lock` writes them in `mise.lock` too.
- Do not add Python to `mise.toml`. The Nautilus/Nemo extension runs in the Python of the file
  manager. The CI tests it with the python3 of each distribution.
- The version of Lokal Drive is the highest release tag `v<major>.<minor>.<patch>` in the
  history. No file holds it: `Cargo.toml` shows `0.0.0`.
- Write the mise tasks (`mise-tasks/`) in bash, like the other tasks. Not in Python.
- Only `mise-tasks/version` calculates the version. The packages use it, and
  `crates/lokaldrive/build.rs` uses it for builds from source (`lokaldrive-gui` too).
- Before a commit, make sure that `mise run check` passes.
- `mise run check` runs `mise run hardening:check`, from the submodule `tools/hardening`. Its
  `order-check` checks the order of items, fields, variants, match arms and function
  arguments. After a clone, run `git submodule update --init`.
- When `order-check` reports an argument, change the calls too. The compiler does not see two
  swapped arguments of the same type.
- When you change the FUSE layer or the mount, make sure that `mise run test-fuse` passes.
- Run `mise run test-install` only in a container or in the CI.
- `mise run audit` (RustSec, then OSV) is the `audit` job of the CI, apart from `check`. It
  fails on:
  - a new advisory, also for an unmaintained crate;
  - an accepted advisory after its `effectiveUntil` date, or that no longer applies;
  - different IDs in `.cargo/audit.toml` and `osv-scanner.toml`.
- Accept an advisory without a fix only in `.cargo/audit.toml` and `osv-scanner.toml`. Use the
  same ID in the two files. Give the reason and a review date (`effectiveUntil`).
- Do not run `mise run install`: it needs sudo. The user runs it.
- Never show or commit these secrets: the Google login (`credentials.json`, the keyring
  entry), the OAuth client secret and the signing key (`REPO_SIGNING_KEY`). The repository and
  its CI logs are public.
- The title of a pull request is a Conventional Commit that the user understands: the notes of
  the next GitHub release list these titles.
- Make a tag, a push or a release only when the user asks for it.
- `main` accepts changes only through a pull request that passes the `check-all-jobs` check,
  with its branch up to date. The user (admin) can bypass these rules.
- Each job of the CI must be in the `needs` of `check-all-jobs` (`.github/workflows/ci.yml`).
- Keep the test hooks (`LOKALDRIVE_TEST_GOOGLE`, `LOKALDRIVE_TEST_CALL_TIMEOUT_MS`) in debug
  builds only.
- In GitHub Actions, use the official `actions/*` actions. The only other actions are those of
  the vendors: `github/gh-aw-actions` and `jdx/mise-action`.
- Pin each action to the SHA of its commit. Write its version in a comment on the same line:
  `uses: actions/checkout@<sha> # v7.0.1`.
- Do not change `dependencies-github-agentic-workflow.lock.yml`. Change its source, the `.md`
  file, then run `gh aw compile dependencies-github-agentic-workflow`.

## Memory

The memory of this project is in `.memory/`, at the root of the main checkout. Git ignores it.

@.memory/MEMORY.md

- Write each memory about this project in `.memory/`, not in the memory of the session.
- In a worktree, use the `.memory/` of the main checkout: `$(git rev-parse --git-common-dir)/..`.
- Do not write a memory about this project in the memory of another project.

## Conventions

- Keep clippy (pedantic) clean.
- Write the text of the window and of the notifications in English and in French
  (`tr(en, fr)`).
- Order exception (reason 2, a format reads by position): the D-Bus methods (`#[interface]`,
  `#[proxy]`) keep the order of their arguments. The extension and the other clients call them
  by position.
- Put test code under `#[cfg(test)]`: a `mod tests`, or the full file `tests/daemon.rs`.
  `clippy.toml` then permits `expect()` and `unwrap()` in it, helpers included.
- `FakeDrive` (tests) has an inherent `create_folder` and `RemoteDrive::create_folder`. A call
  without `.await` uses the inherent function.
