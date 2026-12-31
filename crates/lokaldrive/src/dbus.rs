//! D-Bus control interface of the daemon, and its client side.
//! The CLI, the window and the file manager extensions use it. None changes the state directly.

#[cfg(debug_assertions)]
use std::env;
use std::fmt::Display;
use std::io;
use std::io::ErrorKind;
use std::path;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use lokaldrive_core::api::Quota;
use lokaldrive_core::api::RemoteCause;
use lokaldrive_core::api::RemoteDrive as _;
use lokaldrive_core::connectivity::ItemFailure;
use lokaldrive_core::naming::LocalName;
use lokaldrive_core::pins::PinKeeper;
use lokaldrive_core::store::Inode;
use lokaldrive_core::store::PendingStats;
use lokaldrive_core::store::Pin;
use lokaldrive_core::store::StateError;
use lokaldrive_core::store::Store;
use lokaldrive_core::store::UnknownPinError;
use lokaldrive_core::store::locked;
use lokaldrive_core::upload::Uploader;
use lokaldrive_core::values::FileId;
use lokaldrive_exit::OrError as _;
use lokaldrive_gdrive::files::DriveClient;
use lokaldrive_gdrive::trash;
use lokaldrive_paths::MountPoint;
use lokaldrive_paths::SyncedPath;
use serde::Deserialize;
use serde::Serialize;
use tokio::sync::Notify;
use tokio::task;
use zbus::DBusError as _;
use zbus::fdo;
use zbus::interface;
use zbus::object_server::SignalEmitter;

use crate::settings::Live;
use crate::settings::Prefs;

pub(crate) const BUS_NAME: &str = "org.lokaldrive.Daemon";
pub(crate) const OBJECT_PATH: &str = "/org/lokaldrive/Daemon";

/// How long the command line waits for the daemon: a stuck daemon must not hang it.
const CALL_TIMEOUT: Duration = Duration::from_secs(30);
/// The interface of `Api`.
const INTERFACE: &str = "org.lokaldrive.Daemon1";

/// Why a command cannot use the daemon.
#[derive(Debug, thiserror::Error)]
pub(crate) enum DaemonError {
    #[error("{0}")]
    Call(#[source] zbus::Error),
    #[error("cannot reach the D-Bus session bus: {0}")]
    NoSessionBus(#[source] zbus::Error),
    /// The seconds of the wait.
    #[error(
        "Lokal Drive is not responding (no answer within {0} s): it may be busy or stuck; \
         see `journalctl --user -u lokaldrive`"
    )]
    NotResponding(u64),
    #[error("the Lokal Drive daemon is not running: start it with `lokaldrive mount`")]
    NotRunning,
    #[error("{}: not valid UTF-8", .0.display())]
    NotUtf8(PathBuf),
    #[error("cannot find the absolute path of {}: {source}", .path.display())]
    Path { path: PathBuf, source: io::Error },
    /// The message of the daemon.
    #[error("{0}")]
    Refused(String),
    #[error("unexpected status from the daemon: {0}")]
    Status(#[source] serde_json::Error),
}

impl DaemonError {
    /// The error of a call to the daemon: its message, without the name of the D-Bus error.
    pub(crate) fn from_call(error: zbus::Error) -> Self {
        let message = match &error {
            zbus::Error::FDO(cause)
                if matches!(
                    **cause,
                    fdo::Error::Failed(_) | fdo::Error::InvalidArgs(_)
                ) =>
            {
                cause.description().map(ToOwned::to_owned)
            }
            zbus::Error::MethodError(_, detail, _) => detail.clone(),
            // The other errors of zbus.
            zbus::Error::FDO(_) | _ => None,
        };
        match message {
            None => return unless_silent(error, Self::Call),
            Some(message) => return Self::Refused(message),
        }
    }
}

/// The state of the Google login.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Login {
    /// Google refuses it (7 days in Testing mode, or removed): the user must sign in again.
    Expired,
    #[default]
    Ready,
    /// It cannot be read yet: the session's keyring is starting.
    Waiting,
}

/// Why the daemon cannot give its status.
#[derive(Debug, thiserror::Error)]
pub(crate) enum SnapshotError {
    #[error("{0}")]
    Json(#[source] serde_json::Error),
    #[error(transparent)]
    Store(#[from] StateError),
}

pub(crate) struct Api {
    /// Wakes the events task: the preferences change the status.
    pub changed: Arc<Notify>,
    pub keeper: Arc<PinKeeper<DriveClient>>,
    /// The real path, without symbolic links: the mount table and the signals use it.
    pub mount_point: MountPoint,
    /// Set after the mount. Before it, `Status` fails: a client would see an empty folder.
    pub mounted: AtomicBool,
    pub quota: Arc<Mutex<Option<Quota>>>,
    /// For the trash, which the sync engine does not handle.
    pub remote: Arc<DriveClient>,
    pub settings: Arc<Live>,
    pub store: Arc<Mutex<Store>>,
    pub sync: Arc<Mutex<SyncState>>,
    /// `None` when mounted read-only.
    pub uploader: Option<Arc<Uploader<DriveClient>>>,
}

#[interface(name = "org.lokaldrive.Daemon1")]
impl Api {
    /// Sends the local deletions held back by the safety limit, if they are not more than
    /// `count`: the number the user saw (`deletions_paused` of `Status`).
    fn confirm_deletions(
        &self,
        count: u64,
    ) -> fdo::Result<()> {
        match &self.uploader {
            None => return Err(failed("mounted read-only")),
            Some(uploader) => {
                uploader.confirm_deletions(usize::try_from(count).unwrap_or(usize::MAX));
                return Ok(());
            }
        }
    }

    /// Deletes items of the Drive trash for good. Irreversible: the window confirms first.
    async fn delete_forever(
        &self,
        ids: Vec<String>,
    ) -> fdo::Result<()> {
        let file_ids = file_ids(&ids).or_error()?;
        for file_id in &file_ids {
            trash::delete_forever(&self.remote, file_id)
                .await
                .map_err(failed)
                .or_error()?;
        }
        return Ok(());
    }

    /// Deletes everything in the Drive trash for good. Irreversible: the window confirms first.
    async fn empty_trash(&self) -> fdo::Result<()> {
        return trash::empty(&self.remote).await.map_err(failed);
    }

    /// Takes items out of the Drive trash; they come back with the next check for changes.
    async fn restore(
        &self,
        ids: Vec<String>,
    ) -> fdo::Result<()> {
        let file_ids = file_ids(&ids).or_error()?;
        for file_id in &file_ids {
            trash::restore(&self.remote, file_id).await.map_err(failed).or_error()?;
        }
        return Ok(());
    }

    /// Checks (`true`) or unchecks "Always keep on this device" for items given by absolute
    /// path; unchecking picks the setting that really stops keeping them.
    async fn set_kept(
        &self,
        paths: Vec<String>,
        kept: bool,
    ) -> fdo::Result<()> {
        let inodes = resolve_all(self, &paths).or_error()?;
        let keeper = Arc::clone(&self.keeper);
        let outcome = task::spawn_blocking(move || {
            return inodes
                .into_iter()
                .try_for_each(|inode| return keeper.set_kept(inode, kept));
        })
        .await
        .map_err(failed)
        .or_error()?;
        return outcome.map_err(failed);
    }

    /// Sets the pin state (`pinned`, `inherit` or `online-only`) of items given by absolute path.
    async fn set_pin(
        &self,
        paths: Vec<String>,
        state: String,
    ) -> fdo::Result<()> {
        let pin: Pin = state
            .parse()
            .map_err(|error: UnknownPinError| return fdo::Error::InvalidArgs(error.to_string()))
            .or_error()?;
        let inodes = resolve_all(self, &paths).or_error()?;
        let keeper = Arc::clone(&self.keeper);
        // Large subtrees mean many SQLite updates and file deletions: keep them off the loop.
        let outcome = task::spawn_blocking(move || {
            return inodes
                .into_iter()
                .try_for_each(|inode| return keeper.set_pin(inode, pin));
        })
        .await
        .map_err(failed)
        .or_error()?;
        return outcome.map_err(failed);
    }

    /// Saves and applies the preferences (JSON, see `settings::Prefs`); answers whether a
    /// restart is needed for the rest (the folder, writing).
    async fn set_settings(
        &self,
        prefs: String,
    ) -> fdo::Result<bool> {
        let prefs: Prefs = serde_json::from_str(&prefs)
            .map_err(|error| return fdo::Error::InvalidArgs(error.to_string()))
            .or_error()?;
        let settings = Arc::clone(&self.settings);
        // A smaller cache deletes files: off the async loop.
        let outcome = task::spawn_blocking(move || return settings.apply(&prefs))
            .await
            .map_err(failed)
            .or_error()?;
        let restart = outcome.map_err(failed);
        self.changed.notify_one();
        return restart;
    }

    /// The preferences, as JSON (see `settings::Prefs`).
    fn settings(&self) -> fdo::Result<String> {
        let prefs = self.settings.current().map_err(failed).or_error()?;
        return serde_json::to_string(&prefs).map_err(failed);
    }

    /// The files whose state changed, by absolute path. A file manager reads their state again.
    #[zbus(signal)]
    pub async fn states_changed(
        emitter: &SignalEmitter<'_>,
        paths: Vec<String>,
    ) -> zbus::Result<()>;

    /// Current state of the daemon, as JSON (see `Status`).
    fn status(&self) -> fdo::Result<String> {
        refused_before_mount(&self.mounted).or_error()?;
        return status_json(self).map_err(failed);
    }

    /// The new state of the daemon, as JSON (see `Status`), when it changes.
    #[zbus(signal)]
    pub async fn status_changed(
        emitter: &SignalEmitter<'_>,
        status: &str,
    ) -> zbus::Result<()>;

    /// The items of the Drive trash, as JSON (see `lokaldrive_gdrive::trash::TrashedItem`).
    async fn trash(&self) -> fdo::Result<String> {
        let items = trash::list(&self.remote).await.map_err(failed).or_error()?;
        return serde_json::to_string(&items).map_err(failed);
    }
}

/// The running daemon, for the command line. The `proxy` macro of zbus does not pass the lints.
pub(crate) struct Daemon {
    proxy: zbus::Proxy<'static>,
}

impl Daemon {
    pub(crate) async fn confirm_deletions(
        &self,
        count: u64,
    ) -> zbus::Result<()> {
        return self.proxy.call("ConfirmDeletions", &(count,)).await;
    }

    pub(crate) async fn set_pin(
        &self,
        paths: &[SyncedPath],
        state: &str,
    ) -> zbus::Result<()> {
        let paths: Vec<String> = paths.iter().map(ToString::to_string).collect();
        return self.proxy.call("SetPin", &(paths, state)).await;
    }

    pub(crate) async fn status(&self) -> zbus::Result<String> {
        return self.proxy.call("Status", &()).await;
    }
}

/// An item that could not be sent or downloaded. In JSON it is `[name, message]`: after an
/// upgrade, a window and a daemon of two versions can talk to each other.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(from = "[String; 2]", into = "[String; 2]")]
pub(crate) struct FailedItem {
    pub message: String,
    pub name: String,
}

impl From<ItemFailure> for FailedItem {
    fn from(failure: ItemFailure) -> Self {
        return Self {
            message: failure.message,
            name: failure.name,
        };
    }
}

impl From<[String; 2]> for FailedItem {
    fn from([name, message]: [String; 2]) -> Self {
        return Self { message, name };
    }
}

/// Snapshot returned by `Status`, serialised as JSON so the interface can evolve freely.
#[derive(Debug, Default, Serialize, Deserialize)]
pub(crate) struct Status {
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
    /// Absent from an older daemon, which runs until its restart.
    #[serde(default)]
    pub login: Login,
    pub mount_point: MountPoint,
    pub online: bool,
    pub pending_deletions: u64,
    pub pending_folders: u64,
    pub pending_renames: u64,
    pub pending_upload_bytes: u64,
    pub pending_uploads: u64,
    /// The pinned files that could not be downloaded.
    pub pin_failures: Vec<FailedItem>,
    pub pinned_bytes: u64,
    pub pinned_files: u64,
    pub pinned_missing_bytes: u64,
    pub pinned_missing_files: u64,
    pub quota_limit: Option<u64>,
    pub quota_used: Option<u64>,
    pub read_only: bool,
    /// The local changes that could not be sent.
    pub upload_failures: Vec<FailedItem>,
}

/// The failure of a poll.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct SyncFailure {
    pub cause: RemoteCause,
    pub message: String,
}

/// The result of the last poll. `Connectivity` holds the state of the network.
#[derive(Debug, Default)]
pub(crate) struct SyncState {
    pub last_error: Option<SyncFailure>,
    pub last_sync: Option<SystemTime>,
}

impl SyncState {
    /// What the last poll says about the login.
    pub(crate) fn login(&self) -> Login {
        match self.last_error.as_ref().map(|failure| return failure.cause) {
            None
            | Some(
                RemoteCause::AlreadyExists | RemoteCause::Cancelled | RemoteCause::InvalidValue | RemoteCause::Other,
            ) => {
                return Login::Ready;
            }
            Some(RemoteCause::LoginNotReady) => return Login::Waiting,
            Some(RemoteCause::LoginRefused) => return Login::Expired,
        }
    }
}

impl From<FailedItem> for [String; 2] {
    fn from(item: FailedItem) -> Self {
        return [item.name, item.message];
    }
}

/// Connects to the running daemon, with a clear error when there is none.
pub(crate) async fn connect() -> Result<Daemon, DaemonError> {
    let connection = zbus::connection::Builder::session()
        .method_timeout(call_timeout())
        .build()
        .await
        .map_err(|error| return unless_silent(error, DaemonError::NoSessionBus))
        .or_error()?;
    let bus = fdo::DBusProxy::new(&connection)
        .await
        .map_err(|error| return unless_silent(error, DaemonError::Call))
        .or_error()?;
    let name = zbus::names::BusName::try_from(BUS_NAME)
        .map_err(DaemonError::Call)
        .or_error()?;
    let running = bus
        .name_has_owner(name)
        .await
        .map_err(|error| return unless_silent(error.into(), DaemonError::Call))
        .or_error()?;
    if !running {
        return Err(DaemonError::NotRunning);
    }
    let proxy = zbus::Proxy::new(
        &connection,
        BUS_NAME,
        OBJECT_PATH,
        INTERFACE,
    )
    .await
    .map_err(|error| return unless_silent(error, DaemonError::Call))
    .or_error()?;
    return Ok(Daemon { proxy });
}

/// Makes a path absolute and removes `.`/`..` without following symlinks (inside the mount,
/// a symlink is a Drive shortcut: pinning it must not pin its target).
pub(crate) fn normalise(path: &Path) -> Result<SyncedPath, DaemonError> {
    let absolute = path::absolute(path)
        .map_err(|source| {
            return DaemonError::Path {
                path: path.to_path_buf(),
                source,
            };
        })
        .or_error()?;
    let mut out = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::CurDir => {}
            Component::Normal(_) | Component::Prefix(_) | Component::RootDir => {
                out.push(component);
            }
            Component::ParentDir => {
                out.pop();
            }
        }
    }
    return out
        .into_os_string()
        .into_string()
        .map(SyncedPath::new)
        .map_err(|text| return DaemonError::NotUtf8(text.into()));
}

/// The local changes that wait to be sent to Drive.
pub(crate) const fn pending_count(stats: &PendingStats) -> u64 {
    return stats
        .folders
        .saturating_add(stats.uploads)
        .saturating_add(stats.renames)
        .saturating_add(stats.deletions);
}

/// The current state of the daemon, as JSON (see `Status`).
pub(crate) fn status_json(api: &Api) -> Result<String, SnapshotError> {
    let snapshot = status_snapshot(api).or_error()?;
    return serde_json::to_string(&snapshot).map_err(SnapshotError::Json);
}

/// [`CALL_TIMEOUT`], shortened in debug builds by `LOKALDRIVE_TEST_CALL_TIMEOUT_MS` (the
/// daemon's tests).
#[cfg(debug_assertions)]
fn call_timeout() -> Duration {
    match env::var("LOKALDRIVE_TEST_CALL_TIMEOUT_MS")
        .ok()
        .and_then(|text| return text.parse().ok())
    {
        None => {}
        Some(millis) => return Duration::from_millis(millis),
    }
    return CALL_TIMEOUT;
}

#[cfg(not(debug_assertions))]
const fn call_timeout() -> Duration {
    return CALL_TIMEOUT;
}

fn failed(error: impl Display) -> fdo::Error {
    return fdo::Error::Failed(error.to_string());
}

/// The IDs that the window sends, all of them correct: nothing is done with a part of them.
fn file_ids(ids: &[String]) -> fdo::Result<Vec<FileId>> {
    return ids.iter().map(|id| return FileId::new(id).map_err(failed)).collect();
}

/// The part of `path` under the mount: the real path of the mount, or the path in the config.
fn inside_mount<'path>(
    path: &'path SyncedPath,
    real: &MountPoint,
    typed: &MountPoint,
) -> Option<&'path Path> {
    let path = path.as_path();
    return path
        .strip_prefix(real.as_path())
        .or_else(|_| return path.strip_prefix(typed.as_path()))
        .ok();
}

/// Before the mount, a client that reads the status would see an empty folder.
fn refused_before_mount(mounted: &AtomicBool) -> fdo::Result<()> {
    if !mounted.load(Ordering::Acquire) {
        return Err(failed("the folder is not mounted yet"));
    }
    return Ok(());
}

/// Maps an absolute path inside the mount to its inode. A client can give the path through
/// the mount point as the config writes it, for example through a symbolic link.
fn resolve(
    api: &Api,
    path: &SyncedPath,
) -> fdo::Result<Inode> {
    let relative = match inside_mount(
        path,
        &api.mount_point,
        &api.settings.mount_point,
    ) {
        None => {
            return Err(fdo::Error::InvalidArgs(format!(
                "{path} is not inside {}",
                api.mount_point
            )));
        }
        Some(relative) => relative,
    };
    let mut components = Vec::new();
    for component in relative.components() {
        match component {
            Component::CurDir | Component::ParentDir | Component::Prefix(_) | Component::RootDir => {
                return Err(fdo::Error::InvalidArgs(format!(
                    "{path}: not a normalised path"
                )));
            }
            Component::Normal(name) => {
                let text = name
                    .to_str()
                    .ok_or_else(|| {
                        return fdo::Error::InvalidArgs(format!("{path}: not valid UTF-8"));
                    })
                    .or_error()?;
                components.push(LocalName::new(text));
            }
        }
    }
    match locked(&api.store, |store| {
        return store.resolve(&components);
    }) {
        Err(error) => return Err(failed(error)),
        Ok(None) => {
            return Err(fdo::Error::InvalidArgs(format!(
                "{path}: no such item in Drive"
            )));
        }
        Ok(Some(node)) => return Ok(node.inode),
    }
}

/// The inodes of `paths`, in their order (see `resolve`).
fn resolve_all(
    api: &Api,
    paths: &[String],
) -> fdo::Result<Vec<Inode>> {
    return paths
        .iter()
        .map(|path| return resolve(api, &SyncedPath::new(path)))
        .collect();
}

fn status_snapshot(api: &Api) -> Result<Status, StateError> {
    let report = api.keeper.report();
    let sync = api.sync.lock().unwrap_or_else(PoisonError::into_inner);
    let store = api.store.lock().unwrap_or_else(PoisonError::into_inner);
    let pins = store.pin_stats().or_error()?;
    let pending = store.pending_stats().or_error()?;
    let uploads = api
        .uploader
        .as_ref()
        .map_or_default(|uploader| return uploader.report());
    let quota = *api.quota.lock().unwrap_or_else(PoisonError::into_inner);
    let cache_bytes = store.cache_usage().or_error()?;
    let evictable_bytes = store.evictable_usage().or_error()?;
    let items = store.attached_count().or_error()?;
    let last_full_sync = store.last_full_sync().or_error()?;
    drop(store);
    return Ok(Status {
        cache_bytes,
        cache_max_bytes: api.settings.downloads.max_bytes(),
        conflicts: uploads.conflicts.iter().map(ToString::to_string).collect(),
        deletions_paused: uploads.deletions_paused,
        evictable_bytes,
        items,
        last_error: sync.last_error.as_ref().map(|failure| return failure.message.clone()),
        last_full_sync: last_full_sync.map(unix_secs),
        last_sync: sync.last_sync.map(unix_secs),
        login: sync.login(),
        mount_point: api.mount_point.clone(),
        online: api.remote.connectivity().is_online(),
        pending_deletions: pending.deletions,
        pending_folders: pending.folders,
        pending_renames: pending.renames,
        pending_upload_bytes: pending.upload_bytes,
        pending_uploads: pending.uploads,
        pin_failures: report.failures.into_iter().map(Into::into).collect(),
        pinned_bytes: pins.bytes,
        pinned_files: pins.files,
        pinned_missing_bytes: pins.missing_bytes,
        pinned_missing_files: pins.missing_files,
        quota_limit: quota.and_then(|quota| return quota.limit),
        quota_used: quota.map(|quota| return quota.used),
        read_only: api.uploader.is_none(),
        upload_failures: uploads.failures.into_iter().map(Into::into).collect(),
    });
}

fn unix_secs(time: SystemTime) -> u64 {
    return time
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| return duration.as_secs());
}

/// Says that the daemon does not answer when the call timed out, rather than the I/O error of the
/// call. `other` makes the error in the other cases.
fn unless_silent(
    error: zbus::Error,
    other: fn(zbus::Error) -> DaemonError,
) -> DaemonError {
    let timed_out = matches!(
        &error,
        zbus::Error::InputOutput(cause) if cause.kind() == ErrorKind::TimedOut
    );
    if timed_out {
        return DaemonError::NotResponding(call_timeout().as_secs());
    }
    return other(error);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_call_that_timed_out_says_the_daemon_does_not_answer() {
        let timed_out = zbus::Error::InputOutput(Arc::new(io::Error::from(
            ErrorKind::TimedOut,
        )));
        let shown = DaemonError::from_call(timed_out).to_string();
        assert!(
            shown.contains("not responding"),
            "{shown}"
        );
        // Another I/O error keeps its cause.
        let closed = zbus::Error::InputOutput(Arc::new(io::Error::from(
            ErrorKind::BrokenPipe,
        )));
        let other = DaemonError::from_call(closed);
        assert!(
            matches!(other, DaemonError::Call(_)),
            "{other}"
        );
    }

    #[test]
    fn a_failed_item_is_a_name_and_a_message_in_json() {
        let json = r#"["a.txt","quota exceeded"]"#;
        let item: FailedItem = serde_json::from_str(json).unwrap();
        assert_eq!(item.name, "a.txt");
        assert_eq!(item.message, "quota exceeded");
        assert_eq!(
            serde_json::to_string(&item).unwrap(),
            json
        );
    }

    #[test]
    fn a_failed_poll_tells_the_state_of_the_login() {
        let login = |cause: RemoteCause| {
            let failed = SyncState {
                last_error: Some(SyncFailure {
                    cause,
                    message: "invalid_grant".to_owned(),
                }),
                last_sync: None,
            };
            return failed.login();
        };
        assert_eq!(
            login(RemoteCause::LoginRefused),
            Login::Expired
        );
        assert_eq!(
            login(RemoteCause::LoginNotReady),
            Login::Waiting
        );
        assert_eq!(
            login(RemoteCause::Other),
            Login::Ready,
            "not the text"
        );
        assert_eq!(
            SyncState::default().login(),
            Login::Ready
        );
    }

    #[test]
    fn a_path_through_the_typed_mount_point_is_inside_the_mount() {
        let real = MountPoint::new("/var/home/u/Drive");
        let typed = MountPoint::new("/home/u/Drive");
        let inside = |path: &str| {
            return inside_mount(&SyncedPath::new(path), &real, &typed).map(Path::to_path_buf);
        };
        let file = Some(PathBuf::from("a.txt"));
        assert_eq!(inside("/var/home/u/Drive/a.txt"), file);
        assert_eq!(inside("/home/u/Drive/a.txt"), file);
        assert_eq!(inside("/home/u/Other/a.txt"), None);
    }

    #[test]
    fn a_refused_call_shows_only_the_message_of_the_daemon() {
        let refused = zbus::Error::FDO(Box::new(failed("mounted read-only")));
        assert_eq!(
            DaemonError::from_call(refused).to_string(),
            "mounted read-only"
        );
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
        assert_eq!(
            pending_count(&stats),
            10,
            "bytes are not changes"
        );
    }

    #[test]
    fn normalises_without_touching_the_filesystem() {
        assert_eq!(
            normalise(Path::new("/a/b/../c/./d")).unwrap(),
            SyncedPath::new("/a/c/d")
        );
        assert_eq!(
            normalise(Path::new("/../x")).unwrap(),
            SyncedPath::new("/x")
        );
        let relative = normalise(Path::new("x")).unwrap();
        assert!(relative.as_path().is_absolute() && relative.as_path().ends_with("x"));
    }

    #[test]
    fn the_status_is_refused_until_the_mount() {
        let mounted = AtomicBool::new(false);
        let refused = refused_before_mount(&mounted).unwrap_err();
        assert!(
            refused.to_string().contains("not mounted yet"),
            "{refused}"
        );
        mounted.store(true, Ordering::Release);
        refused_before_mount(&mounted).unwrap();
    }
}
