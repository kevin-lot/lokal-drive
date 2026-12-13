# 0005. The CI builds and publishes each release

- Date: 2026-12-07
- Status: replaced by [0007](0007-release-for-each-commit.md)

## Context

Before this decision, the maintainer ran `mise run release` on a local computer. This task
built the packages in containers. Then it created the GitHub release with these packages. Then
the Pages workflow downloaded the packages of the latest release. It signed the dnf and apt
repositories and published them.

This process had these problems:

- The packages came from one computer. The state of this computer can change the result: the
  container engine, the Cargo caches and the local files. No data showed that the packages
  came from the tagged commit.
- On this computer, the build failed with SIGPIPE in the search for the container engine. The
  CI does not have this problem.
- The Pages workflow used the latest release, not the release that started it. If a release
  was not the latest, the repositories got the packages of a different version.
- The CI built and tested the same packages for each pull request.
- The release notes came from CHANGELOG.md. The tag had to be on the commit that added the
  section of the version. Each release needed a pull request that moved *Unreleased* below
  the version. The maintainer could not tag a different commit of `main`.

## Decision

### One workflow

`.github/workflows/release.yml` replaces `pages.yml`. The push of a tag `v*` starts it. The
jobs run in this sequence:

1. `check-tag` runs `mise run check-tag`. This task makes sure that the tag:
   - has the form `v<major>.<minor>.<patch>`;
   - is on a commit of `main`;
   - has a higher version than the last release. If not, the repositories get an older
     version. A user who has the last version then keeps a version that the repositories do
     not have;
   - is on a commit after the commit of the last release. If not, a higher version has older
     code.

   All other commits of `main` are permitted.
2. `ci` runs the full CI on the tagged commit. It calls `ci.yml` through `workflow_call`, with
   the input `release`. The CI does the audit, the checks, the FUSE tests, the packages, the
   signed repositories and the install test. The tag can come some days after the CI run of
   `main`. Thus a new advisory can come out between the two runs. The packages do not use a
   cache.
3. `create-release` creates the GitHub release with the packages of this run. GitHub writes
   the release notes from the titles of the pull requests since the last release
   (`--generate-notes`).
4. `publish-package-repos` publishes the repositories of this run on GitHub Pages.

A workflow that creates a release with `GITHUB_TOKEN` does not start other workflows. Thus the
signature and the publication are in the same workflow as the release.

### One build of the packages

`.github/workflows/_package.yml` builds the packages. Only the CI calls it. The "_" prefix
shows that no event starts it. In a release, the input `release` of the CI stops the use of
the Cargo cache. Thus the packages of a release come only from the tagged commit. The
`test-install` job tests the same packages that the release publishes.

### One signature of the repositories

The `sign-package-repos` job of the CI signs the repositories. For a pull request, it uses a
temporary key. For a release, it uses the real key. Its job then gets the `signing`
environment, and only this job can read the key. Thus `test-install` tests the repositories
that the release publishes, with their real signatures.

A caller cannot send an environment secret to a reusable workflow. Thus the job of the CI
reads the key from its environment.

### The version and the release notes

The version comes only from the tag (`mise run version`). CHANGELOG.md is removed. The GitHub
releases show the history of the changes. The title of each pull request is a Conventional
Commit that the user can understand.

### The task of the maintainer

The maintainer tags a commit of `main` and pushes the tag. A release does not need a pull
request.

## Other options

- Keep the build on the computer of the maintainer. The problems of the context stay.
- A release workflow that starts `pages.yml`. A release that `GITHUB_TOKEN` creates does not
  start a workflow. This option needs a personal token, which is a secret with more rights.
- Use the packages of the CI run of `main`. The release run then depends on a different run,
  and these packages use the cache.
- Run only the audit again for the release. The packages of the release then have no install
  test. Also, the audit job has two definitions.
- No CI run on `main`. The tag can come some days after the merge. The CI of `main` shows a
  problem of the merged code immediately.
- Keep CHANGELOG.md as the source of the release notes. Each release then needs a pull
  request before the tag. Also, the tag must be on a commit that has the section of the
  version.
- Take the release notes from *Unreleased* at the time of the tag. After the release, a pull
  request must move these lines below the version. A pull request that a workflow opens with
  `GITHUB_TOKEN` does not start the CI. Thus `check-all-jobs` stops its merge.

## Consequences

- The release does not need tools or a container engine on the computer of the maintainer.
- The packages of a release and of its repositories are the same files. They come from the
  tagged commit.
- You can run a failed job again from the page of the run: use "Re-run failed jobs". With
  "Re-run all jobs", `create-release` fails, because the release of the tag exists.
- A tag on an incorrect commit stops the workflow before the CI. Remove the tag, then push the
  correct tag.
- The tagged commit gets two CI runs: one for the merge on `main`, and one for the push of the
  tag. The second run can come some days after the first.
- A new advisory stops the release before the publication. Fix the advisory in a pull
  request, then tag a new commit of `main`.
- A change of the package matrix goes only in `_package.yml`.
- The packages do not contain CHANGELOG.md.
