# 0009. The restarts after a failure

- Date: 2026-12-23
- Status: accepted

## Context

systemd started the daemon again 15 seconds after each failure, and gave up after 10 starts in
5 minutes. This was not good in these cases:

- The network or the keyring came back after one second: the folder was absent for 15 seconds.
- The computer had no network at the first start: after 10 tries, the daemon stayed stopped.
- The folder was not empty, or `config.toml` was not correct: each new start failed the same way.
- The computer had no free memory: the start was longer than the default limit of the distribution
  (45 seconds on Fedora), and systemd killed it. A daemon killed after the mount leaves a dead
  mount.

## Decision

### The delays

`RestartSec=2`, `RestartSteps=4` and `RestartMaxDelaySec=60`: systemd waits 2, 5, 11, 26, then
60 seconds. With these delays, 10 starts take more than 5 minutes: `StartLimitBurst=10` stops only
a loop that systemd does not slow down.

### The failures that only the user can correct

The daemon stops with the exit code 78 (`EX_CONFIG`), and `RestartPreventExitStatus=78` tells
systemd not to start it again. `MountError::is_permanent` gives the list. All the other failures
start the daemon again.

### The start

- `TimeoutStartSec=90` gives the same limit on each distribution. The first listing asks for more
  time while it runs.
- The daemon listens to the stop signals before it mounts the folder. A stop during the start
  unmounts the folder.

## Other options

- `Restart=always`. An eject of the folder is a stop with success: it must stay a stop.
- `StartLimitIntervalSec=0`. A systemd without `RestartSteps` would start the daemon each
  2 seconds for ever.
- `OOMScoreAdjust`, to protect the daemon when there is no free memory. A user service cannot get a
  lower score than its manager.

## Consequences

- systemd 254 or later is necessary for the longer delays. Debian 13, Ubuntu 24.04 and Fedora have
  it.
- systemd counts the restarts until the next start by hand: after 4 failures in one session, each
  new failure waits 60 seconds.
- Decision [0008](0008-restart-after-an-upgrade.md) tells of a restart after 15 seconds when
  `systemctl` fails: it is now 2 seconds or more.
- A new variant of `MountError` that only the user can correct goes in `is_permanent`.
