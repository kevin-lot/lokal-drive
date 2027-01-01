# Architecture

How Lokal Drive is built, and the rules for new code.

## Crates

| Crate | Function |
|---|---|
| `crates/lokaldrive-core` | The store, the local names, the sync, the uploads, the pins and the cache. No FUSE and no HTTP: the tests use a Drive in memory (`testing.rs`). |
| `crates/lokaldrive-gdrive` | The client of Drive: the login, the requests, the resumable uploads, the trash. It implements the trait `RemoteDrive` of the core. |
| `crates/lokaldrive-fs` | The FUSE filesystem, and the replay of the changes of names. |
| `crates/lokaldrive-exit` | The names of the early exits: `or_error()` on a `Result` and `or_none()` on an `Option`, before each `?`. The other crates use it. |
| `crates/lokaldrive-login` | The values of a Google login, checked once: the ID and the secret of the client, and the two tokens. The program, the client of Drive and the window use it. |
| `crates/lokaldrive-paths` | The paths that the daemon and the window share: the mount point, and the path of an item under it. |
| `crates/lokaldrive-api` | What the daemon and its clients say to each other on D-Bus: the names, and the types in JSON (`Status`, `Prefs`, `TrashItem`). The program and the window use it. |
| `crates/lokaldrive` | The program: the daemon (`lokaldrive mount`), the command line, the D-Bus interface, the tray and the notifications. `integrations/filemanager.py` is the extension of Nautilus and Nemo. |
| `crates/lokaldrive-gui` | The window, in GTK. It reads the folder and calls the daemon on D-Bus. |

## The daemon

One process does the work. The other programs are its clients. They use the D-Bus interface
`me.kevinlot.LokalDrive.Daemon1` (`dbus.rs`) and the extended attributes of the files. No client
changes the store directly. The decision [0010](decision/0010-names-on-dbus.md) gives the names.

The daemon starts in this order (`mount.rs`):

1. It takes its name on the bus. A second daemon stops here.
2. At the first start, it lists all the Drive into the store.
3. It serves the D-Bus interface. `Status` fails until the mount.
4. It mounts the folder. Then `Status` answers.
5. It starts the tasks: the events, the tray, the notifications, the uploader, the keeper and the
   poll.

When the user ejects the folder, the daemon stops with success. Thus systemd does not start it
again. The watchdog of systemd restarts a frozen daemon. The decision
[0009](decision/0009-restarts-after-a-failure.md) gives the restarts after a failure.

When a package replaces the program, the daemon (`upgrade.rs`) waits until nothing uses the folder,
unmounts it and asks systemd for a restart. A listing of a folder is a use too. The decision
[0008](decision/0008-restart-after-an-upgrade.md) gives the conditions and their reasons.

## The errors

The error types use `thiserror`. No code uses `anyhow`, and only a test helper can have a `String`
as the error of a `Result`. The rules of the programs (`crates/lokaldrive` and
`crates/lokaldrive-gui`):

- A module that can fail has an `enum` with one variant for each failure, such as `MountError`.
  `CommandError` (`main.rs`) groups them: a command shows it after `error:`.
- The window shows the message of a `CallError` (`daemon.rs`) or of a `SetupError` (`setup.rs`)
  as it is, without the name of the D-Bus error.
- The message of a variant contains the message of its cause. Show an error with `{error}`, not
  with its chain of sources: the cause would show two times.
- `#[from]` is only for an error type of this project. For the others, as `io::Error`, write
  `.map_err(…)`: the line tells what failed.

The text of an error is only for the user: no code compares it. `RemoteCause` tells the failures of
Drive that a caller handles apart, and the `login` field of `Status` gives the state of the login to
the window.

The other crates have one general variant for an error of a library (`DriveError::Io`,
`StateError::Sqlite`), with `#[from]`. The program adds what it did.

## The store

The store (`store.rs`) is a SQLite database with the full tree of My Drive. The filesystem reads
it, so a folder shows without the network. An inode is never used again.

- `Db::write_nodes` is the only way to write to the table `nodes`. It puts the inodes in a
  journal and wakes the events task. Only a write that changes no state and no status can stay
  out of the journal: today, the time of access (`Store::touch`).
- A new method that writes to `nodes` goes into the test
  `each_write_to_the_nodes_is_in_the_journal`.
- Do not keep the lock of the store for a long batch: FUSE waits for it.

## The network

`Connectivity` (`connectivity.rs`) holds one state for all the daemon: online or offline. Each
request to Drive sets it. The reasons are in the decision
[0002](decision/0002-connectivity.md).

- A request to Drive goes through `DriveClient::send_once` or `DriveClient::send_with`.
- `send_with` tries again after a rate limit or a server error, 6 tries at most. It does not try
  again a request without an answer, or after 501 and 505. After 401, it gets a new access token one
  time.
- A new error type tells `DriveError::reach` if Google answered.
- A loop that tries again after failures calls `Connectivity::wait_for_retry` with the type of its
  failures (`PassFailures`).

| Failures of the pass | Wait before the next pass |
|---|---|
| None | A wake-up. |
| The state is offline. | The return of the network, or a wake-up. |
| A request got no answer, and the state is online again. | 10 seconds. |
| Each failure got an answer. | 30 seconds, then two times longer after each failed pass, up to 15 minutes. |

A wake-up, or a loss and a return of the network, also ends the last two waits.

## From Drive to the folder

The poll (`sync_loop` in `mount.rs`) reads the change log of Drive at the interval of the
preferences, or every 10 seconds when the state is offline. After each `full_resync_interval` of
the configuration, a full list of the Drive checks the store. When this list fails, the poll reads
the change log in the same cycle, and the next full list waits for one hour.

Each change has its own savepoint. A change that fails is written in the log and left out: it does
not stop the others.

### The replay of the names

A FUSE notification makes no inotify event. Thus the daemon replays each change of a name as a
system call in the mount (`reveal.rs`), and the open folders show it. The decision
[0004](decision/0004-replay-through-the-mount.md) gives the steps and their reasons.

- The filesystem knows the thread of the replay. A request of this thread never changes Drive.
- A new request handler that changes names checks `Reveal::is_revealer` first.
- Do not call `Invalidator::apply` from a request handler of FUSE: the kernel can wait for the
  daemon.
- Before the unmount, the daemon stops the replay: a system call in the mount keeps it busy.
- There is no replay in a read-only mount, or with a kernel before Linux 6.8. There, a new item
  needs a reload of the folder.
- A cycle of names, for example an exchange of two names, can also need a reload.

## From the folder to Drive

The filesystem writes the local changes in the store. The uploader (`upload.rs`) sends the state
of each item, not a list of operations: ten saves of a file are one upload. A file leaves when
nothing wrote to it for 2 seconds. A pass sends the folders, the contents, the renames, then the
deletions.

- A file that is deleted or replaced while a program has it open stays writable for this program,
  as on a local disk. Its writes go nowhere: the last close frees the content.
- `fsync` puts the content of the file and its row in the store on the disk. On a folder, it does
  the same for the renames. The other writes of the store wait for the next checkpoint of SQLite: a
  power cut can lose them.
- Some editors rename `a.txt` to `a.txt~`, then write a new `a.txt`. The copy is not sent. The new
  file takes the Drive file of the copy, so its shares and its versions stay. When the copy is
  deleted and no new file came, the Drive file goes to the trash.
- A deletion goes to the Drive trash. Above the limit of the preferences, the deletions wait for
  the user, who confirms the exact list shown. The store keeps the confirmation until each one is
  sent.
- Each state that Drive gives has a version, which grows. The store refuses a state older than its
  own: the answers of Drive do not come in the order of its changes.
- A state of Drive is a doubt when its item has a deletion to send, or a copy in the desktop trash:
  it can be older than the deletion. The store notes the ID (`doubts`), and applies nothing. When
  Drive has the deletion, the task of the polls reads the item again, and applies what Drive says.
- A copy in the desktop trash keeps its local work, with the version that it started from. When
  Drive restores the item, this work goes to Drive, with the usual rule for a conflict.
- The uploader notes the Drive ID of a new item (`files.generateIds`) in the store before it sends
  the item. When the answer is lost, the next try looks for the item by this ID: no duplicate.
- When the two sides changed, the local version becomes a conflict copy. The same md5 on the two
  sides is no conflict: the answer to the upload was lost.
- While a program has a file open for writing, its content here is the content for all the programs
  (`holds.rs`). A new version of Drive waits for the last close. A write then makes a conflict copy.
  When Drive removes the file during this time, the file stays here and goes back to Drive as new.
- The uploader notes the md5 of a content (`sent_md5`) before it sends it. When the answer is lost
  and the file changes again, the next try knows that the content on Drive is its own: no conflict.
- A file larger than 5 MiB uses a resumable session (`resumable.rs`). After a failure, the next
  try sends only the remaining bytes, if the file did not change and the session is younger than
  6 days.
- The address of a session is sufficient to write the file: it is a credential. It stays in
  memory. Do not write it on the disk or in a log.

## The contents

- The cache (`cache.rs`) downloads a file when an application opens it. The application can read
  the first bytes during the download. A download goes to a `.part` file. Its md5 is checked, then
  the file gets its name.
- When the cache is full, the contents not used for the longest time go first. The pinned files do not count.
- When Drive does not answer before the first data, the read tries again every 2 seconds, for 15
  seconds at most. After the first data, a loss of the network stops the download.
- The keeper (`pins.rs`) downloads the pinned files that are missing.

## The signals

Nothing polls the daemon. The events task (`events.rs`) sends two signals. The decision
[0003](decision/0003-change-signals.md) gives the reasons.

| Signal | Contents | When |
|---|---|---|
| `StatesChanged` | The absolute paths of the files whose state changed, 1000 at most in one signal. | 500 ms after the first change: one batch for many changes. |
| `StatusChanged` | The JSON of `Status`. | After the mount, then when the status changes, at most once in 2 seconds. |

The tray and the notifications are in the daemon. They follow a `watch` channel of the same task.

A part that changes the status wakes the events task (`notify_one`). A client follows these rules:

- Subscribe first, then read the state. D-Bus does not send a signal again to a late client.
- When the daemon stops (`NameOwnerChanged`), read all the states again: the folder is not
  available.
- When a new daemon starts, wait for its first `StatusChanged`, then read all the states again.
  The daemon takes its name before the mount.
- The paths of the signals are real paths, without symbolic links. The methods of the daemon also
  accept the path of the configuration.

## Tests

| Test | What it checks |
|---|---|
| The `mod tests` of each file | The rules of the module, with a Drive in memory or a local mock of Google. |
| `lokaldrive-fs/src/mount_tests.rs` | Real FUSE mounts, with the inotify events of the replay. |
| `lokaldrive/tests/daemon.rs` | The full daemon, with a fake Google and a private bus. |
| `lokaldrive/integrations` | The extension, with a fake file manager. |

The hooks of the tests (`LOKALDRIVE_TEST_GOOGLE`, `LOKALDRIVE_TEST_CALL_TIMEOUT_MS`,
`LOKALDRIVE_TEST_UPGRADE_MS`) are in debug builds only: in a release, the first one would send the login to a different server.
