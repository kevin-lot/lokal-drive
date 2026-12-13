//! Restarts the daemon after an upgrade of its program, when nothing uses the folder.
//! The reasons are in `design/decision/0008-restart-after-an-upgrade.md`.

use std::ffi::OsString;
use std::future;
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use std::{env, fs};

use anyhow::{Context as _, Result};
use lokaldrive_core::upload::Uploader;
use lokaldrive_fs::filesystem::Invalidator;
use lokaldrive_fs::unmount;
use lokaldrive_gdrive::files::DriveClient;
use tokio::sync::Notify;
use tokio::{task, time};

use crate::install::{UNIT_NAME, systemctl};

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
    mount_point: PathBuf,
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
        mount_point: PathBuf,
        uploader: Option<Arc<Uploader<DriveClient>>>,
        waits: Arc<AtomicBool>,
    ) -> Result<Self> {
        let running = match env::current_exe().context("cannot locate this program") {
            Err(error) => return Err(error),
            Ok(running) => running,
        };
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

    /// Returns once the program is replaced and the folder is unmounted: restart then. The
    /// uploads stay stopped.
    ///
    /// The unmount and the end of this future are in one poll. Thus a `select!` that also looks
    /// at the mount table does not take this unmount for an eject.
    pub(crate) async fn unmounted(&self) {
        while !replaced(&self.program, Path::new(RUNNING)) {
            time::sleep(self.timing.check).await;
        }
        if !is_service() {
            tracing::warn!("a new version is installed: start Lokal Drive again to use it");
            future::pending::<()>().await;
        }
        tracing::info!("a new version is installed: restarting when nothing uses the folder");
        let found = Instant::now();
        loop {
            time::sleep(self.timing.check).await;
            match task::block_in_place(|| return self.try_unmount(found)) {
                Err(reason) => tracing::debug!("the restart waits: {reason}"),
                Ok(()) => return,
            }
            if found.elapsed() >= self.timing.notice && !self.waits.swap(true, Ordering::AcqRel) {
                self.changed.notify_one();
            }
        }
    }

    /// Unmounts the folder, or gives the reason to wait.
    fn try_unmount(&self, found: Instant) -> Result<(), String> {
        if !replaced(&self.program, Path::new(RUNNING)) {
            return Err("the new version is gone".to_owned());
        }
        if found.max(self.invalidator.last_use()).elapsed() < self.timing.quiet {
            return Err("the folder or the program changed a short time ago".to_owned());
        }
        let uploader = self.uploader.as_ref();
        if uploader.is_some_and(|uploader| return !uploader.pause()) {
            return Err("an upload runs".to_owned());
        }
        return unmount::if_unused(&self.mount_point).map_err(|error| {
            uploader.inspect(|uploader| uploader.resume());
            return error.to_string();
        });
    }
}

/// The waits of the restart.
struct Timing {
    check: Duration,
    notice: Duration,
    quiet: Duration,
}

/// Asks systemd for a restart of the service, with the new unit file. It does not wait: systemd
/// stops this process for it.
pub(crate) fn restart() -> Result<()> {
    match systemctl(&["daemon-reload"]) {
        Err(error) => return Err(error),
        Ok(()) => {}
    }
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

/// Whether `program` is now another file than `running`. A removed program is not replaced.
fn replaced(program: &Path, running: &Path) -> bool {
    match (fs::metadata(program), fs::metadata(running)) {
        (Ok(installed), Ok(current)) => {
            return (installed.dev(), installed.ino()) != (current.dev(), current.ino());
        }
        _ => return false,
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
        assert!(!replaced(&program, &running));

        // A package manager writes a new file, then renames it.
        let new = dir.path().join("lokaldrive;new");
        fs::write(&new, "new").unwrap();
        fs::rename(&new, &program).unwrap();
        assert!(replaced(&program, &running));

        fs::remove_file(&program).unwrap();
        assert!(!replaced(&program, &running), "removed");
    }

    #[test]
    fn only_the_service_restarts() {
        let user = "0::/user.slice/user-1000.slice/user@1000.service/app.slice";
        assert!(in_service(&format!("{user}/lokaldrive.service\n")));
        assert!(!in_service(&format!("{user}/vte-spawn-1.scope\n")));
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
