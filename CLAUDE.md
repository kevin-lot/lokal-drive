# Lokal Drive: notes for Claude

Commands live in docs/manual.md (install, use), CONTRIBUTING.md (tasks, release) and
docs/maintainer.md (GitHub setup, signing key, dependency agents, actions): do not copy them
here. The design is in PLAN.md (in French): a local file only, not in git. Do not
link to it from tracked files.

## Rules

- Tool versions come from `mise.toml` only (local and CI). Python is not in it: the Nautilus/Nemo
  extension runs in the Python of the file manager, so the CI tests it with the python3 of each
  distribution.
- Lokal Drive's version is the last git tag `v<version>`: no file holds it (`Cargo.toml` says
  `0.0.0`). Only `mise-tasks/version` computes it, for the packages and for builds from source
  (`crates/lokaldrive/build.rs`, shared by `lokaldrive-gui`).
- `mise run check` must pass before a commit. It runs `crates/order-check`, which checks the
  order of the items, fields, variants, match arms and function arguments. When it reports an
  argument, change the calls too: the compiler does not see two swapped arguments of one type.
- `mise run audit` (RustSec) runs in its own workflow, not in `check`: a new advisory must not
  stop the commits. Accept an advisory without a fix only in `.cargo/audit.toml`, with the reason.
- `mise run test-fuse` must pass too when the FUSE layer or the mount changes.
  `mise run test-install` runs only in a container or the CI.
- `mise run install` needs sudo: the user runs it.
- Never print or commit the Google login (`credentials.json`, the keyring entry), the OAuth
  client secret, or the repository signing key (`REPO_SIGNING_KEY`, a secret of the `signing`
  environment). The repository is public: the CI logs are public too.
- Each user-visible change gets a line in CHANGELOG.md, under Unreleased. Tag, push and
  release only when the user asks.
- Release: `mise run release` on the pushed tag publishes the GitHub release. The release
  starts the Pages workflow: its `sign` job signs the dnf and apt repositories (environment
  `signing`, which alone holds the key), its `publish` job puts them on
  https://kevin-lot.github.io/lokal-drive/ (environment `github-pages`). Both environments
  accept `main` and `v*` tags only.
- At each Fedora release: `FEDORA_RELEASES` in `mise.toml` and the `test-install` matrix.
- Debug-only test hooks (`LOKALDRIVE_TEST_GOOGLE`, `LOKALDRIVE_TEST_CALL_TIMEOUT_MS`) must
  stay out of release builds.
- GitHub Actions: use the official `actions/*` actions, not third-party ones. The exceptions are
  the vendors' own actions: `anthropics/claude-code-action` (the weekly dependency update),
  `github/gh-aw-actions` (in the generated `dependencies-github-agentic-workflow.lock.yml`) and
  `jdx/mise-action`. Each action is pinned by its commit SHA, with its version in a comment on
  the same line (`uses: actions/checkout@<sha> # v7.0.1`): a tag can be moved, a SHA cannot.
- `main` and the `v*` tags are protected by rulesets (changes through a PR, the admin may
  bypass): the token of the weekly dependency agent cannot reach them.
- `dependencies-github-agentic-workflow.md` is the source of its `.lock.yml`: change the `.md`,
  then run `gh aw compile dependencies-github-agentic-workflow`. Never edit the `.lock.yml`.

## Conventions

- clippy (pedantic) stays clean.
- Window and notification text in English and French (`tr(en, fr)`).
- Order exceptions (reason 2, a format reads by position): the D-Bus methods (`#[interface]`,
  `#[proxy]`) keep their argument order, because the extension and other clients call them
  by position.
- Test code lives under `#[cfg(test)]` (a `mod tests`, or the whole file of `tests/daemon.rs`):
  clippy.toml then allows `expect()` and `unwrap()` in it, helpers included.
- `FakeDrive` (tests) has an inherent `create_folder` and `RemoteDrive::create_folder`: the
  calls without `.await` are the inherent one.
