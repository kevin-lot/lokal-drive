//! `lokaldrive install` and `uninstall`: the systemd user unit, the handler of Google Docs links,
//! and the file manager extensions. All goes under the home of the user: no root access is needed.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context as _, Result, bail};

/// The window, installed next to `lokaldrive`.
pub const GUI_PROGRAM: &str = "lokaldrive-gui";
/// The guide to create a Google OAuth client, in the packages.
pub const SETUP_GUIDE: &str = "/usr/share/doc/lokaldrive/doc/google-cloud-setup.md";
/// Program path in the packages.
pub const SYSTEM_BIN: &str = "/usr/bin/lokaldrive";
pub const UNIT_NAME: &str = "lokaldrive.service";
const DESKTOP_FILE: &str = "lokaldrive-open.desktop";
/// The extension's emblems, installed in the hicolor theme so every icon theme finds them.
const EMBLEMS: [(&str, &str); 4] = [
    (
        "emblem-lokaldrive-cached.svg",
        include_str!("../integrations/emblems/emblem-lokaldrive-cached.svg"),
    ),
    (
        "emblem-lokaldrive-downloading.svg",
        include_str!("../integrations/emblems/emblem-lokaldrive-downloading.svg"),
    ),
    (
        "emblem-lokaldrive-kept.svg",
        include_str!("../integrations/emblems/emblem-lokaldrive-kept.svg"),
    ),
    (
        "emblem-lokaldrive-online.svg",
        include_str!("../integrations/emblems/emblem-lokaldrive-online.svg"),
    ),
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
    "gdoc", "gsheet", "gslides", "gdraw", "gform", "gjam", "gmap", "gsite", "glink",
];

const MIME_TYPE: &str = "application/x-lokaldrive-link";

/// The launcher's name before the window existed, removed on install.
const OLD_LAUNCHER_FILE: &str = "lokaldrive.desktop";
/// Unit installed by the RPM and deb packages.
const SYSTEM_UNIT: &str = "/usr/lib/systemd/user/lokaldrive.service";

/// Where each installed file goes.
#[derive(Debug, Clone)]
pub struct Layout {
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
    fn emblem(&self, file: &str) -> PathBuf {
        self.data.join("icons/hicolor/scalable/emblems").join(file)
    }

    fn extension(&self, host: &str) -> PathBuf {
        self.data
            .join(format!("{host}-python/extensions"))
            .join("lokaldrive.py")
    }
}

impl Layout {
    /// Standard locations, honouring `XDG_CONFIG_HOME` and `XDG_DATA_HOME`.
    pub fn from_env() -> Result<Self> {
        let home = PathBuf::from(std::env::var_os("HOME").context("HOME is not set")?);
        let xdg = |var: &str, fallback: &str| {
            std::env::var_os(var)
                .filter(|v| !v.is_empty())
                .map_or_else(|| home.join(fallback), PathBuf::from)
        };
        let config = xdg("XDG_CONFIG_HOME", ".config");
        let data = xdg("XDG_DATA_HOME", ".local/share");
        let mime = data.join("mime");
        Ok(Self {
            applications: data.join("applications"),
            bin: home.join(".local/bin/lokaldrive"),
            data,
            gui: home.join(".local/bin").join(GUI_PROGRAM),
            mime,
            unit: config.join("systemd/user").join(UNIT_NAME),
        })
    }
}

pub struct Options {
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
    pub fn gui_beside_this_program() -> Result<PathBuf> {
        let exe = std::env::current_exe().context("cannot locate this program")?;
        Ok(exe.with_file_name(GUI_PROGRAM))
    }
}

/// What `install` did, step by step.
#[derive(Debug, Default)]
pub struct Report {
    pub done: Vec<String>,
    pub hints: Vec<String>,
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
#[must_use]
pub fn desktop_entry(bin: &Path) -> String {
    format!(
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
    )
}

pub fn install(layout: &Layout, options: &Options) -> Result<Report> {
    let mut report = Report::default();
    if packaged() {
        return install_packaged(layout, options);
    }

    let current = std::env::current_exe().context("cannot locate this program")?;
    if options.copy_binary {
        if !options.gui_source.is_file() {
            bail!(
                "{} is missing: build everything with `cargo build --release`",
                options.gui_source.display()
            );
        }
        for (source, target) in [
            (current.as_path(), &layout.bin),
            (options.gui_source.as_path(), &layout.gui),
        ] {
            if source != target {
                write_atomic(&std::fs::read(source)?, 0o755, target)?;
                report
                    .done
                    .push(format!("program copied to {}", target.display()));
            }
        }
    }
    if !path_contains(layout.bin.parent().unwrap_or(Path::new("/"))) {
        report.hints.push(format!(
            "{} is not in your PATH: add it to use the `lokaldrive` command",
            layout.bin.parent().unwrap_or(Path::new("/")).display()
        ));
    }

    write_atomic(unit_file(&layout.bin).as_bytes(), 0o644, &layout.unit)?;
    report
        .done
        .push(format!("systemd unit {}", layout.unit.display()));

    write_atomic(
        mime_package().as_bytes(),
        0o644,
        &layout.mime.join("packages/lokaldrive.xml"),
    )?;
    write_atomic(
        desktop_entry(&layout.bin).as_bytes(),
        0o644,
        &layout.applications.join(DESKTOP_FILE),
    )?;
    write_atomic(
        launcher_entry(&layout.gui).as_bytes(),
        0o644,
        &layout.applications.join(LAUNCHER_FILE),
    )?;
    remove_if_present(&layout.applications.join(OLD_LAUNCHER_FILE))?;
    report
        .done
        .push("\"Lokal Drive\" in the applications menu (opens the window)".to_owned());
    run_optional(&[layout.mime.as_os_str()], "update-mime-database");
    run_optional(
        &[layout.applications.as_os_str()],
        "update-desktop-database",
    );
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

    for (file, svg) in EMBLEMS {
        write_atomic(svg.as_bytes(), 0o644, &layout.emblem(file))?;
    }
    for manager in FILE_MANAGERS {
        if !command_exists(manager.program) {
            continue;
        }
        write_atomic(
            FILE_MANAGER_EXTENSION.as_bytes(),
            0o644,
            &layout.extension(manager.host),
        )?;
        report.done.push(format!(
            "{} extension (emblems, menu and Availability column)",
            manager.label
        ));
        if !manager.bindings.iter().any(|p| Path::new(p).exists()) {
            report.hints.push(format!(
                "the {} extension needs its Python bindings: {}",
                manager.label, manager.install_hint
            ));
        }
    }

    if options.systemctl {
        systemctl(&["daemon-reload"])?;
        systemctl(&["enable", "--now", UNIT_NAME])?;
        report
            .done
            .push("service enabled and started (`systemctl --user status lokaldrive`)".to_owned());
    }
    Ok(report)
}

/// Applications menu entry: opens the window, which starts the service if it is stopped
/// (e.g. after an eject).
#[must_use]
pub fn launcher_entry(gui: &Path) -> String {
    format!(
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
    )
}

/// MIME type for Google Docs link files (`*.gdoc`…).
#[must_use]
pub fn mime_package() -> String {
    let mut globs = String::new();
    for ext in LINK_EXTENSIONS {
        let _ = writeln!(globs, "    <glob pattern=\"*.{ext}\"/>");
    }
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <mime-info xmlns=\"http://www.freedesktop.org/standards/shared-mime-info\">\n\
         \x20 <mime-type type=\"{MIME_TYPE}\">\n\
         \x20   <comment>Google Docs link</comment>\n\
         \x20   <comment xml:lang=\"fr\">Lien vers un document Google</comment>\n\
         \x20   <generic-icon name=\"text-html\"/>\n\
         {globs}\
         \x20 </mime-type>\n\
         </mime-info>\n"
    )
}

/// `lokaldrive open FILE`: opens a Google Docs link file in the browser.
pub fn open_link(path: &Path) -> Result<()> {
    let text =
        std::fs::read_to_string(path).with_context(|| format!("cannot read {}", path.display()))?;
    let url =
        link_url(&text).with_context(|| format!("{} is not a Lokal Drive link", path.display()))?;
    Command::new("xdg-open")
        .arg(&url)
        .spawn()
        .context("cannot run xdg-open")?;
    Ok(())
}

pub fn systemctl(args: &[&str]) -> Result<()> {
    let status = Command::new("systemctl")
        .arg("--user")
        .args(args)
        .status()
        .context("cannot run systemctl")?;
    if !status.success() {
        bail!("`systemctl --user {}` failed", args.join(" "));
    }
    Ok(())
}

/// Removes what `install` added. The configuration, local state and cache are kept.
pub fn uninstall(layout: &Layout, options: &Options) -> Result<Report> {
    let mut report = Report::default();
    if packaged() {
        if options.systemctl {
            systemctl(&["disable", "--now", UNIT_NAME])?;
        }
        report.done.push(
            "service stopped and disabled for this user; remove the package to uninstall"
                .to_owned(),
        );
        return Ok(report);
    }
    if options.systemctl && layout.unit.exists() {
        // Stopping unmounts; pending local changes stay in the local state.
        systemctl(&["disable", "--now", UNIT_NAME])?;
        report.done.push("service stopped and disabled".to_owned());
    }
    let emblems = EMBLEMS.iter().map(|(file, _)| layout.emblem(file));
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
        if remove_if_present(&path)? {
            report.done.push(format!("removed {}", path.display()));
        }
    }
    if options.systemctl {
        systemctl(&["daemon-reload"])?;
    }
    run_optional(&[layout.mime.as_os_str()], "update-mime-database");
    run_optional(
        &[layout.applications.as_os_str()],
        "update-desktop-database",
    );
    report.hints.push(
        "kept: ~/.config/lokaldrive (settings), ~/.local/share/lokaldrive (state), \
         ~/.cache/lokaldrive (contents), and the programs themselves"
            .to_owned(),
    );
    Ok(report)
}

/// The systemd user unit: one service replaces the mount, bisync and timer units of rclone.
#[must_use]
pub fn unit_file(bin: &Path) -> String {
    format!(
        "[Unit]\n\
         Description=Lokal Drive: Google Drive on demand\n\
         # Restarts after network or keyring hiccups, but not in a tight loop.\n\
         StartLimitIntervalSec=300\n\
         StartLimitBurst=10\n\
         \n\
         [Service]\n\
         Type=notify\n\
         NotifyAccess=main\n\
         ExecStart={bin} mount\n\
         Restart=on-failure\n\
         RestartSec=15\n\
         TimeoutStopSec=30\n\
         WatchdogSec=60\n\
         Environment=RUST_LOG=lokaldrive=info,lokaldrive_core=info,fuser=error,warn\n\
         \n\
         [Install]\n\
         WantedBy=default.target\n",
        bin = bin.display()
    )
}

/// Writes through a temporary file so a crash never leaves a half-written file.
pub(crate) fn write_atomic(data: &[u8], mode: u32, path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = path.parent().context("no parent directory")?;
    std::fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
    let tmp = path.with_extension("lokaldrive-tmp");
    std::fs::write(&tmp, data).with_context(|| format!("cannot write {}", tmp.display()))?;
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(mode))?;
    std::fs::rename(&tmp, path).with_context(|| format!("cannot write {}", path.display()))?;
    Ok(())
}

fn command_exists(name: &str) -> bool {
    std::env::var_os("PATH")
        .is_some_and(|paths| std::env::split_paths(&paths).any(|dir| dir.join(name).is_file()))
}

/// Package installation: the files are system-wide, only the per-user service is left.
fn install_packaged(layout: &Layout, options: &Options) -> Result<Report> {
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
        report.done.push(
            "installed by a package: files are in place, `lokaldrive install` starts it".to_owned(),
        );
        return Ok(report);
    }
    systemctl(&["enable", "--now", UNIT_NAME])?;
    report
        .done
        .push("installed by a package: service enabled and started for this user".to_owned());
    Ok(report)
}

/// The Drive URL inside a link file, only if it really points to Google.
fn link_url(text: &str) -> Option<String> {
    #[derive(serde::Deserialize)]
    struct Link {
        url: String,
    }
    let link: Link = serde_json::from_str(text).ok()?;
    link.url
        .starts_with("https://drive.google.com/")
        .then_some(link.url)
}

/// Whether this program comes from a package: files are then system-wide and only the
/// per-user step (enabling the service) is left.
fn packaged() -> bool {
    Path::new(SYSTEM_UNIT).exists()
        && std::env::current_exe().is_ok_and(|exe| exe == Path::new(SYSTEM_BIN))
}

fn path_contains(dir: &Path) -> bool {
    std::env::var_os("PATH").is_some_and(|paths| std::env::split_paths(&paths).any(|p| p == dir))
}

/// Whether `path` was there.
fn remove_if_present(path: &Path) -> Result<bool> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e).with_context(|| format!("cannot remove {}", path.display())),
    }
}

/// Runs a desktop integration helper if present; its absence or failure is not fatal.
fn run_optional(args: &[&std::ffi::OsStr], program: &str) {
    match Command::new(program).args(args).status() {
        Ok(status) if status.success() => {}
        Ok(status) => tracing::warn!("{program} failed ({status})"),
        Err(e) => tracing::debug!("{program} not available: {e}"),
    }
}

#[cfg(test)]
mod tests {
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
        assert!(missing.contains("cargo build --release"), "{missing}");

        write_atomic(b"window", 0o755, &built).unwrap();
        let old_launcher = layout.applications.join(OLD_LAUNCHER_FILE);
        write_atomic(b"[Desktop Entry]", 0o644, &old_launcher).unwrap();
        let report = install(&layout, &options).unwrap();
        assert!(layout.bin.is_file() && layout.unit.is_file());
        assert_eq!(std::fs::read(&layout.gui).unwrap(), b"window");
        assert!(layout.applications.join(DESKTOP_FILE).is_file());
        let launcher = std::fs::read_to_string(layout.applications.join(LAUNCHER_FILE)).unwrap();
        assert!(launcher.contains(&format!("Exec={}\n", layout.gui.display())));
        assert!(
            !old_launcher.exists(),
            "the launcher of older versions is replaced"
        );
        assert!(layout.mime.join("packages/lokaldrive.xml").is_file());
        let kept = layout.emblem("emblem-lokaldrive-kept.svg");
        assert!(kept.ends_with("share/icons/hicolor/scalable/emblems/emblem-lokaldrive-kept.svg"));
        assert!(kept.is_file(), "emblems are installed with the extension");
        assert_ne!(report.done, Vec::<String>::new());
        let unit = std::fs::read_to_string(&layout.unit).unwrap();
        assert!(unit.contains(&format!("ExecStart={} mount", layout.bin.display())));

        uninstall(&layout, &options).unwrap();
        assert!(!layout.unit.exists());
        assert!(!layout.applications.join(DESKTOP_FILE).exists());
        assert!(!layout.applications.join(LAUNCHER_FILE).exists());
        assert!(!kept.exists());
        assert!(layout.bin.exists(), "the program is kept");
    }

    fn layout(root: &Path) -> Layout {
        Layout {
            applications: root.join("share/applications"),
            bin: root.join("bin/lokaldrive"),
            data: root.join("share"),
            gui: root.join("bin").join(GUI_PROGRAM),
            mime: root.join("share/mime"),
            unit: root.join("config/systemd/user").join(UNIT_NAME),
        }
    }

    #[test]
    fn link_files_only_open_google_urls() {
        let content = lokaldrive_core::remote::google_doc_content("abc");
        let url = link_url(std::str::from_utf8(&content).unwrap()).unwrap();
        assert_eq!(url, "https://drive.google.com/open?id=abc");
        assert_eq!(link_url(r#"{"url": "https://evil.example/x"}"#), None);
        assert_eq!(link_url("not json"), None);
    }

    #[test]
    fn one_extension_file_serves_every_file_manager() {
        assert!(FILE_MANAGER_EXTENSION.contains("/proc/self/comm"));
        let dir = tempfile::tempdir().unwrap();
        let layout = layout(dir.path());
        assert_eq!(
            layout.extension("nemo"),
            dir.path()
                .join("share/nemo-python/extensions/lokaldrive.py")
        );
    }

    /// No file holds the version: it is the last git tag, which `mise run package` gives to
    /// the spec's Version and to the deb integrations' dependency.
    #[test]
    fn package_versions_come_from_the_git_tag() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        assert_eq!(
            env!("CARGO_PKG_VERSION"),
            "0.0.0",
            "a version in Cargo.toml"
        );
        let spec = std::fs::read_to_string(root.join("packaging/rpm/lokaldrive.spec")).unwrap();
        assert!(
            spec.lines().any(|l| l
                .split_whitespace()
                .eq(["Version:", "%{lokaldrive_version}"])),
            "the spec's Version does not come from the build"
        );
        let deb = std::fs::read_to_string(root.join("crates/lokaldrive/Cargo.toml")).unwrap();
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
            "development.md",
            "google-cloud-setup.md",
            "manual.md",
            "security-audit.md",
        ];
        // Outside a git checkout (a source tarball), git cannot list the tracked files.
        if root.join(".git").exists() {
            let output = std::process::Command::new("git")
                .args(["ls-files", "doc"])
                .current_dir(&root)
                .output()
                .unwrap();
            assert!(output.status.success(), "git ls-files doc failed");
            let tracked: Vec<String> = String::from_utf8(output.stdout)
                .unwrap()
                .lines()
                .map(|l| l.trim_start_matches("doc/").to_owned())
                .collect();
            assert_eq!(tracked, files, "a file of doc/ is not in the packages");
        }
        let deb = std::fs::read_to_string(root.join("crates/lokaldrive/Cargo.toml")).unwrap();
        let spec = std::fs::read_to_string(root.join("packaging/rpm/lokaldrive.spec")).unwrap();
        let rpm_files = format!("  {}", files.map(|f| format!("doc/{f}")).join(" "));
        assert!(
            spec.lines().any(|l| l == rpm_files),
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
        let guide = SETUP_GUIDE
            .strip_prefix("/usr/share/doc/lokaldrive/")
            .unwrap();
        assert!(root.join(guide).is_file(), "no {guide} in the sources");
        let window =
            std::fs::read_to_string(root.join("crates/lokaldrive-gui/src/setup.rs")).unwrap();
        assert!(
            window.contains(&format!("const GUIDE: &str = \"{SETUP_GUIDE}\";")),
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
            if std::env::var_os("UPDATE_PACKAGING").is_some() {
                std::fs::create_dir_all(&dir).unwrap();
                std::fs::write(&path, &content).unwrap();
            }
            let actual = std::fs::read_to_string(&path)
                .unwrap_or_else(|_| panic!("missing {}: run UPDATE_PACKAGING=1", path.display()));
            assert_eq!(
                actual,
                content,
                "{} is stale: run UPDATE_PACKAGING=1",
                path.display()
            );
        }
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
        let site = std::fs::read_to_string(root.join("packaging/github-pages/index.html")).unwrap();
        let prefix = "https://github.com/kevin-lot/lokal-drive/blob/";
        let links: Vec<&str> = site
            .split(prefix)
            .skip(1)
            .map(|rest| rest.split('"').next().unwrap())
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

    #[test]
    fn the_unit_notifies_systemd_and_restarts_on_failure() {
        let unit = unit_file(Path::new("/home/u/.local/bin/lokaldrive"));
        assert!(unit.contains("Type=notify\n"));
        assert!(unit.contains("ExecStart=/home/u/.local/bin/lokaldrive mount\n"));
        assert!(unit.contains("Restart=on-failure\n"));
        assert!(unit.contains("WatchdogSec=60\n"));
        assert!(unit.contains("WantedBy=default.target\n"));
        assert!(!unit.contains("Documentation"));
    }

    /// `mise-tasks/version` in a throwaway repository: tag, commits after it, changes.
    #[test]
    fn the_version_follows_tags_commits_and_changes() {
        let dir = tempfile::tempdir().unwrap();
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        std::fs::create_dir(dir.path().join("mise-tasks")).unwrap();
        std::fs::copy(
            root.join("mise-tasks/version"),
            dir.path().join("mise-tasks/version"),
        )
        .unwrap();
        let git = |args: &[&str]| {
            let status = std::process::Command::new("git")
                .args(["-c", "user.name=Test", "-c", "user.email=test@example.com"])
                .args(["-c", "commit.gpgsign=false", "-c", "tag.gpgsign=false"])
                .args(args)
                .current_dir(dir.path())
                .output()
                .unwrap()
                .status;
            assert!(status.success(), "git {args:?}");
        };
        let version = |ci: bool| {
            let mut command = std::process::Command::new("bash");
            command.arg(dir.path().join("mise-tasks/version"));
            command.env_remove("CI");
            if ci {
                command.env("CI", "true");
            }
            let output = command.output().unwrap();
            output
                .status
                .success()
                .then(|| String::from_utf8(output.stdout).unwrap().trim().to_owned())
        };
        let commit = |message: &str| {
            git(&["add", "--all"]);
            git(&["commit", "--allow-empty", "--message", message, "--quiet"]);
        };
        git(&["init", "--quiet"]);
        commit("first");
        assert!(version(false).unwrap().starts_with("0.0.0-1.1.g"));

        git(&["tag", "--annotate", "--message", "1.2.3", "v1.2.3"]);
        assert_eq!(version(true).unwrap(), "1.2.3-1");
        commit("second");
        assert!(version(true).unwrap().starts_with("1.2.3-1.1.g"));

        // Only the release form of check-tag gives a version.
        for tag in [
            "vtest",
            "v1.3.0-rc1",
            "v1.3.08",
            "v01.3.0",
            "v1.3",
            "v1.3.0.1",
        ] {
            git(&["tag", tag]);
            let version = version(true).unwrap();
            assert!(version.starts_with("1.2.3-1.1.g"), "{tag}: {version}");
        }
        // A zero that is not a leading zero.
        git(&["tag", "v1.10.0"]);
        assert_eq!(version(true).unwrap(), "1.10.0-1");

        std::fs::write(dir.path().join("new.txt"), "change").unwrap();
        let dirty = version(false).unwrap();
        let (_, time) = dirty.split_once(".dirty.").unwrap();
        assert_eq!(time.len(), 12, "{dirty}: one number, YYYYMMDDhhmm");
        assert!(time.starts_with("20") && time.bytes().all(|b| b.is_ascii_digit()));
        assert_eq!(version(true), None, "the CI refuses uncommitted changes");
    }
}
