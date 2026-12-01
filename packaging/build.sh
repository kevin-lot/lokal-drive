#!/usr/bin/env bash
# Builds the packages in containers (podman or docker): no build tools needed on the host.
#
#   packaging/build.sh rpm   # Fedora RPMs     -> packaging/out/
#   packaging/build.sh deb   # Debian packages -> packaging/out/
#
# Distribution versions: FEDORA=45, DEBIAN=13 (defaults: latest Fedora, Debian stable).
set -euo pipefail

cd "$(dirname "$0")/.."
engine=$(command -v podman || command -v docker)
version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
out=packaging/out
mkdir -p "$out"

# The working tree (committed or not), without build outputs.
tarball="$out/lokaldrive-$version.tar.gz"
tar --exclude=./target --exclude=./packaging/out --exclude=.git \
    --transform "s,^\.,lokaldrive-$version," -czf "$tarball" .

case "${1:-}" in
rpm)
    "$engine" run --rm -v "$PWD/packaging:/packaging:Z" \
        "registry.fedoraproject.org/fedora:${FEDORA:-latest}" bash -euc '
        dnf -y -q install rpm-build cargo rust gcc systemd-rpm-macros gtk4-devel libadwaita-devel
        mkdir -p ~/rpmbuild/SOURCES
        cp /packaging/out/*.tar.gz ~/rpmbuild/SOURCES/
        rpmbuild -bb /packaging/rpm/lokaldrive.spec
        cp ~/rpmbuild/RPMS/*/*.rpm /packaging/out/'
    ;;
deb)
    "$engine" run --rm -v "$PWD/packaging:/packaging:Z" \
        "docker.io/library/debian:${DEBIAN:-stable}" bash -euc '
        apt-get -qq update
        apt-get -qq install -y curl build-essential pkg-config ca-certificates \
            libadwaita-1-dev libgtk-4-dev >/dev/null
        curl -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal -q
        . ~/.cargo/env
        cargo install -q cargo-deb --locked
        mkdir /build && tar -xzf /packaging/out/*.tar.gz -C /build --strip-components=1
        cd /build
        cargo build --release --locked -p lokaldrive-gui
        cargo deb -p lokaldrive --locked
        cargo deb -p lokaldrive --variant nautilus --no-build
        cargo deb -p lokaldrive --variant nemo --no-build
        cp target/debian/*.deb /packaging/out/'
    ;;
*)
    echo "usage: $0 rpm|deb" >&2
    exit 2
    ;;
esac
ls -1 "$out"
