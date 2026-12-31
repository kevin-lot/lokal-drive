//! `lokaldrive install` and `uninstall`: the systemd user unit, the handler of Google Docs links,
//! and the file manager extensions. All goes under the home of the user: no root access is needed.

use std::env;
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::io::ErrorKind;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;

use lokaldrive_exit::OrError as _;
use lokaldrive_exit::OrNone as _;

use crate::config;
use crate::config::ConfigError;

/// The window, installed next to `lokaldrive`.
pub(crate) const GUI_PROGRAM: &str = "lokaldrive-gui";
/// The exit code of a failure that only the user can correct (`EX_CONFIG` of `sysexits.h`):
/// systemd does not start the daemon again.
pub(crate) const PERMANENT_FAILURE: u8 = 78;
/// The guide to create a Google OAuth client, in the packages.
pub(crate) const SETUP_GUIDE: &str = "/usr/share/doc/lokaldrive/doc/google-cloud-setup.md";
/// Program path in the packages.
pub(crate) const SYSTEM_BIN: &str = "/usr/bin/lokaldrive";
pub(crate) const UNIT_NAME: &str = "lokaldrive.service";
const DESKTOP_FILE: &str = "lokaldrive-open.desktop";
/// The extension's emblems, installed in the hicolor theme so every icon theme finds them.
const EMBLEMS: [Emblem; 4] = [
    Emblem {
        file: "emblem-lokaldrive-cached.svg",
        svg: include_str!("../integrations/emblems/emblem-lokaldrive-cached.svg"),
    },
    Emblem {
        file: "emblem-lokaldrive-downloading.svg",
        svg: include_str!("../integrations/emblems/emblem-lokaldrive-downloading.svg"),
    },
    Emblem {
        file: "emblem-lokaldrive-kept.svg",
        svg: include_str!("../integrations/emblems/emblem-lokaldrive-kept.svg"),
    },
    Emblem {
        file: "emblem-lokaldrive-online.svg",
        svg: include_str!("../integrations/emblems/emblem-lokaldrive-online.svg"),
    },
];
const FILE_MANAGERS: &[FileManager] = &[
    FileManager {
        bindings: &[
            "/usr/lib64/nautilus/extensions-4/libnautilus-python.so",
            "/usr/lib/nautilus/extensions-4/libnautilus-python.so",
            "/usr/lib/x86_64-linux-gnu/nautilus/extensions-4/libnautilus-python.so",
            "/usr/lib/aarch64-linux-gnu/nautilus/extensions-4/libnautilus-python.so",
        ],
        host: "nautilus",
        install_hint: "`sudo dnf install nautilus-python` (Fedora) or \
                       `sudo apt install python3-nautilus` (Debian, Ubuntu), then `nautilus -q`",
        label: "Nautilus (GNOME Files)",
        program: "nautilus",
    },
    FileManager {
        bindings: &[
            "/usr/lib64/nemo/extensions-3.0/libnemo-python.so",
            "/usr/lib/nemo/extensions-3.0/libnemo-python.so",
            "/usr/lib/x86_64-linux-gnu/nemo/extensions-3.0/libnemo-python.so",
            "/usr/lib/aarch64-linux-gnu/nemo/extensions-3.0/libnemo-python.so",
        ],
        host: "nemo",
        install_hint: "`sudo dnf install nemo-python` (Fedora) or \
                       `sudo apt install nemo-python` (Debian, Ubuntu, Mint), then `nemo -q`",
        label: "Nemo (Cinnamon Files)",
        program: "nemo",
    },
];
/// One extension for Nautilus and Nemo: they share the API, not the module name.
const FILE_MANAGER_EXTENSION: &str = include_str!("../integrations/filemanager.py");
/// Named after the window's application id, so the desktop shows the window under this entry.
const LAUNCHER_FILE: &str = "org.lokaldrive.LokalDrive.desktop";
const LINK_EXTENSIONS: &[&str] = &[
    "gdoc",
    "gsheet",
    "gslides",
    "gdraw",
    "gform",
    "gjam",
    "gmap",
    "gsite",
    "glink",
];

const MIME_TYPE: &str = "application/x-lokaldrive-link";
/// The launcher's name before the window existed, removed on install.
const OLD_LAUNCHER_FILE: &str = "lokaldrive.desktop";
/// Unit installed by the RPM and deb packages.
const SYSTEM_UNIT: &str = "/usr/lib/systemd/user/lokaldrive.service";

/// Why the integration with the desktop cannot change.
#[derive(Debug, thiserror::Error)]
pub(crate) enum InstallError {
    #[error(transparent)]
    Config(#[from] ConfigError),
    #[error("cannot create {}: {source}", .path.display())]
    CreateFolder { path: PathBuf, source: io::Error },
    #[error("{} is missing: build everything with `cargo build --release`", .0.display())]
    GuiMissing(PathBuf),
    #[error("no parent directory")]
    NoParent,
    #[error("{} is not a Lokal Drive link", .0.display())]
    NotALink(PathBuf),
    #[error("cannot locate this program: {0}")]
    Program(#[source] io::Error),
    #[error("cannot read {}: {source}", .path.display())]
    Read { path: PathBuf, source: io::Error },
    #[error("cannot remove {}: {source}", .path.display())]
    Remove { path: PathBuf, source: io::Error },
    #[error("cannot run {program}: {source}")]
    Run { program: &'static str, source: io::Error },
    #[error("cannot set the permissions of {}: {source}", .path.display())]
    SetMode { path: PathBuf, source: io::Error },
    /// The arguments of the command that failed.
    #[error("`systemctl --user {0}` failed")]
    Systemctl(String),
    #[error("cannot write {}: {source}", .path.display())]
    Write { path: PathBuf, source: io::Error },
}

/// Where each installed file goes.
#[derive(Debug, Clone)]
pub(crate) struct Layout {
    pub applications: PathBuf,
    pub bin: PathBuf,
    /// `<data>/nautilus-python/extensions`, `<data>/nemo-python/extensions`…
    pub data: PathBuf,
    /// The window: `lokaldrive-gui`.
    pub gui: PathBuf,
    pub mime: PathBuf,
    pub unit: PathBuf,
}

impl Layout {
    /// Standard locations, honouring `XDG_CONFIG_HOME` and `XDG_DATA_HOME`.
    pub(crate) fn from_env() -> Result<Self, InstallError> {
        let home = config::home().or_error()?;
        let xdg = |var: &str, fallback: &str| {
            return env::var_os(var).filter(|value| return !value.is_empty()).map_or_else(
                || return home.join(fallback),
                PathBuf::from,
            );
        };
        let config = xdg("XDG_CONFIG_HOME", ".config");
        let data = xdg("XDG_DATA_HOME", ".local/share");
        let mime = data.join("mime");
        return Ok(Self {
            applications: data.join("applications"),
            bin: home.join(".local/bin/lokaldrive"),
            data,
            gui: home.join(".local/bin").join(GUI_PROGRAM),
            mime,
            unit: config.join("systemd/user").join(UNIT_NAME),
        });
    }

    fn emblem(
        &self,
        file: &str,
    ) -> PathBuf {
        return self.data.join("icons/hicolor/scalable/emblems").join(file);
    }

    fn extension(
        &self,
        host: &str,
    ) -> PathBuf {
        return self
            .data
            .join(format!("{host}-python/extensions"))
            .join("lokaldrive.py");
    }
}

pub(crate) struct Options {
    /// Copy this binary to `layout.bin`, and `gui_source` to `layout.gui` (when they run
    /// from elsewhere).
    pub copy_binary: bool,
    /// The window built with this program: `lokaldrive-gui` next to it.
    pub gui_source: PathBuf,
    /// Run `systemctl --user` (enable and start the service).
    pub systemctl: bool,
}

impl Options {
    /// The window next to the running program.
    pub(crate) fn gui_beside_this_program() -> Result<PathBuf, InstallError> {
        let exe = env::current_exe().map_err(InstallError::Program).or_error()?;
        return Ok(exe.with_file_name(GUI_PROGRAM));
    }
}

/// What `install` did, step by step.
#[derive(Debug, Default)]
pub(crate) struct Report {
    pub done: Vec<String>,
    pub hints: Vec<String>,
}

/// An emblem of the file manager: its file name, and its content.
struct Emblem {
    file: &'static str,
    svg: &'static str,
}

/// File managers with an integration: program, Python bindings package hints, and where the
/// bindings library lives (to tell whether they are installed).
struct FileManager {
    bindings: &'static [&'static str],
    host: &'static str,
    install_hint: &'static str,
    label: &'static str,
    program: &'static str,
}

/// Desktop entry that opens a link file in the browser.
#[must_use = "it only builds the text: the caller must write the file"]
pub(crate) fn desktop_entry(bin: &Path) -> String {
    return format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Name=Lokal Drive\n\
         Comment=Open Google Docs in the browser\n\
         Comment[fr]=Ouvrir les documents Google dans le navigateur\n\
         Exec={} open %f\n\
         Icon=folder-remote\n\
         MimeType={MIME_TYPE};\n\
         NoDisplay=true\n\
         Terminal=false\n",
        bin.display()
    );
}

pub(crate) fn install(
    layout: &Layout,
    options: &Options,
) -> Result<Report, InstallError> {
    if packaged() {
        return install_packaged(layout, options);
    }
    let mut report = Report::default();

    let current = env::current_exe().map_err(InstallError::Program).or_error()?;
    if options.copy_binary {
        copy_programs(
            &current,
            &options.gui_source,
            layout,
            &mut report,
        )
        .or_error()?;
    }
    let bin_dir = layout.bin.parent().unwrap_or_else(|| return Path::new("/"));
    if !path_contains(bin_dir) {
        report.hints.push(format!(
            "{} is not in your PATH: add it to use the `lokaldrive` command",
            bin_dir.display()
        ));
    }

    write_atomic(
        unit_file(&layout.bin).as_bytes(),
        0o644,
        &layout.unit,
    )
    .or_error()?;
    report.done.push(format!(
        "systemd unit {}",
        layout.unit.display()
    ));

    install_entries(layout, &mut report).or_error()?;
    install_extensions(layout, &mut report).or_error()?;

    if options.systemctl {
        systemctl(&["daemon-reload"]).or_error()?;
        systemctl(&["enable", "--now", UNIT_NAME]).or_error()?;
        report
            .done
            .push("service enabled and started (`systemctl --user status lokaldrive`)".to_owned());
    }
    return Ok(report);
}

/// Applications menu entry: opens the window, which starts the service if it is stopped
/// (e.g. after an eject).
#[must_use = "it only builds the text: the caller must write the file"]
pub(crate) fn launcher_entry(gui: &Path) -> String {
    return format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Name=Lokal Drive\n\
         GenericName=Cloud storage\n\
         GenericName[fr]=Stockage en ligne\n\
         Comment=Choose what stays on this device\n\
         Comment[fr]=Choisir ce qui reste sur cet appareil\n\
         Exec={}\n\
         Icon=folder-remote\n\
         Categories=Network;FileTransfer;\n\
         Keywords=drive;google;sync;cloud;\n\
         Terminal=false\n",
        gui.display()
    );
}

/// MIME type for Google Docs link files (`*.gdoc`…).
#[must_use = "it only builds the text: the caller must write the file"]
pub(crate) fn mime_package() -> String {
    let globs: String = LINK_EXTENSIONS
        .iter()
        .flat_map(|extension| {
            return [
                "    <glob pattern=\"*.",
                extension,
                "\"/>\n",
            ];
        })
        .collect();
    return format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <mime-info xmlns=\"http://www.freedesktop.org/standards/shared-mime-info\">\n\
         \x20 <mime-type type=\"{MIME_TYPE}\">\n\
         \x20   <comment>Google Docs link</comment>\n\
         \x20   <comment xml:lang=\"fr\">Lien vers un document Google</comment>\n\
         \x20   <generic-icon name=\"text-html\"/>\n\
         {globs}\
         \x20 </mime-type>\n\
         </mime-info>\n"
    );
}

/// `lokaldrive open FILE`: opens a Google Docs link file in the browser.
pub(crate) fn open_link(path: &Path) -> Result<(), InstallError> {
    let text = fs::read_to_string(path)
        .map_err(|source| {
            return InstallError::Read {
                path: path.to_path_buf(),
                source,
            };
        })
        .or_error()?;
    let url = link_url(&text)
        .ok_or_else(|| return InstallError::NotALink(path.to_path_buf()))
        .or_error()?;
    Command::new("xdg-open")
        .arg(&url)
        .spawn()
        .map_err(|source| {
            return InstallError::Run {
                program: "xdg-open",
                source,
            };
        })
        .or_error()?;
    return Ok(());
}

pub(crate) fn systemctl(args: &[&str]) -> Result<(), InstallError> {
    let status = Command::new("systemctl")
        .arg("--user")
        .args(args)
        .status()
        .map_err(|source| {
            return InstallError::Run {
                program: "systemctl",
                source,
            };
        })
        .or_error()?;
    if !status.success() {
        return Err(InstallError::Systemctl(args.join(" ")));
    }
    return Ok(());
}

/// Removes what `install` added. The configuration, local state and cache are kept.
pub(crate) fn uninstall(
    layout: &Layout,
    options: &Options,
) -> Result<Report, InstallError> {
    let mut report = Report::default();
    if packaged() {
        if options.systemctl {
            systemctl(&["disable", "--now", UNIT_NAME]).or_error()?;
        }
        report
            .done
            .push("service stopped and disabled for this user; remove the package to uninstall".to_owned());
        return Ok(report);
    }
    if options.systemctl && layout.unit.exists() {
        // Stopping unmounts; pending local changes stay in the local state.
        systemctl(&["disable", "--now", UNIT_NAME]).or_error()?;
        report.done.push("service stopped and disabled".to_owned());
    }
    let emblems = EMBLEMS.iter().map(|emblem| return layout.emblem(emblem.file));
    for path in [
        layout.unit.clone(),
        layout.applications.join(DESKTOP_FILE),
        layout.applications.join(LAUNCHER_FILE),
        layout.applications.join(OLD_LAUNCHER_FILE),
        layout.mime.join("packages/lokaldrive.xml"),
        layout.extension("nautilus"),
        layout.extension("nemo"),
    ]
    .into_iter()
    .chain(emblems)
    {
        let removed = remove_if_present(&path).or_error()?;
        if removed {
            report.done.push(format!("removed {}", path.display()));
        }
    }
    if options.systemctl {
        systemctl(&["daemon-reload"]).or_error()?;
    }
    update_desktop_databases(layout);
    report.hints.push(
        "kept: ~/.config/lokaldrive (settings), ~/.local/share/lokaldrive (state), \
         ~/.cache/lokaldrive (contents), and the programs themselves"
            .to_owned(),
    );
    return Ok(report);
}

/// The systemd user unit. Its restarts are in
/// `design/decision/0009-restarts-after-a-failure.md`.
#[must_use = "it only builds the text: the caller must write the file"]
pub(crate) fn unit_file(bin: &Path) -> String {
    return format!(
        "[Unit]\n\
         Description=Lokal Drive: Google Drive on demand\n\
         # Stops a tight loop. The delays between the restarts never reach this limit.\n\
         StartLimitIntervalSec=300\n\
         StartLimitBurst=10\n\
         \n\
         [Service]\n\
         Type=notify\n\
         NotifyAccess=main\n\
         ExecStart={bin} mount\n\
         Restart=on-failure\n\
         RestartMaxDelaySec=60\n\
         RestartPreventExitStatus={permanent}\n\
         RestartSec=2\n\
         RestartSteps=4\n\
         TimeoutStartSec=90\n\
         TimeoutStopSec=30\n\
         WatchdogSec=60\n\
         Environment=RUST_LOG=lokaldrive=info,lokaldrive_core=info,fuser=error,warn\n\
         \n\
         [Install]\n\
         WantedBy=default.target\n",
        bin = bin.display(),
        permanent = PERMANENT_FAILURE,
    );
}

/// Writes through a temporary file so a crash never leaves a half-written file.
pub(crate) fn write_atomic(
    data: &[u8],
    mode: u32,
    path: &Path,
) -> Result<(), InstallError> {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = path.parent().ok_or(InstallError::NoParent).or_error()?;
    fs::create_dir_all(dir)
        .map_err(|source| {
            return InstallError::CreateFolder {
                path: dir.to_path_buf(),
                source,
            };
        })
        .or_error()?;
    let tmp = path.with_extension("lokaldrive-tmp");
    fs::write(&tmp, data)
        .map_err(|source| {
            return InstallError::Write {
                path: tmp.clone(),
                source,
            };
        })
        .or_error()?;
    fs::set_permissions(&tmp, fs::Permissions::from_mode(mode))
        .map_err(|source| {
            return InstallError::SetMode {
                path: tmp.clone(),
                source,
            };
        })
        .or_error()?;
    fs::rename(&tmp, path)
        .map_err(|source| {
            return InstallError::Write {
                path: path.to_path_buf(),
                source,
            };
        })
        .or_error()?;
    return Ok(());
}

fn command_exists(name: &str) -> bool {
    return env::var_os("PATH").is_some_and(|paths| {
        return env::split_paths(&paths).any(|dir| return dir.join(name).is_file());
    });
}

/// Copies the program and its window, when they run from elsewhere.
fn copy_programs(
    current: &Path,
    gui_source: &Path,
    layout: &Layout,
    report: &mut Report,
) -> Result<(), InstallError> {
    if !gui_source.is_file() {
        return Err(InstallError::GuiMissing(
            gui_source.to_path_buf(),
        ));
    }
    for (source, target) in [
        (current, &layout.bin),
        (gui_source, &layout.gui),
    ] {
        if source == target {
            continue;
        }
        let program = fs::read(source)
            .map_err(|error| {
                return InstallError::Read {
                    path: source.to_path_buf(),
                    source: error,
                };
            })
            .or_error()?;
        write_atomic(&program, 0o755, target).or_error()?;
        report.done.push(format!(
            "program copied to {}",
            target.display()
        ));
    }
    return Ok(());
}

/// The applications menu, and the program that opens the Google Docs links.
fn install_entries(
    layout: &Layout,
    report: &mut Report,
) -> Result<(), InstallError> {
    for (path, text) in [
        (
            layout.mime.join("packages/lokaldrive.xml"),
            mime_package(),
        ),
        (
            layout.applications.join(DESKTOP_FILE),
            desktop_entry(&layout.bin),
        ),
        (
            layout.applications.join(LAUNCHER_FILE),
            launcher_entry(&layout.gui),
        ),
    ] {
        write_atomic(text.as_bytes(), 0o644, &path).or_error()?;
    }
    remove_if_present(&layout.applications.join(OLD_LAUNCHER_FILE)).or_error()?;
    report
        .done
        .push("\"Lokal Drive\" in the applications menu (opens the window)".to_owned());
    update_desktop_databases(layout);
    run_optional(
        &[
            "default".as_ref(),
            DESKTOP_FILE.as_ref(),
            MIME_TYPE.as_ref(),
        ],
        "xdg-mime",
    );
    report
        .done
        .push("Google Docs links (.gdoc…) open in the browser".to_owned());
    return Ok(());
}

/// The emblems, and the extension of each file manager of this computer.
fn install_extensions(
    layout: &Layout,
    report: &mut Report,
) -> Result<(), InstallError> {
    for Emblem { file, svg } in EMBLEMS {
        write_atomic(
            svg.as_bytes(),
            0o644,
            &layout.emblem(file),
        )
        .or_error()?;
    }
    for manager in FILE_MANAGERS {
        if !command_exists(manager.program) {
            continue;
        }
        write_atomic(
            FILE_MANAGER_EXTENSION.as_bytes(),
            0o644,
            &layout.extension(manager.host),
        )
        .or_error()?;
        report.done.push(format!(
            "{} extension (emblems, menu and Availability column)",
            manager.label
        ));
        if !manager
            .bindings
            .iter()
            .any(|library| return Path::new(library).exists())
        {
            report.hints.push(format!(
                "the {} extension needs its Python bindings: {}",
                manager.label, manager.install_hint
            ));
        }
    }
    return Ok(());
}

/// Package installation: the files are system-wide, only the per-user service is left.
fn install_packaged(
    layout: &Layout,
    options: &Options,
) -> Result<Report, InstallError> {
    let mut report = Report::default();
    if layout.unit.exists() {
        // An earlier installation in the home directory overrides the package's unit.
        report.hints.push(format!(
            "{} comes from an installation in your home directory and hides the \
             package's service: run `{} uninstall` from that installation first",
            layout.unit.display(),
            layout.bin.display()
        ));
    }
    if !options.systemctl {
        report
            .done
            .push("installed by a package: files are in place, `lokaldrive install` starts it".to_owned());
        return Ok(report);
    }
    systemctl(&["enable", "--now", UNIT_NAME]).or_error()?;
    report
        .done
        .push("installed by a package: service enabled and started for this user".to_owned());
    return Ok(report);
}

/// The Drive URL inside a link file, only if it really points to Google.
fn link_url(text: &str) -> Option<String> {
    #[derive(serde::Deserialize)]
    struct Link {
        url: String,
    }
    let link: Link = serde_json::from_str(text).ok().or_none()?;
    return link.url.starts_with("https://drive.google.com/").then_some(link.url);
}

/// Whether this program comes from a package: files are then system-wide and only the
/// per-user step (enabling the service) is left.
fn packaged() -> bool {
    return Path::new(SYSTEM_UNIT).exists() && env::current_exe().is_ok_and(|exe| return exe == Path::new(SYSTEM_BIN));
}

fn path_contains(dir: &Path) -> bool {
    return env::var_os("PATH").is_some_and(|paths| return env::split_paths(&paths).any(|path| return path == dir));
}

/// Whether `path` was there.
fn remove_if_present(path: &Path) -> Result<bool, InstallError> {
    match fs::remove_file(path) {
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
        Err(error) => {
            return Err(InstallError::Remove {
                path: path.to_path_buf(),
                source: error,
            });
        }
        Ok(()) => return Ok(true),
    }
}

/// Runs a desktop integration helper if present; its absence or failure is not fatal.
fn run_optional(
    args: &[&OsStr],
    program: &str,
) {
    match Command::new(program).args(args).status() {
        Err(error) => tracing::debug!("{program} not available: {error}"),
        Ok(status) if status.success() => {}
        Ok(status) => tracing::warn!("{program} failed ({status})"),
    }
}

/// Makes the desktop read the MIME types and the desktop entries again.
fn update_desktop_databases(layout: &Layout) {
    run_optional(
        &[layout.mime.as_os_str()],
        "update-mime-database",
    );
    run_optional(
        &[layout.applications.as_os_str()],
        "update-desktop-database",
    );
}

#[cfg(test)]
mod tests {
    use std::process::Output;
    use std::str;

    use lokaldrive_core::api;
    use lokaldrive_core::testing;

    use super::*;

    #[test]
    fn install_and_uninstall_files_without_systemctl() {
        let dir = tempfile::tempdir().unwrap();
        let layout = layout(dir.path());
        let built = dir.path().join("build").join(GUI_PROGRAM);
        let options = Options {
            copy_binary: true,
            gui_source: built.clone(),
            systemctl: false,
        };
        let missing = install(&layout, &options).unwrap_err().to_string();
        assert!(
            missing.contains("cargo build --release"),
            "{missing}"
        );

        write_atomic(b"window", 0o755, &built).unwrap();
        let old_launcher = layout.applications.join(OLD_LAUNCHER_FILE);
        write_atomic(b"[Desktop Entry]", 0o644, &old_launcher).unwrap();
        let report = install(&layout, &options).unwrap();
        assert!(layout.bin.is_file() && layout.unit.is_file());
        assert_eq!(
            fs::read(&layout.gui).unwrap(),
            b"window"
        );
        assert!(layout.applications.join(DESKTOP_FILE).is_file());
        let launcher = fs::read_to_string(layout.applications.join(LAUNCHER_FILE)).unwrap();
        assert!(launcher.contains(&format!(
            "Exec={}\n",
            layout.gui.display()
        )));
        assert!(
            !old_launcher.exists(),
            "the launcher of older versions is replaced"
        );
        assert!(layout.mime.join("packages/lokaldrive.xml").is_file());
        let kept = layout.emblem("emblem-lokaldrive-kept.svg");
        assert!(kept.ends_with("share/icons/hicolor/scalable/emblems/emblem-lokaldrive-kept.svg"));
        assert!(
            kept.is_file(),
            "emblems are installed with the extension"
        );
        assert_ne!(report.done, Vec::<String>::new());
        let unit = fs::read_to_string(&layout.unit).unwrap();
        assert!(unit.contains(&format!(
            "ExecStart={} mount",
            layout.bin.display()
        )));

        uninstall(&layout, &options).unwrap();
        assert!(!layout.unit.exists());
        assert!(!layout.applications.join(DESKTOP_FILE).exists());
        assert!(!layout.applications.join(LAUNCHER_FILE).exists());
        assert!(!kept.exists());
        assert!(
            layout.bin.exists(),
            "the program is kept"
        );
    }

    fn layout(root: &Path) -> Layout {
        return Layout {
            applications: root.join("share/applications"),
            bin: root.join("bin/lokaldrive"),
            data: root.join("share"),
            gui: root.join("bin").join(GUI_PROGRAM),
            mime: root.join("share/mime"),
            unit: root.join("config/systemd/user").join(UNIT_NAME),
        };
    }

    #[test]
    fn link_files_only_open_google_urls() {
        let content = api::google_doc_content(&testing::file_id("abc"));
        let url = link_url(str::from_utf8(&content).unwrap()).unwrap();
        assert_eq!(
            url,
            "https://drive.google.com/open?id=abc"
        );
        assert_eq!(
            link_url(r#"{"url": "https://evil.example/x"}"#),
            None
        );
        assert_eq!(link_url("not json"), None);
    }

    #[test]
    fn one_extension_file_serves_every_file_manager() {
        assert!(FILE_MANAGER_EXTENSION.contains("/proc/self/comm"));
        let dir = tempfile::tempdir().unwrap();
        let layout = layout(dir.path());
        assert_eq!(
            layout.extension("nemo"),
            dir.path().join("share/nemo-python/extensions/lokaldrive.py")
        );
    }

    /// No file holds the version: `mise run local:package` gives it to the spec's Version and to
    /// the deb integrations' dependency.
    #[test]
    fn package_versions_come_from_the_build() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        assert_eq!(
            env!("CARGO_PKG_VERSION"),
            "0.0.0",
            "a version in Cargo.toml"
        );
        let spec = fs::read_to_string(root.join("packaging/rpm/lokaldrive.spec")).unwrap();
        assert!(
            spec.lines()
                .any(|line| return line.split_whitespace().eq(["Version:", "%{lokaldrive_version}"])),
            "the spec's Version does not come from the build"
        );
        let deb = fs::read_to_string(root.join("crates/lokaldrive/Cargo.toml")).unwrap();
        assert_eq!(
            deb.matches("lokaldrive (= @VERSION@)").count(),
            2,
            "the deb integrations' dependency does not come from the build"
        );
    }

    /// The packages ship the folder doc/ under its name, so the relative links of README.md
    /// and doc/ work. The CLI and the window point to the guide at this place.
    #[test]
    fn packages_ship_the_doc_folder() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let files = [
            "DOC.md",
            "google-cloud-setup.md",
            "manual.md",
        ];
        // Each file of doc/, without git: the CI runs the tests in containers and from tarballs.
        let mut present: Vec<String> = fs::read_dir(root.join("doc"))
            .unwrap()
            .map(|entry| return entry.unwrap().file_name().into_string().unwrap())
            .collect();
        present.sort_unstable();
        assert_eq!(
            present, files,
            "a file of doc/ is not in the packages: add it to the lists, or remove it"
        );
        let deb = fs::read_to_string(root.join("crates/lokaldrive/Cargo.toml")).unwrap();
        let spec = fs::read_to_string(root.join("packaging/rpm/lokaldrive.spec")).unwrap();
        let rpm_files = format!(
            "  {}",
            files.map(|file| return format!("doc/{file}")).join(" ")
        );
        assert!(
            spec.lines().any(|line| return line == rpm_files),
            "the RPM does not ship doc/"
        );
        for file in files {
            assert!(
                deb.contains(&format!(
                    r#"["../../doc/{file}", "usr/share/doc/lokaldrive/doc/", "644"]"#
                )),
                "the deb does not ship doc/{file}"
            );
        }
        let guide = SETUP_GUIDE.strip_prefix("/usr/share/doc/lokaldrive/").unwrap();
        assert!(
            root.join(guide).is_file(),
            "no {guide} in the sources"
        );
        let window = fs::read_to_string(root.join("crates/lokaldrive-gui/src/setup.rs")).unwrap();
        assert!(
            window.contains(&format!(
                "const GUIDE: &str = \"{SETUP_GUIDE}\";"
            )),
            "the window points to another guide"
        );
    }

    /// The system files shipped by the packages are generated by this program: they must not
    /// drift. `UPDATE_PACKAGING=1 cargo test` rewrites them.
    #[test]
    fn packaging_files_are_up_to_date() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../packaging/files");
        let bin = Path::new(SYSTEM_BIN);
        let gui = bin.with_file_name(GUI_PROGRAM);
        let expected = [
            ("lokaldrive.service", unit_file(bin)),
            ("lokaldrive.xml", mime_package()),
            (DESKTOP_FILE, desktop_entry(bin)),
            (LAUNCHER_FILE, launcher_entry(&gui)),
        ];
        for (name, content) in expected {
            let path = dir.join(name);
            if env::var_os("UPDATE_PACKAGING").is_some() {
                fs::create_dir_all(&dir).unwrap();
                fs::write(&path, &content).unwrap();
            }
            let actual = fs::read_to_string(&path).unwrap_or_else(|_| {
                panic!(
                    "missing {}: run UPDATE_PACKAGING=1",
                    path.display()
                )
            });
            assert_eq!(
                actual,
                content,
                "{} is stale: run UPDATE_PACKAGING=1",
                path.display()
            );
        }
    }

    /// Runs `mise-tasks/local/version` of `dir`.
    fn run_version(
        ci: bool,
        dir: &Path,
        release: &str,
    ) -> Output {
        let mut command = Command::new("bash");
        without_git_variables(&mut command);
        command.arg(dir.join("mise-tasks/local/version"));
        command.env_remove("CI").env_remove("RELEASE_VERSION");
        // Git does not look for a repository above the throwaway folder.
        command.env(
            "GIT_CEILING_DIRECTORIES",
            dir.parent().unwrap(),
        );
        if ci {
            command.env("CI", "true");
        }
        if !release.is_empty() {
            command.env("RELEASE_VERSION", release);
        }
        return command.output().unwrap();
    }

    /// A throwaway git repository with these files of the project, in one commit.
    fn task_repo(files: &[&str]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        for file in files {
            let path = dir.path().join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::copy(root.join(file), path).unwrap();
        }
        test_git(dir.path(), &["init", "--quiet"]);
        test_git(dir.path(), &["add", "--all"]);
        test_git(
            dir.path(),
            &[
                "commit",
                "--message",
                "first",
                "--quiet",
            ],
        );
        return dir;
    }

    /// Runs `git args` in `dir`, as a test user that does not sign.
    fn test_git(
        dir: &Path,
        args: &[&str],
    ) {
        let status = without_git_variables(&mut Command::new("git"))
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
            ])
            .args([
                "-c",
                "commit.gpgsign=false",
                "-c",
                "tag.gpgsign=false",
            ])
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap()
            .status;
        assert!(status.success(), "git {args:?}");
    }

    #[test]
    fn the_mime_package_covers_every_link_extension() {
        let xml = mime_package();
        for ext in LINK_EXTENSIONS {
            assert!(xml.contains(&format!("<glob pattern=\"*.{ext}\"/>")));
        }
        assert!(xml.contains(MIME_TYPE));
    }

    /// The website links the docs of its release tag (`@REF@`), and each linked file exists.
    #[test]
    fn the_site_links_the_docs_of_its_release() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let site = fs::read_to_string(root.join("packaging/github-pages/index.html")).unwrap();
        let prefix = "https://github.com/kevin-lot/lokal-drive/blob/";
        let links: Vec<&str> = site
            .split(prefix)
            .skip(1)
            .map(|rest| return rest.split('"').next().unwrap())
            .collect();
        assert!(!links.is_empty(), "no link to the docs");
        for link in links {
            let path = link
                .strip_prefix("@REF@/")
                .unwrap_or_else(|| panic!("{link} does not use the ref of the release (@REF@)"));
            assert!(
                root.join(path).is_file(),
                "the website links a missing {path}"
            );
        }
    }

    /// `local:sign-package-repos` links the docs of `v<RELEASE_VERSION>`, and stops on a bad
    /// version. Without a signing key, it stops before podman.
    #[test]
    fn the_site_links_the_tag_of_a_valid_release_version() {
        let dir = task_repo(&[
            "mise-tasks/local/sign-package-repos",
            "mise-tasks/local/version",
            "packaging/container/build-image.sh",
        ]);
        let stderr = |release: &str| {
            let output = without_git_variables(&mut Command::new("bash"))
                .arg(dir.path().join("mise-tasks/local/sign-package-repos"))
                .env_remove("CI")
                .env_remove("REPO_SIGNING_KEY")
                .env_remove("TEST_KEY")
                .env("RELEASE_VERSION", release)
                .output()
                .unwrap();
            assert!(
                !output.status.success(),
                "no key: RELEASE_VERSION={release}"
            );
            return String::from_utf8(output.stderr).unwrap();
        };
        let valid = stderr("1.3.0");
        assert!(
            valid.contains("links the docs of v1.3.0\n"),
            "{valid}"
        );
        for release in ["v1.3.0", "1.3.08"] {
            let refused = stderr(release);
            assert!(
                refused.contains("is not <major>.<minor>.<patch>"),
                "{refused}"
            );
            assert!(
                !refused.contains("links the docs"),
                "{refused}"
            );
        }
    }

    #[test]
    fn the_unit_notifies_systemd_and_restarts_on_failure() {
        let unit = unit_file(Path::new(
            "/home/u/.local/bin/lokaldrive",
        ));
        assert!(unit.contains("Type=notify\n"));
        assert!(unit.contains("ExecStart=/home/u/.local/bin/lokaldrive mount\n"));
        assert!(unit.contains("Restart=on-failure\n"));
        assert!(unit.contains("RestartPreventExitStatus=78\n"));
        assert!(unit.contains("WatchdogSec=60\n"));
        assert!(unit.contains("WantedBy=default.target\n"));
        assert!(!unit.contains("Documentation"));
    }

    /// `mise-tasks/local/version` in a throwaway repository: `RELEASE_VERSION`, commits, changes.
    /// A tag gives no version: only `generated:hardening:create-tag` chooses it.
    #[test]
    fn the_version_comes_from_release_version() {
        let dir = tempfile::tempdir().unwrap();
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        fs::create_dir_all(dir.path().join("mise-tasks/local")).unwrap();
        fs::copy(
            root.join("mise-tasks/local/version"),
            dir.path().join("mise-tasks/local/version"),
        )
        .unwrap();
        let git = |args: &[&str]| test_git(dir.path(), args);
        let version = |ci: bool, release: &str| {
            let output = run_version(ci, dir.path(), release);
            return output
                .status
                .success()
                .then(|| return String::from_utf8(output.stdout).unwrap().trim().to_owned());
        };
        let commit = |message: &str| {
            git(&["add", "--all"]);
            git(&[
                "commit",
                "--allow-empty",
                "--message",
                message,
                "--quiet",
            ]);
        };
        assert_eq!(version(false, ""), None, "no git");
        assert_eq!(
            version(false, "1.3.0"),
            None,
            "no git, a release"
        );
        git(&["init", "--quiet"]);
        assert_eq!(version(false, ""), None, "no commit");
        commit("first");
        assert!(version(false, "").unwrap().starts_with("0.0.0-1.1.g"));
        commit("second");
        assert!(version(true, "").unwrap().starts_with("0.0.0-1.2.g"));

        git(&[
            "tag",
            "--annotate",
            "--message",
            "1.2.3",
            "v1.2.3",
        ]);
        let untagged = version(true, "").unwrap();
        assert!(
            untagged.starts_with("0.0.0-1.2.g"),
            "a tag: {untagged}"
        );
        assert_eq!(
            version(true, "1.3.0").unwrap(),
            "1.3.0-1"
        );
        assert_eq!(
            version(true, "1.10.0").unwrap(),
            "1.10.0-1"
        );
        assert_eq!(
            version(true, "0.0.0").unwrap(),
            "0.0.0-1"
        );
        for release in [
            "v1.3.0",
            "1.3.0-rc1",
            "1.3",
            "1.3.0.1",
            " 1.3.0",
            "01.3.0",
            "1.03.0",
            "1.3.08",
        ] {
            assert_eq!(
                version(true, release),
                None,
                "RELEASE_VERSION={release}"
            );
        }

        fs::write(dir.path().join("new.txt"), "change").unwrap();
        let dirty = version(false, "").unwrap();
        let (_, time) = dirty.split_once(".dirty.").unwrap();
        assert_eq!(
            time.len(),
            12,
            "{dirty}: one number, YYYYMMDDhhmm"
        );
        assert!(time.starts_with("20") && time.bytes().all(|byte| return byte.is_ascii_digit()));
        assert!(version(false, "1.3.0").unwrap().starts_with("1.3.0-1.dirty."));
        assert_eq!(
            version(true, ""),
            None,
            "the CI refuses uncommitted changes"
        );
        assert_eq!(
            version(true, "1.3.0"),
            None,
            "a release too"
        );
    }

    /// Removes the variables that point git to another repository, as in a git hook: the tests
    /// must not change the repository of the project.
    fn without_git_variables(command: &mut Command) -> &mut Command {
        for name in [
            "GIT_COMMON_DIR",
            "GIT_DIR",
            "GIT_INDEX_FILE",
            "GIT_WORK_TREE",
        ] {
            command.env_remove(name);
        }
        return command;
    }
}
