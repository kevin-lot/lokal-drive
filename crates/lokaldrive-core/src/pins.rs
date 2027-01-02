//! Keeps the pinned content on this device: downloads each missing pinned file after a pin, after
//! a change, and after the failures as `Connectivity::wait_for_retry` tells.

use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::time::SystemTime;

use lokaldrive_exit::OrError as _;
use tokio::sync::Notify;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

use crate::api::RemoteDrive;
use crate::cache::ContentError;
use crate::cache::Downloads;
use crate::connectivity::ItemFailure;
use crate::connectivity::PassFailures;
use crate::connectivity::RetryDelay;
use crate::store::Store;
use crate::store::failure::StateError;
use crate::store::locked;
use crate::store::node::Node;
use crate::store::values::Inode;
use crate::store::values::Pin;

/// Failures kept for `status`.
const MAX_REPORTED_FAILURES: usize = 20;

#[derive(Debug, thiserror::Error)]
pub enum PinError {
    #[error(transparent)]
    Cache(#[from] ContentError),
    #[error(transparent)]
    Store(#[from] StateError),
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct KeeperReport {
    /// Files downloaded by the last pass.
    pub downloaded: usize,
    /// The kind of the failures of the last pass: it sets the wait before the next pass.
    pub failed: PassFailures,
    /// The files that the last pass could not download.
    pub failures: Vec<ItemFailure>,
    pub last_pass: Option<SystemTime>,
}

pub struct PinKeeper<R> {
    /// Woken when the failures of the report change: the daemon shows them.
    changed: Arc<Notify>,
    concurrency: usize,
    downloads: Arc<Downloads<R>>,
    report: Mutex<KeeperReport>,
    store: Arc<Mutex<Store>>,
    wake: Notify,
}

impl<R: RemoteDrive> PinKeeper<R> {
    pub fn new(
        changed: Arc<Notify>,
        concurrency: usize,
        downloads: Arc<Downloads<R>>,
        store: Arc<Mutex<Store>>,
    ) -> Self {
        return Self {
            changed,
            concurrency: concurrency.max(1),
            downloads,
            report: Mutex::default(),
            store,
            wake: Notify::new(),
        };
    }

    /// Downloads every pinned file whose current content is missing.
    pub async fn pass(&self) -> KeeperReport {
        let mut report = KeeperReport {
            last_pass: Some(SystemTime::now()),
            ..KeeperReport::default()
        };
        let missing = match locked(&self.store, |store| {
            return store.pinned_missing();
        }) {
            Err(error) => {
                tracing::error!("cannot list pinned files: {error}");
                // A failure: the next pass comes after the retry delay, not only on a wake-up.
                report.failed.add(false);
                report.failures.push(ItemFailure::of_local_state(&error));
                return self.publish(report);
            }
            Ok(missing) => missing,
        };
        if !missing.is_empty() {
            tracing::info!(
                files = missing.len(),
                "downloading pinned files"
            );
        }
        let semaphore = Arc::new(Semaphore::new(self.concurrency));
        let mut tasks = JoinSet::new();
        for node in missing {
            let downloads = Arc::clone(&self.downloads);
            let semaphore = Arc::clone(&semaphore);
            tasks.spawn(async move {
                let _permit = semaphore.acquire_owned().await;
                let result = downloads.ensure_cached(&node).await;
                return (node.shown_name(), result);
            });
        }
        while let Some(joined) = tasks.join_next().await {
            match joined {
                Ok((_, Ok(()))) => report.downloaded = report.downloaded.saturating_add(1),
                Ok((name, Err(error))) => {
                    report
                        .failed
                        .add(matches!(&error, ContentError::Download(error) if error.no_answer));
                    if report.failures.len() < MAX_REPORTED_FAILURES {
                        report.failures.push(ItemFailure {
                            name,
                            message: error.to_string(),
                        });
                    }
                }
                Err(error) => {
                    tracing::error!("pinned download task failed: {error}");
                    report.failed.add(false);
                }
            }
        }
        if !report.failures.is_empty() {
            tracing::warn!(
                failed = report.failures.len(),
                "some pinned files are not downloaded yet"
            );
        }
        return self.publish(report);
    }

    #[must_use = "it only reads the last report"]
    pub fn report(&self) -> KeeperReport {
        return self.report.lock().unwrap_or_else(PoisonError::into_inner).clone();
    }

    /// Runs passes forever: on every wake-up, and after failures when a new try can work.
    pub async fn run(self: Arc<Self>) -> ! {
        let mut delay = RetryDelay::default();
        loop {
            let failures = self.pass().await.failed;
            self.downloads
                .connectivity()
                .wait_for_retry(&mut delay, failures, &self.wake)
                .await;
        }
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
        let pin = locked(&self.store, |store| {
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
        locked(&self.store, |store| {
            return store.set_pin(inode, pin);
        })
        .or_error()?;
        match pin {
            Pin::Inherit => self.downloads.evict().or_error()?,
            Pin::OnlineOnly => self.downloads.free(inode).or_error()?,
            Pin::Pinned => {}
        }
        self.wake();
        return Ok(());
    }

    /// Requests a pass (after remote changes or a pin).
    pub fn wake(&self) {
        self.wake.notify_one();
    }

    /// Keeps `report` for `status` and for the next wait, and returns it.
    fn publish(
        &self,
        mut report: KeeperReport,
    ) -> KeeperReport {
        // The downloads run in parallel: without a sort, the same failures differ at each pass.
        report.failures.sort();
        let mut kept = self.report.lock().unwrap_or_else(PoisonError::into_inner);
        let shown = kept.failures != report.failures;
        *kept = report.clone();
        drop(kept);
        if shown {
            self.changed.notify_one();
        }
        return report;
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
    async fn a_store_error_is_a_failure_of_the_pass() {
        let fixture = fixture().await;
        fixture.store.lock().unwrap().break_for_tests();
        let report = fixture.keeper.pass().await;
        assert_eq!(report.failed, PassFailures::Answered);
        assert_eq!(report.failures[0].name, "(local state)");
        assert_eq!(fixture.keeper.report(), report);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn failures_are_reported_and_retried() {
        let fixture = fixture().await;
        fixture.drive.fail_downloads(true);
        fixture
            .keeper
            .set_pin(
                fixture.inode(&["Documents"]),
                Pin::Pinned,
            )
            .unwrap();
        let report = fixture.keeper.pass().await;
        assert_eq!(report.downloaded, 0);
        assert_eq!(report.failures.len(), 2);
        assert_eq!(report.failed, PassFailures::NoAnswer);
        assert_eq!(fixture.keeper.report(), report);
        let woken = || return fixture.changed.notified().now_or_never().is_some();
        assert!(woken(), "new failures are shown");
        fixture.keeper.pass().await;
        assert!(
            !woken(),
            "the same failures: nothing new to show"
        );

        fixture.drive.fail_downloads(false);
        assert_eq!(
            fixture.keeper.pass().await.downloaded,
            2
        );
        assert!(woken(), "the failures are gone");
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
            fixture.keeper.pass().await.downloaded,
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
        let report = fixture.keeper.pass().await;
        assert_eq!(report.downloaded, 2);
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
        assert_eq!(
            fixture.keeper.pass().await.downloaded,
            2
        );
        assert!(fixture.cached(&["Documents", "a.txt"]) && fixture.cached(&["Documents", "c.txt"]));

        // Nothing left to do.
        assert_eq!(
            fixture.keeper.pass().await,
            KeeperReport {
                last_pass: fixture.keeper.report().last_pass,
                ..KeeperReport::default()
            }
        );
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
