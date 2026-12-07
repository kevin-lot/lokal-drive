//! A FUSE notification makes no inotify event. Thus the daemon replays each change of a name
//! through the mount, and the kernel sends the event: see decision 0004.

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, HashSet};
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};

use lokaldrive_core::{Inode, Node, NodeKind, ROOT_INODE};
use nix::fcntl::{OFlag, open, renameat};
use nix::sys::stat::{Mode, SFlag, mkdirat, mknodat};
use nix::sys::statfs::{FUSE_SUPER_MAGIC, fstatfs};
use nix::unistd::{UnlinkatFlags, symlinkat, unlinkat};
use rustix::fs::{AtFlags, StatxFlags, statx};

/// The folders whose names are kept. Above, the folder listed first is forgotten.
const KNOWN_FOLDERS_MAX: usize = 1000;
/// The names kept in all the folders. Above, the folder listed first is forgotten.
const KNOWN_NAMES_MAX: usize = 200_000;
/// `STATX_MNT_ID_UNIQUE` (Linux 6.8): an ID of the mount that the kernel never gives again.
/// rustix 1.1 has no name for this flag.
const STATX_MNT_ID_UNIQUE: u32 = 0x4000;

/// A change of a name, and the system call that the kernel reports to inotify.
pub(crate) enum Change {
    /// A new item: `mkdir`, `mknod` or `symlink`. Its name is hidden until then.
    Create { item: Box<NewItem>, to: Place },
    /// An item with a new name or folder: `rename`. The old name is a ghost until then.
    Move {
        from: Place,
        known: Known,
        to: Place,
    },
    /// An item that went away: `unlink` or `rmdir`. Its name is a ghost until then.
    Remove { from: Place, known: Known },
}

impl Change {
    /// The old name.
    fn from(&self) -> Option<&Place> {
        match self {
            Change::Create { .. } => None,
            Change::Move { from, .. } | Change::Remove { from, .. } => Some(from),
        }
    }

    /// The path of a new or moved folder: the paths under it need this change first.
    fn makes(&self) -> Option<&Path> {
        let (kind, to) = match self {
            Change::Create { item, to } => (item.node.kind, to),
            Change::Move { known, to, .. } => (known.kind, to),
            Change::Remove { .. } => return None,
        };
        (kind == NodeKind::Directory).then_some(to.path.as_path())
    }

    fn paths(&self) -> impl Iterator<Item = &Path> {
        self.from()
            .into_iter()
            .chain(self.to())
            .map(|place| place.path.as_path())
    }

    /// The order when no dependency gives one: a folder before its content, and the removals
    /// last, the deepest first.
    fn rank(&self) -> (u8, usize) {
        match self {
            Change::Create { to, .. } | Change::Move { to, .. } => (0, depth(&to.path)),
            Change::Remove { from, .. } => (1, usize::MAX - depth(&from.path)),
        }
    }

    /// The path of a removed folder: the items under it leave first.
    fn removes_folder(&self) -> Option<&Path> {
        match self {
            Change::Create { .. } | Change::Move { .. } => None,
            Change::Remove { from, known } => {
                (known.kind == NodeKind::Directory).then_some(from.path.as_path())
            }
        }
    }

    /// The new name.
    fn to(&self) -> Option<&Place> {
        match self {
            Change::Create { to, .. } | Change::Move { to, .. } => Some(to),
            Change::Remove { .. } => None,
        }
    }
}

/// A name as the kernel knows it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Known {
    pub(crate) inode: Inode,
    pub(crate) kind: NodeKind,
}

impl Known {
    #[must_use]
    pub(crate) fn of(node: &Node) -> Self {
        Self {
            inode: node.inode,
            kind: node.kind,
        }
    }
}

/// A new item, and the target of its link when it is a shortcut.
pub(crate) struct NewItem {
    pub(crate) link: Option<String>,
    pub(crate) node: Node,
}

/// A name in a folder, and its path from the root of the mount.
pub(crate) struct Place {
    pub(crate) name: String,
    pub(crate) parent: Inode,
    pub(crate) path: PathBuf,
}

/// The names that the kernel knows, and the changes that wait for their replay.
#[derive(Default)]
pub(crate) struct Reveal {
    /// The unique ID of the mount. The kernel never gives it to another mount, but it can give
    /// the device number of an old mount to a new mount.
    mount: OnceLock<u64>,
    /// One pass at a time: the filesystem must know which thread replays.
    pass: Mutex<()>,
    /// The thread ID of the pass that runs, or 0.
    revealer: AtomicU32,
    state: Mutex<State>,
    /// The daemon stops: no system call through the mount from now on.
    stopped: AtomicBool,
}

impl Reveal {
    /// The kernel no longer knows `name` in `parent`.
    pub(crate) fn forget(&self, name: &str, parent: Inode) {
        if let Some(listing) = self.state().known.get_mut(&parent) {
            listing.names.remove(name);
        }
    }

    /// The old name of a removed or moved item: only the pass sees it, to replay the change.
    pub(crate) fn ghost(&self, name: &str, parent: Inode) -> Option<Known> {
        self.state().ghosts.get(&parent)?.get(name).copied()
    }

    /// The pass replayed the change of this old name: it goes away.
    pub(crate) fn gone(&self, name: &str, parent: Inode) {
        let mut state = self.state();
        if let Some(ghosts) = state.ghosts.get_mut(&parent) {
            ghosts.remove(name);
            if ghosts.is_empty() {
                state.ghosts.remove(&parent);
            }
        }
        if let Some(listing) = state.known.get_mut(&parent) {
            listing.names.remove(name);
        }
    }

    /// Whether the name waits for its replay. Nobody sees it before: a cached entry would stop
    /// the system call through the mount.
    pub(crate) fn hides(&self, name: &str, parent: Inode) -> bool {
        self.state()
            .hidden
            .get(&parent)
            .is_some_and(|names| names.contains(name))
    }

    /// Whether this request comes from the pass that replays.
    pub(crate) fn is_revealer(&self, pid: u32) -> bool {
        pid != 0 && pid == self.revealer.load(Ordering::Acquire)
    }

    /// The names of `parent` that the kernel knows, if it listed `parent`.
    pub(crate) fn known(&self, parent: Inode) -> Option<HashMap<String, Known>> {
        Some(self.state().known.get(&parent)?.names.clone())
    }

    /// Whether the kernel listed `parent`: only then a program can watch it.
    pub(crate) fn knows(&self, parent: Inode) -> bool {
        self.state().known.contains_key(&parent)
    }

    /// The kernel knows `name` in `parent`. Only kept for a folder that the kernel listed.
    pub(crate) fn learn(&self, known: Known, name: &str, parent: Inode) {
        let mut state = self.state();
        let names = match state.known.get_mut(&parent) {
            None => return,
            Some(listing) => &mut listing.names,
        };
        // Lookups come in bursts: most of them find the same item.
        if names.get(name) != Some(&known) {
            names.insert(name.to_owned(), known);
        }
    }

    /// The kernel listed `parent`: it knows these names, and only these.
    pub(crate) fn listed(&self, names: HashMap<String, Known>, parent: Inode) {
        let mut state = self.state();
        state.tick += 1;
        let tick = state.tick;
        state.known.insert(parent, Listing { names, tick });
        state.forget_the_oldest(parent);
    }

    /// Keeps the unique ID of the mount: the replay then writes only in this mount.
    pub(crate) fn mounted(&self, mount_point: &Path) {
        match fuse_root(mount_point) {
            Err(e) => tracing::warn!("no replay through the mount: {e}"),
            Ok((_, mount)) => {
                self.mount.get_or_init(|| mount);
            }
        }
    }

    /// One plan and its replay at a time: a plan must see the names of the replay before it.
    pub(crate) fn pass(&self) -> MutexGuard<'_, ()> {
        self.pass.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Hides the new names and keeps the old names as ghosts, until [`Self::replay`].
    pub(crate) fn prepare(&self, changes: &[Change]) {
        let mut state = self.state();
        for change in changes {
            match change {
                Change::Create { to, .. } => state.hide(to),
                Change::Move { from, known, to } => {
                    state.haunt(from, *known);
                    state.hide(to);
                }
                Change::Remove { from, known } => state.haunt(from, *known),
            }
        }
    }

    /// Replays each change through the mount. The filesystem answers the requests of this
    /// thread from the hidden names and the ghosts, and changes nothing on Drive. The caller
    /// holds [`Self::pass`].
    pub(crate) fn replay(&self, changes: &[Change], mount_point: &Path) {
        let tid = u32::try_from(nix::unistd::gettid().as_raw()).unwrap_or(0);
        self.revealer.store(tid, Ordering::Release);
        for change in changes {
            // A root for each call: an open root keeps the mount busy, and an eject then fails.
            if !self.stopped.load(Ordering::Acquire)
                && let Err(e) = open_mount(self.mount.get().copied(), mount_point)
                    .and_then(|root| system_call(change, &root))
            {
                tracing::debug!("replay through the mount failed: {e}");
            }
            // Also after a failure: no name must stay hidden, and no ghost must stay.
            match change {
                // A failed creation is not planned again on the next change in the folder.
                Change::Create { item, to } => {
                    self.shown(Known::of(&item.node), &to.name, to.parent);
                }
                Change::Move { from, known, to } => {
                    self.gone(&from.name, from.parent);
                    self.shown(*known, &to.name, to.parent);
                }
                Change::Remove { from, .. } => self.gone(&from.name, from.parent),
            }
        }
        self.revealer.store(0, Ordering::Release);
    }

    /// The name is replayed: everybody sees it.
    pub(crate) fn shown(&self, known: Known, name: &str, parent: Inode) {
        let mut state = self.state();
        if let Some(names) = state.hidden.get_mut(&parent) {
            names.remove(name);
            if names.is_empty() {
                state.hidden.remove(&parent);
            }
        }
        if let Some(listing) = state.known.get_mut(&parent) {
            listing.names.insert(name.to_owned(), known);
        }
    }

    /// No replay from now on. Waits for the pass that runs: its root keeps the mount busy.
    pub(crate) fn stop(&self) {
        self.stopped.store(true, Ordering::Release);
        drop(self.pass());
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The names of a folder that the kernel listed, and when.
struct Listing {
    names: HashMap<String, Known>,
    tick: u64,
}

#[derive(Default)]
struct State {
    ghosts: HashMap<Inode, HashMap<String, Known>>,
    hidden: HashMap<Inode, HashSet<String>>,
    known: HashMap<Inode, Listing>,
    /// Counts the listings: the folder with the smallest tick is the oldest.
    tick: u64,
}

impl State {
    /// Keeps the limits of [`KNOWN_FOLDERS_MAX`] and [`KNOWN_NAMES_MAX`]. `kept` stays.
    fn forget_the_oldest(&mut self, kept: Inode) {
        let mut names: usize = self.known.values().map(|l| l.names.len()).sum();
        while self.known.len() > KNOWN_FOLDERS_MAX || names > KNOWN_NAMES_MAX {
            let oldest = self
                .known
                .iter()
                .filter(|(folder, _)| **folder != kept)
                .min_by_key(|(_, listing)| listing.tick)
                .map(|(folder, _)| *folder);
            let removed = match oldest {
                None => return,
                Some(folder) => self.known.remove(&folder),
            };
            names -= removed.map_or(0, |listing| listing.names.len());
        }
    }

    fn haunt(&mut self, from: &Place, known: Known) {
        self.ghosts
            .entry(from.parent)
            .or_default()
            .insert(from.name.clone(), known);
    }

    fn hide(&mut self, to: &Place) {
        self.hidden
            .entry(to.parent)
            .or_default()
            .insert(to.name.clone());
    }
}

/// The order of the replay. A path goes through the new names of its folders, and a name must be
/// free before it is taken. A cycle, such as an exchange of two names, follows the ranks.
pub(crate) fn order(changes: Vec<Change>) -> Vec<Change> {
    let count = changes.len();
    let mut emptied: HashMap<&Path, usize> = HashMap::new();
    let mut frees: HashMap<(Inode, &str), usize> = HashMap::new();
    let mut makes: HashMap<&Path, usize> = HashMap::new();
    for (index, change) in changes.iter().enumerate() {
        if let Some(path) = change.removes_folder() {
            emptied.insert(path, index);
        }
        if let Some(from) = change.from() {
            frees.insert((from.parent, from.name.as_str()), index);
        }
        if let Some(path) = change.makes() {
            makes.insert(path, index);
        }
    }
    let mut after: Vec<Vec<usize>> = vec![Vec::new(); count];
    let mut waits = vec![0_usize; count];
    let mut wait = |first: usize, then: usize| {
        if first != then {
            after[first].push(then);
            waits[then] += 1;
        }
    };
    for (index, change) in changes.iter().enumerate() {
        for folder in change.paths().flat_map(|path| path.ancestors().skip(1)) {
            if let Some(first) = makes.get(folder) {
                wait(*first, index);
            }
        }
        if let Some(to) = change.to()
            && let Some(first) = frees.get(&(to.parent, to.name.as_str()))
        {
            wait(*first, index);
        }
        let folders = change.from().map(|from| from.path.ancestors().skip(1));
        for folder in folders.into_iter().flatten() {
            if let Some(then) = emptied.get(folder) {
                wait(index, *then);
            }
        }
    }
    let key = |index: usize| Reverse((changes[index].rank(), index));
    let mut ready: BinaryHeap<_> = (0..count)
        .filter(|index| waits[*index] == 0)
        .map(key)
        .collect();
    let mut done = vec![false; count];
    let mut sequence = Vec::with_capacity(count);
    while sequence.len() < count {
        let next = match ready.pop() {
            // A cycle: the change with the smallest rank goes first.
            None => match (0..count)
                .filter(|index| !done[*index])
                .max_by_key(|index| key(*index))
            {
                None => break,
                Some(index) => index,
            },
            Some(Reverse((_, index))) => index,
        };
        if done[next] {
            continue;
        }
        done[next] = true;
        sequence.push(next);
        for then in &after[next] {
            waits[*then] = waits[*then].saturating_sub(1);
            if waits[*then] == 0 && !done[*then] {
                ready.push(key(*then));
            }
        }
    }
    let mut slots: Vec<Option<Change>> = changes.into_iter().map(Some).collect();
    sequence
        .into_iter()
        .filter_map(|index| slots[index].take())
        .collect()
}

fn depth(path: &Path) -> usize {
    path.components().count()
}

/// The root at `mount_point` and the unique ID of its mount, if it is the root of a FUSE
/// filesystem. A kernel before Linux 6.8 gives no unique ID: then there is no replay.
fn fuse_root(mount_point: &Path) -> nix::Result<(OwnedFd, u64)> {
    let flags = OFlag::O_CLOEXEC | OFlag::O_DIRECTORY | OFlag::O_PATH;
    let root = open(mount_point, flags, Mode::empty())?;
    let fuse = fstatfs(&root)?.filesystem_type() == FUSE_SUPER_MAGIC;
    let unique = StatxFlags::from_bits_retain(STATX_MNT_ID_UNIQUE);
    let stat = statx(&root, "", AtFlags::EMPTY_PATH, StatxFlags::INO | unique)
        .map_err(|e| nix::Error::from_raw(e.raw_os_error()))?;
    if !fuse
        || stat.stx_ino != ROOT_INODE
        || !unique.intersects(StatxFlags::from_bits_retain(stat.stx_mask))
    {
        return Err(nix::Error::ENOTCONN);
    }
    Ok((root, stat.stx_mnt_id))
}

/// The root of the mount, only while it is this FUSE filesystem. After an unmount, the path
/// leads to the disk under it, or to another FUSE filesystem: the replay must not write there.
fn open_mount(mount: Option<u64>, mount_point: &Path) -> nix::Result<OwnedFd> {
    let (root, found) = fuse_root(mount_point)?;
    if mount != Some(found) {
        return Err(nix::Error::ENOTCONN);
    }
    Ok(root)
}

/// The system call that the kernel reports to inotify for `change`. The paths start at `root`.
fn system_call(change: &Change, root: &OwnedFd) -> nix::Result<()> {
    match change {
        Change::Create { item, to } => match (&item.node.kind, &item.link) {
            (NodeKind::Directory, _) => mkdirat(root, &to.path, Mode::from_bits_truncate(0o755)),
            (NodeKind::File | NodeKind::GoogleDoc, _) => mknodat(
                root,
                &to.path,
                SFlag::S_IFREG,
                Mode::from_bits_truncate(0o644),
                0,
            ),
            (NodeKind::Shortcut, None) => Ok(()),
            (NodeKind::Shortcut, Some(link)) => symlinkat(link.as_str(), root, &to.path),
        },
        Change::Move { from, to, .. } => renameat(root, &from.path, root, &to.path),
        Change::Remove { from, known } => {
            let flag = match known.kind {
                NodeKind::Directory => UnlinkatFlags::RemoveDir,
                NodeKind::File | NodeKind::GoogleDoc | NodeKind::Shortcut => {
                    UnlinkatFlags::NoRemoveDir
                }
            };
            unlinkat(root, &from.path, flag)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FILE: Known = Known {
        inode: 10,
        kind: NodeKind::File,
    };

    #[test]
    fn a_name_is_free_before_it_is_taken() {
        // An atomic save on another computer: a.txt becomes a.txt~, and tmp becomes a.txt.
        let changes = vec![
            moved(place(2, "Docs/tmp"), place(2, "Docs/a.txt")),
            Change::Remove {
                from: place(2, "Docs/b.txt"),
                known: FILE,
            },
            moved(place(2, "Docs/c.txt"), place(2, "Docs/b.txt")),
            moved(place(2, "Docs/a.txt"), place(2, "Docs/a.txt~")),
        ];
        let order = names(&order(changes));
        let before = |first: &str, then: &str| {
            let at = |name: &str| order.iter().position(|n| n == name).unwrap();
            assert!(at(first) < at(then), "{first} before {then}: {order:?}");
        };
        before("a.txt -> a.txt~", "tmp -> a.txt");
        before("b.txt", "c.txt -> b.txt");
    }

    #[test]
    fn a_new_listed_folder_replaces_the_oldest() {
        let reveal = Reveal::default();
        for folder in 0..=KNOWN_FOLDERS_MAX as Inode {
            reveal.listed(HashMap::new(), folder + 1);
        }
        assert!(!reveal.knows(1), "the oldest folder is forgotten");
        assert!(reveal.knows(KNOWN_FOLDERS_MAX as Inode + 1));
        // A folder listed again is the newest.
        reveal.listed(HashMap::new(), 2);
        reveal.listed(HashMap::new(), 5000);
        assert!(reveal.knows(2));
        assert!(!reveal.knows(3));
    }

    #[test]
    fn an_exchange_of_two_names_keeps_both_changes() {
        let changes = vec![
            moved(place(2, "Docs/a.txt"), place(2, "Docs/b.txt")),
            moved(place(2, "Docs/b.txt"), place(2, "Docs/a.txt")),
        ];
        assert_eq!(order(changes).len(), 2);
    }

    #[test]
    fn an_item_leaves_a_renamed_folder_after_its_rename() {
        // The old path of x goes through the new name of its folder.
        let changes = vec![
            moved(place(3, "P/sub2/x"), place(ROOT_INODE, "x")),
            Change::Move {
                from: place(2, "P/sub"),
                known: Known {
                    inode: 3,
                    kind: NodeKind::Directory,
                },
                to: place(2, "P/sub2"),
            },
        ];
        assert_eq!(names(&order(changes)), ["sub -> sub2", "x -> x"]);
    }

    fn moved(from: Place, to: Place) -> Change {
        Change::Move {
            from,
            known: FILE,
            to,
        }
    }

    fn names(changes: &[Change]) -> Vec<String> {
        changes
            .iter()
            .map(|change| match change {
                Change::Create { to, .. } => to.name.clone(),
                Change::Move { from, to, .. } => format!("{} -> {}", from.name, to.name),
                Change::Remove { from, .. } => from.name.clone(),
            })
            .collect()
    }

    fn place(parent: Inode, path: &str) -> Place {
        let path = PathBuf::from(path);
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        Place { name, parent, path }
    }
}
