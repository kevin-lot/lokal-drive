# Contributing

## Tools

[mise](https://mise.jdx.dev) installs the tools of `mise.toml` and runs the tasks of
`mise-tasks/`. The CI runs the same tasks.

```bash
mise install                    # Rust, actionlint, cargo-audit, osv-scanner, shellcheck, shfmt
mise run check                  # workflows, shell, format, order, clippy, tests
mise run test-fuse              # real FUSE mounts and the full daemon (needs fuse3, dbus)
mise run audit                  # the RustSec and OSV advisories of the crates in Cargo.lock
mise run package rpm            # or deb: the packages, built in a container (packaging/out)
mise run install                # install the last packages and restart the service (sudo)
mise run test-install           # in a container: install the packages as root and check them
TEST_KEY=1 mise run sign-repos  # the signed dnf and apt repositories (packaging/repo)
mise run release                # publish the tagged commit on GitHub, with its packages
```

Before each commit, `mise run check` must pass. When you change the FUSE layer or the mount,
`mise run test-fuse` must pass too.

The decisions about the project, with their reasons, are in [docs/decisions](docs/decisions).
For example:

- the layout of the tasks of `mise-tasks/`: [0001-shell-tasks.md](docs/decisions/0001-shell-tasks.md);
- the state of the network and the waits after failures:
  [0002-connectivity.md](docs/decisions/0002-connectivity.md).

## Packages

`mise run package` builds the packages in a container. It needs podman or docker.

| Package | Contents |
|---|---|
| `lokaldrive` | The program, the window, the systemd user service, the Google Docs link handler and the menu item. |
| `lokaldrive-nautilus` | The Nautilus integration. On Fedora, dnf installs it with Nautilus. |
| `lokaldrive-nemo` | The Nemo integration. On Fedora, dnf installs it with Nemo. |

After the first build, a build is fast. Each image is built again only after a change, and a
volume keeps the Cargo downloads and the compiled crates. These variables change the tasks:

| Variable | Task | Effect |
|---|---|---|
| `CLEAN=1` | `package` | Deletes the Cargo cache first: a build from zero. |
| `DEBIAN=13` | `package` | Builds the deb packages on this Debian release. Its tag is not pinned: use it for a test only. |
| `FEDORA=45` | `package` | Builds the RPMs of this Fedora release only. It must be in `FEDORA_RELEASES`. |
| `FEDORA_RELEASES` | `package` | The Fedora releases that get RPMs. It comes from `mise.toml`. |
| `PACKAGE_CACHE=dir` | `package` | Keeps the Cargo cache in `dir/<format>`, not in a volume. The CI saves this folder. |
| `REPO_SIGNING_KEY` | `sign-repos` | The armored secret GPG key, without a passphrase. It is a secret of the GitHub environment `signing`. |
| `REPO_URL` | `sign-repos` | The address of the website. By default: the GitHub Pages of the project. |
| `TEST_KEY=1` | `sign-repos` | Signs with a throwaway key. The install test of the CI uses it. |

`mise run sign-repos` makes the website of the repositories in `packaging/repo`. The Pages
workflow publishes it at each release:

| Path | Contents |
|---|---|
| `deb/` | The deb packages and their flat index. `InRelease` is signed. |
| `index.html` | The home page (`packaging/github-pages/index.html`). |
| `lokaldrive.asc` | The public signing key. |
| `lokaldrive.repo` | The file for `/etc/yum.repos.d/`. |
| `lokaldrive.sources` | The file for `/etc/apt/sources.list.d/`. It contains the key. |
| `rpm/<release>/` | The RPMs of a Fedora release and their index, all signed. |

## From source

You need the Rust of `mise.toml`, `fuse3`, GTK 4.14 or later and libadwaita 1.5 or later. You
also need their development files:

- Fedora: `gtk4-devel libadwaita-devel`
- Debian, Ubuntu: `libgtk-4-dev libadwaita-1-dev`

```bash
cargo build --release
target/release/lokaldrive install
```

`lokaldrive install` copies `lokaldrive` and `lokaldrive-gui` to `~/.local/bin`. It adds the
service and the desktop files to your home folder. Then it starts the service.
`lokaldrive uninstall` removes these files. It keeps the settings and the data. Without the
window, sign in with `lokaldrive login`.

## Dependencies

Each Monday, an agent updates the Rust dependencies and the tools of `mise.toml`. It opens a
pull request, or adds its commits to the pull request that is open. Examine this pull request
as any other. The CI runs on it.

## Version

The version is the last git tag `v<version>`. No file contains it. `mise run version` shows
it. On the tag `v0.1.0`, a build has the version `0.1.0-1`. Three commits after the tag, it has the
version `0.1.0-1.3.gabc1234`.

A local build with uncommitted changes also gets the time of the build:
`0.1.0-1.3.gabc1234.dirty.202612021430`. Each new try then installs over the last one. The CI
does not accept uncommitted changes.

## Release

1. On a branch, in [CHANGELOG.md](CHANGELOG.md), move the *Unreleased* part below the new
   version.
2. Commit, push and open a pull request. Merge it when the CI passes.
3. Tag the commit of this pull request on `main`, not the last commit of `main`: a pull
   request merged after it is not in the release. Then push the tag and publish from it:

   ```bash
   git fetch origin
   commit=$(gh pr view <number> --json mergeCommit --jq .mergeCommit.oid)
   git tag --annotate --message "Lokal Drive 0.2.0" v0.2.0 "$commit"
   git push origin v0.2.0
   git switch --detach v0.2.0
   mise run release
   git switch main
   ```

   `mise run release` stops when the tag is not on the commit that adds the section of the
   version to CHANGELOG.md, or when a change is left under *Unreleased*.

The release starts the Pages workflow. This workflow signs the dnf and apt repositories and
publishes them on GitHub Pages.

The state of the repository and the tasks of the maintainer are in
[docs/maintainer.md](docs/maintainer.md).
