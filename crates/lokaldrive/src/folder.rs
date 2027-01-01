//! The mounted folder while the daemon runs. Only this file unmounts it then: an unmount by the
//! daemon is never taken for an eject by the user.

use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::sync::TryLockError;
use std::time::Duration;
use std::time::Instant;

use lokaldrive_core::upload::Uploader;
use lokaldrive_exit::OrError as _;
use lokaldrive_fs::filesystem::Invalidator;
use lokaldrive_fs::unmount;
use lokaldrive_fs::unmount::InUseError;
use lokaldrive_gdrive::files::DriveClient;
use lokaldrive_paths::MountPoint;
use tokio::task;
use tokio::time;

use crate::mount::is_mounted;
use crate::tasks::Stop;
use crate::tasks::Task;
use crate::upgrade::Program;
use crate::upgrade::Timing;
use crate::upgrade::Version;

/// Time between two reads of the mount table.
const EJECT_CHECK: Duration = Duration::from_secs(2);

/// Waits for an unmount from outside: the eject button of the file manager.
pub(crate) struct Eject {
    pub folder: Arc<Folder>,
}

impl Task for Eject {
    fn name(&self) -> &'static str {
        return "eject";
    }

    async fn run(self) -> Option<Stop> {
        let mut ticker = time::interval(EJECT_CHECK);
        loop {
            ticker.tick().await;
            if self.folder.is_ejected(Path::new("/proc/self/mountinfo")) {
                return Some(Stop::Ejected);
            }
        }
    }
}

/// The folder, and who uses it.
pub(crate) struct Folder {
    invalidator: Invalidator<DriveClient>,
    mount_point: MountPoint,
    program: Program,
    /// The daemon unmounted it. The lock makes the unmount and this mark one step.
    released: Mutex<bool>,
    timing: Timing,
    uploader: Option<Arc<Uploader<DriveClient>>>,
}

impl Folder {
    pub(crate) fn new(
        invalidator: Invalidator<DriveClient>,
        mount_point: MountPoint,
        program: Program,
        timing: Timing,
        uploader: Option<Arc<Uploader<DriveClient>>>,
    ) -> Self {
        return Self {
            invalidator,
            mount_point,
            program,
            released: Mutex::default(),
            timing,
            uploader,
        };
    }

    /// Unmounts the folder once nothing uses it, for the start that `settled` waits for. The
    /// uploads then stay stopped. A caller can drop this wait and start it again.
    pub(crate) async fn release(
        &self,
        settled: &mut Settled,
    ) {
        loop {
            time::sleep(self.timing.check).await;
            match self.program.version() {
                // The program is removed: no version can start.
                None => continue,
                Some(version) => settled.see(Instant::now(), version),
            }
            match task::block_in_place(|| return self.try_release(settled.at)) {
                Err(reason) => tracing::debug!("the restart waits: {reason}"),
                Ok(()) => return,
            }
        }
    }

    /// Whether something else unmounted the folder. `false` while the daemon unmounts it.
    fn is_ejected(
        &self,
        mount_table: &Path,
    ) -> bool {
        let released = match self.released.try_lock() {
            Err(TryLockError::Poisoned(lock)) => lock.into_inner(),
            Err(TryLockError::WouldBlock) => return false,
            Ok(released) => released,
        };
        if *released {
            return false;
        }
        let table = fs::read_to_string(mount_table);
        drop(released);
        match table {
            Err(error) => {
                tracing::debug!("cannot read the mount table: {error}");
                return false;
            }
            Ok(table) => return !is_mounted(&table, &self.mount_point),
        }
    }

    /// Unmounts the folder, or gives the reason to wait.
    fn try_release(
        &self,
        settled: Instant,
    ) -> Result<(), WaitError> {
        if settled.max(self.invalidator.last_use()).elapsed() < self.timing.quiet {
            return Err(WaitError::RecentUse);
        }
        let uploader = self.uploader.as_ref();
        if uploader.is_some_and(|uploader| return !uploader.pause()) {
            return Err(WaitError::Upload);
        }
        let mut released = self.released.lock().unwrap_or_else(PoisonError::into_inner);
        unmount::if_unused(&self.mount_point)
            .map_err(|error| {
                uploader.inspect(|uploader| uploader.resume());
                return WaitError::Unmount(error);
            })
            .or_error()?;
        *released = true;
        drop(released);
        return Ok(());
    }
}

/// Since when the installed program does not change.
pub(crate) struct Settled {
    at: Instant,
    version: Option<Version>,
}

impl Settled {
    pub(crate) fn new() -> Self {
        return Self {
            at: Instant::now(),
            version: None,
        };
    }

    /// Another version starts the wait again: its package manager can still run.
    fn see(
        &mut self,
        now: Instant,
        version: Version,
    ) {
        if self.version != Some(version) {
            *self = Self {
                at: now,
                version: Some(version),
            };
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn another_upgrade_starts_the_wait_again() {
        let mut settled = Settled::new();
        let start = settled.at + Duration::from_secs(1);
        let later = start + Duration::from_mins(5);
        let first = Version::of(1, 1);
        let second = Version::of(1, 2);
        settled.see(start, first);
        assert_eq!(settled.at, start, "the first check");
        settled.see(later, first);
        assert_eq!(settled.at, start, "the same version");
        settled.see(later, second);
        assert_eq!(settled.at, later, "another version");
    }
}
