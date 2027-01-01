//! Finds an upgrade of the program, and restarts the service. `folder.rs` waits for the good time.
//! The reasons are in `design/decision/0008-restart-after-an-upgrade.md`.

use std::env;
use std::ffi::OsString;
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::ffi::OsStringExt as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;

use lokaldrive_exit::OrError as _;
use tokio::time;

use crate::install::InstallError;
use crate::install::UNIT_NAME;
use crate::install::systemctl;
use crate::tasks::Restart;
use crate::tasks::Stop;
use crate::tasks::Task;

/// The program that runs, also when its file is replaced.
const RUNNING: &str = "/proc/self/exe";

/// The installed program, where the next start finds it.
#[derive(Clone)]
pub(crate) struct Program {
    path: PathBuf,
}

impl Program {
    /// The program of this process.
    pub(crate) fn of_this_process() -> Result<Self, InstallError> {
        let running = env::current_exe().map_err(InstallError::Program).or_error()?;
        return Ok(Self {
            path: installed_path(running),
        });
    }

    /// The version that the next start runs. A removed program has none.
    pub(crate) fn version(&self) -> Option<Version> {
        return version(&self.path).ok();
    }
}

/// The waits of a restart.
#[derive(Clone, Copy)]
pub(crate) struct Timing {
    /// Time between two checks.
    pub check: Duration,
    /// After this wait, a notification tells the user.
    pub notice: Duration,
    /// The folder is not used, and the program does not change, for this long before the restart.
    pub quiet: Duration,
}

impl Timing {
    const RELEASE: Self = Self {
        check: Duration::from_mins(1),
        notice: Duration::from_hours(1),
        quiet: Duration::from_mins(5),
    };

    #[cfg(debug_assertions)]
    pub(crate) fn new() -> Self {
        return test_wait().map_or(Self::RELEASE, |wait| {
            return Self {
                check: wait,
                notice: wait,
                quiet: wait,
            };
        });
    }

    #[cfg(not(debug_assertions))]
    pub(crate) const fn new() -> Self {
        return Self::RELEASE;
    }
}

/// Waits for an upgrade of the program.
pub(crate) struct Upgrade {
    pub program: Program,
    pub timing: Timing,
}

impl Task for Upgrade {
    fn name(&self) -> &'static str {
        return "upgrade";
    }

    async fn run(self) -> Option<Stop> {
        while new_version(&self.program.path, Path::new(RUNNING)).is_none() {
            time::sleep(self.timing.check).await;
        }
        if !is_service() {
            tracing::warn!("a new version is installed: start Lokal Drive again to use it");
            return None;
        }
        tracing::info!("a new version is installed: restarting when nothing uses the folder");
        return Some(Stop::Restart(Restart::Upgraded));
    }
}

/// The file of a program: another file is another version.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Version {
    device: u64,
    inode: u64,
}

impl Version {
    #[cfg(test)]
    pub(crate) const fn of(
        device: u64,
        inode: u64,
    ) -> Self {
        return Self { device, inode };
    }
}

/// Asks systemd for a restart of the service, with the new unit file. It does not wait: systemd
/// stops this process for it.
pub(crate) fn restart() -> Result<(), InstallError> {
    systemctl(&["daemon-reload"]).or_error()?;
    return systemctl(&["--no-block", "restart", UNIT_NAME]);
}

/// Whether `cgroup` (`/proc/self/cgroup`) is the one of the service.
fn in_service(cgroup: &str) -> bool {
    return cgroup
        .lines()
        .any(|line| return line.rsplit('/').next() == Some(UNIT_NAME));
}

/// The path of the program. The kernel adds ` (deleted)` when its file is already replaced.
fn installed_path(running: PathBuf) -> PathBuf {
    match running.as_os_str().as_bytes().strip_suffix(b" (deleted)") {
        None => return running,
        Some(path) => return OsString::from_vec(path.to_vec()).into(),
    }
}

/// Whether systemd runs this daemon as the service: only then a restart is possible.
#[cfg(not(debug_assertions))]
fn is_service() -> bool {
    return runs_in_service();
}

/// The tests of the daemon have no systemd: the hook of `timing` is sufficient.
#[cfg(debug_assertions)]
fn is_service() -> bool {
    return test_wait().is_some() || runs_in_service();
}

/// The version of `program`, if it is not the one of `running`. A removed program has none.
fn new_version(
    program: &Path,
    running: &Path,
) -> Option<Version> {
    match (version(program), version(running)) {
        (Ok(installed), Ok(current)) if installed == current => return None,
        (Ok(installed), Ok(_)) => return Some(installed),
        (Err(_), _) | (_, Err(_)) => return None,
    }
}

fn runs_in_service() -> bool {
    return fs::read_to_string("/proc/self/cgroup").is_ok_and(|cgroup| return in_service(&cgroup));
}

/// All the waits of the restart, in debug builds only (`tests/daemon.rs`).
#[cfg(debug_assertions)]
fn test_wait() -> Option<Duration> {
    return env::var("LOKALDRIVE_TEST_UPGRADE_MS")
        .ok()
        .and_then(|text| return text.parse().ok())
        .map(Duration::from_millis);
}

fn version(program: &Path) -> io::Result<Version> {
    return fs::metadata(program).map(|file| {
        return Version {
            device: file.dev(),
            inode: file.ino(),
        };
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_replaced_program_is_found_and_a_removed_one_is_not() {
        let dir = tempfile::tempdir().unwrap();
        let program = dir.path().join("lokaldrive");
        let running = dir.path().join("running");
        fs::write(&program, "old").unwrap();
        // A second name of the file, as `/proc/self/exe` is.
        fs::hard_link(&program, &running).unwrap();
        assert_eq!(new_version(&program, &running), None);

        // A package manager writes a new file, then renames it.
        let new = dir.path().join("lokaldrive;new");
        fs::write(&new, "new").unwrap();
        fs::rename(&new, &program).unwrap();
        let installed = new_version(&program, &running);
        assert_eq!(installed, version(&program).ok());
        assert!(installed.is_some());

        fs::remove_file(&program).unwrap();
        assert_eq!(
            new_version(&program, &running),
            None,
            "removed"
        );
    }

    #[test]
    fn only_the_service_restarts() {
        let user = "0::/user.slice/user-1000.slice/user@1000.service/app.slice";
        assert!(in_service(&format!(
            "{user}/lokaldrive.service\n"
        )));
        assert!(!in_service(&format!(
            "{user}/vte-spawn-1.scope\n"
        )));
        assert!(!in_service(&format!(
            "{user}/app-lokaldrive@autostart.service\n"
        )));
        assert!(!in_service(""));
    }

    #[test]
    fn the_path_of_a_program_already_replaced_is_the_one_of_the_new_file() {
        let program = PathBuf::from("/usr/bin/lokaldrive");
        assert_eq!(
            installed_path("/usr/bin/lokaldrive (deleted)".into()),
            program
        );
        assert_eq!(installed_path(program.clone()), program);
    }
}
