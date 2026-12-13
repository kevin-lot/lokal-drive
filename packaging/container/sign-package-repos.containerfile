# The image of sign-package-repos.sh (mise-tasks/local/sign-package-repos). The signing key goes
# into it: its base is pinned by digest. BASE: the Debian image (build-image.sh).
ARG BASE
FROM $BASE
ENV DEBIAN_FRONTEND=noninteractive

RUN apt-get --quiet=2 update \
  && apt-get --quiet=2 install --yes apt-utils createrepo-c gnupg rpm >/dev/null \
  && rm --force --recursive /var/lib/apt/lists/*
