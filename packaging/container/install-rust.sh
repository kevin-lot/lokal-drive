#!/usr/bin/env bash
# Installs Rust <version> from its signed tarball, in the build of the images.
# Usage: install-rust.sh <version> <key file>. Nothing runs before the signature check.
set -o errexit -o nounset -o pipefail

version=$1
key=$2
# The primary Rust signing key. Only this key is trusted, whatever the key file holds.
# Second source of the fingerprint: SIGNING_KEY_ID in with-rust-key.sh of rust-lang/simpleinfra.
fingerprint=108F66205EAEB0AAA8DD5E1C85AB96E6FA1BE5FE
name=rust-$version-x86_64-unknown-linux-gnu
url=https://static.rust-lang.org/dist/$name.tar.xz

work=$(mktemp --directory)
cd "$work"
GNUPGHOME="$work/gnupg"
export GNUPGHOME
mkdir --mode=700 "$GNUPGHOME"

# The keyring of gpgv gets the key with this fingerprint only (and its subkeys). Another key
# in the key file is never exported, so it is never trusted.
gpg --batch --import --quiet "$key"
gpg --batch --export --output rust.gpg "$fingerprint"
if [[ ! -s rust.gpg ]]; then
  echo "$key does not hold the Rust signing key $fingerprint" >&2
  exit 1
fi

curl --fail --output "$name.tar.xz" --show-error --silent "$url"
curl --fail --output "$name.tar.xz.asc" --show-error --silent "$url.asc"
# gpgv trusts only the keys of the keyring that it gets: here, the Rust key alone.
gpgv --keyring "$work/rust.gpg" "$name.tar.xz.asc" "$name.tar.xz"

tar --extract --file "$name.tar.xz" --xz
"$name/install.sh" --components=cargo,rustc,rust-std-x86_64-unknown-linux-gnu --prefix=/usr/local
cd /
rm --force --recursive "$work"
