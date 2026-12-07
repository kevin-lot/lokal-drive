# 0004. The daemon replays the changes of names through the mount

- Date: 2026-12-06
- Status: proposed
- Pull request: [#17](https://github.com/kevin-lot/lokal-drive/pull/17)

## Context

A program that shows a folder watches it with inotify. Nautilus, Nemo, the file chooser of GTK
and the editors do this. They add, remove or rename an item only on an inotify event.

The kernel makes inotify events only for system calls in the folder. A FUSE notification makes
no event. We read the code of the kernel (`fs/fuse/dir.c`) to make sure:

| Notification | inotify event |
| --- | --- |
| `inval_entry` | None |
| `inval_inode` | None |
| `delete` | None |
| A new entry | No notification exists |

Decision [0003](0003-change-signals.md) shows a new state of a file at once. But a change of a
name on Drive did not show in an open folder:

- A new item showed only after a reload of the folder (F5).
- A removed item stayed in the folder.
- A renamed item kept its old name.

The extension of the file managers cannot fix this. Its API refreshes a file that it shows. It
cannot add a file to the folder, or remove one.

## Decision

The daemon replays each change of a name as a system call in the mount. The kernel then sends
the inotify event, as for a change by the user.

### The names that the kernel knows

- For each folder that the kernel listed, the filesystem keeps the names that it gave: name,
  inode and kind.
- Only a listed folder can show in a window. Thus the daemon replays only in these folders.
- The filesystem keeps 1000 folders and 200,000 names at most. Above, it forgets the folder
  that the kernel listed first. A crawler, for example Tracker, can list many folders.
- A lookup, a creation, a rename and a removal by the user keep these names up to date.

### The plan

After each change from Drive, the daemon compares the names of each changed folder:

| Name that the kernel knows | Item in the store | Change | System call |
| --- | --- | --- | --- |
| No | Yes | Create | `mkdir`, `mknod` or `symlink` |
| Yes | At another name or folder | Move | `rename` |
| Yes | No, or not visible | Remove | `unlink` or `rmdir` |

### The replay

1. Before the kernel invalidations, the filesystem hides each new name. A cached entry would
   stop the system call.
2. The filesystem keeps each old name as a ghost. Only the replay sees a ghost.
3. One thread makes the system calls. The plan and its replay are one pass. One pass runs at a
   time. Thus a plan sees the names of the pass before it.
4. The order of the system calls follows these rules:
   - A path goes through the new names of its folders. Thus a new or moved folder comes before
     the paths under it.
   - A name must be free before a change takes it. For example, `a.txt` becomes `a.txt~` before
     a new `a.txt` comes.
   - A removed folder comes after the items that leave it.
   - When the rules make a cycle, the creations and the moves come first, and the removals last.
5. For each system call, the thread opens the root of the mount:
   - It checks that the root is still this FUSE filesystem. The daemon keeps the unique ID of
     the mount (`STATX_MNT_ID_UNIQUE`, Linux 6.8) after the mount. Without this ID, the replay
     makes no system call. The device number is not sufficient: a new mount can get the device
     number of an old mount.
     After an unmount, the path leads to the disk under it or to another filesystem. The replay
     must not write there.
   - The system call starts from this root. Then the thread closes the root.
   - An open root keeps the mount busy. Thus an eject by the user fails only during one call.
6. The filesystem knows this thread by its ID: FUSE gives the thread ID in each request.
7. To this thread, the filesystem answers with the item that exists. A request of this thread
   never changes Drive. A name that is not hidden and not a ghost gives an error.
8. After each system call, the name is no longer hidden, and the ghost goes away. This is also
   true after a failure.
9. Before the unmount, the daemon stops the replay and waits for the pass. A system call of the
   pass keeps the mount busy.

## Other options

| Option | Why we did not choose it |
| --- | --- |
| A reload of the window from the extension (the action of F5) | The name of this action is internal to Nautilus and to Nemo. It can change in each version. The extension must use GTK, which its API does not give. A reload of the full view can stop a rename by the user. Other programs get nothing. |
| An event from the kernel on a FUSE notification | The kernel does not send one. |
| One `StatesChanged` signal for the new names | The extension cannot add a file to the folder. |

## Consequences

- A change of a name on Drive shows at once in an open folder, in each program that watches it.
- A read-only mount gets no replay: the kernel refuses the system calls with `EROFS`. There,
  a new item still needs a reload of the folder.
- A kernel before Linux 6.8 gets no replay: it gives no unique ID of the mount. There too, a
  new item needs a reload of the folder.
- A cycle of names can fail. Examples: an exchange of two names, or a folder that a new folder
  with the same name replaces, with items that move into the new folder. Then the folder shows
  the change after a reload.
- A new request handler that changes names must check `Reveal::is_revealer` first. The replay
  must not change Drive.
- The tests of the mount use inotify (`mount_tests.rs`). They cover the creations, the moves,
  the removals, a replaced name, a renamed folder, the read-only mount and the unmount. The unit
  tests of `reveal.rs` cover the order of the system calls.
