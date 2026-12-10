//! The Lokal Drive filesystem. Metadata comes from the store, so browsing never uses the network.
//! Speed comes from the kernel caches: long TTLs, `READDIRPLUS` and `FOPEN_KEEP_CACHE`.

use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::unix::fs::FileExt as _;
use std::path::PathBuf;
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

use crate::reveal::{Change, Known, NewItem, Place, Reveal};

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
            if let Err(e) = result
                && e.kind() != io::ErrorKind::NotFound
            {
                tracing::debug!(?invalidation, "kernel invalidation failed: {e}");
            }
        }
        self.shared.downloads.drop_blobs(&outcome.dropped_blobs);
        if !changes.is_empty() {
            self.shared
                .reveal
                .replay(&changes, &self.shared.mount_point);
        }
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
                Invalidation::Entry { parent, .. } => *parent,
                Invalidation::Inode(inode) => *inode,
            })
            .filter(|folder| self.shared.reveal.knows(*folder))
            .collect();
        folders.sort_unstable();
        folders.dedup();
        let mut added = Vec::new();
        let mut removed = Vec::new();
        for folder in folders {
            let (known, children) = match (
                self.shared.reveal.known(folder),
                self.shared.store().children(folder),
            ) {
                (Some(known), Ok(children)) => (known, children),
                _ => continue,
            };
            let current: HashMap<String, NewItem> = children
                .into_iter()
                .filter_map(|node| self.shared.new_item(node))
                .map(|item| (item.node.local_name.clone().unwrap_or_default(), item))
                .collect();
            for (name, was) in &known {
                if current.get(name).map(|item| item.node.inode) != Some(was.inode) {
                    removed.push((name.clone(), folder, *was));
                }
            }
            for (name, item) in current {
                if known.get(&name).map(|was| was.inode) != Some(item.node.inode) {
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
            let now = self.shared.store().get(known.inode).ok().flatten();
            let to = now
                .and_then(|node| self.shared.visible(node))
                .and_then(|node| self.place(node.local_name?, node.parent_inode?, &mut paths));
            match to {
                None => departures.push(Change::Remove { from, known }),
                Some(to) => {
                    moved.insert(known.inode);
                    departures.push(Change::Move { from, known, to });
                }
            }
        }
        let mut changes = Vec::new();
        for (name, folder, item) in added {
            if moved.contains(&item.node.inode) {
                continue;
            }
            if let Some(to) = self.place(name, folder, &mut paths) {
                changes.push(Change::Create {
                    item: Box::new(item),
                    to,
                });
            }
        }
        changes.extend(departures);
        crate::reveal::order(changes)
    }

    /// `name` in `parent`, with its path from the root of the mount.
    fn place(
        &self,
        name: String,
        parent: Inode,
        paths: &mut HashMap<Inode, Option<PathBuf>>,
    ) -> Option<Place> {
        let folder = paths
            .entry(parent)
            .or_insert_with(|| {
                let path = self.shared.store().path_of(parent).ok()??;
                Some(path.iter().collect::<PathBuf>())
            })
            .clone()?;
        let path = folder.join(&name);
        Some(Place { name, parent, path })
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
        let mount_point = options.mount_point.clone();
        Self {
            handles: Mutex::default(),
            hooks,
            mounted_at: SystemTime::now(),
            next_fh: AtomicU64::new(1),
            options,
            shared: Arc::new(Shared {
                downloads,
                mount_point,
                quota: Mutex::default(),
                reveal: Reveal::default(),
                served: Mutex::default(),
                store,
            }),
        }
    }

    fn attr(&self, node: &Node) -> FileAttr {
        let (modified, created) = self.times(node);
        FileAttr {
            atime: modified,
            blocks: node.size.div_ceil(512),
            crtime: created,
            ctime: modified,
            mtime: modified,
            size: node.size,
            ..self.attr_of(node.inode, node.kind)
        }
    }

    /// The attributes that come from the kind only. The times are those of the mount.
    fn attr_of(&self, inode: Inode, kind: NodeKind) -> FileAttr {
        let (kind, perm, nlink) = match kind {
            NodeKind::Directory => (FileType::Directory, 0o755, 2),
            NodeKind::File => (FileType::RegularFile, 0o644, 1),
            NodeKind::GoogleDoc => (FileType::RegularFile, 0o444, 1),
            NodeKind::Shortcut => (FileType::Symlink, 0o777, 1),
        };
        FileAttr {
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
        }
    }

    /// The visible child `name` of `parent`.
    fn child(&self, name: &OsStr, parent: INodeNo) -> Result<Node, Errno> {
        let name = name.to_str().ok_or(Errno::ENOENT)?;
        if self.shared.reveal.hides(name, parent.0) {
            return Err(Errno::ENOENT);
        }
        self.find(name, parent.0)
    }

    fn do_remove(&self, directory: bool, name: &OsStr, parent: INodeNo) -> Result<(), Errno> {
        self.writable()?;
        let node = self.child(name, parent)?;
        match (directory, node.kind == NodeKind::Directory) {
            (false, true) => return Err(Errno::EISDIR),
            (true, false) => return Err(Errno::ENOTDIR),
            _ => {}
        }
        if directory {
            self.ensure_empty(node.inode)?;
        }
        self.store().delete_local(node.inode).errno()?;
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
            let target_path = store.path_of(newparent.0).eio()?;
            let src_path = store.path_of(src.inode).eio()?;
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
                .errno()?,
            Some(dst) if dst.inode == src.inode => return Ok(()),
            Some(_) if flags.contains(RenameFlags::RENAME_NOREPLACE) => return Err(Errno::EEXIST),
            Some(dst) => match (src.kind, dst.kind) {
                (NodeKind::File, NodeKind::File) => {
                    // Atomic save: the new content becomes a new version of the target.
                    self.prepare_local(false, &src)?;
                    self.store().replace_content(src.inode, dst.inode).errno()?;
                    self.shared.downloads.drop_blobs(&[dst.inode]);
                }
                (NodeKind::Directory, NodeKind::Directory) => {
                    self.replace_entry(&dst, newname, newparent, &src)?;
                }
                (NodeKind::Directory, _) => return Err(Errno::ENOTDIR),
                (_, NodeKind::Directory) => return Err(Errno::EISDIR),
                _ => self.replace_entry(&dst, newname, newparent, &src)?,
            },
        }
        self.local_changed(src.inode);
        Ok(())
    }

    fn do_truncate(&self, fh: Option<FileHandle>, node: &Node, size: u64) -> Result<(), Errno> {
        editable(node)?;
        self.set_length(fh, node, size)?;
        self.store()
            .local_write(node.inode, SystemTime::now(), size)
            .errno()?;
        self.local_changed(node.inode);
        Ok(())
    }

    /// `ENOTEMPTY` when the folder `inode` shows children. A hidden shortcut does not count.
    fn ensure_empty(&self, inode: Inode) -> Result<(), Errno> {
        let children = self.store().children(inode).eio()?;
        if children
            .into_iter()
            .all(|child| self.visible(child).is_none())
        {
            return Ok(());
        }
        Err(Errno::ENOTEMPTY)
    }

    /// Visible children with their directory offsets. An offset comes from the inode of the child.
    /// So a listing that continues after changes does not repeat or skip the unchanged entries.
    fn entries(&self, dir: INodeNo) -> Result<Vec<(u64, Node)>, Errno> {
        let node = self.node(dir)?;
        if node.kind != NodeKind::Directory {
            return Err(Errno::ENOTDIR);
        }
        let parent_ino = node.parent_inode.unwrap_or(ROOT_INODE);
        let parent = self
            .node(INodeNo(parent_ino))
            .unwrap_or_else(|_| node.clone());
        let children = self.store().children(dir.0).eio()?;
        let mut entries = vec![(1, node), (2, parent)];
        entries.extend(
            children
                .into_iter()
                .filter(|c| !self.hidden(c))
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

    /// The visible node `name` in `parent`. The callers apply the reveal rules, each with its
    /// own errno.
    fn find(&self, name: &str, parent: Inode) -> Result<Node, Errno> {
        let found = self.store().lookup(name, parent).eio()?;
        found.and_then(|n| self.visible(n)).ok_or(Errno::ENOENT)
    }

    /// The attributes of an old name, for the replay only: it removes or moves the name.
    fn ghost(&self, name: &OsStr, parent: INodeNo, req: &Request) -> Option<FileAttr> {
        let reveal = &self.shared.reveal;
        if !reveal.is_revealer(req.pid()) {
            return None;
        }
        let known = reveal.ghost(name.to_str()?, parent.0)?;
        let node = self.store().get(known.inode).ok().flatten();
        let attr = match node {
            None => self.attr_of(known.inode, known.kind),
            Some(node) => self.attr(&node),
        };
        Some(attr)
    }

    fn handles(&self) -> MutexGuard<'_, HashMap<u64, Arc<OpenFile>>> {
        self.handles.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn hidden(&self, node: &Node) -> bool {
        let parent = node.parent_inode.unwrap_or(ROOT_INODE);
        let name = node.local_name.as_deref().unwrap_or_default();
        self.shared.reveal.hides(name, parent)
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
            .filter(|(off, _)| *off > 2)
            .map(|(_, node)| (node.local_name.clone().unwrap_or_default(), Known::of(node)))
            .collect();
        self.shared.reveal.listed(names, dir.0);
    }

    /// The entries of `dir` after `offset`. A listing from the start makes the new items
    /// revealable.
    fn listing(&self, dir: INodeNo, offset: u64) -> Result<Vec<(u64, Node)>, Errno> {
        let mut entries = self.entries(dir)?;
        if offset == 0 {
            self.listed(dir, &entries);
        }
        entries.retain(|(off, _)| *off > offset);
        Ok(entries)
    }

    fn local_changed(&self, inode: Inode) {
        self.shared.served().remove(&inode);
        self.hooks.local_change();
    }

    /// A visible node (shortcuts only when their target is in the visible tree).
    fn node(&self, ino: INodeNo) -> Result<Node, Errno> {
        let node = self.store().get(ino.0).eio()?;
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
                                ahead: Mutex::default(),
                                file,
                                node: node.clone(),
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

    fn open_for_write(&self, node: &Node, truncate: bool) -> Result<OpenFile, Errno> {
        editable(node)?;
        // Before the download: its content must stay until the first write makes it local.
        let edit = self.shared.downloads.edit(node.inode);
        self.prepare_local(truncate, node)?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(self.shared.downloads.blob_path(node.inode))
            .errno()?;
        if truncate {
            file.set_len(0).errno()?;
            self.store()
                .local_write(node.inode, SystemTime::now(), 0)
                .errno()?;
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
                .errno()?;
            self.shared.downloads.discard(node.inode).errno()?;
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
        self.store().touch(node.inode).eio()?;
        Ok(())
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
        let total = node.size;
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
        Ok(window(data, offset - start, size).to_vec())
    }

    fn register(&self, file: OpenFile) -> u64 {
        let fh = self.next_fh.fetch_add(1, Ordering::Relaxed);
        self.handles().insert(fh, Arc::new(file));
        fh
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
            reveal.ghost(&text, parent.0).ok_or(Errno::ENOENT)?;
            reveal.gone(&text, parent.0);
            return Ok(());
        }
        self.do_remove(directory, name, parent)?;
        reveal.forget(&text, parent.0);
        Ok(())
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
            self.ensure_empty(dst.inode)?;
        }
        let mut store = self.store();
        store.delete_local(dst.inode).errno()?;
        store.rename_local(src.inode, newname, newparent.0).errno()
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
        let known = reveal.ghost(&name, parent.0).ok_or(Errno::ENOENT)?;
        reveal.gone(&name, parent.0);
        reveal.shown(known, &newname, newparent.0);
        Ok(())
    }

    /// The reply to `mkdir`, `mknod` or `symlink` of the replay: the item exists already.
    fn revealed(&self, kind: FileType, name: &OsStr, parent: INodeNo, reply: ReplyEntry) {
        match self.revealed_node(kind, name, parent) {
            Err(e) => reply.error(e),
            Ok(node) => reply.entry(&self.ttl(&node), &self.attr(&node), fuser::Generation(0)),
        }
    }

    /// The hidden item that the replay creates. Any other name fails: Drive does not change.
    fn revealed_node(&self, kind: FileType, name: &OsStr, parent: INodeNo) -> Result<Node, Errno> {
        let name = name.to_str().ok_or(Errno::ENOENT)?;
        let reveal = &self.shared.reveal;
        if !reveal.hides(name, parent.0) {
            return Err(Errno::EEXIST);
        }
        let node = self.find(name, parent.0)?;
        // The kernel refuses an item of another kind than the system call asked for.
        if self.attr(&node).kind != kind {
            return Err(Errno::EEXIST);
        }
        reveal.shown(Known::of(&node), name, parent.0);
        Ok(node)
    }

    /// Resizes the local copy: through the open handle when there is one.
    fn set_length(&self, fh: Option<FileHandle>, node: &Node, size: u64) -> Result<(), Errno> {
        let handle = fh.and_then(|fh| self.handles().get(&fh.0).cloned());
        if let Some(OpenFile::Writable { file, .. }) = handle.as_deref() {
            return file.set_len(size).errno();
        }
        self.prepare_local(size == 0, node)?;
        OpenOptions::new()
            .write(true)
            .open(self.shared.downloads.blob_path(node.inode))
            .and_then(|f| f.set_len(size))
            .errno()
    }

    /// Asks the daemon to change the pin of `ino`, and answers the request.
    fn set_pin(&self, ino: INodeNo, pin: Pin, reply: ReplyEmpty) {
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

    /// A move to the desktop trash makes the contents local: downloads still running under
    /// `src` must land first, or the trash copies would have no content.
    fn settle_before_trash(&self, newparent: INodeNo, src: &Node) -> Result<(), Errno> {
        let inodes = {
            let store = self.store();
            let into_trash = store
                .get(newparent.0)
                .eio()?
                .is_some_and(|parent| parent.ignored);
            if src.ignored || !into_trash {
                return Ok(());
            }
            store.subtree(src.inode).eio()?
        };
        self.shared.downloads.settle_blocking(&inodes);
        Ok(())
    }

    fn store(&self) -> MutexGuard<'_, Store> {
        self.shared.store()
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
    fn visible(&self, node: Node) -> Option<Node> {
        self.shared.visible(node)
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
                .errno()?;
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(true)
                .open(self.shared.downloads.blob_path(node.inode))
                .errno()?;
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
                self.learn(&node, parent);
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
            Some(OpenFile::Writable { file, .. }) => file.sync_data().errno(),
            _ => Ok(()),
        };
        reply_empty(reply, synced);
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

    fn lookup(&self, req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        if let Some(attr) = self.ghost(name, parent, req) {
            // A ghost lives only for one system call of the replay.
            return reply.entry(&Duration::ZERO, &attr, fuser::Generation(0));
        }
        match self.child(name, parent) {
            Err(e) => reply.error(e),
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
            let name = name.to_str().ok_or(Errno::EINVAL)?;
            self.store()
                .create_local(NodeKind::Directory, name, parent.0)
                .errno()
        });
        match created {
            Err(e) => reply.error(e),
            Ok(node) => {
                reply.entry(&self.ttl(&node), &self.attr(&node), fuser::Generation(0));
                self.learn(&node, parent);
                self.hooks.local_change();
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
            Ok((file, flags)) => reply.opened(FileHandle(self.register(file)), flags),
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
                transfer,
            } => {
                let total = node.size;
                let end = offset.saturating_add(u64::from(size)).min(total);
                // Blocks this FUSE worker only, until the requested range has arrived.
                let wait_and_read = || {
                    transfer
                        .wait_until(end)
                        .and_then(|()| read_at(file, offset, size))
                };
                match Downloads::<R>::downloaded(transfer) {
                    // Far ahead of the download (a seek): fetch that block directly, or wait
                    // for the download when that fails.
                    Some(done) if offset > done.saturating_add(AHEAD_THRESHOLD) => {
                        self.read_ahead(ahead, node, offset, size).or_else(|e| {
                            tracing::debug!("direct read failed, waiting for the download: {e}");
                            wait_and_read()
                        })
                    }
                    _ => wait_and_read(),
                }
            }
            OpenFile::Local(file) | OpenFile::Writable { file, .. } => read_at(file, offset, size),
            OpenFile::Memory(bytes) => Ok(window(bytes, offset, size).to_vec()),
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
        let entries = match self.listing(ino, offset) {
            Err(e) => return reply.error(e),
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
            Err(e) => return reply.error(e),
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
        let node = self.store().get(ino.0);
        match node {
            Ok(Some(node)) if node.kind == NodeKind::Shortcut => {
                match self.shared.link_target(&node) {
                    None => reply.error(Errno::ENOENT),
                    Some(target) => reply.data(target.as_bytes()),
                }
            }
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
            if let Ok(node) = self.child(newname, newparent) {
                self.learn(&node, newparent);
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
                self.store().set_modified(node.inode, time).errno()?;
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
        self.set_pin(ino, pin, reply);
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
        req: &Request,
        parent: INodeNo,
        link_name: &OsStr,
        _target: &std::path::Path,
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
            .errno()
            .and_then(|meta| {
                self.store()
                    .local_write(*inode, SystemTime::now(), meta.len())
                    .errno()
            });
        match (result, u32::try_from(data.len())) {
            (Ok(()), Ok(written)) => reply.written(written),
            (Ok(()), Err(_)) => reply.error(Errno::EOVERFLOW),
            (Err(e), _) => reply.error(e),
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

#[allow(clippy::large_enum_variant)] // handles live behind an Arc, one per open file
enum OpenFile {
    Downloading {
        /// Last block fetched directly from Drive, for reads far ahead of the download.
        ahead: Mutex<Option<(u64, Vec<u8>)>>,
        file: File,
        node: Node,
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

/// A store error that FUSE reports as a failure of the filesystem: `EIO`.
trait OrEio<T> {
    fn eio(self) -> Result<T, Errno>;
}

/// State shared between the filesystem and the change poller.
struct Shared<R> {
    downloads: Arc<Downloads<R>>,
    mount_point: PathBuf,
    quota: Mutex<Option<Quota>>,
    reveal: Reveal,
    /// Content key last served for each inode: reopening identical content keeps the kernel
    /// page cache.
    served: Mutex<HashMap<Inode, String>>,
    store: Arc<Mutex<Store>>,
}

impl<R> Shared<R> {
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

    /// A visible node, with the target of its link when it is a shortcut.
    fn new_item(&self, node: Node) -> Option<NewItem> {
        let link = match node.kind {
            NodeKind::Directory | NodeKind::File | NodeKind::GoogleDoc => None,
            NodeKind::Shortcut => Some(self.link_target(&node)?),
        };
        Some(NewItem { link, node })
    }

    fn served(&self) -> MutexGuard<'_, HashMap<Inode, String>> {
        self.served.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn store(&self) -> MutexGuard<'_, Store> {
        self.store.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A visible node (shortcuts only when their target is in the visible tree).
    fn visible(&self, mut node: Node) -> Option<Node> {
        if node.kind == NodeKind::Shortcut {
            node.size = self.link_target(&node)?.len() as u64;
        }
        Some(node)
    }
}

/// An error as FUSE gives it to the program: `ENOENT`, `EEXIST`, `EXDEV`… or `EIO`.
trait ToErrno<T> {
    fn errno(self) -> Result<T, Errno>;
}

impl<T> OrEio<T> for Result<T, StoreError> {
    fn eio(self) -> Result<T, Errno> {
        self.map_err(|e| internal(&e))
    }
}

impl<T> ToErrno<T> for Result<T, StoreError> {
    fn errno(self) -> Result<T, Errno> {
        self.map_err(|e| store_errno(&e))
    }
}

impl<T> ToErrno<T> for io::Result<T> {
    fn errno(self) -> Result<T, Errno> {
        self.map_err(|e| io_errno(&e))
    }
}

/// Up to `size` bytes of `bytes` at `offset`: empty past the end.
pub(crate) fn window(bytes: &[u8], offset: u64, size: u32) -> &[u8] {
    let start = usize::try_from(offset).map_or(bytes.len(), |o| o.min(bytes.len()));
    let end = start.saturating_add(size as usize).min(bytes.len());
    &bytes[start..end]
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

/// Only a regular file takes a write or a truncation.
fn editable(node: &Node) -> Result<(), Errno> {
    match node.kind {
        NodeKind::Directory => Err(Errno::EISDIR),
        NodeKind::File => Ok(()),
        // Link files describe Google Docs: they are generated, not editable.
        NodeKind::GoogleDoc => Err(Errno::EPERM),
        NodeKind::Shortcut => Err(Errno::ELOOP),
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

fn reply_empty(reply: ReplyEmpty, result: Result<(), Errno>) {
    match result {
        Err(e) => reply.error(e),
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

    #[test]
    fn windows_stop_at_the_end() {
        assert_eq!(window(b"abcdef", 0, 3), b"abc");
        assert_eq!(window(b"abcdef", 4, 3), b"ef");
        assert_eq!(window(b"abcdef", 6, 3), b"");
        assert_eq!(window(b"abcdef", u64::MAX, u32::MAX), b"");
    }
}
