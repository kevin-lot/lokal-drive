Name:           lokaldrive
# Packages only: the tests are a step of their own (`mise run check`), and no debug packages.
%global debug_package %{nil}
# The version of Cargo.toml, given by `mise run package`.
Version:        %{lokaldrive_version}
# 1 for a release; 1.<date>.<time>.git<commit> for a local build (mise run package), which
# sorts after the release it follows, so `dnf install` upgrades to it.
Release:        %{?lokaldrive_release}%{!?lokaldrive_release:1}%{?dist}
Summary:        On-demand Google Drive client: see everything, keep what you choose
License:        GPL-3.0-or-later
Packager:       Lokal Drive <mail+lokaldrive@kevinlot.me>
Source0:        %{name}-%{version}.tar.gz

# Rust (cargo, rustc) comes from mise.toml, installed in the build image by `mise run package`.
BuildRequires:  gcc
BuildRequires:  gtk4-devel >= 4.14
BuildRequires:  libadwaita-devel >= 1.5
BuildRequires:  systemd-rpm-macros
Requires:       fuse3
Recommends:     xdg-utils

%description
Lokal Drive mounts the whole of My Drive as a folder. Contents are downloaded when
opened; pinned folders always stay on this device and work offline. A window shows
the whole Drive to choose what stays on this device. Local changes are sent back to
Drive, with conflict copies instead of overwrites. Not affiliated with Google.

%package        nautilus
Summary:        Nautilus (GNOME Files) integration for Lokal Drive
BuildArch:      noarch
Requires:       %{name} = %{version}-%{release}
Requires:       nautilus-python
# Installed automatically wherever Nautilus is.
Supplements:    (%{name} and nautilus)

%description    nautilus
Context menu (always keep on this device, free up space) and an Availability column
for items of the Lokal Drive folder in Nautilus.

%package        nemo
Summary:        Nemo (Cinnamon Files) integration for Lokal Drive
BuildArch:      noarch
Requires:       %{name} = %{version}-%{release}
Requires:       nemo-python
# Installed automatically wherever Nemo is.
Supplements:    (%{name} and nemo)

%description    nemo
Context menu (always keep on this device, free up space) and an Availability column
for items of the Lokal Drive folder in Nemo.

%prep
%autosetup

%build
cargo build --locked --package lokaldrive --package lokaldrive-gui --release

%install
# `install -D` (create the parent folders) has no long form.
install -D --mode=0755 --preserve-timestamps ${CARGO_TARGET_DIR:-target}/release/lokaldrive \
  %{buildroot}%{_bindir}/lokaldrive
install -D --mode=0755 --preserve-timestamps ${CARGO_TARGET_DIR:-target}/release/lokaldrive-gui \
  %{buildroot}%{_bindir}/lokaldrive-gui
install -D --mode=0644 --preserve-timestamps packaging/files/lokaldrive.service \
  %{buildroot}%{_userunitdir}/lokaldrive.service
install -D --mode=0644 --preserve-timestamps packaging/files/lokaldrive.xml \
  %{buildroot}%{_datadir}/mime/packages/lokaldrive.xml
install -D --mode=0644 --preserve-timestamps packaging/files/lokaldrive-open.desktop \
  %{buildroot}%{_datadir}/applications/lokaldrive-open.desktop
install -D --mode=0644 --preserve-timestamps packaging/files/org.lokaldrive.LokalDrive.desktop \
  %{buildroot}%{_datadir}/applications/org.lokaldrive.LokalDrive.desktop
install -D --mode=0644 --preserve-timestamps \
  --target-directory=%{buildroot}%{_datadir}/icons/hicolor/scalable/emblems \
  crates/lokaldrive/integrations/emblems/*.svg
install -D --mode=0644 --preserve-timestamps crates/lokaldrive/integrations/filemanager.py \
  %{buildroot}%{_datadir}/nautilus-python/extensions/lokaldrive.py
install -D --mode=0644 --preserve-timestamps crates/lokaldrive/integrations/filemanager.py \
  %{buildroot}%{_datadir}/nemo-python/extensions/lokaldrive.py
# The folder doc/ keeps its name, so the links of README.md and of doc/DOC.md work. Each file by
# name: an untracked file in doc/ does not go into the package.
install -D --mode=0644 --preserve-timestamps README.md %{buildroot}%{_docdir}/%{name}/README.md
install -D --mode=0644 --preserve-timestamps --target-directory=%{buildroot}%{_docdir}/%{name}/doc \
  doc/DOC.md doc/development.md doc/google-cloud-setup.md doc/manual.md doc/security-audit.md

%files
%license LICENSE TRADEMARKS.md
%doc %{_docdir}/%{name}
%{_bindir}/lokaldrive
%{_bindir}/lokaldrive-gui
%{_userunitdir}/lokaldrive.service
%{_datadir}/mime/packages/lokaldrive.xml
%{_datadir}/applications/lokaldrive-open.desktop
%{_datadir}/applications/org.lokaldrive.LokalDrive.desktop
%{_datadir}/icons/hicolor/scalable/emblems/emblem-lokaldrive-*.svg

%files nautilus
%{_datadir}/nautilus-python/extensions/lokaldrive.py

%files nemo
%{_datadir}/nemo-python/extensions/lokaldrive.py

%changelog
* Wed Dec 02 2026 Lokal Drive <mail+lokaldrive@kevinlot.me> - 0.1.0-1
- First release: the changes of each version are in its GitHub release
