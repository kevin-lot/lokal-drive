//! Keeps the pinned content on this device.
//! The keeper downloads each missing pinned file: after a pin, after a change, and after the
//! failures as `Connectivity::wait_for_retry` tells.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::SystemTime;

use tokio::sync::{Notify, Semaphore};
use tokio::task::JoinSet;

use crate::cache::{CacheError, Downloads};
use crate::connectivity::{PassFailures, RetryDelay};
use crate::remote::RemoteDrive;
use crate::store::{Inode, Pin, Store, StoreError};

/// Failures kept for `status`.
const MAX_REPORTED_FAILURES: usize = 20;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct KeeperReport {
    /// Files downloaded by the last pass.
    pub downloaded: usize,
    /// The kind of the failures of the last pass: it sets the wait before the next pass.
    pub failed: PassFailures,
    /// `(name, error)` of files the last pass could not download.
    pub failures: Vec<(String, String)>,
    pub last_pass: Option<SystemTime>,
}

#[derive(Debug, thiserror::Error)]
pub enum PinError {
    #[error(transparent)]
    Cache(#[from] CacheError),
    #[error(transparent)]
    Store(#[from] StoreError),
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
        Self {
            changed,
            concurrency: concurrency.max(1),
            downloads,
            report: Mutex::default(),
            store,
            wake: Notify::new(),
        }
    }

    /// Downloads every pinned file whose current content is missing.
    pub async fn pass(&self) -> KeeperReport {
        let mut report = KeeperReport {
            last_pass: Some(SystemTime::now()),
            ..KeeperReport::default()
        };
        let missing = match self.store().pinned_missing() {
            Err(e) => {
                tracing::error!("cannot list pinned files: {e}");
                // A failure: the next pass comes after the retry delay, not only on a wake-up.
                report.failed.add(false);
                report
                    .failures
                    .push(("(local state)".to_owned(), e.to_string()));
                return self.publish(report);
            }
            Ok(missing) => missing,
        };
        if !missing.is_empty() {
            tracing::info!(files = missing.len(), "downloading pinned files");
        }
        let semaphore = Arc::new(Semaphore::new(self.concurrency));
        let mut tasks = JoinSet::new();
        for node in missing {
            let downloads = Arc::clone(&self.downloads);
            let semaphore = Arc::clone(&semaphore);
            tasks.spawn(async move {
                let _permit = semaphore.acquire_owned().await;
                let result = downloads.ensure_cached(&node).await;
                (node.local_name.unwrap_or(node.name), result)
            });
        }
        while let Some(joined) = tasks.join_next().await {
            match joined {
                Ok((_, Ok(()))) => report.downloaded += 1,
                Ok((name, Err(e))) => {
                    report
                        .failed
                        .add(matches!(&e, CacheError::Download(e) if e.no_answer));
                    if report.failures.len() < MAX_REPORTED_FAILURES {
                        report.failures.push((name, e.to_string()));
                    }
                }
                Err(e) => {
                    tracing::error!("pinned download task failed: {e}");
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
        self.publish(report)
    }

    #[must_use]
    pub fn report(&self) -> KeeperReport {
        self.report
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Runs passes forever: on every wake-up, and after failures when a new try can work.
    pub async fn run(self: Arc<Self>) {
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
    pub fn set_kept(&self, inode: Inode, kept: bool) -> Result<(), PinError> {
        if kept {
            return self.set_pin(inode, Pin::Pinned);
        }
        let pin = {
            let store = self.store();
            let node = store.get(inode)?.ok_or(StoreError::UnknownNode(inode))?;
            let parent_kept = match node.parent_inode {
                None => false,
                Some(parent) => store.get(parent)?.is_some_and(|p| p.pinned),
            };
            released(node.pin, parent_kept)
        };
        self.set_pin(inode, pin)
    }

    /// Applies a pin setting and its immediate effect: `OnlineOnly` frees the content at once,
    /// `Inherit` makes it evictable, `Pinned` schedules the downloads.
    pub fn set_pin(&self, inode: Inode, pin: Pin) -> Result<(), PinError> {
        self.store().set_pin(inode, pin)?;
        match pin {
            Pin::Inherit => self.downloads.evict(0)?,
            Pin::OnlineOnly => self.downloads.free(inode)?,
            Pin::Pinned => {}
        }
        self.wake();
        Ok(())
    }

    /// Requests a pass (after remote changes or a pin).
    pub fn wake(&self) {
        self.wake.notify_one();
    }

    /// Keeps `report` for `status` and for the next wait, and returns it.
    fn publish(&self, mut report: KeeperReport) -> KeeperReport {
        // The downloads run in parallel: without a sort, the same failures differ at each pass.
        report.failures.sort();
        let mut kept = self.report.lock().unwrap_or_else(PoisonError::into_inner);
        let shown = kept.failures != report.failures;
        *kept = report.clone();
        drop(kept);
        if shown {
            self.changed.notify_one();
        }
        report
    }

    fn store(&self) -> MutexGuard<'_, Store> {
        self.store.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The setting that stops keeping an item: remove its own pin.
/// If its folder is kept too, only "free up space" stops it.
#[must_use]
pub fn released(own: Pin, parent_kept: bool) -> Pin {
    if own == Pin::Pinned && !parent_kept {
        return Pin::Inherit;
    }
    Pin::OnlineOnly
}

#[cfg(test)]
mod tests {
    use futures_util::FutureExt as _;

    use super::*;
    use crate::sync::{initial_sync, poll_changes};
    use crate::testing::{FakeDrive, ROOT_ID};

    struct Fixture {
        changed: Arc<Notify>,
        dir: tempfile::TempDir,
        drive: Arc<FakeDrive>,
        keeper: PinKeeper<FakeDrive>,
        store: Arc<Mutex<Store>>,
    }

    impl Fixture {
        fn cached(&self, path: &[&str]) -> bool {
            self.store
                .lock()
                .unwrap()
                .resolve(path)
                .unwrap()
                .unwrap()
                .is_cached()
        }

        fn inode(&self, path: &[&str]) -> Inode {
            self.store
                .lock()
                .unwrap()
                .resolve(path)
                .unwrap()
                .unwrap()
                .inode
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_store_error_is_a_failure_of_the_pass() {
        let f = fixture().await;
        f.store.lock().unwrap().break_for_tests();
        let report = f.keeper.pass().await;
        assert_eq!(report.failed, PassFailures::Answered);
        assert_eq!(report.failures[0].0, "(local state)");
        assert_eq!(f.keeper.report(), report);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn failures_are_reported_and_retried() {
        let f = fixture().await;
        f.drive.fail_downloads(true);
        f.keeper
            .set_pin(f.inode(&["Documents"]), Pin::Pinned)
            .unwrap();
        let report = f.keeper.pass().await;
        assert_eq!(report.downloaded, 0);
        assert_eq!(report.failures.len(), 2);
        assert_eq!(report.failed, PassFailures::NoAnswer);
        assert_eq!(f.keeper.report(), report);
        let woken = || f.changed.notified().now_or_never().is_some();
        assert!(woken(), "new failures are shown");
        f.keeper.pass().await;
        assert!(!woken(), "the same failures: nothing new to show");

        f.drive.fail_downloads(false);
        assert_eq!(f.keeper.pass().await.downloaded, 2);
        assert!(woken(), "the failures are gone");
    }

    async fn fixture() -> Fixture {
        let drive = Arc::new(FakeDrive::default());
        let docs = drive.create_folder("Documents", ROOT_ID);
        drive.create_file(b"aaaa", "a.txt", &docs);
        drive.create_file(b"bbbb", "b.txt", &docs);
        drive.create_file(b"other", "other.txt", ROOT_ID);
        let store = Arc::new(Mutex::new(Store::open_in_memory().unwrap()));
        initial_sync(&*drive, &store).await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        let downloads = Arc::new(
            Downloads::new(
                dir.path().to_path_buf(),
                tokio::runtime::Handle::current(),
                1 << 20,
                Arc::clone(&drive),
                Arc::clone(&store),
            )
            .unwrap(),
        );
        let changed = Arc::new(Notify::new());
        let keeper = PinKeeper::new(Arc::clone(&changed), 2, downloads, Arc::clone(&store));
        Fixture {
            changed,
            dir,
            drive,
            keeper,
            store,
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn freeing_deletes_local_content_at_once() {
        let f = fixture().await;
        let docs = f.inode(&["Documents"]);
        f.keeper.set_pin(docs, Pin::Pinned).unwrap();
        f.keeper.pass().await;
        let blobs = || std::fs::read_dir(f.dir.path()).unwrap().count();
        assert_eq!(blobs(), 2);

        f.keeper.set_pin(docs, Pin::OnlineOnly).unwrap();
        assert!(!f.cached(&["Documents", "a.txt"]));
        assert_eq!(blobs(), 0);
        assert_eq!(
            f.keeper.pass().await.downloaded,
            0,
            "online-only content is not fetched"
        );
    }

    fn pin_of(f: &Fixture, path: &[&str]) -> Pin {
        f.store.lock().unwrap().resolve(path).unwrap().unwrap().pin
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn pinning_downloads_the_folder_and_follows_remote_changes() {
        let f = fixture().await;
        f.keeper
            .set_pin(f.inode(&["Documents"]), Pin::Pinned)
            .unwrap();
        let report = f.keeper.pass().await;
        assert_eq!(report.downloaded, 2);
        assert!(f.cached(&["Documents", "a.txt"]) && f.cached(&["Documents", "b.txt"]));
        assert!(!f.cached(&["other.txt"]), "outside the pinned folder");

        // A new file and an edit in the pinned folder are fetched by the next pass.
        let docs_id = f
            .store
            .lock()
            .unwrap()
            .resolve(&["Documents"])
            .unwrap()
            .unwrap()
            .file_id;
        f.drive.create_file(b"cccc", "c.txt", &docs_id);
        let a_id = f
            .store
            .lock()
            .unwrap()
            .resolve(&["Documents", "a.txt"])
            .unwrap()
            .unwrap()
            .file_id;
        f.drive.update_content(b"a2", &a_id);
        poll_changes(&*f.drive, &f.store).await.unwrap();
        assert!(!f.cached(&["Documents", "a.txt"]));
        assert_eq!(f.keeper.pass().await.downloaded, 2);
        assert!(f.cached(&["Documents", "a.txt"]) && f.cached(&["Documents", "c.txt"]));

        // Nothing left to do.
        assert_eq!(
            f.keeper.pass().await,
            KeeperReport {
                last_pass: f.keeper.report().last_pass,
                ..KeeperReport::default()
            }
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_keep_box_pins_and_releases() {
        let f = fixture().await;
        let docs = f.inode(&["Documents"]);
        let a = f.inode(&["Documents", "a.txt"]);
        f.keeper.set_kept(docs, true).unwrap();
        assert_eq!(pin_of(&f, &["Documents"]), Pin::Pinned);
        // Inside the kept folder: unchecking frees the file.
        f.keeper.set_kept(a, false).unwrap();
        assert_eq!(pin_of(&f, &["Documents", "a.txt"]), Pin::OnlineOnly);
        // The folder itself: back to following its parent.
        f.keeper.set_kept(docs, false).unwrap();
        assert_eq!(pin_of(&f, &["Documents"]), Pin::Inherit);
    }

    #[test]
    fn unchecking_follows_the_folder_again_unless_the_folder_is_kept() {
        assert_eq!(released(Pin::Pinned, false), Pin::Inherit);
        assert_eq!(released(Pin::Pinned, true), Pin::OnlineOnly);
        assert_eq!(released(Pin::Inherit, true), Pin::OnlineOnly);
    }
}
