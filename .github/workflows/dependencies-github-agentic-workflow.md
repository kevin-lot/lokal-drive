---
# The agent can only read, because it runs the code of new crates: a separate job writes the pull
# request, after a check for threats. Compile with
# `gh aw compile dependencies-github-agentic-workflow`.
checkout:
  # The branch of the open pull request, to add commits to it.
  fetch: ["*"]
  fetch-depth: 0
engine:
  # Claude Code's own flag: the schema has no effort key.
  args: ["--effort", "low"]
  id: claude
  model: claude-sonnet-5-5
env:
  # A long check stays in the foreground: the agent waits for its result.
  CLAUDE_CODE_DISABLE_BACKGROUND_TASKS: "1"
  # mise installs the tools from mise.lock: the URLs and the checksums are in it.
  MISE_LOCKED: "1"
  # mise reads the versions from the GitHub API: the firewall blocks the cache of mise
  # (mise-versions.jdx.dev).
  MISE_USE_VERSIONS_HOST: "0"
max-turns: 80
network:
  allowed:
    # The releases of the mise tools (mise latest).
    - api.github.com
    # The OSV advisories (mise run hardening:audit).
    - api.osv.dev
    - defaults
    # The RustSec advisories (mise run local:audit), the downloads of the mise tools, and the tasks
    # of Hardening (mise run local:check).
    - github
    - rust
on:
  # Each Monday: gh aw spreads the time between repositories.
  schedule: weekly on monday
  workflow_dispatch:
permissions:
  contents: read
  pull-requests: read
safe-outputs:
  create-pull-request:
    if-no-changes: ignore
    preserve-branch-name: true
    # The Cargo files are the subject of the pull request. The other protected files (.github/,
    # CLAUDE.md) stay blocked.
    protected-files:
      exclude: [Cargo.lock, Cargo.toml]
      policy: blocked
    # The branch of a closed pull request is made again from main.
    recreate-ref: true
    title-prefix: "build(deps): "
  push-to-pull-request-branch:
    if-no-changes: ignore
    protected-files:
      exclude: [Cargo.lock, Cargo.toml]
      policy: blocked
    required-title-prefix: "build(deps): "
    # The merge of main into the branch is a merge commit.
    signed-commits: false
    target: "*"
  update-pull-request:
    # A new run adds its updates to the end of the body.
    operation: append
    required-title-prefix: "build(deps): "
    target: "*"
    title: false
steps:
  # The GTK libraries that lokaldrive-gui needs to build.
  - name: System packages
    run: |
      sudo apt-get --quiet=2 update
      sudo apt-get --quiet=2 install --yes libadwaita-1-dev libgtk-4-dev
  - uses: jdx/mise-action@7e2b3c3d1450331892809a84e22e30e3f52c1e92 # v5.5.0
  # The coding rules, in a file that the agent reads.
  - name: Coding rules
    run: mise run hardening:prompt apply-guidelines --save-prompt /tmp/gh-aw/agent/apply-guidelines.md
timeout-minutes: 60
tools:
  # Claude Code's syntax; gh-aw adds the git commands that a pull request needs.
  bash:
    - "cargo check:*"
    - "cargo update:*"
    - "mise install"
    - "mise latest:*"
    - "mise lock --platform linux-x64"
    - "mise run hardening:audit"
    - "mise run hardening:check-code"
    - "mise run local:audit"
    - "mise run local:check"
  edit:
  # The time limit of a command, in seconds. The default is 60: too short for the check.
  timeout: 1800
---

# Update the Rust dependencies

Read CLAUDE.md first and follow it. Your branch is `deps/github-agentic-workflow`.

Run each command alone, exactly as written: no `;`, `&&`, `|`, loop or redirection. Bash
refuses each command that is not in the list of this workflow. If Bash refuses a command, run
its parts one at a time.

1. Look for an open pull request of this repository whose head branch is
   `deps/github-agentic-workflow`.
   - If there is one, run `git checkout deps/github-agentic-workflow`, then
     `git merge origin/main`. You add your commits to this pull request.
   - If there is none, run `git checkout -B deps/github-agentic-workflow origin/main`.

   Before you change code, read `/tmp/gh-aw/agent/apply-guidelines.md`, the coding rules, and
   follow them. The task `hardening:fix-code` does not run here: fix each finding of
   `mise run local:check` yourself.
2. For each tool in the [tools] of mise.toml, run `mise latest <tool>`. If this version is newer
   than the version in mise.toml, change it there (for rust, also `rust-version` in Cargo.toml:
   major.minor only). Run `mise lock --platform linux-x64` (the checksums of mise.lock), then
   `mise install`, then `mise run local:check` until it passes (new lints). Commit each tool, with
   mise.toml and mise.lock, with the message "build(deps): <tool> <version>".
3. Run `cargo update`. If Cargo.lock changes, run `mise run local:check`. When it passes, commit
   with the message "build(deps): update the dependencies to their compatible versions".
4. Run `cargo update --dry-run --verbose`. Each line "Unchanged <crate> … (available: …)" whose
   crate is in a `crates/*/Cargo.toml` is a major update. Do them one at a time (crates of one
   family, like md-5 and sha2, together):
   - Change the version in the Cargo.toml.
   - Read the changes of the crate in its source under ~/.cargo/registry (CHANGELOG, renamed
     items) and fix the code.
   - Run `mise run local:check` until it passes. Add a test when the behaviour can change.
   - Commit with the message "build(deps): <crate> <version>" and a body that tells what
     changed in the code.
   - If you cannot make the check pass, undo this dependency (git checkout) and go on with the
     next one.
5. Run `mise run hardening:audit`, then `mise run local:audit`. For each vulnerability that has a
   fixed version, update the crate (`cargo update --package <crate> --precise <version>`, or its
   Cargo.toml), run `mise run local:check` and commit with the message
   "fix(deps): <crate> <version> (<advisory ID>)".
   If `mise run hardening:audit` says that an accepted advisory does not apply anymore, remove its
   ID from osv-scanner.toml and .cargo/audit.toml. Commit with the message "fix(deps): remove the
   accepted advisories that no longer apply". Do not add an accepted advisory. Do not change an
   `effectiveUntil` date.
6. If you made no commit, stop: propose nothing.
7. Write a text that lists each update, each dependency that you had to leave out, with the
   reason, and each advisory that has no fix. If the `effectiveUntil` date of an accepted
   advisory is past, start the text with the title "Advisories to review" and list them.
   - If the pull request of step 1 is open, push your commits to it, and add the text to the end
     of its body.
   - Else, create a pull request from the branch `deps/github-agentic-workflow`, with the text
     as its body.

Never change the files under .github/, mise-tasks/ or packaging/ (the scripts that build and sign
the packages).
