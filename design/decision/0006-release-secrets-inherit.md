# 0006. The Release workflow sends its secrets to the CI

- Date: 2026-12-08
- Status: accepted

## Context

Decision 0005 puts the signature of the repositories in the CI. The Release workflow calls
`ci.yml` through `workflow_call`. The `sign-package-repos` job of the CI gets the `signing`
environment, and reads `REPO_SIGNING_KEY` from it. The Release workflow did not send secrets.
`ci.yml` declared `REPO_SIGNING_KEY` as a secret of `workflow_call`, not required.

In the release of v0.2.8, the job got the `signing` environment, but the key was empty. The
job stopped before the creation of the release. Nothing was published.

## Decision

- The `ci` job of the Release workflow sends its secrets with `secrets: inherit`.
- `ci.yml` does not declare `REPO_SIGNING_KEY` in `workflow_call`.
- zizmor reports `secrets-inherit` for this line. The finding is ignored on the line, with
  the reason: the called workflow is in this repository, at the tagged commit.

The next release shows if this change is sufficient. Only a tag runs this path, because the
`signing` environment accepts only `main` and the `v*` tags.

## Other options

- Sign the repositories in a job of `release.yml`, with `environment: signing`, as
  `pages.yml` did before decision 0005. This works, but then `test-install` tests only the
  repositories of the temporary key, not the repositories that the release publishes.
- Send only `REPO_SIGNING_KEY` from the caller. The caller has no environment, thus it cannot
  read an environment secret.

## Consequences

- `ci.yml` gets all the secrets of the repository in a release. The repository has no secret
  today. A job reads a secret only if the workflow file names it.
- The key stays in the `signing` environment. Only the job with this environment can read it.
- If the next release fails again in `sign-package-repos`, use the first other option.
