---
# The Dependencies workflow (dependencies.yml), written for GitHub Agentic Workflows, to compare
# the two: started by hand only, so that the two do not open two pull requests each week.
# Compile with `gh aw compile dependencies-aw` (CONTRIBUTING.md, "Dependencies").
engine:
  # Claude Code's own flag: the schema has no effort key.
  args: ["--effort", "low"]
  id: claude
  model: claude-sonnet-5-5
max-turns: 80
network:
  allowed:
    - defaults
    - rust
on:
  workflow_dispatch:
permissions:
  contents: read
safe-outputs:
  create-pull-request:
    title-prefix: "build(deps): "
steps:
  - name: System packages
    run: |
      sudo apt-get --quiet=2 update
      sudo apt-get --quiet=2 install --yes libadwaita-1-dev libgtk-4-dev
  - uses: jdx/mise-action@v5
timeout-minutes: 60
tools:
  # Claude Code's syntax; gh-aw adds the git commands that a pull request needs.
  bash:
    - "cargo check:*"
    - "cargo update:*"
    - "mise run check"
  edit:
---

# Update the Rust dependencies

Read CLAUDE.md first and follow it.

1. Run `cargo update`. If Cargo.lock changes, run `mise run check`. When it passes, commit with
   the message "build(deps): update the dependencies to their compatible versions".
2. Run `cargo update --dry-run --verbose`. Each line "Unchanged <crate> … (available: …)" whose
   crate is in a `crates/*/Cargo.toml` is a major update. Do them one at a time (crates of one
   family, like md-5 and sha2, together):
   - Change the version in the Cargo.toml.
   - Read the changes of the crate in its source under ~/.cargo/registry (CHANGELOG, renamed
     items) and fix the code.
   - Run `mise run check` until it passes. Add a test when the behaviour can change.
   - Commit with the message "build(deps): <crate> <version>" and a body that tells what
     changed in the code.
   - If you cannot make the check pass, undo this dependency (git checkout) and go on with the
     next one.
3. If you made at least one commit, propose one pull request with the commits. Its body lists
   each update, and each dependency that you had to leave out, with the reason. If you made no
   commit, propose nothing.

Never change the files under .github/, mise-tasks/, packaging/ or the signing key.
