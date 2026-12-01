#!/usr/bin/env bash
# Builds the packages in containers (podman or docker): no build tools needed on the host.
#
#   packaging/package.sh rpm   # Fedora RPMs     -> packaging/out/
#   packaging/package.sh deb   # Debian packages -> packaging/out/
#
# Fast by default, for trying a change: the build tools live in an image made once (and again
# when this script changes them), and Cargo's downloads and compiled crates stay in a volume
# (lokaldrive-build-rpm, lokaldrive-build-deb), so only what changed is compiled again.
#
#   FULL=1      also runs the tests in the package build and makes the debug packages (CI);
#   CLEAN=1     forgets the Cargo cache first (a build from scratch);
#   FEDORA=45, DEBIAN=13: distribution versions (defaults: latest Fedora, Debian stable).
set -euo pipefail

cd "$(dirname "$0")/.."
engine=$(command -v podman || command -v docker)
version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
out=packaging/out
mkdir -p "$out"

# Release 1 for the commit tagged v$version, with nothing changed since. Otherwise the date,
# time and commit of this build: installed packages tell which build they are, and a later
# build sorts after an earlier one (`dnf install` upgrades).
release_of() {
    if git describe --exact-match --tags --match "v$version" HEAD >/dev/null 2>&1 \
        && [ -z "$(git status --porcelain)" ]; then
        echo 1
        return
    fi
    local release
    release="1.$(date +%Y%m%d.%H%M).git$(git rev-parse --short HEAD 2>/dev/null || echo none)"
    if [ -n "$(git status --porcelain 2>/dev/null)" ]; then
        release="$release.dirty"
    fi
    echo "$release"
}
release=$(release_of)
build="$version-$release"
echo "Building $build" >&2

# The working tree (committed or not), without build outputs.
tarball="$out/lokaldrive-$version.tar.gz"
tar --exclude=./target --exclude=./packaging/out --exclude=.git \
    --transform "s,^\.,lokaldrive-$version," -czf "$tarball" .

# Builds the image described on stdin once, named after its content: a change makes a new one.
builder() {
    local name=$1 recipe tag
    recipe=$(cat)
    tag="lokaldrive-builder-$name:$(printf '%s' "$recipe" | sha256sum | cut -c1-12)"
    if ! "$engine" image inspect "$tag" >/dev/null 2>&1; then
        echo "Preparing the $name build image (once)…" >&2
        printf '%s\n' "$recipe" | "$engine" build -q -t "$tag" - >/dev/null
    fi
    echo "$tag"
}

# The Cargo cache of a format, emptied first with CLEAN=1.
cache() {
    local volume="lokaldrive-build-$1"
    if [ -n "${CLEAN:-}" ]; then
        "$engine" volume rm -f "$volume" >/dev/null 2>&1 || true
    fi
    echo "$volume"
}

case "${1:-}" in
rpm)
    image=$(builder rpm <<EOF
FROM registry.fedoraproject.org/fedora:${FEDORA:-latest}
RUN dnf -y -q install rpm-build cargo rust gcc systemd-rpm-macros gtk4-devel libadwaita-devel \
    && dnf clean all
EOF
)
    options="--define 'lokaldrive_release $release'"
    if [ -z "${FULL:-}" ]; then
        options="$options --nocheck --define 'debug_package %{nil}'"
    fi
    rm -f "$out"/*.rpm
    "$engine" run --rm -v "$PWD/packaging:/packaging:Z" -v "$(cache rpm):/cache:Z" \
        -e CARGO_HOME=/cache/cargo -e CARGO_TARGET_DIR=/cache/target \
        -e LOKALDRIVE_BUILD="$build" "$image" bash -euc "
        mkdir -p ~/rpmbuild/SOURCES
        cp /packaging/out/*.tar.gz ~/rpmbuild/SOURCES/
        rpmbuild -bb $options /packaging/rpm/lokaldrive.spec
        cp ~/rpmbuild/RPMS/*/*.rpm /packaging/out/"
    ;;
deb)
    image=$(builder deb <<EOF
FROM docker.io/library/debian:${DEBIAN:-stable}
RUN apt-get -qq update && apt-get -qq install -y curl build-essential pkg-config \
    ca-certificates libadwaita-1-dev libgtk-4-dev >/dev/null && rm -rf /var/lib/apt/lists/*
RUN curl -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal -q \
    && /root/.cargo/bin/cargo install -q cargo-deb --locked
ENV PATH=/root/.cargo/bin:\$PATH
EOF
)
    # The registry only: the toolchain and cargo-deb stay in the image's ~/.cargo. The deb
    # revision stays 1 (the integrations depend on it); the programs carry the build.
    rm -f "$out"/*.deb
    "$engine" run --rm -v "$PWD/packaging:/packaging:Z" -v "$(cache deb):/cache:Z" \
        -e CARGO_TARGET_DIR=/cache/target -e LOKALDRIVE_BUILD="$build" \
        "$image" bash -euc '
        mkdir -p /cache/registry && ln -sfn /cache/registry ~/.cargo/registry
        mkdir /build && tar -xzf /packaging/out/*.tar.gz -C /build --strip-components=1
        cd /build
        cargo build --release --locked -p lokaldrive-gui
        cargo deb -p lokaldrive --locked -o /packaging/out/
        cargo deb -p lokaldrive --variant nautilus --no-build -o /packaging/out/
        cargo deb -p lokaldrive --variant nemo --no-build -o /packaging/out/'
    ;;
*)
    echo "usage: $0 rpm|deb" >&2
    exit 2
    ;;
esac
ls -1 "$out"
