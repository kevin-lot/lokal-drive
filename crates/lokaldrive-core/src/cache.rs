//! Content cache: on-demand downloads, readable while in progress, and LRU eviction.
//!
//! Each file's content lives in `<dir>/<fileId>`. A download writes `<dir>/<fileId>.<n>.part`,
//! verifies the md5 announced by Drive, then renames it into place. Readers open the part file
//! as soon as the download starts and wait only for the bytes they need; since a rename keeps
//! the inode, their descriptor stays valid once the download completes.
//!
//! A download started for a reader is cancelled shortly after its last reader goes away (a
//! glance at a video must not fetch it whole). Downloads of pinned files are always completed.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write as _};
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::Duration;

use md5::{Digest, Md5};
use tokio::runtime::Handle;
use tokio::sync::{Notify, watch};

use crate::remote::RemoteDrive;
use crate::store::{Inode, Node, Store};

/// How long a download survives without readers (thumbnailers open and close files quickly).
pub const DEFAULT_CANCEL_GRACE: Duration = Duration::from_secs(10);

const CANCELLED: &str = "download cancelled: no more readers";

/// State of a running download.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Progress {
    /// Bytes written to the part file so far.
    Running(u64),
    Done,
    Failed(String),
}

/// A download that readers can wait on.
#[derive(Debug)]
pub struct Transfer {
    inode: Inode,
    progress: watch::Receiver<Progress>,
    content_key: String,
    part_path: PathBuf,
    handle: Handle,
    /// Open file handles reading this transfer.
    readers: AtomicUsize,
    /// Downloaded for a pinned file: never cancelled for lack of readers.
    keep: AtomicBool,
    cancel: Notify,
    cancel_grace: Duration,
    inflight: Weak<Inflight>,
}

impl Transfer {
    /// Blocks until bytes `[0, end)` are on disk, or the download ends.
    ///
    /// Must be called from a thread outside the async runtime (FUSE worker threads).
    pub fn wait_until(&self, end: u64) -> io::Result<()> {
        let mut rx = self.progress.clone();
        let reached = self.handle.block_on(rx.wait_for(|p| match p {
            Progress::Running(written) => *written >= end,
            Progress::Done | Progress::Failed(_) => true,
        }));
        let state = match reached {
            Ok(state) => state.clone(),
            Err(_) => Progress::Failed("download abandoned".to_owned()),
        };
        match state {
            Progress::Running(_) | Progress::Done => Ok(()),
            Progress::Failed(e) => Err(io::Error::other(e)),
        }
    }

    /// Waits for the end of the download.
    async fn finished(&self) -> Result<(), String> {
        let mut rx = self.progress.clone();
        let state = rx
            .wait_for(|p| !matches!(p, Progress::Running(_)))
            .await
            .map_or_else(
                |_| Progress::Failed("download abandoned".to_owned()),
                |p| p.clone(),
            );
        match state {
            Progress::Done => Ok(()),
            Progress::Failed(e) => Err(e),
            Progress::Running(_) => unreachable!("waited for completion"),
        }
    }

    #[must_use]
    pub fn progress(&self) -> Progress {
        self.progress.borrow().clone()
    }

    fn reader(self: &Arc<Self>) -> Reader {
        self.readers.fetch_add(1, Ordering::SeqCst);
        Reader(Arc::clone(self))
    }
}

/// A reader's hold on a transfer.
#[derive(Debug)]
pub struct Reader(Arc<Transfer>);

impl Deref for Reader {
    type Target = Transfer;

    fn deref(&self) -> &Transfer {
        &self.0
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        let transfer = &self.0;
        if transfer.readers.fetch_sub(1, Ordering::SeqCst) != 1
            || transfer.keep.load(Ordering::SeqCst)
        {
            return;
        }
        let transfer = Arc::clone(transfer);
        self.0.handle.spawn(async move {
            tokio::time::sleep(transfer.cancel_grace).await;
            let Some(inflight) = transfer.inflight.upgrade() else {
                return;
            };
            // Decided under the lock `open` holds while joining: a reader arriving now either
            // joined already (readers > 0) or will start a fresh download.
            let mut inflight = inflight.lock().expect("inflight mutex poisoned");
            let current = inflight
                .get(&transfer.inode)
                .is_some_and(|t| Arc::ptr_eq(t, &transfer));
            if current
                && transfer.readers.load(Ordering::SeqCst) == 0
                && !transfer.keep.load(Ordering::SeqCst)
            {
                inflight.remove(&transfer.inode);
                transfer.cancel.notify_one();
            }
        });
    }
}

/// Opened content of a file.
pub enum Content {
    /// Fully cached: plain reads.
    Local(File),
    /// Still downloading: wait on the transfer before reading.
    Downloading { file: File, transfer: Reader },
}

#[derive(Debug, thiserror::Error)]
pub enum CacheError {
    #[error("cache I/O error: {0}")]
    Io(#[from] io::Error),
    #[error(transparent)]
    Store(#[from] crate::store::StoreError),
    #[error("this item has no downloadable content")]
    NoContent,
    #[error("download failed: {0}")]
    Download(String),
}

/// Downloads and caches file contents.
pub struct Downloads<R> {
    remote: Arc<R>,
    store: Arc<Mutex<Store>>,
    dir: PathBuf,
    /// Budget of evictable content; changed live by the preferences.
    max_bytes: AtomicU64,
    handle: Handle,
    inflight: Arc<Inflight>,
    next_part: AtomicU64,
    cancel_grace: Duration,
}

impl<R: RemoteDrive> Downloads<R> {
    /// Creates the cache directory and removes parts left by an interrupted run.
    pub fn new(
        remote: Arc<R>,
        store: Arc<Mutex<Store>>,
        dir: PathBuf,
        max_bytes: u64,
        handle: Handle,
    ) -> io::Result<Self> {
        fs::create_dir_all(&dir)?;
        for entry in fs::read_dir(&dir)? {
            let path = entry?.path();
            // Interrupted downloads, and caches named by Drive ID before schema v3.
            let by_inode = path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
            if !by_inode && path.is_file() {
                fs::remove_file(path)?;
            }
        }
        Ok(Self {
            remote,
            store,
            dir,
            max_bytes: AtomicU64::new(max_bytes),
            handle,
            inflight: Arc::default(),
            next_part: AtomicU64::new(0),
            cancel_grace: DEFAULT_CANCEL_GRACE,
        })
    }

    /// Overrides how long a download survives without readers.
    #[must_use]
    pub fn with_cancel_grace(mut self, grace: Duration) -> Self {
        self.cancel_grace = grace;
        self
    }

    fn store(&self) -> MutexGuard<'_, Store> {
        self.store.lock().expect("store mutex poisoned")
    }

    fn inflight(&self) -> MutexGuard<'_, HashMap<Inode, Arc<Transfer>>> {
        self.inflight.lock().expect("inflight mutex poisoned")
    }

    /// Path of the local content of `inode`. Named by inode, which never changes (a local file
    /// keeps it when it gets its Drive ID) and is never reused.
    #[must_use]
    pub fn blob_path(&self, inode: Inode) -> PathBuf {
        self.dir.join(inode.to_string())
    }

    /// The cached content of `node`, if present and current.
    fn cached_file(&self, node: &Node) -> Result<Option<File>, CacheError> {
        let current = self.store().get(node.inode)?;
        if !current.as_ref().is_some_and(Node::is_cached) {
            return Ok(None);
        }
        match File::open(self.blob_path(node.inode)) {
            Ok(file) => {
                self.store().touch(node.inode)?;
                Ok(Some(file))
            }
            // Removed behind our back: forget it and download again.
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                self.store().clear_cached(node.inode)?;
                Ok(None)
            }
            Err(e) => Err(e.into()),
        }
    }

    /// The running transfer for this content, or a new one.
    fn transfer(
        self: &Arc<Self>,
        inflight: &mut HashMap<Inode, Arc<Transfer>>,
        node: &Node,
        key: String,
    ) -> io::Result<Arc<Transfer>> {
        if let Some(transfer) = inflight.get(&node.inode)
            && transfer.content_key == key
        {
            return Ok(Arc::clone(transfer));
        }
        let n = self.next_part.fetch_add(1, Ordering::Relaxed);
        let part_path = self.dir.join(format!("{}.{n}.part", node.inode));
        let writer = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&part_path)?;
        let (tx, rx) = watch::channel(Progress::Running(0));
        let transfer = Arc::new(Transfer {
            inode: node.inode,
            progress: rx,
            content_key: key,
            part_path,
            handle: self.handle.clone(),
            readers: AtomicUsize::new(0),
            keep: AtomicBool::new(false),
            cancel: Notify::new(),
            cancel_grace: self.cancel_grace,
            inflight: Arc::downgrade(&self.inflight),
        });
        inflight.insert(node.inode, Arc::clone(&transfer));
        let this = Arc::clone(self);
        let node = node.clone();
        let task_transfer = Arc::clone(&transfer);
        self.handle.spawn(async move {
            this.run(node, writer, tx, task_transfer).await;
        });
        Ok(transfer)
    }

    /// Opens the content of `node`, starting a download if it is not cached.
    pub fn open(self: &Arc<Self>, node: &Node) -> Result<Content, CacheError> {
        if node.has_local_content() {
            return Ok(Content::Local(File::open(self.blob_path(node.inode))?));
        }
        let key = node.content_key().ok_or(CacheError::NoContent)?;
        let mut inflight = self.inflight();
        if let Some(file) = self.cached_file(node)? {
            return Ok(Content::Local(file));
        }
        let transfer = self.transfer(&mut inflight, node, key)?;
        let file = File::open(&transfer.part_path)?;
        Ok(Content::Downloading {
            file,
            transfer: transfer.reader(),
        })
    }

    /// Makes sure the current content of `node` is cached, downloading it to completion
    /// even without readers (pinned files).
    pub async fn ensure_cached(self: &Arc<Self>, node: &Node) -> Result<(), CacheError> {
        let key = node.content_key().ok_or(CacheError::NoContent)?;
        let transfer = {
            let mut inflight = self.inflight();
            if self.cached_file(node)?.is_some() {
                return Ok(());
            }
            let transfer = self.transfer(&mut inflight, node, key)?;
            transfer.keep.store(true, Ordering::SeqCst);
            transfer
        };
        transfer.finished().await.map_err(CacheError::Download)
    }

    /// Reads a byte range straight from Drive, bypassing the cache (FUSE worker threads only).
    /// Used to serve reads far ahead of a running download, such as seeking in a video.
    pub fn read_range_blocking(&self, node: &Node, offset: u64, len: u64) -> io::Result<Vec<u8>> {
        self.handle
            .block_on(self.remote.read_range(&node.file_id, offset, len))
            .map_err(|e| io::Error::other(e.message))
    }

    /// Bytes already written by the download behind `transfer`.
    #[must_use]
    pub fn downloaded(transfer: &Transfer) -> Option<u64> {
        match transfer.progress() {
            Progress::Running(written) => Some(written),
            Progress::Done | Progress::Failed(_) => None,
        }
    }

    /// Lets the running downloads of `inodes` finish, even without readers (FUSE worker
    /// threads only). A reader can have all its bytes before its download is renamed into
    /// place: content about to become local must wait for that. A failed download leaves
    /// the content absent, as if it was never downloaded.
    pub fn settle_blocking(&self, inodes: &[Inode]) {
        let running: Vec<Arc<Transfer>> = {
            let inflight = self.inflight();
            inodes
                .iter()
                .filter_map(|inode| inflight.get(inode).cloned())
                .collect()
        };
        for transfer in running {
            transfer.keep.store(true, Ordering::SeqCst);
            if let Err(e) = self.handle.block_on(transfer.finished()) {
                tracing::warn!(inode = transfer.inode, "download not finished: {e}");
            }
        }
    }

    /// [`Self::ensure_cached`] for FUSE worker threads (outside the async runtime).
    pub fn ensure_cached_blocking(self: &Arc<Self>, node: &Node) -> Result<(), CacheError> {
        self.handle.block_on(self.ensure_cached(node))
    }

    async fn run(
        self: Arc<Self>,
        node: Node,
        writer: File,
        tx: watch::Sender<Progress>,
        transfer: Arc<Transfer>,
    ) {
        let result = tokio::select! {
            result = self.fetch(&node, writer, &tx) => result,
            () = transfer.cancel.notified() => Err(CANCELLED.to_owned()),
        };
        let mut inflight = self.inflight();
        let outcome = result.and_then(|size| {
            let blob = self.blob_path(node.inode);
            fs::rename(&transfer.part_path, &blob).map_err(|e| e.to_string())?;
            self.store()
                .set_cached(node.inode, &transfer.content_key, size)
                .map_err(|e| e.to_string())
        });
        if inflight
            .get(&node.inode)
            .is_some_and(|t| Arc::ptr_eq(t, &transfer))
        {
            inflight.remove(&node.inode);
        }
        drop(inflight);
        match outcome {
            Ok(()) => {
                tx.send_replace(Progress::Done);
                if let Err(e) = self.evict(node.inode) {
                    tracing::warn!("cache eviction failed: {e}");
                }
            }
            Err(e) => {
                log_failure(node.local_name.as_deref().unwrap_or(&node.name), &e);
                let _ = fs::remove_file(&transfer.part_path);
                tx.send_replace(Progress::Failed(e));
            }
        }
    }

    /// Streams the content into the part file, publishing progress; returns the size.
    async fn fetch(
        &self,
        node: &Node,
        mut writer: File,
        tx: &watch::Sender<Progress>,
    ) -> Result<u64, String> {
        let mut hasher = Md5::new();
        let mut written = 0u64;
        let mut sink = |chunk: &[u8]| -> io::Result<()> {
            writer.write_all(chunk)?;
            hasher.update(chunk);
            written += chunk.len() as u64;
            tx.send_replace(Progress::Running(written));
            Ok(())
        };
        self.remote
            .download(&node.file_id, &mut sink)
            .await
            .map_err(|e| e.message)?;
        // The rename must never expose a blob whose data is not on disk.
        writer.sync_data().map_err(|e| e.to_string())?;
        if let Some(expected) = &node.md5 {
            let actual = crate::hex(&hasher.finalize());
            if &actual != expected {
                return Err(format!(
                    "checksum mismatch (expected {expected}, got {actual})"
                ));
            }
        }
        Ok(written)
    }

    /// Budget of evictable content.
    #[must_use]
    pub fn max_bytes(&self) -> u64 {
        self.max_bytes.load(Ordering::Relaxed)
    }

    /// Changes the cache budget; a smaller one deletes the oldest content at once.
    pub fn set_max_bytes(&self, max: u64) -> Result<(), CacheError> {
        self.max_bytes.store(max, Ordering::Relaxed);
        self.evict(0)
    }

    /// Deletes least recently used unpinned content until it fits in the cache budget.
    /// Open files keep working: their descriptors outlive the unlink.
    pub fn evict(&self, keep: Inode) -> Result<(), CacheError> {
        let store = self.store();
        // Pinned content is not subject to the budget.
        let mut usage = store.evictable_usage()?;
        if usage <= self.max_bytes.load(Ordering::Relaxed) {
            return Ok(());
        }
        for entry in store.cached_lru()? {
            if usage <= self.max_bytes.load(Ordering::Relaxed) {
                break;
            }
            if entry.inode == keep {
                continue;
            }
            remove_if_exists(&self.blob_path(entry.inode))?;
            store.clear_cached(entry.inode)?;
            usage = usage.saturating_sub(entry.size);
            tracing::debug!(file_id = entry.file_id, "evicted from cache");
        }
        Ok(())
    }

    /// Deletes the cached content of `inode` and everything below it ("free up space").
    /// Open files keep working: their descriptors outlive the unlink.
    pub fn free(&self, inode: Inode) -> Result<(), CacheError> {
        let store = self.store();
        for entry in store.cached_in_subtree(inode)? {
            if store
                .get(entry.inode)?
                .is_some_and(|n| n.has_local_content())
            {
                continue; // never lose local work
            }
            remove_if_exists(&self.blob_path(entry.inode))?;
            store.clear_cached(entry.inode)?;
        }
        Ok(())
    }

    /// Deletes cached contents of items removed remotely or locally.
    pub fn drop_blobs(&self, inodes: &[Inode]) {
        for inode in inodes {
            if let Err(e) = remove_if_exists(&self.blob_path(*inode)) {
                tracing::warn!("cannot delete cached content of inode {inode}: {e}");
            }
        }
    }
}

type Inflight = Mutex<HashMap<Inode, Arc<Transfer>>>;

/// A cancelled download is expected (nobody reads it any more): only failures are warnings.
fn log_failure(name: &str, error: &str) {
    if error == CANCELLED {
        tracing::debug!(file = %name, "{error}");
        return;
    }
    tracing::warn!(file = %name, "download failed: {error}");
}

fn remove_if_exists(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use std::io::Read as _;
    use std::os::unix::fs::FileExt as _;

    use super::*;
    use crate::sync::{initial_sync, poll_changes};
    use crate::testing::{FakeDrive, ROOT_ID};

    struct Fixture {
        drive: Arc<FakeDrive>,
        store: Arc<Mutex<Store>>,
        downloads: Arc<Downloads<FakeDrive>>,
        dir: tempfile::TempDir,
        runtime: tokio::runtime::Runtime,
    }

    fn fixture(drive: FakeDrive, files: &[(&str, &[u8])], max_bytes: u64) -> Fixture {
        for (name, content) in files {
            drive.create_file(ROOT_ID, name, content);
        }
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let drive = Arc::new(drive);
        let store = Arc::new(Mutex::new(Store::open_in_memory().unwrap()));
        runtime.block_on(initial_sync(&*drive, &store)).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let downloads = Arc::new(
            Downloads::new(
                Arc::clone(&drive),
                Arc::clone(&store),
                dir.path().join("blobs"),
                max_bytes,
                runtime.handle().clone(),
            )
            .unwrap()
            .with_cancel_grace(std::time::Duration::from_millis(50)),
        );
        Fixture {
            drive,
            store,
            downloads,
            dir,
            runtime,
        }
    }

    impl Fixture {
        fn node(&self, name: &str) -> Node {
            let store = self.store.lock().unwrap();
            store.lookup(crate::ROOT_INODE, name).unwrap().unwrap()
        }

        fn read_all(&self, name: &str) -> Vec<u8> {
            let node = self.node(name);
            match self.downloads.open(&node).unwrap() {
                Content::Local(mut f) => {
                    let mut out = Vec::new();
                    f.read_to_end(&mut out).unwrap();
                    out
                }
                Content::Downloading { file, transfer } => {
                    transfer.wait_until(node.size).unwrap();
                    let mut out = vec![0; usize::try_from(node.size).unwrap()];
                    file.read_exact_at(&mut out, 0).unwrap();
                    out
                }
            }
        }

        fn wait_done(&self, name: &str) {
            let node = self.node(name);
            for _ in 0..200 {
                if self
                    .store
                    .lock()
                    .unwrap()
                    .get(node.inode)
                    .unwrap()
                    .unwrap()
                    .is_cached()
                {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            panic!("{name} never became cached");
        }
    }

    #[test]
    fn downloads_then_serves_from_cache() {
        let f = fixture(FakeDrive::default(), &[("a.txt", b"hello world")], 1 << 20);
        assert_eq!(f.read_all("a.txt"), b"hello world");
        f.wait_done("a.txt");
        let node = f.node("a.txt");
        assert!(matches!(
            f.downloads.open(&node).unwrap(),
            Content::Local(_)
        ));
        assert_eq!(f.read_all("a.txt"), b"hello world");
        assert!(
            f.dir
                .path()
                .join("blobs")
                .join(node.inode.to_string())
                .exists()
        );
    }

    #[test]
    fn readers_only_wait_for_the_bytes_they_need() {
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        let mut drive = FakeDrive::default();
        drive.chunk_size = 4;
        drive.chunk_gate = Some(Arc::clone(&gate));
        let f = fixture(drive, &[("big", b"0123456789abcdef")], 1 << 20);
        let node = f.node("big");
        let Content::Downloading { file, transfer } = f.downloads.open(&node).unwrap() else {
            panic!("expected a download");
        };
        // A second reader joins the same transfer.
        assert!(matches!(
            f.downloads.open(&node).unwrap(),
            Content::Downloading { .. }
        ));

        gate.add_permits(1);
        transfer.wait_until(4).unwrap();
        let mut head = [0u8; 4];
        file.read_exact_at(&mut head, 0).unwrap();
        assert_eq!(&head, b"0123");
        assert_eq!(transfer.progress(), Progress::Running(4));

        gate.add_permits(3);
        transfer.wait_until(16).unwrap();
        let mut tail = [0u8; 4];
        file.read_exact_at(&mut tail, 12).unwrap();
        assert_eq!(&tail, b"cdef");
        f.wait_done("big");
    }

    #[test]
    fn settling_lets_a_download_without_readers_finish() {
        let gate = Arc::new(tokio::sync::Semaphore::new(1));
        let mut drive = FakeDrive::default();
        drive.chunk_gate = Some(Arc::clone(&gate));
        let f = fixture(drive, &[("a", b"0123456789")], 1 << 20);
        let node = f.node("a");
        // The reader goes away: without settling, the download is cancelled after 50 ms.
        drop(f.downloads.open(&node).unwrap());
        let release = {
            let gate = Arc::clone(&gate);
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(200));
                gate.add_permits(8);
            })
        };
        f.downloads.settle_blocking(&[node.inode, 999]);
        release.join().unwrap();
        assert_eq!(
            fs::read(f.downloads.blob_path(node.inode)).unwrap(),
            b"0123456789"
        );
        // Nothing to wait for: returns at once.
        f.downloads.settle_blocking(&[node.inode]);
    }

    #[test]
    fn failed_downloads_report_errors_and_can_be_retried() {
        let f = fixture(FakeDrive::default(), &[("a", b"data")], 1 << 20);
        f.drive.fail_downloads(true);
        let node = f.node("a");
        let Content::Downloading { transfer, .. } = f.downloads.open(&node).unwrap() else {
            panic!("expected a download");
        };
        assert!(transfer.wait_until(4).is_err());
        f.drive.fail_downloads(false);
        assert_eq!(f.read_all("a"), b"data");
    }

    #[test]
    fn corrupted_content_is_rejected() {
        let f = fixture(FakeDrive::default(), &[("a", b"data")], 1 << 20);
        let mut node = f.node("a");
        node.md5 = Some("00000000000000000000000000000000".into());
        let Content::Downloading { transfer, .. } = f.downloads.open(&node).unwrap() else {
            panic!("expected a download");
        };
        let err = transfer.wait_until(u64::MAX).unwrap_err();
        assert!(err.to_string().contains("checksum mismatch"));
        assert!(
            !f.store
                .lock()
                .unwrap()
                .get(node.inode)
                .unwrap()
                .unwrap()
                .is_cached()
        );
    }

    #[test]
    fn remote_edits_invalidate_the_cached_copy() {
        let f = fixture(FakeDrive::default(), &[("a", b"v1")], 1 << 20);
        assert_eq!(f.read_all("a"), b"v1");
        f.wait_done("a");
        let id = f.node("a").file_id;
        f.drive.update_content(&id, b"version 2");
        f.runtime
            .block_on(poll_changes(&*f.drive, &f.store))
            .unwrap();
        assert_eq!(f.read_all("a"), b"version 2");
    }

    #[test]
    fn least_recently_used_content_is_evicted() {
        let f = fixture(
            FakeDrive::default(),
            &[("a", b"aaaaaaaa"), ("b", b"bbbbbbbb"), ("c", b"cccccccc")],
            20,
        );
        for name in ["a", "b", "c"] {
            f.read_all(name);
            f.wait_done(name);
            // Distinct access times for a deterministic LRU order.
            std::thread::sleep(std::time::Duration::from_millis(1100));
        }
        let cached = |name: &str| {
            let inode = f.node(name).inode;
            f.store
                .lock()
                .unwrap()
                .get(inode)
                .unwrap()
                .unwrap()
                .is_cached()
        };
        assert!(!cached("a"), "oldest entry evicted");
        assert!(cached("b") && cached("c"));
        assert!(f.store.lock().unwrap().cache_usage().unwrap() <= 20);
        assert!(
            !f.dir
                .path()
                .join("blobs")
                .join(f.node("a").inode.to_string())
                .exists()
        );
    }

    #[test]
    fn a_smaller_budget_applies_at_once() {
        let f = fixture(
            FakeDrive::default(),
            &[("a", b"aaaaaaaa"), ("b", b"bbbbbbbb")],
            1 << 20,
        );
        for name in ["a", "b"] {
            f.read_all(name);
            f.wait_done(name);
        }
        assert_eq!(f.store.lock().unwrap().cache_usage().unwrap(), 16);
        f.downloads.set_max_bytes(8).unwrap();
        assert_eq!(f.downloads.max_bytes(), 8);
        assert!(f.store.lock().unwrap().cache_usage().unwrap() <= 8);
    }

    fn gated(files: &[(&str, &[u8])]) -> (Fixture, Arc<tokio::sync::Semaphore>) {
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        let mut drive = FakeDrive::default();
        drive.chunk_size = 4;
        drive.chunk_gate = Some(Arc::clone(&gate));
        (fixture(drive, files, 1 << 20), gate)
    }

    #[test]
    fn downloads_without_readers_are_cancelled() {
        let (f, gate) = gated(&[("video", b"0123456789abcdef")]);
        let node = f.node("video");
        let Content::Downloading { transfer, .. } = f.downloads.open(&node).unwrap() else {
            panic!("expected a download");
        };
        let observer = Arc::clone(&transfer.0);
        drop(transfer);
        std::thread::sleep(std::time::Duration::from_millis(200));
        gate.add_permits(10);
        f.runtime.block_on(async {
            assert_eq!(observer.finished().await.unwrap_err(), CANCELLED);
        });
        assert!(
            !f.store
                .lock()
                .unwrap()
                .get(node.inode)
                .unwrap()
                .unwrap()
                .is_cached()
        );
        // A later open starts a fresh download that completes.
        assert_eq!(f.read_all("video"), b"0123456789abcdef");
    }

    #[test]
    fn a_reader_coming_back_within_the_grace_period_keeps_the_download() {
        let (f, gate) = gated(&[("video", b"0123456789abcdef")]);
        let node = f.node("video");
        let Content::Downloading { transfer, .. } = f.downloads.open(&node).unwrap() else {
            panic!("expected a download");
        };
        let observer = Arc::clone(&transfer.0);
        drop(transfer);
        let Content::Downloading {
            transfer: again, ..
        } = f.downloads.open(&node).unwrap()
        else {
            panic!("expected the same download");
        };
        assert!(Arc::ptr_eq(&again.0, &observer));
        std::thread::sleep(std::time::Duration::from_millis(200));
        gate.add_permits(10);
        again.wait_until(16).unwrap();
        f.wait_done("video");
    }

    #[test]
    fn pinned_downloads_complete_without_readers() {
        let (f, gate) = gated(&[("doc", b"0123456789abcdef")]);
        let node = f.node("doc");
        // A reader starts the download, then leaves; pinning takes it over.
        let Content::Downloading { transfer, .. } = f.downloads.open(&node).unwrap() else {
            panic!("expected a download");
        };
        let downloads = Arc::clone(&f.downloads);
        let pinned = f.runtime.spawn({
            let node = node.clone();
            async move { downloads.ensure_cached(&node).await }
        });
        std::thread::sleep(std::time::Duration::from_millis(20));
        drop(transfer);
        std::thread::sleep(std::time::Duration::from_millis(200));
        gate.add_permits(10);
        f.runtime.block_on(pinned).unwrap().unwrap();
        assert!(
            f.store
                .lock()
                .unwrap()
                .get(node.inode)
                .unwrap()
                .unwrap()
                .is_cached()
        );
        // Already cached: returns at once.
        f.runtime
            .block_on(f.downloads.ensure_cached(&node))
            .unwrap();
    }

    #[test]
    fn pinning_reports_download_failures() {
        let f = fixture(FakeDrive::default(), &[("a", b"data")], 1 << 20);
        f.drive.fail_downloads(true);
        let node = f.node("a");
        let err = f
            .runtime
            .block_on(f.downloads.ensure_cached(&node))
            .unwrap_err();
        assert!(matches!(err, CacheError::Download(_)));
    }
}
