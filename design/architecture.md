# Architecture

The parts of Lokal Drive, and the rules that go through more than one part. What one file does is in
the comment at its top, and the reasons are in the decision records. Add a line here only when no
file and no decision can say it: first, look for a rule here that the new case can join.

## Crates

| Crate | Function |
|---|---|
| `lokaldrive-core` | The store, the sync, the uploads, the pins and the cache. No FUSE and no HTTP. |
| `lokaldrive-gdrive` | The client of Drive. It implements the trait `RemoteDrive` of the core. |
| `lokaldrive-fs` | The FUSE filesystem, and the replay of the changes of names. |
| `lokaldrive` | The program: the daemon, the command line, D-Bus, the tray, the notifications. |
| `lokaldrive-gui` | The window, in GTK. |
| `lokaldrive-api`, `lokaldrive-paths`, `lokaldrive-login` | What the daemon, the window and the client of Drive share: the D-Bus types, the paths, the values of a login. |
| `lokaldrive-exit` | `or_error()` and `or_none()`, before each `?`. |

`crates/lokaldrive/integrations/filemanager.py` is the extension of Nautilus and Nemo.

## One daemon, and its clients

Only the daemon changes the store. The window, the commands and the file managers use its D-Bus
interface and the extended attributes of the files.

```text
Google Drive ◄── uploader ◄── store (SQLite) ◄── filesystem (FUSE) ◄── applications
      │                        ▲     │
      ├── poll ────────────────┘     └── events ──► D-Bus signals, tray, notifications, systemd
      └── downloads ──► cache ──► filesystem
```

- **Start:** the daemon takes its name on the bus and the lock of the local state. It lists the Drive
  at the first start, serves D-Bus, mounts the folder, then starts its tasks. `Status` fails until
  the mount.
- **Tasks:** each part that runs until the stop is a `Task` (`tasks.rs`). It can give a `Stop`, the
  reason to stop the daemon. A panic is one too.
- **Stop:** a restart waits until nothing uses the folder (`folder.rs`): the open files are not cut.
  An eject is a success, so systemd does not start the daemon again. See the decisions
  [0008](decision/0008-restart-after-an-upgrade.md) for an upgrade,
  [0011](decision/0011-restart-of-a-daemon-that-cannot-continue.md) for a part that stops, and
  [0009](decision/0009-restarts-after-a-failure.md) for a failure.

## Nothing is lost

The folder and Drive change at the same time, and an answer can be late or lost. These rules hold for
each new case:

- **The store has the truth.** A local change is in the store before its request. The uploader sends
  the state of an item, not a list of operations. A change waits for the ones that it needs
  ([0014](decision/0014-one-table-for-each-side.md)).
- **The newest state wins.** Each state of Drive has a version, and the store refuses an older one.
- **A local deletion wins until Drive has it.** A state that can be older than a deletion is not
  applied: the poll reads the item again after the deletion (`is_doubtful`). The same rule protects the
  copies in the desktop trash.
- **Local work stays.** Drive never replaces a content that is not sent, or that a program has open
  for writing (`holds.rs`). When the two sides changed, the local version becomes a conflict copy.
  When Drive removed the item, the local version goes back as new.
- **A request can be sent again.** The uploader notes the ID of a new item and the md5 of a content
  before it sends them. The next try knows its own work: no duplicate, and no false conflict.
- **A deletion can be undone.** It goes to the Drive trash. Above the limit of the preferences, the
  user confirms the exact list.

## Rules for new code

| When the code… | It must… | Reason |
|---|---|---|
| writes to the local state | use the owner of the table, and go into the test of the journal | [0014](decision/0014-one-table-for-each-side.md) |
| changes the status | wake the events task | [0003](decision/0003-change-signals.md) |
| shows the state in the daemon | be a `Task` with a receiver of the `Status` | [0012](decision/0012-one-status-for-all-the-readers.md) |
| is a client of the daemon | subscribe first, then read the state | [0003](decision/0003-change-signals.md) |
| runs until the stop of the daemon | be a `Task`, started in `Mounted::start` | A panic in `tokio::spawn` is silent. |
| sends a request to Drive | use `send_once` or `send_with` | [0002](decision/0002-connectivity.md) |
| tries again after a failure | wait with `Connectivity::wait_for_retry` | [0002](decision/0002-connectivity.md) |
| waits in a request of the kernel | use `Caller::wait`, before it reads the state to change | [0013](decision/0013-requests-as-tasks.md) |
| syncs the disk, or uses the folder through the mount | use `spawn_blocking` | [0013](decision/0013-requests-as-tasks.md) |
| changes names in a FUSE handler | check `Reveal::is_revealer` first | [0004](decision/0004-replay-through-the-mount.md) |
| does a long batch in the store | free the lock between its parts | FUSE waits for this lock. |
| handles a failure of Drive | read its `RemoteCause`, never its text | The text is only for the user. |
| has the address of an upload session | keep it in memory, out of the disk and the logs | It is a credential. |

## Tests

The modules use a Drive in memory (`testing.rs`) or a local mock of Google. `mount_tests.rs` makes
real FUSE mounts, and `tests/daemon.rs` runs the full daemon on a private bus. The hooks of the tests
are in debug builds only: in a release, one of them could send the login to another server.
