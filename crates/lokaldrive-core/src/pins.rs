//! Keeps the pinned content on this device: a worker downloads each missing pinned file.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::PoisonError;
use std::time::Duration;

use lokaldrive_exit::OrError as _;
use tokio::sync::Notify;

use crate::api::RemoteCause;
use crate::api::RemoteDrive;
use crate::cache::ContentError;
use crate::cache::Downloads;
use crate::connectivity::Connectivity;
use crate::diagnosis::Failure;
use crate::diagnosis::FailureReason;
use crate::diagnosis::ItemFailure;
use crate::diagnosis::MAX_ATTEMPTS;
use crate::store::Store;
use crate::store::failure::StateError;
use crate::store::locked;
use crate::store::node::Node;
use crate::store::values::Inode;
use crate::store::values::Pin;
use crate::values::ContentKey;
use crate::worker::Job;
use crate::worker::Ready;
use crate::worker::Work;
use crate::worker::Worker;

/// Failures kept for `status`.
const MAX_REPORTED: usize = 20;

#[derive(Debug, thiserror::Error)]
pub enum PinError {
    #[error(transparent)]
    Cache(#[from] ContentError),
    #[error(transparent)]
    Store(#[from] StateError),
}

pub struct PinKeeper<R: RemoteDrive> {
    worker: Worker<KeepWork<R>>,
}

impl<R: RemoteDrive> PinKeeper<R> {
    /// The kept files that could not be downloaded.
    ///
    /// # Errors
    /// Fails when the store gives an error.
    pub fn failures(&self) -> Result<Vec<ItemFailure>, StateError> {
        let mut failures = self.worker.failures().or_error()?;
        failures.truncate(MAX_REPORTED);
        return Ok(failures);
    }

    pub fn new(
        changed: Arc<Notify>,
        concurrency: usize,
        downloads: Arc<Downloads<R>>,
        store: Arc<Mutex<Store>>,
    ) -> Self {
        let work = KeepWork {
            attempts: Mutex::new(HashMap::new()),
            downloads,
            store,
        };
        return Self {
            worker: Worker::new(
                changed,
                Duration::ZERO,
                concurrency,
                work,
            ),
        };
    }

    /// Downloads the missing kept files. Each one is tried once. Gives the number of those downloaded.
    #[cfg(any(test, feature = "testing"))]
    pub async fn pass(&self) -> usize {
        return self.worker.pass().await.len();
    }

    /// Downloads again all that failed, also the files given up.
    ///
    /// # Errors
    /// Fails when the store gives an error.
    pub fn retry(&self) -> Result<(), StateError> {
        return self.worker.retry();
    }

    /// Downloads the kept files for ever, when they miss or when they are old.
    pub async fn run(self: Arc<Self>) -> ! {
        self.worker.run(|()| {}).await;
    }

    /// Checks or unchecks "Always keep on this device", as in the file manager and the window.
    ///
    /// # Errors
    /// Fails when the item is unknown, or as [`Self::set_pin`] does.
    pub fn set_kept(
        &self,
        inode: Inode,
        kept: bool,
    ) -> Result<(), PinError> {
        if kept {
            return self.set_pin(inode, Pin::Pinned);
        }
        let pin = locked(&self.worker.work().store, |store| {
            return released_pin(inode, store);
        })
        .or_error()?;
        return self.set_pin(inode, pin);
    }

    /// Applies a pin setting and its immediate effect: `OnlineOnly` frees the content at once,
    /// `Inherit` makes it evictable, `Pinned` schedules the downloads.
    ///
    /// # Errors
    /// Fails when the item is not visible, when the store gives an error, or when a content cannot
    /// be deleted from the disk.
    pub fn set_pin(
        &self,
        inode: Inode,
        pin: Pin,
    ) -> Result<(), PinError> {
        locked(&self.worker.work().store, |store| {
            return store.set_pin(inode, pin);
        })
        .or_error()?;
        match pin {
            Pin::Inherit => self.worker.work().downloads.evict().or_error()?,
            Pin::OnlineOnly => self.worker.work().downloads.free(inode).or_error()?,
            Pin::Pinned => {}
        }
        self.wake();
        return Ok(());
    }

    /// Tells that the kept files changed: a pin, or a change of Drive.
    pub fn wake(&self) {
        self.worker.wake();
    }
}

/// The failures of one version of a file.
struct Attempts {
    count: u32,
    file: KeptFile,
    /// Why the file is given up.
    given_up: Option<FailureReason>,
}

/// The kept files whose content is not here. The failures stay in memory: a restart tries again.
struct KeepWork<R> {
    attempts: Mutex<HashMap<Inode, Attempts>>,
    downloads: Arc<Downloads<R>>,
    store: Arc<Mutex<Store>>,
}

impl<R> KeepWork<R> {
    fn attempts(&self) -> MutexGuard<'_, HashMap<Inode, Attempts>> {
        return self.attempts.lock().unwrap_or_else(PoisonError::into_inner);
    }
}

impl<R: RemoteDrive> Work for KeepWork<R> {
    type Job = KeptFile;
    type Output = ();

    fn connectivity(&self) -> &Connectivity {
        return self.downloads.connectivity();
    }

    fn fail(
        &self,
        is_refused: bool,
        job: &KeptFile,
        reason: FailureReason,
    ) -> Result<bool, StateError> {
        let mut attempts = self.attempts();
        let before = attempts
            .get(&job.inode)
            .filter(|known| return known.file == *job)
            .map_or(0, |known| return known.count);
        let count = before.saturating_add(1);
        let is_given_up = is_refused || count >= MAX_ATTEMPTS;
        attempts.insert(
            job.inode,
            Attempts {
                count,
                file: job.clone(),
                given_up: is_given_up.then_some(reason),
            },
        );
        drop(attempts);
        return Ok(is_given_up);
    }

    fn forget_failures(&self) -> Result<(), StateError> {
        self.attempts().clear();
        return Ok(());
    }

    fn given_up(&self) -> Result<Vec<ItemFailure>, StateError> {
        return Ok(self
            .attempts()
            .values()
            .filter_map(|known| {
                return known.given_up.map(|reason| {
                    return ItemFailure {
                        name: known.file.name.clone(),
                        needs_user: true,
                        reason,
                        waiting: 0,
                    };
                });
            })
            .collect());
    }

    fn ready(&self) -> Result<Ready<KeptFile>, StateError> {
        let missing = locked(&self.store, |store| {
            return store.pinned_missing();
        })
        .or_error()?;
        let mut jobs: Vec<KeptFile> = missing.iter().map(KeptFile::of).collect();
        let mut attempts = self.attempts();
        // Downloaded, not kept any more, or changed on Drive: its failures are over.
        let wanted: HashMap<Inode, &KeptFile> = jobs.iter().map(|file| return (file.inode, file)).collect();
        attempts.retain(|inode, known| return wanted.get(inode) == Some(&&known.file));
        jobs.retain(|file| {
            return attempts
                .get(&file.inode)
                .is_none_or(|known| return known.given_up.is_none());
        });
        drop(attempts);
        return Ok(Ready { jobs, next: None });
    }

    async fn run(
        &self,
        job: &KeptFile,
    ) -> Result<Option<()>, Failure> {
        let found = locked(&self.store, |store| {
            return store.get(job.inode);
        })
        .map_err(|error| return Failure::new(&error, FailureReason::LocalState))
        .or_error()?;
        let wanted = found.filter(|node| {
            return node.pinned && !node.is_cached() && !node.has_local_content();
        });
        let node = match wanted {
            None => return Ok(None),
            Some(node) => node,
        };
        match self.downloads.ensure_cached(&node).await {
            Err(ContentError::Download(error)) if error.cause == RemoteCause::Cancelled => return Ok(None),
            Err(error) => return Err(failure_of(&error)),
            Ok(()) => return Ok(Some(())),
        }
    }
}

/// One version of a kept file. Another version on Drive starts again without the failures.
#[derive(Clone, Debug, PartialEq, Eq)]
struct KeptFile {
    inode: Inode,
    key: Option<ContentKey>,
    name: String,
    size: u64,
}

impl KeptFile {
    fn of(node: &Node) -> Self {
        return Self {
            inode: node.inode,
            key: node.content_key(),
            name: node.shown_name(),
            size: node.size,
        };
    }
}

impl Job for KeptFile {
    type Id = Inode;
    type Target = Inode;

    fn id(&self) -> Inode {
        return self.inode;
    }

    fn name(&self) -> String {
        return self.name.clone();
    }

    fn size(&self) -> Option<u64> {
        return Some(self.size);
    }

    fn target(&self) -> Inode {
        return self.inode;
    }
}

/// The setting that stops keeping an item: remove its own pin.
/// If its folder is kept too, only "free up space" stops it.
#[must_use = "it only gives the setting: the caller must store it"]
pub fn released(
    own: Pin,
    parent_kept: bool,
) -> Pin {
    if own == Pin::Pinned && !parent_kept {
        return Pin::Inherit;
    }
    return Pin::OnlineOnly;
}

fn failure_of(error: &ContentError) -> Failure {
    match error {
        ContentError::Download(error) => return Failure::of_drive(error),
        ContentError::Io(_) => return Failure::new(error, FailureReason::LocalFile),
        ContentError::NoContent => return Failure::new(error, FailureReason::DriveError),
        ContentError::Store(_) => return Failure::new(error, FailureReason::LocalState),
    }
}

/// Whether the folder of `node` is kept on this device.
fn is_parent_kept(
    node: &Node,
    store: &Store,
) -> Result<bool, StateError> {
    match node.parent_inode {
        None => return Ok(false),
        Some(parent_inode) => {
            let parent = store.get(parent_inode).or_error()?;
            return Ok(parent.is_some_and(|folder| return folder.pinned));
        }
    }
}

/// The pin of `inode` that stops keeping it (see [`released`]).
fn released_pin(
    inode: Inode,
    store: &Store,
) -> Result<Pin, StateError> {
    let found = store.get(inode).or_error()?;
    let node = found.ok_or(StateError::UnknownNode(inode)).or_error()?;
    let parent_kept = is_parent_kept(&node, store).or_error()?;
    return Ok(released(node.pin, parent_kept));
}

#[cfg(test)]
mod tests {
    use std::fs;

    use futures_util::FutureExt as _;
    use tokio::runtime::Handle;

    use super::*;
    use crate::sync::initial_load;
    use crate::sync::poll_changes;
    use crate::testing::FakeDrive;
    use crate::testing::ROOT_ID;
    use crate::testing::local_names;

    struct Fixture {
        changed: Arc<Notify>,
        dir: tempfile::TempDir,
        drive: Arc<FakeDrive>,
        keeper: PinKeeper<FakeDrive>,
        store: Arc<Mutex<Store>>,
    }

    impl Fixture {
        fn cached(
            &self,
            path: &[&str],
        ) -> bool {
            return self
                .store
                .lock()
                .unwrap()
                .resolve(&local_names(path))
                .unwrap()
                .unwrap()
                .is_cached();
        }

        fn inode(
            &self,
            path: &[&str],
        ) -> Inode {
            return self
                .store
                .lock()
                .unwrap()
                .resolve(&local_names(path))
                .unwrap()
                .unwrap()
                .inode;
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_file_that_drive_refuses_is_shown_until_a_new_try() {
        let fixture = fixture().await;
        let docs = fixture.inode(&["Documents"]);
        fixture.keeper.set_pin(docs, Pin::Pinned).unwrap();
        let inode = fixture.inode(&["Documents", "a.txt"]);
        let node = fixture.store.lock().unwrap().get(inode).unwrap().unwrap();
        let file = KeptFile::of(&node);
        let work = fixture.keeper.worker.work();
        assert!(work.fail(true, &file, FailureReason::AccessDenied).unwrap());
        assert_eq!(
            fixture.keeper.pass().await,
            1,
            "the other file"
        );
        let failures = fixture.keeper.failures().unwrap();
        assert_eq!(
            failures,
            [ItemFailure {
                name: "a.txt".to_owned(),
                needs_user: true,
                reason: FailureReason::AccessDenied,
                waiting: 0,
            }]
        );

        fixture.keeper.retry().unwrap();
        assert_eq!(fixture.keeper.pass().await, 1);
        assert_eq!(fixture.keeper.failures().unwrap(), []);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_lost_network_is_not_a_failure_of_the_files() {
        let fixture = fixture().await;
        fixture.drive.fail_downloads(true);
        let docs = fixture.inode(&["Documents"]);
        fixture.keeper.set_pin(docs, Pin::Pinned).unwrap();
        assert_eq!(fixture.keeper.pass().await, 0);
        assert_eq!(fixture.keeper.failures().unwrap(), []);

        fixture.drive.fail_downloads(false);
        assert_eq!(fixture.keeper.pass().await, 2);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_store_error_is_shown() {
        let fixture = fixture().await;
        fixture.store.lock().unwrap().break_for_tests();
        fixture.keeper.pass().await;
        let failures = fixture.keeper.failures().unwrap();
        assert_eq!(
            failures[0].reason,
            FailureReason::LocalState
        );
        let woken = fixture.changed.notified().now_or_never();
        assert!(
            woken.is_some(),
            "a new failure is shown"
        );
    }

    async fn fixture() -> Fixture {
        let drive = Arc::new(FakeDrive::default());
        let docs = drive.add_folder("Documents", &ROOT_ID);
        drive.create_file(b"aaaa", "a.txt", &docs);
        drive.create_file(b"bbbb", "b.txt", &docs);
        drive.create_file(b"other", "other.txt", &ROOT_ID);
        let store = Arc::new(Mutex::new(
            Store::open_in_memory().unwrap(),
        ));
        initial_load(&*drive, &store).await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        let downloads = Arc::new(
            Downloads::new(
                dir.path().to_path_buf(),
                Handle::current(),
                1 << 20,
                Arc::clone(&drive),
                Arc::clone(&store),
            )
            .unwrap(),
        );
        let changed = Arc::new(Notify::new());
        let keeper = PinKeeper::new(
            Arc::clone(&changed),
            2,
            downloads,
            Arc::clone(&store),
        );
        return Fixture {
            changed,
            dir,
            drive,
            keeper,
            store,
        };
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn freeing_deletes_local_content_at_once() {
        let fixture = fixture().await;
        let docs = fixture.inode(&["Documents"]);
        fixture.keeper.set_pin(docs, Pin::Pinned).unwrap();
        fixture.keeper.pass().await;
        let blobs = || return fs::read_dir(fixture.dir.path()).unwrap().count();
        assert_eq!(blobs(), 2);

        fixture.keeper.set_pin(docs, Pin::OnlineOnly).unwrap();
        assert!(!fixture.cached(&["Documents", "a.txt"]));
        assert_eq!(blobs(), 0);
        assert_eq!(
            fixture.keeper.pass().await,
            0,
            "online-only content is not fetched"
        );
    }

    fn pin_of(
        fixture: &Fixture,
        path: &[&str],
    ) -> Pin {
        return fixture
            .store
            .lock()
            .unwrap()
            .resolve(&local_names(path))
            .unwrap()
            .unwrap()
            .pin;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn pinning_downloads_the_folder_and_follows_remote_changes() {
        let fixture = fixture().await;
        fixture
            .keeper
            .set_pin(
                fixture.inode(&["Documents"]),
                Pin::Pinned,
            )
            .unwrap();
        assert_eq!(fixture.keeper.pass().await, 2);
        assert!(fixture.cached(&["Documents", "a.txt"]) && fixture.cached(&["Documents", "b.txt"]));
        assert!(
            !fixture.cached(&["other.txt"]),
            "outside the pinned folder"
        );

        // A new file and an edit in the pinned folder are fetched by the next pass.
        let docs_id = fixture
            .store
            .lock()
            .unwrap()
            .resolve(&local_names(&["Documents"]))
            .unwrap()
            .unwrap()
            .drive_id();
        fixture.drive.create_file(b"cccc", "c.txt", &docs_id);
        let a_id = fixture
            .store
            .lock()
            .unwrap()
            .resolve(&local_names(&["Documents", "a.txt"]))
            .unwrap()
            .unwrap()
            .drive_id();
        fixture.drive.update_content(b"a2", &a_id);
        poll_changes(&*fixture.drive, &fixture.store).await.unwrap();
        assert!(!fixture.cached(&["Documents", "a.txt"]));
        assert_eq!(fixture.keeper.pass().await, 2);
        assert!(fixture.cached(&["Documents", "a.txt"]) && fixture.cached(&["Documents", "c.txt"]));

        // Nothing left to do.
        assert_eq!(fixture.keeper.pass().await, 0);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_keep_box_pins_and_releases() {
        let fixture = fixture().await;
        let docs = fixture.inode(&["Documents"]);
        let file = fixture.inode(&["Documents", "a.txt"]);
        fixture.keeper.set_kept(docs, true).unwrap();
        assert_eq!(
            pin_of(&fixture, &["Documents"]),
            Pin::Pinned
        );
        // Inside the kept folder: unchecking frees the file.
        fixture.keeper.set_kept(file, false).unwrap();
        assert_eq!(
            pin_of(&fixture, &["Documents", "a.txt"]),
            Pin::OnlineOnly
        );
        // The folder itself: back to following its parent.
        fixture.keeper.set_kept(docs, false).unwrap();
        assert_eq!(
            pin_of(&fixture, &["Documents"]),
            Pin::Inherit
        );
    }

    #[test]
    fn unchecking_follows_the_folder_again_unless_the_folder_is_kept() {
        assert_eq!(
            released(Pin::Pinned, false),
            Pin::Inherit
        );
        assert_eq!(
            released(Pin::Pinned, true),
            Pin::OnlineOnly
        );
        assert_eq!(
            released(Pin::Inherit, true),
            Pin::OnlineOnly
        );
    }
}
