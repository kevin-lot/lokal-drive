//! `lokaldrive mount`: the daemon.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context as _, Result, bail};
use lokaldrive_core::Store;
use lokaldrive_core::cache::Downloads;
use lokaldrive_core::pins::PinKeeper;
use lokaldrive_core::remote::{Quota, RemoteDrive as _};
use lokaldrive_core::store::ApplyOutcome;
use lokaldrive_core::sync::{SyncError, full_resync, initial_sync, poll_changes};
use lokaldrive_core::upload::{Uploader, UploaderConfig, device_name};
use lokaldrive_core::{Inode, Pin};
use lokaldrive_fs::{FsOptions, Hooks, Invalidator, LokalFs};
use lokaldrive_gdrive::DriveClient;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::{Notify, watch};
use zbus::fdo::{RequestNameFlags, RequestNameReply};
use zbus::object_server::InterfaceRef;

use crate::config::{self, Config};
use crate::dbus::{self, Api, SyncState};
use crate::events::Events;
use crate::notify::{Notifier, Snapshot};
use crate::settings;
use crate::tray;

const ENOTCONN: i32 = 107;
/// After a full resync that failed, the changes are polled, and the next full resync waits
/// this long: a resync that fails at each cycle would stop the polling of the changes.
const FULL_RESYNC_RETRY: Duration = Duration::from_hours(1);
const FUSE_THREADS: usize = 8;
/// Long kernel cache lifetime: remote changes are invalidated explicitly.
const KERNEL_TTL: Duration = Duration::from_secs(3600);
/// The type of Lokal Drive's mounts in `/proc/self/mountinfo` (FUSE, subtype `lokaldrive`).
const LOKALDRIVE_FS_TYPE: &str = "fuse.lokaldrive";
/// While Drive cannot be reached, the poll comes this often: when the network comes back, the
/// uploads and the downloads start again soon, whatever the poll interval.
const OFFLINE_PROBE: Duration = Duration::from_secs(10);
const PINNED_DOWNLOADS: usize = 4;
/// The quota is refreshed every this many polls.
const QUOTA_EVERY: u32 = 20;
/// A file is uploaded once it has not been written for this long.
const UPLOAD_IDLE: Duration = Duration::from_secs(2);

/// The daemon side of the filesystem's requests.
struct DaemonHooks {
    keeper: Arc<PinKeeper<DriveClient>>,
    uploader: Option<Arc<Uploader<DriveClient>>>,
}

impl Hooks for DaemonHooks {
    fn local_change(&self) {
        if let Some(uploader) = &self.uploader {
            uploader.wake();
        }
    }

    fn set_pin(&self, inode: Inode, pin: Pin) -> Result<(), String> {
        self.keeper.set_pin(inode, pin).map_err(|e| e.to_string())
    }
}

/// What runs inside the daemon, shared by the filesystem, the D-Bus interface, the tray icon
/// and the loops.
struct Parts {
    /// Wakes the events task: something that a client shows changed.
    changed: Arc<Notify>,
    downloads: Arc<Downloads<DriveClient>>,
    keeper: Arc<PinKeeper<DriveClient>>,
    quota: Arc<Mutex<Option<Quota>>>,
    remote: Arc<DriveClient>,
    store: Arc<Mutex<Store>>,
    sync: Arc<Mutex<SyncState>>,
    /// `None` when mounted read-only.
    uploader: Option<Arc<Uploader<DriveClient>>>,
}

impl Parts {
    /// The filesystem to mount at `mount_point`, owned by the folder's owner.
    fn filesystem(
        &self,
        mount_point: &Path,
        thumbnail_max_bytes: Arc<AtomicU64>,
        writable: bool,
    ) -> Result<LokalFs<DriveClient>> {
        let owner = std::fs::metadata(mount_point)?;
        Ok(LokalFs::new(
            Arc::clone(&self.downloads),
            Arc::new(DaemonHooks {
                keeper: Arc::clone(&self.keeper),
                uploader: self.uploader.clone(),
            }),
            FsOptions {
                gid: std::os::unix::fs::MetadataExt::gid(&owner),
                mount_point: mount_point.to_path_buf(),
                thumbnail_max_bytes,
                ttl: KERNEL_TTL,
                uid: std::os::unix::fs::MetadataExt::uid(&owner),
                writable,
            },
            Arc::clone(&self.store),
        ))
    }

    fn new(config: &Config, remote: Arc<DriveClient>, store: Arc<Mutex<Store>>) -> Result<Self> {
        let downloads = Arc::new(Downloads::new(
            config::cache_dir()?.join("blobs"),
            tokio::runtime::Handle::current(),
            config.cache_max_bytes()?,
            Arc::clone(&remote),
            Arc::clone(&store),
        )?);
        // The budget may have shrunk since the last run.
        if let Err(e) = downloads.evict(0) {
            tracing::warn!("cannot trim the cache: {e}");
        }
        let changed = Arc::new(Notify::new());
        follow_changes(&changed, &store);
        let keeper = Arc::new(PinKeeper::new(
            Arc::clone(&changed),
            PINNED_DOWNLOADS,
            Arc::clone(&downloads),
            Arc::clone(&store),
        ));
        let uploader = (!config.read_only).then(|| {
            Arc::new(Uploader::new(
                Arc::clone(&changed),
                UploaderConfig {
                    device: device_name(),
                    idle: UPLOAD_IDLE,
                    max_delete: config.safety.max_delete,
                },
                Arc::clone(&downloads),
                Arc::clone(&remote),
                Arc::clone(&store),
            ))
        });
        Ok(Self {
            changed,
            downloads,
            keeper,
            quota: Arc::default(),
            remote,
            store,
            sync: Arc::default(),
            uploader,
        })
    }

    /// Publishes the D-Bus interface (`org.lokaldrive.Daemon1`), and gives it for its signals.
    async fn serve(
        &self,
        bus: &zbus::Connection,
        mount_point: &Path,
        settings: Arc<settings::Live>,
    ) -> Result<InterfaceRef<Api>> {
        let api = Api {
            changed: Arc::clone(&self.changed),
            keeper: Arc::clone(&self.keeper),
            mount_point: mount_point.to_owned(),
            mounted: AtomicBool::new(false),
            quota: Arc::clone(&self.quota),
            remote: Arc::clone(&self.remote),
            settings,
            store: Arc::clone(&self.store),
            sync: Arc::clone(&self.sync),
            uploader: self.uploader.clone(),
        };
        let server = bus.object_server();
        server.at(dbus::OBJECT_PATH, api).await?;
        Ok(server.interface(dbus::OBJECT_PATH).await?)
    }

    /// The tasks that follow the changes: the D-Bus signals, the notifications and the tray.
    async fn spawn_followers(
        &self,
        api: InterfaceRef<Api>,
        bus: &zbus::Connection,
        mount_point: &Path,
    ) -> Vec<tokio::task::AbortHandle> {
        let (updated, _) = watch::channel(());
        vec![
            tokio::spawn(notify_loop(
                Arc::clone(&self.keeper),
                Notifier::new(bus).await,
                Arc::clone(&self.sync),
                updated.subscribe(),
                self.uploader.clone(),
            ))
            .abort_handle(),
            tokio::spawn(tray::run(tray::Sources {
                keeper: Arc::clone(&self.keeper),
                mount_point: mount_point.to_owned(),
                remote: Arc::clone(&self.remote),
                store: Arc::clone(&self.store),
                sync: Arc::clone(&self.sync),
                updated: updated.subscribe(),
                uploader: self.uploader.clone(),
            }))
            .abort_handle(),
            tokio::spawn(
                Events {
                    api,
                    changed: Arc::clone(&self.changed),
                    mount_point: mount_point.to_owned(),
                    online: self.remote.connectivity().subscribe(),
                    store: Arc::clone(&self.store),
                    updated,
                }
                .run(),
            )
            .abort_handle(),
        ]
    }
}

struct SyncLoop {
    changed: Arc<Notify>,
    full_resync_interval: Duration,
    invalidator: Invalidator<DriveClient>,
    keeper: Arc<PinKeeper<DriveClient>>,
    notifier: fuser::Notifier,
    /// Read before every wait: the preferences may change it.
    poll_interval_secs: Arc<AtomicU64>,
    quota: Arc<Mutex<Option<Quota>>>,
    remote: Arc<DriveClient>,
    state: Arc<Mutex<SyncState>>,
    store: Arc<Mutex<Store>>,
}

pub async fn run(client: DriveClient, mount_point: Option<PathBuf>) -> Result<()> {
    let config_path = config::config_dir()?.join("config.toml");
    let config = Config::load(&config_path)?;
    let mount_point = match mount_point {
        None => config.mount_point()?,
        Some(path) => path,
    };
    let full_resync_interval = config.full_resync_interval()?;
    let writable = !config.read_only;

    let bus = claim_bus_name().await?;
    // The mount table and the file managers give the real path: the checks and signals use it.
    let typed_mount_point = mount_point;
    let mount_point = config::real_path(&typed_mount_point);
    prepare_mount_point(&mount_point)?;
    let remote = Arc::new(client);
    let store = open_state(&remote).await?;
    let parts = Parts::new(&config, remote, store)?;
    // Changed live by the preferences.
    let poll_interval_secs = Arc::new(AtomicU64::new(config.poll_interval()?.as_secs()));
    let thumbnail_max_bytes = Arc::new(AtomicU64::new(config.thumbnail_max_bytes()?));
    let settings = Arc::new(settings::Live {
        config_path,
        downloads: Arc::clone(&parts.downloads),
        mount_point: typed_mount_point.clone(),
        poll_interval_secs: Arc::clone(&poll_interval_secs),
        thumbnail_max_bytes: Arc::clone(&thumbnail_max_bytes),
        uploader: parts.uploader.clone(),
        writable,
    });
    // Before the mount: the file managers can act on the folder as soon as they see it.
    let api = parts.serve(&bus, &mount_point, settings).await?;

    let fs = parts.filesystem(&mount_point, thumbnail_max_bytes, writable)?;
    let invalidator = fs.invalidator();
    let session = mount(fs, &mount_point, writable)?;
    let mounted = invalidator.clone();
    tokio::task::spawn_blocking(move || mounted.mounted()).await?;
    // A client that reads the status then sees the files.
    api.get().await.mounted.store(true, Ordering::Release);
    let notifier = session.notifier();
    systemd(&[
        sd_notify::NotifyState::Ready,
        sd_notify::NotifyState::Status(&format!("mounted at {}", mount_point.display())),
    ]);
    let notifier_for_eject = Notifier::new(&bus).await;
    // Stopped with the daemon. The uploader's pending changes are in the local state: they
    // are sent at the next start.
    let mut tasks = parts.spawn_followers(api, &bus, &mount_point).await;
    tasks.push(tokio::spawn(Arc::clone(&parts.keeper).run()).abort_handle());
    tasks.extend(spawn_watchdog().map(|task| task.abort_handle()));
    tasks.extend(
        parts
            .uploader
            .as_ref()
            .map(|uploader| spawn_uploader(invalidator.clone(), notifier.clone(), uploader)),
    );
    let replay = invalidator.clone();
    // In its own task so that a long full resync never delays shutdown.
    let sync_task = tokio::spawn(sync_loop(SyncLoop {
        changed: parts.changed,
        full_resync_interval,
        invalidator,
        keeper: parts.keeper,
        notifier,
        poll_interval_secs,
        quota: parts.quota,
        remote: parts.remote,
        state: parts.sync,
        store: parts.store,
    }));
    let mut terminate = signal(SignalKind::terminate())?;
    let mut ended = None;
    let ejected = tokio::select! {
        _ = tokio::signal::ctrl_c() => false,
        _ = terminate.recv() => false,
        () = wait_for_unmount(mount_point.clone()) => true,
        result = sync_task => {
            ended = Some(result);
            false
        }
    };

    systemd(&[sd_notify::NotifyState::Stopping]);
    for task in &tasks {
        task.abort();
    }
    // An abort does not stop a replay that runs, and the replay keeps the mount busy.
    tokio::task::spawn_blocking(move || replay.stop()).await?;
    // The loop only ends on an internal failure.
    if let Some(result) = ended {
        result??;
    }
    if ejected {
        // Unmounted from outside (the file manager's eject button): stop for good, with
        // success, so that systemd does not mount it again behind the user's back.
        println!(
            "{} was unmounted from outside: stopping.",
            mount_point.display()
        );
        notifier_for_eject.ejected().await;
        drop(bus);
        tokio::task::spawn_blocking(move || session.join()).await??;
        return Ok(());
    }
    drop(bus);
    unmount(&mount_point, session).await
}

/// The mount option and the word for writing or not.
fn access(writable: bool) -> (fuser::MountOption, &'static str) {
    if writable {
        return (fuser::MountOption::RW, "read-write");
    }
    (fuser::MountOption::RO, "read-only")
}

async fn apply(
    invalidator: &Invalidator<DriveClient>,
    keeper: &PinKeeper<DriveClient>,
    notifier: &fuser::Notifier,
    outcome: ApplyOutcome,
) -> Result<()> {
    if outcome == ApplyOutcome::default() {
        return Ok(());
    }
    tracing::info!(
        count = outcome.invalidations.len(),
        "remote changes applied"
    );
    let invalidator = invalidator.clone();
    let notifier = notifier.clone();
    // Kernel notifications are blocking writes to /dev/fuse.
    tokio::task::spawn_blocking(move || invalidator.apply(&notifier, &outcome)).await?;
    // New or edited files may be in pinned folders.
    keeper.wake();
    Ok(())
}

/// Claims the daemon's bus name, first: a second daemon must fail before touching anything.
/// Exclusive ownership, without stealing it from a running daemon.
async fn claim_bus_name() -> Result<zbus::Connection> {
    let bus = zbus::Connection::session()
        .await
        .context("cannot reach the D-Bus session bus")?;
    match bus
        .request_name_with_flags(dbus::BUS_NAME, RequestNameFlags::DO_NOT_QUEUE)
        .await
    {
        Ok(RequestNameReply::PrimaryOwner | RequestNameReply::AlreadyOwner) => Ok(bus),
        Ok(_) | Err(zbus::Error::NameTaken) => {
            bail!("Lokal Drive is already running (see `lokaldrive status`)")
        }
        Err(e) => Err(e).context("cannot register on the D-Bus session bus"),
    }
}

fn clear_stale_mount(path: &Path) -> Result<()> {
    tracing::warn!("clearing a stale mount at {}", path.display());
    // Unmount, lazily (fusermount3 has no long options).
    let status = std::process::Command::new("fusermount3")
        .args(["-u", "-z"])
        .arg(path)
        .status()
        .context("cannot run fusermount3 (is the fuse3 package installed?)")?;
    if !status.success() {
        bail!("cannot clear the stale mount at {}", path.display());
    }
    Ok(())
}

/// A full resync when it is due, else a poll of the changes. A failed resync is followed
/// by a poll in the same cycle, and is not tried again before `FULL_RESYNC_RETRY`.
async fn fetch_changes(
    ctx: &SyncLoop,
    due: bool,
    resync_failed_at: &mut Option<Instant>,
) -> Result<ApplyOutcome, SyncError> {
    if !due {
        return poll_changes(&*ctx.remote, &ctx.store).await;
    }
    tracing::info!("full resync");
    match full_resync(&*ctx.remote, &ctx.store).await {
        Err(e) => {
            tracing::warn!("full resync failed, the changes are polled; next try in an hour: {e}");
            *resync_failed_at = Some(Instant::now());
            poll_changes(&*ctx.remote, &ctx.store).await
        }
        Ok(outcome) => {
            *resync_failed_at = None;
            Ok(outcome)
        }
    }
}

/// Lists the whole Drive: minutes on a large one, so systemd's start timeout is pushed back
/// meanwhile.
async fn first_listing(remote: &DriveClient, store: &Mutex<Store>) -> Result<()> {
    println!("First start: listing My Drive (this can take a while)…");
    let started = std::time::Instant::now();
    let keepalive = tokio::spawn(async move {
        let mut ticker = tokio::time::interval(Duration::from_secs(30));
        loop {
            ticker.tick().await;
            let status = format!(
                "first start: listing My Drive ({}s)",
                started.elapsed().as_secs()
            );
            systemd(&[
                sd_notify::NotifyState::ExtendTimeoutUsec(90_000_000),
                sd_notify::NotifyState::Status(&status),
            ]);
        }
    });
    let listed = initial_sync(remote, store).await;
    keepalive.abort();
    Ok(listed?)
}

/// Sends the writes of `store` to the events task, from now on.
fn follow_changes(changed: &Arc<Notify>, store: &Mutex<Store>) {
    let mut store = store.lock().unwrap_or_else(PoisonError::into_inner);
    // The first listing comes before the mount: no client shows these files.
    store.take_changed();
    store.notify_changes(Arc::clone(changed));
}

/// Whether a full resync is due: the last one is older than `interval`, or there is none.
/// A failed resync waits `FULL_RESYNC_RETRY`. A clock that went back does not start a resync.
fn full_resync_due(
    failed_ago: Option<Duration>,
    interval: Duration,
    last: Option<SystemTime>,
    now: SystemTime,
) -> bool {
    if failed_ago.is_some_and(|ago| ago < FULL_RESYNC_RETRY) {
        return false;
    }
    last.is_none_or(|last| now.duration_since(last).is_ok_and(|age| age >= interval))
}

/// Whether `mountinfo` lists `path` as a FUSE mount point.
fn is_mounted(mountinfo: &str, path: &Path) -> bool {
    mount_type(mountinfo, path).is_some_and(|t| t.starts_with("fuse"))
}

/// Whether `path` is still a Lokal Drive mount. The caller holds the D-Bus name, so a dead daemon
/// left it. The mount table decides: the root can still answer `stat` from the kernel cache.
fn left_by_dead_daemon(mountinfo: &str, path: &Path) -> bool {
    mount_type(mountinfo, path) == Some(LOKALDRIVE_FS_TYPE)
}

/// Whether a sync error means Google revoked the login (expired in Testing mode, or removed).
/// The state of the network in the systemd status. An error answer of Drive is not offline.
fn link_status(online: bool) -> &'static str {
    if online {
        return "online";
    }
    "offline"
}

fn login_expired(error: &str) -> bool {
    error.contains("invalid_grant")
}

/// Mounts `fs` at `mount_point`, served by its own threads.
fn mount(
    fs: impl fuser::Filesystem + 'static,
    mount_point: &Path,
    writable: bool,
) -> Result<fuser::BackgroundSession> {
    let mut fuse_config = fuser::Config::default();
    fuse_config.mount_options.extend([
        fuser::MountOption::FSName("lokaldrive".to_owned()),
        fuser::MountOption::Subtype("lokaldrive".to_owned()),
        access(writable).0,
        fuser::MountOption::NoAtime,
        fuser::MountOption::NoDev,
        fuser::MountOption::NoSuid,
        fuser::MountOption::DefaultPermissions,
    ]);
    fuse_config.n_threads = Some(FUSE_THREADS);
    let session = fuser::spawn_mount(fs, mount_point, &fuse_config)
        .with_context(|| format!("cannot mount {}", mount_point.display()))?;
    println!(
        "My Drive is mounted {} at {} (Ctrl+C to unmount).",
        access(writable).1,
        mount_point.display()
    );
    Ok(session)
}

/// The filesystem type mounted at `path`, per `mountinfo` (the last mount wins).
fn mount_type<'a>(mountinfo: &'a str, path: &Path) -> Option<&'a str> {
    mountinfo
        .lines()
        .rev()
        .filter(|line| {
            line.split(' ')
                .nth(4)
                .is_some_and(|point| Path::new(&unescape_mountinfo(point)) == path)
        })
        .find_map(|line| line.split(" - ").nth(1)?.split(' ').next())
}

/// Shows desktop notifications when something needs the user's attention.
async fn notify_loop(
    keeper: Arc<PinKeeper<DriveClient>>,
    notifier: Notifier,
    sync: Arc<Mutex<SyncState>>,
    mut updated: watch::Receiver<()>,
    uploader: Option<Arc<Uploader<DriveClient>>>,
) {
    let watch = async {
        let mut before = Snapshot::default();
        while updated.changed().await.is_ok() {
            let uploads = uploader.as_ref().map_or_default(|u| u.report());
            let now = Snapshot {
                conflicts: uploads.conflicts,
                deletions_paused: uploads.deletions_paused,
                login_expired: sync
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .last_error
                    .as_deref()
                    .is_some_and(login_expired),
                pin_failures: keeper.report().failures.len(),
                upload_failures: uploads.failures.len(),
            };
            notifier.report(&before, &now).await;
            before = now;
        }
    };
    tokio::join!(notifier.handle_actions(), watch);
}

/// The byte of a `\ooo` escape starting at `i`, if there is one.
fn octal_escape(field: &str, i: usize) -> Option<u8> {
    let bytes = field.as_bytes();
    if bytes[i] != b'\\' || i + 3 >= bytes.len() {
        return None;
    }
    u8::from_str_radix(field.get(i + 1..i + 4)?, 8).ok()
}

/// The local state of the Drive, listed in full at the first start.
async fn open_state(remote: &DriveClient) -> Result<Arc<Mutex<Store>>> {
    let data_dir = config::data_dir()?;
    lokaldrive_core::create_private_dir(&data_dir)?;
    let store = Store::open(&data_dir.join("state.db")).context("cannot open the local state")?;
    let store = Arc::new(Mutex::new(store));
    let initialised = store
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .is_initialised()?;
    if !initialised {
        first_listing(remote, &store).await?;
    }
    let count = store
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .attached_count()?;
    println!("{count} items known.");
    Ok(store)
}

/// Creates the mount point, clears a stale mount left by a crash, and refuses to hide files.
fn prepare_mount_point(path: &Path) -> Result<()> {
    let table = std::fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
    if left_by_dead_daemon(&table, path) {
        clear_stale_mount(path)?;
    }
    match std::fs::metadata(path) {
        // Another FUSE filesystem that died there (an old rclone mount, say).
        Err(e) if e.raw_os_error() == Some(ENOTCONN) => clear_stale_mount(path)?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            std::fs::create_dir_all(path)?;
            return Ok(());
        }
        Err(e) => return Err(e).with_context(|| format!("cannot access {}", path.display())),
        Ok(meta) if !meta.is_dir() => bail!("{} is not a directory", path.display()),
        Ok(_) => {}
    }
    let mut entries =
        std::fs::read_dir(path).with_context(|| format!("cannot list {}", path.display()))?;
    if entries.next().is_some() {
        bail!(
            "{} is not empty: refusing to hide its content under the mount",
            path.display()
        );
    }
    Ok(())
}

/// Keeps the result of a poll for the status. `Connectivity` logs the changes of the network.
fn record(result: &Result<ApplyOutcome, SyncError>, state: &Mutex<SyncState>) {
    let mut state = state.lock().unwrap_or_else(PoisonError::into_inner);
    if let Err(e) = result {
        record_failure(e, &mut state);
        return;
    }
    state.last_sync = Some(SystemTime::now());
    state.last_error = None;
}

/// Each failure is logged once until it changes: an offline laptop or a revoked login fails at
/// every poll, and must not flood the log.
fn record_failure(error: &SyncError, state: &mut SyncState) {
    let message = error.to_string();
    if state.last_error.as_deref() == Some(message.as_str()) {
        return;
    }
    if error.is_transient() {
        tracing::warn!("sync failed, will retry: {message}");
    }
    if !error.is_transient() {
        tracing::error!("sync failed: {message}");
    }
    state.last_error = Some(message);
}

/// Sends the local changes to Drive until the daemon stops.
fn spawn_uploader(
    invalidator: Invalidator<DriveClient>,
    notifier: fuser::Notifier,
    uploader: &Arc<Uploader<DriveClient>>,
) -> tokio::task::AbortHandle {
    tokio::spawn(Arc::clone(uploader).run(
        // Conflict copies renamed local files: the kernel must forget the old names.
        // The replay waits for FUSE: it must not block a worker of the runtime.
        move |outcome| {
            let invalidator = invalidator.clone();
            let notifier = notifier.clone();
            tokio::task::spawn_blocking(move || invalidator.apply(&notifier, &outcome));
        },
    ))
    .abort_handle()
}

/// Pings systemd's watchdog from the async runtime, when enabled: a stuck runtime gets the
/// daemon restarted.
fn spawn_watchdog() -> Option<tokio::task::JoinHandle<()>> {
    sd_notify::watchdog_enabled().map(|period| {
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(period / 2);
            loop {
                ticker.tick().await;
                systemd(&[sd_notify::NotifyState::Watchdog]);
            }
        })
    })
}

/// Polls the change log, with a complete listing when one is due.
async fn sync_loop(ctx: SyncLoop) -> Result<()> {
    let mut polls = 0u32;
    let mut resync_failed_at: Option<Instant> = None;
    loop {
        if polls > 0 {
            wait_for_next_poll(&ctx).await;
        }
        if polls.is_multiple_of(QUOTA_EVERY) {
            match ctx.remote.quota().await {
                Err(e) => tracing::debug!("cannot read the quota: {e}"),
                Ok(quota) => {
                    *ctx.quota.lock().unwrap_or_else(PoisonError::into_inner) = Some(quota);
                    ctx.invalidator.set_quota(quota);
                    ctx.changed.notify_one();
                }
            }
        }
        polls = polls.wrapping_add(1);
        let last = ctx
            .store
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .last_full_sync()?;
        let due = full_resync_due(
            resync_failed_at.map(|at| at.elapsed()),
            ctx.full_resync_interval,
            last,
            SystemTime::now(),
        );
        let result = fetch_changes(&ctx, due, &mut resync_failed_at).await;
        let online = ctx.remote.connectivity().is_online();
        record(&result, &ctx.state);
        ctx.changed.notify_one();
        let pending = ctx
            .store
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pending_stats()?;
        let waiting = pending.folders + pending.uploads + pending.renames + pending.deletions;
        let link = link_status(online);
        systemd(&[sd_notify::NotifyState::Status(&format!(
            "{link}, {waiting} local changes to send"
        ))]);
        if let Ok(outcome) = result {
            apply(&ctx.invalidator, &ctx.keeper, &ctx.notifier, outcome).await?;
        }
    }
}

/// Tells systemd about the daemon's state; a no-op outside systemd.
fn systemd(states: &[sd_notify::NotifyState<'_>]) {
    if let Err(e) = sd_notify::notify(states) {
        tracing::debug!("cannot notify systemd: {e}");
    }
}

/// Undoes the octal escapes of `/proc/self/mountinfo` (`\040` for a space…).
fn unescape_mountinfo(field: &str) -> String {
    let bytes = field.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if let Some(code) = octal_escape(field, i) {
            out.push(code);
            i += 4;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Unmounts at the end of a normal stop; files still open are detached.
async fn unmount(mount_point: &Path, session: fuser::BackgroundSession) -> Result<()> {
    println!("Unmounting…");
    let unmounted = tokio::task::spawn_blocking(move || lokaldrive_fs::unmount(session))
        .await?
        .with_context(|| format!("cannot unmount {}", mount_point.display()))?;
    if unmounted == lokaldrive_fs::Unmounted::Detached {
        tracing::warn!(
            "files were still open in {}: detached, they stop working now",
            mount_point.display()
        );
    }
    Ok(())
}

/// Waits for the interval of the preferences while Drive answers. Offline: `OFFLINE_PROBE`.
async fn wait_for_next_poll(ctx: &SyncLoop) {
    let connectivity = ctx.remote.connectivity();
    if !connectivity.is_online() {
        tokio::time::sleep(OFFLINE_PROBE).await;
        return;
    }
    let interval = Duration::from_secs(ctx.poll_interval_secs.load(Ordering::Relaxed));
    tokio::select! {
        () = tokio::time::sleep(interval) => {}
        // A request elsewhere found Drive out of reach: probe from now on.
        () = connectivity.offline() => {}
    }
}

/// Returns once `mount_point` is no longer mounted (checked every 2 seconds).
async fn wait_for_unmount(mount_point: PathBuf) {
    let mut ticker = tokio::time::interval(Duration::from_secs(2));
    loop {
        ticker.tick().await;
        match std::fs::read_to_string("/proc/self/mountinfo") {
            Ok(table) if !is_mounted(&table, &mount_point) => return,
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_full_resync_waits_before_the_next_try() {
        let day = Duration::from_hours(24);
        let now = SystemTime::now();
        let old = now - 2 * day;
        assert!(full_resync_due(None, day, None, now), "never done");
        assert!(!full_resync_due(None, day, Some(now), now), "just done");
        assert!(
            full_resync_due(None, day, Some(old), now),
            "older than the interval"
        );
        let ten_minutes = Duration::from_secs(600);
        assert!(
            !full_resync_due(Some(ten_minutes), day, Some(old), now),
            "failed just now"
        );
        assert!(full_resync_due(
            Some(2 * FULL_RESYNC_RETRY),
            day,
            Some(old),
            now
        ));
        assert!(
            !full_resync_due(None, day, Some(now + day), now),
            "clock went back"
        );
    }

    #[test]
    fn a_lokaldrive_mount_left_behind_is_recognised_whatever_its_root_says() {
        let table = "36 25 0:32 / /home/u/GoogleDrive rw - fuse.lokaldrive lokaldrive rw\n\
                     37 25 0:33 / /home/u/rclone rw - fuse.rclone remote: rw\n\
                     38 25 0:34 / /home/u/Disk rw - ext4 /dev/sda1 rw\n";
        assert!(left_by_dead_daemon(table, Path::new("/home/u/GoogleDrive")));
        assert!(
            !left_by_dead_daemon(table, Path::new("/home/u/rclone")),
            "another program's mount is left alone"
        );
        assert!(!left_by_dead_daemon(table, Path::new("/home/u/Disk")));
        assert!(!left_by_dead_daemon(table, Path::new("/home/u/Empty")));
        // Mounted over by something else afterwards: the last mount is the visible one.
        let covered = format!("{table}39 36 0:35 / /home/u/GoogleDrive rw - ext4 /dev/sdb1 rw\n");
        assert!(!left_by_dead_daemon(
            &covered,
            Path::new("/home/u/GoogleDrive")
        ));
    }

    #[test]
    fn an_error_answer_of_drive_is_not_offline_in_the_status() {
        assert_eq!(link_status(true), "online");
        assert_eq!(link_status(false), "offline");
    }

    #[test]
    fn mount_point_is_created_and_must_be_empty() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("a/b");
        prepare_mount_point(&target).unwrap();
        assert!(target.is_dir());
        prepare_mount_point(&target).unwrap();

        std::fs::write(target.join("file"), b"x").unwrap();
        let err = prepare_mount_point(&target).unwrap_err();
        assert!(err.to_string().contains("not empty"));

        let file = dir.path().join("plain");
        std::fs::write(&file, b"x").unwrap();
        assert!(prepare_mount_point(&file).is_err());
    }

    #[test]
    fn mountinfo_is_parsed() {
        let table = "36 25 0:32 / /home/u/Google\\040Drive rw,nosuid shared:1 - fuse.lokaldrive \
                     lokaldrive rw,user_id=1000\n\
                     37 25 0:33 / /home/u/other rw shared:2 - ext4 /dev/sda1 rw\n";
        assert!(is_mounted(table, Path::new("/home/u/Google Drive")));
        assert!(
            !is_mounted(table, Path::new("/home/u/other")),
            "not a FUSE mount"
        );
        assert!(!is_mounted(table, Path::new("/home/u/GoogleDrive")));
        assert_eq!(unescape_mountinfo("a\\040b\\134c"), "a b\\c");
    }

    #[test]
    fn the_first_listing_is_not_sent_to_the_clients() {
        use lokaldrive_core::Pin;
        use lokaldrive_core::remote::FOLDER_MIME;
        use lokaldrive_core::testing::{ROOT_ID, item};

        let mut store = Store::open_in_memory().unwrap();
        let items = vec![item("d", FOLDER_MIME, "Docs", ROOT_ID, 1)];
        store.load_initial("t0", items, ROOT_ID).unwrap();
        let store = Mutex::new(store);
        let changed = Arc::new(Notify::new());
        follow_changes(&changed, &store);
        let mut store = store.into_inner().unwrap();
        assert_eq!(store.take_changed(), [0u64; 0], "before the mount");

        let folder = store.get_by_file_id("d").unwrap().unwrap().inode;
        store.set_pin(folder, Pin::Pinned).unwrap();
        assert_eq!(store.take_changed(), [folder]);
        assert!(
            futures_util::FutureExt::now_or_never(changed.notified()).is_some(),
            "a write after it wakes the events task"
        );
    }
}
