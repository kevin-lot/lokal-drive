//! `lokaldrive install` / `uninstall`: one systemd user unit, the handler that opens Google Docs
//! link files, and the file manager integrations (`PLAN.md` §7, §9).
//!
//! Everything goes under the user's home (XDG directories): no root access is needed.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context as _, Result, bail};

pub const UNIT_NAME: &str = "lokaldrive.service";
const DESKTOP_FILE: &str = "lokaldrive-open.desktop";
const MIME_TYPE: &str = "application/x-lokaldrive-link";
const LINK_EXTENSIONS: &[&str] = &[
    "gdoc", "gsheet", "gslides", "gdraw", "gform", "gjam", "gmap", "gsite", "glink",
];
const NAUTILUS_EXTENSION: &str = include_str!("../integrations/nautilus/lokaldrive.py");
const DOLPHIN_MENU: &str = include_str!("../integrations/dolphin/lokaldrive.desktop");

/// Where each installed file goes.
#[derive(Debug, Clone)]
pub struct Layout {
    pub bin: PathBuf,
    pub unit: PathBuf,
    pub applications: PathBuf,
    pub mime: PathBuf,
    pub nautilus_extensions: PathBuf,
    pub dolphin_menus: PathBuf,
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
        Ok(Self {
            bin: home.join(".local/bin/lokaldrive"),
            unit: config.join("systemd/user").join(UNIT_NAME),
            applications: data.join("applications"),
            mime: data.join("mime"),
            nautilus_extensions: data.join("nautilus-python/extensions"),
            dolphin_menus: data.join("kio/servicemenus"),
        })
    }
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

/// What `install` did, step by step.
#[derive(Debug, Default)]
pub struct Report {
    pub done: Vec<String>,
    pub hints: Vec<String>,
}

pub struct Options {
    /// Run `systemctl --user` (enable and start the service).
    pub systemctl: bool,
    /// Copy this binary to `layout.bin` (when it runs from elsewhere).
    pub copy_binary: bool,
}

pub fn install(layout: &Layout, options: &Options) -> Result<Report> {
    let mut report = Report::default();

    let current = std::env::current_exe().context("cannot locate this program")?;
    if options.copy_binary && current != layout.bin {
        write_atomic(&layout.bin, &std::fs::read(&current)?, 0o755)?;
        report
            .done
            .push(format!("program copied to {}", layout.bin.display()));
    }
    if !path_contains(layout.bin.parent().unwrap_or(Path::new("/"))) {
        report.hints.push(format!(
            "{} is not in your PATH: add it to use the `lokaldrive` command",
            layout.bin.parent().unwrap_or(Path::new("/")).display()
        ));
    }

    write_atomic(&layout.unit, unit_file(&layout.bin).as_bytes(), 0o644)?;
    report
        .done
        .push(format!("systemd unit {}", layout.unit.display()));

    write_atomic(
        &layout.mime.join("packages/lokaldrive.xml"),
        mime_package().as_bytes(),
        0o644,
    )?;
    write_atomic(
        &layout.applications.join(DESKTOP_FILE),
        desktop_entry(&layout.bin).as_bytes(),
        0o644,
    )?;
    run_optional("update-mime-database", &[layout.mime.as_os_str()]);
    run_optional(
        "update-desktop-database",
        &[layout.applications.as_os_str()],
    );
    run_optional(
        "xdg-mime",
        &[
            "default".as_ref(),
            DESKTOP_FILE.as_ref(),
            MIME_TYPE.as_ref(),
        ],
    );
    report
        .done
        .push("Google Docs links (.gdoc…) open in the browser".to_owned());

    if command_exists("nautilus") {
        write_atomic(
            &layout.nautilus_extensions.join("lokaldrive.py"),
            NAUTILUS_EXTENSION.as_bytes(),
            0o644,
        )?;
        report
            .done
            .push("Nautilus extension (menu and status column)".to_owned());
        if !nautilus_python_installed() {
            report.hints.push(
                "the Nautilus extension needs nautilus-python: `sudo dnf install nautilus-python` \
                 (Fedora) or `sudo apt install python3-nautilus` (Debian, Ubuntu), then \
                 `nautilus -q`"
                    .to_owned(),
            );
        }
    }
    if command_exists("dolphin") {
        write_atomic(
            &layout.dolphin_menus.join("lokaldrive.desktop"),
            DOLPHIN_MENU.as_bytes(),
            0o755,
        )?;
        report.done.push("Dolphin service menu".to_owned());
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

/// Removes what `install` added. The configuration, local state and cache are kept.
pub fn uninstall(layout: &Layout, options: &Options) -> Result<Report> {
    let mut report = Report::default();
    if options.systemctl && layout.unit.exists() {
        // Stopping unmounts; pending local changes stay in the local state.
        systemctl(&["disable", "--now", UNIT_NAME])?;
        report.done.push("service stopped and disabled".to_owned());
    }
    for path in [
        layout.unit.clone(),
        layout.applications.join(DESKTOP_FILE),
        layout.mime.join("packages/lokaldrive.xml"),
        layout.nautilus_extensions.join("lokaldrive.py"),
        layout.dolphin_menus.join("lokaldrive.desktop"),
    ] {
        match std::fs::remove_file(&path) {
            Ok(()) => report.done.push(format!("removed {}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| format!("cannot remove {}", path.display())),
        }
    }
    if options.systemctl {
        systemctl(&["daemon-reload"])?;
    }
    run_optional("update-mime-database", &[layout.mime.as_os_str()]);
    run_optional(
        "update-desktop-database",
        &[layout.applications.as_os_str()],
    );
    report.hints.push(
        "kept: ~/.config/lokaldrive (settings), ~/.local/share/lokaldrive (state), \
         ~/.cache/lokaldrive (contents), and the program itself"
            .to_owned(),
    );
    Ok(report)
}

/// Writes through a temporary file so a crash never leaves a half-written file.
fn write_atomic(path: &Path, data: &[u8], mode: u32) -> Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = path.parent().context("no parent directory")?;
    std::fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
    let tmp = path.with_extension("lokaldrive-tmp");
    std::fs::write(&tmp, data).with_context(|| format!("cannot write {}", tmp.display()))?;
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(mode))?;
    std::fs::rename(&tmp, path).with_context(|| format!("cannot write {}", path.display()))?;
    Ok(())
}

fn systemctl(args: &[&str]) -> Result<()> {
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

/// Runs a desktop integration helper if present; its absence or failure is not fatal.
fn run_optional(program: &str, args: &[&std::ffi::OsStr]) {
    match Command::new(program).args(args).status() {
        Ok(status) if status.success() => {}
        Ok(status) => tracing::warn!("{program} failed ({status})"),
        Err(e) => tracing::debug!("{program} not available: {e}"),
    }
}

fn command_exists(name: &str) -> bool {
    std::env::var_os("PATH")
        .is_some_and(|paths| std::env::split_paths(&paths).any(|dir| dir.join(name).is_file()))
}

fn path_contains(dir: &Path) -> bool {
    std::env::var_os("PATH").is_some_and(|paths| std::env::split_paths(&paths).any(|p| p == dir))
}

fn nautilus_python_installed() -> bool {
    [
        "/usr/lib64/nautilus/extensions-4/libnautilus-python.so",
        "/usr/lib/nautilus/extensions-4/libnautilus-python.so",
        "/usr/lib/x86_64-linux-gnu/nautilus/extensions-4/libnautilus-python.so",
        "/usr/lib/aarch64-linux-gnu/nautilus/extensions-4/libnautilus-python.so",
    ]
    .iter()
    .any(|p| Path::new(p).exists())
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

#[cfg(test)]
mod tests {
    use super::*;

    fn layout(root: &Path) -> Layout {
        Layout {
            bin: root.join("bin/lokaldrive"),
            unit: root.join("config/systemd/user").join(UNIT_NAME),
            applications: root.join("share/applications"),
            mime: root.join("share/mime"),
            nautilus_extensions: root.join("share/nautilus-python/extensions"),
            dolphin_menus: root.join("share/kio/servicemenus"),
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

    #[test]
    fn the_mime_package_covers_every_link_extension() {
        let xml = mime_package();
        for ext in LINK_EXTENSIONS {
            assert!(xml.contains(&format!("<glob pattern=\"*.{ext}\"/>")));
        }
        assert!(xml.contains(MIME_TYPE));
    }

    #[test]
    fn install_and_uninstall_files_without_systemctl() {
        let dir = tempfile::tempdir().unwrap();
        let layout = layout(dir.path());
        let options = Options {
            systemctl: false,
            copy_binary: true,
        };
        let report = install(&layout, &options).unwrap();
        assert!(layout.bin.is_file() && layout.unit.is_file());
        assert!(layout.applications.join(DESKTOP_FILE).is_file());
        assert!(layout.mime.join("packages/lokaldrive.xml").is_file());
        assert_ne!(report.done, Vec::<String>::new());
        let unit = std::fs::read_to_string(&layout.unit).unwrap();
        assert!(unit.contains(&format!("ExecStart={} mount", layout.bin.display())));

        uninstall(&layout, &options).unwrap();
        assert!(!layout.unit.exists());
        assert!(!layout.applications.join(DESKTOP_FILE).exists());
        assert!(layout.bin.exists(), "the program is kept");
    }

    #[test]
    fn link_files_only_open_google_urls() {
        let content = lokaldrive_core::remote::google_doc_content("abc");
        let url = link_url(std::str::from_utf8(&content).unwrap()).unwrap();
        assert_eq!(url, "https://drive.google.com/open?id=abc");
        assert_eq!(link_url(r#"{"url": "https://evil.example/x"}"#), None);
        assert_eq!(link_url("not json"), None);
    }
}
