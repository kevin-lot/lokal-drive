# The image that builds the RPMs of one Fedora release (mise-tasks/local/package).
# BASE: the Fedora image (build-image.sh). RUST: the Rust version of mise.toml.
ARG BASE
FROM $BASE
ARG RUST

RUN dnf --assumeyes --quiet install gcc gnupg2 gtk4-devel libadwaita-devel rpm-build \
    systemd-rpm-macros xz \
  && dnf clean all

# Rust, from its tarball, after a check of its signature (install-rust.sh).
COPY install-rust.sh rust-key.asc /tmp/rust/
RUN bash /tmp/rust/install-rust.sh "$RUST" /tmp/rust/rust-key.asc \
  && rm --force --recursive /tmp/rust
