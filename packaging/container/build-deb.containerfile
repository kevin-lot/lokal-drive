# The image that builds the deb packages (mise-tasks/local/package).
# BASE: the Debian image (build-image.sh). RUST: the Rust version of mise.toml.
ARG BASE
FROM $BASE
# The cargo-deb release, and the SHA-256 of its package.
ARG CARGO_DEB=3.8.0
ARG CARGO_DEB_SHA256=c6bd0a4affaa232814cc615b2597457f1d44fdfe1c8ebd643f3a491a1f244040
ARG RUST

RUN apt-get --quiet=2 update \
  && apt-get --quiet=2 install --yes build-essential ca-certificates curl gnupg libadwaita-1-dev \
    libgtk-4-dev pkg-config xz-utils >/dev/null \
  && rm --force --recursive /var/lib/apt/lists/*

# Rust, from its tarball, after a check of its signature (install-rust.sh).
COPY install-rust.sh rust-key.asc /tmp/rust/
RUN bash /tmp/rust/install-rust.sh "$RUST" /tmp/rust/rust-key.asc \
  && rm --force --recursive /tmp/rust

# The package of cargo-deb, not a compilation of it: its version is pinned, and its checksum
# is checked.
RUN curl --fail --location --output /tmp/cargo-deb.deb --show-error --silent \
    "https://github.com/kornelski/cargo-deb/releases/download/v$CARGO_DEB/cargo-deb_$CARGO_DEB-1_amd64.deb" \
  && echo "$CARGO_DEB_SHA256  /tmp/cargo-deb.deb" | sha256sum --check --quiet \
  && apt-get --quiet=2 install --yes /tmp/cargo-deb.deb >/dev/null \
  && rm /tmp/cargo-deb.deb
