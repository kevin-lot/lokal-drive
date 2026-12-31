//! Restarts the daemon after an upgrade of its program, when nothing uses the folder.
//! The reasons are in `design/decision/0008-restart-after-an-upgrade.md`.

use std::env;
use std::ffi::OsString;
use std::fs;
use std::future;
use std::io;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::ffi::OsStringExt as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use lokaldrive_core::upload::Uploader;
use lokaldrive_exit::OrError as _;
use lokaldrive_fs::filesystem::Invalidator;
use lokaldrive_fs::unmount;
use lokaldrive_fs::unmount::InUseError;
use lokaldrive_gdrive::files::DriveClient;
use lokaldrive_paths::MountPoint;
use tokio::sync::Notify;
use tokio::task;
use tokio::time;

use crate::install::InstallError;
use crate::install::UNIT_NAME;
use crate::install::systemctl;

/// Time between two checks.
const CHECK: Duration = Duration::from_mins(1);
/// After this wait, a notification tells the user that the old version still runs.
const NOTICE: Duration = Duration::from_hours(1);
/// The folder is not used, and the new version is there, for this long before the restart.
const QUIET: Duration = Duration::from_mins(5);
/// The program that runs, also when its file is replaced.
const RUNNING: &str = "/proc/self/exe";

/// Waits for an upgrade, then for a folder that nothing uses.
pub(crate) struct Upgrade {
    /// Wakes the notifications.
    changed: Arc<Notify>,
    invalidator: Invalidator<DriveClient>,
    mount_point: MountPoint,
    /// Where the next start finds the program.
    program: PathBuf,
    timing: Timing,
    uploader: Option<Arc<Uploader<DriveClient>>>,
    /// The restart waits for too long: the user must know.
    waits: Arc<AtomicBool>,
}

impl Upgrade {
    pub(crate) fn new(
        changed: Arc<Notify>,
        invalidator: Invalidator<DriveClient>,
        mount_point: MountPoint,
        uploader: Option<Arc<Uploader<DriveClient>>>,
        waits: Arc<AtomicBool>,
    ) -> Result<Self, InstallError> {
        let running = env::current_exe().map_err(InstallError::Program).or_error()?;
        return Ok(Self {
            changed,
            invalidator,
            mount_point,
            program: installed_path(running),
            timing: timing(),
            uploader,
            waits,
        });
    }

    /// Returns once the program is replaced and the folder is unmounted, in one poll: a `select!`
    /// that also reads the mount table does not see an eject. The uploads stay stopped.
    pub(crate) async fn unmounted(&self) {
        let first = loop {
            match new_version(&self.program, Path::new(RUNNING)) {
                None => time::sleep(self.timing.check).await,
                Some(version) => break version,
            }
        };
        if !is_service() {
            tracing::warn!("a new version is installed: start Lokal Drive again to use it");
            future::pending::<()>().await;
        }
        tracing::info!("a new version is installed: restarting when nothing uses the folder");
        let start = Instant::now();
        let mut found = Found {
            at: start,
            version: first,
        };
        loop {
            time::sleep(self.timing.check).await;
            match new_version(&self.program, Path::new(RUNNING)) {
                // The program is removed: no new version can start.
                None => continue,
                Some(version) => found.see(Instant::now(), version),
            }
            match task::block_in_place(|| return self.try_unmount(found.at)) {
                Err(reason) => tracing::debug!("the restart waits: {reason}"),
                Ok(()) => return,
            }
            if start.elapsed() >= self.timing.notice && !self.waits.swap(true, Ordering::AcqRel) {
                self.changed.notify_one();
            }
        }
    }

    /// Unmounts the folder, or gives the reason to wait.
    fn try_unmount(
        &self,
        found: Instant,
    ) -> Result<(), WaitError> {
        if found.max(self.invalidator.last_use()).elapsed() < self.timing.quiet {
            return Err(WaitError::RecentUse);
        }
        let uploader = self.uploader.as_ref();
        if uploader.is_some_and(|uploader| return !uploader.pause()) {
            return Err(WaitError::Upload);
        }
        return unmount::if_unused(&self.mount_point).map_err(|error| {
            uploader.inspect(|uploader| uploader.resume());
            return WaitError::Unmount(error);
        });
    }
}

/// Why the restart waits.
#[derive(Debug, thiserror::Error)]
enum WaitError {
    #[error("the folder or the program changed a short time ago")]
    RecentUse,
    #[error("cannot unmount the folder: {0}")]
    Unmount(#[source] InUseError),
    #[error("an upload runs")]
    Upload,
}

/// The installed version, and when the daemon found it.
struct Found {
    at: Instant,
    version: Version,
}

impl Found {
    /// Another upgrade starts the wait again: its package manager can still run.
    fn see(
        &mut self,
        now: Instant,
        version: Version,
    ) {
        if version != self.version {
            *self = Self { at: now, version };
        }
    }
}

/// The waits of the restart.
struct Timing {
    check: Duration,
    notice: Duration,
    quiet: Duration,
}

/// The file of a program: another file is another version.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Version {
    device: u64,
    inode: u64,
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

#[cfg(debug_assertions)]
fn timing() -> Timing {
    return test_wait().map_or(
        Timing {
            check: CHECK,
            notice: NOTICE,
            quiet: QUIET,
        },
        |wait| {
            return Timing {
                check: wait,
                notice: wait,
                quiet: wait,
            };
        },
    );
}

#[cfg(not(debug_assertions))]
const fn timing() -> Timing {
    return Timing {
        check: CHECK,
        notice: NOTICE,
        quiet: QUIET,
    };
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
    fn another_upgrade_starts_the_wait_again() {
        let start = Instant::now();
        let later = start + QUIET;
        let first = Version { device: 1, inode: 1 };
        let second = Version { device: 1, inode: 2 };
        let mut found = Found {
            at: start,
            version: first,
        };
        found.see(later, first);
        assert_eq!(found.at, start, "the same version");
        found.see(later, second);
        assert_eq!(
            (found.at, found.version),
            (later, second)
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
