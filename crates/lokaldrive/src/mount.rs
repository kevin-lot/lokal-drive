//! `lokaldrive mount`: the daemon.

use std::fs;
use std::fs::File;
use std::fs::TryLockError;
use std::io;
use std::io::ErrorKind;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use lokaldrive_api::BUS_NAME;
use lokaldrive_api::OBJECT_PATH;
use lokaldrive_api::RestartCause;
use lokaldrive_api::Status;
use lokaldrive_core::api::Quota;
use lokaldrive_core::api::RemoteDrive as _;
use lokaldrive_core::cache::Downloads;
use lokaldrive_core::pins::PinError;
use lokaldrive_core::pins::PinKeeper;
use lokaldrive_core::store::Store;
use lokaldrive_core::store::failure::StateError;
use lokaldrive_core::store::locked;
use lokaldrive_core::store::values::Inode;
use lokaldrive_core::store::values::Pin;
use lokaldrive_core::sync::PullError;
use lokaldrive_core::sync::initial_load;
use lokaldrive_core::upload::Uploader;
use lokaldrive_core::upload::UploaderConfig;
use lokaldrive_core::upload::device_name;
use lokaldrive_exit::OrError as _;
use lokaldrive_exit::OrNone as _;
use lokaldrive_fs::filesystem::FsOptions;
use lokaldrive_fs::filesystem::Hooks;
use lokaldrive_fs::filesystem::Invalidator;
use lokaldrive_fs::filesystem::LokalFs;
use lokaldrive_fs::filesystem::Owner;
use lokaldrive_fs::unmount;
use lokaldrive_fs::unmount::Unmounted;
use lokaldrive_gdrive::files::DriveClient;
use lokaldrive_paths::MountPoint;
use tokio::runtime::Handle;
use tokio::signal::unix::Signal;
use tokio::signal::unix::SignalKind;
use tokio::signal::unix::signal;
use tokio::sync::Notify;
use tokio::sync::watch;
use tokio::task;
use tokio::task::JoinError;
use tokio::time;
use zbus::fdo::RequestNameFlags;
use zbus::fdo::RequestNameReply;
use zbus::object_server::InterfaceRef;

use crate::config;
use crate::config::Config;
use crate::config::ConfigError;
use crate::console;
use crate::dbus::Api;
use crate::dbus::SyncState;
use crate::events::Events;
use crate::events::StatusSignal;
use crate::folder::Eject;
use crate::folder::Folder;
use crate::folder::Settled;
use crate::install::InstallError;
use crate::notify::Desktop;
use crate::notify::Notifications;
use crate::poll;
use crate::poll::Poll;
use crate::settings;
use crate::systemd;
use crate::systemd::ServiceText;
use crate::systemd::Watchdog;
use crate::tasks::Restart;
use crate::tasks::Stop;
use crate::tasks::Task;
use crate::tasks::Tasks;
use crate::tray::TrayIcon;
use crate::upgrade;
use crate::upgrade::Program;
use crate::upgrade::Timing;
use crate::upgrade::Upgrade;

const ENOTCONN: i32 = 107;
/// Long kernel cache lifetime: remote changes are invalidated explicitly.
const KERNEL_TTL: Duration = Duration::from_secs(3600);
/// The type of Lokal Drive's mounts in `/proc/self/mountinfo` (FUSE, subtype `lokaldrive`).
const LOKALDRIVE_FS_TYPE: &str = "fuse.lokaldrive";
const PINNED_DOWNLOADS: usize = 4;
/// A file is uploaded once it has not been written for this long.
const UPLOAD_IDLE: Duration = Duration::from_secs(2);

/// Why the daemon cannot start, or stops.
#[derive(Debug, thiserror::Error)]
pub(crate) enum MountError {
    #[error("Lokal Drive is already running (see `lokaldrive status`)")]
    AlreadyRunning,
    /// The session bus closed while the daemon ran.
    #[error("the D-Bus session bus closed")]
    BusClosed,
    #[error("cannot open the cache: {0}")]
    CacheFolder(#[source] io::Error),
    #[error(transparent)]
    Config(#[from] ConfigError),
    /// A task of the daemon panicked.
    #[error("internal error: the task {0} stopped")]
    Crashed(&'static str),
    #[error("cannot create {path}: {source}")]
    CreateFolder { path: MountPoint, source: io::Error },
    #[error("cannot run fusermount3 (is the fuse3 package installed?): {0}")]
    Fusermount(#[source] io::Error),
    #[error("cannot access {path}: {source}")]
    Inspect { path: MountPoint, source: io::Error },
    #[error(transparent)]
    Install(#[from] InstallError),
    #[error("cannot list {path}: {source}")]
    List { path: MountPoint, source: io::Error },
    /// The first listing of My Drive failed.
    #[error("{0}")]
    Listing(#[source] PullError),
    #[error("cannot lock the local state: {0}")]
    Lock(#[source] io::Error),
    #[error("cannot mount {path}: {source}")]
    Mount { path: MountPoint, source: io::Error },
    #[error("cannot reach the D-Bus session bus: {0}")]
    NoSessionBus(#[source] zbus::Error),
    #[error("{0} is not a directory")]
    NotDirectory(MountPoint),
    #[error("{0} is not empty: refusing to hide its content under the mount")]
    NotEmpty(MountPoint),
    #[error("cannot open the local state: {0}")]
    OpenState(#[source] StateError),
    #[error("cannot publish the D-Bus interface: {0}")]
    Publish(#[source] zbus::Error),
    #[error("cannot register on the D-Bus session bus: {0}")]
    Register(#[source] zbus::Error),
    /// The threads of the mount stopped with an error.
    #[error("the mount failed: {0}")]
    Session(#[source] io::Error),
    #[error("cannot listen for the stop signal: {0}")]
    Signal(#[source] io::Error),
    #[error("cannot clear the stale mount at {0}")]
    StaleMount(MountPoint),
    #[error(transparent)]
    Store(#[from] StateError),
    /// A task of the runtime panicked.
    #[error("internal error: {0}")]
    Task(#[source] JoinError),
    #[error("cannot unmount {path}: {source}")]
    Unmount { path: MountPoint, source: io::Error },
}

impl MountError {
    /// Whether only the user can correct the failure: a new start gives the same one.
    pub(crate) const fn is_permanent(&self) -> bool {
        return matches!(
            self,
            Self::Config(_) | Self::NotDirectory(_) | Self::NotEmpty(_)
        );
    }
}

/// Writing or not: the mount option, and the word for the user.
struct Access {
    option: fuser::MountOption,
    word: &'static str,
}

/// Waits for the end of the session bus.
struct BusEnd {
    bus: zbus::Connection,
}

impl Task for BusEnd {
    fn name(&self) -> &'static str {
        return "bus";
    }

    async fn run(self) -> Option<Stop> {
        self.bus.closed().await;
        tracing::error!("the session bus closed: restarting when nothing uses the folder");
        return Some(Stop::Restart(Restart::BusClosed));
    }
}

/// The daemon side of the filesystem's requests.
struct DaemonHooks {
    keeper: Arc<PinKeeper<DriveClient>>,
    uploader: Option<Arc<Uploader<DriveClient>>>,
}

impl Hooks for DaemonHooks {
    fn closed_for_writing(&self) {
        self.keeper.wake();
    }

    fn local_change(&self) {
        match &self.uploader {
            None => {}
            Some(uploader) => {
                uploader.wake();
            }
        }
    }

    fn set_pin(
        &self,
        inode: Inode,
        pin: Pin,
    ) -> Result<(), PinError> {
        return self.keeper.set_pin(inode, pin);
    }
}

/// The first byte of a field, and what follows it.
struct DecodedByte<'field> {
    byte: u8,
    rest: &'field [u8],
}

/// A mounted folder, and what its daemon needs to run.
struct Mounted {
    api: InterfaceRef<Api>,
    /// Holds the bus name: a second daemon cannot start.
    bus: zbus::Connection,
    full_resync_interval: Duration,
    invalidator: Invalidator<DriveClient>,
    mount_point: MountPoint,
    parts: Parts,
    poll_interval_secs: Arc<AtomicU64>,
    session: fuser::BackgroundSession,
    stop: StopSignals,
}

impl Mounted {
    /// Starts the tasks of the daemon, and gives what stays for the stop.
    async fn start(
        self,
        tasks: &mut Tasks,
    ) -> Served {
        let Self {
            api,
            bus,
            full_resync_interval,
            invalidator,
            mount_point,
            parts,
            poll_interval_secs,
            session,
            stop,
        } = self;
        let notifier = session.notifier();
        let (status, _) = watch::channel(Arc::<Status>::default());
        tasks.start(stop);
        tasks.start(BusEnd { bus: bus.clone() });
        match Watchdog::new() {
            None => {}
            Some(watchdog) => tasks.start(watchdog),
        }
        tasks.start(Notifications::new(
            Desktop::new(&bus).await,
            status.subscribe(),
        ));
        tasks.start(ServiceText {
            status: status.subscribe(),
        });
        tasks.start(StatusSignal {
            api: api.clone(),
            status: status.subscribe(),
        });
        tasks.start(TrayIcon {
            mount_point: mount_point.clone(),
            status: status.subscribe(),
        });
        tasks.start(Events {
            api,
            changed: Arc::clone(&parts.changed),
            mount_point: mount_point.clone(),
            online: parts.remote.connectivity().subscribe(),
            status,
            store: Arc::clone(&parts.store),
        });
        tasks.start(Arc::clone(&parts.keeper));
        match &parts.uploader {
            None => {}
            Some(uploader) => tasks.start(Uploads {
                invalidator: invalidator.clone(),
                notifier: notifier.clone(),
                uploader: Arc::clone(uploader),
            }),
        }
        tasks.start(poll::Quota {
            changed: Arc::clone(&parts.changed),
            invalidator: invalidator.clone(),
            poll_interval_secs: Arc::clone(&poll_interval_secs),
            remote: Arc::clone(&parts.remote),
            value: parts.quota,
        });
        tasks.start(Poll {
            changed: parts.changed,
            full_resync_interval,
            interval_secs: poll_interval_secs,
            invalidator,
            keeper: parts.keeper,
            notifier,
            remote: parts.remote,
            state: parts.sync,
            store: parts.store,
            uploader: parts.uploader,
        });
        return Served {
            bus,
            mount_point,
            session,
        };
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
    /// A restart waits for too long: the user must know.
    restart_waits: Arc<Mutex<Option<RestartCause>>>,
    store: Arc<Mutex<Store>>,
    sync: Arc<Mutex<SyncState>>,
    /// `None` when mounted read-only.
    uploader: Option<Arc<Uploader<DriveClient>>>,
}

impl Parts {
    /// The filesystem to mount at `mount_point`, owned by the folder's owner.
    fn filesystem(
        &self,
        mount_point: &MountPoint,
        thumbnail_max_bytes: Arc<AtomicU64>,
        writable: bool,
    ) -> Result<LokalFs<DriveClient>, MountError> {
        let owner = fs::metadata(mount_point.as_path())
            .map_err(|source| {
                return MountError::Inspect {
                    path: mount_point.clone(),
                    source,
                };
            })
            .or_error()?;
        return Ok(LokalFs::new(
            Arc::clone(&self.downloads),
            Arc::new(DaemonHooks {
                keeper: Arc::clone(&self.keeper),
                uploader: self.uploader.clone(),
            }),
            FsOptions {
                mount_point: mount_point.clone(),
                owner: Owner::of(&owner),
                thumbnail_max_bytes,
                ttl: KERNEL_TTL,
                writable,
            },
            Arc::clone(&self.store),
        ));
    }

    fn new(
        config: &Config,
        remote: Arc<DriveClient>,
        store: Arc<Mutex<Store>>,
    ) -> Result<Self, MountError> {
        let cache_dir = config::cache_dir().or_error()?;
        let cache_max_bytes = config.cache_max_bytes().or_error()?;
        let cache = Downloads::new(
            cache_dir.join("blobs"),
            Handle::current(),
            cache_max_bytes,
            Arc::clone(&remote),
            Arc::clone(&store),
        )
        .map_err(MountError::CacheFolder)
        .or_error()?;
        let downloads = Arc::new(cache);
        // The budget may have shrunk since the last run.
        match downloads.evict() {
            Err(error) => {
                tracing::warn!("cannot trim the cache: {error}");
            }
            Ok(()) => {}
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
            return Arc::new(Uploader::new(
                Arc::clone(&changed),
                UploaderConfig {
                    device: device_name(),
                    idle: UPLOAD_IDLE,
                    max_delete: config.safety.max_delete,
                },
                Arc::clone(&downloads),
                Arc::clone(&remote),
                Arc::clone(&store),
            ));
        });
        return Ok(Self {
            changed,
            downloads,
            keeper,
            quota: Arc::default(),
            remote,
            restart_waits: Arc::default(),
            store,
            sync: Arc::default(),
            uploader,
        });
    }

    /// Publishes the D-Bus interface (`Api`), and gives it for its signals.
    async fn serve(
        &self,
        bus: &zbus::Connection,
        mount_point: &MountPoint,
        settings: Arc<settings::Live>,
    ) -> Result<InterfaceRef<Api>, MountError> {
        let api = Api {
            changed: Arc::clone(&self.changed),
            keeper: Arc::clone(&self.keeper),
            mount_point: mount_point.clone(),
            mounted: AtomicBool::new(false),
            quota: Arc::clone(&self.quota),
            remote: Arc::clone(&self.remote),
            restart_waits: Arc::clone(&self.restart_waits),
            settings,
            store: Arc::clone(&self.store),
            sync: Arc::clone(&self.sync),
            uploader: self.uploader.clone(),
        };
        let server = bus.object_server();
        server
            .at(OBJECT_PATH, api)
            .await
            .map_err(MountError::Publish)
            .or_error()?;
        return server.interface(OBJECT_PATH).await.map_err(MountError::Publish);
    }
}

/// What the stop of the daemon needs, once the tasks have the rest.
struct Served {
    bus: zbus::Connection,
    mount_point: MountPoint,
    session: fuser::BackgroundSession,
}

/// Ctrl+C and the stop of systemd. The signals are kept from `new`, also before `received`.
struct StopSignals {
    interrupt: Signal,
    terminate: Signal,
}

impl StopSignals {
    fn new() -> Result<Self, MountError> {
        let interrupt = signal(SignalKind::interrupt()).map_err(MountError::Signal).or_error()?;
        let terminate = signal(SignalKind::terminate()).map_err(MountError::Signal).or_error()?;
        return Ok(Self { interrupt, terminate });
    }

    async fn received(&mut self) {
        tokio::select! {
            _ = self.interrupt.recv() => {}
            _ = self.terminate.recv() => {}
        }
    }
}

impl Task for StopSignals {
    fn name(&self) -> &'static str {
        return "signals";
    }

    async fn run(mut self) -> Option<Stop> {
        self.received().await;
        return Some(Stop::Signal);
    }
}

/// Sends the local changes to Drive.
struct Uploads {
    invalidator: Invalidator<DriveClient>,
    notifier: fuser::Notifier,
    uploader: Arc<Uploader<DriveClient>>,
}

impl Task for Uploads {
    fn name(&self) -> &'static str {
        return "uploader";
    }

    async fn run(self) -> Option<Stop> {
        let Self {
            invalidator,
            notifier,
            uploader,
        } = self;
        uploader
            .run(
                // Conflict copies renamed local files: the kernel must forget the old names.
                // The replay waits for FUSE: it must not block a worker of the runtime.
                move |outcome| {
                    let invalidator = invalidator.clone();
                    let notifier = notifier.clone();
                    task::spawn_blocking(move || invalidator.apply(&notifier, &outcome));
                },
            )
            .await;
    }
}

impl Task for Arc<PinKeeper<DriveClient>> {
    fn name(&self) -> &'static str {
        return "keeper";
    }

    async fn run(self) -> Option<Stop> {
        PinKeeper::run(self).await;
    }
}

/// Whether `mountinfo` lists `path` as a FUSE mount point.
pub(crate) fn is_mounted(
    mountinfo: &str,
    path: &MountPoint,
) -> bool {
    return mount_type(mountinfo, path).is_some_and(|kind| return kind.starts_with("fuse"));
}

pub(crate) async fn run(
    client: DriveClient,
    chosen_mount_point: Option<MountPoint>,
) -> Result<(), MountError> {
    let dir = config::config_dir().or_error()?;
    let config_path = dir.join("config.toml");
    let config = Config::load(&config_path).or_error()?;
    let typed_mount_point = match chosen_mount_point {
        None => config.mount_point().or_error()?,
        Some(path) => path,
    };
    let full_resync_interval = config.full_resync_interval().or_error()?;

    let bus = claim_bus_name().await.or_error()?;
    let lock = lock_state().or_error()?;
    // The mount table and the file managers give the real path: the checks and signals use it.
    let mount_point = config::real_path(&typed_mount_point);
    prepare_mount_point(&mount_point).or_error()?;
    let remote = Arc::new(client);
    let store = open_state(&remote).await.or_error()?;
    let parts = Parts::new(&config, remote, store).or_error()?;
    let settings = Arc::new(
        live_settings(
            &config,
            config_path,
            typed_mount_point,
            &parts,
        )
        .or_error()?,
    );
    let poll_interval_secs = Arc::clone(&settings.poll_interval_secs);
    let thumbnail_max_bytes = Arc::clone(&settings.thumbnail_max_bytes);
    // Before the mount: the file managers can act on the folder as soon as they see it.
    let api = parts.serve(&bus, &mount_point, settings).await.or_error()?;

    let writable = !config.read_only;
    let fs = parts
        .filesystem(
            &mount_point,
            thumbnail_max_bytes,
            writable,
        )
        .or_error()?;
    let invalidator = fs.invalidator();
    // Before the mount: a signal that kills the process would leave a dead mount.
    let mut stop = StopSignals::new().or_error()?;
    // The mount waits for an answer of the filesystem, which runs on this runtime.
    let target = mount_point.clone();
    let session = task::spawn_blocking(move || return mount(fs, &target, writable))
        .await
        .map_err(MountError::Task)
        .or_error()?
        .or_error()?;
    let announced = tokio::select! {
        result = announce_mount(&api, &invalidator, &mount_point) => Some(result),
        () = stop.received() => None,
    };
    match announced {
        None => {
            stop_requests(&invalidator).await.or_error()?;
            return unmount(&mount_point, session).await;
        }
        Some(result) => result.or_error()?,
    }
    let ended = serve_until_end(Mounted {
        api,
        bus,
        full_resync_interval,
        invalidator,
        mount_point,
        parts,
        poll_interval_secs,
        session,
        stop,
    })
    .await;
    // Now another daemon can use the folder and the local state.
    drop(lock);
    return ended;
}

const fn access(writable: bool) -> Access {
    if writable {
        return Access {
            option: fuser::MountOption::RW,
            word: "read-write",
        };
    }
    return Access {
        option: fuser::MountOption::RO,
        word: "read-only",
    };
}

/// Lets the clients in: the files are there, so a client that reads the status sees them.
async fn announce_mount(
    api: &InterfaceRef<Api>,
    invalidator: &Invalidator<DriveClient>,
    mount_point: &MountPoint,
) -> Result<(), MountError> {
    let mounted = invalidator.clone();
    task::spawn_blocking(move || mounted.mounted())
        .await
        .map_err(MountError::Task)
        .or_error()?;
    api.get().await.mounted.store(true, Ordering::Release);
    systemd::tell(&[
        sd_notify::NotifyState::Ready,
        sd_notify::NotifyState::Status(&format!("mounted at {mount_point}")),
    ]);
    return Ok(());
}

/// Claims the daemon's bus name, first: a second daemon must fail before touching anything.
/// Exclusive ownership, without stealing it from a running daemon.
async fn claim_bus_name() -> Result<zbus::Connection, MountError> {
    let bus = zbus::Connection::session()
        .await
        .map_err(MountError::NoSessionBus)
        .or_error()?;
    match bus
        .request_name_with_flags(BUS_NAME, RequestNameFlags::DO_NOT_QUEUE)
        .await
    {
        Ok(RequestNameReply::PrimaryOwner | RequestNameReply::AlreadyOwner) => return Ok(bus),
        Err(zbus::Error::NameTaken) | Ok(_) => {
            return Err(MountError::AlreadyRunning);
        }
        Err(error) => return Err(MountError::Register(error)),
    }
}

fn clear_stale_mount(path: &MountPoint) -> Result<(), MountError> {
    tracing::warn!("clearing a stale mount at {path}");
    // Unmount, lazily (fusermount3 has no long options).
    let status = Command::new("fusermount3")
        .args(["-u", "-z"])
        .arg(path.as_path())
        .status()
        .map_err(MountError::Fusermount)
        .or_error()?;
    if !status.success() {
        return Err(MountError::StaleMount(path.clone()));
    }
    return Ok(());
}

/// Lists the whole Drive: minutes on a large one, so systemd's start timeout is pushed back
/// meanwhile.
async fn first_listing(
    remote: &DriveClient,
    store: &Mutex<Store>,
) -> Result<(), MountError> {
    console::line("First start: listing My Drive (this can take a while)…");
    let started = Instant::now();
    let keepalive = tokio::spawn(async move {
        let mut ticker = time::interval(Duration::from_secs(30));
        loop {
            ticker.tick().await;
            let status = format!(
                "first start: listing My Drive ({}s)",
                started.elapsed().as_secs()
            );
            systemd::tell(&[
                sd_notify::NotifyState::ExtendTimeoutUsec(90_000_000),
                sd_notify::NotifyState::Status(&status),
            ]);
        }
    });
    let listed = initial_load(remote, store).await;
    keepalive.abort();
    return listed.map_err(MountError::Listing);
}

/// Sends the writes of `store` to the events task, from now on.
fn follow_changes(
    changed: &Arc<Notify>,
    store: &Mutex<Store>,
) {
    let mut store = store.lock().unwrap_or_else(PoisonError::into_inner);
    // The first listing comes before the mount: no client shows these files.
    store.take_changed();
    store.notify_changes(Arc::clone(changed));
}

/// Waits for the threads of a mount that is already gone.
async fn join(session: fuser::BackgroundSession) -> Result<(), MountError> {
    let joined = task::spawn_blocking(move || return session.join())
        .await
        .map_err(MountError::Task)
        .or_error()?;
    return joined.map_err(MountError::Session);
}

/// Whether `path` is still a Lokal Drive mount. The caller holds the D-Bus name, so a dead daemon
/// left it. The mount table decides: the root can still answer `stat` from the kernel cache.
fn left_by_dead_daemon(
    mountinfo: &str,
    path: &MountPoint,
) -> bool {
    return mount_type(mountinfo, path) == Some(LOKALDRIVE_FS_TYPE);
}

/// What the preferences change while the daemon runs.
fn live_settings(
    config: &Config,
    config_path: PathBuf,
    mount_point: MountPoint,
    parts: &Parts,
) -> Result<settings::Live, MountError> {
    let interval = config.poll_interval().or_error()?;
    let thumbnail_max_bytes = config.thumbnail_max_bytes().or_error()?;
    return Ok(settings::Live {
        config_path,
        downloads: Arc::clone(&parts.downloads),
        mount_point,
        poll_interval_secs: Arc::new(AtomicU64::new(interval.as_secs())),
        thumbnail_max_bytes: Arc::new(AtomicU64::new(thumbnail_max_bytes)),
        uploader: parts.uploader.clone(),
        writable: !config.read_only,
    });
}

/// Keeps a second daemon away from the folder and the local state. The name on the bus is not
/// sufficient: it goes away with the bus, and the daemon stays while a file is open.
fn lock_state() -> Result<File, MountError> {
    let data_dir = config::data_dir().or_error()?;
    lokaldrive_core::create_private_dir(&data_dir)
        .map_err(|source| {
            return MountError::CreateFolder {
                path: MountPoint::new(data_dir.clone()),
                source,
            };
        })
        .or_error()?;
    let file = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(data_dir.join("daemon.lock"))
        .map_err(MountError::Lock)
        .or_error()?;
    match file.try_lock() {
        Err(TryLockError::Error(error)) => return Err(MountError::Lock(error)),
        Err(TryLockError::WouldBlock) => return Err(MountError::AlreadyRunning),
        Ok(()) => return Ok(file),
    }
}

/// Mounts `fs` at `mount_point`, served by this runtime.
fn mount(
    fs: LokalFs<DriveClient>,
    mount_point: &MountPoint,
    writable: bool,
) -> Result<fuser::BackgroundSession, MountError> {
    let Access {
        option: access_option,
        word: access_word,
    } = access(writable);
    let mut fuse_config = fuser::Config::default();
    fuse_config.mount_options.extend([
        fuser::MountOption::FSName("lokaldrive".to_owned()),
        fuser::MountOption::Subtype("lokaldrive".to_owned()),
        access_option,
        fuser::MountOption::NoAtime,
        fuser::MountOption::NoDev,
        fuser::MountOption::NoSuid,
        fuser::MountOption::DefaultPermissions,
    ]);
    let session = fuser::spawn_mount(
        fs.on_runtime(Handle::current()),
        mount_point.as_path(),
        &fuse_config,
    )
    .map_err(|source| {
        return MountError::Mount {
            path: mount_point.clone(),
            source,
        };
    })
    .or_error()?;
    console::line(&format!(
        "My Drive is mounted {access_word} at {mount_point} (Ctrl+C to unmount).",
    ));
    return Ok(session);
}

/// The filesystem type mounted at `path`, per `mountinfo` (the last mount wins).
fn mount_type<'table>(
    mountinfo: &'table str,
    path: &MountPoint,
) -> Option<&'table str> {
    return mountinfo
        .lines()
        .rev()
        .filter(|line| {
            return line.split(' ').nth(4).is_some_and(|point| {
                return Path::new(&unescape_mountinfo(point)) == path.as_path();
            });
        })
        .find_map(|line| {
            return line
                .split(" - ")
                .nth(1)
                .and_then(|source| return source.split(' ').next());
        });
}

/// The `\ooo` escape at the start of `field`.
fn octal_escape(field: &[u8]) -> Option<DecodedByte<'_>> {
    let (digits, rest) = field
        .strip_prefix(b"\\")
        .and_then(|escape| return escape.split_at_checked(3))
        .or_none()?;
    return str::from_utf8(digits)
        .ok()
        .and_then(|text| return u8::from_str_radix(text, 8).ok())
        .map(|byte| return DecodedByte { byte, rest });
}

/// The local state of the Drive, listed in full at the first start.
async fn open_state(remote: &DriveClient) -> Result<Arc<Mutex<Store>>, MountError> {
    let data_dir = config::data_dir().or_error()?;
    let opened = Store::open(&data_dir.join("state.db"))
        .map_err(MountError::OpenState)
        .or_error()?;
    let store = Arc::new(Mutex::new(opened));
    match locked(&store, |state| {
        return state.is_initialised();
    }) {
        Err(error) => return Err(MountError::Store(error)),
        Ok(false) => first_listing(remote, &store).await.or_error()?,
        Ok(true) => {}
    }
    let count = locked(&store, |state| {
        return state.attached_count();
    })
    .or_error()?;
    console::line(&format!("{count} items known."));
    return Ok(store);
}

/// Creates the mount point, clears a stale mount left by a crash, and refuses to hide files.
fn prepare_mount_point(path: &MountPoint) -> Result<(), MountError> {
    let table = fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
    if left_by_dead_daemon(&table, path) {
        clear_stale_mount(path).or_error()?;
    }
    match fs::metadata(path.as_path()) {
        // Another FUSE filesystem that died there.
        Err(error) if error.raw_os_error() == Some(ENOTCONN) => {
            clear_stale_mount(path).or_error()?;
        }
        Err(error) if error.kind() == ErrorKind::NotFound => {
            fs::create_dir_all(path.as_path())
                .map_err(|source| {
                    return MountError::CreateFolder {
                        path: path.clone(),
                        source,
                    };
                })
                .or_error()?;
            return Ok(());
        }
        Err(error) => {
            return Err(MountError::Inspect {
                path: path.clone(),
                source: error,
            });
        }
        Ok(meta) if !meta.is_dir() => return Err(MountError::NotDirectory(path.clone())),
        Ok(_) => {}
    }
    let mut entries = fs::read_dir(path.as_path())
        .map_err(|source| {
            return MountError::List {
                path: path.clone(),
                source,
            };
        })
        .or_error()?;
    if entries.next().is_some() {
        return Err(MountError::NotEmpty(path.clone()));
    }
    return Ok(());
}

/// Runs the daemon on a mounted folder until something stops it, then unmounts the folder.
async fn serve_until_end(mounted: Mounted) -> Result<(), MountError> {
    let program = Program::of_this_process().or_error()?;
    let timing = Timing::new();
    let folder = Arc::new(Folder::new(
        mounted.invalidator.clone(),
        mounted.mount_point.clone(),
        program.clone(),
        timing,
        mounted.parts.uploader.clone(),
    ));
    let changed = Arc::clone(&mounted.parts.changed);
    let replay = mounted.invalidator.clone();
    let restart_waits = Arc::clone(&mounted.parts.restart_waits);
    let mut tasks = Tasks::default();
    tasks.start(Eject {
        folder: Arc::clone(&folder),
    });
    tasks.start(Upgrade { program, timing });
    let Served {
        bus,
        mount_point,
        session,
    } = mounted.start(&mut tasks).await;
    let stop = wait_for_stop(
        &changed,
        &folder,
        &restart_waits,
        &mut tasks,
        timing,
    )
    .await;

    systemd::tell(&[sd_notify::NotifyState::Stopping]);
    // The pending changes are in the local state: they are sent at the next start.
    tasks.stop().await;
    stop_requests(&replay).await.or_error()?;
    match stop {
        Stop::Ejected => {
            // Unmounted from outside (the file manager's eject button): stop for good, with
            // success, so that systemd does not mount it again behind the user's back.
            console::line(&format!(
                "{mount_point} was unmounted from outside: stopping.",
            ));
            Desktop::new(&bus).await.ejected().await;
            drop(bus);
            return join(session).await;
        }
        Stop::Failed(cause) => {
            drop(bus);
            match unmount(&mount_point, session).await {
                Err(error) => tracing::warn!("{error}"),
                Ok(()) => {}
            }
            return Err(cause);
        }
        // systemd starts the service again after an error.
        Stop::Restart(Restart::BusClosed) => {
            join(session).await.or_error()?;
            return Err(MountError::BusClosed);
        }
        Stop::Restart(Restart::Crashed(task)) => {
            drop(bus);
            join(session).await.or_error()?;
            return Err(MountError::Crashed(task));
        }
        Stop::Restart(Restart::Upgraded) => {
            console::line("A new version is installed: restarting.");
            // Before the join: systemd kills this process if the join does not end.
            let restarted = task::spawn_blocking(upgrade::restart).await;
            drop(bus);
            join(session).await.or_error()?;
            let outcome = restarted.map_err(MountError::Task).or_error()?;
            return outcome.map_err(MountError::Install);
        }
        Stop::Signal => {
            drop(bus);
            return unmount(&mount_point, session).await;
        }
    }
}

/// Ends what would delay the unmount: the waits of the requests, and the replay, which keeps the
/// mount busy. The end of a task does not stop them.
async fn stop_requests(invalidator: &Invalidator<DriveClient>) -> Result<(), MountError> {
    let stopped = invalidator.clone();
    return task::spawn_blocking(move || stopped.stop())
        .await
        .map_err(MountError::Task);
}

/// Undoes the octal escapes of `/proc/self/mountinfo` (`\040` for a space…).
fn unescape_mountinfo(field: &str) -> String {
    let mut out = Vec::with_capacity(field.len());
    let mut rest = field.as_bytes();
    while let Some((&byte, tail)) = rest.split_first() {
        let decoded = octal_escape(rest).unwrap_or(DecodedByte { byte, rest: tail });
        out.push(decoded.byte);
        rest = decoded.rest;
    }
    return String::from_utf8_lossy(&out).into_owned();
}

/// Unmounts at the end of a normal stop; files still open are detached.
async fn unmount(
    mount_point: &MountPoint,
    session: fuser::BackgroundSession,
) -> Result<(), MountError> {
    console::line("Unmounting…");
    let outcome = task::spawn_blocking(move || return unmount::unmount(session))
        .await
        .map_err(MountError::Task)
        .or_error()?;
    let unmounted = outcome
        .map_err(|source| {
            return MountError::Unmount {
                path: mount_point.clone(),
                source,
            };
        })
        .or_error()?;
    if unmounted == Unmounted::Detached {
        tracing::warn!(
            "files were still open in {}: detached, they stop working now",
            mount_point
        );
    }
    return Ok(());
}

/// Waits for the reason to stop the daemon. A restart waits for a folder that nothing uses: a
/// reason to stop at once can come before it.
async fn wait_for_stop(
    changed: &Notify,
    folder: &Folder,
    restart_waits: &Mutex<Option<RestartCause>>,
    tasks: &mut Tasks,
    timing: Timing,
) -> Stop {
    let restart = match tasks.next_stop().await {
        Stop::Restart(restart) => restart,
        stop @ (Stop::Ejected | Stop::Failed(_) | Stop::Signal) => return stop,
    };
    let mut settled = Settled::new();
    let notice = time::sleep(timing.notice);
    tokio::pin!(notice);
    let mut told = false;
    loop {
        tokio::select! {
            () = folder.release(&mut settled) => return Stop::Restart(restart),
            () = &mut notice, if !told => {
                told = true;
                *restart_waits.lock().unwrap_or_else(PoisonError::into_inner) = Some(restart.cause());
                changed.notify_one();
            }
            stop = tasks.next_stop() => match stop {
                // One restart is sufficient for the two.
                Stop::Restart(_) => {}
                Stop::Ejected | Stop::Failed(_) | Stop::Signal => return stop,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_lokaldrive_mount_left_behind_is_recognised_whatever_its_root_says() {
        let table = "36 25 0:32 / /home/u/GoogleDrive rw - fuse.lokaldrive lokaldrive rw\n\
                     37 25 0:33 / /home/u/rclone rw - fuse.rclone remote: rw\n\
                     38 25 0:34 / /home/u/Disk rw - ext4 /dev/sda1 rw\n";
        assert!(left_by_dead_daemon(
            table,
            &MountPoint::new("/home/u/GoogleDrive")
        ));
        assert!(
            !left_by_dead_daemon(
                table,
                &MountPoint::new("/home/u/rclone")
            ),
            "another program's mount is left alone"
        );
        assert!(!left_by_dead_daemon(
            table,
            &MountPoint::new("/home/u/Disk")
        ));
        assert!(!left_by_dead_daemon(
            table,
            &MountPoint::new("/home/u/Empty")
        ));
        // Mounted over by something else afterwards: the last mount is the visible one.
        let covered = format!("{table}39 36 0:35 / /home/u/GoogleDrive rw - ext4 /dev/sdb1 rw\n");
        assert!(!left_by_dead_daemon(
            &covered,
            &MountPoint::new("/home/u/GoogleDrive")
        ));
    }

    #[test]
    fn mount_point_is_created_and_must_be_empty() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("a/b");
        prepare_mount_point(&MountPoint::new(target.as_path())).unwrap();
        assert!(target.is_dir());
        prepare_mount_point(&MountPoint::new(target.as_path())).unwrap();

        fs::write(target.join("file"), b"x").unwrap();
        let err = prepare_mount_point(&MountPoint::new(target.as_path())).unwrap_err();
        assert!(err.to_string().contains("not empty"));

        let file = dir.path().join("plain");
        fs::write(&file, b"x").unwrap();
        assert!(prepare_mount_point(&MountPoint::new(file.as_path())).is_err());
    }

    #[test]
    fn mountinfo_is_parsed() {
        let table = "36 25 0:32 / /home/u/Google\\040Drive rw,nosuid shared:1 - fuse.lokaldrive \
                     lokaldrive rw,user_id=1000\n\
                     37 25 0:33 / /home/u/other rw shared:2 - ext4 /dev/sda1 rw\n";
        assert!(is_mounted(
            table,
            &MountPoint::new("/home/u/Google Drive")
        ));
        assert!(
            !is_mounted(table, &MountPoint::new("/home/u/other")),
            "not a FUSE mount"
        );
        assert!(!is_mounted(
            table,
            &MountPoint::new("/home/u/GoogleDrive")
        ));
        assert_eq!(
            unescape_mountinfo("a\\040b\\134c"),
            "a b\\c"
        );
    }

    #[test]
    fn the_first_listing_is_not_sent_to_the_clients() {
        use lokaldrive_core::testing::ROOT;
        use lokaldrive_core::testing::ROOT_ID;
        use lokaldrive_core::testing::file_id;
        use lokaldrive_core::testing::item;
        use lokaldrive_core::values::MimeType;
        use lokaldrive_core::values::PageToken;

        let mut store = Store::open_in_memory().unwrap();
        let items = vec![item(
            "d",
            MimeType::FOLDER.as_str(),
            "Docs",
            ROOT,
            1,
        )];
        store.load_initial(&PageToken::at(0_u8), items, &ROOT_ID).unwrap();
        let store = Mutex::new(store);
        let changed = Arc::new(Notify::new());
        follow_changes(&changed, &store);
        let mut store = store.into_inner().unwrap();
        assert!(
            store.take_changed().is_empty(),
            "before the mount"
        );

        let folder = store.get_by_file_id(&file_id("d")).unwrap().unwrap().inode;
        store.set_pin(folder, Pin::Pinned).unwrap();
        assert_eq!(store.take_changed(), [folder]);
        assert!(
            futures_util::FutureExt::now_or_never(changed.notified()).is_some(),
            "a write after it wakes the events task"
        );
    }
}
