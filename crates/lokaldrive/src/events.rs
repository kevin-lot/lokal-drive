//! The change events of the daemon. The file managers get the changed files. Each reader of the
//! state gets the same `Status`. Nothing polls.

use std::collections::HashMap;
use std::future;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::time::Duration;

use lokaldrive_api::Status;
use lokaldrive_core::naming::LocalName;
use lokaldrive_core::store::Store;
use lokaldrive_core::store::failure::StateError;
use lokaldrive_core::store::values::Inode;
use lokaldrive_exit::OrError as _;
use lokaldrive_paths::MountPoint;
use lokaldrive_paths::SyncedPath;
use tokio::sync::Notify;
use tokio::sync::watch;
use tokio::task;
use tokio::time;
use tokio::time::Instant;
use zbus::object_server::InterfaceRef;

use crate::dbus;
use crate::dbus::Api;
use crate::tasks::Stop;
use crate::tasks::Task;

/// The changes of this period make one signal: a pin of a large folder writes many rows.
const BATCH: Duration = Duration::from_millis(500);
/// The files read with one lock of the store: FUSE waits for one chunk at most.
const CHUNK: usize = 500;
/// The paths in one `StatesChanged`: a pin of the root must not make a message of megabytes.
const PATHS_PER_SIGNAL: usize = 1000;
/// The files that `Shown` keeps at most. Past it, it forgets them: each is then sent once more.
const SHOWN_MAX: usize = 100_000;
/// The shortest time between two reads of the status: each read scans the whole store.
const STATUS_EVERY: Duration = Duration::from_secs(2);

/// What the events task follows, and where it sends.
pub(crate) struct Events {
    pub api: InterfaceRef<Api>,
    /// Woken by the store, the uploader, the keeper, the poll and the preferences.
    pub changed: Arc<Notify>,
    pub mount_point: MountPoint,
    pub online: watch::Receiver<bool>,
    pub store: Arc<Mutex<Store>>,
    /// For the readers of the state: each one is a `Task` with a receiver.
    pub status: watch::Sender<Arc<Status>>,
}

impl Events {
    /// Reads the state, and gives it to the readers if it changed.
    async fn publish(&self) -> Result<(), StateError> {
        let now = dbus::current_status(&*self.api.get().await).or_error()?;
        self.status.send_if_modified(|last| {
            if **last == now {
                return false;
            }
            *last = Arc::new(now);
            return true;
        });
        return Ok(());
    }

    async fn send_states(
        &self,
        shown: &mut Shown,
    ) {
        let paths = read_changes(&self.mount_point, shown, &self.store).await;
        let emitter = self.api.signal_emitter();
        // Without its bus, no client follows the files: each signal would be one more error in the log.
        if emitter.connection().is_closed() {
            return;
        }
        for signal in paths.chunks(PATHS_PER_SIGNAL) {
            let signal = signal.iter().map(ToString::to_string).collect();
            match Api::states_changed(emitter, signal).await {
                Err(error) => {
                    tracing::warn!("cannot send StatesChanged: {error}");
                }
                Ok(()) => {}
            }
        }
        return;
    }
}

impl Task for Events {
    fn name(&self) -> &'static str {
        return "events";
    }

    async fn run(mut self) -> Option<Stop> {
        let mut shown = Shown::default();
        // The folder is mounted now: the clients that wait for a start get the status at once.
        match self.publish().await {
            Err(error) => return Some(Stop::state(error)),
            Ok(()) => {}
        }
        let mut clock = StatusClock::new(Instant::now());
        loop {
            let due = clock.due;
            let woken = tokio::select! {
                () = self.changed.notified() => Wake::Changed,
                changed = self.online.changed() => match changed {
                    Err(_) => return None,
                    Ok(()) => Wake::Changed,
                },
                () = until(due) => Wake::StatusDue,
            };
            if woken == Wake::StatusDue {
                match self.publish().await {
                    Err(error) => return Some(Stop::state(error)),
                    Ok(()) => {}
                }
                clock.sent(Instant::now());
                continue;
            }
            time::sleep(BATCH).await;
            self.send_states(&mut shown).await;
            clock.changed(Instant::now());
        }
    }
}

/// Sends each new state on D-Bus, for the window and the file managers.
pub(crate) struct StatusSignal {
    pub api: InterfaceRef<Api>,
    pub status: watch::Receiver<Arc<Status>>,
}

impl StatusSignal {
    async fn send(
        &self,
        status: &Status,
    ) {
        let text = match serde_json::to_string(status) {
            Err(error) => {
                tracing::warn!("cannot write the status: {error}");
                return;
            }
            Ok(text) => text,
        };
        match Api::status_changed(self.api.signal_emitter(), &text).await {
            Err(error) => {
                tracing::warn!("cannot send StatusChanged: {error}");
            }
            Ok(()) => {}
        }
    }
}

impl Task for StatusSignal {
    fn name(&self) -> &'static str {
        return "status signal";
    }

    async fn run(mut self) -> Option<Stop> {
        while self.status.changed().await.is_ok() {
            if self.api.signal_emitter().connection().is_closed() {
                return None;
            }
            let now = Arc::clone(&self.status.borrow_and_update());
            self.send(&now).await;
        }
        return None;
    }
}

/// What woke the events task.
#[derive(PartialEq, Eq)]
enum Wake {
    Changed,
    StatusDue,
}

/// The last availability sent for each file, up to `SHOWN_MAX`. A file not in the map is sent
/// once: a signal too many costs one read of an attribute.
#[derive(Default)]
struct Shown(HashMap<Inode, &'static str>);

impl Shown {
    /// The absolute paths of the files of `inodes` whose availability changed since the last call.
    /// A file that cannot be read is skipped: a new try could fail at each batch.
    fn changed_paths(
        &mut self,
        inodes: &[Inode],
        mount_point: &MountPoint,
        store: &Store,
    ) -> Vec<SyncedPath> {
        let mut paths = Vec::new();
        for &inode in inodes {
            let node = match store.get(inode) {
                Err(error) => {
                    tracing::warn!("cannot read the changed file {inode}: {error}");
                    continue;
                }
                Ok(None) => {
                    self.0.remove(&inode);
                    continue;
                }
                Ok(Some(node)) => node,
            };
            let availability = node.availability();
            if self.0.len() >= SHOWN_MAX && !self.0.contains_key(&inode) {
                self.0.clear();
            }
            if self.0.insert(inode, availability) == Some(availability) {
                continue;
            }
            // A file out of the tree (the trash of the desktop) has no path to send.
            let components = match store.path_of(inode) {
                Err(error) => {
                    tracing::warn!("cannot read the path of the changed file {inode}: {error}");
                    continue;
                }
                Ok(None) => continue,
                Ok(Some(components)) => components,
            };
            let mut path = mount_point.as_path().to_path_buf();
            path.extend(components.iter().map(LocalName::as_str));
            match path.into_os_string().into_string() {
                Err(path) => tracing::debug!("not valid UTF-8: {}", path.display()),
                Ok(path) => paths.push(SyncedPath::new(path)),
            }
        }
        return paths;
    }
}

/// When the status is read next. A change asks for it, at most once in `STATUS_EVERY`.
struct StatusClock {
    due: Option<Instant>,
    last: Instant,
}

impl StatusClock {
    fn changed(
        &mut self,
        now: Instant,
    ) {
        self.due.get_or_insert_with(|| {
            return self
                .last
                .checked_add(STATUS_EVERY)
                .map_or(now, |next| return next.max(now));
        });
    }

    const fn new(now: Instant) -> Self {
        return Self { due: None, last: now };
    }

    const fn sent(
        &mut self,
        now: Instant,
    ) {
        self.due = None;
        self.last = now;
    }
}

/// The paths of the files of the journal whose state changed. The store is locked for one
/// chunk at a time: FUSE waits for one chunk at most.
async fn read_changes(
    mount_point: &MountPoint,
    shown: &mut Shown,
    store: &Mutex<Store>,
) -> Vec<SyncedPath> {
    let lock = || return store.lock().unwrap_or_else(PoisonError::into_inner);
    let inodes = lock().take_changed();
    let mut paths = Vec::new();
    for chunk in inodes.chunks(CHUNK) {
        paths.extend(shown.changed_paths(chunk, mount_point, &lock()));
        task::yield_now().await;
    }
    return paths;
}

/// Waits until `due`, or for ever without it.
async fn until(due: Option<Instant>) {
    match due {
        None => return future::pending().await,
        Some(due) => return time::sleep_until(due).await,
    }
}

#[cfg(test)]
mod tests {
    use std::time::SystemTime;

    use lokaldrive_core::store::values::Pin;
    use lokaldrive_core::testing::ROOT;
    use lokaldrive_core::testing::ROOT_ID;
    use lokaldrive_core::testing::file_id;
    use lokaldrive_core::testing::item;
    use lokaldrive_core::values::MimeType;
    use lokaldrive_core::values::PageToken;

    use super::*;

    #[test]
    fn a_full_map_of_shown_files_starts_again() {
        let mut store = Store::open_in_memory().unwrap();
        let items = vec![item(
            "f",
            "text/plain",
            "a.txt",
            ROOT,
            1,
        )];
        store.load_initial(&PageToken::at(0_u8), items, &ROOT_ID).unwrap();
        let file = store.get_by_file_id(&file_id("f")).unwrap().unwrap().inode;
        let mut shown = Shown(
            (1_000_000..)
                .take(SHOWN_MAX)
                .map(|number| return (Inode::new(number), "online"))
                .collect(),
        );

        let paths = shown.changed_paths(&[file], &MountPoint::new("/d"), &store);
        assert_eq!(paths, [SyncedPath::new("/d/a.txt")]);
        assert_eq!(
            shown.0.len(),
            1,
            "the old files are forgotten"
        );
    }

    #[tokio::test]
    async fn a_large_batch_is_read_in_chunks_and_sent_in_several_signals() {
        let count = CHUNK * 2 + 1;
        let mut items = vec![item(
            "d",
            MimeType::FOLDER.as_str(),
            "Docs",
            ROOT,
            1,
        )];
        items.extend((0..count).map(|index| {
            let id = format!("f{index}");
            return item(
                &id,
                "text/plain",
                &format!("{id}.txt"),
                "d",
                2,
            );
        }));
        let mut store = Store::open_in_memory().unwrap();
        store.load_initial(&PageToken::at(0_u8), items, &ROOT_ID).unwrap();
        let folder = store.get_by_file_id(&file_id("d")).unwrap().unwrap().inode;
        store.take_changed();
        store.set_pin(folder, Pin::Pinned).unwrap();
        let store = Mutex::new(store);

        let paths = read_changes(
            &MountPoint::new("/d"),
            &mut Shown::default(),
            &store,
        )
        .await;
        assert_eq!(
            paths.len(),
            count + 1,
            "the folder and each file, over 3 chunks"
        );
        let signals: Vec<usize> = paths.chunks(PATHS_PER_SIGNAL).map(<[_]>::len).collect();
        assert_eq!(
            signals,
            [
                PATHS_PER_SIGNAL,
                count + 1 - PATHS_PER_SIGNAL
            ]
        );
        assert_eq!(store.lock().unwrap().take_changed(), []);
    }

    #[test]
    fn a_status_is_read_at_once_then_at_most_every_status_every() {
        let start = Instant::now();
        let mut clock = StatusClock::new(start);
        let later = start + STATUS_EVERY * 2;
        clock.changed(later);
        assert_eq!(
            clock.due,
            Some(later),
            "the last read is old: at once"
        );
        clock.sent(later);
        clock.changed(later + BATCH);
        assert_eq!(clock.due, Some(later + STATUS_EVERY));
        clock.changed(later + BATCH * 2);
        assert_eq!(
            clock.due,
            Some(later + STATUS_EVERY),
            "one read for many changes"
        );
    }

    #[test]
    fn only_the_files_whose_availability_changed_are_sent() {
        let mut store = Store::open_in_memory().unwrap();
        let items = vec![
            item(
                "d",
                MimeType::FOLDER.as_str(),
                "Docs",
                ROOT,
                1,
            ),
            item("f", "text/plain", "a.txt", "d", 2),
        ];
        store.load_initial(&PageToken::at(0_u8), items, &ROOT_ID).unwrap();
        let inode = |id: &str| return store.get_by_file_id(&file_id(id)).unwrap().unwrap().inode;
        let (folder, file) = (inode("d"), inode("f"));
        store.take_changed();
        let mount_point = &MountPoint::new("/home/u/Drive");
        let mut shown = Shown::default();

        store.set_pin(folder, Pin::Pinned).unwrap();
        let mut paths = shown.changed_paths(
            &store.take_changed(),
            mount_point,
            &store,
        );
        paths.sort();
        assert_eq!(
            paths,
            [
                SyncedPath::new("/home/u/Drive/Docs"),
                SyncedPath::new("/home/u/Drive/Docs/a.txt")
            ]
        );

        store.set_modified(file, SystemTime::now()).unwrap();
        let unchanged = shown.changed_paths(
            &store.take_changed(),
            mount_point,
            &store,
        );
        assert!(
            unchanged.is_empty(),
            "the state is the same: {unchanged:?}"
        );

        let key = store.get(file).unwrap().unwrap().content_key().unwrap();
        store.set_cached(file, &key, 3).unwrap();
        let downloaded = shown.changed_paths(
            &store.take_changed(),
            mount_point,
            &store,
        );
        assert_eq!(
            downloaded,
            [SyncedPath::new(
                "/home/u/Drive/Docs/a.txt"
            )]
        );

        let gone = Inode::new(9999);
        store.clear_cached(file).unwrap();
        let mut changed = vec![gone];
        changed.extend(store.take_changed());
        let remaining = shown.changed_paths(&changed, mount_point, &store);
        assert_eq!(
            remaining,
            [SyncedPath::new(
                "/home/u/Drive/Docs/a.txt"
            )],
            "a missing file stops nothing"
        );
    }
}
