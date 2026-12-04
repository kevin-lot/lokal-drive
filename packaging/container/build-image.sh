# shellcheck shell=bash disable=SC2034 # the tasks that load this file use its variables
# Loaded by mise-tasks/package and mise-tasks/sign-repos (`source`): builds the container
# images of this folder (build_image), from the pinned base images, with podman or docker.

# The base images, pinned by the digest of their index, with the date of the digest. The
# packages are built in them, and the signing key goes into the Debian image: a tag can move,
# a digest cannot. To update them: docs/maintainer.md, "Update the container images".
debian_image=docker.io/library/debian:stable@sha256:a32b8984739287d78c4783b0825bdaaad187d157b16a98e0c0c5e5f2675d81fa # 2026-11-23
declare -A fedora_image=(
  [44]=registry.fedoraproject.org/fedora:44@sha256:d317f1db22b7782036867979e7333f58c81d46a3d9a5ca8e07812118b3373709 # 2026-12-03
  [45]=registry.fedoraproject.org/fedora:45@sha256:e61010c2e5b14f0805903f20f7f91d336c1a9fd9ecd064b9bc0821a4f2e968e3 # 2026-12-03
)

# podman if it is installed, else docker. `command -v` has no long form.
engine=$(command -v podman docker | head --lines=1)

# Builds the image of packaging/container/<name>.containerfile, with the build arguments that
# follow (NAME=value), and prints its tag. The tag holds a hash of the containerfile, of the
# files that it copies (COPY) and of the arguments: the image is built once, and again only
# after a change.
#
#   image=$(build_image build-rpm BASE="${fedora_image[45]}" RUST=1.100.1)
build_image() {
  local name=$1
  shift
  local arg args=() copied dir=packaging/container file tag
  file="$dir/$name.containerfile"
  for arg in "$@"; do
    args+=(--build-arg "$arg")
  done
  # The sources of each COPY: all its words but the first and the last.
  mapfile -t copied < <(awk '$1 == "COPY" { for (i = 2; i < NF; i++) print $i }' "$file")
  tag="lokaldrive-$name:$({
    cat "$file" "${copied[@]/#/$dir/}"
    printf '%s\n' "$@"
  } | sha256sum | cut --characters=1-12)"
  if ! "$engine" image inspect "$tag" >/dev/null 2>&1; then
    echo "Building the image $tag (once)…" >&2
    "$engine" build "${args[@]}" --file "$file" --quiet --tag "$tag" "$dir" >/dev/null
  fi
  echo "$tag"
}
