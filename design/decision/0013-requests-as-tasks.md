# 0013. A request of the kernel is a task, and its wait keeps no thread

- Date: 2027-01-01
- Status: accepted

## Context

The daemon answered the kernel with 8 threads. A request for a content that is not here yet kept its
thread until the end of the download. With 8 such requests, the folder did not answer any more. The
replay of the changes waited too, so the poll stopped. The watchdog of systemd did not see it.

The kernel had a limit too: 16 reads in the background, the default of `fuser`. When 16 reads waited,
it kept the next ones, also those of a file that is on this device.

## Decision

- The filesystem is an `AsyncFilesystem` of `fuser`. Each request is a task of the runtime of the
  daemon.
- `Caller` is the process that makes a request. `Caller::wait` is the only way for a request to
  wait. A wait ends with:
  - the content, or its failure;
  - the death of the process (`EINTR`);
  - the stop of the daemon (`EIO`).
- A signal that the process handles does not end the wait. A local file gives no `EINTR` to a read,
  and few programs expect it.
- A request waits first. Then it reads the store again, and acts with no other wait.
- The kernel can send as many background reads as it permits to this user.
- A sync of the disk goes to a blocking thread: it can take seconds.

## Other options

- **More threads.** The limit moves, and the folder can still freeze.
- **A runtime for the filesystem only.** The connections to Drive would then belong to two runtimes,
  and the watchdog would not see a filesystem that is stuck.
- **All the signals end the wait.** It is simpler, but a program with a timer would fail to read a
  file that comes slowly.

## Consequences

- The folder and the watchdog use the same threads: systemd restarts a daemon whose threads are all
  stuck.
- The code of a request must not block for a long time, and no code of the runtime can use the folder
  through the mount. Use `spawn_blocking` for these two cases.
- The daemon ends the waits before the unmount, and before it waits for the replay.
- A limit stays: the kernel locks the file of a read that waits, and the folders of a move that
  waits. A change from Drive in the same place waits too, and the poll with it.
