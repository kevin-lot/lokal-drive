# 0007. Each commit of `main` is a release

- Date: 2026-12-13
- Status: accepted

## Context

With decision [0005](0005-release-in-the-ci.md), the CI builds and publishes a release, but a person
starts it: choose the version, push the tag, wait for the end.

- A merged change did not come to the computer until the next tag.
- `main` got two full CI runs: one for the merge, and one for the tag.
- The other projects of the user release each commit of `main`, with the same tasks of Hardening.

## Decision

### The release

`.github/workflows/release.yml` runs on a push to `main`. Its jobs run in this sequence:

1. `create-tag` runs `mise run generated:hardening:create-tag`. The version comes from the
   Conventional Commits since the last release tag: `feat` gives a minor version, a breaking change
   (`!`) a major version, all the others a patch. It replaces `mise run check-tag`: the new tag is
   always higher than the last one, on a later commit of `main`.
2. `ci` runs the full CI on this commit, with the inputs `release` and `version`. The version comes
   from `create-tag`. The packages use no cache, and the real key signs the repositories.
3. `create-release` runs `mise run generated:hardening:create-release "<tag>"`, with the tag of
   `create-tag`. The release has all the artifacts `dist-*` of the run, and GitHub writes its notes.
4. `publish-package-repos` publishes the repositories of this run on GitHub Pages, unless a newer
   release exists: a run that starts again must not bring old packages back.

The workflow has a queue (`queue: max`): two close merges give two releases, in their order.

### The packages

The job `package` of `ci.yml` builds the packages, one job for each format and Fedora release. It
replaces `_package.yml`, which only the CI called. `mise run local:package` writes the packages in
`dist/`.

### What stays from decision 0005

- The `sign-package-repos` job of the CI signs the repositories: with the real key for a release,
  with a temporary key for a pull request. Thus `test-install` tests the repositories that the
  release publishes. Decision [0006](0006-release-secrets-inherit.md) gives the way of the key.
- A pull request makes the same packages, the same repositories and the same install test.
- No file holds the version.

### The version

Only `create-tag` chooses the version. `ci.yml` gives it to `local:package` and to
`local:sign-package-repos` in `RELEASE_VERSION`. No other task looks for a git tag: two searches
could give two versions. Without `RELEASE_VERSION`, in a pull request or on a computer, the version
is `0.0.0`.

### The tasks

- The tasks of the project are in `mise-tasks/local/`, with the names `local:<task>`.
- The tasks in `mise-tasks/generated/` are copies that Hardening writes: change them in Hardening.
- `generated:hardening:audit` looks for the OSV advisories. `local:audit` keeps what Hardening does
  not have: `cargo audit`, and the same IDs in the two files of accepted advisories.

## Other options

- Keep the tag of a person. Each release is then a task, and the merged changes wait.
- A release only for `feat` and `fix`. The user wants one rule with no exception.
- Sign the repositories in `release.yml`, after the CI, as the model of Hardening does for a package
  that needs a key. `test-install` then tests only the repositories of the temporary key.
- Keep the Cargo cache of the packages on `main`, for the pull requests. A release then uses a cache
  that another run wrote.

## Consequences

- Each merge is public about 10 minutes later, also when it changes only the docs.
- A build out of a release has the version `0.0.0`.
- Nobody pushes a tag. The title of a pull request, and the commits in the body of its squash
  commit, give the version.
- `main` gets one CI run for each commit.
- A tag can have no release, when a check fails. Run the failed jobs again, or merge a fix: the next
  commit gets a new tag.
- The first run of a pull request builds the packages with no cache, in about 7 minutes: only its
  next runs have a cache.
- The Fedora releases are in `mise.toml`, and in the matrices of `package` and of `test-install`, in
  `ci.yml`.
