//! The Lokal Drive filesystem. Metadata comes from the store, so browsing never uses the network.
//! Speed comes from the kernel caches: long TTLs, `READDIRPLUS` and `FOPEN_KEEP_CACHE`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::OsStr;
use std::fmt::Display;
use std::fs::{self, File, OpenOptions};
use std::os::unix::fs::FileExt as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime};
use std::{io, str};

use fuser::{
    Errno, FileAttr, FileHandle, FileType, Filesystem, FopenFlags, INodeNo, InitFlags,
    KernelConfig, LockOwner, Notifier, OpenAccMode, OpenFlags, RenameFlags, ReplyAttr, ReplyCreate,
    ReplyData, ReplyDirectory, ReplyDirectoryPlus, ReplyEmpty, ReplyEntry, ReplyOpen, ReplyStatfs,
    ReplyWrite, ReplyXattr, Request, TimeOrNow, WriteFlags,
};
use lokaldrive_core::api::{NodeKind, Quota, RemoteDrive, google_doc_content};
use lokaldrive_core::cache::{Content, Downloads, Edit, Reader};
use lokaldrive_core::store::{
    ApplyOutcome, Inode, Invalidation, Node, Pin, ROOT_INODE, StateError, Store, locked,
};

use crate::reveal::{self, Arrival, Change, Departure, Known, NewItem, Place, Relocation, Reveal};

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
    /// Where the filesystem is mounted: the daemon shows the new items through this path.
    pub mount_point: PathBuf,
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
    ///
    /// # Errors
    /// Gives the message of the failure when the pin cannot change.
    fn set_pin(&self, inode: Inode, pin: Pin) -> Result<(), String>;
}

/// Lets the change poller invalidate kernel caches after the filesystem is mounted.
pub struct Invalidator<R> {
    shared: Arc<Shared<R>>,
}

impl<R: RemoteDrive> Invalidator<R> {
    /// Applies the effects of remote changes: kernel invalidations and cache cleanup.
    /// Do not call it from a FUSE request handler: the kernel can wait on this daemon.
    pub fn apply(&self, notifier: &Notifier, outcome: &ApplyOutcome) {
        let _pass = self.shared.reveal.pass();
        let changes = self.changes(outcome);
        self.shared.reveal.prepare(&changes);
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
            match result {
                Err(error) if error.kind() != io::ErrorKind::NotFound => {
                    tracing::debug!(?invalidation, "kernel invalidation failed: {error}");
                }
                Err(_) | Ok(()) => {}
            }
        }
        self.shared.downloads.drop_blobs(&outcome.dropped_blobs);
        if !changes.is_empty() {
            self.shared
                .reveal
                .replay(&changes, &self.shared.mount_point);
        }
    }

    /// The last time that a program opened, listed, closed or changed something in the folder. A
    /// scan can list for minutes and open no file.
    #[must_use]
    pub fn last_use(&self) -> Instant {
        return *self.shared.last_use();
    }

    /// Call it after the mount, before a change from Drive: the replay then writes only in this
    /// mount. Do not call it from a FUSE request handler.
    pub fn mounted(&self) {
        self.shared.reveal.mounted(&self.shared.mount_point);
    }

    /// Replays a plan without its preparation, as a second plan of the same change does.
    #[cfg(test)]
    pub(crate) fn replay(&self, changes: &[Change]) {
        let _pass = self.shared.reveal.pass();
        self.shared.reveal.replay(changes, &self.shared.mount_point);
    }

    /// Storage quota reported by `statfs` (`df`).
    pub fn set_quota(&self, quota: Quota) {
        *self
            .shared
            .quota
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(quota);
    }

    /// Stops the replay through the mount, and waits for the pass that runs. Call it before
    /// the unmount: the pass keeps the mount busy.
    pub fn stop(&self) {
        self.shared.reveal.stop();
    }

    /// The changes of names in the folders that the kernel listed: a program may watch them.
    fn changes(&self, outcome: &ApplyOutcome) -> Vec<Change> {
        let mut folders: Vec<Inode> = outcome
            .invalidations
            .iter()
            .map(|invalidation| match invalidation {
                Invalidation::Entry {
                    name: _name,
                    parent,
                } => return *parent,
                Invalidation::Inode(inode) => return *inode,
            })
            .filter(|folder| return self.shared.reveal.knows(*folder))
            .collect();
        folders.sort_unstable();
        folders.dedup();
        let mut added = Vec::new();
        let mut removed = Vec::new();
        for folder in folders {
            let (known, children) = match (
                self.shared.reveal.known(folder),
                locked(&self.shared.store, |store| return store.children(folder)),
            ) {
                (Some(known), Ok(children)) => (known, children),
                _ => continue,
            };
            let current: BTreeMap<String, NewItem> = children
                .into_iter()
                .filter_map(|node| return self.shared.new_item(node))
                .map(|item| return (item.node.local_name.clone().unwrap_or_default(), item))
                .collect();
            for (name, was) in &known {
                if current.get(name).map(|item| return item.node.inode) != Some(was.inode) {
                    removed.push((name.clone(), folder, *was));
                }
            }
            for (name, item) in current {
                if known.get(&name).map(|was| return was.inode) != Some(item.node.inode) {
                    added.push((name, folder, item));
                }
            }
        }
        let mut paths = HashMap::new();
        let mut moved = HashSet::new();
        let mut departures = Vec::new();
        for (name, folder, known) in removed {
            let from = match self.place(name, folder, &mut paths) {
                None => continue,
                Some(from) => from,
            };
            let now = locked(&self.shared.store, |store| return store.get(known.inode))
                .ok()
                .flatten();
            let to = now
                .and_then(|node| return self.shared.visible(node))
                .and_then(|node| {
                    return self.place(
                        match node.local_name {
                            None => return None,
                            Some(value) => value,
                        },
                        match node.parent_inode {
                            None => return None,
                            Some(value) => value,
                        },
                        &mut paths,
                    );
                });
            match to {
                None => departures.push(Change::Remove(Departure { from, known })),
                Some(to) => {
                    moved.insert(known.inode);
                    departures.push(Change::Move(Relocation { from, known, to }));
                }
            }
        }
        let mut changes = Vec::new();
        for (name, folder, item) in added {
            if moved.contains(&item.node.inode) {
                continue;
            }
            match self.place(name, folder, &mut paths) {
                None => {}
                Some(to) => {
                    changes.push(Change::Create(Arrival {
                        item: Box::new(item),
                        to,
                    }));
                }
            }
        }
        changes.extend(departures);
        return reveal::order(changes);
    }

    /// `name` in `parent`, with its path from the root of the mount.
    fn place(
        &self,
        name: String,
        parent: Inode,
        paths: &mut HashMap<Inode, Option<PathBuf>>,
    ) -> Option<Place> {
        let folder = match paths
            .entry(parent)
            .or_insert_with(|| {
                let path = match locked(&self.shared.store, |store| return store.path_of(parent))
                    .ok()
                    .flatten()
                {
                    None => return None,
                    Some(path) => path,
                };
                return Some(path.iter().collect::<PathBuf>());
            })
            .clone()
        {
            None => return None,
            Some(folder) => folder,
        };
        let path = folder.join(&name);
        return Some(Place { name, parent, path });
    }
}

impl<R> Clone for Invalidator<R> {
    fn clone(&self) -> Self {
        return Self {
            shared: Arc::clone(&self.shared),
        };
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
        return Invalidator {
            shared: Arc::clone(&self.shared),
        };
    }

    pub fn new(
        downloads: Arc<Downloads<R>>,
        hooks: Arc<dyn Hooks>,
        options: FsOptions,
        store: Arc<Mutex<Store>>,
    ) -> Self {
        let mount_point = options.mount_point.clone();
        return Self {
            handles: Mutex::default(),
            hooks,
            mounted_at: SystemTime::now(),
            next_fh: AtomicU64::new(1),
            options,
            shared: Arc::new(Shared {
                downloads,
                last_use: Mutex::new(Instant::now()),
                mount_point,
                quota: Mutex::default(),
                reveal: Reveal::default(),
                served: Mutex::default(),
                store,
            }),
        };
    }

    const fn attr(&self, node: &Node) -> FileAttr {
        let (modified, created) = self.times(node);
        return FileAttr {
            atime: modified,
            blocks: node.size.div_ceil(512),
            crtime: created,
            ctime: modified,
            mtime: modified,
            size: node.size,
            ..self.attr_of(node.inode, node.kind)
        };
    }

    /// The attributes that come from the kind only. The times are those of the mount.
    const fn attr_of(&self, inode: Inode, kind: NodeKind) -> FileAttr {
        let (kind, perm, nlink) = match kind {
            NodeKind::Directory => (FileType::Directory, 0o755, 2),
            NodeKind::File => (FileType::RegularFile, 0o644, 1),
            NodeKind::GoogleDoc => (FileType::RegularFile, 0o444, 1),
            NodeKind::Shortcut => (FileType::Symlink, 0o777, 1),
        };
        return FileAttr {
            atime: self.mounted_at,
            blksize: BLOCK_SIZE,
            blocks: 0,
            crtime: self.mounted_at,
            ctime: self.mounted_at,
            flags: 0,
            gid: self.options.gid,
            ino: INodeNo(inode),
            kind,
            mtime: self.mounted_at,
            nlink,
            perm,
            rdev: 0,
            size: 0,
            uid: self.options.uid,
        };
    }

    /// The visible child `name` of `parent`.
    fn child(&self, name: &OsStr, parent: INodeNo) -> Result<Node, Errno> {
        let name = match name.to_str().ok_or(Errno::ENOENT) {
            Err(error) => return Err(error),
            Ok(name) => name,
        };
        if self.shared.reveal.hides(name, parent.0) {
            return Err(Errno::ENOENT);
        }
        return self.find(name, parent.0);
    }

    fn do_remove(&self, directory: bool, name: &OsStr, parent: INodeNo) -> Result<(), Errno> {
        match self.writable() {
            Err(error) => return Err(error),
            Ok(()) => {}
        }
        let node = match self.child(name, parent) {
            Err(error) => return Err(error),
            Ok(node) => node,
        };
        match (directory, node.kind == NodeKind::Directory) {
            (false, true) => return Err(Errno::EISDIR),
            (true, false) => return Err(Errno::ENOTDIR),
            _ => {}
        }
        if directory {
            match self.ensure_empty(node.inode) {
                Err(error) => return Err(error),
                Ok(()) => {}
            }
        }
        match locked(&self.shared.store, |store| {
            return store.delete_local(node.inode);
        })
        .errno()
        {
            Err(error) => return Err(error),
            Ok(_) => {}
        }
        // Open descriptors keep working: the unlink only removes the name.
        self.shared.downloads.drop_blobs(&[node.inode]);
        self.local_changed(node.inode);
        return Ok(());
    }

    fn do_rename(
        &self,
        flags: RenameFlags,
        name: &OsStr,
        newname: &OsStr,
        newparent: INodeNo,
        parent: INodeNo,
    ) -> Result<(), Errno> {
        match self.writable() {
            Err(error) => return Err(error),
            Ok(()) => {}
        }
        if flags.contains(RenameFlags::RENAME_EXCHANGE)
            || flags.contains(RenameFlags::RENAME_WHITEOUT)
        {
            return Err(Errno::EINVAL);
        }
        let src = match self.child(name, parent) {
            Err(error) => return Err(error),
            Ok(src) => src,
        };
        let newname = match newname.to_str().ok_or(Errno::EINVAL) {
            Err(error) => return Err(error),
            Ok(newname) => newname,
        };
        if src.kind == NodeKind::Directory {
            // A folder cannot move inside itself.
            let inside = match locked(&self.shared.store, |store| {
                return is_inside(newparent.0, src.inode, store);
            }) {
                Err(error) => return Err(error),
                Ok(inside) => inside,
            };
            if inside {
                return Err(Errno::EINVAL);
            }
        }
        match self.settle_before_trash(newparent, &src) {
            Err(error) => return Err(error),
            Ok(()) => {}
        }
        let dst = match self.child(OsStr::new(newname), newparent) {
            Err(Errno::ENOENT) => None,
            Err(error) => return Err(error),
            Ok(dst) => Some(dst),
        };
        match dst {
            None => {
                match locked(&self.shared.store, |store| {
                    return store.rename_local(src.inode, newname, newparent.0);
                })
                .errno()
                {
                    Err(error) => return Err(error),
                    Ok(()) => {}
                }
            }
            Some(dst) if dst.inode == src.inode => return Ok(()),
            Some(_) if flags.contains(RenameFlags::RENAME_NOREPLACE) => return Err(Errno::EEXIST),
            Some(dst) => match (src.kind, dst.kind) {
                (NodeKind::File, NodeKind::File) => {
                    // Atomic save: the new content becomes a new version of the target.
                    match self.prepare_local(false, &src) {
                        Err(error) => return Err(error),
                        Ok(()) => {}
                    }
                    match locked(&self.shared.store, |store| {
                        return store.replace_content(src.inode, dst.inode);
                    })
                    .errno()
                    {
                        Err(error) => return Err(error),
                        Ok(()) => {}
                    }
                    self.shared.downloads.drop_blobs(&[dst.inode]);
                }
                (NodeKind::Directory, NodeKind::Directory) => {
                    match self.replace_entry(&dst, newname, newparent, &src) {
                        Err(error) => return Err(error),
                        Ok(()) => {}
                    }
                }
                (NodeKind::Directory, _) => return Err(Errno::ENOTDIR),
                (_, NodeKind::Directory) => return Err(Errno::EISDIR),
                _ => match self.replace_entry(&dst, newname, newparent, &src) {
                    Err(error) => return Err(error),
                    Ok(()) => {}
                },
            },
        }
        self.local_changed(src.inode);
        return Ok(());
    }

    fn do_truncate(&self, fh: Option<FileHandle>, node: &Node, size: u64) -> Result<(), Errno> {
        match editable(node) {
            Err(error) => return Err(error),
            Ok(()) => {}
        }
        match self.set_length(fh, node, size) {
            Err(error) => return Err(error),
            Ok(()) => {}
        }
        match locked(&self.shared.store, |store| {
            return store.local_write(node.inode, SystemTime::now(), size);
        })
        .errno()
        {
            Err(error) => return Err(error),
            Ok(()) => {}
        }
        self.local_changed(node.inode);
        return Ok(());
    }

    /// `ENOTEMPTY` when the folder `inode` shows children. A hidden shortcut does not count.
    fn ensure_empty(&self, inode: Inode) -> Result<(), Errno> {
        let children = match locked(&self.shared.store, |store| return store.children(inode)).eio()
        {
            Err(error) => return Err(error),
            Ok(children) => children,
        };
        if children
            .into_iter()
            .all(|child| return self.visible(child).is_none())
        {
            return Ok(());
        }
        return Err(Errno::ENOTEMPTY);
    }

    /// Visible children with their directory offsets. An offset comes from the inode of the child.
    /// So a listing that continues after changes does not repeat or skip the unchanged entries.
    fn entries(&self, dir: INodeNo) -> Result<Vec<(u64, Node)>, Errno> {
        let node = match self.node(dir) {
            Err(error) => return Err(error),
            Ok(node) => node,
        };
        if node.kind != NodeKind::Directory {
            return Err(Errno::ENOTDIR);
        }
        let parent_ino = node.parent_inode.unwrap_or(ROOT_INODE);
        let parent = self
            .node(INodeNo(parent_ino))
            .unwrap_or_else(|_| return node.clone());
        let children = match locked(&self.shared.store, |store| return store.children(dir.0)).eio()
        {
            Err(error) => return Err(error),
            Ok(children) => children,
        };
        let mut entries = vec![(1, node), (2, parent)];
        for child in children
            .into_iter()
            .filter(|child| return !self.hidden(child))
            .filter_map(|child| return self.visible(child))
        {
            match child.inode.checked_add(2) {
                None => return Err(Errno::EOVERFLOW),
                Some(offset) => entries.push((offset, child)),
            }
        }
        return Ok(entries);
    }

    fn entry_name(node: &Node, offset: u64) -> &str {
        match offset {
            1 => return ".",
            2 => return "..",
            _ => return node.local_name.as_deref().unwrap_or_default(),
        }
    }

    /// The visible node `name` in `parent`. The callers apply the reveal rules, each with its
    /// own errno.
    fn find(&self, name: &str, parent: Inode) -> Result<Node, Errno> {
        let found = match locked(&self.shared.store, |store| {
            return store.lookup(name, parent);
        })
        .eio()
        {
            Err(error) => return Err(error),
            Ok(found) => found,
        };
        return found
            .and_then(|n| return self.visible(n))
            .ok_or(Errno::ENOENT);
    }

    /// The attributes of an old name, for the replay only: it removes or moves the name.
    fn ghost(&self, name: &OsStr, parent: INodeNo, req: &Request) -> Option<FileAttr> {
        let reveal = &self.shared.reveal;
        if !reveal.is_revealer(req.pid()) {
            return None;
        }
        let known = match reveal.ghost(
            match name.to_str() {
                None => return None,
                Some(value) => value,
            },
            parent.0,
        ) {
            None => return None,
            Some(known) => known,
        };
        let node = locked(&self.shared.store, |store| return store.get(known.inode))
            .ok()
            .flatten();
        let attr = match node {
            None => self.attr_of(known.inode, known.kind),
            Some(node) => self.attr(&node),
        };
        return Some(attr);
    }

    /// The open file `fh`. The lock of the table ends here, before any work on the file.
    fn handle(&self, fh: FileHandle) -> Option<Arc<OpenFile>> {
        return self.handles().get(&fh.0).cloned();
    }

    fn handles(&self) -> MutexGuard<'_, HashMap<u64, Arc<OpenFile>>> {
        return self.handles.lock().unwrap_or_else(PoisonError::into_inner);
    }

    fn hidden(&self, node: &Node) -> bool {
        let parent = node.parent_inode.unwrap_or(ROOT_INODE);
        let name = node.local_name.as_deref().unwrap_or_default();
        return self.shared.reveal.hides(name, parent);
    }

    /// The kernel knows `node` in `parent`.
    fn learn(&self, node: &Node, parent: INodeNo) {
        let name = node.local_name.as_deref().unwrap_or_default();
        self.shared.reveal.learn(Known::of(node), name, parent.0);
    }

    /// The kernel listed `dir`: the new items of `dir` can be revealed from now on.
    fn listed(&self, dir: INodeNo, entries: &[(u64, Node)]) {
        if !self.options.writable {
            return;
        }
        let names = entries
            .iter()
            .filter(|(off, _)| return *off > 2)
            .map(|(_, node)| return (node.local_name.clone().unwrap_or_default(), Known::of(node)))
            .collect();
        self.shared.reveal.listed(names, dir.0);
    }

    /// The entries of `dir` after `offset`. A listing from the start makes the new items
    /// revealable.
    fn listing(&self, dir: INodeNo, offset: u64) -> Result<Vec<(u64, Node)>, Errno> {
        self.shared.used();
        let mut entries = match self.entries(dir) {
            Err(error) => return Err(error),
            Ok(entries) => entries,
        };
        if offset == 0 {
            self.listed(dir, &entries);
        }
        entries.retain(|(off, _)| return *off > offset);
        return Ok(entries);
    }

    fn local_change(&self) {
        self.shared.used();
        self.hooks.local_change();
    }

    fn local_changed(&self, inode: Inode) {
        self.shared.served().remove(&inode);
        self.local_change();
    }

    /// A visible node (shortcuts only when their target is in the visible tree).
    fn node(&self, ino: INodeNo) -> Result<Node, Errno> {
        let node = match locked(&self.shared.store, |store| return store.get(ino.0)).eio() {
            Err(error) => return Err(error),
            Ok(node) => node,
        };
        return node
            .and_then(|n| return self.visible(n))
            .ok_or(Errno::ENOENT);
    }

    fn open_content(&self, node: &Node) -> Result<(OpenFile, FopenFlags), Errno> {
        match node.kind {
            NodeKind::Directory => return Err(Errno::EISDIR),
            NodeKind::File => {
                let key = node.content_key().unwrap_or_default();
                match self.shared.downloads.open(node) {
                    Ok(Content::Local(file)) => {
                        let unchanged =
                            self.shared.served().insert(node.inode, key.clone()) == Some(key);
                        // The kernel may keep its pages when the content is the same.
                        let flags = if unchanged {
                            FopenFlags::FOPEN_KEEP_CACHE
                        } else {
                            FopenFlags::empty()
                        };
                        return Ok((OpenFile::Local(file), flags));
                    }
                    Ok(Content::Downloading { file, transfer }) => {
                        self.shared.served().remove(&node.inode);
                        return Ok((
                            OpenFile::Downloading(Box::new(Download {
                                ahead: Mutex::default(),
                                file,
                                node: node.clone(),
                                transfer,
                            })),
                            FopenFlags::empty(),
                        ));
                    }
                    Err(error) => {
                        tracing::warn!(file = node.name, "cannot open: {error}");
                        return Err(Errno::EIO);
                    }
                }
            }
            NodeKind::GoogleDoc => {
                return Ok((
                    OpenFile::Memory(google_doc_content(&node.file_id)),
                    FopenFlags::FOPEN_KEEP_CACHE,
                ));
            }
            // The kernel resolves symlinks itself and never opens them.
            NodeKind::Shortcut => return Err(Errno::ELOOP),
        }
    }

    fn open_for_write(&self, node: &Node, truncate: bool) -> Result<OpenFile, Errno> {
        match editable(node) {
            Err(error) => return Err(error),
            Ok(()) => {}
        }
        // Before the download: its content must stay until the first write makes it local.
        let edit = self.shared.downloads.edit(node.inode);
        match self.prepare_local(truncate, node) {
            Err(error) => return Err(error),
            Ok(()) => {}
        }
        let file = match OpenOptions::new()
            .read(true)
            .write(true)
            .open(self.shared.downloads.blob_path(node.inode))
            .errno()
        {
            Err(error) => return Err(error),
            Ok(file) => file,
        };
        if truncate {
            match file.set_len(0).errno() {
                Err(error) => return Err(error),
                Ok(()) => {}
            }
            match locked(&self.shared.store, |store| {
                return store.local_write(node.inode, SystemTime::now(), 0);
            })
            .errno()
            {
                Err(error) => return Err(error),
                Ok(()) => {}
            }
        }
        self.shared.served().remove(&node.inode);
        return Ok(OpenFile::Writable(LocalCopy {
            _edit: edit,
            file,
            inode: node.inode,
        }));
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
            match locked(&self.shared.store, |store| {
                return store.local_write(node.inode, SystemTime::now(), 0);
            })
            .errno()
            {
                Err(error) => return Err(error),
                Ok(()) => {}
            }
            match self.shared.downloads.discard(node.inode).errno() {
                Err(error) => return Err(error),
                Ok(()) => {}
            }
            return Ok(());
        }
        match self
            .shared
            .downloads
            .ensure_cached_blocking(node)
            .map_err(|error| {
                tracing::warn!(file = node.name, "cannot fetch before writing: {error}");
                return Errno::EIO;
            }) {
            Err(error) => return Err(error),
            Ok(()) => {}
        }
        // Most recently used: the eviction will not pick it while it is being edited.
        match locked(&self.shared.store, |store| return store.touch(node.inode)).eio() {
            Err(error) => return Err(error),
            Ok(()) => {}
        }
        return Ok(());
    }

    /// Serves a read from a block that comes directly from Drive, and keeps the block.
    /// The kernel reads a seek position in successive requests: the next reads use the same block.
    fn read_ahead(
        &self,
        ahead: &Mutex<Option<(u64, Vec<u8>)>>,
        node: &Node,
        offset: u64,
        size: u32,
    ) -> io::Result<Vec<u8>> {
        // Locked during the download: a second read of the same place then finds the block.
        let mut block = ahead.lock().unwrap_or_else(PoisonError::into_inner);
        let kept = match block.take() {
            Some(kept) if covers(&kept, offset, size, node.size) => kept,
            _ => {
                let len = AHEAD_BLOCK
                    .max(u64::from(size))
                    .min(node.size.saturating_sub(offset));
                let data = match self.shared.downloads.read_range_blocking(len, node, offset) {
                    Err(error) => return Err(error),
                    Ok(data) => data,
                };
                (offset, data)
            }
        };
        let position = match offset.checked_sub(kept.0) {
            None => return Err(io::ErrorKind::InvalidInput.into()),
            Some(position) => position,
        };
        let bytes = window(&kept.1, position, size).to_vec();
        *block = Some(kept);
        drop(block);
        return Ok(bytes);
    }

    fn register(&self, file: OpenFile) -> u64 {
        let fh = self.next_fh.fetch_add(1, Ordering::Relaxed);
        self.handles().insert(fh, Arc::new(file));
        self.shared.used();
        return fh;
    }

    /// `unlink` or `rmdir`: the replay of a removal, or a removal that goes to Drive.
    fn remove(
        &self,
        directory: bool,
        name: &OsStr,
        parent: INodeNo,
        req: &Request,
    ) -> Result<(), Errno> {
        let reveal = &self.shared.reveal;
        let text = name.to_string_lossy();
        // The replay of a removal on Drive never changes Drive.
        if reveal.is_revealer(req.pid()) {
            match reveal.ghost(&text, parent.0).ok_or(Errno::ENOENT) {
                Err(error) => return Err(error),
                Ok(_) => {}
            }
            reveal.gone(&text, parent.0);
            return Ok(());
        }
        match self.do_remove(directory, name, parent) {
            Err(error) => return Err(error),
            Ok(()) => {}
        }
        reveal.forget(&text, parent.0);
        return Ok(());
    }

    /// Moves `src` over `dst`, which goes away first. A folder replaces only an empty folder.
    fn replace_entry(
        &self,
        dst: &Node,
        newname: &str,
        newparent: INodeNo,
        src: &Node,
    ) -> Result<(), Errno> {
        if dst.kind == NodeKind::Directory {
            match self.ensure_empty(dst.inode) {
                Err(error) => return Err(error),
                Ok(()) => {}
            }
        }
        return locked(&self.shared.store, |store| {
            match store.delete_local(dst.inode) {
                Err(error) => return Err(error),
                Ok(_) => {}
            }
            return store.rename_local(src.inode, newname, newparent.0);
        })
        .errno();
    }

    /// The `rename` of the replay: the move happened on Drive, thus Drive does not change.
    fn replayed_move(
        &self,
        name: &OsStr,
        newname: &OsStr,
        newparent: INodeNo,
        parent: INodeNo,
    ) -> Result<(), Errno> {
        let reveal = &self.shared.reveal;
        let (name, newname) = (name.to_string_lossy(), newname.to_string_lossy());
        if !reveal.hides(&newname, newparent.0) {
            return Err(Errno::EEXIST);
        }
        let known = match reveal.ghost(&name, parent.0).ok_or(Errno::ENOENT) {
            Err(error) => return Err(error),
            Ok(known) => known,
        };
        reveal.gone(&name, parent.0);
        reveal.shown(known, &newname, newparent.0);
        return Ok(());
    }

    /// The reply to `mkdir`, `mknod` or `symlink` of the replay: the item exists already.
    fn revealed(&self, kind: FileType, name: &OsStr, parent: INodeNo, reply: ReplyEntry) {
        match self.revealed_node(kind, name, parent) {
            Err(error) => reply.error(error),
            Ok(node) => reply.entry(&self.ttl(&node), &self.attr(&node), fuser::Generation(0)),
        }
    }

    /// The hidden item that the replay creates. Any other name fails: Drive does not change.
    fn revealed_node(&self, kind: FileType, name: &OsStr, parent: INodeNo) -> Result<Node, Errno> {
        let name = match name.to_str().ok_or(Errno::ENOENT) {
            Err(error) => return Err(error),
            Ok(name) => name,
        };
        let reveal = &self.shared.reveal;
        if !reveal.hides(name, parent.0) {
            return Err(Errno::EEXIST);
        }
        let node = match self.find(name, parent.0) {
            Err(error) => return Err(error),
            Ok(node) => node,
        };
        // The kernel refuses an item of another kind than the system call asked for.
        if self.attr(&node).kind != kind {
            return Err(Errno::EEXIST);
        }
        reveal.shown(Known::of(&node), name, parent.0);
        return Ok(node);
    }

    /// Resizes the local copy: through the open handle when there is one.
    fn set_length(&self, fh: Option<FileHandle>, node: &Node, size: u64) -> Result<(), Errno> {
        let handle = fh.and_then(|fh| return self.handle(fh));
        match handle.as_deref() {
            None | Some(OpenFile::Downloading(_) | OpenFile::Local(_) | OpenFile::Memory(_)) => {}
            Some(OpenFile::Writable(copy)) => return copy.file.set_len(size).errno(),
        }
        match self.prepare_local(size == 0, node) {
            Err(error) => return Err(error),
            Ok(()) => {}
        }
        return OpenOptions::new()
            .write(true)
            .open(self.shared.downloads.blob_path(node.inode))
            .and_then(|file| return file.set_len(size))
            .errno();
    }

    /// Asks the daemon to change the pin of `ino`, and answers the request.
    fn set_pin(&self, ino: INodeNo, pin: Pin, reply: ReplyEmpty) {
        match self
            .node(ino)
            .map(|node| return self.hooks.set_pin(node.inode, pin))
        {
            Ok(Ok(())) => reply.ok(),
            Ok(Err(error)) => {
                tracing::warn!("cannot change pin: {error}");
                reply.error(Errno::EIO);
            }
            Err(error) => reply.error(error),
        }
    }

    /// A move to the desktop trash makes the contents local: downloads still running under
    /// `src` must land first, or the trash copies would have no content.
    fn settle_before_trash(&self, newparent: INodeNo, src: &Node) -> Result<(), Errno> {
        let inodes = match locked(&self.shared.store, |store| {
            return entering_trash(newparent.0, src, store);
        }) {
            Err(error) => return Err(error),
            Ok(inodes) => inodes,
        };
        if !inodes.is_empty() {
            self.shared.downloads.settle_blocking(&inodes);
        }
        return Ok(());
    }

    /// Modification and creation times; the root's are the mount time.
    const fn times(&self, node: &Node) -> (SystemTime, SystemTime) {
        if node.inode == ROOT_INODE {
            return (self.mounted_at, self.mounted_at);
        }
        return (node.modified, node.created);
    }

    /// Shortcuts follow their target around: keep them only briefly in the kernel cache.
    fn ttl(&self, node: &Node) -> Duration {
        if node.kind == NodeKind::Shortcut {
            return SHORTCUT_TTL.min(self.options.ttl);
        }
        return self.options.ttl;
    }

    /// Filters out shortcuts whose target is not reachable; a visible shortcut's size is the
    /// length of its link, as for any symlink.
    fn visible(&self, node: Node) -> Option<Node> {
        return self.shared.visible(node);
    }

    const fn writable(&self) -> Result<(), Errno> {
        if !self.options.writable {
            return Err(Errno::EROFS);
        }
        return Ok(());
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
            let name = match name.to_str().ok_or(Errno::EINVAL) {
                Err(error) => return Err(error),
                Ok(name) => name,
            };
            let node = match locked(&self.shared.store, |store| {
                return store.create_local(NodeKind::File, name, parent.0);
            })
            .errno()
            {
                Err(error) => return Err(error),
                Ok(node) => node,
            };
            let file = match OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(true)
                .open(self.shared.downloads.blob_path(node.inode))
                .errno()
            {
                Err(error) => return Err(error),
                Ok(file) => file,
            };
            return Ok((node, file));
        });
        match created {
            Err(error) => reply.error(error),
            Ok((node, file)) => {
                let attr = self.attr(&node);
                let fh = self.register(OpenFile::Writable(LocalCopy {
                    _edit: self.shared.downloads.edit(node.inode),
                    file,
                    inode: node.inode,
                }));
                reply.created(
                    &self.ttl(&node),
                    &attr,
                    fuser::Generation(0),
                    FileHandle(fh),
                    FopenFlags::empty(),
                );
                self.learn(&node, parent);
                self.local_change();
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
        let handle = self.handle(fh);
        let synced = match handle.as_deref() {
            Some(OpenFile::Writable(copy)) => copy.file.sync_data().errno(),
            _ => Ok(()),
        };
        reply_empty(reply, synced);
    }

    fn getattr(&self, _req: &Request, ino: INodeNo, _fh: Option<FileHandle>, reply: ReplyAttr) {
        match self.node(ino) {
            Err(error) => reply.error(error),
            Ok(node) => reply.attr(&self.ttl(&node), &self.attr(&node)),
        }
    }

    fn getxattr(&self, _req: &Request, ino: INodeNo, name: &OsStr, size: u32, reply: ReplyXattr) {
        let node = match self.node(ino) {
            Err(error) => return reply.error(error),
            Ok(node) => node,
        };
        let value = match name.to_str() {
            Some(XATTR_PIN) => node.pin.as_str(),
            Some(XATTR_STATE) => node.availability(),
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
            match config.add_capabilities(capability) {
                Err(refused) => {
                    tracing::debug!(?refused, "kernel capability unavailable");
                }
                Ok(()) => {}
            }
        }
        match config.set_max_readahead(MAX_IO_BYTES) {
            Err(max) => match config.set_max_readahead(max) {
                Err(refused) => {
                    tracing::debug!(refused, "the kernel keeps its readahead size");
                }
                Ok(_) => {}
            },
            Ok(_) => {}
        }
        match config.set_max_write(MAX_IO_BYTES) {
            Err(max) => match config.set_max_write(max) {
                Err(refused) => {
                    tracing::debug!(refused, "the kernel keeps its write size");
                }
                Ok(_) => {}
            },
            Ok(_) => {}
        }
        return Ok(());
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
        match self.node(ino) {
            Err(error) => return reply.error(error),
            Ok(_) => {}
        }
        let names = format!("{XATTR_PIN}\0{XATTR_STATE}\0");
        reply_xattr(reply, size, names.as_bytes());
    }

    fn lookup(&self, req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        match self.ghost(name, parent, req) {
            None => {}
            Some(attr) => {
                // A ghost lives only for one system call of the replay.
                return reply.entry(&Duration::ZERO, &attr, fuser::Generation(0));
            }
        }
        match self.child(name, parent) {
            Err(error) => reply.error(error),
            Ok(node) => {
                self.learn(&node, parent);
                reply.entry(&self.ttl(&node), &self.attr(&node), fuser::Generation(0));
            }
        }
    }

    fn mkdir(
        &self,
        req: &Request,
        parent: INodeNo,
        name: &OsStr,
        _mode: u32,
        _umask: u32,
        _owner: fuser::Owner,
        reply: ReplyEntry,
    ) {
        if self.shared.reveal.is_revealer(req.pid()) {
            return self.revealed(FileType::Directory, name, parent, reply);
        }
        let created = self.writable().and_then(|()| {
            let name = match name.to_str().ok_or(Errno::EINVAL) {
                Err(error) => return Err(error),
                Ok(name) => name,
            };
            return locked(&self.shared.store, |store| {
                return store.create_local(NodeKind::Directory, name, parent.0);
            })
            .errno();
        });
        match created {
            Err(error) => reply.error(error),
            Ok(node) => {
                reply.entry(&self.ttl(&node), &self.attr(&node), fuser::Generation(0));
                self.learn(&node, parent);
                self.local_change();
            }
        }
    }

    fn mknod(
        &self,
        req: &Request,
        parent: INodeNo,
        name: &OsStr,
        _mode: u32,
        _umask: u32,
        _rdev: u32,
        _owner: fuser::Owner,
        reply: ReplyEntry,
    ) {
        if self.shared.reveal.is_revealer(req.pid()) {
            return self.revealed(FileType::RegularFile, name, parent, reply);
        }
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
                .and_then(|()| return self.node(ino))
                .and_then(|node| return self.open_for_write(&node, flags.0 & O_TRUNC != 0));
            match opened {
                Err(error) => reply.error(error),
                Ok(file) => reply.opened(FileHandle(self.register(file)), FopenFlags::empty()),
            }
            return;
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
            return self.open_content(&node);
        });
        match opened {
            Err(error) => reply.error(error),
            Ok((file, cache)) => reply.opened(FileHandle(self.register(file)), cache),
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
        let handle = match self.handle(fh) {
            None => return reply.error(Errno::EBADF),
            Some(handle) => handle,
        };
        let data = match &*handle {
            OpenFile::Downloading(download) => {
                let total = download.node.size;
                let end = offset.saturating_add(u64::from(size)).min(total);
                // Blocks this FUSE worker only, until the requested range has arrived.
                let wait_and_read = || {
                    match download.transfer.wait_until(end) {
                        Err(error) => return Err(error),
                        Ok(()) => {}
                    }
                    return read_at(&download.file, offset, size);
                };
                match Downloads::<R>::downloaded(&download.transfer) {
                    // Far ahead of the download (a seek): fetch that block directly, or wait
                    // for the download when that fails.
                    Some(done) if offset > done.saturating_add(AHEAD_THRESHOLD) => self
                        .read_ahead(&download.ahead, &download.node, offset, size)
                        .or_else(|error| {
                            tracing::debug!(
                                "direct read failed, waiting for the download: {error}"
                            );
                            return wait_and_read();
                        }),
                    _ => wait_and_read(),
                }
            }
            OpenFile::Local(file) => read_at(file, offset, size),
            OpenFile::Memory(bytes) => Ok(window(bytes, offset, size).to_vec()),
            OpenFile::Writable(copy) => read_at(&copy.file, offset, size),
        };
        match data {
            Err(error) => {
                tracing::warn!("read failed: {error}");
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
        let entries = match self.listing(ino, offset) {
            Err(error) => return reply.error(error),
            Ok(entries) => entries,
        };
        for (off, node) in &entries {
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
        let entries = match self.listing(ino, offset) {
            Err(error) => return reply.error(error),
            Ok(entries) => entries,
        };
        for (off, node) in &entries {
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
        let node = locked(&self.shared.store, |store| return store.get(ino.0));
        match node {
            Ok(Some(node)) if node.kind == NodeKind::Shortcut => {
                match self.shared.link_target(&node) {
                    None => reply.error(Errno::ENOENT),
                    Some(target) => reply.data(target.as_bytes()),
                }
            }
            Ok(Some(_)) => reply.error(Errno::EINVAL),
            Ok(None) => reply.error(Errno::ENOENT),
            Err(error) => reply.error(internal(&error)),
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
        self.shared.used();
        match handle.as_deref() {
            None | Some(OpenFile::Downloading(_) | OpenFile::Local(_) | OpenFile::Memory(_)) => {}
            Some(OpenFile::Writable(copy)) => self.local_changed(copy.inode),
        }
        // Before the reply: the next operation on the file must not find it open.
        drop(handle);
        reply.ok();
    }

    fn removexattr(&self, _req: &Request, ino: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        if name.to_str() != Some(XATTR_PIN) {
            return reply.error(Errno::NO_XATTR);
        }
        self.set_pin(ino, Pin::Inherit, reply);
    }

    fn rename(
        &self,
        req: &Request,
        parent: INodeNo,
        name: &OsStr,
        newparent: INodeNo,
        newname: &OsStr,
        flags: RenameFlags,
        _owner: Option<fuser::Owner>,
        reply: ReplyEmpty,
    ) {
        if self.shared.reveal.is_revealer(req.pid()) {
            return reply_empty(reply, self.replayed_move(name, newname, newparent, parent));
        }
        let renamed = self.do_rename(flags, name, newname, newparent, parent);
        if renamed.is_ok() {
            self.shared.reveal.forget(&name.to_string_lossy(), parent.0);
            match self.child(newname, newparent) {
                Err(_) => {}
                Ok(node) => {
                    self.learn(&node, newparent);
                }
            }
        }
        reply_empty(reply, renamed);
    }

    fn rmdir(&self, req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        reply_empty(reply, self.remove(true, name, parent, req));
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
            match size {
                None => {}
                Some(size) => {
                    match self.writable() {
                        Err(error) => return Err(error),
                        Ok(()) => {}
                    }
                    match self.do_truncate(fh, &node, size) {
                        Err(error) => return Err(error),
                        Ok(()) => {}
                    }
                }
            }
            match mtime {
                None => {}
                Some(mtime) => {
                    match self.writable() {
                        Err(error) => return Err(error),
                        Ok(()) => {}
                    }
                    let time = match mtime {
                        TimeOrNow::Now => SystemTime::now(),
                        TimeOrNow::SpecificTime(moment) => moment,
                    };
                    match locked(&self.shared.store, |store| {
                        return store.set_modified(node.inode, time);
                    })
                    .errno()
                    {
                        Err(error) => return Err(error),
                        Ok(()) => {}
                    }
                }
            }
            return self.node(ino);
        });
        match result {
            Err(error) => reply.error(error),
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
        let pin = str::from_utf8(value)
            .ok()
            .and_then(|text| return text.trim_end_matches('\0').parse::<Pin>().ok());
        let pin = match pin {
            None => return reply.error(Errno::EINVAL),
            Some(pin) => pin,
        };
        self.set_pin(ino, pin, reply);
    }

    fn statfs(&self, _req: &Request, _ino: INodeNo, reply: ReplyStatfs) {
        let files = locked(&self.shared.store, |store| return store.attached_count()).unwrap_or(0);
        let quota = *self
            .shared
            .quota
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let (blocks, free) = match quota {
            None => (0, 0),
            Some(known) => {
                let limit = known.limit.unwrap_or(UNLIMITED_BYTES);
                (
                    whole_blocks(limit),
                    whole_blocks(limit.saturating_sub(known.used)),
                )
            }
        };
        reply.statfs(blocks, free, free, files, 0, BLOCK_SIZE, 255, BLOCK_SIZE);
    }

    fn symlink(
        &self,
        req: &Request,
        parent: INodeNo,
        link_name: &OsStr,
        _target: &Path,
        _owner: fuser::Owner,
        reply: ReplyEntry,
    ) {
        if self.shared.reveal.is_revealer(req.pid()) {
            return self.revealed(FileType::Symlink, link_name, parent, reply);
        }
        // Drive shortcuts point to items, not paths.
        reply.error(Errno::EPERM);
    }

    fn unlink(&self, req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        reply_empty(reply, self.remove(false, name, parent, req));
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
        let handle = match self.handle(fh) {
            None => return reply.error(Errno::EBADF),
            Some(handle) => handle,
        };
        let copy = match &*handle {
            OpenFile::Downloading(_) | OpenFile::Local(_) | OpenFile::Memory(_) => {
                return reply.error(Errno::EBADF);
            }
            OpenFile::Writable(copy) => copy,
        };
        let result = copy
            .file
            .write_all_at(data, offset)
            .and_then(|()| return copy.file.metadata())
            .errno()
            .and_then(|meta| {
                return locked(&self.shared.store, |store| {
                    return store.local_write(copy.inode, SystemTime::now(), meta.len());
                })
                .errno();
            });
        match (result, u32::try_from(data.len())) {
            (Ok(()), Ok(written)) => reply.written(written),
            (Ok(()), Err(_)) => reply.error(Errno::EOVERFLOW),
            (Err(error), _) => reply.error(error),
        }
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

/// A file open for reading while its download runs.
struct Download {
    /// Last block fetched directly from Drive, for reads far ahead of the download.
    ahead: Mutex<Option<(u64, Vec<u8>)>>,
    file: File,
    node: Node,
    transfer: Reader,
}

/// The local copy of a file, open for writing.
struct LocalCopy {
    /// Keeps the content from the eviction until the first write makes it local.
    _edit: Edit,
    file: File,
    inode: Inode,
}

enum OpenFile {
    Downloading(Box<Download>),
    Local(File),
    Memory(Vec<u8>),
    Writable(LocalCopy),
}

/// A store error that FUSE reports as a failure of the filesystem: `EIO`.
trait OrEio<T> {
    fn eio(self) -> Result<T, Errno>;
}

/// State shared between the filesystem and the change poller.
struct Shared<R> {
    downloads: Arc<Downloads<R>>,
    last_use: Mutex<Instant>,
    mount_point: PathBuf,
    quota: Mutex<Option<Quota>>,
    reveal: Reveal,
    /// Content key last served for each inode: reopening identical content keeps the kernel
    /// page cache.
    served: Mutex<HashMap<Inode, String>>,
    store: Arc<Mutex<Store>>,
}

impl<R> Shared<R> {
    fn last_use(&self) -> MutexGuard<'_, Instant> {
        return self.last_use.lock().unwrap_or_else(PoisonError::into_inner);
    }

    /// Relative path from a shortcut to its target, if the target is in My Drive.
    fn link_target(&self, shortcut: &Node) -> Option<String> {
        return locked(&self.store, |store| return link_between(shortcut, store));
    }

    /// A visible node, with the target of its link when it is a shortcut.
    fn new_item(&self, node: Node) -> Option<NewItem> {
        let link = match node.kind {
            NodeKind::Directory | NodeKind::File | NodeKind::GoogleDoc => None,
            NodeKind::Shortcut => match self.link_target(&node) {
                None => return None,
                Some(target) => Some(target),
            },
        };
        return Some(NewItem { link, node });
    }

    fn served(&self) -> MutexGuard<'_, HashMap<Inode, String>> {
        return self.served.lock().unwrap_or_else(PoisonError::into_inner);
    }

    fn used(&self) {
        *self.last_use() = Instant::now();
    }

    /// A visible node (shortcuts only when their target is in the visible tree).
    fn visible(&self, mut node: Node) -> Option<Node> {
        if node.kind == NodeKind::Shortcut {
            let target = match self.link_target(&node) {
                None => return None,
                Some(target) => target,
            };
            node.size = match u64::try_from(target.len()) {
                Err(_) => return None,
                Ok(size) => size,
            };
        }
        return Some(node);
    }
}

/// An error as FUSE gives it to the program: `ENOENT`, `EEXIST`, `EXDEV`… or `EIO`.
trait ToErrno<T> {
    fn errno(self) -> Result<T, Errno>;
}

impl<T> OrEio<T> for Result<T, StateError> {
    fn eio(self) -> Result<T, Errno> {
        return self.map_err(|error| return internal(&error));
    }
}

impl<T> ToErrno<T> for Result<T, StateError> {
    fn errno(self) -> Result<T, Errno> {
        return self.map_err(|error| return store_errno(&error));
    }
}

impl<T> ToErrno<T> for io::Result<T> {
    fn errno(self) -> Result<T, Errno> {
        return self.map_err(|error| return io_errno(&error));
    }
}

/// Up to `size` bytes of `bytes` at `offset`: empty past the end.
pub(crate) fn window(bytes: &[u8], offset: u64, size: u32) -> &[u8] {
    let rest = usize::try_from(offset)
        .ok()
        .and_then(|start| return bytes.get(start..))
        .unwrap_or_default();
    // Less than `size` bytes are left: all of them.
    return usize::try_from(size)
        .ok()
        .and_then(|count| return rest.get(..count))
        .unwrap_or(rest);
}

/// Classifies the process behind a request. Reads the program name from the command line:
/// `comm` is truncated to 15 bytes.
fn background_reader(pid: u32) -> Option<BackgroundReader> {
    let cmdline = match fs::read(format!("/proc/{pid}/cmdline")).ok() {
        None => return None,
        Some(cmdline) => cmdline,
    };
    let program = cmdline
        .split(|byte| return *byte == 0)
        .next()
        .unwrap_or_default();
    let name = program
        .rsplit(|byte| return *byte == b'/')
        .next()
        .unwrap_or_default();
    return classify_program(&String::from_utf8_lossy(name));
}

fn classify_program(program: &str) -> Option<BackgroundReader> {
    if program.contains("thumbnail") || program == "tumblerd" {
        return Some(BackgroundReader::Thumbnailer);
    }
    let indexer = ["baloo", "localsearch", "tracker-extract", "tracker-miner"]
        .iter()
        .any(|prefix| return program.starts_with(prefix));
    return indexer.then_some(BackgroundReader::Indexer);
}

/// Whether the kept block `(start, data)` holds the read of `size` bytes at `offset`, in a file of
/// `total` bytes.
fn covers((start, data): &(u64, Vec<u8>), offset: u64, size: u32, total: u64) -> bool {
    let block_end = match u64::try_from(data.len())
        .ok()
        .and_then(|len| return start.checked_add(len))
    {
        None => return false,
        Some(block_end) => block_end,
    };
    let read_end = offset.checked_add(u64::from(size));
    return offset >= *start
        && (block_end >= total || read_end.is_some_and(|end| return end <= block_end));
}

/// Only a regular file takes a write or a truncation.
const fn editable(node: &Node) -> Result<(), Errno> {
    match node.kind {
        NodeKind::Directory => return Err(Errno::EISDIR),
        NodeKind::File => return Ok(()),
        // Link files describe Google Docs: they are generated, not editable.
        NodeKind::GoogleDoc => return Err(Errno::EPERM),
        NodeKind::Shortcut => return Err(Errno::ELOOP),
    }
}

/// The items under `src` when it goes from the Drive to the desktop trash `newparent`, or none.
fn entering_trash(newparent: Inode, src: &Node, store: &Store) -> Result<Vec<Inode>, Errno> {
    let found = match store.get(newparent).eio() {
        Err(error) => return Err(error),
        Ok(found) => found,
    };
    if src.ignored || !found.is_some_and(|parent| return parent.ignored) {
        return Ok(Vec::new());
    }
    return store.subtree(src.inode).eio();
}

fn internal(error: &dyn Display) -> Errno {
    tracing::error!("store error: {error}");
    return Errno::EIO;
}

fn io_errno(error: &io::Error) -> Errno {
    tracing::warn!("local I/O error: {error}");
    return error.raw_os_error().map_or(Errno::EIO, Errno::from_i32);
}

/// Whether `folder` is `ancestor`, or is under it.
fn is_inside(folder: Inode, ancestor: Inode, store: &Store) -> Result<bool, Errno> {
    let folder_path = match store.path_of(folder).eio() {
        Err(error) => return Err(error),
        Ok(path) => path,
    };
    let ancestor_path = match store.path_of(ancestor).eio() {
        Err(error) => return Err(error),
        Ok(path) => path,
    };
    return Ok(folder_path
        .zip(ancestor_path)
        .is_some_and(|(inner, outer)| return inner.starts_with(&outer)));
}

/// The relative link from `shortcut` to its target, when the two have a path.
fn link_between(shortcut: &Node, store: &Store) -> Option<String> {
    let target_id = match shortcut.shortcut_target.as_deref() {
        None => return None,
        Some(target_id) => target_id,
    };
    let parent = match shortcut.parent_inode {
        None => return None,
        Some(parent) => parent,
    };
    let target = match store.get_by_file_id(target_id).ok().flatten() {
        None => return None,
        Some(target) => target,
    };
    let to = store.path_of(target.inode).ok().flatten();
    let from = store.path_of(parent).ok().flatten();
    return from
        .zip(to)
        .map(|(from, to)| return relative_path(&from, &to));
}

/// Reads up to `size` bytes at `offset`, looping over short reads.
fn read_at(file: &File, offset: u64, size: u32) -> io::Result<Vec<u8>> {
    let wanted = match usize::try_from(size) {
        Err(error) => return Err(io::Error::other(error)),
        Ok(wanted) => wanted,
    };
    let mut buf = vec![0; wanted];
    let mut filled = 0_usize;
    let mut position = offset;
    while let Some(rest) = buf.get_mut(filled..).filter(|rest| return !rest.is_empty()) {
        let count = match file.read_at(rest, position) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
            Ok(0) => break,
            Ok(count) => count,
        };
        let next = u64::try_from(count)
            .ok()
            .and_then(|step| return position.checked_add(step))
            .zip(filled.checked_add(count));
        (position, filled) = match next {
            None => return Err(io::ErrorKind::InvalidInput.into()),
            Some(next) => next,
        };
    }
    buf.truncate(filled);
    return Ok(buf);
}

/// `to` relative to the directory `from` (both as components from the root).
fn relative_path(from: &[String], to: &[String]) -> String {
    let common = from
        .iter()
        .zip(to)
        .take_while(|(from_name, to_name)| return from_name == to_name)
        .count();
    let parts: Vec<&str> = from
        .iter()
        .skip(common)
        .map(|_| return "..")
        .chain(to.iter().skip(common).map(String::as_str))
        .collect();
    if parts.is_empty() {
        return ".".to_owned();
    }
    return parts.join("/");
}

fn reply_empty(reply: ReplyEmpty, result: Result<(), Errno>) {
    match result {
        Err(error) => reply.error(error),
        Ok(()) => reply.ok(),
    }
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

fn store_errno(error: &StateError) -> Errno {
    match error {
        // Like moving to another filesystem: `mv` and file managers copy instead.
        StateError::InTrash => return Errno::EXDEV,
        StateError::NameTaken => return Errno::EEXIST,
        StateError::NewerSchema(_)
        | StateError::NotInitialised
        | StateError::RootMismatch(_)
        | StateError::Sqlite(_) => return internal(error),
        StateError::UnknownNode(_) => return Errno::ENOENT,
    }
}

/// The full blocks of the filesystem in `bytes`.
fn whole_blocks(bytes: u64) -> u64 {
    return bytes.checked_div(u64::from(BLOCK_SIZE)).unwrap_or(0);
}

#[cfg(test)]
mod tests {
    use super::{relative_path, window};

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

    fn components(parts: &[&str]) -> Vec<String> {
        return parts.iter().map(|part| return (*part).to_owned()).collect();
    }

    #[test]
    fn relative_paths() {
        assert_eq!(
            relative_path(&components(&[]), &components(&["Projets"])),
            "Projets"
        );
        assert_eq!(
            relative_path(&components(&["A", "B"]), &components(&["A", "C", "x"])),
            "../C/x"
        );
        assert_eq!(relative_path(&components(&["A"]), &components(&["A"])), ".");
        assert_eq!(
            relative_path(&components(&["A", "B"]), &components(&["A"])),
            ".."
        );
        assert_eq!(relative_path(&components(&["A"]), &components(&[])), "..");
    }

    #[test]
    fn windows_stop_at_the_end() {
        assert_eq!(window(b"abcdef", 0, 3), b"abc");
        assert_eq!(window(b"abcdef", 4, 3), b"ef");
        assert_eq!(window(b"abcdef", 6, 3), b"");
        assert_eq!(window(b"abcdef", u64::MAX, u32::MAX), b"");
    }
}
