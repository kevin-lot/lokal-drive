//! Content cache: downloads on demand, readable during the download, with LRU eviction.
//! A download writes a `.part` file, checks its md5, then renames it: open readers keep the inode.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write as _};
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Duration;

use md5::{Digest, Md5};
use tokio::runtime::Handle;
use tokio::sync::{Notify, watch};

use crate::remote::{RemoteDrive, RemoteError};
use crate::store::{Inode, Node, Store};

/// How long a download survives without readers (thumbnailers open and close files quickly).
pub const DEFAULT_CANCEL_GRACE: Duration = Duration::from_secs(10);

const ABANDONED: &str = "download abandoned";
const CANCELLED: &str = "download cancelled: no more readers";
/// A read waits this long for the network before it fails: the application does not see a
/// short loss of the network.
const OFFLINE_WAIT: Duration = Duration::from_secs(15);

/// Inodes open for writing, with their number of open files.
type Editors = Mutex<HashMap<Inode, usize>>;

type Inflight = Mutex<HashMap<Inode, Arc<Transfer>>>;

#[derive(Debug, thiserror::Error)]
pub enum CacheError {
    #[error("download failed: {0}")]
    Download(RemoteError),
    #[error("cache I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("this item has no downloadable content")]
    NoContent,
    #[error(transparent)]
    Store(#[from] crate::store::StoreError),
}

/// Opened content of a file.
pub enum Content {
    /// Still downloading: wait on the transfer before reading.
    Downloading { file: File, transfer: Reader },
    /// Fully cached: plain reads.
    Local(File),
}

/// Downloads and caches file contents.
pub struct Downloads<R> {
    cancel_grace: Duration,
    /// Tests: holds a download between its last byte and its commit.
    #[cfg(test)]
    commit_gate: Option<Arc<tokio::sync::Semaphore>>,
    dir: PathBuf,
    editors: Arc<Editors>,
    handle: Handle,
    inflight: Arc<Inflight>,
    /// Budget of evictable content; changed live by the preferences.
    max_bytes: AtomicU64,
    next_part: AtomicU64,
    remote: Arc<R>,
    store: Arc<Mutex<Store>>,
}

impl<R: RemoteDrive> Downloads<R> {
    /// Path of the local content of `inode`. An inode never changes and is never used again.
    #[must_use]
    pub fn blob_path(&self, inode: Inode) -> PathBuf {
        self.dir.join(inode.to_string())
    }

    /// Whether Drive can be reached, as the remote of the downloads found.
    #[must_use]
    pub fn connectivity(&self) -> &crate::connectivity::Connectivity {
        self.remote.connectivity()
    }

    /// Replaces the content of `inode` with an empty file: a truncation without a file handle.
    /// The running download is forgotten under the same lock, so it never replaces the new content.
    pub fn discard(&self, inode: Inode) -> io::Result<()> {
        let mut inflight = self.inflight();
        forget(&mut inflight, inode);
        File::create(self.blob_path(inode))?;
        Ok(())
    }

    /// Bytes already written by the download behind `transfer`.
    #[must_use]
    pub fn downloaded(transfer: &Transfer) -> Option<u64> {
        match transfer.progress() {
            Progress::Done | Progress::Failed(_) => None,
            Progress::Running(written) => Some(written),
        }
    }

    /// Deletes cached contents of items removed remotely or locally. Their running downloads
    /// are forgotten: they would bring the content back.
    pub fn drop_blobs(&self, inodes: &[Inode]) {
        let mut inflight = self.inflight();
        for inode in inodes {
            forget(&mut inflight, *inode);
            if let Err(e) = remove_if_exists(&self.blob_path(*inode)) {
                tracing::warn!("cannot delete cached content of inode {inode}: {e}");
            }
        }
    }

    /// Keeps the content of `inode` while the returned value lives: a file open for writing.
    /// Before the first write, the eviction could delete the content under the open file.
    #[must_use]
    pub fn edit(&self, inode: Inode) -> Edit {
        *lock(&self.editors).entry(inode).or_default() += 1;
        Edit {
            editors: Arc::clone(&self.editors),
            inode,
        }
    }

    /// Makes sure the current content of `node` is cached, downloading it to completion
    /// even without readers (pinned files).
    pub async fn ensure_cached(self: &Arc<Self>, node: &Node) -> Result<(), CacheError> {
        let key = node.content_key().ok_or(CacheError::NoContent)?;
        let transfer = {
            let mut inflight = self.inflight();
            if self.cached_file(node)?.is_some() || self.local_now(node.inode)? {
                return Ok(());
            }
            self.transfer(&mut inflight, Join::Keep, key, node)?
        };
        transfer.finished().await.map_err(CacheError::Download)
    }

    /// [`Self::ensure_cached`] for FUSE worker threads (outside the async runtime).
    pub fn ensure_cached_blocking(self: &Arc<Self>, node: &Node) -> Result<(), CacheError> {
        self.handle.block_on(self.ensure_cached(node))
    }

    /// Deletes the least recently used content that is not pinned, until the cache fits its budget.
    /// Open files keep working, because their descriptors outlive the unlink.
    pub fn evict(&self, keep: Inode) -> Result<(), CacheError> {
        let editing = self.editing();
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
            if entry.inode == keep || editing.contains(&entry.inode) {
                continue;
            }
            remove_if_exists(&self.blob_path(entry.inode))?;
            store.clear_cached(entry.inode)?;
            usage = usage.saturating_sub(entry.size);
            tracing::debug!(file_id = entry.file_id, "evicted from cache");
        }
        Ok(())
    }

    /// Deletes the cached content of `inode` and of all the items below it ("free up space").
    /// Open files keep working, because their descriptors outlive the unlink.
    pub fn free(&self, inode: Inode) -> Result<(), CacheError> {
        let editing = self.editing();
        // The running downloads too: they would bring the content back.
        let subtree = self.store().subtree(inode)?;
        {
            let mut inflight = self.inflight();
            for inode in subtree.iter().filter(|inode| !editing.contains(inode)) {
                forget(&mut inflight, *inode);
            }
        }
        let store = self.store();
        for entry in store.cached_in_subtree(inode)? {
            if editing.contains(&entry.inode) {
                continue;
            }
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

    /// Budget of evictable content.
    #[must_use]
    pub fn max_bytes(&self) -> u64 {
        self.max_bytes.load(Ordering::Relaxed)
    }

    /// Creates the cache directory, for the owner only, and removes parts left by an
    /// interrupted run.
    pub fn new(
        dir: PathBuf,
        handle: Handle,
        max_bytes: u64,
        remote: Arc<R>,
        store: Arc<Mutex<Store>>,
    ) -> io::Result<Self> {
        crate::create_private_dir(&dir)?;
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
            cancel_grace: DEFAULT_CANCEL_GRACE,
            #[cfg(test)]
            commit_gate: None,
            dir,
            editors: Arc::default(),
            handle,
            inflight: Arc::default(),
            max_bytes: AtomicU64::new(max_bytes),
            next_part: AtomicU64::new(0),
            remote,
            store,
        })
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
        // Made local after the caller read `node` (`discard`): no download.
        if self.local_now(node.inode)? {
            return Ok(Content::Local(File::open(self.blob_path(node.inode))?));
        }
        // A `Reader` at once: its drop gives the count back if the part file does not open.
        let transfer = Reader(self.transfer(&mut inflight, Join::Read, key, node)?);
        let file = File::open(&transfer.part_path)?;
        Ok(Content::Downloading { file, transfer })
    }

    /// Reads a byte range straight from Drive, bypassing the cache (FUSE worker threads only).
    /// Used to serve reads far ahead of a running download, such as seeking in a video.
    pub fn read_range_blocking(&self, len: u64, node: &Node, offset: u64) -> io::Result<Vec<u8>> {
        self.handle.block_on(async {
            let deadline = tokio::time::Instant::now() + OFFLINE_WAIT;
            loop {
                let error = match self.remote.read_range(&node.file_id, len, offset).await {
                    Err(error) => error,
                    Ok(data) => return Ok(data),
                };
                if !self
                    .connectivity()
                    .wait_before_retry(deadline, &error)
                    .await
                {
                    return Err(io::Error::other(error.message));
                }
            }
        })
    }

    /// Changes the cache budget; a smaller one deletes the oldest content at once.
    pub fn set_max_bytes(&self, max: u64) -> Result<(), CacheError> {
        self.max_bytes.store(max, Ordering::Relaxed);
        self.evict(0)
    }

    /// Lets the downloads of `inodes` finish without readers. Only FUSE worker threads call it.
    /// A reader can have all its bytes before the rename. Content that becomes local waits for it.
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

    /// Overrides how long a download survives without readers.
    #[must_use]
    pub fn with_cancel_grace(mut self, grace: Duration) -> Self {
        self.cancel_grace = grace;
        self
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

    /// The inodes open for writing.
    fn editing(&self) -> std::collections::HashSet<Inode> {
        lock(&self.editors).keys().copied().collect()
    }

    /// Streams the content into the part file, publishing progress; returns the size.
    async fn fetch(
        &self,
        node: &Node,
        transfer: &Transfer,
        tx: &watch::Sender<Progress>,
        mut writer: File,
    ) -> Result<u64, RemoteError> {
        let mut hasher = Md5::new();
        let mut written = 0u64;
        let mut sink = |chunk: &[u8]| -> io::Result<()> {
            writer.write_all(chunk)?;
            hasher.update(chunk);
            written += chunk.len() as u64;
            tx.send_replace(Progress::Running(written));
            Ok(())
        };
        let deadline = tokio::time::Instant::now() + OFFLINE_WAIT;
        loop {
            let error = match self.remote.download(&node.file_id, &mut sink).await {
                Err(error) => error,
                Ok(()) => break,
            };
            // A reader waits, and a new try starts again from the first byte: only before it.
            let retry =
                transfer.readers.load(Ordering::SeqCst) > 0 && *tx.borrow() == Progress::Running(0);
            if !retry
                || !self
                    .connectivity()
                    .wait_before_retry(deadline, &error)
                    .await
            {
                return Err(error);
            }
        }
        // All the bytes are here, so the readers can leave.
        // A cancel during the commit (`sync_data` can take seconds) would lose the content.
        transfer.keep.store(true, Ordering::SeqCst);
        #[cfg(test)]
        if let Some(gate) = &self.commit_gate {
            let _permit = gate.acquire().await;
        }
        // The rename must never expose a blob whose data is not on disk.
        writer.sync_data().map_err(local)?;
        if let Some(expected) = &node.md5 {
            let actual = crate::hex(&hasher.finalize());
            if &actual != expected {
                return Err(RemoteError::permanent(format!(
                    "checksum mismatch (expected {expected}, got {actual})"
                )));
            }
        }
        Ok(written)
    }

    fn inflight(&self) -> MutexGuard<'_, HashMap<Inode, Arc<Transfer>>> {
        self.inflight.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The content of `inode` is local work now, as the store says under the inflight lock.
    fn local_now(&self, inode: Inode) -> Result<bool, CacheError> {
        Ok(self
            .store()
            .get(inode)?
            .is_some_and(|current| current.has_local_content()))
    }

    async fn run(
        self: Arc<Self>,
        node: Node,
        transfer: Arc<Transfer>,
        tx: watch::Sender<Progress>,
        writer: File,
    ) {
        let result = tokio::select! {
            result = self.fetch(&node, &transfer, &tx, writer) => result,
            () = transfer.cancel.notified() => Err(RemoteError::transient(CANCELLED)),
        };
        let mut inflight = self.inflight();
        // Forgotten (`discard`) or replaced by a newer version: the open files keep its bytes,
        // but it never takes the place of the content.
        let current = inflight
            .get(&node.inode)
            .is_some_and(|t| Arc::ptr_eq(t, &transfer));
        if current {
            inflight.remove(&node.inode);
        }
        let outcome = match (result, current) {
            (Err(e), _) => Err(e),
            (Ok(_), false) => {
                drop(inflight);
                let _ = fs::remove_file(&transfer.part_path);
                tx.send_replace(Progress::Done);
                return;
            }
            (Ok(size), true) => {
                let blob = self.blob_path(node.inode);
                fs::rename(&transfer.part_path, &blob)
                    .map_err(local)
                    .and_then(|()| {
                        self.store()
                            .set_cached(node.inode, &transfer.content_key, size)
                            .map_err(local)
                    })
            }
        };
        drop(inflight);
        if let Err(e) = outcome {
            log_failure(&e.message, node.local_name.as_deref().unwrap_or(&node.name));
            let _ = fs::remove_file(&transfer.part_path);
            tx.send_replace(Progress::Failed(e));
            return;
        }
        tx.send_replace(Progress::Done);
        if let Err(e) = self.evict(node.inode) {
            tracing::warn!("cache eviction failed: {e}");
        }
    }

    fn store(&self) -> MutexGuard<'_, Store> {
        self.store.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The running transfer for this content, or a new one.
    /// The caller joins it as `join` says, before a new download starts: the download sees
    /// its readers from its first request.
    fn transfer(
        self: &Arc<Self>,
        inflight: &mut HashMap<Inode, Arc<Transfer>>,
        join: Join,
        key: String,
        node: &Node,
    ) -> io::Result<Arc<Transfer>> {
        if let Some(transfer) = inflight.get(&node.inode)
            && transfer.content_key == key
        {
            transfer.join(join);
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
            cancel: Notify::new(),
            cancel_grace: self.cancel_grace,
            content_key: key,
            handle: self.handle.clone(),
            inflight: Arc::downgrade(&self.inflight),
            inode: node.inode,
            keep: AtomicBool::new(false),
            part_path,
            progress: rx,
            readers: AtomicUsize::new(0),
        });
        transfer.join(join);
        inflight.insert(node.inode, Arc::clone(&transfer));
        let this = Arc::clone(self);
        let node = node.clone();
        let task_transfer = Arc::clone(&transfer);
        self.handle.spawn(async move {
            this.run(node, task_transfer, tx, writer).await;
        });
        Ok(transfer)
    }
}

/// A file open for writing: its content stays (`Downloads::edit`).
#[derive(Debug)]
pub struct Edit {
    editors: Arc<Editors>,
    inode: Inode,
}

impl Drop for Edit {
    fn drop(&mut self) {
        let mut editors = lock(&self.editors);
        let open = match editors.get_mut(&self.inode) {
            None => return,
            Some(open) => open,
        };
        *open -= 1;
        if *open == 0 {
            editors.remove(&self.inode);
        }
    }
}

/// State of a running download.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Progress {
    Done,
    Failed(RemoteError),
    /// Bytes written to the part file so far.
    Running(u64),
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
            let inflight = match transfer.inflight.upgrade() {
                None => return,
                Some(inflight) => inflight,
            };
            // Decided under the lock `open` holds while joining: a reader arriving now either
            // joined already (readers > 0) or will start a fresh download.
            let mut inflight = inflight.lock().unwrap_or_else(PoisonError::into_inner);
            if transfer.readers.load(Ordering::SeqCst) != 0 || transfer.keep.load(Ordering::SeqCst)
            {
                return;
            }
            // A transfer that is not current any more (forgotten, replaced) is cancelled too.
            if inflight
                .get(&transfer.inode)
                .is_some_and(|t| Arc::ptr_eq(t, &transfer))
            {
                inflight.remove(&transfer.inode);
            }
            transfer.cancel.notify_one();
        });
    }
}

/// A download that readers can wait on.
#[derive(Debug)]
pub struct Transfer {
    cancel: Notify,
    cancel_grace: Duration,
    content_key: String,
    handle: Handle,
    inflight: Weak<Inflight>,
    inode: Inode,
    /// Never cancelled for lack of readers: a pinned file, a settling file, or a download that
    /// has all its bytes.
    keep: AtomicBool,
    part_path: PathBuf,
    progress: watch::Receiver<Progress>,
    /// Open file handles reading this transfer.
    readers: AtomicUsize,
}

impl Transfer {
    #[must_use]
    pub fn progress(&self) -> Progress {
        self.progress.borrow().clone()
    }

    /// Blocks until bytes `[0, end)` are on disk, or until the download ends.
    /// Call it only from a thread outside the async runtime: a FUSE worker thread.
    pub fn wait_until(&self, end: u64) -> io::Result<()> {
        let mut rx = self.progress.clone();
        let reached = self.handle.block_on(rx.wait_for(|p| match p {
            Progress::Done | Progress::Failed(_) => true,
            Progress::Running(written) => *written >= end,
        }));
        let state = match reached {
            Err(_) => Progress::Failed(RemoteError::transient(ABANDONED)),
            Ok(state) => state.clone(),
        };
        match state {
            Progress::Failed(e) => Err(io::Error::other(e.message)),
            Progress::Running(_) | Progress::Done => Ok(()),
        }
    }

    /// Waits for the end of the download.
    async fn finished(&self) -> Result<(), RemoteError> {
        let mut rx = self.progress.clone();
        let state = rx
            .wait_for(|p| !matches!(p, Progress::Running(_)))
            .await
            .map_or_else(
                |_| Progress::Failed(RemoteError::transient(ABANDONED)),
                |p| p.clone(),
            );
        match state {
            Progress::Done => Ok(()),
            Progress::Failed(e) => Err(e),
            Progress::Running(_) => unreachable!("waited for completion"),
        }
    }

    fn join(&self, join: Join) {
        match join {
            Join::Keep => self.keep.store(true, Ordering::SeqCst),
            Join::Read => {
                self.readers.fetch_add(1, Ordering::SeqCst);
            }
        }
    }
}

/// How a caller joins a transfer.
#[derive(Clone, Copy)]
enum Join {
    /// Downloads to the end, even without readers (pinned files).
    Keep,
    /// Reads during the download: a [`Reader`] gives the count back.
    Read,
}

/// Forgets the transfer of `inode`, so that it never lands in place.
/// Without readers, it stops at once. Else, the last reader that leaves stops it.
fn forget(inflight: &mut HashMap<Inode, Arc<Transfer>>, inode: Inode) {
    let transfer = match inflight.remove(&inode) {
        None => return,
        Some(transfer) => transfer,
    };
    transfer.keep.store(false, Ordering::SeqCst);
    if transfer.readers.load(Ordering::SeqCst) == 0 {
        transfer.cancel.notify_one();
    }
}

/// An error of this device during a download: a new try does not help.
fn local(error: impl std::fmt::Display) -> RemoteError {
    RemoteError::permanent(error.to_string())
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A cancelled download is expected (nobody reads it any more): only failures are warnings.
fn log_failure(error: &str, name: &str) {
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
        dir: tempfile::TempDir,
        downloads: Arc<Downloads<FakeDrive>>,
        drive: Arc<FakeDrive>,
        runtime: tokio::runtime::Runtime,
        store: Arc<Mutex<Store>>,
        /// The last download that `read_all` started for each name: `wait_done` reads its end.
        transfers: Mutex<HashMap<String, Arc<Transfer>>>,
    }

    impl Fixture {
        fn node(&self, name: &str) -> Node {
            let store = self.store.lock().unwrap();
            store.lookup(name, crate::ROOT_INODE).unwrap().unwrap()
        }

        fn read_all(&self, name: &str) -> Vec<u8> {
            let node = self.node(name);
            match self.downloads.open(&node).unwrap() {
                Content::Downloading { file, transfer } => {
                    self.transfers
                        .lock()
                        .unwrap()
                        .insert(name.to_owned(), Arc::clone(&transfer.0));
                    transfer.wait_until(node.size).unwrap();
                    let mut out = vec![0; usize::try_from(node.size).unwrap()];
                    file.read_exact_at(&mut out, 0).unwrap();
                    out
                }
                Content::Local(mut f) => {
                    self.transfers.lock().unwrap().remove(name);
                    let mut out = Vec::new();
                    f.read_to_end(&mut out).unwrap();
                    out
                }
            }
        }

        /// Waits until the content of `name` is cached. The commit comes after the last byte.
        /// A download that ends without a cached content stops the test at once, with its reason.
        fn wait_done(&self, name: &str) {
            let node = self.node(name);
            let transfer = self
                .transfers
                .lock()
                .unwrap()
                .get(name)
                .cloned()
                .or_else(|| self.downloads.inflight().get(&node.inode).cloned());
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while std::time::Instant::now() < deadline {
                // Read before the store: `run` sends Done after the store update, so Done and
                // not cached means that the content never landed.
                let progress = transfer.as_ref().map(|t| t.progress());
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
                match progress {
                    None | Some(Progress::Running(_)) => {}
                    Some(Progress::Done) => {
                        panic!("{name}: the download ended, but its content was not cached")
                    }
                    Some(Progress::Failed(e)) => panic!("{name}: the download failed: {e}"),
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            panic!("{name} never became cached");
        }
    }

    #[test]
    fn a_discarded_content_is_not_replaced_by_its_download() {
        let (f, gate) = gated(&[("video", b"0123456789abcdef")]);
        let node = f.node("video");
        let (file, transfer) = match f.downloads.open(&node).unwrap() {
            Content::Downloading { file, transfer } => (file, transfer),
            Content::Local(_) => panic!("expected a download"),
        };
        f.downloads.discard(node.inode).unwrap();
        fs::write(f.downloads.blob_path(node.inode), b"new").unwrap();
        gate.add_permits(10);
        // The reader still gets the whole content it opened.
        transfer.wait_until(16).unwrap();
        let mut all = [0u8; 16];
        file.read_exact_at(&mut all, 0).unwrap();
        assert_eq!(&all, b"0123456789abcdef");
        f.runtime.block_on(async {
            transfer.finished().await.unwrap();
        });
        // The download did not take the place of the new content.
        assert_eq!(fs::read(f.downloads.blob_path(node.inode)).unwrap(), b"new");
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
    fn a_download_ending_after_its_file_is_gone_leaves_nothing() {
        let (f, gate) = gated(&[
            ("deleted", b"0123456789abcdef"),
            ("freed", b"fedcba9876543210"),
        ]);
        let deleted = f.node("deleted");
        let freed = f.node("freed");
        let reader = match f.downloads.open(&deleted).unwrap() {
            Content::Downloading { transfer, .. } => transfer,
            Content::Local(_) => panic!("expected a download"),
        };
        let pinned = f.runtime.spawn({
            let downloads = Arc::clone(&f.downloads);
            let freed = freed.clone();
            async move { downloads.ensure_cached(&freed).await }
        });
        std::thread::sleep(std::time::Duration::from_millis(50));
        // Deleted while a reader reads it; freed ("online only") while it is pinned.
        f.downloads.drop_blobs(&[deleted.inode]);
        f.downloads.free(freed.inode).unwrap();
        gate.add_permits(20);
        reader.wait_until(16).unwrap();
        let _ = f.runtime.block_on(pinned).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(50));
        for node in [&deleted, &freed] {
            assert!(!f.downloads.blob_path(node.inode).exists(), "{}", node.name);
            let current = f.store.lock().unwrap().get(node.inode).unwrap().unwrap();
            assert!(!current.is_cached(), "{}", node.name);
        }
    }

    #[test]
    fn a_download_with_all_its_bytes_survives_a_slow_commit() {
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        let mut f = fixture(FakeDrive::default(), &[("a", b"aaaaaaaa")], 1 << 20);
        Arc::get_mut(&mut f.downloads).unwrap().commit_gate = Some(Arc::clone(&gate));
        // The reader gets all the bytes and leaves; the commit (`sync_data`) is still running
        // after the grace period.
        assert_eq!(f.read_all("a"), b"aaaaaaaa");
        std::thread::sleep(std::time::Duration::from_millis(200));
        gate.add_permits(1);
        f.wait_done("a");
    }

    #[test]
    fn a_range_read_waits_for_the_network() {
        let f = fixture(FakeDrive::default(), &[("a", b"data")], 1 << 20);
        f.drive.fail_downloads(true);
        let drive = Arc::clone(&f.drive);
        let back = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(200));
            drive.fail_downloads(false);
        });
        let data = f.downloads.read_range_blocking(2, &f.node("a"), 1).unwrap();
        back.join().unwrap();
        assert_eq!(data, b"at");
    }

    #[test]
    fn a_reader_coming_back_within_the_grace_period_keeps_the_download() {
        let (f, gate) = gated(&[("video", b"0123456789abcdef")]);
        let node = f.node("video");
        let transfer = match f.downloads.open(&node).unwrap() {
            Content::Downloading { transfer, .. } => transfer,
            Content::Local(_) => panic!("expected a download"),
        };
        let observer = Arc::clone(&transfer.0);
        drop(transfer);
        let again = match f.downloads.open(&node).unwrap() {
            Content::Downloading {
                transfer: again, ..
            } => again,
            Content::Local(_) => panic!("expected the same download"),
        };
        assert!(Arc::ptr_eq(&again.0, &observer));
        std::thread::sleep(std::time::Duration::from_millis(200));
        gate.add_permits(10);
        again.wait_until(16).unwrap();
        f.wait_done("video");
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

    #[test]
    fn content_open_for_writing_is_kept() {
        let f = fixture(FakeDrive::default(), &[("a", b"aaaaaaaa")], 1 << 20);
        let node = f.node("a");
        f.runtime
            .block_on(f.downloads.ensure_cached(&node))
            .unwrap();
        let blob = f.downloads.blob_path(node.inode);
        let first = f.downloads.edit(node.inode);
        let second = f.downloads.edit(node.inode);
        f.downloads.free(crate::ROOT_INODE).unwrap();
        f.downloads.set_max_bytes(0).unwrap();
        assert!(blob.exists());
        drop(first);
        f.downloads.evict(0).unwrap();
        assert!(blob.exists(), "still open once");
        drop(second);
        f.downloads.evict(0).unwrap();
        assert!(!blob.exists());
    }

    #[test]
    fn corrupted_content_is_rejected() {
        let f = fixture(FakeDrive::default(), &[("a", b"data")], 1 << 20);
        let mut node = f.node("a");
        node.md5 = Some("00000000000000000000000000000000".into());
        let transfer = match f.downloads.open(&node).unwrap() {
            Content::Downloading { transfer, .. } => transfer,
            Content::Local(_) => panic!("expected a download"),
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
    fn downloads_without_readers_are_cancelled() {
        let (f, gate) = gated(&[("video", b"0123456789abcdef")]);
        let node = f.node("video");
        let transfer = match f.downloads.open(&node).unwrap() {
            Content::Downloading { transfer, .. } => transfer,
            Content::Local(_) => panic!("expected a download"),
        };
        let observer = Arc::clone(&transfer.0);
        drop(transfer);
        std::thread::sleep(std::time::Duration::from_millis(200));
        gate.add_permits(10);
        f.runtime.block_on(async {
            assert_eq!(observer.finished().await.unwrap_err().message, CANCELLED);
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
    fn failed_downloads_wait_for_the_network_while_a_reader_waits() {
        let f = fixture(FakeDrive::default(), &[("a", b"data")], 1 << 20);
        f.drive.fail_downloads(true);
        let node = f.node("a");
        let transfer = match f.downloads.open(&node).unwrap() {
            Content::Downloading { transfer, .. } => transfer,
            Content::Local(_) => panic!("expected a download"),
        };
        let drive = Arc::clone(&f.drive);
        let back = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(200));
            drive.fail_downloads(false);
        });
        transfer.wait_until(4).unwrap();
        back.join().unwrap();
        assert_eq!(f.read_all("a"), b"data");
    }

    fn fixture(drive: FakeDrive, files: &[(&str, &[u8])], max_bytes: u64) -> Fixture {
        for (name, content) in files {
            drive.create_file(content, name, ROOT_ID);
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
                dir.path().join("blobs"),
                runtime.handle().clone(),
                max_bytes,
                Arc::clone(&drive),
                Arc::clone(&store),
            )
            .unwrap()
            .with_cancel_grace(std::time::Duration::from_millis(50)),
        );
        Fixture {
            dir,
            downloads,
            drive,
            runtime,
            store,
            transfers: Mutex::default(),
        }
    }

    fn gated(files: &[(&str, &[u8])]) -> (Fixture, Arc<tokio::sync::Semaphore>) {
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        let mut drive = FakeDrive::default();
        drive.chunk_size = 4;
        drive.chunk_gate = Some(Arc::clone(&gate));
        (fixture(drive, files, 1 << 20), gate)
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

    /// The checksum that Drive announces: an update of the md5 crate must give the same.
    #[test]
    fn md5_matches_the_reference_values() {
        // RFC 1321, appendix A.5.
        assert_eq!(
            crate::hex(&Md5::digest(b"")),
            "d41d8cd98f00b204e9800998ecf8427e"
        );
        assert_eq!(
            crate::hex(&Md5::digest(b"abc")),
            "900150983cd24fb0d6963f7d28e17f72"
        );
    }

    #[test]
    fn pinned_downloads_complete_without_readers() {
        let (f, gate) = gated(&[("doc", b"0123456789abcdef")]);
        let node = f.node("doc");
        // A reader starts the download, then leaves; pinning takes it over.
        let transfer = match f.downloads.open(&node).unwrap() {
            Content::Downloading { transfer, .. } => transfer,
            Content::Local(_) => panic!("expected a download"),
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

    #[test]
    fn readers_only_wait_for_the_bytes_they_need() {
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        let mut drive = FakeDrive::default();
        drive.chunk_size = 4;
        drive.chunk_gate = Some(Arc::clone(&gate));
        let f = fixture(drive, &[("big", b"0123456789abcdef")], 1 << 20);
        let node = f.node("big");
        let (file, transfer) = match f.downloads.open(&node).unwrap() {
            Content::Downloading { file, transfer } => (file, transfer),
            Content::Local(_) => panic!("expected a download"),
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
    fn remote_edits_invalidate_the_cached_copy() {
        let f = fixture(FakeDrive::default(), &[("a", b"v1")], 1 << 20);
        assert_eq!(f.read_all("a"), b"v1");
        f.wait_done("a");
        let id = f.node("a").file_id;
        f.drive.update_content(b"version 2", &id);
        f.runtime
            .block_on(poll_changes(&*f.drive, &f.store))
            .unwrap();
        assert_eq!(f.read_all("a"), b"version 2");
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

    /// A download cancelled after its last byte: `wait_done` gives the reason at once.
    #[test]
    #[should_panic(expected = "a: the download failed: download cancelled")]
    fn wait_done_reports_why_a_download_did_not_land() {
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        let mut f = fixture(FakeDrive::default(), &[("a", b"aaaaaaaa")], 1 << 20);
        Arc::get_mut(&mut f.downloads).unwrap().commit_gate = Some(Arc::clone(&gate));
        assert_eq!(f.read_all("a"), b"aaaaaaaa");
        // Forgotten without readers: cancelled at once. The gate stays closed, so the commit
        // cannot win the race.
        f.downloads.discard(f.node("a").inode).unwrap();
        f.wait_done("a");
    }
}
