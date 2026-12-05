# Maintainer guide

This guide gives the state of the repository and the tasks of the maintainer. The daily tasks
are in [CONTRIBUTING.md](../CONTRIBUTING.md).

## State of the repository

- The repository is public. GitHub Pages publishes the dnf and apt repositories on
  https://kevin-lot.github.io/lokal-drive/.
- `main` accepts changes only through a pull request. The pull request must pass the
  `ci-passed` check of the CI, and its branch must be up to date with `main`. `ci-passed`
  fails when another job of the CI did not pass: a new job needs no change of the ruleset.
- Only the admin can create, move or delete a `v*` tag.
- The admin can bypass these rules: GitHub then shows "Bypassed rule violations".
- The signing key (`REPO_SIGNING_KEY`) is a secret of the `signing` environment. Only the runs
  from `main` and from the `v*` tags can use this environment.
- Each Monday, an agent of GitHub Agentic Workflows (GAW) updates the dependencies
  (`dependencies-github-agentic-workflow.md`). The agent can only read. A separate job writes
  its pull request (branch `deps/github-agentic-workflow`).

Not done yet:

- The `ANTHROPIC_API_KEY` secret: without it, the agent cannot run.
- The `GH_AW_CI_TRIGGER_TOKEN` secret: without it, the CI does not run on the pull requests of
  the agent, so they never get `ci-passed`. Only the admin can merge them.

## Tasks

### Give the secrets to the agent

1. Create a key in the Anthropic Console: https://console.anthropic.com/settings/keys.
2. Give the key to the repository. This command reads the key from the keyboard and does not
   show it:

   ```bash
   gh secret set ANTHROPIC_API_KEY
   ```

3. Create a fine-grained personal access token for this repository only, with the permission
   *Contents: Read and write*. GAW pushes an empty commit with it after each pull request, so
   that the CI starts. This token acts as you: give it no other repository and no other
   permission.
4. Give the token to the repository:

   ```bash
   gh secret set GH_AW_CI_TRIGGER_TOKEN
   ```

### Start the agent by hand

*Actions → Update the Rust dependencies → Run workflow*.

### Change the GAW agent

Change `.github/workflows/dependencies-github-agentic-workflow.md`. Compile it, then commit the
`.md` file and the `.lock.yml` file. Do not edit the `.lock.yml` file.

```bash
gh extension install github/gh-aw
```

```bash
gh aw compile dependencies-github-agentic-workflow
```

### Add a Fedora release

Change `FEDORA_RELEASES` in `mise.toml` and the `test-install` matrix in
`.github/workflows/ci.yml`. Add the image of the new release, pinned by digest, to
`fedora_image` in `packaging/container/build-image.sh` and to the matrix (see "Update the container images").

### Accept a security advisory

`mise run audit` runs two tools. `cargo audit` fails on a vulnerability only. `osv-scanner`
fails on each advisory, also when the crate is only unmaintained. When an advisory has no fix,
accept it in the two files, with the same ID.

In `osv-scanner.toml`, give the reason and the date of the next review (about three months
later):

```toml
[[IgnoredVulns]]
effectiveUntil = YYYY-MM-DD
id = "RUSTSEC-YYYY-NNNN"
reason = "<crate>, no fixed version. <Why it does not touch Lokal Drive.>"
```

In `.cargo/audit.toml`, add the ID to the `ignore` list.

The audit fails again, so that you look at the advisory again:

- After the `effectiveUntil` date. Look for a new version of the crates that need the crate
  of the advisory (`cargo tree --invert <crate>`). If there is none, give a new date.
- When osv-scanner did not filter the advisory: it no longer applies, because the update is
  done. Remove the ID from the two files. (If the advisory still applies, a new osv-scanner
  prints another text: change the check in `mise-tasks/audit`.)
- When the two files do not have the same IDs.

### Change the version of a tool

The dependency agent updates the tools of `mise.toml` each Monday. To change a version by hand,
change it in `mise.toml`, then write its checksums into `mise.lock`, and commit the two files:

```bash
mise lock --platform linux-x64
```

### Update the container images

Each container image is pinned by the digest of its index, with its date in a comment, in
these files:

- `packaging/container/build-image.sh`: the images that build the packages (`fedora_image`,
  `debian_image`). The Debian image also signs the repositories: the signing key goes into it;
- `.github/workflows/ci.yml`: the images of the `check` and `test-install` jobs.

From time to time, read the digest of each image, then change the digest and the date. For
example:

```bash
skopeo inspect --raw docker://registry.fedoraproject.org/fedora:45 | sha256sum
```

Then build the packages and the repositories once, with a test key:

```bash
mise run package rpm
```

```bash
TEST_KEY=1 mise run sign-repos
```

### Update a GitHub action

1. Find the commit of the new version:

   ```bash
   gh api repos/actions/checkout/git/ref/tags/v7.0.2 --jq '.object.type, .object.sha'
   ```

2. When the type is `tag`, the SHA is a tag object. Read the commit from it:

   ```bash
   gh api repos/actions/checkout/git/tags/<sha> --jq '.object.sha'
   ```

3. In each workflow, change the SHA and the version in the comment.
