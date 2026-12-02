# Lokal Drive

On-demand Google Drive for Linux: **see your whole Drive, keep on this device only what you
choose**, like OneDrive's Files On-Demand on Windows.

- The whole of My Drive appears as a folder; browsing never waits for the network.
- Files download when you open them; seeking in a large video does not wait for the download.
- **Pinned** folders always stay on this device, follow remote changes and work offline.
- Local changes go back to Drive. When a file changed on both sides, both versions are kept:
  yours becomes `name (conflict device date).ext`.
- A window shows the whole Drive with a *Keep on this device* box per item.
- One systemd user service, desktop notifications, and an integration in Nautilus and Nemo:
  discreet grey emblems, an *Availability* column, and *Always keep on this device* / *Free up
  space* in the context
  menu.

Not affiliated with Google.

## Install

### Packages

Build them in a container with [mise](https://mise.jdx.dev) and podman or docker (no other
build tools needed on the host):

```bash
mise run package rpm    # Fedora: packaging/out/*.rpm
mise run package deb    # Debian, Ubuntu: packaging/out/*.deb
```

Then install the main package and the integration of your file manager:

| Package | Contents |
|---|---|
| `lokaldrive` | the program, the window, the systemd user service, the Google Docs link handler, the applications menu entry |
| `lokaldrive-nautilus` | menu and Availability column in Nautilus (installed automatically with Nautilus on Fedora) |
| `lokaldrive-nemo` | the same for Nemo (installed automatically with Nemo on Fedora) |

### From source

Requirements: the Rust of `mise.toml` (`mise install`), `fuse3`, GTK 4.14 and libadwaita 1.5 or later with their
development files (`gtk4-devel libadwaita-devel` on Fedora, `libgtk-4-dev libadwaita-1-dev` on
Debian and Ubuntu).

```bash
cargo build --release
target/release/lokaldrive install
```

`install` copies `lokaldrive` and `lokaldrive-gui` to `~/.local/bin`, sets up the service and the desktop files in
your home directory, and starts the service. `lokaldrive uninstall` reverts it (settings and
data are kept).

## First start

Open **Lokal Drive** from the applications menu: an assistant walks through the steps below
(the client, the sign-in in the browser, the folder) and starts the service. By hand:

1. Create your own Google OAuth client: [docs/google-cloud-setup.md](docs/google-cloud-setup.md).
2. Sign in: `lokaldrive login`.
3. Enable writing (read-only by default) in `~/.config/lokaldrive/config.toml`:

   ```toml
   mount_point = "~/GoogleDrive"
   read_only = false
   ```

4. Start: `lokaldrive install` (from source) or `systemctl --user enable --now lokaldrive`
   (packages). The first start lists the whole Drive: about a minute for 100 000 items.

## Use

**Lokal Drive** in the applications menu opens the window (and starts the service if it is
stopped): the whole Drive as a tree, with a *Keep on this device* box per item; the state
(what is waiting to be sent, conflicts, the space used); the Drive trash, to restore items or
delete them for good; and the preferences. An icon in the system tray (GNOME needs the
AppIndicator extension) opens the window and tells the state.

| Command | Effect |
|---|---|
| `lokaldrive free PATH…` | delete the local copies now; keep online only |
| `lokaldrive pin PATH…` | always keep on this device, with everything added later |
| `lokaldrive resume --confirm` | send deletions held back by the safety limit |
| `lokaldrive start [--open]` / `stop` | start or stop the service (`--open` opens the folder) |
| `lokaldrive status` | connection, pending changes, conflicts, cache, Drive space |
| `lokaldrive unpin PATH…` | follow the parent folder's setting again |

**Trash.** *Move to Trash* in Nautilus or Nemo sends the item to the Drive trash; the
desktop trash keeps a local copy of what was on this device. Restore items from the Drive
trash on drive.google.com (moving them out of the desktop trash is refused). Emptying the
desktop trash, or deleting its `.Trash-1000` folder, does not touch Drive, which empties its
trash after 30 days.

The same actions are in the file manager's context menu (Nautilus, Nemo), and as extended
attributes: `user.lokaldrive.pin` (read and write) and `user.lokaldrive.state` (read).

## Configuration

The window's **Preferences** tab edits these settings (comments in the file are kept). Limits
and the check interval apply at once; changing the folder or writing restarts the service,
which mounts the folder again: nothing is downloaded again, but close the files open from the
Drive folder first, and bookmarks to the old folder no longer work.

`~/.config/lokaldrive/config.toml`, every key optional. Sizes use decimal units like the
desktop (`10G` = 10 GB); add `iB` for binary ones (`10GiB`).

| Key | Default | Meaning |
|---|---|---|
| `cache.max_size` | `10G` | budget for files cached on demand; pinned files do not count |
| `cache.thumbnail_max_size` | `10M` | largest online-only file a thumbnailer may download |
| `full_resync_interval` | `24h` | complete listing that double-checks the change log |
| `mount_point` | `~/LokalDrive` | where My Drive appears |
| `poll_interval` | `15s` | how often remote changes are fetched |
| `read_only` | `true` | when true, no local change is accepted nor sent |
| `safety.max_delete` | `50` | more pending deletions wait for `lokaldrive resume --confirm` |

## Development

[mise](https://mise.jdx.dev) sets up the pinned Rust (`mise.toml`) and runs the tasks; the CI
(`.github/workflows/ci.yml`) runs the same ones:

```bash
mise install                # the Rust of mise.toml, with clippy and rustfmt
mise run check              # format, clippy, tests (the file manager extension too)
mise run fuse               # real FUSE mounts, the whole daemon (needs fuse3, dbus)
mise run package rpm        # or deb: packages in a container (packaging/out)
mise run install            # installs the packages built last, restarts the service
mise run install-test       # in a container: installs them as root and checks them
mise run release            # publishes the tagged commit on GitHub, with its packages
```

The version is the last git tag `v<version>`: no file holds it. Packages built after it are
numbered from it, `0.1.0-1.3.gabc1234` three commits later. To release a version, move the
*Unreleased* part of [CHANGELOG.md](CHANGELOG.md) under its number, commit, then:

```bash
git tag -a v0.2.0 -m "Lokal Drive 0.2.0"
git push origin main v0.2.0
mise run release
```

## Design

See [PLAN.md](PLAN.md) (in French): architecture, naming rules for duplicate names, conflict
handling, safety rules, measurements.

## License

Copyright (C) Lokal Drive contributors.

This program is free software: you can redistribute it and/or modify it under the terms of the
GNU General Public License as published by the Free Software Foundation, either version 3 of the
License, or (at your option) any later version. See [LICENSE](LICENSE).

The "Lokal Drive" name is reserved for this project: a modified version must use another name.
See [TRADEMARKS.md](TRADEMARKS.md).
