# 0011. A daemon that cannot continue restarts when nothing uses the folder

- Date: 2027-01-01
- Status: accepted

## Context

Three failures did not stop the daemon, and nothing told them:

- A task panicked, for example the uploader. The folder worked, but no change went to Drive.
- The session bus closed. The window, the commands and the file managers could not reach the
  daemon.
- The daemon without its bus also lost its name, the only lock against a second daemon. A second one
  could unmount the folder of the first one and write in the same local state.

A stop at once corrects them, but it cuts the open files: an application can lose its last changes.

## Decision

- Each part that runs until the stop is a `Task`. It can give a `Stop`, the reason to stop. `Tasks`
  makes a `Stop` of a panic.
- After a panic or the end of the bus, the daemon waits as after an upgrade (decision
  [0008](0008-restart-after-an-upgrade.md)): 5 minutes with no use, no upload, and an unmount that
  the kernel accepts. Then it stops with an error, and systemd starts it again (decision
  [0009](0009-restarts-after-a-failure.md)).
- A signal, an eject and a local state that fails stop the daemon at once.
- Only `Folder` unmounts while the daemon runs. Its lock makes the unmount and its mark one step:
  the task that looks for an eject never takes a restart for one.
- The daemon keeps a lock on `daemon.lock`, in the folder of the local state, until the end of the
  mount. The kernel frees it when the process ends, also after a crash.

## Other options

- **A stop at once.** It cuts the open files. The changes that wait are safe in the local state, so
  there is time.
- **Start the task again in the daemon.** A panic is a bug: the state that caused it can still be
  there. A full restart starts from the local state, which is known.
- **Connect to the new bus.** All the clients and the tray must then follow the new connection, for
  a case that is rare.

## Consequences

- While the daemon waits, the work of the stopped task is not done. After one hour, a notification
  tells it. Without the bus, or when the events or the notifications stopped, only the log tells it.
- A bug that comes at each start gives one restart each 5 minutes or more, not a tight loop.
- A new part of the daemon is a `Task`, not a `tokio::spawn`.
