# Maintainer guide

This guide gives the state of the repository and the tasks of the maintainer. The daily tasks
are in [CONTRIBUTING.md](../CONTRIBUTING.md).

## State of the repository

- The repository is public. GitHub Pages publishes the dnf and apt repositories on
  https://kevin-lot.github.io/lokal-drive/.
- `main` accepts changes only through a pull request. Only the admin can create, move or delete
  a `v*` tag. The admin can bypass these two rules: GitHub then shows "Bypassed rule
  violations".
- The signing key (`REPO_SIGNING_KEY`) is a secret of the `signing` environment. Only the runs
  from `main` and from the `v*` tags can use this environment.
- Each Monday, an agent of GitHub Agentic Workflows (GAW) updates the dependencies
  (`dependencies-github-agentic-workflow.md`). The agent can only read. A separate job writes
  its pull request (branch `deps/github-agentic-workflow`).

Not done yet:

- The `ANTHROPIC_API_KEY` secret: without it, the agent cannot run.
- The `GH_AW_CI_TRIGGER_TOKEN` secret: without it, the CI does not run on the pull requests of
  the agent.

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
`.github/workflows/ci.yml`.

### Accept a security advisory

When an advisory has no fix, add it to `.cargo/audit.toml`, with the reason:

```toml
[advisories]
# RUSTSEC-YYYY-NNNN: <crate>, no fixed version. <Why it does not touch Lokal Drive.>
ignore = ["RUSTSEC-YYYY-NNNN"]
```

### Update the image of the signing container

`mise-tasks/repo` signs the repositories in a `debian:stable` container, pinned by digest: the
signing key goes into it. From time to time, read the digest of the new image, then change it
and the date in `mise-tasks/repo`:

```bash
skopeo inspect --raw docker://docker.io/library/debian:stable | sha256sum
```

Then make the repositories once with a test key, to check the new image:

```bash
TEST_KEY=1 mise run repo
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
