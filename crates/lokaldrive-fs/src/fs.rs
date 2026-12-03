//! The Lokal Drive filesystem.
//!
//! Metadata comes from the local store, so browsing never touches the network. File contents
//! are downloaded on first open; reads only wait for the bytes they need. Performance relies on
//! the kernel caches: long attribute/entry TTLs with explicit invalidation,
//! `READDIRPLUS`, and `FOPEN_KEEP_CACHE` when a file is reopened with unchanged content.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::unix::fs::FileExt as _;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime};

use fuser::{
    Errno, FileAttr, FileHandle, FileType, Filesystem, FopenFlags, INodeNo, InitFlags,
    KernelConfig, LockOwner, Notifier, OpenAccMode, OpenFlags, RenameFlags, ReplyAttr, ReplyCreate,
    ReplyData, ReplyDirectory, ReplyDirectoryPlus, ReplyEmpty, ReplyEntry, ReplyOpen, ReplyStatfs,
    ReplyWrite, ReplyXattr, Request, TimeOrNow, WriteFlags,
};
use lokaldrive_core::cache::{Content, Downloads, Edit, Reader};
use lokaldrive_core::remote::Quota;
use lokaldrive_core::remote::google_doc_content;
use lokaldrive_core::store::{ApplyOutcome, Invalidation};
use lokaldrive_core::{Inode, Node, NodeKind, Pin, ROOT_INODE, RemoteDrive, Store, StoreError};

/// Explicit pin setting: `inherit`, `pinned` or `online-only`.
pub const XATTR_PIN: &str = "user.lokaldrive.pin";
/// Where the content is: `pinned`, `pinned-pending`, `cached` or `online`.
pub const XATTR_STATE: &str = "user.lokaldrive.state";

/// Size of the blocks fetched directly from Drive.
const AHEAD_BLOCK: u64 = 4 << 20;
/// Reads further than this ahead of a running download are fetched directly from Drive.
const AHEAD_THRESHOLD: u64 = 8 << 20;
const BLOCK_SIZE: u32 = 4096;
/// Readahead and maximum request size: large requests mean fewer round trips.
const MAX_IO_BYTES: u32 = 1024 * 1024;
const O_TRUNC: i32 = 0o1000;
const SHORTCUT_TTL: Duration = Duration::from_secs(1);
/// Reported capacity when the account has no quota.
const UNLIMITED_BYTES: u64 = 1 << 50;

#[derive(Debug, Clone)]
pub struct FsOptions {
    pub gid: u32,
    /// Thumbnailers may download online-only files up to this size; larger ones are refused,
    /// so browsing a folder of videos does not fetch them all.
    pub thumbnail_max_bytes: Arc<AtomicU64>,
    /// How long the kernel may cache entries and attributes. Safe to keep long: every remote
    /// change is invalidated explicitly.
    pub ttl: Duration,
    /// Owner reported for every file (the mounting user).
    pub uid: u32,
    /// Local changes allowed (and sent to Drive); otherwise every write fails with `EROFS`.
    pub writable: bool,
}

/// What the filesystem asks of the daemon.
pub trait Hooks: Send + Sync + 'static {
    /// Something changed locally: the uploader should run soon.
    fn local_change(&self);
    /// `setfattr -n user.lokaldrive.pin`: same as `lokaldrive pin|unpin|free`.
    fn set_pin(&self, inode: Inode, pin: Pin) -> Result<(), String>;
}

/// Lets the change poller invalidate kernel caches after the filesystem is mounted.
pub struct Invalidator<R> {
    shared: Arc<Shared<R>>,
}

impl<R: RemoteDrive> Invalidator<R> {
    /// Applies the effects of remote changes: kernel invalidations and cache cleanup.
    ///
    /// Must not be called from a FUSE request handler (the kernel may wait on this daemon).
    pub fn apply(&self, notifier: &Notifier, outcome: &ApplyOutcome) {
        for invalidation in &outcome.invalidations {
            let result = match invalidation {
                Invalidation::Entry { name, parent } => {
                    notifier.inval_entry(INodeNo(*parent), OsStr::new(name))
                }
                Invalidation::Inode(inode) => {
                    self.shared.served().remove(inode);
                    notifier.inval_inode(INodeNo(*inode), 0, 0)
                }
            };
            // ENOENT only means the kernel had nothing cached.
            if let Err(e) = result
                && e.kind() != io::ErrorKind::NotFound
            {
                tracing::debug!(?invalidation, "kernel invalidation failed: {e}");
            }
        }
        self.shared.downloads.drop_blobs(&outcome.dropped_blobs);
    }

    /// Storage quota reported by `statfs` (`df`).
    pub fn set_quota(&self, quota: Quota) {
        *self
            .shared
            .quota
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(quota);
    }
}

impl<R> Clone for Invalidator<R> {
    fn clone(&self) -> Self {
        Self {
            shared: Arc::clone(&self.shared),
        }
    }
}

pub struct LokalFs<R> {
    handles: Mutex<HashMap<u64, Arc<OpenFile>>>,
    hooks: Arc<dyn Hooks>,
    /// Times shown for the root, which has none on Drive.
    mounted_at: SystemTime,
    next_fh: AtomicU64,
    options: FsOptions,
    shared: Arc<Shared<R>>,
}

impl<R: RemoteDrive> LokalFs<R> {
    #[must_use]
    pub fn invalidator(&self) -> Invalidator<R> {
        Invalidator {
            shared: Arc::clone(&self.shared),
        }
    }

    pub fn new(
        downloads: Arc<Downloads<R>>,
        hooks: Arc<dyn Hooks>,
        options: FsOptions,
        store: Arc<Mutex<Store>>,
    ) -> Self {
        Self {
            handles: Mutex::default(),
            hooks,
            mounted_at: SystemTime::now(),
            next_fh: AtomicU64::new(1),
            options,
            shared: Arc::new(Shared {
                downloads,
                quota: Mutex::default(),
                served: Mutex::default(),
                store,
            }),
        }
    }

    fn attr(&self, node: &Node) -> FileAttr {
        let (kind, perm, nlink) = match node.kind {
            NodeKind::Directory => (FileType::Directory, 0o755, 2),
            NodeKind::File => (FileType::RegularFile, 0o644, 1),
            NodeKind::GoogleDoc => (FileType::RegularFile, 0o444, 1),
            NodeKind::Shortcut => (FileType::Symlink, 0o777, 1),
        };
        let (modified, created) = self.times(node);
        FileAttr {
            atime: modified,
            blksize: BLOCK_SIZE,
            blocks: node.size.div_ceil(512),
            crtime: created,
            ctime: modified,
            flags: 0,
            gid: self.options.gid,
            ino: INodeNo(node.inode),
            kind,
            mtime: modified,
            nlink,
            perm,
            rdev: 0,
            size: node.size,
            uid: self.options.uid,
        }
    }

    /// Visible children with their directory offsets. Offsets derive from inodes (children are
    /// listed by inode), so a listing resumed after concurrent changes neither repeats nor
    /// skips the entries that did not change.
    fn entries(&self, dir: INodeNo) -> Result<Vec<(u64, Node)>, Errno> {
        let node = self.node(dir)?;
        if node.kind != NodeKind::Directory {
            return Err(Errno::ENOTDIR);
        }
        let parent_ino = node.parent_inode.unwrap_or(ROOT_INODE);
        let parent = self
            .node(INodeNo(parent_ino))
            .unwrap_or_else(|_| node.clone());
        let children = self.store().children(dir.0).map_err(|e| internal(&e))?;
        let mut entries = vec![(1, node), (2, parent)];
        entries.extend(
            children
                .into_iter()
                .filter_map(|c| self.visible(c))
                .map(|c| (c.inode + 2, c)),
        );
        Ok(entries)
    }

    fn entry_name(node: &Node, offset: u64) -> &str {
        match offset {
            1 => ".",
            2 => "..",
            _ => node.local_name.as_deref().unwrap_or_default(),
        }
    }

    fn handles(&self) -> MutexGuard<'_, HashMap<u64, Arc<OpenFile>>> {
        self.handles.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Relative path from a shortcut to its target, if the target is in My Drive.
    fn link_target(&self, shortcut: &Node) -> Option<String> {
        let store = self.store();
        let target = store
            .get_by_file_id(shortcut.shortcut_target.as_deref()?)
            .ok()??;
        let to = store.path_of(target.inode).ok()??;
        let from = store.path_of(shortcut.parent_inode?).ok()??;
        Some(relative_path(&from, &to))
    }

    /// A visible node (shortcuts only when their target is in the visible tree).
    fn node(&self, ino: INodeNo) -> Result<Node, Errno> {
        let node = self.store().get(ino.0).map_err(|e| internal(&e))?;
        node.and_then(|n| self.visible(n)).ok_or(Errno::ENOENT)
    }

    fn open_content(&self, node: &Node) -> Result<(OpenFile, FopenFlags), Errno> {
        match node.kind {
            NodeKind::Directory => Err(Errno::EISDIR),
            NodeKind::File => {
                let key = node.content_key().unwrap_or_default();
                match self.shared.downloads.open(node) {
                    Ok(Content::Local(file)) => {
                        let unchanged =
                            self.shared.served().insert(node.inode, key.clone()) == Some(key);
                        // The kernel may keep its pages when the content is the same.
                        let mut flags = FopenFlags::empty();
                        if unchanged {
                            flags = FopenFlags::FOPEN_KEEP_CACHE;
                        }
                        Ok((OpenFile::Local(file), flags))
                    }
                    Ok(Content::Downloading { file, transfer }) => {
                        self.shared.served().remove(&node.inode);
                        Ok((
                            OpenFile::Downloading {
                                ahead: Mutex::default(),
                                file,
                                node: node.clone(),
                                size: node.size,
                                transfer,
                            },
                            FopenFlags::empty(),
                        ))
                    }
                    Err(e) => {
                        tracing::warn!(file = node.name, "cannot open: {e}");
                        Err(Errno::EIO)
                    }
                }
            }
            NodeKind::GoogleDoc => Ok((
                OpenFile::Memory(google_doc_content(&node.file_id)),
                FopenFlags::FOPEN_KEEP_CACHE,
            )),
            // The kernel resolves symlinks itself and never opens them.
            NodeKind::Shortcut => Err(Errno::ELOOP),
        }
    }

    fn store(&self) -> MutexGuard<'_, Store> {
        self.shared
            .store
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Modification and creation times; the root's are the mount time.
    fn times(&self, node: &Node) -> (SystemTime, SystemTime) {
        if node.inode == ROOT_INODE {
            return (self.mounted_at, self.mounted_at);
        }
        (node.modified, node.created)
    }

    /// Shortcuts follow their target around: keep them only briefly in the kernel cache.
    fn ttl(&self, node: &Node) -> Duration {
        if node.kind == NodeKind::Shortcut {
            return SHORTCUT_TTL.min(self.options.ttl);
        }
        self.options.ttl
    }

    /// Filters out shortcuts whose target is not reachable; a visible shortcut's size is the
    /// length of its link, as for any symlink.
    fn visible(&self, mut node: Node) -> Option<Node> {
        if node.kind == NodeKind::Shortcut {
            node.size = self.link_target(&node)?.len() as u64;
        }
        Some(node)
    }
}

impl<R: RemoteDrive> LokalFs<R> {
    /// The visible child `name` of `parent`.
    fn child(&self, name: &OsStr, parent: INodeNo) -> Result<Node, Errno> {
        let name = name.to_str().ok_or(Errno::ENOENT)?;
        let found = self
            .store()
            .lookup(name, parent.0)
            .map_err(|e| internal(&e))?;
        found.and_then(|n| self.visible(n)).ok_or(Errno::ENOENT)
    }

    fn do_remove(&self, directory: bool, name: &OsStr, parent: INodeNo) -> Result<(), Errno> {
        self.writable()?;
        let node = self.child(name, parent)?;
        match (directory, node.kind == NodeKind::Directory) {
            (false, true) => return Err(Errno::EISDIR),
            (true, false) => return Err(Errno::ENOTDIR),
            _ => {}
        }
        if directory
            && !self
                .store()
                .children(node.inode)
                .map_err(|e| internal(&e))?
                .is_empty()
        {
            return Err(Errno::ENOTEMPTY);
        }
        self.store()
            .delete_local(node.inode)
            .map_err(|e| store_errno(&e))?;
        // Open descriptors keep working: the unlink only removes the name.
        self.shared.downloads.drop_blobs(&[node.inode]);
        self.local_changed(node.inode);
        Ok(())
    }

    fn do_rename(
        &self,
        flags: RenameFlags,
        name: &OsStr,
        newname: &OsStr,
        newparent: INodeNo,
        parent: INodeNo,
    ) -> Result<(), Errno> {
        self.writable()?;
        if flags.contains(RenameFlags::RENAME_EXCHANGE)
            || flags.contains(RenameFlags::RENAME_WHITEOUT)
        {
            return Err(Errno::EINVAL);
        }
        let src = self.child(name, parent)?;
        let newname = newname.to_str().ok_or(Errno::EINVAL)?;
        if src.kind == NodeKind::Directory {
            // A folder cannot move inside itself.
            let store = self.store();
            let target_path = store.path_of(newparent.0).map_err(|e| internal(&e))?;
            let src_path = store.path_of(src.inode).map_err(|e| internal(&e))?;
            if let (Some(target), Some(src)) = (target_path, src_path)
                && target.starts_with(&src)
            {
                return Err(Errno::EINVAL);
            }
        }
        self.settle_before_trash(newparent, &src)?;
        let dst = self.child(OsStr::new(newname), newparent).ok();
        match dst {
            None => self
                .store()
                .rename_local(src.inode, newname, newparent.0)
                .map_err(|e| store_errno(&e))?,
            Some(dst) if dst.inode == src.inode => return Ok(()),
            Some(_) if flags.contains(RenameFlags::RENAME_NOREPLACE) => return Err(Errno::EEXIST),
            Some(dst) => match (src.kind, dst.kind) {
                (NodeKind::File, NodeKind::File) => {
                    // Atomic save: the new content becomes a new version of the target.
                    self.prepare_local(false, &src)?;
                    self.store()
                        .replace_content(src.inode, dst.inode)
                        .map_err(|e| store_errno(&e))?;
                    self.shared.downloads.drop_blobs(&[dst.inode]);
                }
                (NodeKind::Directory, NodeKind::Directory) => {
                    if !self
                        .store()
                        .children(dst.inode)
                        .map_err(|e| internal(&e))?
                        .is_empty()
                    {
                        return Err(Errno::ENOTEMPTY);
                    }
                    let mut store = self.store();
                    store.delete_local(dst.inode).map_err(|e| store_errno(&e))?;
                    store
                        .rename_local(src.inode, newname, newparent.0)
                        .map_err(|e| store_errno(&e))?;
                }
                (NodeKind::Directory, _) => return Err(Errno::ENOTDIR),
                (_, NodeKind::Directory) => return Err(Errno::EISDIR),
                _ => {
                    let mut store = self.store();
                    store.delete_local(dst.inode).map_err(|e| store_errno(&e))?;
                    store
                        .rename_local(src.inode, newname, newparent.0)
                        .map_err(|e| store_errno(&e))?;
                }
            },
        }
        self.local_changed(src.inode);
        Ok(())
    }

    fn do_truncate(&self, fh: Option<FileHandle>, node: &Node, size: u64) -> Result<(), Errno> {
        if node.kind != NodeKind::File {
            return Err(Errno::EISDIR);
        }
        self.set_length(fh, node, size)?;
        self.store()
            .local_write(node.inode, SystemTime::now(), size)
            .map_err(|e| store_errno(&e))?;
        self.local_changed(node.inode);
        Ok(())
    }

    fn local_changed(&self, inode: Inode) {
        self.shared.served().remove(&inode);
        self.hooks.local_change();
    }

    fn open_for_write(&self, node: &Node, truncate: bool) -> Result<OpenFile, Errno> {
        match node.kind {
            NodeKind::Directory => return Err(Errno::EISDIR),
            NodeKind::File => {}
            // Link files describe Google Docs: they are generated, not editable.
            NodeKind::GoogleDoc => return Err(Errno::EPERM),
            NodeKind::Shortcut => return Err(Errno::ELOOP),
        }
        // Before the download: its content must stay until the first write makes it local.
        let edit = self.shared.downloads.edit(node.inode);
        self.prepare_local(truncate, node)?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(self.shared.downloads.blob_path(node.inode))
            .map_err(|e| io_errno(&e))?;
        if truncate {
            file.set_len(0).map_err(|e| io_errno(&e))?;
            self.store()
                .local_write(node.inode, SystemTime::now(), 0)
                .map_err(|e| store_errno(&e))?;
        }
        self.shared.served().remove(&node.inode);
        Ok(OpenFile::Writable {
            _edit: edit,
            file,
            inode: node.inode,
        })
    }

    /// Makes the local copy of `node` the one to write: download it first, unless its content
    /// is about to be discarded (truncation to zero).
    fn prepare_local(&self, discard: bool, node: &Node) -> Result<(), Errno> {
        if node.has_local_content() {
            return Ok(());
        }
        if discard {
            // Local work first, so that no new download starts for it; then the empty
            // content, which a download still running never replaces.
            self.store()
                .local_write(node.inode, SystemTime::now(), 0)
                .map_err(|e| store_errno(&e))?;
            self.shared
                .downloads
                .discard(node.inode)
                .map_err(|e| io_errno(&e))?;
            return Ok(());
        }
        self.shared
            .downloads
            .ensure_cached_blocking(node)
            .map_err(|e| {
                tracing::warn!(file = node.name, "cannot fetch before writing: {e}");
                Errno::EIO
            })?;
        // Most recently used: the eviction will not pick it while it is being edited.
        self.store().touch(node.inode).map_err(|e| internal(&e))?;
        Ok(())
    }

    /// Serves a read from a block fetched directly from Drive, keeping the block for the
    /// following reads (the kernel reads a seek position in successive requests).
    fn read_ahead(
        &self,
        ahead: &Mutex<Option<(u64, Vec<u8>)>>,
        node: &Node,
        offset: u64,
        size: u32,
        total: u64,
    ) -> io::Result<Vec<u8>> {
        let mut block = ahead.lock().unwrap_or_else(PoisonError::into_inner);
        let covers = |(start, data): &(u64, Vec<u8>)| {
            let block_end = *start + data.len() as u64;
            offset >= *start && (offset + u64::from(size) <= block_end || block_end >= total)
        };
        let current = match block.take() {
            Some(kept) if covers(&kept) => kept,
            _ => {
                let len = AHEAD_BLOCK
                    .max(u64::from(size))
                    .min(total.saturating_sub(offset));
                let data = self
                    .shared
                    .downloads
                    .read_range_blocking(len, node, offset)?;
                (offset, data)
            }
        };
        let (start, data) = &*block.insert(current);
        let from = usize::try_from(offset - start)
            .unwrap_or(usize::MAX)
            .min(data.len());
        let to = from.saturating_add(size as usize).min(data.len());
        Ok(data[from..to].to_vec())
    }

    fn register(&self, file: OpenFile) -> u64 {
        let fh = self.next_fh.fetch_add(1, Ordering::Relaxed);
        self.handles().insert(fh, Arc::new(file));
        fh
    }

    /// Resizes the local copy: through the open handle when there is one.
    fn set_length(&self, fh: Option<FileHandle>, node: &Node, size: u64) -> Result<(), Errno> {
        let handle = fh.and_then(|fh| self.handles().get(&fh.0).cloned());
        if let Some(OpenFile::Writable { file, .. }) = handle.as_deref() {
            return file.set_len(size).map_err(|e| io_errno(&e));
        }
        self.prepare_local(size == 0, node)?;
        OpenOptions::new()
            .write(true)
            .open(self.shared.downloads.blob_path(node.inode))
            .and_then(|f| f.set_len(size))
            .map_err(|e| io_errno(&e))
    }

    /// A move to the desktop trash makes the contents local: downloads still running under
    /// `src` must land first, or the trash copies would have no content.
    fn settle_before_trash(&self, newparent: INodeNo, src: &Node) -> Result<(), Errno> {
        let inodes = {
            let store = self.store();
            let into_trash = store
                .get(newparent.0)
                .map_err(|e| internal(&e))?
                .is_some_and(|parent| parent.ignored);
            if src.ignored || !into_trash {
                return Ok(());
            }
            store.subtree(src.inode).map_err(|e| internal(&e))?
        };
        self.shared.downloads.settle_blocking(&inodes);
        Ok(())
    }

    fn writable(&self) -> Result<(), Errno> {
        if !self.options.writable {
            return Err(Errno::EROFS);
        }
        Ok(())
    }
}

impl<R: RemoteDrive> Filesystem for LokalFs<R> {
    fn create(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        _mode: u32,
        _umask: u32,
        _flags: i32,
        _kill_suid_gid: bool,
        _owner: fuser::Owner,
        reply: ReplyCreate,
    ) {
        let created = self.writable().and_then(|()| {
            let name = name.to_str().ok_or(Errno::EINVAL)?;
            let node = self
                .store()
                .create_local(NodeKind::File, name, parent.0)
                .map_err(|e| store_errno(&e))?;
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(true)
                .open(self.shared.downloads.blob_path(node.inode))
                .map_err(|e| io_errno(&e))?;
            Ok((node, file))
        });
        match created {
            Err(e) => reply.error(e),
            Ok((node, file)) => {
                let attr = self.attr(&node);
                let fh = self.register(OpenFile::Writable {
                    _edit: self.shared.downloads.edit(node.inode),
                    file,
                    inode: node.inode,
                });
                reply.created(
                    &self.ttl(&node),
                    &attr,
                    fuser::Generation(0),
                    FileHandle(fh),
                    FopenFlags::empty(),
                );
                self.hooks.local_change();
            }
        }
    }

    fn flush(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _fh: FileHandle,
        _lock_owner: LockOwner,
        reply: ReplyEmpty,
    ) {
        reply.ok();
    }

    fn fsync(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        _datasync: bool,
        reply: ReplyEmpty,
    ) {
        let handle = self.handles().get(&fh.0).cloned();
        let synced = match handle.as_deref() {
            Some(OpenFile::Writable { file, .. }) => file.sync_data().map_err(|e| io_errno(&e)),
            _ => Ok(()),
        };
        match synced {
            Err(e) => reply.error(e),
            Ok(()) => reply.ok(),
        }
    }

    fn getattr(&self, _req: &Request, ino: INodeNo, _fh: Option<FileHandle>, reply: ReplyAttr) {
        match self.node(ino) {
            Err(e) => reply.error(e),
            Ok(node) => reply.attr(&self.ttl(&node), &self.attr(&node)),
        }
    }

    fn getxattr(&self, _req: &Request, ino: INodeNo, name: &OsStr, size: u32, reply: ReplyXattr) {
        let node = match self.node(ino) {
            Err(e) => return reply.error(e),
            Ok(node) => node,
        };
        let value = match name.to_str() {
            Some(XATTR_PIN) => node.pin.as_str(),
            Some(XATTR_STATE) => content_state(&node),
            _ => return reply.error(Errno::NO_XATTR),
        };
        reply_xattr(reply, size, value.as_bytes());
    }

    fn init(&mut self, _req: &Request, config: &mut KernelConfig) -> io::Result<()> {
        // Each capability on its own: an unsupported one must not drop the others.
        for capability in [
            InitFlags::FUSE_DO_READDIRPLUS,
            InitFlags::FUSE_READDIRPLUS_AUTO,
            InitFlags::FUSE_PARALLEL_DIROPS,
            InitFlags::FUSE_MAX_PAGES,
            InitFlags::FUSE_AUTO_INVAL_DATA,
        ] {
            if let Err(refused) = config.add_capabilities(capability) {
                tracing::debug!(?refused, "kernel capability unavailable");
            }
        }
        if let Err(max) = config.set_max_readahead(MAX_IO_BYTES) {
            let _ = config.set_max_readahead(max);
        }
        if let Err(max) = config.set_max_write(MAX_IO_BYTES) {
            let _ = config.set_max_write(max);
        }
        Ok(())
    }

    fn link(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _newparent: INodeNo,
        _newname: &OsStr,
        reply: ReplyEntry,
    ) {
        reply.error(Errno::EPERM);
    }

    fn listxattr(&self, _req: &Request, ino: INodeNo, size: u32, reply: ReplyXattr) {
        if let Err(e) = self.node(ino) {
            return reply.error(e);
        }
        let names = format!("{XATTR_PIN}\0{XATTR_STATE}\0");
        reply_xattr(reply, size, names.as_bytes());
    }

    fn lookup(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        let name = match name.to_str() {
            None => return reply.error(Errno::ENOENT),
            Some(name) => name,
        };
        let found = self.store().lookup(name, parent.0);
        match found.map(|node| node.and_then(|n| self.visible(n))) {
            Ok(Some(node)) => {
                reply.entry(&self.ttl(&node), &self.attr(&node), fuser::Generation(0));
            }
            Ok(None) => reply.error(Errno::ENOENT),
            Err(e) => reply.error(internal(&e)),
        }
    }

    fn mkdir(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        _mode: u32,
        _umask: u32,
        _owner: fuser::Owner,
        reply: ReplyEntry,
    ) {
        let created = self.writable().and_then(|()| {
            let name = name.to_str().ok_or(Errno::EINVAL)?;
            self.store()
                .create_local(NodeKind::Directory, name, parent.0)
                .map_err(|e| store_errno(&e))
        });
        match created {
            Err(e) => reply.error(e),
            Ok(node) => {
                reply.entry(&self.ttl(&node), &self.attr(&node), fuser::Generation(0));
                self.hooks.local_change();
            }
        }
    }

    fn mknod(
        &self,
        _req: &Request,
        _parent: INodeNo,
        _name: &OsStr,
        _mode: u32,
        _umask: u32,
        _rdev: u32,
        _owner: fuser::Owner,
        reply: ReplyEntry,
    ) {
        reply.error(Errno::EPERM);
    }

    fn open(
        &self,
        req: &Request,
        ino: INodeNo,
        flags: OpenFlags,
        _kill_suid_gid: bool,
        reply: ReplyOpen,
    ) {
        if !matches!(flags.acc_mode(), OpenAccMode::O_RDONLY) {
            let opened = self
                .writable()
                .and_then(|()| self.node(ino))
                .and_then(|node| self.open_for_write(&node, flags.0 & O_TRUNC != 0));
            return match opened {
                Err(e) => reply.error(e),
                Ok(file) => reply.opened(FileHandle(self.register(file)), FopenFlags::empty()),
            };
        }
        let opened = self.node(ino).and_then(|node| {
            let remote_only =
                node.kind == NodeKind::File && !node.is_cached() && !node.has_local_content();
            if remote_only {
                let refused = match background_reader(req.pid()) {
                    Some(BackgroundReader::Indexer) => true,
                    Some(BackgroundReader::Thumbnailer) => {
                        node.size > self.options.thumbnail_max_bytes.load(Ordering::Relaxed)
                    }
                    None => false,
                };
                if refused {
                    tracing::debug!(file = node.name, "not downloaded for a background reader");
                    return Err(Errno::EACCES);
                }
            }
            self.open_content(&node)
        });
        match opened {
            Err(e) => reply.error(e),
            Ok((file, flags)) => {
                let fh = self.next_fh.fetch_add(1, Ordering::Relaxed);
                self.handles().insert(fh, Arc::new(file));
                reply.opened(FileHandle(fh), flags);
            }
        }
    }

    fn read(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        size: u32,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyData,
    ) {
        let handle = match self.handles().get(&fh.0).cloned() {
            None => return reply.error(Errno::EBADF),
            Some(handle) => handle,
        };
        let data = match &*handle {
            OpenFile::Downloading {
                ahead,
                file,
                node,
                size: total,
                transfer,
            } => {
                let end = offset.saturating_add(u64::from(size)).min(*total);
                let downloaded = Downloads::<R>::downloaded(transfer);
                match downloaded {
                    // Far ahead of the download (a seek): fetch that block directly, or wait
                    // for the download when that fails.
                    Some(done) if offset > done.saturating_add(AHEAD_THRESHOLD) => self
                        .read_ahead(ahead, node, offset, size, *total)
                        .or_else(|e| {
                            tracing::debug!("direct read failed, waiting for the download: {e}");
                            transfer
                                .wait_until(end)
                                .and_then(|()| read_at(file, offset, size))
                        }),
                    // Blocks this FUSE worker only, until the requested range has arrived.
                    _ => transfer
                        .wait_until(end)
                        .and_then(|()| read_at(file, offset, size)),
                }
            }
            OpenFile::Local(file) | OpenFile::Writable { file, .. } => read_at(file, offset, size),
            OpenFile::Memory(bytes) => {
                let start = usize::try_from(offset).map_or(bytes.len(), |o| o.min(bytes.len()));
                let end = start.saturating_add(size as usize).min(bytes.len());
                Ok(bytes[start..end].to_vec())
            }
        };
        match data {
            Err(e) => {
                tracing::warn!("read failed: {e}");
                reply.error(Errno::EIO);
            }
            Ok(bytes) => reply.data(&bytes),
        }
    }

    fn readdir(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        mut reply: ReplyDirectory,
    ) {
        let entries = match self.entries(ino) {
            Err(e) => return reply.error(e),
            Ok(entries) => entries,
        };
        for (off, node) in entries.iter().filter(|(off, _)| *off > offset) {
            let kind = self.attr(node).kind;
            if reply.add(
                INodeNo(node.inode),
                *off,
                kind,
                Self::entry_name(node, *off),
            ) {
                break;
            }
        }
        reply.ok();
    }

    fn readdirplus(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        mut reply: ReplyDirectoryPlus,
    ) {
        let entries = match self.entries(ino) {
            Err(e) => return reply.error(e),
            Ok(entries) => entries,
        };
        for (off, node) in entries.iter().filter(|(off, _)| *off > offset) {
            let attr = self.attr(node);
            let name = Self::entry_name(node, *off);
            if reply.add(
                INodeNo(node.inode),
                *off,
                name,
                &self.ttl(node),
                &attr,
                fuser::Generation(0),
            ) {
                break;
            }
        }
        reply.ok();
    }

    fn readlink(&self, _req: &Request, ino: INodeNo, reply: ReplyData) {
        let node = self.store().get(ino.0);
        match node {
            Ok(Some(node)) if node.kind == NodeKind::Shortcut => match self.link_target(&node) {
                None => reply.error(Errno::ENOENT),
                Some(target) => reply.data(target.as_bytes()),
            },
            Ok(Some(_)) => reply.error(Errno::EINVAL),
            Ok(None) => reply.error(Errno::ENOENT),
            Err(e) => reply.error(internal(&e)),
        }
    }

    fn release(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        _flush: bool,
        reply: ReplyEmpty,
    ) {
        let handle = self.handles().remove(&fh.0);
        if let Some(handle) = handle
            && let OpenFile::Writable { inode, .. } = *handle
        {
            self.local_changed(inode);
        }
        reply.ok();
    }

    fn removexattr(&self, _req: &Request, ino: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        if name.to_str() != Some(XATTR_PIN) {
            return reply.error(Errno::NO_XATTR);
        }
        match self
            .node(ino)
            .map(|node| self.hooks.set_pin(node.inode, Pin::Inherit))
        {
            Ok(Ok(())) => reply.ok(),
            Ok(Err(_)) => reply.error(Errno::EIO),
            Err(e) => reply.error(e),
        }
    }

    fn rename(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        newparent: INodeNo,
        newname: &OsStr,
        flags: RenameFlags,
        _owner: Option<fuser::Owner>,
        reply: ReplyEmpty,
    ) {
        match self.do_rename(flags, name, newname, newparent, parent) {
            Err(e) => reply.error(e),
            Ok(()) => reply.ok(),
        }
    }

    fn rmdir(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        match self.do_remove(true, name, parent) {
            Err(e) => reply.error(e),
            Ok(()) => reply.ok(),
        }
    }

    fn setattr(
        &self,
        _req: &Request,
        ino: INodeNo,
        _mode: Option<u32>,
        _uid: Option<u32>,
        _gid: Option<u32>,
        size: Option<u64>,
        _atime: Option<TimeOrNow>,
        mtime: Option<TimeOrNow>,
        _ctime: Option<SystemTime>,
        fh: Option<FileHandle>,
        _crtime: Option<SystemTime>,
        _chgtime: Option<SystemTime>,
        _bkuptime: Option<SystemTime>,
        _flags: Option<fuser::BsdFileFlags>,
        _kill_suid_gid: bool,
        reply: ReplyAttr,
    ) {
        // Ownership and permissions are not stored on Drive: accepted and ignored.
        let result = self.node(ino).and_then(|node| {
            if let Some(size) = size {
                self.writable()?;
                self.do_truncate(fh, &node, size)?;
            }
            if let Some(mtime) = mtime {
                self.writable()?;
                let time = match mtime {
                    TimeOrNow::Now => SystemTime::now(),
                    TimeOrNow::SpecificTime(t) => t,
                };
                self.store()
                    .set_modified(node.inode, time)
                    .map_err(|e| store_errno(&e))?;
            }
            self.node(ino)
        });
        match result {
            Err(e) => reply.error(e),
            Ok(node) => reply.attr(&self.ttl(&node), &self.attr(&node)),
        }
    }

    fn setxattr(
        &self,
        _req: &Request,
        ino: INodeNo,
        name: &OsStr,
        value: &[u8],
        _flags: i32,
        _position: u32,
        reply: ReplyEmpty,
    ) {
        if name.to_str() != Some(XATTR_PIN) {
            return reply.error(Errno::EOPNOTSUPP);
        }
        let pin = std::str::from_utf8(value)
            .ok()
            .and_then(|v| v.trim_end_matches('\0').parse::<Pin>().ok());
        let pin = match pin {
            None => return reply.error(Errno::EINVAL),
            Some(pin) => pin,
        };
        match self
            .node(ino)
            .map(|node| self.hooks.set_pin(node.inode, pin))
        {
            Ok(Ok(())) => reply.ok(),
            Ok(Err(e)) => {
                tracing::warn!("cannot change pin: {e}");
                reply.error(Errno::EIO);
            }
            Err(e) => reply.error(e),
        }
    }

    fn statfs(&self, _req: &Request, _ino: INodeNo, reply: ReplyStatfs) {
        let files = self.store().attached_count().unwrap_or(0);
        let quota = *self
            .shared
            .quota
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let (blocks, free) = match quota {
            None => (0, 0),
            Some(q) => {
                let limit = q.limit.unwrap_or(UNLIMITED_BYTES);
                (
                    limit / u64::from(BLOCK_SIZE),
                    limit.saturating_sub(q.used) / u64::from(BLOCK_SIZE),
                )
            }
        };
        reply.statfs(blocks, free, free, files, 0, BLOCK_SIZE, 255, BLOCK_SIZE);
    }

    fn symlink(
        &self,
        _req: &Request,
        _parent: INodeNo,
        _link_name: &OsStr,
        _target: &std::path::Path,
        _owner: fuser::Owner,
        reply: ReplyEntry,
    ) {
        // Drive shortcuts point to items, not paths.
        reply.error(Errno::EPERM);
    }

    fn unlink(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        match self.do_remove(false, name, parent) {
            Err(e) => reply.error(e),
            Ok(()) => reply.ok(),
        }
    }

    fn write(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        data: &[u8],
        _write_flags: WriteFlags,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyWrite,
    ) {
        let handle = match self.handles().get(&fh.0).cloned() {
            None => return reply.error(Errno::EBADF),
            Some(handle) => handle,
        };
        let (file, inode) = match &*handle {
            OpenFile::Writable { file, inode, .. } => (file, inode),
            _ => return reply.error(Errno::EBADF),
        };
        let result = file
            .write_all_at(data, offset)
            .and_then(|()| file.metadata())
            .map_err(|e| io_errno(&e))
            .and_then(|meta| {
                self.store()
                    .local_write(*inode, SystemTime::now(), meta.len())
                    .map_err(|e| store_errno(&e))
            });
        match (result, u32::try_from(data.len())) {
            (Ok(()), Ok(written)) => reply.written(written),
            (Ok(()), Err(_)) => reply.error(Errno::EOVERFLOW),
            (Err(e), _) => reply.error(e),
        }
    }
}

/// Hooks that do nothing (read-only mounts, tests).
pub struct NoHooks;

impl Hooks for NoHooks {
    fn local_change(&self) {}

    fn set_pin(&self, _inode: Inode, _pin: Pin) -> Result<(), String> {
        Err("pinning is not available".to_owned())
    }
}

/// Programs that read files on their own, without the user asking for a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BackgroundReader {
    /// Desktop search indexers: never trigger a download (they would fetch the whole Drive).
    Indexer,
    /// Thumbnail generators: allowed to download small files only.
    Thumbnailer,
}

#[allow(clippy::large_enum_variant)] // handles live behind an Arc, one per open file
enum OpenFile {
    Downloading {
        /// Last block fetched directly from Drive, for reads far ahead of the download.
        ahead: Mutex<Option<(u64, Vec<u8>)>>,
        file: File,
        node: Node,
        size: u64,
        transfer: Reader,
    },
    Local(File),
    Memory(Vec<u8>),
    /// Opened for writing: the local copy itself.
    Writable {
        /// Keeps the content from the eviction until the first write makes it local.
        _edit: Edit,
        file: File,
        inode: Inode,
    },
}

/// State shared between the filesystem and the change poller.
struct Shared<R> {
    downloads: Arc<Downloads<R>>,
    quota: Mutex<Option<Quota>>,
    /// Content key last served for each inode: reopening identical content keeps the kernel
    /// page cache.
    served: Mutex<HashMap<Inode, String>>,
    store: Arc<Mutex<Store>>,
}

impl<R> Shared<R> {
    fn served(&self) -> MutexGuard<'_, HashMap<Inode, String>> {
        self.served.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Classifies the process behind a request. Reads the program name from the command line:
/// `comm` is truncated to 15 bytes.
fn background_reader(pid: u32) -> Option<BackgroundReader> {
    let cmdline = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    let program = cmdline.split(|b| *b == 0).next().unwrap_or_default();
    let name = program.rsplit(|b| *b == b'/').next().unwrap_or_default();
    classify_program(&String::from_utf8_lossy(name))
}

fn classify_program(program: &str) -> Option<BackgroundReader> {
    if program.contains("thumbnail") || program == "tumblerd" {
        return Some(BackgroundReader::Thumbnailer);
    }
    let indexer = ["baloo", "localsearch", "tracker-extract", "tracker-miner"]
        .iter()
        .any(|prefix| program.starts_with(prefix));
    indexer.then_some(BackgroundReader::Indexer)
}

/// Availability of a node's content, as exposed in [`XATTR_STATE`].
fn content_state(node: &Node) -> &'static str {
    let local = match node.kind {
        NodeKind::File => node.is_cached(),
        // Link files are generated locally; folders and shortcuts have no content of their own.
        NodeKind::GoogleDoc | NodeKind::Directory | NodeKind::Shortcut => true,
    };
    match (node.pinned, local) {
        (true, true) => "pinned",
        (true, false) => "pinned-pending",
        (false, true) if node.kind == NodeKind::File => "cached",
        _ => "online",
    }
}

fn internal(error: &dyn std::fmt::Display) -> Errno {
    tracing::error!("store error: {error}");
    Errno::EIO
}

fn io_errno(error: &io::Error) -> Errno {
    tracing::warn!("local I/O error: {error}");
    error.raw_os_error().map_or(Errno::EIO, Errno::from_i32)
}

/// Reads up to `size` bytes at `offset`, looping over short reads.
fn read_at(file: &File, offset: u64, size: u32) -> io::Result<Vec<u8>> {
    let mut buf = vec![0; size as usize];
    let mut filled = 0;
    while filled < buf.len() {
        match file.read_at(&mut buf[filled..], offset + filled as u64) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    buf.truncate(filled);
    Ok(buf)
}

/// `to` relative to the directory `from` (both as components from the root).
fn relative_path(from: &[String], to: &[String]) -> String {
    let common = from.iter().zip(to).take_while(|(a, b)| a == b).count();
    let mut parts: Vec<&str> = vec![".."; from.len() - common];
    parts.extend(to[common..].iter().map(String::as_str));
    if parts.is_empty() {
        return ".".to_owned();
    }
    parts.join("/")
}

/// Answers an xattr request with `value`, following the size-probe protocol.
fn reply_xattr(reply: ReplyXattr, size: u32, value: &[u8]) {
    let len = match u32::try_from(value.len()) {
        Err(_) => return reply.error(Errno::ERANGE),
        Ok(len) => len,
    };
    if size == 0 {
        return reply.size(len);
    }
    if len > size {
        return reply.error(Errno::ERANGE);
    }
    reply.data(value);
}

fn store_errno(error: &StoreError) -> Errno {
    match error {
        // Like moving to another filesystem: `mv` and file managers copy instead.
        StoreError::InTrash => Errno::EXDEV,
        StoreError::NameTaken => Errno::EEXIST,
        StoreError::UnknownNode(_) => Errno::ENOENT,
        other => internal(other),
    }
}

#[cfg(test)]
mod tests {
    use super::relative_path;

    #[test]
    fn background_readers_are_recognised() {
        use super::{BackgroundReader, classify_program};
        for program in [
            "gdk-pixbuf-thumbnailer",
            "totem-video-thumbnailer",
            "ffmpegthumbnailer",
            "papers-thumbnailer",
            "tumblerd",
        ] {
            assert_eq!(
                classify_program(program),
                Some(BackgroundReader::Thumbnailer),
                "{program}"
            );
        }
        for program in [
            "localsearch-3",
            "localsearch-extractor-3",
            "tracker-extract-3",
            "tracker-miner-fs-3",
            "baloo_file_extractor",
        ] {
            assert_eq!(
                classify_program(program),
                Some(BackgroundReader::Indexer),
                "{program}"
            );
        }
        for program in ["nautilus", "nemo", "thunar", "eog", "vlc", "cp", "rsync"] {
            assert_eq!(classify_program(program), None, "{program}");
        }
    }

    #[test]
    fn relative_paths() {
        assert_eq!(relative_path(&v(&[]), &v(&["Projets"])), "Projets");
        assert_eq!(
            relative_path(&v(&["A", "B"]), &v(&["A", "C", "x"])),
            "../C/x"
        );
        assert_eq!(relative_path(&v(&["A"]), &v(&["A"])), ".");
        assert_eq!(relative_path(&v(&["A", "B"]), &v(&["A"])), "..");
        assert_eq!(relative_path(&v(&["A"]), &v(&[])), "..");
    }

    fn v(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|p| (*p).to_owned()).collect()
    }
}
