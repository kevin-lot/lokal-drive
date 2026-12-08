# Lokal Drive design

The docs for the developers and the agents: how the project is built, and why.

## Decisions

The decision records, one file for each decision, in [decision/](decision).

- [0001](decision/0001-shell-tasks.md): the mise tasks are bash scripts with functions, then
  main.
- [0002](decision/0002-connectivity.md): one connectivity state, and waits that follow it.
- [0003](decision/0003-change-signals.md): the daemon signals its changes on D-Bus, and the
  clients follow them.
- [0004](decision/0004-replay-through-the-mount.md): the daemon replays the changes of names
  through the mount.
- [0005](decision/0005-release-in-the-ci.md): the CI builds and publishes each release.
- [0006](decision/0006-release-secrets-inherit.md): the Release workflow sends its secrets to
  the CI.
