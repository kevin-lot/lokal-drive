# 0014. The CI builds and publishes a release for each commit of `main`
- Date: 2027-01-01
- Status: accepted

## Context

This decision replaces 0005, 0006 and 0007.

At first, the maintainer ran a release task on a local computer. It built the packages in containers
and created the GitHub release. Then the Pages workflow downloaded the latest release, signed the dnf
and apt repositories and published them. This process had these problems:

- The packages came from one computer. Its container engine, its caches and its local files could
  change the result. Nothing proved that the packages came from the tagged commit.
- The Pages workflow used the latest release, not the release that started it. For a release that was
  not the latest, the repositories got the packages of another version.
- A person chose the version and pushed the tag. A merged change waited for the next tag.
- `main` got two full CI runs: one for the merge, and one for the tag.
- The release notes came from `CHANGELOG.md`. Each release needed a pull request that moved
  *Unreleased* below the version, and the tag had to be on that commit.

## Decision

### The release

`.github/workflows/release.yml` runs on a push to `main`. Its jobs run in this sequence:

1. `create-tag` runs `mise run generated:hardening:create-tag`. The version comes from the
   Conventional Commits since the last release tag: `feat` gives a minor version, a breaking change
   (`!`) a major version, all the others a patch. The new tag is always higher than the last one, on
   a later commit of `main`.
2. `ci` runs the full CI on this commit, with the inputs `release` and `version`. The packages use no
   cache, and the real key signs the repositories.
3. `create-release` runs `mise run generated:hardening:create-release "<tag>"`. The release has all
   the artifacts `dist-*` of the run, and GitHub writes its notes from the titles of the pull requests.
4. `publish-package-repos` publishes the repositories of this run on GitHub Pages, unless a newer
   release exists: a run that starts again must not bring old packages back.

The workflow has a queue (`queue: max`): two close merges give two releases, in their order.

A workflow that creates a release with `GITHUB_TOKEN` does not start other workflows. Thus the
signature and the publication are in the same workflow as the release.

### The packages

The job `package` of `ci.yml` builds the packages, one job for each format and Fedora release. The
`test-install` job tests the same packages that the release publishes. `mise run local:package`
writes them in `dist/`.

### The signature of the repositories

The `sign-package-repos` job of the CI signs the repositories: with the real key for a release, with a
temporary key for a pull request. Thus `test-install` tests the repositories that the release
publishes, with their real signatures. Only this job can read the real key.

A caller cannot send an environment secret to a reusable workflow, and a called workflow gets no
secret that the caller does not send. Thus the `ci` job of `release.yml` sends its secrets with
`secrets: inherit`, and `ci.yml` does not declare the key. zizmor reports `secrets-inherit` for this
line. The finding is ignored on the line: the called workflow is in this repository, at the same
commit.

### The version

Only `create-tag` chooses the version. `ci.yml` gives it to `local:package` and to
`local:sign-package-repos` in `RELEASE_VERSION`. No other task looks for a git tag: two searches
could give two versions. Without `RELEASE_VERSION`, in a pull request or on a computer, the version is
`0.0.0`. No file holds the version, and `CHANGELOG.md` does not exist.

### The tasks

- The tasks of the project are in `mise-tasks/local/`, with the names `local:<task>`.
- The tasks in `mise-tasks/generated/` are copies that Hardening writes: change them in Hardening.
- `generated:hardening:audit` looks for the OSV advisories. `local:audit` keeps what Hardening does
  not have: `cargo audit`, and the same IDs in the two files of accepted advisories.

## Other options

- Keep the build on the computer of the maintainer. The problems of the context stay.
- Keep the tag of a person. Each release is then a task, and the merged changes wait.
- A release only for `feat` and `fix`. The user wants one rule with no exception.
- A release workflow that starts a separate Pages workflow. A release that `GITHUB_TOKEN` creates does
  not start a workflow. This option needs a personal token, which is a secret with more rights.
- Use the packages of the CI run of `main`. The release then depends on another run, and these packages
  use the cache.
- Run only the audit again for the release. The packages of the release then have no install test, and
  the audit job has two definitions.
- Keep the Cargo cache of the packages on `main`, for the pull requests. A release then uses a cache
  that another run wrote.
- Keep `CHANGELOG.md` as the source of the release notes, or take the notes from *Unreleased*. Each
  release then needs a pull request. A pull request that a workflow opens with `GITHUB_TOKEN` does not
  start the CI, so `check-all-jobs` stops its merge.
- Sign the repositories in a job of `release.yml`, after the CI. This works, but then `test-install`
  tests only the repositories of the temporary key. It is the fallback if `secrets: inherit` fails.
- Send only the key from the caller. The caller has no environment, thus it cannot read an environment
  secret.

## Consequences

- The release needs no tool and no container engine on the computer of the maintainer. Nobody pushes a
  tag.
- The packages of a release and of its repositories are the same files, from the released commit.
- Each merge is public about 10 minutes later, also when it changes only the docs. `main` gets one CI
  run for each commit.
- A build out of a release has the version `0.0.0`.
- The title of a pull request, and the commits in the body of its squash commit, give the version.
- `ci.yml` gets all the secrets of the repository in a release. A job reads a secret only if the
  workflow file names it.
- A tag can have no release, when a check fails. Run the failed jobs again, or merge a fix: the next
  commit gets a new tag. With "Re-run all jobs", `create-release` fails, because the release exists.
- A new advisory stops the release before the publication. Fix it in a pull request.
- The first run of a pull request builds the packages with no cache, in about 7 minutes: only its
  next runs have a cache.
- The Fedora releases are in `mise.toml`, and in the matrices of `package` and of `test-install`, in
  `ci.yml`.
