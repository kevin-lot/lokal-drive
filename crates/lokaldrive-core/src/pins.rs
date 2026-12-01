//! Keeps pinned content on this device (`PLAN.md` §5.2).
//!
//! The keeper downloads every pinned file whose current content is missing: after a pin, after
//! remote changes (new or edited files in a pinned folder), and periodically to retry failures
//! (offline, quota…).

use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime};

use tokio::sync::{Notify, Semaphore};
use tokio::task::JoinSet;

use crate::cache::{CacheError, Downloads};
use crate::remote::RemoteDrive;
use crate::store::{Inode, Pin, Store, StoreError};

/// Failures kept for `status`.
const MAX_REPORTED_FAILURES: usize = 20;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct KeeperReport {
    /// Files downloaded by the last pass.
    pub downloaded: usize,
    /// `(name, error)` of files the last pass could not download.
    pub failures: Vec<(String, String)>,
    pub last_pass: Option<SystemTime>,
}

pub struct PinKeeper<R> {
    store: Arc<Mutex<Store>>,
    downloads: Arc<Downloads<R>>,
    concurrency: usize,
    wake: Notify,
    report: Mutex<KeeperReport>,
}

impl<R: RemoteDrive> PinKeeper<R> {
    pub fn new(store: Arc<Mutex<Store>>, downloads: Arc<Downloads<R>>, concurrency: usize) -> Self {
        Self {
            store,
            downloads,
            concurrency: concurrency.max(1),
            wake: Notify::new(),
            report: Mutex::default(),
        }
    }

    fn store(&self) -> MutexGuard<'_, Store> {
        self.store.lock().expect("store mutex poisoned")
    }

    /// Requests a pass (after remote changes or a pin).
    pub fn wake(&self) {
        self.wake.notify_one();
    }

    #[must_use]
    pub fn report(&self) -> KeeperReport {
        self.report.lock().expect("report mutex poisoned").clone()
    }

    /// Applies a pin setting and its immediate effect: `OnlineOnly` frees the content at once,
    /// `Inherit` makes it evictable, `Pinned` schedules the downloads.
    pub fn set_pin(&self, inode: Inode, pin: Pin) -> Result<(), PinError> {
        self.store().set_pin(inode, pin)?;
        match pin {
            Pin::OnlineOnly => self.downloads.free(inode)?,
            Pin::Inherit => self.downloads.evict(0)?,
            Pin::Pinned => {}
        }
        self.wake();
        Ok(())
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
                Some(parent) => store.get(parent)?.is_some_and(|p| p.pinned),
                None => false,
            };
            released(node.pin, parent_kept)
        };
        self.set_pin(inode, pin)
    }

    /// Runs passes forever: on every wake-up, and every `retry` to recover from failures.
    pub async fn run(self: Arc<Self>, retry: Duration) {
        loop {
            self.pass().await;
            tokio::select! {
                () = self.wake.notified() => {}
                () = tokio::time::sleep(retry) => {}
            }
        }
    }

    /// Downloads every pinned file whose current content is missing.
    pub async fn pass(&self) -> KeeperReport {
        let missing = match self.store().pinned_missing() {
            Ok(missing) => missing,
            Err(e) => {
                tracing::error!("cannot list pinned files: {e}");
                return self.report();
            }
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
        let mut report = KeeperReport {
            last_pass: Some(SystemTime::now()),
            ..KeeperReport::default()
        };
        while let Some(joined) = tasks.join_next().await {
            match joined {
                Ok((_, Ok(()))) => report.downloaded += 1,
                Ok((name, Err(e))) => {
                    if report.failures.len() < MAX_REPORTED_FAILURES {
                        report.failures.push((name, e.to_string()));
                    }
                }
                Err(e) => tracing::error!("pinned download task failed: {e}"),
            }
        }
        if !report.failures.is_empty() {
            tracing::warn!(
                failed = report.failures.len(),
                "some pinned files are not downloaded yet"
            );
        }
        *self.report.lock().expect("report mutex poisoned") = report.clone();
        report
    }
}

/// The setting that stops keeping an item: removing its own pin, unless its folder is kept
/// too, in which case only freeing the item stops it from being kept.
#[must_use]
pub fn released(own: Pin, parent_kept: bool) -> Pin {
    if own == Pin::Pinned && !parent_kept {
        return Pin::Inherit;
    }
    Pin::OnlineOnly
}

#[derive(Debug, thiserror::Error)]
pub enum PinError {
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Cache(#[from] CacheError),
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sync::{initial_sync, poll_changes};
    use crate::testing::{FakeDrive, ROOT_ID};

    struct Fixture {
        drive: Arc<FakeDrive>,
        store: Arc<Mutex<Store>>,
        keeper: PinKeeper<FakeDrive>,
        dir: tempfile::TempDir,
    }

    async fn fixture() -> Fixture {
        let drive = Arc::new(FakeDrive::default());
        let docs = drive.create_folder(ROOT_ID, "Documents");
        drive.create_file(&docs, "a.txt", b"aaaa");
        drive.create_file(&docs, "b.txt", b"bbbb");
        drive.create_file(ROOT_ID, "other.txt", b"other");
        let store = Arc::new(Mutex::new(Store::open_in_memory().unwrap()));
        initial_sync(&*drive, &store).await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        let downloads = Arc::new(
            Downloads::new(
                Arc::clone(&drive),
                Arc::clone(&store),
                dir.path().to_path_buf(),
                1 << 20,
                tokio::runtime::Handle::current(),
            )
            .unwrap(),
        );
        let keeper = PinKeeper::new(Arc::clone(&store), downloads, 2);
        Fixture {
            drive,
            store,
            keeper,
            dir,
        }
    }

    impl Fixture {
        fn inode(&self, path: &[&str]) -> Inode {
            self.store
                .lock()
                .unwrap()
                .resolve(path)
                .unwrap()
                .unwrap()
                .inode
        }

        fn cached(&self, path: &[&str]) -> bool {
            self.store
                .lock()
                .unwrap()
                .resolve(path)
                .unwrap()
                .unwrap()
                .is_cached()
        }
    }

    fn pin_of(f: &Fixture, path: &[&str]) -> Pin {
        f.store.lock().unwrap().resolve(path).unwrap().unwrap().pin
    }

    #[test]
    fn unchecking_follows_the_folder_again_unless_the_folder_is_kept() {
        assert_eq!(released(Pin::Pinned, false), Pin::Inherit);
        assert_eq!(released(Pin::Pinned, true), Pin::OnlineOnly);
        assert_eq!(released(Pin::Inherit, true), Pin::OnlineOnly);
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
        f.drive.create_file(&docs_id, "c.txt", b"cccc");
        let a_id = f
            .store
            .lock()
            .unwrap()
            .resolve(&["Documents", "a.txt"])
            .unwrap()
            .unwrap()
            .file_id;
        f.drive.update_content(&a_id, b"a2");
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
    async fn failures_are_reported_and_retried() {
        let f = fixture().await;
        f.drive.fail_downloads(true);
        f.keeper
            .set_pin(f.inode(&["Documents"]), Pin::Pinned)
            .unwrap();
        let report = f.keeper.pass().await;
        assert_eq!(report.downloaded, 0);
        assert_eq!(report.failures.len(), 2);
        assert_eq!(f.keeper.report(), report);

        f.drive.fail_downloads(false);
        assert_eq!(f.keeper.pass().await.downloaded, 2);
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
}
