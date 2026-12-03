# Maintainer guide

What only the maintainer of the repository does: the setup of GitHub, the signing key, the
dependency agents and their checks. The daily tasks are in [CONTRIBUTING.md](../CONTRIBUTING.md).

## Protections of the repository

Two rulesets protect the repository. The admin can bypass them: GitHub then shows "Bypassed
rule violations" at each push. This is normal.

- `main`: changes come only through a pull request. Force-pushes and deletion are refused.
- `release tags`: only the admin can create, move or delete a `v*` tag.

The token of the dependency agent cannot change `main` or the tags.

## Setup for the first release

Do these steps one time.

1. Make the repository public.
2. In the GitHub settings, set *Pages → Source* to *GitHub Actions*.
3. Create the `signing` environment, for `main` and the `v*` tags only:

   ```bash
   gh api --method PUT repos/kevin-lot/lokal-drive/environments/signing --field 'deployment_branch_policy[custom_branch_policies]=true' --field 'deployment_branch_policy[protected_branches]=false'
   ```

   ```bash
   gh api --method POST repos/kevin-lot/lokal-drive/environments/signing/deployment-branch-policies --raw-field name=main --raw-field type=branch
   ```

   ```bash
   gh api --method POST repos/kevin-lot/lokal-drive/environments/signing/deployment-branch-policies --raw-field 'name=v*' --raw-field type=tag
   ```

4. Create the signing key, without a passphrase, and keep a copy of it. The users trust this
   key. Put it only in the `signing` environment: a workflow on any branch can read a secret
   of the repository.

   ```bash
   gpg --batch --passphrase '' --quick-gen-key 'Lokal Drive <mail+lokaldrive@kevinlot.me>' rsa4096 sign never
   gpg --armor --export-secret-keys 'Lokal Drive' | gh secret set REPO_SIGNING_KEY --env signing
   ```

## Pages workflow

The release starts `.github/workflows/pages.yml`. It has two jobs:

1. `sign` builds the dnf and apt repositories from the packages of the release. Then it signs
   them. It runs in the `signing` environment: only this job can read the key.
2. `publish` publishes the repositories on GitHub Pages, without the key.

## Fedora releases

At each Fedora release, change `FEDORA_RELEASES` in `mise.toml`. Change the `test-install`
matrix in `.github/workflows/ci.yml` too. Each Fedora release gets its RPMs and its dnf
repository.

## Dependency agent

Each Monday, `.github/workflows/dependencies-claude-code-action.yml` starts Claude (Sonnet
5.5, low effort). The agent does these steps:

1. It updates the tools of `mise.toml`, Rust included.
2. It runs `cargo update`.
3. It updates each major version, one at a time. After each update, it runs `mise run check`.
4. It runs `mise run audit` and updates the crates that have a fix.
5. It adds its commits to its pull request (branch `deps/claude-code-action`), or opens one.
   When all is up to date, it does nothing.

To start it by hand: *Actions → Dependencies (claude-code-action) → Run workflow*.

Do these steps one time:

1. Create an API key in the Anthropic Console (https://console.anthropic.com/settings/keys).
2. Give the key to the repository. The command reads the key from the keyboard and does not
   show it:

   ```bash
   gh secret set ANTHROPIC_API_KEY
   ```

3. Install the Claude GitHub App on the repository (https://github.com/apps/claude). Its pull
   requests start the CI. Pull requests made with the default GitHub token do not.

### GitHub Agentic Workflows

`.github/workflows/dependencies-github-agentic-workflow.md` does the same work with GitHub
Agentic Workflows, to compare the two. It uses the same model and the same secret, and its own
branch (`deps/github-agentic-workflow`). It runs only when you start it by hand: *Actions →
Update the Rust dependencies → Run workflow*.

After a change to the `.md` file, compile it, then commit the two files. Do not edit the
`.lock.yml` file: the compiler writes it.

```bash
gh extension install github/gh-aw
gh aw compile dependencies-github-agentic-workflow
```

## Security advisories

`mise run audit` runs in `.github/workflows/audit.yml` at each change. The dependency agent
also runs it each Monday. It fails on a vulnerability.

When a fixed version exists, update the crate. When there is no fix, accept the advisory in
`.cargo/audit.toml`, with the reason:

```toml
[advisories]
# RUSTSEC-YYYY-NNNN: <crate>, no fixed version. <Why it does not touch Lokal Drive.>
ignore = ["RUSTSEC-YYYY-NNNN"]
```

## GitHub actions

The agents do not change `.github/`: update the actions by hand. Each action has the SHA of
its commit, with its version as a comment on the same line. A tag can move to other code, a
SHA cannot.

To update an action, find the commit of the new version. An annotated tag (`tag`) points to a
tag object: read that object to get the commit. Then change the SHA and the comment.

```bash
gh api repos/actions/checkout/git/ref/tags/v7.0.2 --jq '.object.type, .object.sha'
```
