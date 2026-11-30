//! The Lokal Drive filesystem (read-only in M1).
//!
//! Metadata comes from the local store, so browsing never touches the network. File contents
//! are downloaded on first open; reads only wait for the bytes they need. Performance relies on
//! the kernel caches (`PLAN.md` §5.9): long attribute/entry TTLs with explicit invalidation,
//! `READDIRPLUS`, and `FOPEN_KEEP_CACHE` when a file is reopened with unchanged content.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs::File;
use std::io;
use std::os::unix::fs::FileExt as _;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use fuser::{
    Errno, FileAttr, FileHandle, FileType, Filesystem, FopenFlags, INodeNo, InitFlags,
    KernelConfig, LockOwner, Notifier, OpenAccMode, OpenFlags, ReplyAttr, ReplyData,
    ReplyDirectory, ReplyDirectoryPlus, ReplyEmpty, ReplyEntry, ReplyOpen, ReplyStatfs, Request,
};
use lokaldrive_core::cache::{Content, Downloads, Transfer};
use lokaldrive_core::remote::google_doc_content;
use lokaldrive_core::store::{ApplyOutcome, Invalidation};
use lokaldrive_core::{Inode, Node, NodeKind, ROOT_INODE, RemoteDrive, Store};

/// Readahead and maximum request size: large requests mean fewer round trips.
const MAX_IO_BYTES: u32 = 1024 * 1024;
const BLOCK_SIZE: u32 = 4096;

#[derive(Debug, Clone, Copy)]
pub struct FsOptions {
    /// How long the kernel may cache entries and attributes. Safe to keep long: every remote
    /// change is invalidated explicitly.
    pub ttl: Duration,
    /// Owner reported for every file (the mounting user).
    pub uid: u32,
    pub gid: u32,
}

/// State shared between the filesystem and the change poller.
struct Shared<R> {
    store: Arc<Mutex<Store>>,
    downloads: Arc<Downloads<R>>,
    /// Content key last served for each inode: reopening identical content keeps the kernel
    /// page cache.
    served: Mutex<HashMap<Inode, String>>,
}

impl<R> Shared<R> {
    fn served(&self) -> MutexGuard<'_, HashMap<Inode, String>> {
        self.served.lock().expect("served mutex poisoned")
    }
}

enum OpenFile {
    Local(File),
    Downloading {
        file: File,
        transfer: Arc<Transfer>,
        size: u64,
    },
    Memory(Vec<u8>),
}

pub struct LokalFs<R> {
    shared: Arc<Shared<R>>,
    options: FsOptions,
    handles: Mutex<HashMap<u64, Arc<OpenFile>>>,
    next_fh: AtomicU64,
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
}

impl<R: RemoteDrive> LokalFs<R> {
    pub fn new(store: Arc<Mutex<Store>>, downloads: Arc<Downloads<R>>, options: FsOptions) -> Self {
        Self {
            shared: Arc::new(Shared {
                store,
                downloads,
                served: Mutex::default(),
            }),
            options,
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

    /// A visible node: attached to the tree and of a kind exposed in M1.
    fn node(&self, ino: INodeNo) -> Result<Node, Errno> {
        let node = self
            .store()
            .get(ino.0)
            .map_err(|e| internal(&e))?
            .ok_or(Errno::ENOENT)?;
        if node.kind == NodeKind::Shortcut {
            return Err(Errno::ENOENT);
        }
        Ok(node)
    }

    fn attr(&self, node: &Node) -> FileAttr {
        let (kind, perm, nlink) = match node.kind {
            NodeKind::Directory => (FileType::Directory, 0o755, 2),
            NodeKind::GoogleDoc => (FileType::RegularFile, 0o444, 1),
            NodeKind::File | NodeKind::Shortcut => (FileType::RegularFile, 0o644, 1),
        };
        FileAttr {
            ino: INodeNo(node.inode),
            size: node.size,
            blocks: node.size.div_ceil(512),
            atime: node.modified,
            mtime: node.modified,
            ctime: node.modified,
            crtime: node.created,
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
                .filter(|c| c.kind != NodeKind::Shortcut)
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
            NodeKind::Shortcut => Err(Errno::ENOENT),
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
                        let flags = if unchanged {
                            FopenFlags::FOPEN_KEEP_CACHE
                        } else {
                            FopenFlags::empty()
                        };
                        Ok((OpenFile::Local(file), flags))
                    }
                    Ok(Content::Downloading { file, transfer }) => {
                        self.shared.served().remove(&node.inode);
                        Ok((
                            OpenFile::Downloading {
                                file,
                                transfer,
                                size: node.size,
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
        Ok(())
    }

    fn lookup(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        let Some(name) = name.to_str() else {
            return reply.error(Errno::ENOENT);
        };
        match self.store().lookup(parent.0, name) {
            Ok(Some(node)) if node.kind != NodeKind::Shortcut => {
                reply.entry(&self.options.ttl, &self.attr(&node), fuser::Generation(0));
            }
            Ok(_) => reply.error(Errno::ENOENT),
            Err(e) => reply.error(internal(&e)),
        }
    }

    fn getattr(&self, _req: &Request, ino: INodeNo, _fh: Option<FileHandle>, reply: ReplyAttr) {
        match self.node(ino) {
            Ok(node) => reply.attr(&self.options.ttl, &self.attr(&node)),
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
                &self.options.ttl,
                &attr,
                fuser::Generation(0),
            ) {
                break;
            }
        }
        reply.ok();
    }

    fn open(
        &self,
        _req: &Request,
        ino: INodeNo,
        flags: OpenFlags,
        _kill_suid_gid: bool,
        reply: ReplyOpen,
    ) {
        if !matches!(flags.acc_mode(), OpenAccMode::O_RDONLY) {
            return reply.error(Errno::EROFS);
        }
        let opened = self.node(ino).and_then(|node| self.open_content(&node));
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
            OpenFile::Local(file) => read_at(file, offset, size),
            OpenFile::Downloading {
                file,
                transfer,
                size: total,
            } => {
                // Blocks this FUSE worker only, until the requested range has arrived.
                let end = offset.saturating_add(u64::from(size)).min(*total);
                transfer
                    .wait_until(end)
                    .and_then(|()| read_at(file, offset, size))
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
        self.handles().remove(&fh.0);
        reply.ok();
    }

    fn statfs(&self, _req: &Request, _ino: INodeNo, reply: ReplyStatfs) {
        // Read-only in M1: report no free space. M3 will report the Drive quota.
        let files = self.store().attached_count().unwrap_or(0);
        reply.statfs(0, 0, 0, files, 0, BLOCK_SIZE, 255, BLOCK_SIZE);
    }
}
