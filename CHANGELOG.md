# Changelog

This file records the changes in each release of Lokal Drive. It uses the
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/) format. The release numbers follow
[Semantic Versioning](https://semver.org/).

The version is the last git tag `v<version>`. No file contains it. A build after the tag
shows the number of commits after it: `0.1.0-1.3.gabc1234` is three commits after `v0.1.0`.
A build with uncommitted changes ends with `.dirty.<YYYYMMDDhhmm>`. To see the version, use
`lokaldrive --version` or `rpm -q lokaldrive`, or look below the title of the window.

## [Unreleased]

### Security

- The CI builds the packages of each release from the tagged commit, without a cache, and
  signs the repositories with these same files. Before, the packages came from the computer of
  the maintainer.

## [0.2.7] - 2026-12-07

### Fixed

- A new, removed or renamed item on Drive shows at once in an open folder of Nautilus, Nemo or
  another program that watches it. Before, it showed only after a reload (F5). The mount must
  be read-write, on Linux 6.8 or later.

### Security

- serde_json 1.0.157 fixes two advisories: a stack overflow on deep JSON input
  (RUSTSEC-2026-0650), and a `RawValue` read from a map without a check (RUSTSEC-2026-0649).

## [0.2.6] - 2026-12-06

### Changed

- Nautilus and Nemo show a new state of a file at once: kept, downloaded or online only.
  Before, the new state showed only after a new visit of the folder.
- The window, the tray icon and the notifications show a change at once. They do not ask the
  daemon every few seconds any more.

### Fixed

- A folder behind a symbolic link stays mounted. Before, the daemon stopped about 2 seconds
  after the mount.
- The preferences refuse a new folder inside the Drive folder, also through a symbolic link.
- You can remove a folder that looks empty, or replace it with a rename. Before, a hidden
  shortcut in the folder gave "Directory not empty". The target of this shortcut is outside
  the Drive.

## [0.2.5] - 2026-12-06

### Changed

- The help of `lokaldrive login --client-id` is shorter.
- When the network comes back, the uploads and the downloads of the kept files start again
  after about 10 seconds. Before, they waited up to one minute.
- An upload that fails for another reason (Drive full, server error) is tried again after
  30 seconds, then after a longer time at each failure, up to 15 minutes.
- When the network is lost before the first data of a file that is not on this device, an
  application that reads this file waits up to 15 seconds for the network. Then the read
  fails. A loss of the network during the download still stops the read at once.

### Removed

- CONTRIBUTING.md and docs/maintainer.md. docs/development.md has the tasks, the packages and
  the build from source.

### Fixed

- After a network failure, the upload of a large file (more than 5 MB) continues where it
  stopped, also after a long failure. Before, it started again from the first byte. A restart
  of Lokal Drive still starts the upload again from the first byte.
- The systemd status shows "offline" only when Drive cannot be reached. Before, it also showed
  "offline" when Drive answered with an error, for example after a revoked login.

## [0.2.4] - 2026-12-04

### Fixed

- A file read to the end and then closed could lose its download: when the write to the disk
  took longer than 10 seconds (a large file, a slow disk), the download was cancelled and its
  content deleted. The next read downloaded it again.

### Security

- The build of the packages trusts only the Rust signing key, by its fingerprint. Before, another
  key added to the key file in the repository was trusted too.

## [0.2.3] - 2026-12-04

### Changed

- The manual and the home page of the repositories give the fingerprint of the signing key,
  to compare when dnf asks to import it. The manual adds the Fedora repository with
  `dnf config-manager addrepo`.
- `mise run repo` is now `mise run sign-repos`.
- The scripts in `mise-tasks/` are easier to read. Each container image and the script that
  runs in it are now two files with the same name in `packaging/container/` (for example
  `build-deb.containerfile` and `build-deb.sh`), and shellcheck checks the scripts.

### Fixed

- A file truncated by its path (truncate(2)) while it was downloading for a reader got its
  old content back when the download ended. The new content now stays.
- A file open for writing but not written yet could lose its content to the cache eviction
  or to "Free up space": the writes that followed were lost. Its content now stays while it
  is open.
- The daily full resync applied a listing that can be minutes old. A file uploaded, renamed
  or deleted during the listing was removed (then came back as a new file, or as a duplicate
  on Drive), renamed back, or came back until the next day. Each difference is now checked
  with Drive first.
- A download that ended after its file was deleted left its content in the cache for good,
  and "Online only" did not free a file whose download was running. The download now stops
  and leaves nothing.
- `lokaldrive resume --confirm` and "Send to trash" in the window confirmed all the paused
  deletions, also the ones that came after the number shown. They now confirm that number
  only; more deletions stay paused.
- A folder moved on Drive into one of its own subfolders, after that subfolder moved out,
  could freeze the whole mount for good: the change log can list the two moves in the
  other order. The folder now waits until its new parent arrives.
- A file name with `<`, `>` or `&` became markup in the conflict notification: a crafted
  name could add a link, or an image loaded from the web. Names are now escaped when the
  notification server reads markup.
- `lokaldrive ls` and `lokaldrive status` printed file names as they are: control
  characters in a name could act on the terminal, and direction controls could hide its real
  extension. They are now printed as escapes (`\u{1b}`, `\u{202e}`).
- "Delete for good" (D-Bus `DeleteForever`) erased any Drive item it got, also one outside
  the trash. It now erases only items in the trash.
- A failed upload of a large file wrote its upload session address in the log and the
  status, with its `upload_id`, which is enough to upload to that session for a week. Error
  messages now show addresses without their query.
- The cache (the contents of your files) and the local state (their names) were in folders
  open to other users of the computer, protected only by the home folder. They are now
  closed to others (`0700`), also when they exist already.
- A download or an upload that took more than 2 minutes always failed, and started again
  from zero: a large file on a slow connection never arrived. The limit now applies only
  when no data comes for 60 seconds.
- A seek far into a file that is still downloading (a video) trusted any answer: a server
  that ignored the byte range gave the start of the file at that place, and all of it in
  memory. Only the bytes asked for are used now; otherwise the read waits for the download.
- When the daily full resync failed (offline, an error on one item), each check listed the whole
  Drive again and never read the changes: the folder stopped getting the changes made on
  Drive. The changes are now read in the same check, and the full resync waits one hour.
- A change from Drive that the local state could not take stopped all the changes after it,
  for good. Such a change is now left out, with a warning in the log; the next full resync
  tries it again.
- A change from Drive that could not be read (a broken field) stopped the whole page of changes,
  at each check. Such a change is now left out, with a warning in the log.
- The durations of `config.toml` (`poll_interval`, `full_resync_interval`) are read by jiff
  instead of humantime, an unmaintained library: `15s`, `1h 30m`, `24h`, `1d` and `1w` keep
  their meaning; months and years, which have no fixed length, are now refused.
- After a login, the icon in the system tray did not show: the service started before the
  tray of the desktop (on GNOME, the AppIndicator extension) and did not try again. The icon
  now waits for the tray and shows when it is ready.
- A `config.toml` edited by hand with `cache` or `safety` that is not a table made
  `lokaldrive setup` crash when it saved the settings. It now reports the key.
- When the system asks for less motion, the home page of the repositories shows the files of
  the animation still, on their paths. Before, it showed no file.

### Security

- The images that build the packages installed Rust with the rustup script, downloaded and
  run without a check (`curl https://sh.rustup.rs | sh`). They now download the Rust
  tarball and check its signature with the Rust signing key, which the repository holds.

## [0.2.2] - 2026-12-03

### Changed

- The home page of the repositories has a light and a dark theme (a button keeps the
  choice) and an animation of the two-way sync between Google Drive and the computer.
  Everything is in the one HTML file.
- The programs have no `expect()` or `unwrap()` outside the tests (clippy refuses them): an
  error is returned instead of a stop. A lock that another thread left in a panic is used
  again instead of stopping the daemon.
- `mise run check` also checks the order of the function arguments (`self` first; trait
  methods and D-Bus methods keep theirs).

## [0.2.1] - 2026-12-03

### Changed

- The home page of the repositories (https://kevin-lot.github.io/lokal-drive/) links to the
  manual, the Google client guide, the repository files and the source.
- Each supported Fedora release (44 and 45) gets its own RPMs and dnf repository
  (`rpm/<release>`): an RPM links to the libraries of its release. The `.repo` file changes:
  download it again.
- `mise run check` also checks the order of the Rust code (`crates/order-check`): the items,
  the struct fields, the enum variants and the match arms.
- The test tasks start with `test-`, as their CI jobs: `mise run test-fuse` (was `fuse`) and
  `mise run test-install` (was `install-test`).
- Scripts, CI steps and commands in the docs use long options (`--force`, not `-f`).

### Fixed

- `mise run package deb` failed when `packaging/out` held the tarball of another version.

## [0.2.0] - 2026-12-02

### Added

- Lokal Drive has signed dnf and apt repositories on GitHub Pages. After you add one,
  `dnf upgrade` and `apt upgrade` install the new versions (manual: "Install"). The CI
  installs the packages from these repositories.
- The window tells you when Lokal Drive does not respond. Below a folder that waits for its
  content, the window shows "Loading…".

### Changed

- `lokaldrive --help` shows the commands in alphabetical order.
- The README is shorter and uses Simplified Technical English. The install, start, use and
  configuration steps are now in docs/manual.md. The packages contain this manual.
  CONTRIBUTING.md contains the build from source, the tasks and the release steps.
- Development and the CI use [mise](https://mise.jdx.dev). `mise.toml` sets the Rust
  version. The tasks are `mise run check`, `fuse`, `package` and `install`.
- To build the packages, use `mise run package rpm` (or `deb`). `packaging/package.sh` is
  removed.
- The CI installs the packages in clean Fedora and Debian images. Then it checks the
  programs, the libraries, the desktop files, the service and the extensions. The CI keeps
  the Cargo cache between runs.
- `mise run package` only builds the packages. The tests are a different step:
  `mise run check`. `mise run release` runs this step before the build. There are no debug
  packages now, and `FULL=1` is removed.
- A test runs the full daemon (`lokaldrive mount`) with a fake Google on a private D-Bus
  bus. It mounts the folder, reads a file, runs `lokaldrive status` and stops. Debug builds
  read the address of the fake Google from `LOKALDRIVE_TEST_GOOGLE`. Release builds ignore
  this variable.
- The version is the last git tag. `Cargo.toml` does not contain it now. The deb packages
  and the RPM packages use the same numbers, so `apt install` also upgrades between
  releases. A build from source (`cargo build`) also shows this version.
- A build with uncommitted changes adds `.dirty.<YYYYMMDDhhmm>`. This is one number, so the
  version is also valid for SemVer. The CI does not build with uncommitted changes.
- The deb build image installs the cargo-deb package. The version of this package is fixed,
  and the build checks its SHA-256. Before, the image compiled cargo-deb.
- `mise run release` publishes a tagged version on GitHub. The release contains the
  packages and the part of this file for that version.
- The Nautilus and Nemo extension has tests: emblems, column, menu and D-Bus calls.
  `mise run check` runs them without a file manager.
- Development, the CI and the package builds use the same Rust version: the version in
  `mise.toml` (1.100.1). `rust-version` in `Cargo.toml` is 1.100.

### Fixed

- A file moved to the desktop trash at the end of its download gave an input/output error
  when you opened it there. Now the move waits until the download is complete.
- After the daemon stopped abruptly (crash, watchdog), the next start could fail with
  "Transport endpoint is not connected". systemd then tried to start it again and again.
  Now the start removes the old mount.
- If files in the folder were open (a video player, a shell), the stop gave an error and an
  incorrect hint. Now Lokal Drive detaches the folder and stops correctly.
- The window stopped responding when the daemon was busy. Now the window reads the state of
  the rows in the background, one group at a time.
- The window showed "Lokal Drive is stopped" for some seconds only, and then hid it.
- When the service started, the window waited for the answer of systemd. A slow systemd
  stopped the window. Now the window does not wait.
- `lokaldrive status`, `pin`, `free` and `resume` waited without limit when the daemon did
  not answer. Now they stop after 30 seconds and tell you why.
- You moved an item to the trash of the file manager, then restored it from the Drive trash
  (the window or drive.google.com). The item stayed in the trash of the file manager. Now it
  leaves that trash. A folder comes back with all its content, and Lokal Drive does not
  download it again.

### Security

- `lokaldrive login` does not accept `--client-secret` now. On the command line, other
  users of the computer could read the secret with `ps`. Now `lokaldrive login` asks for the
  secret and hides it, or reads it from `LOKALDRIVE_CLIENT_SECRET`. The window does the same.
- During the sign-in, other programs on the computer cannot block or cancel it now.
  Lokal Drive ignores a wrong `state` and a connection to the local port that sends nothing.
- Without a keyring, Lokal Drive writes `credentials.json` through a new temporary file. It
  never uses an old file or a link. Only you can open the folder of this file.
- Debug output does not show the tokens.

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
