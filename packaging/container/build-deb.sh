#!/usr/bin/env bash
# Runs in the image of build-deb.containerfile (mise-tasks/package). Builds the deb packages
# from the tarball in /packaging/out, and puts them there.
#
# Environment:
#   LOKALDRIVE_BUILD  the version of this build: <version>-<release>.
set -o errexit -o nounset -o pipefail

version=${LOKALDRIVE_BUILD%%-*}

mkdir --parents /build
tar --directory /build --extract --file "/packaging/out/lokaldrive-$version.tar.gz" --gzip \
  --strip-components=1
cd /build

# cargo-deb cannot write the version into a dependency: the packages of the file manager
# extensions need `lokaldrive (= <version>)`. Write it into this copy of the sources.
sed --in-place "s/@VERSION@/$LOKALDRIVE_BUILD/" crates/lokaldrive/Cargo.toml

cargo build --locked --package lokaldrive-gui --release
cargo deb --deb-version "$LOKALDRIVE_BUILD" --locked --output /packaging/out/ \
  --package lokaldrive
for variant in nautilus nemo; do
  cargo deb --deb-version "$LOKALDRIVE_BUILD" --no-build --output /packaging/out/ \
    --package lokaldrive --variant "$variant"
done
