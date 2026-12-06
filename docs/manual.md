# Lokal Drive manual

This manual tells how to install, start, use and configure Lokal Drive.

## Install

Fedora (the releases that Fedora supports):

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

The packages and the repositories are signed with this key:

```text
A9C1E1F63C889FF76D27872DB5464AE1D501C2CD
```

When dnf asks you to import the key, make sure that it shows this fingerprint. With apt, the
key is in the `.sources` file. To see its fingerprint:

```bash
curl --fail --location --show-error --silent https://kevin-lot.github.io/lokal-drive/lokaldrive.asc | gpg --show-keys
```

To build the packages or to install from source, see [development.md](development.md).

## Start

1. Create your Google OAuth client: see [google-cloud-setup.md](google-cloud-setup.md).
2. Open **Lokal Drive** in the applications menu.
3. Follow the steps of the assistant: client, Google sign-in, folder.

The first start reads the list of all your files. For 100 000 items, this takes
approximately one minute.

The folder is read-only by default. To change files, enable *Send local changes to Drive* in
the preferences.

## Use

The window shows the Drive tree, with a *Keep on this device* box for each item. It also
shows the status, the Drive trash and the preferences. An icon in the system tray opens the
window (on GNOME, install the AppIndicator extension).

| Command | Effect |
|---|---|
| `lokaldrive free PATH…` | Delete the local copies. The files stay online. |
| `lokaldrive pin PATH…` | Keep on this computer, with all items added later. |
| `lokaldrive resume --confirm` | Send the deletions that the safety limit stopped: the number it shows, not more. |
| `lokaldrive start [--open]` / `stop` | Start or stop the service. `--open` opens the folder. |
| `lokaldrive status` | Show the connection, the changes to send, the conflicts and the space. |
| `lokaldrive unpin PATH…` | Use the setting of the parent folder again. |

**Trash.** *Move to Trash* in the file manager moves the item to the Drive trash. To restore
the item, use drive.google.com. If you empty the desktop trash, Drive does not change.

Scripts can use the extended attributes `user.lokaldrive.pin` (read and write) and
`user.lokaldrive.state` (read).
When a state changes, the service sends the D-Bus signal `StatesChanged` with the paths of
the files (interface `org.lokaldrive.Daemon1`). It sends `StatusChanged` with the new status.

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

If you change `mount_point` or `read_only`, the service restarts. Close the files of the
Drive folder before you do this.
