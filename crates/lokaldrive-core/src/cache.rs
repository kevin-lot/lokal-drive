//! Content cache: downloads on demand, readable during the download, with LRU eviction.
//! A download writes a `.part` file, checks its md5, then renames it: open readers keep the inode.

use std::collections::HashMap;
use std::fmt::Display;
use std::fs;
use std::fs::File;
use std::fs::OpenOptions;
use std::io;
use std::io::Write as _;
use std::ops::Deref;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::PoisonError;
use std::sync::Weak;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;

use lokaldrive_exit::OrError as _;
use md5::Digest as _;
use md5::Md5;
use tokio::runtime::Handle;
#[cfg(test)]
use tokio::sync::Barrier;
use tokio::sync::Notify;
#[cfg(test)]
use tokio::sync::Semaphore;
use tokio::sync::watch;
use tokio::task;
use tokio::time;

use crate::api::RemoteCause;
use crate::api::RemoteDrive;
use crate::api::RemoteError;
use crate::connectivity::Connectivity;
use crate::connectivity::after;
use crate::holds::Holds;
use crate::store::Store;
use crate::store::cache_entry::CachedEntry;
use crate::store::failure::StateError;
use crate::store::locked;
use crate::store::node::Node;
use crate::store::values::Inode;
use crate::values::ContentKey;
use crate::values::FileId;
use crate::values::Md5Sum;

/// How long a download survives without readers (thumbnailers open and close files quickly).
pub const DEFAULT_CANCEL_GRACE: Duration = Duration::from_secs(10);

const ABANDONED: &str = "download abandoned";
/// `wait_awaited` gets this long only in a test that fails.
#[cfg(any(test, feature = "testing"))]
const AWAITED_LIMIT: Duration = Duration::from_secs(10);
/// A read waits this long for the network before it fails: the application does not see a
/// short loss of the network.
const OFFLINE_WAIT: Duration = Duration::from_secs(15);

/// Opened content of a file.
pub enum Content {
    /// Still downloading: wait on the transfer before reading.
    Downloading { file: File, transfer: Reader },
    /// Open for writing, and not the content that Drive has now.
    Edited(File),
    /// Fully cached: plain reads.
    Local(File),
}

#[derive(Debug, thiserror::Error)]
pub enum ContentError {
    #[error("download failed: {0}")]
    Download(RemoteError),
    #[error("cache I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("this item has no downloadable content")]
    NoContent,
    #[error(transparent)]
    Store(#[from] StateError),
}

/// State of a running download.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Progress {
    Done,
    Failed(RemoteError),
    /// Bytes written to the part file so far.
    Running(u64),
}

/// Downloads and caches file contents.
pub struct Downloads<R> {
    cancel_grace: Duration,
    /// Tests: a download comes here two times between its last byte and its commit.
    #[cfg(test)]
    commit_gate: Option<Arc<Barrier>>,
    dir: PathBuf,
    handle: Handle,
    /// The contents that nothing deletes to make room.
    holds: Arc<Holds>,
    inflight: Arc<Mutex<Inflight>>,
    /// Budget of evictable content; changed live by the preferences.
    max_bytes: AtomicU64,
    next_part: AtomicU64,
    remote: Arc<R>,
    store: Arc<Mutex<Store>>,
}

impl<R: RemoteDrive> Downloads<R> {
    /// Path of the local content of `inode`. An inode never changes and is never used again.
    /// Outside this crate, a [`Hold`] gives the file: the eviction cannot delete it then.
    pub(crate) fn blob_path(
        &self,
        inode: Inode,
    ) -> PathBuf {
        return self.dir.join(inode.to_string());
    }

    /// Whether Drive can be reached, as the remote of the downloads found.
    #[must_use = "it only gives the state of the connection"]
    pub fn connectivity(&self) -> &Connectivity {
        return self.remote.connectivity();
    }

    /// Bytes already written by the download behind `transfer`.
    #[must_use = "it only reads the progress of the download"]
    pub fn downloaded(transfer: &Transfer) -> Option<u64> {
        match transfer.progress() {
            Progress::Done | Progress::Failed(_) => return None,
            Progress::Running(written) => return Some(written),
        }
    }

    /// Deletes cached contents of items removed remotely or locally. Their running downloads
    /// are forgotten: they would bring the content back.
    pub fn drop_blobs(
        &self,
        inodes: &[Inode],
    ) {
        let mut inflight = self.inflight();
        for inode in inodes {
            inflight.forget(*inode);
            match remove_if_exists(&self.blob_path(*inode)) {
                Err(error) => {
                    tracing::warn!("cannot delete cached content of inode {inode}: {error}");
                }
                Ok(()) => {}
            }
        }
        drop(inflight);
    }

    /// Makes sure the current content of `node` is cached, downloading it to completion
    /// even without readers (pinned files).
    ///
    /// # Errors
    /// Fails when the item has no content, when the download fails, or when the store or the cache
    /// directory gives an error.
    pub async fn ensure_cached(
        self: &Arc<Self>,
        node: &Node,
    ) -> Result<(), ContentError> {
        let key = node.content_key().ok_or(ContentError::NoContent).or_error()?;
        let transfer = {
            let mut inflight = self.inflight();
            let cached = self.cached_file(node).or_error()?;
            if cached.is_some() {
                return Ok(());
            }
            if self.belongs_to_writer(node.inode).or_error()? {
                return Ok(());
            }
            self.transfer(&mut inflight, Join::Keep, key, node).or_error()?
        };
        match transfer.finished().await {
            // A writer stopped this download: its content is the one of the file now.
            Err(error) if error.cause == RemoteCause::Cancelled => {
                if self.belongs_to_writer(node.inode).or_error()? {
                    return Ok(());
                }
                return Err(ContentError::Download(error));
            }
            result => return result.map_err(ContentError::Download),
        }
    }

    /// Deletes the least recently used content that is not pinned, until the cache fits its budget.
    ///
    /// # Errors
    /// Fails when the store gives an error, or when a content cannot be deleted from the disk.
    pub fn evict(&self) -> Result<(), ContentError> {
        let mut store = self.store();
        // Pinned content is not subject to the budget.
        let usage = store.evictable_usage().or_error()?;
        let fits = |freed: u64| return usage.saturating_sub(freed) <= self.max_bytes();
        if fits(0) {
            return Ok(());
        }
        let entries = store.cached_lru().or_error()?;
        let deleted = self.delete_contents(fits, entries, &mut store);
        drop(store);
        return deleted;
    }

    /// Deletes the cached content of `inode` and of all the items below it ("free up space").
    ///
    /// # Errors
    /// Fails when the store gives an error, or when a content cannot be deleted from the disk.
    pub fn free(
        &self,
        inode: Inode,
    ) -> Result<(), ContentError> {
        let mut inflight = self.inflight();
        let mut store = self.store();
        let subtree = store.subtree(inode).or_error()?;
        // The running downloads too: they would bring the content back.
        for running in subtree {
            if !self.holds.has(running) {
                inflight.forget(running);
            }
        }
        let entries = store.cached_in_subtree(inode).or_error()?;
        let deleted = self.delete_contents(|_| return false, entries, &mut store);
        drop(store);
        drop(inflight);
        return deleted;
    }

    /// Downloads the content of `inode` if it is not here, and holds it: to change it.
    ///
    /// # Errors
    /// Fails when the item is unknown, or as [`Self::ensure_cached`] does.
    pub async fn hold(
        self: &Arc<Self>,
        inode: Inode,
    ) -> Result<Hold, ContentError> {
        // Before the content is looked for: from here, nothing deletes it.
        let hold = self.new_hold(inode);
        loop {
            let found = locked(&self.store, |store| {
                return store.get(inode);
            })
            .or_error()?;
            let node = found.ok_or(StateError::UnknownNode(inode)).or_error()?;
            if node.has_local_content() {
                return Ok(hold);
            }
            match self.ensure_cached(&node).await {
                Err(ContentError::Download(error)) if error.cause == RemoteCause::Cancelled => {}
                Err(error) => return Err(error),
                Ok(()) => {
                    if self.has_answer(&node).or_error()? {
                        return Ok(hold);
                    }
                }
            }
            // Another writer stopped this download, and closed: the content of now is to find again.
        }
    }

    /// Replaces the content of `inode` with an empty file, and holds it: a new file, or a
    /// truncation. The running download is forgotten: it never replaces the new content.
    ///
    /// # Errors
    /// Fails when the file cannot be created in the cache directory.
    pub fn hold_empty(
        &self,
        inode: Inode,
    ) -> io::Result<Hold> {
        let hold = self.new_hold(inode);
        let mut inflight = self.inflight();
        inflight.forget(inode);
        let created = File::create(&hold.path);
        drop(inflight);
        created.or_error()?;
        return Ok(hold);
    }

    /// Lets the downloads of `inodes` finish without readers, and holds the contents that are here:
    /// they become local. A reader can have all its bytes before the content is in its place.
    #[must_use = "the cache can delete the contents as soon as these values are dropped"]
    pub async fn hold_settled(
        &self,
        inodes: &[Inode],
    ) -> Vec<Hold> {
        let holds = inodes.iter().map(|inode| return self.new_hold(*inode)).collect();
        let running: Vec<Arc<Transfer>> = {
            let inflight = self.inflight();
            inodes
                .iter()
                .filter_map(|inode| return inflight.get(*inode).cloned())
                .collect()
        };
        for transfer in running {
            transfer.keep.store(true, Ordering::SeqCst);
            match transfer.finished().await {
                Err(error) => {
                    tracing::warn!(inode = %transfer.inode, "download not finished: {error}");
                }
                Ok(()) => {}
            }
        }
        return holds;
    }

    /// Budget of evictable content.
    #[must_use = "it only reads the budget"]
    pub fn max_bytes(&self) -> u64 {
        return self.max_bytes.load(Ordering::Relaxed);
    }

    /// Creates the cache directory, for the owner only, and removes parts left by an
    /// interrupted run.
    ///
    /// # Errors
    /// Fails when the directory cannot be created, read or cleaned.
    pub fn new(
        dir: PathBuf,
        handle: Handle,
        max_bytes: u64,
        remote: Arc<R>,
        store: Arc<Mutex<Store>>,
    ) -> io::Result<Self> {
        crate::create_private_dir(&dir).or_error()?;
        let entries = fs::read_dir(&dir).or_error()?;
        for entry in entries {
            let entry = entry.or_error()?;
            let path = entry.path();
            // Interrupted downloads, and caches named by Drive ID before schema v3.
            let by_inode = path.file_name().and_then(|n| return n.to_str()).is_some_and(|n| {
                return !n.is_empty() && n.bytes().all(|byte| return byte.is_ascii_digit());
            });
            if !by_inode && path.is_file() {
                fs::remove_file(path).or_error()?;
            }
        }
        let holds = lock(&store).holds();
        return Ok(Self {
            cancel_grace: DEFAULT_CANCEL_GRACE,
            #[cfg(test)]
            commit_gate: None,
            dir,
            handle,
            holds,
            inflight: Arc::default(),
            max_bytes: AtomicU64::new(max_bytes),
            next_part: AtomicU64::new(0),
            remote,
            store,
        });
    }

    /// Opens the content of `node`, starting a download if it is not cached.
    ///
    /// # Errors
    /// Fails when the item has no content, or when the store or the cache directory gives an error.
    pub fn open(
        self: &Arc<Self>,
        node: &Node,
    ) -> Result<Content, ContentError> {
        if node.has_local_content() {
            let opened = File::open(self.blob_path(node.inode)).or_error()?;
            return Ok(Content::Local(opened));
        }
        let key = node.content_key().ok_or(ContentError::NoContent).or_error()?;
        let mut inflight = self.inflight();
        let cached = self.cached_file(node).or_error()?;
        match cached {
            None => {}
            Some(file) => return Ok(Content::Local(file)),
        }
        // Made local after the caller read `node` (`hold_empty`): no download.
        let is_local = self.local_now(node.inode).or_error()?;
        if is_local {
            let opened = File::open(self.blob_path(node.inode)).or_error()?;
            return Ok(Content::Local(opened));
        }
        // One file has one content: a reader sees the one of the writer.
        match self.holds.opened(node.inode) {
            None => {}
            Some(file) => return file.try_clone().map(Content::Edited).map_err(Into::into),
        }
        // A `Reader` at once: its drop gives the count back if the part file does not open.
        let transfer = self.transfer(&mut inflight, Join::Read, key, node).or_error()?;
        let transfer = Reader(transfer);
        let file = File::open(&transfer.part_path).or_error()?;
        // Not before: the end of the download moves the part file under this lock.
        drop(inflight);
        return Ok(Content::Downloading { file, transfer });
    }

    /// The size of the content of `node` that is open for writing, when Drive has another content now.
    #[must_use = "it only reads the size"]
    pub fn opened_size(
        &self,
        node: &Node,
    ) -> Option<u64> {
        if node.has_local_content() || node.is_cached() {
            return None;
        }
        return self.holds.opened_size(node.inode);
    }

    /// Reads a byte range straight from Drive, bypassing the cache.
    /// Used to serve reads far ahead of a running download, such as seeking in a video.
    ///
    /// # Errors
    /// Fails when Drive refuses the request, or does not answer before the end of the wait.
    pub async fn read_range(
        &self,
        len: u64,
        node: &Node,
        offset: u64,
    ) -> io::Result<Vec<u8>> {
        let file_id = drive_id_of(node).or_error()?;
        let deadline = after(OFFLINE_WAIT);
        loop {
            let error = match self.remote.read_range(file_id, len, offset).await {
                Err(error) => error,
                Ok(data) => return Ok(data),
            };
            if !self.connectivity().wait_before_retry(deadline, &error).await {
                return Err(io::Error::other(error.message));
            }
        }
    }

    /// Changes the cache budget; a smaller one deletes the oldest content at once.
    ///
    /// # Errors
    /// Fails as [`Self::evict`] does.
    pub fn set_max_bytes(
        &self,
        max: u64,
    ) -> Result<(), ContentError> {
        self.max_bytes.store(max, Ordering::Relaxed);
        return self.evict();
    }

    /// Overrides how long a download survives without readers.
    #[must_use = "the delay applies only to the returned value"]
    pub const fn with_cancel_grace(
        mut self,
        grace: Duration,
    ) -> Self {
        self.cancel_grace = grace;
        return self;
    }

    /// The content of `inode` is local work, or open for writing: the content of Drive waits.
    fn belongs_to_writer(
        &self,
        inode: Inode,
    ) -> Result<bool, ContentError> {
        let is_local = self.local_now(inode).or_error()?;
        return Ok(is_local || self.holds.opened(inode).is_some());
    }

    /// The cached content of `node`, if present and current.
    fn cached_file(
        &self,
        node: &Node,
    ) -> Result<Option<File>, ContentError> {
        let current = locked(&self.store, |store| {
            return store.get(node.inode);
        })
        .or_error()?;
        if !current.as_ref().is_some_and(Node::is_cached) {
            return Ok(None);
        }
        match File::open(self.blob_path(node.inode)) {
            Ok(file) => {
                locked(&self.store, |store| {
                    return store.touch(node.inode);
                })
                .or_error()?;
                return Ok(Some(file));
            }
            // Removed behind our back: forget it and download again.
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return locked(&self.store, |store| {
                    return store.clear_cached(node.inode);
                })
                .map(|()| return None)
                .map_err(Into::into);
            }
            Err(error) => return Err(error.into()),
        }
    }

    /// Deletes the contents of `entries` in their order, until `enough` accepts the bytes freed.
    /// A content that is held, or that Drive does not have, stays. The caller has the lock of the
    /// store: a hold that comes later finds that the content is not here, and downloads it.
    /// Open files keep working, because their descriptors outlive the unlink.
    fn delete_contents<F>(
        &self,
        enough: F,
        entries: Vec<CachedEntry>,
        store: &mut Store,
    ) -> Result<(), ContentError>
    where
        F: Fn(u64) -> bool,
    {
        let mut freed = 0_u64;
        for entry in entries {
            if enough(freed) {
                break;
            }
            let found = store.get(entry.inode).or_error()?;
            let is_local = found.is_some_and(|node| return node.has_local_content());
            if is_local || self.holds.has(entry.inode) {
                continue;
            }
            remove_if_exists(&self.blob_path(entry.inode)).or_error()?;
            store.clear_cached(entry.inode).or_error()?;
            freed = freed.saturating_add(entry.size);
            tracing::debug!(inode = %entry.inode, "deleted from the cache");
        }
        return Ok(());
    }

    /// Streams the content into the part file, publishing progress; returns the size.
    async fn fetch(
        &self,
        node: &Node,
        transfer: &Transfer,
        tx: &watch::Sender<Progress>,
        mut writer: File,
    ) -> Result<u64, RemoteError> {
        let file_id = drive_id_of(node).map_err(local).or_error()?;
        let mut hasher = Md5::new();
        let mut written = 0_u64;
        let mut sink = |chunk: &[u8]| -> io::Result<()> {
            writer.write_all(chunk).or_error()?;
            hasher.update(chunk);
            let size = match u64::try_from(chunk.len()) {
                Err(error) => return Err(io::Error::other(error)),
                Ok(size) => size,
            };
            written = match written.checked_add(size) {
                None => {
                    return Err(io::Error::other(
                        "the content is too big",
                    ));
                }
                Some(total) => total,
            };
            tx.send_replace(Progress::Running(written));
            return Ok(());
        };
        let deadline = after(OFFLINE_WAIT);
        loop {
            let error = match self.remote.download(file_id, &mut sink).await {
                Err(error) => error,
                Ok(()) => break,
            };
            // A reader waits, and a new try starts again from the first byte: only before it.
            let retry = transfer.readers.load(Ordering::SeqCst) > 0 && *tx.borrow() == Progress::Running(0);
            if !retry || !self.connectivity().wait_before_retry(deadline, &error).await {
                return Err(error);
            }
        }
        // All the bytes are here, so the readers can leave.
        // A cancel during the commit (`sync_data` can take seconds) would lose the content.
        transfer.keep.store(true, Ordering::SeqCst);
        #[cfg(test)]
        match &self.commit_gate {
            None => {}
            Some(gate) => {
                gate.wait().await;
                gate.wait().await;
            }
        }
        // The rename must never expose a blob whose data is not on disk.
        // It can take seconds, and the folder needs the threads of the runtime.
        task::spawn_blocking(move || return writer.sync_data())
            .await
            .map_err(local)
            .or_error()?
            .map_err(local)
            .or_error()?;
        match &node.md5 {
            None => {}
            Some(expected) => {
                let actual = Md5Sum::from_bytes(hasher.finalize().into());
                if actual != *expected {
                    return Err(RemoteError::permanent(format!(
                        "checksum mismatch (expected {expected}, got {actual})"
                    )));
                }
            }
        }
        return Ok(written);
    }

    /// The content that `node` asked for is in its place, or a writer has the content now. A newer
    /// version of Drive does not count: a file that always changes must open too.
    fn has_answer(
        &self,
        node: &Node,
    ) -> Result<bool, ContentError> {
        let found = locked(&self.store, |store| {
            return store.get(node.inode);
        })
        .or_error()?;
        let is_landed = found.is_some_and(|current| return current.drive_key == node.content_key());
        if is_landed {
            return Ok(true);
        }
        return self.belongs_to_writer(node.inode);
    }

    fn inflight(&self) -> MutexGuard<'_, Inflight> {
        return lock(&self.inflight);
    }

    /// Puts a whole download in the place of the content of `inode`. Gives `false`, and changes
    /// nothing, when this content is local work now, or when the item is gone.
    fn land(
        &self,
        inode: Inode,
        size: u64,
        transfer: &Transfer,
    ) -> Result<bool, RemoteError> {
        // One lock for the check and the change: a rename can make the content local at any time.
        let mut store = self.store();
        let found = store.get(inode).map_err(local).or_error()?;
        if found.is_none_or(|node| return node.has_local_content()) {
            return Ok(false);
        }
        fs::rename(
            &transfer.part_path,
            self.blob_path(inode),
        )
        .map_err(local)
        .or_error()?;
        store
            .set_cached(inode, &transfer.content_key, size)
            .map_err(local)
            .or_error()?;
        drop(store);
        return Ok(true);
    }

    /// The content of `inode` is local work now, as the store says under the inflight lock.
    fn local_now(
        &self,
        inode: Inode,
    ) -> Result<bool, ContentError> {
        let found = locked(&self.store, |store| {
            return store.get(inode);
        })
        .or_error()?;
        return Ok(found.is_some_and(|current| return current.has_local_content()));
    }

    fn new_hold(
        &self,
        inode: Inode,
    ) -> Hold {
        self.holds.add(inode);
        return Hold {
            holds: Arc::clone(&self.holds),
            inflight: Arc::clone(&self.inflight),
            inode,
            path: self.blob_path(inode),
        };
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
            () = transfer.cancel.notified() => Err(cancelled()),
        };
        let mut inflight = self.inflight();
        // Forgotten (by a writer) or replaced by a newer version: the open files keep its bytes, but
        // it never takes the place of the content.
        let current = inflight.remove(&transfer);
        let landed = match (result, current) {
            (Err(error), _) => Err(error),
            (Ok(_), false) => Ok(false),
            (Ok(size), true) => self.land(node.inode, size, &transfer),
        };
        drop(inflight);
        match landed {
            Err(error) => {
                log_failure(&error, &node.shown_name());
                remove_part(&transfer.part_path);
                tx.send_replace(Progress::Failed(error));
                return;
            }
            Ok(false) => {
                remove_part(&transfer.part_path);
                tx.send_replace(Progress::Done);
                return;
            }
            Ok(true) => {}
        }
        tx.send_replace(Progress::Done);
        // The new content stays, also when it is larger than the budget.
        let hold = self.new_hold(node.inode);
        match self.evict() {
            Err(error) => {
                tracing::warn!("cache eviction failed: {error}");
            }
            Ok(()) => {}
        }
        drop(hold);
    }

    fn store(&self) -> MutexGuard<'_, Store> {
        return lock(&self.store);
    }

    /// The running transfer for this content, or a new one. The caller joins it before a new
    /// download starts: the download sees its readers from its first request.
    fn transfer(
        self: &Arc<Self>,
        inflight: &mut Inflight,
        join: Join,
        key: ContentKey,
        node: &Node,
    ) -> io::Result<Arc<Transfer>> {
        match inflight.get(node.inode) {
            Some(transfer) if transfer.content_key == key => {
                transfer.join(join);
                return Ok(Arc::clone(transfer));
            }
            None | Some(_) => {}
        }
        let n = self.next_part.fetch_add(1, Ordering::Relaxed);
        let part_path = self.dir.join(format!("{}.{n}.part", node.inode));
        let writer = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&part_path)
            .or_error()?;
        let (tx, rx) = watch::channel(Progress::Running(0));
        let transfer = Arc::new(Transfer {
            #[cfg(any(test, feature = "testing"))]
            awaited: watch::Sender::new(false),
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
        inflight.insert(Arc::clone(&transfer));
        let this = Arc::clone(self);
        let node = node.clone();
        let task_transfer = Arc::clone(&transfer);
        self.handle.spawn(async move {
            this.run(node, task_transfer, tx, writer).await;
        });
        return Ok(transfer);
    }
}

/// A content that stays on this device while this value lives: the only way to change it. Keep it
/// until the store has the change.
#[derive(Debug)]
#[must_use = "the cache can delete the content as soon as this value is dropped"]
pub struct Hold {
    holds: Arc<Holds>,
    inflight: Arc<Mutex<Inflight>>,
    inode: Inode,
    path: PathBuf,
}

impl Hold {
    /// Opens the content for reading and writing. While this file is open, no content of Drive
    /// replaces it.
    ///
    /// # Errors
    /// Fails when the file cannot be opened in the cache directory.
    pub fn open(&self) -> io::Result<Arc<File>> {
        // A download takes its place under this lock: before the opening, or never.
        let mut inflight = lock(&self.inflight);
        let file = self.holds.open(self.inode, &self.path).or_error()?;
        inflight.forget(self.inode);
        drop(inflight);
        return Ok(file);
    }
}

impl Drop for Hold {
    fn drop(&mut self) {
        self.holds.remove(self.inode);
    }
}

/// A reader's hold on a transfer.
#[derive(Debug)]
pub struct Reader(Arc<Transfer>);

impl Deref for Reader {
    type Target = Transfer;

    fn deref(&self) -> &Transfer {
        return &self.0;
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        let transfer = &self.0;
        if transfer.readers.fetch_sub(1, Ordering::SeqCst) != 1 || transfer.keep.load(Ordering::SeqCst) {
            return;
        }
        let transfer = Arc::clone(transfer);
        self.0
            .handle
            .spawn(async move { transfer.cancel_without_readers().await });
    }
}

/// A download that readers can wait on.
#[derive(Debug)]
pub struct Transfer {
    /// Something waits for the end of the download.
    #[cfg(any(test, feature = "testing"))]
    awaited: watch::Sender<bool>,
    cancel: Notify,
    cancel_grace: Duration,
    content_key: ContentKey,
    handle: Handle,
    inflight: Weak<Mutex<Inflight>>,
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
    #[must_use = "it only reads the progress"]
    pub fn progress(&self) -> Progress {
        return self.progress.borrow().clone();
    }

    /// Blocks until something waits for the end of the download. False when nothing does in time.
    /// Call it only from a thread outside the async runtime.
    #[cfg(any(test, feature = "testing"))]
    #[must_use = "false tells that nothing waits"]
    pub fn wait_awaited(&self) -> bool {
        let mut awaited = self.awaited.subscribe();
        return self.handle.block_on(async {
            return time::timeout(
                AWAITED_LIMIT,
                awaited.wait_for(|is_awaited| return *is_awaited),
            )
            .await
            .is_ok_and(|seen| return seen.is_ok());
        });
    }

    /// Waits until bytes `[0, end)` are on disk, or until the download ends.
    ///
    /// # Errors
    /// Fails when the download fails or is cancelled.
    pub async fn wait_until(
        &self,
        end: u64,
    ) -> io::Result<()> {
        let mut rx = self.progress.clone();
        let state = rx
            .wait_for(|progress| match progress {
                Progress::Done | Progress::Failed(_) => return true,
                Progress::Running(written) => return *written >= end,
            })
            .await
            .map_or_else(
                |_| return Progress::Failed(RemoteError::transient(ABANDONED)),
                |progress| return progress.clone(),
            );
        match state {
            Progress::Failed(error) => return Err(io::Error::other(error.message)),
            Progress::Running(_) | Progress::Done => return Ok(()),
        }
    }

    /// Cancels the download when nobody comes back within the grace period.
    async fn cancel_without_readers(self: &Arc<Self>) {
        time::sleep(self.cancel_grace).await;
        let inflight = match self.inflight.upgrade() {
            None => return,
            Some(inflight) => inflight,
        };
        // Decided under the lock `open` holds while joining: a reader arriving now either
        // joined already (readers > 0) or will start a fresh download.
        let mut inflight = lock(&inflight);
        if self.readers.load(Ordering::SeqCst) != 0 || self.keep.load(Ordering::SeqCst) {
            return;
        }
        // A transfer that is not current any more (forgotten, replaced) is cancelled too.
        inflight.remove(self);
        self.cancel.notify_one();
        drop(inflight);
    }

    /// Waits for the end of the download.
    async fn finished(&self) -> Result<(), RemoteError> {
        let mut rx = self.progress.clone();
        #[cfg(any(test, feature = "testing"))]
        self.awaited.send_replace(true);
        let state = rx
            .wait_for(|progress| return !matches!(progress, Progress::Running(_)))
            .await
            .map_or_else(
                |_| return Progress::Failed(RemoteError::transient(ABANDONED)),
                |progress| return progress.clone(),
            );
        match state {
            Progress::Done => return Ok(()),
            Progress::Failed(error) => return Err(error),
            // Never: the wait ends with the download.
            Progress::Running(_) => return Err(RemoteError::transient(ABANDONED)),
        }
    }

    fn join(
        &self,
        join: Join,
    ) {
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

/// The current download of each inode.
#[derive(Debug, Default)]
struct Inflight(HashMap<Inode, Arc<Transfer>>);

impl Inflight {
    /// Forgets the transfer of `inode`, so that it never lands in place.
    /// Without readers, it stops at once. Else, the last reader that leaves stops it.
    fn forget(
        &mut self,
        inode: Inode,
    ) {
        let transfer = match self.0.remove(&inode) {
            None => return,
            Some(transfer) => transfer,
        };
        transfer.keep.store(false, Ordering::SeqCst);
        if transfer.readers.load(Ordering::SeqCst) == 0 {
            transfer.cancel.notify_one();
        }
    }

    fn get(
        &self,
        inode: Inode,
    ) -> Option<&Arc<Transfer>> {
        return self.0.get(&inode);
    }

    fn insert(
        &mut self,
        transfer: Arc<Transfer>,
    ) {
        self.0.insert(transfer.inode, transfer);
    }

    /// Removes `transfer`. False when it is not current any more: forgotten or replaced.
    fn remove(
        &mut self,
        transfer: &Arc<Transfer>,
    ) -> bool {
        let current = self
            .get(transfer.inode)
            .is_some_and(|running| return Arc::ptr_eq(running, transfer));
        if current {
            self.0.remove(&transfer.inode);
        }
        return current;
    }
}

/// The end of a download without readers: a new reader starts it again.
fn cancelled() -> RemoteError {
    return RemoteError {
        cause: RemoteCause::Cancelled,
        ..RemoteError::transient("download cancelled: no more readers")
    };
}

/// The item of Drive that has the content of `node`. A new item has none.
fn drive_id_of(node: &Node) -> io::Result<&FileId> {
    return node.file_id.as_ref().ok_or_else(|| {
        return io::Error::other("the item is not on Drive");
    });
}

/// An error of this device during a download: a new try does not help.
fn local<E>(error: E) -> RemoteError
where
    E: Display,
{
    return RemoteError::permanent(error.to_string());
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    return mutex.lock().unwrap_or_else(PoisonError::into_inner);
}

/// A cancelled download is expected (nobody reads it any more): only failures are warnings.
fn log_failure(
    error: &RemoteError,
    name: &str,
) {
    if error.cause == RemoteCause::Cancelled {
        tracing::debug!(file = %name, "{error}");
        return;
    }
    tracing::warn!(file = %name, "download failed: {error}");
}

fn remove_if_exists(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => return Ok(()),
    }
}

/// Deletes the part file of a download that does not land. One that stays goes at the next start.
fn remove_part(path: &Path) {
    match remove_if_exists(path) {
        Err(error) => {
            tracing::warn!(
                "cannot delete {}: {error}",
                path.display()
            );
        }
        Ok(()) => {}
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::FileExt as _;
    use std::thread;
    use std::thread::JoinHandle;
    use std::time::Instant;
    use std::time::SystemTime;

    use tokio::runtime;
    use tokio::runtime::Runtime;
    use tokio::task;

    use super::*;
    use crate::naming::LocalName;
    use crate::store::values::ROOT_INODE;
    use crate::sync::initial_load;
    use crate::sync::poll_changes;
    use crate::testing::FakeDrive;
    use crate::testing::ROOT_ID;
    use crate::testing::md5_sum;

    /// A wait gets this long only in a test that fails.
    const LIMIT: Duration = Duration::from_secs(10);

    struct Fixture {
        dir: tempfile::TempDir,
        downloads: Arc<Downloads<FakeDrive>>,
        drive: Arc<FakeDrive>,
        runtime: Runtime,
        store: Arc<Mutex<Store>>,
        /// The last download that `read_all` started for each name: `wait_done` reads its end.
        transfers: Mutex<HashMap<String, Arc<Transfer>>>,
    }

    impl Fixture {
        /// Waits for the end of a download.
        fn end_of(
            &self,
            transfer: &Transfer,
        ) -> Result<(), RemoteError> {
            return self
                .runtime
                .block_on(async { return time::timeout(LIMIT, transfer.finished()).await })
                .unwrap_or_else(|_| return Err(RemoteError::transient("no end in time")));
        }

        /// The network comes back when a request finds that it is lost.
        fn network_returns(&self) -> JoinHandle<()> {
            let drive = Arc::clone(&self.drive);
            let runtime = self.runtime.handle().clone();
            return thread::spawn(move || {
                runtime.block_on(drive.connectivity().offline());
                drive.fail_downloads(false);
            });
        }

        fn node(
            &self,
            name: &str,
        ) -> Node {
            let store = self.store.lock().unwrap();
            return store.lookup(&LocalName::new(name), ROOT_INODE).unwrap().unwrap();
        }

        fn read_all(
            &self,
            name: &str,
        ) -> Vec<u8> {
            let node = self.node(name);
            match self.downloads.open(&node).unwrap() {
                Content::Downloading { file, transfer } => {
                    self.transfers
                        .lock()
                        .unwrap()
                        .insert(name.to_owned(), Arc::clone(&transfer.0));
                    self.runtime.block_on(transfer.wait_until(node.size)).unwrap();
                    let mut out = vec![0; usize::try_from(node.size).unwrap()];
                    file.read_exact_at(&mut out, 0).unwrap();
                    return out;
                }
                Content::Edited(mut file) | Content::Local(mut file) => {
                    self.transfers.lock().unwrap().remove(name);
                    let mut out = Vec::new();
                    io::copy(&mut file, &mut out).unwrap();
                    return out;
                }
            }
        }

        /// Waits until the content of `name` is cached. The commit comes after the last byte.
        /// A download that ends without a cached content stops the test at once, with its reason.
        fn wait_done(
            &self,
            name: &str,
        ) {
            let node = self.node(name);
            let transfer = self
                .transfers
                .lock()
                .unwrap()
                .get(name)
                .cloned()
                .or_else(|| return self.downloads.inflight().get(node.inode).cloned());
            match transfer {
                None => {}
                Some(transfer) => self
                    .end_of(&transfer)
                    .unwrap_or_else(|error| panic!("{name}: the download failed: {error}")),
            }
            let node = self.store.lock().unwrap().get(node.inode).unwrap().unwrap();
            assert!(
                node.is_cached(),
                "{name}: the download ended, but its content was not cached"
            );
        }

        /// Waits until the download of `name` made room in the cache: its last step.
        fn wait_evicted(
            &self,
            name: &str,
        ) {
            let transfer = self.transfers.lock().unwrap().get(name).cloned().unwrap();
            let mut progress = transfer.progress.clone();
            // The task of the download holds the sender: it goes away with the task.
            let ended = self.runtime.block_on(async {
                return time::timeout(
                    LIMIT,
                    progress.wait_for(|_| return false),
                )
                .await;
            });
            assert!(
                ended.unwrap().is_err(),
                "{name}: the task is over"
            );
        }
    }

    /// A fixture whose downloads wait for the permits of `gate`.
    struct Gated {
        fixture: Fixture,
        gate: Arc<Semaphore>,
    }

    /// The parts of a content that still downloads.
    struct OpenDownload {
        file: File,
        transfer: Reader,
    }

    /// Two programs that open the same file for writing. Drive has a newer version: `second` waits
    /// for it, and `first` has the content from before.
    struct TwoWriters {
        first: Hold,
        fixture: Fixture,
        gate: Arc<Semaphore>,
        second: task::JoinHandle<Result<Hold, ContentError>>,
    }

    /// A file on Drive before the test.
    struct TestFile<'file> {
        content: &'file [u8],
        name: &'file str,
    }

    #[test]
    fn a_discarded_content_is_not_replaced_by_its_download() {
        let Gated { fixture, gate } = gated(&[file("video", b"0123456789abcdef")]);
        let node = fixture.node("video");
        let OpenDownload { file, transfer } = downloading(fixture.downloads.open(&node).unwrap());
        drop(fixture.downloads.hold_empty(node.inode).unwrap());
        fs::write(
            fixture.downloads.blob_path(node.inode),
            b"new",
        )
        .unwrap();
        gate.add_permits(10);
        // The reader still gets the whole content it opened.
        fixture.runtime.block_on(transfer.wait_until(16)).unwrap();
        let mut all = [0_u8; 16];
        file.read_exact_at(&mut all, 0).unwrap();
        assert_eq!(&all, b"0123456789abcdef");
        fixture.runtime.block_on(async {
            transfer.finished().await.unwrap();
        });
        // The download did not take the place of the new content.
        assert_eq!(
            fs::read(fixture.downloads.blob_path(node.inode)).unwrap(),
            b"new"
        );
        assert!(
            !fixture
                .store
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
        let Gated { fixture, gate } = gated(&[
            file("deleted", b"0123456789abcdef"),
            file("freed", b"fedcba9876543210"),
        ]);
        let deleted = fixture.node("deleted");
        let freed = fixture.node("freed");
        let reader = downloading(fixture.downloads.open(&deleted).unwrap()).transfer;
        let opened = downloading(fixture.downloads.open(&freed).unwrap()).transfer;
        let pinned = fixture.runtime.spawn({
            let downloads = Arc::clone(&fixture.downloads);
            let freed = freed.clone();
            async move { return downloads.ensure_cached(&freed).await }
        });
        assert!(opened.wait_awaited());
        drop(opened);
        // Deleted while a reader reads it; freed ("online only") while it is pinned.
        fixture.downloads.drop_blobs(&[deleted.inode]);
        fixture.downloads.free(freed.inode).unwrap();
        gate.add_permits(20);
        fixture.runtime.block_on(reader.wait_until(16)).unwrap();
        // Whether the forgotten download succeeds does not matter: only what it leaves.
        let _outcome: Result<(), ContentError> = fixture.runtime.block_on(pinned).unwrap();
        fixture.end_of(&reader).unwrap();
        let left = fs::read_dir(fixture.dir.path().join("blobs")).unwrap();
        assert_eq!(
            left.count(),
            0,
            "no content, no part file"
        );
        for node in [&deleted, &freed] {
            let current = fixture.store.lock().unwrap().get(node.inode).unwrap().unwrap();
            assert!(!current.is_cached(), "{}", node.name);
        }
    }

    #[test]
    fn a_download_with_all_its_bytes_survives_a_slow_commit() {
        let gate = Arc::new(Barrier::new(2));
        let mut fixture = fixture(
            FakeDrive::default(),
            &[file("a", b"aaaaaaaa")],
            1 << 20,
        );
        Arc::get_mut(&mut fixture.downloads).unwrap().commit_gate = Some(Arc::clone(&gate));
        let transfer = downloading(fixture.downloads.open(&fixture.node("a")).unwrap()).transfer;
        let download = Arc::clone(&transfer.0);
        // The reader gets all the bytes and leaves; the commit (`sync_data`) is still running
        // after the grace period.
        fixture.runtime.block_on(gate.wait());
        drop(transfer);
        fixture.runtime.block_on(download.cancel_without_readers());
        fixture.runtime.block_on(gate.wait());
        fixture.wait_done("a");
    }

    #[test]
    fn a_download_does_not_replace_a_content_open_for_writing() {
        let gate = Arc::new(Semaphore::new(10));
        let fixture = fixture(
            FakeDrive::with_gate(Arc::clone(&gate), 4),
            &[file("a", b"first")],
            1 << 20,
        );
        fixture.read_all("a");
        fixture.wait_done("a");
        // The writer comes between the start of the download and its end.
        let node = fixture.node("a");
        let hold = fixture.runtime.block_on(fixture.downloads.hold(node.inode)).unwrap();
        gate.forget_permits(10);
        fixture.drive.update_content(b"of the phone", &node.drive_id());
        fixture
            .runtime
            .block_on(poll_changes(
                &*fixture.drive,
                &fixture.store,
            ))
            .unwrap();
        let newer = fixture.node("a");
        let reader = downloading(fixture.downloads.open(&newer).unwrap()).transfer;
        let writer = hold.open().unwrap();
        gate.add_permits(10);
        fixture.end_of(&reader).unwrap();

        writer.write_all_at(b"F", 0).unwrap();
        assert_eq!(
            fs::read(fixture.downloads.blob_path(node.inode)).unwrap(),
            b"First"
        );
        // A pinned file waits for the close too.
        fixture
            .runtime
            .block_on(fixture.downloads.ensure_cached(&newer))
            .unwrap();
        assert!(!fixture.node("a").is_cached());
        // The close of the writer is enough: another hold can stay.
        drop((reader, writer));
        assert_eq!(fixture.read_all("a"), b"of the phone");
        fixture.wait_done("a");
        drop(hold);
    }

    #[test]
    fn a_download_does_not_replace_a_content_written_then_closed() {
        let gate = Arc::new(Semaphore::new(10));
        let fixture = fixture(
            FakeDrive::with_gate(Arc::clone(&gate), 4),
            &[
                file("closed", b"first"),
                file("local", b"first"),
            ],
            1 << 20,
        );
        for name in ["closed", "local"] {
            fixture.read_all(name);
            fixture.wait_done(name);
        }
        let hold = fixture
            .runtime
            .block_on(fixture.downloads.hold(fixture.node("closed").inode))
            .unwrap();
        gate.forget_permits(10);
        for name in ["closed", "local"] {
            fixture.drive.update_content(
                b"of the phone",
                &fixture.node(name).drive_id(),
            );
        }
        fixture
            .runtime
            .block_on(poll_changes(
                &*fixture.drive,
                &fixture.store,
            ))
            .unwrap();
        let readers = ["closed", "local"].map(|name| {
            return downloading(fixture.downloads.open(&fixture.node(name)).unwrap()).transfer;
        });
        // One is written and closed, the other becomes local without an opening.
        let writer = hold.open().unwrap();
        writer.write_all_at(b"F", 0).unwrap();
        drop((writer, hold));
        for name in ["closed", "local"] {
            let inode = fixture.node(name).inode;
            locked(&fixture.store, |store| {
                return store.local_write(inode, SystemTime::now(), 5);
            })
            .unwrap();
        }
        gate.add_permits(20);
        for reader in &readers {
            fixture.end_of(reader).unwrap();
        }
        assert_eq!(fixture.read_all("closed"), b"First");
        assert_eq!(fixture.read_all("local"), b"first");
    }

    #[test]
    fn a_range_read_waits_for_the_network() {
        let fixture = fixture(
            FakeDrive::default(),
            &[file("a", b"data")],
            1 << 20,
        );
        fixture.drive.fail_downloads(true);
        let back = fixture.network_returns();
        let data = fixture
            .runtime
            .block_on(fixture.downloads.read_range(2, &fixture.node("a"), 1))
            .unwrap();
        back.join().unwrap();
        assert_eq!(data, b"at");
    }

    #[test]
    fn a_reader_coming_back_within_the_grace_period_keeps_the_download() {
        let Gated { fixture, gate } = gated(&[file("video", b"0123456789abcdef")]);
        let node = fixture.node("video");
        let transfer = downloading(fixture.downloads.open(&node).unwrap()).transfer;
        let observer = Arc::clone(&transfer.0);
        drop(transfer);
        let again = downloading(fixture.downloads.open(&node).unwrap()).transfer;
        assert!(Arc::ptr_eq(&again.0, &observer));
        fixture.runtime.block_on(observer.cancel_without_readers());
        gate.add_permits(10);
        fixture.runtime.block_on(again.wait_until(16)).unwrap();
        fixture.wait_done("video");
    }

    #[test]
    fn a_second_writer_gets_the_content_that_the_first_one_opens() {
        let TwoWriters {
            first,
            fixture,
            gate: _gate,
            second,
        } = two_writers();
        let written = first.open().unwrap();
        let shared = fixture.runtime.block_on(second).unwrap().unwrap().open().unwrap();
        assert!(Arc::ptr_eq(&written, &shared));
    }

    #[test]
    fn a_second_writer_opens_the_file_when_the_first_one_closes_at_once() {
        let TwoWriters {
            first,
            fixture,
            gate,
            second,
        } = two_writers();
        drop(first.open().unwrap());
        gate.add_permits(10);
        let hold = fixture.runtime.block_on(second).unwrap().unwrap();
        let content = fs::read(fixture.downloads.blob_path(fixture.node("a").inode)).unwrap();
        drop(hold);
        // The content from before only if the first writer still had it at this moment.
        assert!(
            [&b"first"[..], b"of the phone"].contains(&content.as_slice()),
            "{content:?}"
        );
    }

    #[test]
    fn a_smaller_budget_applies_at_once() {
        let fixture = fixture(
            FakeDrive::default(),
            &[
                file("a", b"aaaaaaaa"),
                file("b", b"bbbbbbbb"),
            ],
            1 << 20,
        );
        for name in ["a", "b"] {
            fixture.read_all(name);
            fixture.wait_done(name);
        }
        assert_eq!(
            fixture.store.lock().unwrap().cache_usage().unwrap(),
            16
        );
        fixture.downloads.set_max_bytes(8).unwrap();
        assert_eq!(fixture.downloads.max_bytes(), 8);
        assert!(fixture.store.lock().unwrap().cache_usage().unwrap() <= 8);
    }

    #[test]
    fn a_file_opened_during_an_eviction_is_kept() {
        let fixture = fixture(
            FakeDrive::default(),
            &[file("a", b"aaaaaaaa")],
            1 << 20,
        );
        let node = fixture.node("a");
        fixture
            .runtime
            .block_on(fixture.downloads.ensure_cached(&node))
            .unwrap();
        // The eviction starts, and waits for the store.
        let store = fixture.store.lock().unwrap();
        let downloads = Arc::clone(&fixture.downloads);
        let eviction = thread::spawn(move || return downloads.set_max_bytes(0));
        thread::sleep(Duration::from_millis(50));
        let hold = fixture.downloads.new_hold(node.inode);
        drop(store);
        eviction.join().unwrap().unwrap();
        assert!(fixture.downloads.blob_path(node.inode).exists());
        drop(hold);
    }

    #[test]
    fn content_open_for_writing_is_kept() {
        let fixture = fixture(
            FakeDrive::default(),
            &[file("a", b"aaaaaaaa")],
            1 << 20,
        );
        let node = fixture.node("a");
        fixture.read_all("a");
        fixture.wait_done("a");
        // The end of the download holds the content too.
        fixture.wait_evicted("a");
        let blob = fixture.downloads.blob_path(node.inode);
        let first = fixture.runtime.block_on(fixture.downloads.hold(node.inode)).unwrap();
        let second = fixture.runtime.block_on(fixture.downloads.hold(node.inode)).unwrap();
        fixture.downloads.free(ROOT_INODE).unwrap();
        fixture.downloads.set_max_bytes(0).unwrap();
        assert!(blob.exists());
        drop(first);
        fixture.downloads.evict().unwrap();
        assert!(blob.exists(), "still open once");
        drop(second);
        fixture.downloads.evict().unwrap();
        assert!(!blob.exists());
    }

    #[test]
    fn corrupted_content_is_rejected() {
        let fixture = fixture(
            FakeDrive::default(),
            &[file("a", b"data")],
            1 << 20,
        );
        let mut node = fixture.node("a");
        node.md5 = Some(md5_sum(b"other"));
        let transfer = downloading(fixture.downloads.open(&node).unwrap()).transfer;
        let err = fixture.runtime.block_on(transfer.wait_until(u64::MAX)).unwrap_err();
        assert!(err.to_string().contains("checksum mismatch"));
        assert!(
            !fixture
                .store
                .lock()
                .unwrap()
                .get(node.inode)
                .unwrap()
                .unwrap()
                .is_cached()
        );
    }

    fn downloading(content: Content) -> OpenDownload {
        match content {
            Content::Downloading { file, transfer } => return OpenDownload { file, transfer },
            Content::Edited(_) | Content::Local(_) => panic!("expected a download"),
        }
    }

    #[test]
    fn downloads_then_serves_from_cache() {
        let fixture = fixture(
            FakeDrive::default(),
            &[file("a.txt", b"hello world")],
            1 << 20,
        );
        assert_eq!(
            fixture.read_all("a.txt"),
            b"hello world"
        );
        fixture.wait_done("a.txt");
        let node = fixture.node("a.txt");
        assert!(matches!(
            fixture.downloads.open(&node).unwrap(),
            Content::Local(_)
        ));
        assert_eq!(
            fixture.read_all("a.txt"),
            b"hello world"
        );
        assert!(fixture.dir.path().join("blobs").join(node.inode.to_string()).exists());
    }

    #[test]
    fn downloads_without_readers_are_cancelled() {
        let Gated { fixture, gate } = gated(&[file("video", b"0123456789abcdef")]);
        let node = fixture.node("video");
        let transfer = downloading(fixture.downloads.open(&node).unwrap()).transfer;
        let observer = Arc::clone(&transfer.0);
        drop(transfer);
        // Its chunks never come: only the cancel ends it.
        assert_eq!(
            fixture.end_of(&observer).unwrap_err().cause,
            RemoteCause::Cancelled
        );
        gate.add_permits(10);
        assert!(
            !fixture
                .store
                .lock()
                .unwrap()
                .get(node.inode)
                .unwrap()
                .unwrap()
                .is_cached()
        );
        // A later open starts a fresh download that completes.
        assert_eq!(
            fixture.read_all("video"),
            b"0123456789abcdef"
        );
    }

    #[test]
    fn failed_downloads_wait_for_the_network_while_a_reader_waits() {
        let fixture = fixture(
            FakeDrive::default(),
            &[file("a", b"data")],
            1 << 20,
        );
        fixture.drive.fail_downloads(true);
        let node = fixture.node("a");
        let transfer = downloading(fixture.downloads.open(&node).unwrap()).transfer;
        let back = fixture.network_returns();
        fixture.runtime.block_on(transfer.wait_until(4)).unwrap();
        back.join().unwrap();
        assert_eq!(fixture.read_all("a"), b"data");
    }

    const fn file<'file>(
        name: &'file str,
        content: &'file [u8],
    ) -> TestFile<'file> {
        return TestFile { content, name };
    }

    fn fixture(
        drive: FakeDrive,
        files: &[TestFile<'_>],
        max_bytes: u64,
    ) -> Fixture {
        for TestFile { content, name } in files {
            drive.create_file(content, name, &ROOT_ID);
        }
        let runtime = runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let drive = Arc::new(drive);
        let store = Arc::new(Mutex::new(
            Store::open_in_memory().unwrap(),
        ));
        runtime.block_on(initial_load(&*drive, &store)).unwrap();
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
            .with_cancel_grace(Duration::from_millis(50)),
        );
        return Fixture {
            dir,
            downloads,
            drive,
            runtime,
            store,
            transfers: Mutex::default(),
        };
    }

    fn gated(files: &[TestFile<'_>]) -> Gated {
        let gate = Arc::new(Semaphore::new(0));
        let drive = FakeDrive::with_gate(Arc::clone(&gate), 4);
        return Gated {
            fixture: fixture(drive, files, 1 << 20),
            gate,
        };
    }

    #[test]
    fn least_recently_used_content_is_evicted() {
        let fixture = fixture(
            FakeDrive::default(),
            &[
                file("a", b"aaaaaaaa"),
                file("b", b"bbbbbbbb"),
                file("c", b"cccccccc"),
            ],
            20,
        );
        // Not the order of the inodes: only the time of the last use gives it.
        for name in ["c", "b", "a"] {
            fixture.read_all(name);
            fixture.wait_done(name);
        }
        fixture.wait_evicted("a");
        let cached = |name: &str| {
            let inode = fixture.node(name).inode;
            return fixture.store.lock().unwrap().get(inode).unwrap().unwrap().is_cached();
        };
        assert!(!cached("c"), "oldest entry evicted");
        assert!(cached("a") && cached("b"));
        assert!(fixture.store.lock().unwrap().cache_usage().unwrap() <= 20);
        assert!(
            !fixture
                .dir
                .path()
                .join("blobs")
                .join(fixture.node("c").inode.to_string())
                .exists()
        );
    }

    #[test]
    fn pinned_downloads_complete_without_readers() {
        let Gated { fixture, gate } = gated(&[file("doc", b"0123456789abcdef")]);
        let node = fixture.node("doc");
        // A reader starts the download, then leaves; pinning takes it over.
        let transfer = downloading(fixture.downloads.open(&node).unwrap()).transfer;
        let downloads = Arc::clone(&fixture.downloads);
        let pinned = fixture.runtime.spawn({
            let node = node.clone();
            async move { return downloads.ensure_cached(&node).await }
        });
        assert!(transfer.wait_awaited());
        let download = Arc::clone(&transfer.0);
        drop(transfer);
        fixture.runtime.block_on(download.cancel_without_readers());
        gate.add_permits(10);
        fixture.runtime.block_on(pinned).unwrap().unwrap();
        assert!(
            fixture
                .store
                .lock()
                .unwrap()
                .get(node.inode)
                .unwrap()
                .unwrap()
                .is_cached()
        );
        // Already cached: returns at once.
        fixture
            .runtime
            .block_on(fixture.downloads.ensure_cached(&node))
            .unwrap();
    }

    #[test]
    fn pinning_reports_download_failures() {
        let fixture = fixture(
            FakeDrive::default(),
            &[file("a", b"data")],
            1 << 20,
        );
        fixture.drive.fail_downloads(true);
        let node = fixture.node("a");
        let err = fixture
            .runtime
            .block_on(fixture.downloads.ensure_cached(&node))
            .unwrap_err();
        assert!(matches!(err, ContentError::Download(_)));
    }

    #[test]
    fn readers_only_wait_for_the_bytes_they_need() {
        let gate = Arc::new(Semaphore::new(0));
        let drive = FakeDrive::with_gate(Arc::clone(&gate), 4);
        let fixture = fixture(
            drive,
            &[file("big", b"0123456789abcdef")],
            1 << 20,
        );
        let node = fixture.node("big");
        let OpenDownload { file, transfer } = downloading(fixture.downloads.open(&node).unwrap());
        // A second reader joins the same transfer.
        drop(downloading(
            fixture.downloads.open(&node).unwrap(),
        ));

        gate.add_permits(1);
        fixture.runtime.block_on(transfer.wait_until(4)).unwrap();
        let mut head = [0_u8; 4];
        file.read_exact_at(&mut head, 0).unwrap();
        assert_eq!(&head, b"0123");
        assert_eq!(
            transfer.progress(),
            Progress::Running(4)
        );

        gate.add_permits(3);
        fixture.runtime.block_on(transfer.wait_until(16)).unwrap();
        let mut tail = [0_u8; 4];
        file.read_exact_at(&mut tail, 12).unwrap();
        assert_eq!(&tail, b"cdef");
        fixture.wait_done("big");
    }

    #[test]
    fn remote_edits_invalidate_the_cached_copy() {
        let fixture = fixture(
            FakeDrive::default(),
            &[file("a", b"v1")],
            1 << 20,
        );
        assert_eq!(fixture.read_all("a"), b"v1");
        fixture.wait_done("a");
        let id = fixture.node("a").drive_id();
        fixture.drive.update_content(b"version 2", &id);
        fixture
            .runtime
            .block_on(poll_changes(
                &*fixture.drive,
                &fixture.store,
            ))
            .unwrap();
        assert_eq!(fixture.read_all("a"), b"version 2");
    }

    #[test]
    fn settling_lets_a_download_without_readers_finish() {
        let gate = Arc::new(Semaphore::new(1));
        let drive = FakeDrive::with_gate(Arc::clone(&gate), 4);
        let fixture = fixture(
            drive,
            &[file("a", b"0123456789")],
            1 << 20,
        );
        let node = fixture.node("a");
        let transfer = downloading(fixture.downloads.open(&node).unwrap()).transfer;
        let runtime = fixture.runtime.handle().clone();
        let release = thread::spawn(move || {
            assert!(transfer.wait_awaited());
            // The reader goes away: without settling, this cancels the download.
            let download = Arc::clone(&transfer.0);
            drop(transfer);
            runtime.block_on(download.cancel_without_readers());
            gate.add_permits(8);
        });
        drop(
            fixture
                .runtime
                .block_on(fixture.downloads.hold_settled(&[node.inode, Inode::new(999)])),
        );
        release.join().unwrap();
        assert_eq!(
            fs::read(fixture.downloads.blob_path(node.inode)).unwrap(),
            b"0123456789"
        );
        // Nothing to wait for: returns at once.
        drop(fixture.runtime.block_on(fixture.downloads.hold_settled(&[node.inode])));
    }

    /// A download cancelled after its last byte: `wait_done` gives the reason at once.
    #[test]
    #[should_panic(expected = "a: the download failed: download cancelled")]
    fn wait_done_reports_why_a_download_did_not_land() {
        let gate = Arc::new(Barrier::new(2));
        let mut fixture = fixture(
            FakeDrive::default(),
            &[file("a", b"aaaaaaaa")],
            1 << 20,
        );
        Arc::get_mut(&mut fixture.downloads).unwrap().commit_gate = Some(Arc::clone(&gate));
        assert_eq!(fixture.read_all("a"), b"aaaaaaaa");
        // Forgotten without readers: cancelled at once. The gate stays closed, so the commit
        // cannot win the race.
        drop(fixture.downloads.hold_empty(fixture.node("a").inode).unwrap());
        fixture.wait_done("a");
    }

    fn two_writers() -> TwoWriters {
        let gate = Arc::new(Semaphore::new(10));
        let fixture = fixture(
            FakeDrive::with_gate(Arc::clone(&gate), 4),
            &[file("a", b"first")],
            1 << 20,
        );
        fixture.read_all("a");
        fixture.wait_done("a");
        let node = fixture.node("a");
        let first = fixture.runtime.block_on(fixture.downloads.hold(node.inode)).unwrap();
        gate.forget_permits(10);
        fixture.drive.update_content(b"of the phone", &node.drive_id());
        fixture
            .runtime
            .block_on(poll_changes(
                &*fixture.drive,
                &fixture.store,
            ))
            .unwrap();
        let downloads = Arc::clone(&fixture.downloads);
        let second = fixture
            .runtime
            .spawn(async move { return downloads.hold(node.inode).await });
        let start = Instant::now();
        while fixture.downloads.inflight().get(node.inode).is_none() {
            assert!(start.elapsed() < LIMIT);
            thread::yield_now();
        }
        return TwoWriters {
            first,
            fixture,
            gate,
            second,
        };
    }
}
