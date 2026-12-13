# 0008. The daemon restarts by itself after an upgrade

- Date: 2026-12-13
- Status: accepted

## Context

`dnf upgrade` and `apt upgrade` replace `/usr/bin/lokaldrive`, but they do not restart the service.
The old version runs until the end of the session, without the fixes, and nothing tells the user.
With decision [0007](0007-release-for-each-commit.md), each commit of `main` is a release, so this
occurs often. Some computers also install the upgrades with no user in front of them.

A restart at a bad time has these risks:

- A copy that runs fails. The part that is already written goes to Drive as a complete file.
- A file that is open in an application stops working. The application can lose its last changes.
- A script whose current directory is in the folder stops working.
- Between the two versions, the folder is not mounted. A program that writes there writes on the
  disk. Then the daemon refuses to mount on a folder that is not empty.

A restart does not lose the changes that wait for an upload: they are in the local state.

## Decision

The daemon finds the upgrade, waits until nothing uses the folder, then restarts. The packages have
no script.

### Find the upgrade

Each minute, the daemon compares the file that it runs (`/proc/self/exe`) with the file that has its
path now. Another inode is another version. A path with no file is a removal: the daemon does
nothing.

### Wait for a good time

All these conditions are necessary:

- The daemon found the new version 5 minutes ago or more: the package manager has time to finish.
- For 5 minutes, no program opened, closed or changed a file of the folder.
- No upload runs. The uploader then starts no other.
- `fusermount3 -u`, without the lazy option, unmounts the folder. The kernel refuses if a file is
  open, or if the current directory of a program is in the folder. The check and the unmount are one
  step: no program can open a file between them.

If one condition is false, the folder stays mounted, and the daemon tries again one minute later.

### Restart

After the unmount, the daemon runs `systemctl --user daemon-reload`, then
`systemctl --user --no-block restart lokaldrive.service`, and stops. If `systemctl` fails, the
daemon stops with an error, and `Restart=on-failure` starts the new version after 15 seconds.

A daemon that systemd does not run as `lokaldrive.service`, for example `lokaldrive mount` in a
terminal, does not restart. It writes a warning in its log.

### Tell the user

If the daemon still waits one hour after it found the new version, it shows one notification. Its
*Restart* button restarts the service at once, also when files are open: the text tells the user to
close them first. A click on the notification itself does nothing.

## Other options

- `%systemd_user_postun_with_restart` in the RPM and a `postinst` script in the deb. It is the usual
  way, but it restarts at once, with all the risks of the context.
- Only a notification. Nobody sees it on a computer that upgrades alone, and the user must act
  after each release.
- No change. The old version runs for days.
- Count the open files in the daemon, in place of the non-lazy unmount. The daemon does not see the
  current directory of a program, and a file can open between the check and the unmount.
- Stop with an error, and let systemd restart the daemon. `RestartSec` leaves the folder without its
  mount for 15 seconds, and the journal shows a failure that is not one.
- Make the folder under the mount read-only (`0555`), to refuse the writes between the two versions.
  `fusermount3` refuses to mount on a folder that the user cannot write.

## Consequences

- A new version usually runs 5 to 10 minutes after the upgrade, with no action of the user.
- A terminal that stays in the folder, or a file that stays open, delays the restart with no limit.
  The notification tells it.
- The folder is absent for a short time during the restart. A program that writes there at this
  moment still writes on the disk. The 5 quiet minutes make it improbable, not impossible.
- The first upgrade to a version with this decision still needs a manual restart: the old daemon
  does not have this code.
- New code that uses the folder for a program calls `Shared::used` when it opens, closes or changes
  a file.
