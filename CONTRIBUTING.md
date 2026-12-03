# Contributing

## Tools

[mise](https://mise.jdx.dev) installs the tools of `mise.toml` (Rust, actionlint, cargo-audit,
shellcheck) and runs the tasks of `mise-tasks/`. The CI (`.github/workflows/ci.yml`) runs the
same tasks.

```bash
mise install                # Rust (with clippy and rustfmt), actionlint, cargo-audit, shellcheck
mise run audit              # the RustSec advisories of the crates in Cargo.lock
mise run check              # workflows, shell, format, order, clippy, tests (extension too)
mise run test-fuse          # real FUSE mounts and the full daemon (needs fuse3, dbus)
mise run package rpm        # or deb: packages, built in a container (packaging/out)
mise run install            # install the last packages and restart the service (sudo)
mise run test-install       # in a container: install the packages as root and check them
TEST_KEY=1 mise run repo    # signed dnf and apt repositories of the packages (packaging/repo)
mise run release            # publish the tagged commit on GitHub, with its packages
```

`mise run check` must pass before each commit.

`mise run audit` runs in its own workflow (`.github/workflows/audit.yml`) on each change. The
dependency agents run it each Monday too, and fix what they can. It fails on a vulnerability. Update the crate when a fixed
version exists. When there is none, accept the advisory in `.cargo/audit.toml`, with the reason:

```toml
[advisories]
# RUSTSEC-YYYY-NNNN: <crate>, no fixed version; <why it does not touch Lokal Drive>.
ignore = ["RUSTSEC-YYYY-NNNN"]
```

## Packages

`mise run package` builds the packages in a container. It needs podman or docker, and no
other build tools.

| Package | Contents |
|---|---|
| `lokaldrive` | The program, the window, the systemd user service, the Google Docs link handler and the menu item. |
| `lokaldrive-nautilus` | The Nautilus integration. On Fedora, dnf installs it with Nautilus. |
| `lokaldrive-nemo` | The Nemo integration. On Fedora, dnf installs it with Nemo. |

## From source

You need the Rust of `mise.toml`, `fuse3`, GTK 4.14 or later and libadwaita 1.5 or later,
with their development files:

- Fedora: `gtk4-devel libadwaita-devel`
- Debian, Ubuntu: `libgtk-4-dev libadwaita-1-dev`

```bash
cargo build --release
target/release/lokaldrive install
```

`lokaldrive install` copies `lokaldrive` and `lokaldrive-gui` to `~/.local/bin`. It adds the
service and the desktop files to your home folder, and starts the service.
`lokaldrive uninstall` removes them. It keeps the settings and the data.

Without the window, use `lokaldrive login` to sign in. Then, with the packages, use
`systemctl --user enable --now lokaldrive`.

## Dependencies

Every Monday, the workflow `.github/workflows/dependencies-claude-code-action.yml` updates
the tools of `mise.toml` (Rust included) and the Rust dependencies with Claude (Sonnet 5.5, low
effort). It runs `cargo update`, then each major version one by one, with `mise run check` after
each, and `mise run audit` at the end. It adds its commits to its open pull request (branch
`deps/claude-code-action`), or opens one; nothing when all is up to date. Read the pull request
like any other: the CI runs on it.
The versions of the GitHub actions stay manual: the agents do not change `.github/`. Each
action is pinned by the SHA of its commit, with the version as a comment. To update one, find
the commit of the new version (follow an annotated tag down to its commit), then change the
SHA and the comment:

```bash
gh api repos/actions/checkout/git/ref/tags/v7.0.2 --jq '.object.type, .object.sha'
```

You can also start it by hand: *Actions → Dependencies (claude-code-action) → Run workflow*.

Do these steps one time:

1. Create an API key in the Anthropic Console (https://console.anthropic.com/settings/keys).
2. Give it to the repository. The command reads the key from the keyboard and does not show
   it:

   ```bash
   gh secret set ANTHROPIC_API_KEY
   ```

3. Install the Claude GitHub App on the repository (https://github.com/apps/claude). Its pull
   requests start the CI; pull requests made with the default GitHub token do not.

To compare, `.github/workflows/dependencies-github-agentic-workflow.md` does the same with GitHub
Agentic Workflows (same model and effort, same secret), with its own pull request (branch
`deps/github-agentic-workflow`). It runs only when you start it by hand: *Actions →
Update the Rust dependencies → Run workflow*. After a change to the `.md` file, compile it with
the `gh aw` extension, and commit the two files:

```bash
gh extension install github/gh-aw
gh aw compile dependencies-github-agentic-workflow
```

Do not edit `dependencies-github-agentic-workflow.lock.yml`: `gh aw compile` writes it.

## Version

The version is the last git tag `v<version>`. No file contains it. Three commits after
`v0.1.0`, a build has the version `0.1.0-1.3.gabc1234`. `mise run version` shows it.

A local build with uncommitted changes also gets the time of the build:
`0.1.0-1.3.gabc1234.dirty.202612021430`. Thus each new try installs over the last one. The
CI does not accept uncommitted changes: there, the version task stops with an error.

## Release

1. In [CHANGELOG.md](CHANGELOG.md), move the *Unreleased* part below the new version.
2. Commit.
3. Tag, push and publish:

   ```bash
   git tag --annotate --message "Lokal Drive 0.2.0" v0.2.0
   git push origin main v0.2.0
   mise run release
   ```

At each Fedora release, change `FEDORA_RELEASES` in `mise.toml` (the supported releases) and
the `test-install` matrix in `.github/workflows/ci.yml`. Each release gets its RPMs and its
dnf repository.

The release starts the Pages workflow (`.github/workflows/pages.yml`). Its `sign` job builds
the dnf and apt repositories from the packages of the release and signs them, in the `signing`
environment; its `publish` job publishes them on GitHub Pages, without the key.

Do these steps one time before the first release:

1. Make the repository public.
2. In the GitHub settings, set *Pages → Source* to *GitHub Actions*.
3. Create the `signing` environment, for `main` and the `v*` tags only (like `github-pages`):

   ```bash
   gh api --method PUT repos/kevin-lot/lokal-drive/environments/signing --field 'deployment_branch_policy[custom_branch_policies]=true' --field 'deployment_branch_policy[protected_branches]=false'
   ```

   ```bash
   gh api --method POST repos/kevin-lot/lokal-drive/environments/signing/deployment-branch-policies --raw-field name=main --raw-field type=branch
   ```

   ```bash
   gh api --method POST repos/kevin-lot/lokal-drive/environments/signing/deployment-branch-policies --raw-field 'name=v*' --raw-field type=tag
   ```

4. Create the signing key, without a passphrase, and keep a copy of it. The users trust this key.
   Put it in the `signing` environment only: a secret of the repository could be read by a
   workflow on any branch.

   ```bash
   gpg --batch --passphrase '' --quick-gen-key 'Lokal Drive <mail+lokaldrive@kevinlot.me>' rsa4096 sign never
   gpg --armor --export-secret-keys 'Lokal Drive' | gh secret set REPO_SIGNING_KEY --env signing
   ```
