# 0001. The mise tasks are bash scripts with functions, then main

- Date: 2026-12-05
- Status: accepted
- Pull request: [#8](https://github.com/kevin-lot/lokal-drive/pull/8)

## Context

The tasks in `mise-tasks/` build, test and publish the packages. Some tasks became long
scripts: `package`, `release` and `test-install`.

- Their steps and their checks were mixed.
- They read the environment variables in many places.
- The order of the steps was not clear.

## Decision

### The layout of a task

- Write the tasks in bash, like the scripts in the build containers.
- A long task has this layout:
  1. The constants.
  2. The functions, in alphabetical order.
  3. `main`. It only lists the steps.
  4. `main "$@"`.
- Read each environment variable one time, at the top of the script, into a constant.
- The functions read only their arguments and these constants.
- The name of a variable that holds a path ends in `_path`.
- `shfmt` checks the format with the options of `.editorconfig`. `mise run check` runs it after
  `shellcheck`.

### The version check of `test-install`

`test-install` makes sure that the installed program has the version of its package.

- `lokaldrive --version` shows the full build: `<version>-<release>`, for example
  `0.2.4-1.11.g6c0889b`.
- The RPM adds the Fedora release after a dot: `0.2.4-1.11.g6c0889b.fc45`.

The check accepts only two forms:

- the same text;
- the same text, then a dot.

The check fails when the program shows no version, or `0.0.0`.

## Other options

| Option | Why we did not choose it |
| --- | --- |
| A check of the start of the version | It accepts the program `0.2.1-1` for the package `0.2.1-10`. |
| Tasks in Python | The CI and the containers have bash. The tasks call other programs. |

## Consequences

- Each task reads from top to bottom: what it needs, what it can do, then what it does.
- A new task has the same layout. `shellcheck` and `shfmt` check it in `mise run check`.
- A change of the output of `lokaldrive --version` needs a change of `same_version` in
  `mise-tasks/test-install`.
