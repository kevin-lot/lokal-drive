# Development

## Tools

[mise](https://mise.jdx.dev) installs the tools of `mise.toml` and runs the tasks of
`mise-tasks/`. The CI runs the same tasks.

```bash
mise install            # Rust, actionlint, cargo-audit, osv-scanner, shellcheck, shfmt, zizmor
mise run audit          # the RustSec and OSV advisories of the crates in Cargo.lock
mise run check          # workflows, shell, format, Hardening (order), clippy, tests
mise run install        # install the last packages and restart the service (sudo)
mise run package rpm    # or deb: the packages, built in a container (packaging/out)
mise run test-fuse      # real FUSE mounts and the full daemon (needs fuse3, dbus)
mise run test-install   # in a container: install the packages as root and examine them
```

Before each commit, `mise run check` must pass. When you change the FUSE layer or the mount,
`mise run test-fuse` must pass too.

## Hardening

The rules of [Hardening](https://github.com/kevin-lot/hardening), for example the order of the
Rust code, come from the submodule `tools/hardening`. Hardening is private. With access to it,
get it after a clone:

```bash
git submodule update --init
```

Without the submodule, `mise run check` does not check these rules and says so. The job
`hardening` of the CI checks them, except for a pull request from a fork or from Dependabot.

The decisions about the project, with their reasons, are in
[design/DESIGN.md](https://github.com/kevin-lot/lokal-drive/blob/main/design/DESIGN.md).

## Packages

`mise run package` builds the packages in a container. It needs podman or docker.

| Package | Contents |
| --- | --- |
| `lokaldrive` | The program, the window, the systemd user service, the Google Docs link handler and the menu item. |
| `lokaldrive-nautilus` | The Nautilus integration. On Fedora, dnf installs it with Nautilus. |
| `lokaldrive-nemo` | The Nemo integration. On Fedora, dnf installs it with Nemo. |

After the first build, a build is fast. A change makes a new image. A volume keeps the Cargo
downloads and the compiled crates. These variables change the build:

| Variable | Effect |
| --- | --- |
| `CLEAN=1` | Deletes the Cargo cache first: a build from zero. |
| `DEBIAN=13` | Builds the deb packages on this Debian release. Its tag is not pinned: use it only for a test. |
| `FEDORA=45` | Builds the RPMs of this Fedora release only. It must be in `FEDORA_RELEASES`. |
| `FEDORA_RELEASES` | The Fedora releases that get RPMs. It comes from `mise.toml`. |
| `PACKAGE_CACHE=dir` | Keeps the Cargo cache in `dir/deb` or `dir/rpm-<release>`, not in a volume. |

## From source

You need the Rust of `mise.toml`, `fuse3`, GTK 4.14 or later and libadwaita 1.5 or later. You
also need their development files:

- Debian, Ubuntu: `libgtk-4-dev libadwaita-1-dev`
- Fedora: `gtk4-devel libadwaita-devel`

```bash
cargo build --release
target/release/lokaldrive install
```

- `lokaldrive install` copies `lokaldrive` and `lokaldrive-gui` to `~/.local/bin`.
- It adds the service and the desktop files to your home folder. Then it starts the service.
- `lokaldrive uninstall` removes these files. It keeps the settings and the data.
- Without the window, sign in with `lokaldrive login`.

## Version

The version is the highest release tag `v<major>.<minor>.<patch>` in the history. Other tags,
such as `vtest` or `v1.2`, do not count. No file contains the version. `mise run version`
shows it.

- On the tag `v0.1.0`, a build has the version `0.1.0-1`.
- Three commits after the tag, a build has the version `0.1.0-1.3.gabc1234`.
- A local build with uncommitted changes also gets the time of the build:
  `0.1.0-1.3.gabc1234.dirty.202612021430`. Thus each new try installs over the last one.
- The CI does not accept uncommitted changes.
- To see the version of an installed build, use `lokaldrive --version` or `rpm -q lokaldrive`,
  or look below the title of the window.
- The changes of each version are in its GitHub release. GitHub writes them from the titles of
  the pull requests.
