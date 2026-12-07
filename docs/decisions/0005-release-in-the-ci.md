# 0005. The CI builds and publishes each release

- Date: 2026-12-07
- Status: proposed

## Context

Before this decision, `mise run release` ran on the computer of the maintainer. It built the
packages in containers, and it created the GitHub release with them. Then the Pages workflow
downloaded the packages of the latest release, signed the dnf and apt repositories, and
published them.

This had these problems:

- The packages came from one computer. Its state (container engine, Cargo caches, local
  files) could change the result. Nothing showed that the packages came from the tagged commit.
- The build failed on this computer for a reason that the CI does not have: SIGPIPE in the
  search for the container engine.
- The Pages workflow took the latest release, not the release that started it. A release that
  is not the latest gave the repositories of another version.
- The CI already built and tested the same packages at each pull request.
- The notes came from CHANGELOG.md. The tag had to be on the commit that added the section of
  the version. Each release needed a pull request that moved *Unreleased* below the version,
  and the maintainer could not tag another commit of `main`.

## Decision

### One workflow

`.github/workflows/release.yml` replaces `pages.yml`. The push of a tag `v*` starts it. Its
jobs, in this order:

1. `check-tag`: `mise run check-tag` checks that the tag:
   - is `v<major>.<minor>.<patch>`;
   - is on a commit of `main`;
   - is higher than the last release. Else the repositories would get an older version, and a
     user who has the last version would keep it without its packages in the repositories;
   - is on a commit after the commit of the last release. Else a higher version would have
     older code.

   Any other commit of `main` is permitted.
2. `ci`: the whole CI (`ci.yml`, through `workflow_call`, input `release`) on the tagged
   commit: audit, checks, FUSE tests, packages, signed repositories and their install test.
   The tag can come days after the CI run of `main`, and a new advisory can come out between
   the two runs. The packages are built without a cache.
3. `create-release`: creates the GitHub release with the packages of this run. GitHub writes the
   notes from the titles of the pull requests since the last release (`--generate-notes`).
4. `publish-package-repos`: publishes the repositories of this run on GitHub Pages.

A release that a workflow creates with `GITHUB_TOKEN` starts no other workflow. Thus the signing
and the publication are in the same workflow as the release.

### One build of the packages

`.github/workflows/_package.yml` builds the packages. Only the CI calls it: the "_" prefix
shows that nothing else starts it. The input `release` of the CI turns off the Cargo cache:
the packages of a release come only from the tagged commit. The packages that `test-install`
tests are the packages that the release publishes.

### One signature of the repositories

The `sign-package-repos` job of the CI signs the repositories. In a pull request, it uses a throwaway
key. In a release, it uses the real key: its job gets the `signing` environment, and only this
job can read the key. Thus `test-install` checks the repositories that the release publishes,
with their real signatures. An environment secret cannot go from a caller to a reusable
workflow: the job of the CI reads it from its environment.

### The version and the notes

The version comes from the tag only (`mise run version`). CHANGELOG.md is removed: the GitHub
releases are the history of the changes. The title of each pull request is a Conventional
Commit that the user understands.

### The task of the maintainer

The maintainer tags a commit of `main` and pushes the tag. There is no pull request of the
release.

## Other options

- Keep CHANGELOG.md as the source of the notes: each release needs a pull request before the
  tag, and the tag must be on a commit that has the section of the version.
- Take the notes from *Unreleased* at the tag: after the release, a pull request must move these
  lines below the version. A pull request that the workflow opens with `GITHUB_TOKEN` starts no
  CI, so `check-all-jobs` blocks its merge.

- Keep the build on the computer of the maintainer: the problems of the context stay.
- A release workflow that starts `pages.yml`: the release event of `GITHUB_TOKEN` starts no
  workflow. A personal token would be necessary, and it is a secret with more rights.
- Use the packages of the CI run of `main`: the tag run would depend on another run, and its
  packages use the cache.
- Run only the audit again at the release: the packages of the release would have no install
  test, and two definitions of the audit job would be necessary.
- No CI run on `main`: the tag can come days after the merge. The CI of `main` shows a problem
  of the merged code at once.

## Consequences

- The release needs no tool and no container engine on the computer of the maintainer.
- The packages of a release and of its repositories are the same files, from the tagged commit.
- A failed job can run again from the page of the run. A tag on a wrong commit stops the
  workflow before the build: remove the tag, then push the correct tag.
- The tagged commit gets two CI runs: one at the merge on `main`, one at the push of the tag,
  maybe days later.
- A new advisory stops the release before its publication. Fix it in a pull request, then tag
  a new commit of `main`.
- A change of the package matrix goes in `_package.yml` only.
- The packages do not contain CHANGELOG.md any more.
