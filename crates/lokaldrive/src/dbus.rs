//! D-Bus control interface of the daemon, and its client side.
//! The CLI, the window and the file manager extensions use it. None changes the state directly.

use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, Result, bail};
use lokaldrive_core::pins::PinKeeper;
use lokaldrive_core::remote::RemoteDrive as _;
use lokaldrive_core::upload::Uploader;
use lokaldrive_core::{Inode, PendingStats, Pin, Store};
use lokaldrive_gdrive::DriveClient;
use serde::{Deserialize, Serialize};
use tokio::sync::Notify;
use zbus::object_server::SignalEmitter;
use zbus::{fdo, interface, proxy};

pub const BUS_NAME: &str = "org.lokaldrive.Daemon";
pub const OBJECT_PATH: &str = "/org/lokaldrive/Daemon";

/// How long the command line waits for the daemon: a stuck daemon must not hang it.
const CALL_TIMEOUT: Duration = Duration::from_secs(30);

pub struct Api {
    /// Wakes the events task: the preferences change the status.
    pub changed: Arc<Notify>,
    pub keeper: Arc<PinKeeper<DriveClient>>,
    /// The real path, without symbolic links: the mount table and the signals use it.
    pub mount_point: PathBuf,
    /// Set after the mount. Before it, `Status` fails: a client would see an empty folder.
    pub mounted: AtomicBool,
    pub quota: Arc<Mutex<Option<lokaldrive_core::remote::Quota>>>,
    /// For the trash, which the sync engine does not handle.
    pub remote: Arc<DriveClient>,
    pub settings: Arc<crate::settings::Live>,
    pub store: Arc<Mutex<Store>>,
    pub sync: Arc<Mutex<SyncState>>,
    /// `None` when mounted read-only.
    pub uploader: Option<Arc<Uploader<DriveClient>>>,
}

impl Api {
    /// The current state of the daemon, as JSON (see `Status`).
    pub fn status_json(&self) -> Result<String> {
        Ok(serde_json::to_string(&self.status_snapshot()?)?)
    }

    /// Maps an absolute path inside the mount to its inode. A client can give the path through
    /// the mount point as the config writes it, for example through a symbolic link.
    fn resolve(&self, path: &str) -> fdo::Result<Inode> {
        let relative = inside_mount(
            Path::new(path),
            &self.mount_point,
            &self.settings.mount_point,
        )
        .ok_or_else(|| {
            fdo::Error::InvalidArgs(format!(
                "{path} is not inside {}",
                self.mount_point.display()
            ))
        })?;
        let mut components = Vec::new();
        for component in relative.components() {
            match component {
                Component::Normal(name) => {
                    components.push(name.to_str().ok_or_else(|| {
                        fdo::Error::InvalidArgs(format!("{path}: not valid UTF-8"))
                    })?);
                }
                _ => {
                    return Err(fdo::Error::InvalidArgs(format!(
                        "{path}: not a normalised path"
                    )));
                }
            }
        }
        let store = self.store.lock().unwrap_or_else(PoisonError::into_inner);
        match store.resolve(&components) {
            Ok(Some(node)) => Ok(node.inode),
            Ok(None) => Err(fdo::Error::InvalidArgs(format!(
                "{path}: no such item in Drive"
            ))),
            Err(e) => Err(fdo::Error::Failed(e.to_string())),
        }
    }

    /// The inodes of `paths`, in their order (see `resolve`).
    fn resolve_all(&self, paths: &[String]) -> fdo::Result<Vec<Inode>> {
        paths.iter().map(|p| self.resolve(p)).collect()
    }

    fn status_snapshot(&self) -> Result<Status> {
        let report = self.keeper.report();
        let sync = self.sync.lock().unwrap_or_else(PoisonError::into_inner);
        let store = self.store.lock().unwrap_or_else(PoisonError::into_inner);
        let pins = store.pin_stats()?;
        let pending = store.pending_stats()?;
        let uploads = self.uploader.as_ref().map_or_default(|u| u.report());
        let quota = *self.quota.lock().unwrap_or_else(PoisonError::into_inner);
        Ok(Status {
            cache_bytes: store.cache_usage()?,
            cache_max_bytes: self.settings.downloads.max_bytes(),
            conflicts: uploads.conflicts,
            deletions_paused: uploads.deletions_paused,
            evictable_bytes: store.evictable_usage()?,
            items: store.attached_count()?,
            last_error: sync.last_error.clone(),
            last_full_sync: store.last_full_sync()?.map(unix_secs),
            last_sync: sync.last_sync.map(unix_secs),
            mount_point: self.mount_point.display().to_string(),
            online: self.remote.connectivity().is_online(),
            pending_deletions: pending.deletions,
            pending_folders: pending.folders,
            pending_renames: pending.renames,
            pending_upload_bytes: pending.upload_bytes,
            pending_uploads: pending.uploads,
            pin_failures: report.failures,
            pinned_bytes: pins.bytes,
            pinned_files: pins.files,
            pinned_missing_bytes: pins.missing_bytes,
            pinned_missing_files: pins.missing_files,
            quota_limit: quota.and_then(|q| q.limit),
            quota_used: quota.map(|q| q.used),
            read_only: self.uploader.is_none(),
            upload_failures: uploads.failures,
        })
    }
}

#[interface(name = "org.lokaldrive.Daemon1")]
impl Api {
    /// Sends the local deletions held back by the safety limit, if they are not more than
    /// `count`: the number the user saw (`deletions_paused` of `Status`).
    fn confirm_deletions(&self, count: u64) -> fdo::Result<()> {
        match &self.uploader {
            None => Err(failed("mounted read-only")),
            Some(uploader) => {
                uploader.confirm_deletions(usize::try_from(count).unwrap_or(usize::MAX));
                Ok(())
            }
        }
    }

    /// Deletes items of the Drive trash for good. Irreversible: the window confirms first.
    async fn delete_forever(&self, ids: Vec<String>) -> fdo::Result<()> {
        for id in &ids {
            self.remote.delete_forever(id).await.map_err(failed)?;
        }
        Ok(())
    }

    /// Deletes everything in the Drive trash for good. Irreversible: the window confirms first.
    async fn empty_trash(&self) -> fdo::Result<()> {
        self.remote.empty_trash().await.map_err(failed)
    }

    /// Takes items out of the Drive trash; they come back with the next check for changes.
    async fn restore(&self, ids: Vec<String>) -> fdo::Result<()> {
        for id in &ids {
            self.remote.restore(id).await.map_err(failed)?;
        }
        Ok(())
    }

    /// Checks (`true`) or unchecks "Always keep on this device" for items given by absolute
    /// path; unchecking picks the setting that really stops keeping them.
    async fn set_kept(&self, paths: Vec<String>, kept: bool) -> fdo::Result<()> {
        let inodes = self.resolve_all(&paths)?;
        let keeper = Arc::clone(&self.keeper);
        tokio::task::spawn_blocking(move || {
            inodes
                .into_iter()
                .try_for_each(|inode| keeper.set_kept(inode, kept))
        })
        .await
        .map_err(failed)?
        .map_err(failed)
    }

    /// Sets the pin state (`pinned`, `inherit` or `online-only`) of items given by absolute path.
    async fn set_pin(&self, paths: Vec<String>, state: String) -> fdo::Result<()> {
        let pin: Pin = state.parse().map_err(fdo::Error::InvalidArgs)?;
        let inodes = self.resolve_all(&paths)?;
        let keeper = Arc::clone(&self.keeper);
        // Large subtrees mean many SQLite updates and file deletions: keep them off the loop.
        tokio::task::spawn_blocking(move || {
            inodes
                .into_iter()
                .try_for_each(|inode| keeper.set_pin(inode, pin))
        })
        .await
        .map_err(failed)?
        .map_err(failed)
    }

    /// Saves and applies the preferences (JSON, see `settings::Prefs`); answers whether a
    /// restart is needed for the rest (the folder, writing).
    async fn set_settings(&self, prefs: String) -> fdo::Result<bool> {
        let prefs: crate::settings::Prefs =
            serde_json::from_str(&prefs).map_err(|e| fdo::Error::InvalidArgs(e.to_string()))?;
        let settings = Arc::clone(&self.settings);
        // A smaller cache deletes files: off the async loop.
        let restart = tokio::task::spawn_blocking(move || settings.apply(&prefs))
            .await
            .map_err(failed)?
            .map_err(|e| fdo::Error::Failed(format!("{e:#}")));
        self.changed.notify_one();
        restart
    }

    /// The preferences, as JSON (see `settings::Prefs`).
    fn settings(&self) -> fdo::Result<String> {
        let prefs = self
            .settings
            .current()
            .map_err(|e| fdo::Error::Failed(format!("{e:#}")))?;
        serde_json::to_string(&prefs).map_err(failed)
    }

    /// The files whose state changed, by absolute path. A file manager reads their state again.
    #[zbus(signal)]
    pub async fn states_changed(
        emitter: &SignalEmitter<'_>,
        paths: Vec<String>,
    ) -> zbus::Result<()>;

    /// Current state of the daemon, as JSON (see `Status`).
    fn status(&self) -> fdo::Result<String> {
        refused_before_mount(&self.mounted)?;
        self.status_json().map_err(failed)
    }

    /// The new state of the daemon, as JSON (see `Status`), when it changes.
    #[zbus(signal)]
    pub async fn status_changed(emitter: &SignalEmitter<'_>, status: &str) -> zbus::Result<()>;

    /// The items of the Drive trash, as JSON (see `lokaldrive_gdrive::TrashedItem`).
    async fn trash(&self) -> fdo::Result<String> {
        let items = self.remote.trashed().await.map_err(failed)?;
        serde_json::to_string(&items).map_err(failed)
    }
}

#[proxy(
    interface = "org.lokaldrive.Daemon1",
    default_service = "org.lokaldrive.Daemon",
    default_path = "/org/lokaldrive/Daemon"
)]
pub trait Daemon {
    async fn set_pin(&self, paths: Vec<String>, state: &str) -> zbus::Result<()>;
    async fn status(&self) -> zbus::Result<String>;
    async fn confirm_deletions(&self, count: u64) -> zbus::Result<()>;
}

/// Snapshot returned by `Status`, serialised as JSON so the interface can evolve freely.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Status {
    pub cache_bytes: u64,
    pub cache_max_bytes: u64,
    /// Conflict copies created recently.
    pub conflicts: Vec<String>,
    /// Deletions held back by the safety limit.
    pub deletions_paused: Option<usize>,
    pub evictable_bytes: u64,
    pub items: u64,
    pub last_error: Option<String>,
    pub last_full_sync: Option<u64>,
    pub last_sync: Option<u64>,
    pub mount_point: String,
    pub online: bool,
    pub pending_deletions: u64,
    pub pending_folders: u64,
    pub pending_renames: u64,
    pub pending_upload_bytes: u64,
    pub pending_uploads: u64,
    /// `(name, error)` of pinned files that could not be downloaded.
    pub pin_failures: Vec<(String, String)>,
    pub pinned_bytes: u64,
    pub pinned_files: u64,
    pub pinned_missing_bytes: u64,
    pub pinned_missing_files: u64,
    pub quota_limit: Option<u64>,
    pub quota_used: Option<u64>,
    pub read_only: bool,
    /// `(name, error)` of local changes that could not be sent.
    pub upload_failures: Vec<(String, String)>,
}

/// The result of the last poll. `Connectivity` holds the state of the network.
#[derive(Debug, Default)]
pub struct SyncState {
    pub last_error: Option<String>,
    pub last_sync: Option<SystemTime>,
}

/// Connects to the running daemon, with a clear error when there is none.
pub async fn connect() -> Result<DaemonProxy<'static>> {
    let connection = zbus::connection::Builder::session()
        .method_timeout(call_timeout())
        .build()
        .await
        .context("cannot reach the D-Bus session bus")?;
    let running = fdo::DBusProxy::new(&connection)
        .await?
        .name_has_owner(BUS_NAME.try_into()?)
        .await?;
    if !running {
        bail!("the Lokal Drive daemon is not running: start it with `lokaldrive mount`");
    }
    Ok(DaemonProxy::new(&connection).await?)
}

/// Says that the daemon does not answer, rather than the I/O error of a call that timed out.
pub fn explained(error: anyhow::Error) -> anyhow::Error {
    let timed_out = error.chain().any(|cause| {
        matches!(
            cause.downcast_ref::<zbus::Error>(),
            Some(zbus::Error::InputOutput(io)) if io.kind() == std::io::ErrorKind::TimedOut
        )
    });
    if !timed_out {
        return error;
    }
    anyhow::anyhow!(
        "Lokal Drive is not responding (no answer within {} s): it may be busy or stuck; \
         see `journalctl --user -u lokaldrive`",
        call_timeout().as_secs()
    )
}

/// Whether a sync error means Google revoked the login (expired in Testing mode, or removed).
pub fn login_expired(error: &str) -> bool {
    error.contains("invalid_grant")
}

/// Makes a path absolute and removes `.`/`..` without following symlinks (inside the mount,
/// a symlink is a Drive shortcut: pinning it must not pin its target).
pub fn normalise(path: &Path) -> Result<String> {
    let absolute = std::path::absolute(path)?;
    let mut out = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out.into_os_string()
        .into_string()
        .map_err(|p| anyhow::anyhow!("{}: not valid UTF-8", p.display()))
}

/// The local changes that wait to be sent to Drive.
pub fn pending_count(stats: &PendingStats) -> u64 {
    stats.folders + stats.uploads + stats.renames + stats.deletions
}

/// [`CALL_TIMEOUT`], shortened in debug builds by `LOKALDRIVE_TEST_CALL_TIMEOUT_MS` (the
/// daemon's tests).
fn call_timeout() -> Duration {
    #[cfg(debug_assertions)]
    if let Some(ms) = std::env::var("LOKALDRIVE_TEST_CALL_TIMEOUT_MS")
        .ok()
        .and_then(|v| v.parse().ok())
    {
        return Duration::from_millis(ms);
    }
    CALL_TIMEOUT
}

fn failed(error: impl std::fmt::Display) -> fdo::Error {
    fdo::Error::Failed(error.to_string())
}

/// The part of `path` under the mount: the real path of the mount, or the path in the config.
fn inside_mount<'a>(path: &'a Path, real: &Path, typed: &Path) -> Option<&'a Path> {
    path.strip_prefix(real)
        .or_else(|_| path.strip_prefix(typed))
        .ok()
}

/// Before the mount, a client that reads the status would see an empty folder.
fn refused_before_mount(mounted: &AtomicBool) -> fdo::Result<()> {
    if !mounted.load(Ordering::Acquire) {
        return Err(failed("the folder is not mounted yet"));
    }
    Ok(())
}

fn unix_secs(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_call_that_timed_out_says_the_daemon_does_not_answer() {
        let timed_out =
            zbus::Error::InputOutput(Arc::new(std::io::Error::from(std::io::ErrorKind::TimedOut)));
        let error = anyhow::Error::new(timed_out).context("status");
        assert!(explained(error).to_string().contains("not responding"));
        let other = anyhow::anyhow!("the Lokal Drive daemon is not running");
        assert_eq!(
            explained(other).to_string(),
            "the Lokal Drive daemon is not running"
        );
    }

    #[test]
    fn a_path_through_the_typed_mount_point_is_inside_the_mount() {
        let (real, typed) = (Path::new("/var/home/u/Drive"), Path::new("/home/u/Drive"));
        let inside = |path: &'static str| inside_mount(Path::new(path), real, typed);
        assert_eq!(inside("/var/home/u/Drive/a.txt"), Some(Path::new("a.txt")));
        assert_eq!(inside("/home/u/Drive/a.txt"), Some(Path::new("a.txt")));
        assert_eq!(inside("/home/u/Other/a.txt"), None);
    }

    #[test]
    fn an_invalid_grant_means_the_login_expired() {
        assert!(login_expired(
            "OAuth error: invalid_grant: Token has been expired"
        ));
        assert!(!login_expired("network unreachable"));
    }

    #[test]
    fn every_kind_of_local_change_counts_as_pending() {
        let stats = PendingStats {
            deletions: 1,
            folders: 2,
            renames: 3,
            upload_bytes: 100,
            uploads: 4,
        };
        assert_eq!(pending_count(&stats), 10, "bytes are not changes");
    }

    #[test]
    fn normalises_without_touching_the_filesystem() {
        assert_eq!(normalise(Path::new("/a/b/../c/./d")).unwrap(), "/a/c/d");
        assert_eq!(normalise(Path::new("/../x")).unwrap(), "/x");
        let relative = normalise(Path::new("x")).unwrap();
        assert!(relative.starts_with('/') && relative.ends_with("/x"));
    }

    #[test]
    fn the_status_is_refused_until_the_mount() {
        let mounted = AtomicBool::new(false);
        let refused = refused_before_mount(&mounted).unwrap_err();
        assert!(refused.to_string().contains("not mounted yet"), "{refused}");
        mounted.store(true, Ordering::Release);
        assert!(refused_before_mount(&mounted).is_ok());
    }
}
