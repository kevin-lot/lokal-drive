# Changelog

What changed in each release of Lokal Drive. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/); versions follow
[Semantic Versioning](https://semver.org/).

The version is the last git tag `v<version>`; no file holds it. Packages built after it tell
how far: `0.1.0-1.3.gabc1234` three commits later, with `.dirty.<YYYYMMDDhhmm>` for
uncommitted changes (`lokaldrive --version`, `rpm -q lokaldrive`, and under the window's
title).

## [Unreleased]

### Added

- dnf and apt repositories on GitHub Pages, signed: once added, `dnf upgrade` and
  `apt upgrade` install new versions (manual: "Install"). The CI installs the
  packages through them.
- The window says when Lokal Drive does not respond, and shows "Loading…" under a folder
  whose content waits for it.

### Changed

- The README is shorter, in Simplified Technical English. The install, the use and the
  configuration move to docs/manual.md (also in the packages). Builds from source, the tasks and the release
  steps move to CONTRIBUTING.md.
- Development and the CI go through [mise](https://mise.jdx.dev): a pinned Rust
  (`mise.toml`) and tasks (`mise run check`, `fuse`, `package`, `install`).
- Packages are built with `mise run package rpm` (or `deb`); `packaging/package.sh` is gone.
- The CI installs the packages in clean Fedora and Debian images and checks them (programs,
  libraries, desktop files, service, extensions), and keeps Cargo's cache between runs.
- `mise run package` builds the packages only: the tests are a step of their own
  (`mise run check`, which `mise run release` runs before building), and there are no debug packages
  any more (`FULL=1` is gone).
- A test runs the whole daemon (`lokaldrive mount`) against a fake Google on a private D-Bus
  bus: mount, reading, `lokaldrive status`, stop. Debug builds read the fake Google's
  address from `LOKALDRIVE_TEST_GOOGLE`; release builds ignore it.
- The version is the last git tag, as in the packages' names: `Cargo.toml` no longer holds
  it, and deb packages built between releases are numbered like the RPMs, so `apt install`
  upgrades too. Builds from source (`cargo build`) carry it as well. A build with
  uncommitted changes adds `.dirty.<YYYYMMDDhhmm>` (one number, also valid for SemVer); the
  CI refuses to build with uncommitted changes.
- The deb build image installs cargo-deb's own package (pinned, checked against its
  SHA-256) instead of compiling it.
- `mise run release` publishes a tagged version on GitHub, with its packages and its part
  of this changelog.
- The Nautilus/Nemo extension has tests (emblems, column, menu, D-Bus calls), run by
  `mise run check` without a file manager.
- One Rust version everywhere, the one of `mise.toml` (1.100.1): development, the CI and the
  package builds; `rust-version` in `Cargo.toml` is 1.100.

### Fixed

- A file moved to the desktop trash while its download was ending could not be opened
  there (input/output error). The move now waits for the download to end.
- After the daemon was killed (crash, watchdog), the next start could fail with "Transport
  endpoint is not connected" instead of clearing the dead mount, and systemd kept retrying.
- Stopping while files were open in the folder (a video player, a shell) ended in an error
  and a misleading hint: the folder is now detached and the stop is a normal one.
- The window froze while the daemon was busy: the state of each row is now read in the
  background, one batch at a time.
- The window said "Lokal Drive is stopped" for a few seconds only, then hid it again.
- While the service started, the window asked systemd for its state without waiting
  asynchronously: a slow systemd froze it.
- `lokaldrive status`, `pin`, `free` and `resume` waited forever when the daemon did not
  answer: they now give up after 30 seconds and say so.
- An item moved to the file manager's trash, then restored from the Drive trash (the window
  or drive.google.com), stayed in the file manager's trash too: it now leaves it, and a
  folder comes back with everything it held, without downloading it again.

### Security

- `lokaldrive login` no longer takes `--client-secret`: on the command line, other users of
  the computer could read it (`ps`). The secret is asked for, hidden, or read from
  `LOKALDRIVE_CLIENT_SECRET`, as the window does.
- During the sign-in, another program on the computer can no longer block or cancel it: a
  wrong `state` or a silent connection to the local port is ignored.
- `credentials.json` (when there is no keyring) is written through a fresh temporary file,
  never one left in place or a link, in a folder only you can enter.
- Tokens never show in debug output.

## [0.1.0] - 2026-12-02

First release: on-demand Google Drive for Linux, replacing rclone.

### Added

- The whole of My Drive as a folder (FUSE), listed in parallel at the first start and kept up
  to date from Drive's change log; browsing never waits for the network.
- Files download when opened; seeking in a large file reads only what is needed.
- "Always keep on this device" (pinning) for files and folders, offline reading, and
  "Free up space".
- Local changes sent back to Drive, conflicts kept as a second copy, deletions to the Drive
  trash, with a safety limit on mass deletions; the file manager's trash is the Drive trash.
- A window: the Drive as a tree with a *Keep on this device* box per item, the preferences,
  the status (what is waiting, conflicts, failures, space), the Drive trash (restore, delete
  for good), and a first-start assistant.
- An icon in the system tray, desktop notifications, and an integration in Nautilus and Nemo:
  menu, an Availability column, and emblems (a green check on what is always kept, a white
  cloud on what is online only).
- One systemd user service; it reconnects by itself after a new sign-in and never starts a
  keyring service itself.
- RPM and deb packages, built in a container (`packaging/package.sh`).
