//! The Lokal Drive filesystem. Metadata comes from the store, so browsing never uses the network.
//! Speed comes from the kernel caches: long TTLs, `READDIRPLUS` and `FOPEN_KEEP_CACHE`.

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::HashSet;
use std::ffi::OsStr;
use std::fmt::Display;
use std::fs;
use std::fs::File;
use std::fs::Metadata;
use std::fs::OpenOptions;
use std::io;
use std::os::unix::fs::FileExt as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::Path;
use std::path::PathBuf;
use std::str;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::PoisonError;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;
use std::time::SystemTime;

use fuser::Errno;
use fuser::FileAttr;
use fuser::FileHandle;
use fuser::FileType;
use fuser::Filesystem;
use fuser::FopenFlags;
use fuser::INodeNo;
use fuser::InitFlags;
use fuser::KernelConfig;
use fuser::LockOwner;
use fuser::Notifier;
use fuser::OpenAccMode;
use fuser::OpenFlags;
use fuser::RenameFlags;
use fuser::ReplyAttr;
use fuser::ReplyCreate;
use fuser::ReplyData;
use fuser::ReplyDirectory;
use fuser::ReplyDirectoryPlus;
use fuser::ReplyEmpty;
use fuser::ReplyEntry;
use fuser::ReplyOpen;
use fuser::ReplyStatfs;
use fuser::ReplyWrite;
use fuser::ReplyXattr;
use fuser::Request;
use fuser::TimeOrNow;
use fuser::WriteFlags;
use lokaldrive_core::api::NodeKind;
use lokaldrive_core::api::Quota;
use lokaldrive_core::api::RemoteDrive;
use lokaldrive_core::api::google_doc_content;
use lokaldrive_core::cache::Content;
use lokaldrive_core::cache::Downloads;
use lokaldrive_core::cache::Edit;
use lokaldrive_core::cache::Reader;
use lokaldrive_core::naming;
use lokaldrive_core::naming::LocalName;
use lokaldrive_core::pins::PinError;
use lokaldrive_core::store::ApplyOutcome;
use lokaldrive_core::store::Inode;
use lokaldrive_core::store::Invalidation;
use lokaldrive_core::store::Node;
use lokaldrive_core::store::Pin;
use lokaldrive_core::store::ROOT_INODE;
use lokaldrive_core::store::StateError;
use lokaldrive_core::store::Store;
use lokaldrive_core::store::locked;
use lokaldrive_core::values::ContentKey;
use lokaldrive_exit::OrError as _;
use lokaldrive_exit::OrNone as _;
use lokaldrive_paths::MountPoint;
use nix::unistd::Gid;
use nix::unistd::Pid;
use nix::unistd::Uid;
use tokio::sync::watch;

use crate::reveal;
use crate::reveal::Arrival;
use crate::reveal::Change;
use crate::reveal::Departure;
use crate::reveal::Known;
use crate::reveal::NewItem;
use crate::reveal::Place;
use crate::reveal::Relocation;
use crate::reveal::Reveal;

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

/// What the filesystem asks of the daemon.
pub trait Hooks: Send + Sync + 'static {
    /// Something changed locally: the uploader should run soon.
    fn local_change(&self);
    /// `setfattr -n user.lokaldrive.pin`: same as `lokaldrive pin|unpin|free`.
    ///
    /// # Errors
    /// Fails when the local state or the cache cannot change.
    fn set_pin(
        &self,
        inode: Inode,
        pin: Pin,
    ) -> Result<(), PinError>;
}

#[derive(Debug, Clone)]
pub struct FsOptions {
    /// Where the filesystem is mounted: the daemon shows the new items through this path.
    pub mount_point: MountPoint,
    /// Reported for every file: the mounting user.
    pub owner: Owner,
    /// Thumbnailers may download online-only files up to this size; larger ones are refused,
    /// so browsing a folder of videos does not fetch them all.
    pub thumbnail_max_bytes: Arc<AtomicU64>,
    /// How long the kernel may cache entries and attributes. Safe to keep long: every remote
    /// change is invalidated explicitly.
    pub ttl: Duration,
    /// Local changes allowed (and sent to Drive); otherwise every write fails with `EROFS`.
    pub writable: bool,
}

/// Lets the change poller invalidate kernel caches after the filesystem is mounted.
pub struct Invalidator<R> {
    shared: Arc<Shared<R>>,
}

impl<R: RemoteDrive> Invalidator<R> {
    /// Applies the effects of remote changes: kernel invalidations and cache cleanup.
    /// Do not call it from a FUSE request handler: the kernel can wait on this daemon.
    pub fn apply(
        &self,
        notifier: &Notifier,
        outcome: &ApplyOutcome,
    ) {
        let _pass = self.shared.reveal.pass();
        let changes = self.changes(outcome);
        self.shared.reveal.prepare(&changes);
        for invalidation in &outcome.invalidations {
            let result = match invalidation {
                Invalidation::Entry { name, parent } => notifier.inval_entry(
                    ino_of(*parent),
                    OsStr::new(name.as_str()),
                ),
                Invalidation::Inode(inode) => {
                    self.shared.served().remove(inode);
                    notifier.inval_inode(ino_of(*inode), 0, 0)
                }
            };
            // ENOENT only means the kernel had nothing cached.
            match result {
                Err(error) if error.kind() != io::ErrorKind::NotFound => {
                    tracing::debug!(
                        ?invalidation,
                        "kernel invalidation failed: {error}"
                    );
                }
                Err(_) | Ok(()) => {}
            }
        }
        self.shared.downloads.drop_blobs(&outcome.dropped_blobs);
        if !changes.is_empty() {
            self.shared.reveal.replay(&changes, &self.shared.mount_point);
        }
    }

    /// The last time that a program opened, listed, closed or changed something in the folder. A
    /// scan can list for minutes and open no file.
    #[must_use = "it only reads the time of the last use"]
    pub fn last_use(&self) -> Instant {
        return *self.shared.last_use.borrow();
    }

    /// Call it after the mount, before a change from Drive: the replay then writes only in this
    /// mount. Do not call it from a FUSE request handler.
    pub fn mounted(&self) {
        self.shared.reveal.mounted(&self.shared.mount_point);
    }

    /// Replays a plan without its preparation, as a second plan of the same change does.
    #[cfg(test)]
    pub(crate) fn replay(
        &self,
        changes: &[Change],
    ) {
        let _pass = self.shared.reveal.pass();
        self.shared.reveal.replay(changes, &self.shared.mount_point);
    }

    /// Storage quota reported by `statfs` (`df`).
    pub fn set_quota(
        &self,
        quota: Quota,
    ) {
        *self.shared.quota.lock().unwrap_or_else(PoisonError::into_inner) = Some(quota);
    }

    /// Stops the replay through the mount, and waits for the pass that runs. Call it before
    /// the unmount: the pass keeps the mount busy.
    pub fn stop(&self) {
        self.shared.reveal.stop();
    }

    /// Tells of each new [`Self::last_use`].
    #[cfg(test)]
    pub(crate) fn uses(&self) -> watch::Receiver<Instant> {
        return self.shared.last_use.subscribe();
    }

    /// The changes of names in the folders that the kernel listed: a program may watch them.
    fn changes(
        &self,
        outcome: &ApplyOutcome,
    ) -> Vec<Change> {
        let mut folders: Vec<Inode> = outcome
            .invalidations
            .iter()
            .map(|invalidation| match invalidation {
                Invalidation::Entry { name: _name, parent } => return *parent,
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
                locked(&self.shared.store, |store| {
                    return store.children(folder);
                }),
            ) {
                (Some(known), Ok(children)) => (known, children),
                _ => continue,
            };
            let current: BTreeMap<LocalName, NewItem> = children
                .into_iter()
                .filter_map(|node| return self.shared.new_item(node))
                .filter_map(|item| return item.node.local_name.clone().map(|name| return (name, item)))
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
            let now = locked(&self.shared.store, |store| {
                return store.get(known.inode);
            })
            .ok()
            .flatten();
            let to = now.and_then(|node| return self.shared.visible(node)).and_then(|node| {
                return self.place(
                    node.local_name.or_none()?,
                    node.parent_inode.or_none()?,
                    &mut paths,
                );
            });
            match to {
                None => departures.push(Change::Remove(Departure {
                    from,
                    known,
                })),
                Some(to) => {
                    moved.insert(known.inode);
                    departures.push(Change::Move(Relocation {
                        from,
                        known,
                        to,
                    }));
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
        name: LocalName,
        parent: Inode,
        paths: &mut HashMap<Inode, Option<PathBuf>>,
    ) -> Option<Place> {
        let folder = paths
            .entry(parent)
            .or_insert_with(|| {
                let path = locked(&self.shared.store, |store| {
                    return store.path_of(parent);
                })
                .ok()
                .flatten()
                .or_none()?;
                return Some(path.iter().map(LocalName::as_str).collect::<PathBuf>());
            })
            .clone()
            .or_none()?;
        let path = folder.join(name.as_str());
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
    handles: Mutex<HashMap<FileHandle, Arc<OpenFile>>>,
    hooks: Arc<dyn Hooks>,
    /// Times shown for the root, which has none on Drive.
    mounted_at: SystemTime,
    next_fh: AtomicU64,
    options: FsOptions,
    shared: Arc<Shared<R>>,
}

impl<R: RemoteDrive> LokalFs<R> {
    #[must_use = "it invalidates nothing: the returned value does"]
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
                last_use: watch::Sender::new(Instant::now()),
                mount_point,
                quota: Mutex::default(),
                reveal: Reveal::default(),
                served: Mutex::default(),
                store,
            }),
        };
    }

    fn attr(
        &self,
        node: &Node,
    ) -> FileAttr {
        let Times { created, modified } = self.times(node);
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
    const fn attr_of(
        &self,
        inode: Inode,
        kind: NodeKind,
    ) -> FileAttr {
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
            gid: self.options.owner.gid.as_raw(),
            ino: ino_of(inode),
            kind,
            mtime: self.mounted_at,
            nlink,
            perm,
            rdev: 0,
            size: 0,
            uid: self.options.owner.uid.as_raw(),
        };
    }

    /// `fstat`, or the attributes of a path.
    fn attributes(
        &self,
        ino: INodeNo,
    ) -> Result<Attributes, Errno> {
        match self.detached(ino) {
            None => {}
            Some(copy) => {
                return self.detached_attr(&copy).map(|attr| {
                    return Attributes {
                        attr,
                        ttl: self.options.ttl,
                    };
                });
            }
        }
        let node = self.node(ino).or_error()?;
        return Ok(Attributes {
            attr: self.attr(&node),
            ttl: self.ttl(&node),
        });
    }

    /// The visible child `name` of `parent`.
    fn child(
        &self,
        name: &OsStr,
        parent: INodeNo,
    ) -> Result<Node, Errno> {
        let name = local_name(name).ok_or(Errno::ENOENT).or_error()?;
        if self.shared.reveal.hides(&name, inode_of(parent)) {
            return Err(Errno::ENOENT);
        }
        return self.find(&name, inode_of(parent));
    }

    /// Makes an empty file, in the store and on the disk.
    fn create_file(
        &self,
        name: &OsStr,
        parent: INodeNo,
    ) -> Result<CreatedFile, Errno> {
        self.writable().or_error()?;
        let name = local_name(name).ok_or(Errno::EINVAL).or_error()?;
        let node = locked(&self.shared.store, |store| {
            return store.create_local(NodeKind::File, &name, inode_of(parent));
        })
        .errno()
        .or_error()?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(self.shared.downloads.blob_path(node.inode))
            .errno()
            .or_error()?;
        return Ok(CreatedFile { file, node });
    }

    fn create_folder(
        &self,
        name: &OsStr,
        parent: INodeNo,
    ) -> Result<Node, Errno> {
        self.writable().or_error()?;
        let name = local_name(name).ok_or(Errno::EINVAL).or_error()?;
        return locked(&self.shared.store, |store| {
            return store.create_local(
                NodeKind::Directory,
                &name,
                inode_of(parent),
            );
        })
        .errno();
    }

    /// The open copies of `inode` have no name any more. The caller holds the store, so that a
    /// write sees the deletion and this mark together.
    fn detach(
        &self,
        inode: Inode,
    ) {
        for copy in self.handles().values().filter_map(|file| return file.writable()) {
            copy.detach_from(inode);
        }
    }

    /// The open copy of a deleted file: only its descriptors still reach it.
    fn detached(
        &self,
        ino: INodeNo,
    ) -> Option<Arc<LocalCopy>> {
        return self.handles().values().find_map(|file| {
            return file
                .writable()
                .filter(|copy| return copy.inode == inode_of(ino) && copy.is_detached())
                .cloned();
        });
    }

    fn detached_attr(
        &self,
        copy: &LocalCopy,
    ) -> Result<FileAttr, Errno> {
        let meta = copy.file.metadata().errno().or_error()?;
        let modified = meta.modified().errno().or_error()?;
        return Ok(FileAttr {
            atime: modified,
            blocks: meta.len().div_ceil(512),
            ctime: modified,
            mtime: modified,
            nlink: 0,
            size: meta.len(),
            ..self.attr_of(copy.inode, NodeKind::File)
        });
    }

    fn do_remove(
        &self,
        directory: bool,
        name: &OsStr,
        parent: INodeNo,
    ) -> Result<(), Errno> {
        self.writable().or_error()?;
        let node = self.child(name, parent).or_error()?;
        match (
            directory,
            node.kind == NodeKind::Directory,
        ) {
            (false, true) => return Err(Errno::EISDIR),
            (true, false) => return Err(Errno::ENOTDIR),
            _ => {}
        }
        if directory {
            self.ensure_empty(node.inode).or_error()?;
        }
        locked(&self.shared.store, |store| {
            return store.delete_local(node.inode).inspect(|_| self.detach(node.inode));
        })
        .errno()
        .or_error()?;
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
        self.writable().or_error()?;
        if flags.contains(RenameFlags::RENAME_EXCHANGE) || flags.contains(RenameFlags::RENAME_WHITEOUT) {
            return Err(Errno::EINVAL);
        }
        let src = self.child(name, parent).or_error()?;
        let new_local = local_name(newname).ok_or(Errno::EINVAL).or_error()?;
        if src.kind == NodeKind::Directory {
            // A folder cannot move inside itself.
            let inside = locked(&self.shared.store, |store| {
                return is_inside(inode_of(newparent), src.inode, store);
            })
            .or_error()?;
            if inside {
                return Err(Errno::EINVAL);
            }
        }
        self.settle_before_trash(newparent, &src).or_error()?;
        let to_backup = src.kind == NodeKind::File && naming::is_ignored(&new_local);
        if to_backup {
            // The copy stays here when a new file takes its place on Drive.
            self.prepare_local(false, &src).or_error()?;
        }
        let dst = match self.child(newname, newparent) {
            Err(Errno::ENOENT) => None,
            Err(error) => return Err(error),
            Ok(dst) => Some(dst),
        };
        match dst {
            None => {
                locked(&self.shared.store, |store| {
                    return store.rename_local(
                        src.inode,
                        &new_local,
                        inode_of(newparent),
                    );
                })
                .errno()
                .or_error()?;
            }
            Some(dst) if dst.inode == src.inode => return Ok(()),
            Some(_) if flags.contains(RenameFlags::RENAME_NOREPLACE) => return Err(Errno::EEXIST),
            // The old backup copy goes away. Its Drive file is not that of `src`.
            Some(dst) if to_backup && dst.kind == NodeKind::File => {
                self.replace_entry(&dst, &new_local, newparent, &src).or_error()?;
            }
            Some(dst) => self.replace(&dst, &new_local, newparent, &src).or_error()?,
        }
        self.local_changed(src.inode);
        return Ok(());
    }

    fn do_truncate(
        &self,
        fh: Option<FileHandle>,
        node: &Node,
        size: u64,
    ) -> Result<(), Errno> {
        editable(node).or_error()?;
        self.set_length(fh, node, size).or_error()?;
        locked(&self.shared.store, |store| {
            return store.local_write(node.inode, SystemTime::now(), size);
        })
        .errno()
        .or_error()?;
        self.local_changed(node.inode);
        return Ok(());
    }

    /// `ENOTEMPTY` when the folder `inode` shows children. A hidden shortcut does not count.
    fn ensure_empty(
        &self,
        inode: Inode,
    ) -> Result<(), Errno> {
        let children = locked(&self.shared.store, |store| {
            return store.children(inode);
        })
        .eio()
        .or_error()?;
        if children.into_iter().all(|child| return self.visible(child).is_none()) {
            return Ok(());
        }
        return Err(Errno::ENOTEMPTY);
    }

    /// Visible children with their directory offsets. An offset comes from the inode of the child.
    /// So a listing that continues after changes does not repeat or skip the unchanged entries.
    fn entries(
        &self,
        dir: INodeNo,
    ) -> Result<Vec<DirEntry>, Errno> {
        let node = self.node(dir).or_error()?;
        if node.kind != NodeKind::Directory {
            return Err(Errno::ENOTDIR);
        }
        let parent_ino = node.parent_inode.unwrap_or(ROOT_INODE);
        let parent = self.node(ino_of(parent_ino)).unwrap_or_else(|_| return node.clone());
        let children = locked(&self.shared.store, |store| {
            return store.children(inode_of(dir));
        })
        .eio()
        .or_error()?;
        let mut entries = vec![
            DirEntry { node, offset: 1 },
            DirEntry {
                node: parent,
                offset: 2,
            },
        ];
        for child in children
            .into_iter()
            .filter(|child| return !self.hidden(child))
            .filter_map(|child| return self.visible(child))
        {
            match child.inode.get().checked_add(2) {
                None => return Err(Errno::EOVERFLOW),
                Some(offset) => entries.push(DirEntry { node: child, offset }),
            }
        }
        return Ok(entries);
    }

    /// The visible node `name` in `parent`. The callers apply the reveal rules, each with its
    /// own errno.
    fn find(
        &self,
        name: &LocalName,
        parent: Inode,
    ) -> Result<Node, Errno> {
        let found = locked(&self.shared.store, |store| {
            return store.lookup(name, parent);
        })
        .eio()
        .or_error()?;
        return found.and_then(|n| return self.visible(n)).ok_or(Errno::ENOENT);
    }

    /// The attributes of an old name, for the replay only: it removes or moves the name.
    fn ghost(
        &self,
        name: &OsStr,
        parent: INodeNo,
        req: &Request,
    ) -> Option<FileAttr> {
        let reveal = &self.shared.reveal;
        if !reveal.is_revealer(caller(req)) {
            return None;
        }
        let known = reveal
            .ghost(
                &local_name(name).or_none()?,
                inode_of(parent),
            )
            .or_none()?;
        let node = locked(&self.shared.store, |store| {
            return store.get(known.inode);
        })
        .ok()
        .flatten();
        let attr = match node {
            None => self.attr_of(known.inode, known.kind),
            Some(node) => self.attr(&node),
        };
        return Some(attr);
    }

    /// The open file `fh`. The lock of the table ends here, before any work on the file.
    fn handle(
        &self,
        fh: FileHandle,
    ) -> Option<Arc<OpenFile>> {
        return self.handles().get(&fh).cloned();
    }

    fn handles(&self) -> MutexGuard<'_, HashMap<FileHandle, Arc<OpenFile>>> {
        return self.handles.lock().unwrap_or_else(PoisonError::into_inner);
    }

    fn hidden(
        &self,
        node: &Node,
    ) -> bool {
        let parent = node.parent_inode.unwrap_or(ROOT_INODE);
        return node
            .local_name
            .as_ref()
            .is_some_and(|name| return self.shared.reveal.hides(name, parent));
    }

    /// The kernel knows `node` in `parent`.
    fn learn(
        &self,
        node: &Node,
        parent: INodeNo,
    ) {
        match &node.local_name {
            None => {}
            Some(name) => self.shared.reveal.learn(Known::of(node), name, inode_of(parent)),
        }
    }

    /// The kernel listed `dir`: the new items of `dir` can be revealed from now on.
    fn listed(
        &self,
        dir: INodeNo,
        entries: &[DirEntry],
    ) {
        if !self.options.writable {
            return;
        }
        let names = entries
            .iter()
            .filter(|entry| return entry.offset > 2)
            .filter_map(|entry| {
                let name = entry.node.local_name.clone().or_none()?;
                return Some((name, Known::of(&entry.node)));
            })
            .collect();
        self.shared.reveal.listed(names, inode_of(dir));
    }

    /// The entries of `dir` after `offset`. A listing from the start makes the new items
    /// revealable.
    fn listing(
        &self,
        dir: INodeNo,
        offset: u64,
    ) -> Result<Vec<DirEntry>, Errno> {
        self.shared.used();
        let mut entries = self.entries(dir).or_error()?;
        if offset == 0 {
            self.listed(dir, &entries);
        }
        entries.retain(|entry| return entry.offset > offset);
        return Ok(entries);
    }

    fn local_change(&self) {
        self.shared.used();
        self.hooks.local_change();
    }

    fn local_changed(
        &self,
        inode: Inode,
    ) {
        self.shared.served().remove(&inode);
        self.local_change();
    }

    /// A visible node (shortcuts only when their target is in the visible tree).
    fn node(
        &self,
        ino: INodeNo,
    ) -> Result<Node, Errno> {
        let node = locked(&self.shared.store, |store| {
            return store.get(inode_of(ino));
        })
        .eio()
        .or_error()?;
        return node.and_then(|n| return self.visible(n)).ok_or(Errno::ENOENT);
    }

    fn open_content(
        &self,
        node: &Node,
    ) -> Result<Opened, Errno> {
        match node.kind {
            NodeKind::Directory => return Err(Errno::EISDIR),
            NodeKind::File => return self.open_file(node),
            NodeKind::GoogleDoc => {
                return Ok(Opened {
                    file: OpenFile::Memory(google_doc_content(&node.file_id)),
                    flags: FopenFlags::FOPEN_KEEP_CACHE,
                });
            }
            // The kernel resolves symlinks itself and never opens them.
            NodeKind::Shortcut => return Err(Errno::ELOOP),
        }
    }

    /// The content of a file: the local copy, or the download that starts now.
    fn open_file(
        &self,
        node: &Node,
    ) -> Result<Opened, Errno> {
        let key = node.content_key();
        match self.shared.downloads.open(node) {
            Ok(Content::Local(file)) => {
                let unchanged = self.shared.served().insert(node.inode, key.clone()) == Some(key);
                return Ok(Opened {
                    file: OpenFile::Local(file),
                    flags: cache_flags(unchanged),
                });
            }
            Ok(Content::Downloading { file, transfer }) => {
                self.shared.served().remove(&node.inode);
                return Ok(Opened {
                    file: OpenFile::Downloading(Box::new(Download {
                        ahead: Mutex::default(),
                        file,
                        node: node.clone(),
                        transfer,
                    })),
                    flags: FopenFlags::empty(),
                });
            }
            Err(error) => {
                tracing::warn!(
                    file = node.name.as_str(),
                    "cannot open: {error}"
                );
                return Err(Errno::EIO);
            }
        }
    }

    fn open_for_write(
        &self,
        node: &Node,
        truncate: bool,
    ) -> Result<OpenFile, Errno> {
        editable(node).or_error()?;
        // Before the download: its content must stay until the first write makes it local.
        let edit = self.shared.downloads.edit(node.inode);
        self.prepare_local(truncate, node).or_error()?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(self.shared.downloads.blob_path(node.inode))
            .errno()
            .or_error()?;
        if truncate {
            file.set_len(0).errno().or_error()?;
            locked(&self.shared.store, |store| {
                return store.local_write(node.inode, SystemTime::now(), 0);
            })
            .errno()
            .or_error()?;
        }
        self.shared.served().remove(&node.inode);
        return Ok(OpenFile::Writable(Arc::new(
            LocalCopy {
                _edit: edit,
                detached: AtomicBool::new(false),
                file,
                inode: node.inode,
            },
        )));
    }

    /// Opens the item for the process `pid`. An indexer does not start a download, and a
    /// thumbnailer starts one only for a small file.
    fn open_to_read(
        &self,
        ino: INodeNo,
        pid: Pid,
    ) -> Result<Opened, Errno> {
        let node = self.node(ino).or_error()?;
        let remote_only = node.kind == NodeKind::File && !node.is_cached() && !node.has_local_content();
        if remote_only {
            let refused = match background_reader(pid) {
                Some(BackgroundReader::Indexer) => true,
                Some(BackgroundReader::Thumbnailer) => {
                    node.size > self.options.thumbnail_max_bytes.load(Ordering::Relaxed)
                }
                None => false,
            };
            if refused {
                tracing::debug!(
                    file = node.name.as_str(),
                    "not downloaded for a background reader"
                );
                return Err(Errno::EACCES);
            }
        }
        return self.open_content(&node);
    }

    /// Makes the local copy of `node` the one to write: download it first, unless its content
    /// is about to be discarded (truncation to zero).
    fn prepare_local(
        &self,
        discard: bool,
        node: &Node,
    ) -> Result<(), Errno> {
        if node.has_local_content() {
            return Ok(());
        }
        if discard {
            // Local work first, so that no new download starts for it; then the empty
            // content, which a download still running never replaces.
            locked(&self.shared.store, |store| {
                return store.local_write(node.inode, SystemTime::now(), 0);
            })
            .errno()
            .or_error()?;
            self.shared.downloads.discard(node.inode).errno().or_error()?;
            return Ok(());
        }
        self.shared
            .downloads
            .ensure_cached_blocking(node)
            .map_err(|error| {
                tracing::warn!(
                    file = node.name.as_str(),
                    "cannot fetch before writing: {error}"
                );
                return Errno::EIO;
            })
            .or_error()?;
        // Most recently used: the eviction will not pick it while it is being edited.
        locked(&self.shared.store, |store| {
            return store.touch(node.inode);
        })
        .eio()
        .or_error()?;
        return Ok(());
    }

    /// Serves a read from a block that comes directly from Drive, and keeps the block.
    /// The kernel reads a seek position in successive requests: the next reads use the same block.
    fn read_ahead(
        &self,
        ahead: &Mutex<Option<Block>>,
        node: &Node,
        offset: u64,
        size: u32,
    ) -> io::Result<Vec<u8>> {
        // Locked during the download: a second read of the same place then finds the block.
        let mut block = ahead.lock().unwrap_or_else(PoisonError::into_inner);
        let kept = match block.take() {
            Some(kept) if kept.covers(offset, size, node.size) => kept,
            _ => {
                let len = AHEAD_BLOCK.max(u64::from(size)).min(node.size.saturating_sub(offset));
                let data = self
                    .shared
                    .downloads
                    .read_range_blocking(len, node, offset)
                    .or_error()?;
                Block { data, start: offset }
            }
        };
        let position = match offset.checked_sub(kept.start) {
            None => return Err(io::ErrorKind::InvalidInput.into()),
            Some(position) => position,
        };
        let bytes = window(&kept.data, position, size).to_vec();
        *block = Some(kept);
        drop(block);
        return Ok(bytes);
    }

    /// Serves a read from a file whose download goes on.
    fn read_downloading(
        &self,
        download: &Download,
        offset: u64,
        size: u32,
    ) -> io::Result<Vec<u8>> {
        let total = download.node.size;
        let end = offset.saturating_add(u64::from(size)).min(total);
        // Blocks this FUSE worker only, until the requested range has arrived.
        let wait_and_read = || {
            download.transfer.wait_until(end).or_error()?;
            return read_at(&download.file, offset, size);
        };
        match Downloads::<R>::downloaded(&download.transfer) {
            // Far ahead of the download (a seek): fetch that block directly, or wait for the
            // download when that fails.
            Some(done) if offset > done.saturating_add(AHEAD_THRESHOLD) => {
                return self
                    .read_ahead(
                        &download.ahead,
                        &download.node,
                        offset,
                        size,
                    )
                    .or_else(|error| {
                        tracing::debug!("direct read failed, waiting for the download: {error}");
                        return wait_and_read();
                    });
            }
            _ => return wait_and_read(),
        }
    }

    /// The target of the shortcut `ino`, as the text of a symlink.
    fn read_link(
        &self,
        ino: INodeNo,
    ) -> Result<String, Errno> {
        let node = locked(&self.shared.store, |store| {
            return store.get(inode_of(ino));
        })
        .eio()
        .or_error()?
        .ok_or(Errno::ENOENT)
        .or_error()?;
        if node.kind != NodeKind::Shortcut {
            return Err(Errno::EINVAL);
        }
        return self.shared.link_target(&node).ok_or(Errno::ENOENT);
    }

    /// Records a write in the store. A deleted file has nothing to send.
    fn record_write(
        &self,
        copy: &LocalCopy,
    ) -> Result<(), Errno> {
        return locked(&self.shared.store, |store| {
            if copy.is_detached() {
                return Ok(());
            }
            // Under the lock: the kernel sends the parts of an `O_DIRECT` write in parallel, and
            // the last one to record must see the full size.
            let size = copy.file.metadata().errno().or_error()?.len();
            return store.local_write(copy.inode, SystemTime::now(), size).errno();
        });
    }

    fn register(
        &self,
        file: OpenFile,
    ) -> FileHandle {
        let fh = FileHandle(self.next_fh.fetch_add(1, Ordering::Relaxed));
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
        let text = LocalName::new(name.to_string_lossy());
        // The replay of a removal on Drive never changes Drive.
        if reveal.is_revealer(caller(req)) {
            reveal.ghost(&text, inode_of(parent)).ok_or(Errno::ENOENT).or_error()?;
            reveal.gone(&text, inode_of(parent));
            return Ok(());
        }
        self.do_remove(directory, name, parent).or_error()?;
        reveal.forget(&text, inode_of(parent));
        return Ok(());
    }

    /// Puts `src` in the place of `dst`, as `rename` does: a file over a file, a folder over a
    /// folder.
    fn replace(
        &self,
        dst: &Node,
        newname: &LocalName,
        newparent: INodeNo,
        src: &Node,
    ) -> Result<(), Errno> {
        match (src.kind, dst.kind) {
            (NodeKind::File, NodeKind::File) => {
                // Atomic save: the new content becomes a new version of the target.
                self.prepare_local(false, src).or_error()?;
                locked(&self.shared.store, |store| {
                    return store
                        .replace_content(src.inode, dst.inode)
                        .inspect(|()| self.detach(dst.inode));
                })
                .errno()
                .or_error()?;
                self.shared.downloads.drop_blobs(&[dst.inode]);
                return Ok(());
            }
            (NodeKind::Directory, NodeKind::Directory) => {
                return self.replace_entry(dst, newname, newparent, src);
            }
            (NodeKind::Directory, _) => return Err(Errno::ENOTDIR),
            (_, NodeKind::Directory) => return Err(Errno::EISDIR),
            _ => return self.replace_entry(dst, newname, newparent, src),
        }
    }

    /// Moves `src` over `dst`, which goes away first. A folder replaces only an empty folder.
    fn replace_entry(
        &self,
        dst: &Node,
        newname: &LocalName,
        newparent: INodeNo,
        src: &Node,
    ) -> Result<(), Errno> {
        if dst.kind == NodeKind::Directory {
            self.ensure_empty(dst.inode).or_error()?;
        }
        locked(&self.shared.store, |store| {
            return store
                .replace_local(
                    newname,
                    inode_of(newparent),
                    src.inode,
                    dst.inode,
                )
                .inspect(|()| self.detach(dst.inode));
        })
        .errno()
        .or_error()?;
        self.shared.downloads.drop_blobs(&[dst.inode]);
        return Ok(());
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
        let name = LocalName::new(name.to_string_lossy());
        let newname = LocalName::new(newname.to_string_lossy());
        if !reveal.hides(&newname, inode_of(newparent)) {
            return Err(Errno::EEXIST);
        }
        let known = reveal.ghost(&name, inode_of(parent)).ok_or(Errno::ENOENT).or_error()?;
        reveal.gone(&name, inode_of(parent));
        reveal.shown(known, &newname, inode_of(newparent));
        return Ok(());
    }

    /// The reply to `mkdir`, `mknod` or `symlink` of the replay: the item exists already.
    fn revealed(
        &self,
        kind: FileType,
        name: &OsStr,
        parent: INodeNo,
        reply: ReplyEntry,
    ) {
        match self.revealed_node(kind, name, parent) {
            Err(error) => reply.error(error),
            Ok(node) => reply.entry(
                &self.ttl(&node),
                &self.attr(&node),
                fuser::Generation(0),
            ),
        }
    }

    /// The hidden item that the replay creates. Any other name fails: Drive does not change.
    fn revealed_node(
        &self,
        kind: FileType,
        name: &OsStr,
        parent: INodeNo,
    ) -> Result<Node, Errno> {
        let name = local_name(name).ok_or(Errno::ENOENT).or_error()?;
        let reveal = &self.shared.reveal;
        if !reveal.hides(&name, inode_of(parent)) {
            return Err(Errno::EEXIST);
        }
        let node = self.find(&name, inode_of(parent)).or_error()?;
        // The kernel refuses an item of another kind than the system call asked for.
        if self.attr(&node).kind != kind {
            return Err(Errno::EEXIST);
        }
        reveal.shown(
            Known::of(&node),
            &name,
            inode_of(parent),
        );
        return Ok(node);
    }

    /// Changes the size and the time of the last change, and gives the item after that.
    fn set_attributes(
        &self,
        fh: Option<FileHandle>,
        ino: INodeNo,
        mtime: Option<TimeOrNow>,
        size: Option<u64>,
    ) -> Result<Attributes, Errno> {
        match self.detached(ino) {
            None => {}
            Some(copy) => {
                copy.set_attributes(mtime, size).errno().or_error()?;
                return self.attributes(ino);
            }
        }
        let node = self.node(ino).or_error()?;
        match size {
            None => {}
            Some(size) => {
                self.writable().or_error()?;
                self.do_truncate(fh, &node, size).or_error()?;
            }
        }
        match mtime {
            None => {}
            Some(mtime) => {
                self.writable().or_error()?;
                locked(&self.shared.store, |store| {
                    return store.set_modified(node.inode, moment(mtime));
                })
                .errno()
                .or_error()?;
            }
        }
        return self.attributes(ino);
    }

    /// Resizes the local copy: through the open handle when there is one.
    fn set_length(
        &self,
        fh: Option<FileHandle>,
        node: &Node,
        size: u64,
    ) -> Result<(), Errno> {
        let handle = fh.and_then(|fh| return self.handle(fh));
        match handle.as_deref() {
            None | Some(OpenFile::Downloading(_) | OpenFile::Local(_) | OpenFile::Memory(_)) => {}
            Some(OpenFile::Writable(copy)) => return copy.file.set_len(size).errno(),
        }
        self.prepare_local(size == 0, node).or_error()?;
        return OpenOptions::new()
            .write(true)
            .open(self.shared.downloads.blob_path(node.inode))
            .and_then(|file| return file.set_len(size))
            .errno();
    }

    /// Asks the daemon to change the pin of `ino`, and answers the request.
    fn set_pin(
        &self,
        ino: INodeNo,
        pin: Pin,
        reply: ReplyEmpty,
    ) {
        match self.node(ino).map(|node| return self.hooks.set_pin(node.inode, pin)) {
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
    fn settle_before_trash(
        &self,
        newparent: INodeNo,
        src: &Node,
    ) -> Result<(), Errno> {
        let inodes = locked(&self.shared.store, |store| {
            return entering_trash(inode_of(newparent), src, store);
        })
        .or_error()?;
        if !inodes.is_empty() {
            self.shared.downloads.settle_blocking(&inodes);
        }
        return Ok(());
    }

    /// Puts the content on the disk, then the row that tells the uploader to send it.
    fn sync(
        &self,
        copy: &LocalCopy,
    ) -> Result<(), Errno> {
        copy.file.sync_data().errno().or_error()?;
        if copy.is_detached() {
            return Ok(());
        }
        return locked(&self.shared.store, |store| {
            return store.sync();
        })
        .errno();
    }

    /// Modification and creation times; the root's are the mount time.
    fn times(
        &self,
        node: &Node,
    ) -> Times {
        if node.inode == ROOT_INODE {
            return Times {
                created: self.mounted_at,
                modified: self.mounted_at,
            };
        }
        return Times {
            created: node.created,
            modified: node.modified,
        };
    }

    /// Shortcuts follow their target around: keep them only briefly in the kernel cache.
    fn ttl(
        &self,
        node: &Node,
    ) -> Duration {
        if node.kind == NodeKind::Shortcut {
            return SHORTCUT_TTL.min(self.options.ttl);
        }
        return self.options.ttl;
    }

    /// Filters out shortcuts whose target is not reachable; a visible shortcut's size is the
    /// length of its link, as for any symlink.
    fn visible(
        &self,
        node: Node,
    ) -> Option<Node> {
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
        _mode: fuser::Mode,
        _umask: fuser::Mode,
        _flags: OpenFlags,
        _kill_suid_gid: bool,
        _owner: fuser::Owner,
        _security_contexts: &[fuser::SecurityContext<'_>],
        reply: ReplyCreate,
    ) {
        let created = self.create_file(name, parent);
        match created {
            Err(error) => reply.error(error),
            Ok(CreatedFile { file, node }) => {
                let attr = self.attr(&node);
                let fh = self.register(OpenFile::Writable(Arc::new(
                    LocalCopy {
                        _edit: self.shared.downloads.edit(node.inode),
                        detached: AtomicBool::new(false),
                        file,
                        inode: node.inode,
                    },
                )));
                reply.created(
                    &self.ttl(&node),
                    &attr,
                    fuser::Generation(0),
                    fh,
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
        let synced = match handle.as_deref().and_then(OpenFile::writable) {
            None => Ok(()),
            Some(copy) => self.sync(copy),
        };
        reply_empty(reply, synced);
    }

    /// A program that saves with a rename syncs the folder after it.
    fn fsyncdir(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _fh: FileHandle,
        _datasync: bool,
        reply: ReplyEmpty,
    ) {
        reply_empty(
            reply,
            locked(&self.shared.store, |store| {
                return store.sync();
            })
            .errno(),
        );
    }

    fn getattr(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: Option<FileHandle>,
        reply: ReplyAttr,
    ) {
        match self.attributes(ino) {
            Err(error) => reply.error(error),
            Ok(Attributes { attr, ttl }) => reply.attr(&ttl, &attr),
        }
    }

    fn getxattr(
        &self,
        _req: &Request,
        ino: INodeNo,
        name: &OsStr,
        size: u32,
        reply: ReplyXattr,
    ) {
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

    fn init(
        &mut self,
        _req: &Request,
        config: &mut KernelConfig,
    ) -> io::Result<()> {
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
                    tracing::debug!(
                        ?refused,
                        "kernel capability unavailable"
                    );
                }
                Ok(()) => {}
            }
        }
        // The error is the nearest size that the kernel accepts.
        let readahead = config
            .set_max_readahead(MAX_IO_BYTES)
            .or_else(|max| return config.set_max_readahead(max));
        match readahead {
            Err(refused) => {
                tracing::debug!(
                    refused,
                    "the kernel keeps its readahead size"
                );
            }
            Ok(_) => {}
        }
        // The error is the nearest size that the kernel accepts.
        let write = config
            .set_max_write(MAX_IO_BYTES)
            .or_else(|max| return config.set_max_write(max));
        match write {
            Err(refused) => {
                tracing::debug!(
                    refused,
                    "the kernel keeps its write size"
                );
            }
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

    fn listxattr(
        &self,
        _req: &Request,
        ino: INodeNo,
        size: u32,
        reply: ReplyXattr,
    ) {
        match self.node(ino) {
            Err(error) => return reply.error(error),
            Ok(_) => {}
        }
        let names = format!("{XATTR_PIN}\0{XATTR_STATE}\0");
        reply_xattr(reply, size, names.as_bytes());
    }

    fn lookup(
        &self,
        req: &Request,
        parent: INodeNo,
        name: &OsStr,
        reply: ReplyEntry,
    ) {
        match self.ghost(name, parent, req) {
            None => {}
            Some(attr) => {
                // A ghost lives only for one system call of the replay.
                return reply.entry(
                    &Duration::ZERO,
                    &attr,
                    fuser::Generation(0),
                );
            }
        }
        match self.child(name, parent) {
            Err(error) => reply.error(error),
            Ok(node) => {
                self.learn(&node, parent);
                reply.entry(
                    &self.ttl(&node),
                    &self.attr(&node),
                    fuser::Generation(0),
                );
            }
        }
    }

    fn mkdir(
        &self,
        req: &Request,
        parent: INodeNo,
        name: &OsStr,
        _mode: fuser::Mode,
        _umask: fuser::Mode,
        _owner: fuser::Owner,
        _security_contexts: &[fuser::SecurityContext<'_>],
        reply: ReplyEntry,
    ) {
        if self.shared.reveal.is_revealer(caller(req)) {
            return self.revealed(FileType::Directory, name, parent, reply);
        }
        let created = self.create_folder(name, parent);
        match created {
            Err(error) => reply.error(error),
            Ok(node) => {
                reply.entry(
                    &self.ttl(&node),
                    &self.attr(&node),
                    fuser::Generation(0),
                );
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
        _kind: FileType,
        _mode: fuser::Mode,
        _umask: fuser::Mode,
        _rdev: u32,
        _owner: fuser::Owner,
        _security_contexts: &[fuser::SecurityContext<'_>],
        reply: ReplyEntry,
    ) {
        if self.shared.reveal.is_revealer(caller(req)) {
            return self.revealed(
                FileType::RegularFile,
                name,
                parent,
                reply,
            );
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
        if matches!(flags.acc_mode(), OpenAccMode::O_RDONLY) {
            let opened = self.open_to_read(ino, caller(req));
            match opened {
                Err(error) => reply.error(error),
                Ok(Opened { file, flags: cache }) => {
                    reply.opened(self.register(file), cache);
                }
            }
            return;
        }
        let opened = self
            .writable()
            .and_then(|()| return self.node(ino))
            .and_then(|node| return self.open_for_write(&node, flags.0 & O_TRUNC != 0));
        match opened {
            Err(error) => reply.error(error),
            Ok(file) => reply.opened(self.register(file), FopenFlags::empty()),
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
            OpenFile::Downloading(download) => self.read_downloading(download, offset, size),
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
        for entry in &entries {
            let DirEntry { node, offset: next } = entry;
            let kind = self.attr(node).kind;
            if reply.add(
                ino_of(node.inode),
                *next,
                kind,
                entry.name(),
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
        for entry in &entries {
            let DirEntry { node, offset: next } = entry;
            let attr = self.attr(node);
            if reply.add(
                *next,
                entry.name(),
                &self.ttl(node),
                &attr,
                fuser::Generation(0),
            ) {
                break;
            }
        }
        reply.ok();
    }

    fn readlink(
        &self,
        _req: &Request,
        ino: INodeNo,
        reply: ReplyData,
    ) {
        match self.read_link(ino) {
            Err(error) => reply.error(error),
            Ok(target) => reply.data(target.as_bytes()),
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
        let handle = self.handles().remove(&fh);
        self.shared.used();
        match handle.as_deref() {
            None | Some(OpenFile::Downloading(_) | OpenFile::Local(_) | OpenFile::Memory(_)) => {}
            Some(OpenFile::Writable(copy)) => self.local_changed(copy.inode),
        }
        // Before the reply: the next operation on the file must not find it open.
        drop(handle);
        reply.ok();
    }

    fn removexattr(
        &self,
        _req: &Request,
        ino: INodeNo,
        name: &OsStr,
        reply: ReplyEmpty,
    ) {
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
        if self.shared.reveal.is_revealer(caller(req)) {
            return reply_empty(
                reply,
                self.replayed_move(name, newname, newparent, parent),
            );
        }
        let renamed = self.do_rename(flags, name, newname, newparent, parent);
        if renamed.is_ok() {
            self.shared.reveal.forget(
                &LocalName::new(name.to_string_lossy()),
                inode_of(parent),
            );
            match self.child(newname, newparent) {
                Err(_) => {}
                Ok(node) => {
                    self.learn(&node, newparent);
                }
            }
        }
        reply_empty(reply, renamed);
    }

    fn rmdir(
        &self,
        req: &Request,
        parent: INodeNo,
        name: &OsStr,
        reply: ReplyEmpty,
    ) {
        reply_empty(
            reply,
            self.remove(true, name, parent, req),
        );
    }

    fn setattr(
        &self,
        _req: &Request,
        ino: INodeNo,
        changes: fuser::SetAttr,
        fh: Option<FileHandle>,
        _kill_suid_gid: bool,
        reply: ReplyAttr,
    ) {
        // Ownership and permissions are not stored on Drive: accepted and ignored.
        let result = self.set_attributes(fh, ino, changes.mtime, changes.size);
        match result {
            Err(error) => reply.error(error),
            Ok(Attributes { attr, ttl }) => reply.attr(&ttl, &attr),
        }
    }

    fn setxattr(
        &self,
        _req: &Request,
        ino: INodeNo,
        name: &OsStr,
        value: &[u8],
        _flags: fuser::XattrFlags,
        _position: u32,
        _kill_sgid: bool,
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

    fn statfs(
        &self,
        _req: &Request,
        _ino: INodeNo,
        reply: ReplyStatfs,
    ) {
        let files = locked(&self.shared.store, |store| {
            return store.attached_count();
        })
        .unwrap_or(0);
        let quota = *self.shared.quota.lock().unwrap_or_else(PoisonError::into_inner);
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
        reply.statfs(
            blocks,
            free,
            free,
            files,
            0,
            BLOCK_SIZE,
            255,
            BLOCK_SIZE,
        );
    }

    fn symlink(
        &self,
        req: &Request,
        parent: INodeNo,
        link_name: &OsStr,
        _target: &Path,
        _owner: fuser::Owner,
        _security_contexts: &[fuser::SecurityContext<'_>],
        reply: ReplyEntry,
    ) {
        if self.shared.reveal.is_revealer(caller(req)) {
            return self.revealed(
                FileType::Symlink,
                link_name,
                parent,
                reply,
            );
        }
        // Drive shortcuts point to items, not paths.
        reply.error(Errno::EPERM);
    }

    fn unlink(
        &self,
        req: &Request,
        parent: INodeNo,
        name: &OsStr,
        reply: ReplyEmpty,
    ) {
        reply_empty(
            reply,
            self.remove(false, name, parent, req),
        );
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
            .errno()
            .and_then(|()| return self.record_write(copy));
        match (result, u32::try_from(data.len())) {
            (Ok(()), Ok(written)) => reply.written(written),
            (Ok(()), Err(_)) => reply.error(Errno::EOVERFLOW),
            (Err(error), _) => reply.error(error),
        }
    }
}

/// The user and the group of a file.
#[derive(Debug, Clone, Copy)]
pub struct Owner {
    pub gid: Gid,
    pub uid: Uid,
}

impl Owner {
    #[must_use = "it only reads the owner, and does not change the file"]
    pub fn of(metadata: &Metadata) -> Self {
        return Self {
            gid: Gid::from_raw(metadata.gid()),
            uid: Uid::from_raw(metadata.uid()),
        };
    }
}

/// A store error that FUSE reports as a failure of the filesystem: `EIO`.
trait OrEio<T> {
    fn eio(self) -> Result<T, Errno>;
}

/// An error as FUSE gives it to the program: `ENOENT`, `EEXIST`, `EXDEV`… or `EIO`.
trait ToErrno<T> {
    fn errno(self) -> Result<T, Errno>;
}

/// Programs that read files on their own, without the user asking for a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BackgroundReader {
    /// Desktop search indexers: never trigger a download (they would fetch the whole Drive).
    Indexer,
    /// Thumbnail generators: allowed to download small files only.
    Thumbnailer,
}

enum OpenFile {
    Downloading(Box<Download>),
    Local(File),
    Memory(Vec<u8>),
    Writable(Arc<LocalCopy>),
}

impl OpenFile {
    const fn writable(&self) -> Option<&Arc<LocalCopy>> {
        match self {
            Self::Downloading(_) | Self::Local(_) | Self::Memory(_) => return None,
            Self::Writable(copy) => return Some(copy),
        }
    }
}

/// The attributes of an item, and how long the kernel can keep them.
struct Attributes {
    attr: FileAttr,
    ttl: Duration,
}

/// A block of a file, fetched directly from Drive.
struct Block {
    data: Vec<u8>,
    start: u64,
}

impl Block {
    /// Whether the block holds the read of `size` bytes at `offset`, in a file of `total` bytes.
    fn covers(
        &self,
        offset: u64,
        size: u32,
        total: u64,
    ) -> bool {
        let block_end = match u64::try_from(self.data.len())
            .ok()
            .and_then(|len| return self.start.checked_add(len))
        {
            None => return false,
            Some(block_end) => block_end,
        };
        let read_end = offset.checked_add(u64::from(size));
        return offset >= self.start && (block_end >= total || read_end.is_some_and(|end| return end <= block_end));
    }
}

/// A new empty file, open for writing.
struct CreatedFile {
    file: File,
    node: Node,
}

/// An entry of a directory listing. The next listing continues after `offset`.
struct DirEntry {
    node: Node,
    offset: u64,
}

impl DirEntry {
    fn name(&self) -> &str {
        match self.offset {
            1 => return ".",
            2 => return "..",
            _ => return self.node.local_name.as_ref().map_or("", LocalName::as_str),
        }
    }
}

/// A file open for reading while its download runs.
struct Download {
    /// Last block fetched directly from Drive, for reads far ahead of the download.
    ahead: Mutex<Option<Block>>,
    file: File,
    node: Node,
    transfer: Reader,
}

/// The local copy of a file, open for writing.
struct LocalCopy {
    /// Keeps the content from the eviction until the first write makes it local.
    _edit: Edit,
    /// The file was deleted or replaced here: the writes stay in the open file.
    detached: AtomicBool,
    file: File,
    inode: Inode,
}

impl LocalCopy {
    fn detach_from(
        &self,
        inode: Inode,
    ) {
        if self.inode == inode {
            self.detached.store(true, Ordering::SeqCst);
        }
    }

    fn is_detached(&self) -> bool {
        return self.detached.load(Ordering::SeqCst);
    }

    fn set_attributes(
        &self,
        mtime: Option<TimeOrNow>,
        size: Option<u64>,
    ) -> io::Result<()> {
        match size {
            None => {}
            Some(size) => self.file.set_len(size).or_error()?,
        }
        match mtime {
            None => return Ok(()),
            Some(mtime) => return self.file.set_modified(moment(mtime)),
        }
    }
}

/// An open file, and what the kernel does with its cache.
struct Opened {
    file: OpenFile,
    flags: FopenFlags,
}

/// State shared between the filesystem and the change poller.
struct Shared<R> {
    downloads: Arc<Downloads<R>>,
    last_use: watch::Sender<Instant>,
    mount_point: MountPoint,
    quota: Mutex<Option<Quota>>,
    reveal: Reveal,
    /// Content key last served for each inode: reopening identical content keeps the kernel
    /// page cache.
    served: Mutex<HashMap<Inode, Option<ContentKey>>>,
    store: Arc<Mutex<Store>>,
}

impl<R> Shared<R> {
    /// Relative path from a shortcut to its target, if the target is in My Drive.
    fn link_target(
        &self,
        shortcut: &Node,
    ) -> Option<String> {
        return locked(&self.store, |store| {
            return link_between(shortcut, store);
        });
    }

    /// A visible node, with the target of its link when it is a shortcut.
    fn new_item(
        &self,
        node: Node,
    ) -> Option<NewItem> {
        let link = match node.kind {
            NodeKind::Directory | NodeKind::File | NodeKind::GoogleDoc => None,
            NodeKind::Shortcut => Some(self.link_target(&node).or_none()?),
        };
        return Some(NewItem { link, node });
    }

    fn served(&self) -> MutexGuard<'_, HashMap<Inode, Option<ContentKey>>> {
        return self.served.lock().unwrap_or_else(PoisonError::into_inner);
    }

    fn used(&self) {
        self.last_use.send_replace(Instant::now());
    }

    /// A visible node (shortcuts only when their target is in the visible tree).
    fn visible(
        &self,
        mut node: Node,
    ) -> Option<Node> {
        if node.kind == NodeKind::Shortcut {
            let target = self.link_target(&node).or_none()?;
            node.size = match u64::try_from(target.len()) {
                Err(_) => return None,
                Ok(size) => size,
            };
        }
        return Some(node);
    }
}

struct Times {
    created: SystemTime,
    modified: SystemTime,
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
pub(crate) fn window(
    bytes: &[u8],
    offset: u64,
    size: u32,
) -> &[u8] {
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
fn background_reader(pid: Pid) -> Option<BackgroundReader> {
    let cmdline = fs::read(format!("/proc/{pid}/cmdline")).ok().or_none()?;
    let program = cmdline.split(|byte| return *byte == 0).next().unwrap_or_default();
    let name = program.rsplit(|byte| return *byte == b'/').next().unwrap_or_default();
    return classify_program(&String::from_utf8_lossy(name));
}

/// The kernel may keep its pages when the content is the same.
const fn cache_flags(unchanged: bool) -> FopenFlags {
    if unchanged {
        return FopenFlags::FOPEN_KEEP_CACHE;
    }
    return FopenFlags::empty();
}

/// The thread that made the request.
fn caller(req: &Request) -> Pid {
    return Pid::from_raw(i32::try_from(req.pid()).unwrap_or(0));
}

fn classify_program(program: &str) -> Option<BackgroundReader> {
    if program.contains("thumbnail") || program == "tumblerd" {
        return Some(BackgroundReader::Thumbnailer);
    }
    let indexer = [
        "baloo",
        "localsearch",
        "tracker-extract",
        "tracker-miner",
    ]
    .iter()
    .any(|prefix| return program.starts_with(prefix));
    return indexer.then_some(BackgroundReader::Indexer);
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
fn entering_trash(
    newparent: Inode,
    src: &Node,
    store: &Store,
) -> Result<Vec<Inode>, Errno> {
    let found = store.get(newparent).eio().or_error()?;
    if src.ignored || !found.is_some_and(|parent| return parent.ignored) {
        return Ok(Vec::new());
    }
    return store.subtree(src.inode).eio();
}

const fn ino_of(inode: Inode) -> INodeNo {
    return INodeNo(inode.get());
}

const fn inode_of(ino: INodeNo) -> Inode {
    return Inode::new(ino.0);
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
fn is_inside(
    folder: Inode,
    ancestor: Inode,
    store: &Store,
) -> Result<bool, Errno> {
    let folder_path = store.path_of(folder).eio().or_error()?;
    let ancestor_path = store.path_of(ancestor).eio().or_error()?;
    return Ok(folder_path
        .zip(ancestor_path)
        .is_some_and(|(inner, outer)| return inner.starts_with(&outer)));
}

/// The relative link from `shortcut` to its target, when the two have a path.
fn link_between(
    shortcut: &Node,
    store: &Store,
) -> Option<String> {
    let target_id = shortcut.shortcut_target.as_ref().or_none()?;
    let parent = shortcut.parent_inode.or_none()?;
    let target = store.get_by_file_id(target_id).ok().flatten().or_none()?;
    let to = store.path_of(target.inode).ok().flatten();
    let from = store.path_of(parent).ok().flatten();
    return from.zip(to).map(|(from, to)| return relative_path(&from, &to));
}

/// `None` when the name is not UTF-8: no item has it.
fn local_name(name: &OsStr) -> Option<LocalName> {
    return name.to_str().map(LocalName::new);
}

fn moment(time: TimeOrNow) -> SystemTime {
    match time {
        TimeOrNow::Now => return SystemTime::now(),
        TimeOrNow::SpecificTime(moment) => return moment,
    }
}

/// Reads up to `size` bytes at `offset`, looping over short reads.
fn read_at(
    file: &File,
    offset: u64,
    size: u32,
) -> io::Result<Vec<u8>> {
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
fn relative_path(
    from: &[LocalName],
    to: &[LocalName],
) -> String {
    let common = from
        .iter()
        .zip(to)
        .take_while(|(from_name, to_name)| return from_name == to_name)
        .count();
    let parts: Vec<&str> = from
        .iter()
        .skip(common)
        .map(|_| return "..")
        .chain(to.iter().skip(common).map(LocalName::as_str))
        .collect();
    if parts.is_empty() {
        return ".".to_owned();
    }
    return parts.join("/");
}

fn reply_empty(
    reply: ReplyEmpty,
    result: Result<(), Errno>,
) {
    match result {
        Err(error) => reply.error(error),
        Ok(()) => reply.ok(),
    }
}

/// Answers an xattr request with `value`, following the size-probe protocol.
fn reply_xattr(
    reply: ReplyXattr,
    size: u32,
    value: &[u8],
) {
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
        StateError::UnknownItem | StateError::UnknownNode(_) => return Errno::ENOENT,
    }
}

/// The full blocks of the filesystem in `bytes`.
fn whole_blocks(bytes: u64) -> u64 {
    return bytes.checked_div(u64::from(BLOCK_SIZE)).unwrap_or(0);
}

#[cfg(test)]
mod tests {
    use lokaldrive_core::naming::LocalName;
    use lokaldrive_core::testing::local_names;

    use super::relative_path;
    use super::window;

    #[test]
    fn background_readers_are_recognised() {
        use super::BackgroundReader;
        use super::classify_program;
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
        for program in [
            "nautilus",
            "nemo",
            "thunar",
            "eog",
            "vlc",
            "cp",
            "rsync",
        ] {
            assert_eq!(
                classify_program(program),
                None,
                "{program}"
            );
        }
    }

    fn components(parts: &[&str]) -> Vec<LocalName> {
        return local_names(parts);
    }

    #[test]
    fn relative_paths() {
        assert_eq!(
            relative_path(
                &components(&[]),
                &components(&["Projets"])
            ),
            "Projets"
        );
        assert_eq!(
            relative_path(
                &components(&["A", "B"]),
                &components(&["A", "C", "x"])
            ),
            "../C/x"
        );
        assert_eq!(
            relative_path(&components(&["A"]), &components(&["A"])),
            "."
        );
        assert_eq!(
            relative_path(
                &components(&["A", "B"]),
                &components(&["A"])
            ),
            ".."
        );
        assert_eq!(
            relative_path(&components(&["A"]), &components(&[])),
            ".."
        );
    }

    #[test]
    fn windows_stop_at_the_end() {
        assert_eq!(window(b"abcdef", 0, 3), b"abc");
        assert_eq!(window(b"abcdef", 4, 3), b"ef");
        assert_eq!(window(b"abcdef", 6, 3), b"");
        assert_eq!(
            window(b"abcdef", u64::MAX, u32::MAX),
            b""
        );
    }
}
