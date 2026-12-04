#!/usr/bin/env bash
# Runs in the image of build-rpm.containerfile (mise-tasks/package). Builds the RPMs from the
# tarball in /packaging/out, and puts them there.
#
# Environment:
#   LOKALDRIVE_BUILD  the version of this build: <version>-<release>.
set -o errexit -o nounset -o pipefail

version=${LOKALDRIVE_BUILD%%-*}
release=${LOKALDRIVE_BUILD#*-}

mkdir --parents ~/rpmbuild/SOURCES
cp "/packaging/out/lokaldrive-$version.tar.gz" ~/rpmbuild/SOURCES/
# `rpmbuild -bb` (build the binary packages) has no long form.
rpmbuild -bb --define "lokaldrive_release $release" --define "lokaldrive_version $version" \
  /packaging/rpm/lokaldrive.spec
cp ~/rpmbuild/RPMS/*/*.rpm /packaging/out/
