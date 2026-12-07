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

## Decision

### One workflow

`.github/workflows/release.yml` replaces `pages.yml`. The push of a tag `v*` starts it. Its
jobs, in this order:

1. `notes`: `mise run release-notes` checks that the tag is on the release commit of `main`
   and that *Unreleased* is empty. It writes the notes from CHANGELOG.md.
2. `package`: builds the packages, without a cache.
3. `release`: creates the GitHub release with the notes and the packages.
4. `sign`: signs the repositories with the packages of this run.
5. `publish`: publishes the repositories on GitHub Pages.

A release that a workflow creates with `GITHUB_TOKEN` starts no other workflow. Thus the signing
and the publication are in the same workflow as the release.

### One build of the packages

`.github/workflows/package.yml` builds the packages. The CI and the Release workflow call it.
The CI uses the Cargo cache. The release does not: its packages come only from the tagged commit.

### The task of the maintainer

The maintainer merges the pull request of the release, then pushes the tag on its merge commit.
`mise run release-notes` can check the tag before the push.

## Other options

- Keep the build on the computer of the maintainer: the problems of the context stay.
- A release workflow that starts `pages.yml`: the release event of `GITHUB_TOKEN` starts no
  workflow. A personal token would be necessary, and it is a secret with more rights.
- Use the packages of the CI run of `main`: the tag run would depend on another run, and its
  packages use the cache.

## Consequences

- The release needs no tool and no container engine on the computer of the maintainer.
- The packages of a release and of its repositories are the same files, from the tagged commit.
- A failed job can run again from the page of the run. A tag on a wrong commit stops the
  workflow before the build: remove the tag, then push the correct tag.
- A change of the package matrix goes in `package.yml` only.
