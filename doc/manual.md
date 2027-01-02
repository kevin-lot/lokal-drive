# Lokal Drive manual

This manual tells how to install, start, use and configure Lokal Drive.

## Install

Fedora 45:

```bash
sudo dnf config-manager addrepo --from-repofile=https://kevin-lot.github.io/lokal-drive/lokaldrive.repo
sudo dnf install lokaldrive
```

If dnf does not know `config-manager`, install `dnf5-plugins` first.

Debian 13, Ubuntu 24.04 and later:

```bash
sudo curl --fail --location --output /etc/apt/sources.list.d/lokaldrive.sources --show-error --silent https://kevin-lot.github.io/lokal-drive/lokaldrive.sources
sudo apt update
sudo apt install lokaldrive lokaldrive-nautilus
```

With Nemo, install `lokaldrive-nemo` instead of `lokaldrive-nautilus`.

`dnf upgrade` and `apt upgrade` install the new versions. On Fedora, dnf also installs the
Nautilus or Nemo integration if that file manager is installed.

After an upgrade, Lokal Drive restarts by itself with the new version. It waits until nothing uses
its folder for 5 minutes: no open file, no terminal or script in the folder, no upload. After one
hour, a notification tells you that it still waits. Its *Restart* button restarts at once: close the
files first, because the open files stop working.

A restart does not lose your changes that are not on Drive yet. The downloads that run start again
from their first byte, and `lokaldrive status` no longer lists the conflicts found before.

The packages and the repositories are signed with this key:

```text
A9C1E1F63C889FF76D27872DB5464AE1D501C2CD
```

When dnf asks you to import the key, make sure that it shows this fingerprint. With apt, the
key is in the `.sources` file. To see its fingerprint:

```bash
curl --fail --location --show-error --silent https://kevin-lot.github.io/lokal-drive/lokaldrive.asc | gpg --show-keys
```

The changes of each version are in its
[GitHub release](https://github.com/kevin-lot/lokal-drive/releases). To see the installed version,
use `lokaldrive --version`, or look below the title of the window.

### From source

You need the Rust of `mise.toml`, `fuse3`, GTK 4.14 or later and libadwaita 1.5 or later. You
also need their development files:

- Debian, Ubuntu: `libgtk-4-dev libadwaita-1-dev`
- Fedora: `gtk4-devel libadwaita-devel`

```bash
cargo build --release
target/release/lokaldrive install
```

- `lokaldrive install` copies `lokaldrive` and `lokaldrive-gui` to `~/.local/bin`.
- It adds the service, the desktop files and the file manager integration to your home folder.
  Then it starts the service.
- `lokaldrive uninstall` stops the service and removes what `install` added, but not the two
  programs in `~/.local/bin`. It keeps the settings and the data.
- A build from source has the version `0.0.0`, with the number of commits and the commit:
  `0.0.0-1.42.gabc1234`. A build without git shows only `0.0.0`. Only the packages of a release
  have the version of the release.
- Without the window, sign in with `lokaldrive login`.

## Start

1. Create your Google OAuth client: see [google-cloud-setup.md](google-cloud-setup.md).
2. Open **Lokal Drive** in the applications menu.
3. Follow the steps of the assistant: client, Google sign-in, folder.

The first start reads the list of all your files. For 100 000 items, this takes
approximately one minute.

The assistant turns on *Send local changes to Drive*. If you turn it off, the folder is read-only.
Without the assistant, the folder is read-only by default. You can change this in the preferences.

## Use

The window shows the Drive tree, with a *Keep on this device* box for each item. It also
shows the status, the Drive trash and the preferences. An icon in the system tray opens the
window (on GNOME, install the AppIndicator extension).

| Command | Effect |
|---|---|
| `lokaldrive free PATH…` | Delete the local copies. The files stay online. |
| `lokaldrive pin PATH…` | Keep on this computer, with all items added later. |
| `lokaldrive resume --confirm` | Send the deletions that the safety limit stopped: those that the status shows, not the ones that come after. |
| `lokaldrive retry` | Try again all that could not be sent or downloaded. |
| `lokaldrive start [--open]` / `stop` | Start or stop the service. `--open` opens the folder. |
| `lokaldrive status` | Show the connection, the changes to send, the conflicts and the space. |
| `lokaldrive unpin PATH…` | Use the setting of the parent folder again. |

**A change that cannot go.** The window and `lokaldrive status` show its name, the reason, and the
number of changes that wait for it. The other changes go. When Lokal Drive does not try again alone,
correct the cause, then use *Try again* in the window.

**Trash.** *Move to Trash* in the file manager moves the item to the Drive trash. To restore
the item, use the *Trash* tab of the window or drive.google.com. If you empty the desktop trash,
Drive does not change.

Scripts can use the extended attributes `user.lokaldrive.pin` (read and write) and
`user.lokaldrive.state` (read).
When a state changes, the service sends the D-Bus signal `StatesChanged` with the paths of
the files (interface `me.kevinlot.LokalDrive.Daemon1`). It sends `StatusChanged` with the new
status.

## Configuration

Use the *Preferences* tab, or edit `~/.config/lokaldrive/config.toml`. All keys are
optional. Sizes use decimal units (`10G` is 10 GB). For binary units, write `10GiB`.

| Key | Default | Meaning |
|---|---|---|
| `cache.max_size` | `10G` | Maximum size of the files downloaded on demand. Pinned files are not included. |
| `cache.thumbnail_max_size` | `10M` | Maximum size of an online file that a thumbnail tool can download. |
| `full_resync_interval` | `24h` | Interval between two full lists of the Drive. |
| `mount_point` | `~/LokalDrive` | The folder that shows My Drive. |
| `poll_interval` | `15s` | Interval between two checks for remote changes. |
| `read_only` | `true` | If `true`, Lokal Drive does not accept or send local changes. |
| `safety.max_delete` | `50` | Above this number, deletions wait for `lokaldrive resume --confirm`. |

A change of `mount_point` or `read_only` needs a restart of the service: click *Restart* in the
*Preferences* tab. Close the files of the Drive folder before you do this. After a change in the
file, restart the service with `lokaldrive stop`, then `lokaldrive start`.
