# Development

How to check, build and release Lokal Drive.

## Tools

[mise](https://mise.jdx.dev) installs the tools of `mise.toml` and runs the tasks: `local:` is for
those of `mise-tasks/local/`, and `hardening:` for those of
[Hardening](https://github.com/kevin-lot/hardening), which bring their own tools. The CI runs the
same tasks.

```bash
mise install                  # Rust and cargo-audit
mise run hardening:audit      # the OSV advisories of the crates in Cargo.lock
mise run local:audit          # their RustSec advisories
mise run local:check          # workflows, shell, format, coding rules, clippy, tests
mise run local:install        # install the last packages, and restart the service if it runs (sudo)
mise run local:package rpm    # or deb: the packages, built in a container (dist)
mise run local:test-fuse      # real FUSE mounts and the full daemon (needs fuse3, dbus)
mise run local:test-install   # in a container: install the packages as root and examine them
```

Before each commit, `mise run local:check` must pass. When you change the FUSE layer or the mount,
`mise run local:test-fuse` must pass too.

A build needs the development files of GTK 4.14 and libadwaita 1.5, or later.

## The tasks

The tasks are bash scripts. A long task has this layout, and a new task has the same one:

1. The constants. Each environment variable is read one time, here.
2. The functions, in alphabetical order. They read only their arguments and the constants.
3. `main`, that only lists the steps.
4. `main "$@"`.

The name of a variable that holds a path ends in `_path`. `shellcheck` and `shfmt` check the
scripts in `mise run local:check`.

## Packages

`mise run local:package` builds the packages in a container. It needs podman. On macOS:
`brew install podman`, then `podman machine init` and `podman machine start`.

| Package | Contents |
| --- | --- |
| `lokaldrive` | The program, the window, the systemd user service, the Google Docs link handler and the menu item. |
| `lokaldrive-nautilus` | The Nautilus integration. On Fedora, dnf installs it with Nautilus. |
| `lokaldrive-nemo` | The Nemo integration. On Fedora, dnf installs it with Nemo. |

`lokaldrive` also holds the files of `doc/`. Each file has its name in
`crates/lokaldrive/Cargo.toml` and in `packaging/rpm/lokaldrive.spec`. A test fails when a file of
`doc/` is not in the two lists.

After the first build, a build is fast. A change makes a new image. A volume keeps the Cargo
downloads and the compiled crates. These variables change the build:

| Variable | Effect |
| --- | --- |
| `CLEAN=1` | Deletes the Cargo cache first: a build from zero. |
| `DEBIAN=13` | Builds the deb packages on this Debian release. Its tag is not pinned: use it only for a test. |
| `FEDORA=45` | Builds the RPMs of this Fedora release only. It must be in `FEDORA_RELEASES`. |
| `FEDORA_RELEASES` | The Fedora releases that get RPMs. It comes from `mise.toml`. |
| `PACKAGE_CACHE=dir` | Keeps the Cargo cache in `dir/deb` or `dir/rpm-<release>`, not in a volume. |

`mise run local:test-install` makes sure that the installed program has the version of its package. A
change of the output of `lokaldrive --version` needs a change of `same_version` in this task.

## Version

The version is the highest release tag `v<major>.<minor>.<patch>` in the history. Other tags,
such as `vtest` or `v1.2`, do not count. No file contains the version. `mise run local:version`
shows it, and only this task calculates it.

- On the tag `v0.1.0`, a build has the version `0.1.0-1`.
- Three commits after the tag, a build has the version `0.1.0-1.3.gabc1234`.
- A local build with uncommitted changes also gets the time of the build:
  `0.1.0-1.3.gabc1234.dirty.202612021430`. Thus each new try installs over the last one.
- The CI does not accept uncommitted changes.
- To see the version of an installed build, use `lokaldrive --version` or `rpm -q lokaldrive`,
  or look below the title of the window.

## CI and release

`ci.yml` checks each pull request. `test-install` installs the packages from the repositories that
the same run made.

Each commit of `main` is a release. `release.yml` creates its tag from the Conventional Commits, runs
the full CI, creates the GitHub release, then publishes the dnf and apt repositories. The packages of
a release do not use the Cargo cache. The decision [0007](decision/0007-release-for-each-commit.md)
gives the reasons.

GitHub writes the release notes from the titles of the pull requests. Thus each title is a
Conventional Commit that the user can understand.
