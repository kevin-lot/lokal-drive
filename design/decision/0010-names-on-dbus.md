# 0010. The names on D-Bus

- Date: 2026-12-31
- Status: accepted

## Context

The names on D-Bus and the ID of the window started with `org.lokaldrive`. The convention of D-Bus
and of the desktop is a domain of the author, written backwards. `lokaldrive.org` is not a domain of
the project: a different person can buy it, and Flathub asks for a proof that the domain is ours.

## Decision

The names start with `me.kevinlot.LokalDrive`, from the domain `kevinlot.me`:

| Name | Value |
|---|---|
| ID of the window, and its `.desktop` file | `me.kevinlot.LokalDrive` |
| Name of the daemon on the bus | `me.kevinlot.LokalDrive.Daemon` |
| Object | `/me/kevinlot/LokalDrive/Daemon` |
| Interface | `me.kevinlot.LokalDrive.Daemon1` |

The daemon does not answer to the old names: two names for each thing would stay in the code for a
problem that a restart corrects.

## Other options

- **Keep `org.lokaldrive`.** It works, but the domain is not ours. The change costs more with each
  new user.
- **`io.github.kevin_lot.LokalDrive`.** Flathub accepts it, but the name depends on the host of the
  repository.

## Consequences

- A script that uses the old interface must use the new one.
- After the upgrade, the old daemon runs until nothing uses the folder. Until then, a new window
  waits on its start page. `systemctl --user restart lokaldrive` ends the wait.
- A window or a file manager that still runs does not find the new daemon. It must restart.
- An icon of the window pinned in the dock must be pinned again.
- The `1` of `Daemon1` is the version of the interface. A change that breaks its clients makes
  `Daemon2`.
