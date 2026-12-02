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
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime};

use fuser::{
    Errno, FileAttr, FileHandle, FileType, Filesystem, FopenFlags, INodeNo, InitFlags,
    KernelConfig, LockOwner, Notifier, OpenAccMode, OpenFlags, RenameFlags, ReplyAttr, ReplyCreate,
    ReplyData, ReplyDirectory, ReplyDirectoryPlus, ReplyEmpty, ReplyEntry, ReplyOpen, ReplyStatfs,
    ReplyWrite, ReplyXattr, Request, TimeOrNow, WriteFlags,
};
use lokaldrive_core::cache::{Content, Downloads, Reader};
use lokaldrive_core::remote::Quota;
use lokaldrive_core::remote::google_doc_content;
use lokaldrive_core::store::{ApplyOutcome, Invalidation};
use lokaldrive_core::{Inode, Node, NodeKind, Pin, ROOT_INODE, RemoteDrive, Store, StoreError};

/// Readahead and maximum request size: large requests mean fewer round trips.
const MAX_IO_BYTES: u32 = 1024 * 1024;
const BLOCK_SIZE: u32 = 4096;
const SHORTCUT_TTL: Duration = Duration::from_secs(1);
/// Reads further than this ahead of a running download are fetched directly from Drive.
const AHEAD_THRESHOLD: u64 = 8 << 20;
/// Size of the blocks fetched directly from Drive.
const AHEAD_BLOCK: u64 = 4 << 20;
const O_TRUNC: i32 = 0o1000;
/// Reported capacity when the account has no quota.
const UNLIMITED_BYTES: u64 = 1 << 50;

/// What the filesystem asks of the daemon.
pub trait Hooks: Send + Sync + 'static {
    /// Something changed locally: the uploader should run soon.
    fn local_change(&self);
    /// `setfattr -n user.lokaldrive.pin`: same as `lokaldrive pin|unpin|free`.
    fn set_pin(&self, inode: Inode, pin: Pin) -> Result<(), String>;
}

/// Hooks that do nothing (read-only mounts, tests).
pub struct NoHooks;

impl Hooks for NoHooks {
    fn local_change(&self) {}

    fn set_pin(&self, _inode: Inode, _pin: Pin) -> Result<(), String> {
        Err("pinning is not available".to_owned())
    }
}

/// Explicit pin setting: `inherit`, `pinned` or `online-only`.
pub const XATTR_PIN: &str = "user.lokaldrive.pin";
/// Where the content is: `pinned`, `pinned-pending`, `cached` or `online`.
pub const XATTR_STATE: &str = "user.lokaldrive.state";

#[derive(Debug, Clone)]
pub struct FsOptions {
    /// How long the kernel may cache entries and attributes. Safe to keep long: every remote
    /// change is invalidated explicitly.
    pub ttl: Duration,
    /// Owner reported for every file (the mounting user).
    pub uid: u32,
    pub gid: u32,
    /// Local changes allowed (and sent to Drive); otherwise every write fails with `EROFS`.
    pub writable: bool,
    /// Thumbnailers may download online-only files up to this size; larger ones are refused,
    /// so browsing a folder of videos does not fetch them all.
    pub thumbnail_max_bytes: Arc<AtomicU64>,
}

pub struct LokalFs<R> {
    shared: Arc<Shared<R>>,
    options: FsOptions,
    hooks: Arc<dyn Hooks>,
    /// Times shown for the root, which has none on Drive.
    mounted_at: SystemTime,
    handles: Mutex<HashMap<u64, Arc<OpenFile>>>,
    next_fh: AtomicU64,
}

impl<R: RemoteDrive> LokalFs<R> {
    pub fn new(
        store: Arc<Mutex<Store>>,
        downloads: Arc<Downloads<R>>,
        options: FsOptions,
        hooks: Arc<dyn Hooks>,
    ) -> Self {
        Self {
            shared: Arc::new(Shared {
                store,
                downloads,
                served: Mutex::default(),
                quota: Mutex::default(),
            }),
            options,
            hooks,
            mounted_at: SystemTime::now(),
            handles: Mutex::default(),
            next_fh: AtomicU64::new(1),
        }
    }

    #[must_use]
    pub fn invalidator(&self) -> Invalidator<R> {
        Invalidator {
            shared: Arc::clone(&self.shared),
        }
    }

    fn store(&self) -> MutexGuard<'_, Store> {
        self.shared.store.lock().expect("store mutex poisoned")
    }

    fn handles(&self) -> MutexGuard<'_, HashMap<u64, Arc<OpenFile>>> {
        self.handles.lock().expect("handles mutex poisoned")
    }

    /// A visible node (shortcuts only when their target is in the visible tree).
    fn node(&self, ino: INodeNo) -> Result<Node, Errno> {
        let node = self.store().get(ino.0).map_err(|e| internal(&e))?;
        node.and_then(|n| self.visible(n)).ok_or(Errno::ENOENT)
    }

    /// Filters out shortcuts whose target is not reachable; a visible shortcut's size is the
    /// length of its link, as for any symlink.
    fn visible(&self, mut node: Node) -> Option<Node> {
        if node.kind == NodeKind::Shortcut {
            node.size = self.link_target(&node)?.len() as u64;
        }
        Some(node)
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

    /// Shortcuts follow their target around: keep them only briefly in the kernel cache.
    fn ttl(&self, node: &Node) -> Duration {
        if node.kind == NodeKind::Shortcut {
            return SHORTCUT_TTL.min(self.options.ttl);
        }
        self.options.ttl
    }

    /// Modification and creation times; the root's are the mount time.
    fn times(&self, node: &Node) -> (SystemTime, SystemTime) {
        if node.inode == ROOT_INODE {
            return (self.mounted_at, self.mounted_at);
        }
        (node.modified, node.created)
    }

    fn attr(&self, node: &Node) -> FileAttr {
        let (kind, perm, nlink) = match node.kind {
            NodeKind::Directory => (FileType::Directory, 0o755, 2),
            NodeKind::GoogleDoc => (FileType::RegularFile, 0o444, 1),
            NodeKind::File => (FileType::RegularFile, 0o644, 1),
            NodeKind::Shortcut => (FileType::Symlink, 0o777, 1),
        };
        let (modified, created) = self.times(node);
        FileAttr {
            ino: INodeNo(node.inode),
            size: node.size,
            blocks: node.size.div_ceil(512),
            atime: modified,
            mtime: modified,
            ctime: modified,
            crtime: created,
            kind,
            perm,
            nlink,
            uid: self.options.uid,
            gid: self.options.gid,
            rdev: 0,
            flags: 0,
            blksize: BLOCK_SIZE,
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

    fn entry_name(offset: u64, node: &Node) -> &str {
        match offset {
            1 => ".",
            2 => "..",
            _ => node.local_name.as_deref().unwrap_or_default(),
        }
    }

    fn open_content(&self, node: &Node) -> Result<(OpenFile, FopenFlags), Errno> {
        match node.kind {
            NodeKind::Directory => Err(Errno::EISDIR),
            // The kernel resolves symlinks itself and never opens them.
            NodeKind::Shortcut => Err(Errno::ELOOP),
            NodeKind::GoogleDoc => Ok((
                OpenFile::Memory(google_doc_content(&node.file_id)),
                FopenFlags::FOPEN_KEEP_CACHE,
            )),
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
                                file,
                                transfer,
                                size: node.size,
                                node: node.clone(),
                                ahead: Mutex::default(),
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
        }
    }
}

impl<R: RemoteDrive> LokalFs<R> {
    fn writable(&self) -> Result<(), Errno> {
        if !self.options.writable {
            return Err(Errno::EROFS);
        }
        Ok(())
    }

    /// The visible child `name` of `parent`.
    fn child(&self, parent: INodeNo, name: &OsStr) -> Result<Node, Errno> {
        let name = name.to_str().ok_or(Errno::ENOENT)?;
        let found = self
            .store()
            .lookup(parent.0, name)
            .map_err(|e| internal(&e))?;
        found.and_then(|n| self.visible(n)).ok_or(Errno::ENOENT)
    }

    /// Makes the local copy of `node` the one to write: download it first, unless its content
    /// is about to be discarded (truncation to zero).
    fn prepare_local(&self, node: &Node, discard: bool) -> Result<(), Errno> {
        if node.has_local_content() {
            return Ok(());
        }
        if discard {
            let blob = self.shared.downloads.blob_path(node.inode);
            File::create(&blob).map_err(|e| io_errno(&e))?;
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

    fn open_for_write(&self, node: &Node, truncate: bool) -> Result<OpenFile, Errno> {
        match node.kind {
            NodeKind::Directory => return Err(Errno::EISDIR),
            // Link files describe Google Docs: they are generated, not editable.
            NodeKind::GoogleDoc => return Err(Errno::EPERM),
            NodeKind::Shortcut => return Err(Errno::ELOOP),
            NodeKind::File => {}
        }
        self.prepare_local(node, truncate)?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(self.shared.downloads.blob_path(node.inode))
            .map_err(|e| io_errno(&e))?;
        if truncate {
            file.set_len(0).map_err(|e| io_errno(&e))?;
            self.store()
                .local_write(node.inode, 0, SystemTime::now())
                .map_err(|e| store_errno(&e))?;
        }
        self.shared.served().remove(&node.inode);
        Ok(OpenFile::Writable {
            file,
            inode: node.inode,
        })
    }

    fn register(&self, file: OpenFile) -> u64 {
        let fh = self.next_fh.fetch_add(1, Ordering::Relaxed);
        self.handles().insert(fh, Arc::new(file));
        fh
    }

    fn local_changed(&self, inode: Inode) {
        self.shared.served().remove(&inode);
        self.hooks.local_change();
    }

    fn do_rename(
        &self,
        parent: INodeNo,
        name: &OsStr,
        newparent: INodeNo,
        newname: &OsStr,
        flags: RenameFlags,
    ) -> Result<(), Errno> {
        self.writable()?;
        if flags.contains(RenameFlags::RENAME_EXCHANGE)
            || flags.contains(RenameFlags::RENAME_WHITEOUT)
        {
            return Err(Errno::EINVAL);
        }
        let src = self.child(parent, name)?;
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
        self.settle_before_trash(&src, newparent)?;
        let dst = self.child(newparent, OsStr::new(newname)).ok();
        match dst {
            None => self
                .store()
                .rename_local(src.inode, newparent.0, newname)
                .map_err(|e| store_errno(&e))?,
            Some(dst) if dst.inode == src.inode => return Ok(()),
            Some(_) if flags.contains(RenameFlags::RENAME_NOREPLACE) => return Err(Errno::EEXIST),
            Some(dst) => match (src.kind, dst.kind) {
                (NodeKind::File, NodeKind::File) => {
                    // Atomic save: the new content becomes a new version of the target.
                    self.prepare_local(&src, false)?;
                    self.store()
                        .replace_content(dst.inode, src.inode)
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
                        .rename_local(src.inode, newparent.0, newname)
                        .map_err(|e| store_errno(&e))?;
                }
                (NodeKind::Directory, _) => return Err(Errno::ENOTDIR),
                (_, NodeKind::Directory) => return Err(Errno::EISDIR),
                _ => {
                    let mut store = self.store();
                    store.delete_local(dst.inode).map_err(|e| store_errno(&e))?;
                    store
                        .rename_local(src.inode, newparent.0, newname)
                        .map_err(|e| store_errno(&e))?;
                }
            },
        }
        self.local_changed(src.inode);
        Ok(())
    }

    /// A move to the desktop trash makes the contents local: downloads still running under
    /// `src` must land first, or the trash copies would have no content.
    fn settle_before_trash(&self, src: &Node, newparent: INodeNo) -> Result<(), Errno> {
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

    fn do_remove(&self, parent: INodeNo, name: &OsStr, directory: bool) -> Result<(), Errno> {
        self.writable()?;
        let node = self.child(parent, name)?;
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

    /// Serves a read from a block fetched directly from Drive, keeping the block for the
    /// following reads (the kernel reads a seek position in successive requests).
    fn read_ahead(
        &self,
        node: &Node,
        ahead: &Mutex<Option<(u64, Vec<u8>)>>,
        offset: u64,
        size: u32,
        total: u64,
    ) -> io::Result<Vec<u8>> {
        let mut block = ahead.lock().expect("ahead mutex poisoned");
        let covers = |(start, data): &(u64, Vec<u8>)| {
            let block_end = *start + data.len() as u64;
            offset >= *start && (offset + u64::from(size) <= block_end || block_end >= total)
        };
        if !block.as_ref().is_some_and(covers) {
            let len = AHEAD_BLOCK
                .max(u64::from(size))
                .min(total.saturating_sub(offset));
            let data = self
                .shared
                .downloads
                .read_range_blocking(node, offset, len)?;
            *block = Some((offset, data));
        }
        let (start, data) = block.as_ref().expect("filled above");
        let from = usize::try_from(offset - start)
            .unwrap_or(usize::MAX)
            .min(data.len());
        let to = from.saturating_add(size as usize).min(data.len());
        Ok(data[from..to].to_vec())
    }

    /// Resizes the local copy: through the open handle when there is one.
    fn set_length(&self, node: &Node, size: u64, fh: Option<FileHandle>) -> Result<(), Errno> {
        let handle = fh.and_then(|fh| self.handles().get(&fh.0).cloned());
        if let Some(OpenFile::Writable { file, .. }) = handle.as_deref() {
            return file.set_len(size).map_err(|e| io_errno(&e));
        }
        self.prepare_local(node, size == 0)?;
        OpenOptions::new()
            .write(true)
            .open(self.shared.downloads.blob_path(node.inode))
            .and_then(|f| f.set_len(size))
            .map_err(|e| io_errno(&e))
    }

    fn do_truncate(&self, node: &Node, size: u64, fh: Option<FileHandle>) -> Result<(), Errno> {
        if node.kind != NodeKind::File {
            return Err(Errno::EISDIR);
        }
        self.set_length(node, size, fh)?;
        self.store()
            .local_write(node.inode, size, SystemTime::now())
            .map_err(|e| store_errno(&e))?;
        self.local_changed(node.inode);
        Ok(())
    }
}

impl<R: RemoteDrive> Filesystem for LokalFs<R> {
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

    fn lookup(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        let Some(name) = name.to_str() else {
            return reply.error(Errno::ENOENT);
        };
        let found = self.store().lookup(parent.0, name);
        match found.map(|node| node.and_then(|n| self.visible(n))) {
            Ok(Some(node)) => {
                reply.entry(&self.ttl(&node), &self.attr(&node), fuser::Generation(0));
            }
            Ok(None) => reply.error(Errno::ENOENT),
            Err(e) => reply.error(internal(&e)),
        }
    }

    fn getattr(&self, _req: &Request, ino: INodeNo, _fh: Option<FileHandle>, reply: ReplyAttr) {
        match self.node(ino) {
            Ok(node) => reply.attr(&self.ttl(&node), &self.attr(&node)),
            Err(e) => reply.error(e),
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
            Ok(entries) => entries,
            Err(e) => return reply.error(e),
        };
        for (off, node) in entries.iter().filter(|(off, _)| *off > offset) {
            let kind = self.attr(node).kind;
            if reply.add(
                INodeNo(node.inode),
                *off,
                kind,
                Self::entry_name(*off, node),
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
            Ok(entries) => entries,
            Err(e) => return reply.error(e),
        };
        for (off, node) in entries.iter().filter(|(off, _)| *off > offset) {
            let attr = self.attr(node);
            let name = Self::entry_name(*off, node);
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
                Some(target) => reply.data(target.as_bytes()),
                None => reply.error(Errno::ENOENT),
            },
            Ok(Some(_)) => reply.error(Errno::EINVAL),
            Ok(None) => reply.error(Errno::ENOENT),
            Err(e) => reply.error(internal(&e)),
        }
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
                Ok(file) => reply.opened(FileHandle(self.register(file)), FopenFlags::empty()),
                Err(e) => reply.error(e),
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
            Ok((file, flags)) => {
                let fh = self.next_fh.fetch_add(1, Ordering::Relaxed);
                self.handles().insert(fh, Arc::new(file));
                reply.opened(FileHandle(fh), flags);
            }
            Err(e) => reply.error(e),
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
        let Some(handle) = self.handles().get(&fh.0).cloned() else {
            return reply.error(Errno::EBADF);
        };
        let data = match &*handle {
            OpenFile::Memory(bytes) => {
                let start = usize::try_from(offset).map_or(bytes.len(), |o| o.min(bytes.len()));
                let end = start.saturating_add(size as usize).min(bytes.len());
                Ok(bytes[start..end].to_vec())
            }
            OpenFile::Local(file) | OpenFile::Writable { file, .. } => read_at(file, offset, size),
            OpenFile::Downloading {
                file,
                transfer,
                size: total,
                node,
                ahead,
            } => {
                let end = offset.saturating_add(u64::from(size)).min(*total);
                let downloaded = Downloads::<R>::downloaded(transfer);
                match downloaded {
                    // Far ahead of the download (a seek): fetch that block directly.
                    Some(done) if offset > done.saturating_add(AHEAD_THRESHOLD) => {
                        self.read_ahead(node, ahead, offset, size, *total)
                    }
                    // Blocks this FUSE worker only, until the requested range has arrived.
                    _ => transfer
                        .wait_until(end)
                        .and_then(|()| read_at(file, offset, size)),
                }
            }
        };
        match data {
            Ok(bytes) => reply.data(&bytes),
            Err(e) => {
                tracing::warn!("read failed: {e}");
                reply.error(Errno::EIO);
            }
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
        let Some(handle) = self.handles().get(&fh.0).cloned() else {
            return reply.error(Errno::EBADF);
        };
        let OpenFile::Writable { file, inode } = &*handle else {
            return reply.error(Errno::EBADF);
        };
        let result = file
            .write_all_at(data, offset)
            .and_then(|()| file.metadata())
            .map_err(|e| io_errno(&e))
            .and_then(|meta| {
                self.store()
                    .local_write(*inode, meta.len(), SystemTime::now())
                    .map_err(|e| store_errno(&e))
            });
        match (result, u32::try_from(data.len())) {
            (Ok(()), Ok(written)) => reply.written(written),
            (Ok(()), Err(_)) => reply.error(Errno::EOVERFLOW),
            (Err(e), _) => reply.error(e),
        }
    }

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
                .create_local(parent.0, name, NodeKind::File)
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
            Ok((node, file)) => {
                let attr = self.attr(&node);
                let fh = self.register(OpenFile::Writable {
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
            Err(e) => reply.error(e),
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
                .create_local(parent.0, name, NodeKind::Directory)
                .map_err(|e| store_errno(&e))
        });
        match created {
            Ok(node) => {
                reply.entry(&self.ttl(&node), &self.attr(&node), fuser::Generation(0));
                self.hooks.local_change();
            }
            Err(e) => reply.error(e),
        }
    }

    fn unlink(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        match self.do_remove(parent, name, false) {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(e),
        }
    }

    fn rmdir(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        match self.do_remove(parent, name, true) {
            Ok(()) => reply.ok(),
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
        match self.do_rename(parent, name, newparent, newname, flags) {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(e),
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
                self.do_truncate(&node, size, fh)?;
            }
            if let Some(mtime) = mtime {
                self.writable()?;
                let time = match mtime {
                    TimeOrNow::SpecificTime(t) => t,
                    TimeOrNow::Now => SystemTime::now(),
                };
                self.store()
                    .set_modified(node.inode, time)
                    .map_err(|e| store_errno(&e))?;
            }
            self.node(ino)
        });
        match result {
            Ok(node) => reply.attr(&self.ttl(&node), &self.attr(&node)),
            Err(e) => reply.error(e),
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
        let Some(pin) = pin else {
            return reply.error(Errno::EINVAL);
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
            Ok(()) => reply.ok(),
            Err(e) => reply.error(e),
        }
    }

    fn getxattr(&self, _req: &Request, ino: INodeNo, name: &OsStr, size: u32, reply: ReplyXattr) {
        let node = match self.node(ino) {
            Ok(node) => node,
            Err(e) => return reply.error(e),
        };
        let value = match name.to_str() {
            Some(XATTR_PIN) => node.pin.as_str(),
            Some(XATTR_STATE) => content_state(&node),
            _ => return reply.error(Errno::NO_XATTR),
        };
        reply_xattr(reply, size, value.as_bytes());
    }

    fn listxattr(&self, _req: &Request, ino: INodeNo, size: u32, reply: ReplyXattr) {
        if let Err(e) = self.node(ino) {
            return reply.error(e);
        }
        let names = format!("{XATTR_PIN}\0{XATTR_STATE}\0");
        reply_xattr(reply, size, names.as_bytes());
    }

    fn statfs(&self, _req: &Request, _ino: INodeNo, reply: ReplyStatfs) {
        let files = self.store().attached_count().unwrap_or(0);
        let quota = *self.shared.quota.lock().expect("quota mutex poisoned");
        let (blocks, free) = match quota {
            Some(q) => {
                let limit = q.limit.unwrap_or(UNLIMITED_BYTES);
                (
                    limit / u64::from(BLOCK_SIZE),
                    limit.saturating_sub(q.used) / u64::from(BLOCK_SIZE),
                )
            }
            None => (0, 0),
        };
        reply.statfs(blocks, free, free, files, 0, BLOCK_SIZE, 255, BLOCK_SIZE);
    }
}

/// Lets the change poller invalidate kernel caches after the filesystem is mounted.
pub struct Invalidator<R> {
    shared: Arc<Shared<R>>,
}

impl<R> Clone for Invalidator<R> {
    fn clone(&self) -> Self {
        Self {
            shared: Arc::clone(&self.shared),
        }
    }
}

impl<R: RemoteDrive> Invalidator<R> {
    /// Applies the effects of remote changes: kernel invalidations and cache cleanup.
    ///
    /// Must not be called from a FUSE request handler (the kernel may wait on this daemon).
    pub fn apply(&self, notifier: &Notifier, outcome: &ApplyOutcome) {
        for invalidation in &outcome.invalidations {
            let result = match invalidation {
                Invalidation::Entry { parent, name } => {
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
        *self.shared.quota.lock().expect("quota mutex poisoned") = Some(quota);
    }
}

/// State shared between the filesystem and the change poller.
struct Shared<R> {
    store: Arc<Mutex<Store>>,
    downloads: Arc<Downloads<R>>,
    /// Content key last served for each inode: reopening identical content keeps the kernel
    /// page cache.
    served: Mutex<HashMap<Inode, String>>,
    quota: Mutex<Option<Quota>>,
}

impl<R> Shared<R> {
    fn served(&self) -> MutexGuard<'_, HashMap<Inode, String>> {
        self.served.lock().expect("served mutex poisoned")
    }
}

#[allow(clippy::large_enum_variant)] // handles live behind an Arc, one per open file
enum OpenFile {
    Local(File),
    Downloading {
        file: File,
        transfer: Reader,
        size: u64,
        node: Node,
        /// Last block fetched directly from Drive, for reads far ahead of the download.
        ahead: Mutex<Option<(u64, Vec<u8>)>>,
    },
    Memory(Vec<u8>),
    /// Opened for writing: the local copy itself.
    Writable {
        file: File,
        inode: Inode,
    },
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

/// Programs that read files on their own, without the user asking for a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BackgroundReader {
    /// Thumbnail generators: allowed to download small files only.
    Thumbnailer,
    /// Desktop search indexers: never trigger a download (they would fetch the whole Drive).
    Indexer,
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

/// Answers an xattr request with `value`, following the size-probe protocol.
fn reply_xattr(reply: ReplyXattr, size: u32, value: &[u8]) {
    let Ok(len) = u32::try_from(value.len()) else {
        return reply.error(Errno::ERANGE);
    };
    if size == 0 {
        return reply.size(len);
    }
    if len > size {
        return reply.error(Errno::ERANGE);
    }
    reply.data(value);
}

fn io_errno(error: &io::Error) -> Errno {
    tracing::warn!("local I/O error: {error}");
    error.raw_os_error().map_or(Errno::EIO, Errno::from_i32)
}

fn store_errno(error: &StoreError) -> Errno {
    match error {
        StoreError::NameTaken => Errno::EEXIST,
        StoreError::UnknownNode(_) => Errno::ENOENT,
        // Like moving to another filesystem: `mv` and file managers copy instead.
        StoreError::InTrash => Errno::EXDEV,
        other => internal(other),
    }
}

fn internal(error: &dyn std::fmt::Display) -> Errno {
    tracing::error!("store error: {error}");
    Errno::EIO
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

#[cfg(test)]
mod tests {
    use super::relative_path;

    fn v(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|p| (*p).to_owned()).collect()
    }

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
}
