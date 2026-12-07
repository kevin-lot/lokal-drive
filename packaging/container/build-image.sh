# shellcheck shell=bash disable=SC2034 # the tasks that load this file use its variables
# mise-tasks/package and mise-tasks/sign-package-repos load this file. It builds the images of
# this folder.

# The base images, pinned by digest, with its date: a tag can move, a digest cannot.
# The signing key goes into the Debian image.
debian_image=docker.io/library/debian:stable@sha256:a32b8984739287d78c4783b0825bdaaad187d157b16a98e0c0c5e5f2675d81fa # 2026-11-23
declare -A fedora_image=(
  [44]=registry.fedoraproject.org/fedora:44@sha256:d317f1db22b7782036867979e7333f58c81d46a3d9a5ca8e07812118b3373709 # 2026-12-03
  [45]=registry.fedoraproject.org/fedora:45@sha256:e61010c2e5b14f0805903f20f7f91d336c1a9fd9ecd064b9bc0821a4f2e968e3 # 2026-12-03
)

# podman if it is installed, else docker. `command -v` has no long form.
# Do not use `command -v podman docker | head`. If head stops before the second line, the pipe
# fails with SIGPIPE.
engine=$(command -v podman || command -v docker || true)

# Builds packaging/container/<name>.containerfile with NAME=value arguments, and prints its tag.
# The tag has a hash of the files and the arguments: the image is built again only after a change.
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
