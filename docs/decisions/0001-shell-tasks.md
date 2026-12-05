# 1. The mise tasks are bash scripts with functions, then main

- Date: 2026-12-05
- Status: accepted
- Pull request: [#8](https://github.com/kevin-lot/lokal-drive/pull/8)

## Context

The tasks of `mise-tasks/` build, test and publish the packages. Some of them became long
scripts: `package`, `release` and `test-install`. Their steps were mixed with their checks, and
they read the environment variables in many places. It was hard to see the order of the steps.

## Decision

- Write the tasks in bash, like the scripts that run in the build containers. Do not use Python:
  the CI and the containers have bash, and the tasks call other programs.
- A long task has this layout: the constants, then the functions in alphabetical order, then
  `main`, then `main "$@"`. `main` only lists the steps.
- Read each environment variable once, at the top of the script, into a constant. The functions
  read their arguments and these constants.
- A variable that holds a path ends in `_path`.
- `shfmt` checks the format with the options of `.editorconfig`: 2 spaces, and the operators at
  the start of the next line. `mise run check` runs it after `shellcheck`.

## The version check of `test-install`

`test-install` checks that the installed program has the version of its package.
`lokaldrive --version` prints the full build, `<version>-<release>`, for example
`0.2.4-1.11.g6c0889b`. The RPM adds the Fedora release after a dot: `0.2.4-1.11.g6c0889b.fc45`.

The check accepts only these two forms: the same text, or the same text followed by a dot. A
check of the start of the text is not enough. It accepts the program `0.2.1-1` for the package
`0.2.1-10`. The check also fails when the program prints no version or `0.0.0`.

## Consequences

- Each task reads from top to bottom: what it needs, what it can do, then what it does.
- A new task follows the same layout. `shellcheck` and `shfmt` check it in `mise run check`.
- A change of the output of `lokaldrive --version` needs a change of `same_version` in
  `mise-tasks/test-install`.
