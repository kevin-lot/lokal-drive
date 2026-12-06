# 0003. The daemon signals its changes on D-Bus, and the clients follow them

- Date: 2026-12-06
- Status: accepted
- Pull request: [#14](https://github.com/kevin-lot/lokal-drive/pull/14)

## Context

The clients of the daemon did not know when a state changed.

| Client | What it did before this decision |
| --- | --- |
| Nautilus and Nemo | They read the state of a file once. A new state showed only after a new visit of the folder. |
| Window, status | It called `Status` every 5 seconds. |
| Window, tree | It read the state of the rows on screen every 2 seconds. |
| Window, start | It called `Status` and `systemctl show` every 2 seconds. |
| Tray, notifications | They read the reports every 5 seconds. |

Thus the file managers showed old states. The other clients used the processor and D-Bus
when nothing changed. A change showed after a delay of up to 5 seconds.

## Decision

### One write point in the store

- `Db::write_nodes` is the only way to write to the table `nodes`.
- It adds `RETURNING nodes.inode` to the statement. It keeps the inodes in a journal.
- It wakes the events task (`Store::notify_changes`).
- A test calls each public method that writes to `nodes`. It checks the journal.
- Exception: `Store::touch` writes only the time of access. This time changes no state and no
  status. Each open of a file calls `touch`. Thus `touch` does not go into the journal.

### The events task of the daemon

These parts wake the events task:

- the store, through its journal;
- the uploader and the keeper, when their reports change;
- the poll, after each result and after a new quota;
- the preferences;
- `Connectivity`, when the network goes or comes back.

The daemon serves its D-Bus interface before the mount. Thus the file managers can act on
the folder as soon as they see it. `Status` fails until the mount: a client that reads the
status then also sees the files. The events task starts after the mount. It sends `StatusChanged` at once:
this signal tells that the folder is ready.

After a wake-up, the task waits 500 ms. Thus it sends one signal for many changes, for example
a pin of a large folder. Then it does these steps:

1. It reads the state of each changed file (`Node::availability`). It locks the store for 500
   files at most. Thus FUSE does not wait for a large batch.
2. It sends `StatesChanged(paths)` with the absolute paths of the files whose state changed.
   One signal has 1000 paths at most.
3. It asks for a read of the status. Each read scans the whole store. Thus the task reads the
   status at most once in 2 seconds.

When the read of the status is due, the task does these steps:

1. It sends `StatusChanged(status)` with the JSON of `Status`, if the status changed.
2. It wakes the tray and the notifications (a `watch` channel).

The paths use the real path of the mount point, without symbolic links. The mount table and
the file managers use this path. The methods of the daemon also accept the path of the config.
The extension of the file managers keeps the real path of each file that it shows.

The task keeps the last state that it sent for 100,000 files at most. After that, it forgets
them. Then each file is sent once more.

The first listing of the Drive comes before the mount. No client shows these files. Thus the
daemon empties the journal before the events task starts.

`Status.online` comes from `Connectivity` (decision [0002](0002-connectivity.md)).

### The clients

| Client | Follows |
| --- | --- |
| Nautilus and Nemo | `StatesChanged`: `FileInfo.lookup`, then `invalidate_extension_info`. A stop, or the first `StatusChanged` of a new daemon: all the files that it showed. |
| Window, status | `StatusChanged`. `NameOwnerChanged`: "stopped", or "starting" until the first `StatusChanged`. |
| Window, tree | `StatesChanged` for its rows. A stop, or the first `StatusChanged` of a new daemon: all the rows. |
| Window, start | `NameOwnerChanged`, `StatusChanged`, and `PropertiesChanged` of the unit in systemd. The window subscribes to systemd only while it starts the service. |
| Tray, notifications | The `watch` channel of the events task. |
| Command line | No change: each command is one call. |

### The rules for a client

- Subscribe first, then read the state. Thus no change comes between the read and the
  subscription.
- D-Bus keeps the order of the signals of one sender. It does not send them again to a late
  client.
- When the daemon stops, read all the states again. The folder is not available.
- When a new daemon starts, wait for its first `StatusChanged`. Then read all the states again.
  The daemon takes its name before the mount. A new daemon does not know what the client shows.

### A daemon that is stopped or frozen

- The bus sends `NameOwnerChanged` when the daemon stops.
- The watchdog of systemd (`WatchdogSec=60`) restarts a frozen daemon.
- The window shows "not responding" only when a call of the user is slow (`STATUS_SLOW`).

## Other options

| Option | Why we did not choose it |
| --- | --- |
| A hook of SQLite (`update_hook`) | It puts logic in the database. Use it only as a last solution. |
| A check of the order of the writes in `order-check` | Too much for one rule. Also, this tool must leave the project. |
| A heartbeat signal of the daemon | It is not the usage on Linux. The bus and systemd already tell a stop. |
| The inotify events of the folder | FUSE does not send them for a change of state. The state is an attribute, not the content. |
| A registry of the shown files with weak references | Python drops the wrappers of PyGObject. Thus the weak references die too early. |

## Consequences

- A change of state shows after about 500 ms in the file managers and in the window. A change
  of the status shows after 2 seconds at most.
- Nothing polls the daemon. Only the text "2 min ago" of the window has a clock.
- The paths of the changed files go on the session bus. Only the programs of the user see
  them. They can already read the folder.
- New code that writes to `nodes` must use `write_nodes`. Add the new method to the test of
  the journal. Only a write that changes no state and no status can stay out of the journal.
- A new part that changes the status must wake the events task (`notify_one`).
- A new client must follow the rules for a client above.
