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
    ReplyDirectory, ReplyDirectoryPlus, ReplyEmpty, ReplyEntry, ReplyOpen, ReplyStatfs, ReplyXattr,
    Request,
};
use lokaldrive_core::cache::{Content, Downloads, Reader};
use lokaldrive_core::remote::google_doc_content;
use lokaldrive_core::store::{ApplyOutcome, Invalidation};
use lokaldrive_core::{Inode, Node, NodeKind, ROOT_INODE, RemoteDrive, Store};

/// Readahead and maximum request size: large requests mean fewer round trips.
const MAX_IO_BYTES: u32 = 1024 * 1024;
const BLOCK_SIZE: u32 = 4096;
const SHORTCUT_TTL: Duration = Duration::from_secs(1);

/// Explicit pin setting: `inherit`, `pinned` or `online-only`.
pub const XATTR_PIN: &str = "user.lokaldrive.pin";
/// Where the content is: `pinned`, `pinned-pending`, `cached` or `online`.
pub const XATTR_STATE: &str = "user.lokaldrive.state";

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
        transfer: Reader,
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
            SHORTCUT_TTL.min(self.options.ttl)
        } else {
            self.options.ttl
        }
    }

    fn attr(&self, node: &Node) -> FileAttr {
        let (kind, perm, nlink) = match node.kind {
            NodeKind::Directory => (FileType::Directory, 0o755, 2),
            NodeKind::GoogleDoc => (FileType::RegularFile, 0o444, 1),
            NodeKind::File => (FileType::RegularFile, 0o644, 1),
            NodeKind::Shortcut => (FileType::Symlink, 0o777, 1),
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

/// `to` relative to the directory `from` (both as components from the root).
fn relative_path(from: &[String], to: &[String]) -> String {
    let common = from.iter().zip(to).take_while(|(a, b)| a == b).count();
    let mut parts: Vec<&str> = vec![".."; from.len() - common];
    parts.extend(to[common..].iter().map(String::as_str));
    if parts.is_empty() {
        ".".to_owned()
    } else {
        parts.join("/")
    }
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
        reply.size(len);
    } else if len > size {
        reply.error(Errno::ERANGE);
    } else {
        reply.data(value);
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
        // Read-only in M1: report no free space. M3 will report the Drive quota.
        let files = self.store().attached_count().unwrap_or(0);
        reply.statfs(0, 0, 0, files, 0, BLOCK_SIZE, 255, BLOCK_SIZE);
    }
}

#[cfg(test)]
mod tests {
    use super::relative_path;

    fn v(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|p| (*p).to_owned()).collect()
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
