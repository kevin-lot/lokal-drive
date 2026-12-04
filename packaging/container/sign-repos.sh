#!/usr/bin/env bash
# Runs in the image of sign-repos.containerfile (mise-tasks/sign-repos). Makes the signed
# repositories in /packaging/repo from the packages in /packaging/out.
#
# Environment:
#   REPO_SIGNING_KEY  the armored secret GPG key, without passphrase;
#   TEST_KEY=1        sign with a throwaway key instead;
#   URL               where the website is served.
set -o errexit -o nounset -o pipefail

out=/packaging/out
site=/packaging/repo

# 1. The key, in a temporary keyring that goes away with the container.
GNUPGHOME=$(mktemp --directory)
export GNUPGHOME
if [[ -n "${TEST_KEY:-}" ]]; then
  gpg --batch --passphrase "" --quick-gen-key "Lokal Drive test key" rsa3072 sign never \
    2>/dev/null
fi
if [[ -z "${TEST_KEY:-}" ]]; then
  printf '%s\n' "$REPO_SIGNING_KEY" | gpg --batch --import 2>/dev/null
fi
# The fingerprint: field 10 of the `fpr` line. `awk -F`: mawk has no long form.
key=$(gpg --list-secret-keys --with-colons 2>/dev/null \
  | awk -F : '$1 == "fpr" { print $10; exit }')

sign() {
  gpg --batch --local-user "$key" --quiet --yes "$@"
}

rm --force --recursive "$site"

# 2. dnf: one repository for each Fedora release, in rpm/<release> (dnf reads
# rpm/$releasever). The release is the `.fc<release>` in the name of each RPM.
for rpm in "$out"/*.rpm; do
  if [[ ! $rpm =~ \.fc([0-9]+)\. ]]; then
    echo "No .fc<release> in the name of $rpm" >&2
    exit 1
  fi
  mkdir --parents "$site/rpm/${BASH_REMATCH[1]}"
  cp "$rpm" "$site/rpm/${BASH_REMATCH[1]}/"
done
for release in "$site"/rpm/*; do
  # Sign each RPM, then the index. rpmsign warns that there is no terminal: hide only this
  # warning.
  rpmsign --addsign --define "_gpg_name $key" "$release"/*.rpm \
    2> >(grep --invert-match GPG_TTY >&2) >/dev/null
  createrepo_c --quiet "$release"
  sign --armor --detach-sign "$release/repodata/repomd.xml"
done

# 3. apt: one flat repository for all the releases, in deb/.
mkdir --parents "$site/deb"
cp "$out"/*.deb "$site/deb/"
cd "$site/deb"
apt-ftparchive packages . >Packages
gzip --best --keep --no-name Packages
apt-ftparchive --option APT::FTPArchive::Release::Label="Lokal Drive" \
  --option APT::FTPArchive::Release::Origin="Lokal Drive" release . >Release
sign --clearsign --output InRelease Release
sign --armor --detach-sign --output Release.gpg Release

# 4. The files that the users add, and the home page.
cd "$site"
gpg --armor --export "$key" >lokaldrive.asc
# dnf replaces $releasever: it is not a shell variable.
cat >lokaldrive.repo <<REPO
[lokaldrive]
name=Lokal Drive
baseurl=$URL/rpm/\$releasever
enabled=1
gpgcheck=1
repo_gpgcheck=1
gpgkey=$URL/lokaldrive.asc
REPO
# apt (deb822 format): the key is in the file, so there is only one file to add. In a
# multi-line field, each line starts with a space, and an empty line is a ".".
{
  printf 'Types: deb\nURIs: %s/deb/\nSuites: ./\nSigned-By:\n' "$URL"
  sed 's/^$/./; s/^/ /' lokaldrive.asc
} >lokaldrive.sources
cp /packaging/github-pages/index.html "$site/"
