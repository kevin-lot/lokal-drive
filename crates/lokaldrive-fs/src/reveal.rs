//! A FUSE notification makes no inotify event. Thus the daemon replays each change of a name
//! through the mount, and the kernel sends the event: see decision 0004.

use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::collections::BinaryHeap;
use std::collections::HashMap;
use std::collections::HashSet;
use std::mem;
use std::os::fd::OwnedFd;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::OnceLock;
use std::sync::PoisonError;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicI32;
use std::sync::atomic::Ordering;

use lokaldrive_core::api::NodeKind;
use lokaldrive_core::naming::LocalName;
use lokaldrive_core::store::node::Node;
use lokaldrive_core::store::values::Inode;
use lokaldrive_core::store::values::ROOT_INODE;
use lokaldrive_exit::OrError as _;
use lokaldrive_paths::MountPoint;
use nix::fcntl::OFlag;
use nix::fcntl::open;
use nix::fcntl::renameat;
use nix::sys::stat::Mode;
use nix::sys::stat::SFlag;
use nix::sys::stat::mkdirat;
use nix::sys::stat::mknodat;
use nix::sys::statfs::FUSE_SUPER_MAGIC;
use nix::sys::statfs::fstatfs;
use nix::unistd;
use nix::unistd::Pid;
use nix::unistd::UnlinkatFlags;
use nix::unistd::symlinkat;
use nix::unistd::unlinkat;
use rustix::fs::AtFlags;
use rustix::fs::StatxFlags;
use rustix::fs::statx;

/// The folders whose names are kept. Above, the folder listed first is forgotten.
const KNOWN_FOLDERS_MAX: usize = 1000;
/// The names kept in all the folders. Above, the folder listed first is forgotten.
const KNOWN_NAMES_MAX: usize = 200_000;
/// `STATX_MNT_ID_UNIQUE` (Linux 6.8): an ID of the mount that the kernel never gives again.
/// rustix 1.1 has no name for this flag.
const STATX_MNT_ID_UNIQUE: u32 = 0x4000;

/// A change of a name, and the system call that the kernel reports to inotify.
pub(crate) enum Change {
    Create(Arrival),
    Move(Relocation),
    Remove(Departure),
}

impl Change {
    /// The old name.
    const fn from(&self) -> Option<&Place> {
        match self {
            Self::Create(_) => return None,
            Self::Move(relocation) => return Some(&relocation.from),
            Self::Remove(departure) => return Some(&departure.from),
        }
    }

    /// The path of a new or moved folder: the paths under it need this change first.
    fn makes(&self) -> Option<&Path> {
        let (kind, to) = match self {
            Self::Create(arrival) => (arrival.item.node.kind, &arrival.to),
            Self::Move(relocation) => (relocation.known.kind, &relocation.to),
            Self::Remove(_) => return None,
        };
        return (kind == NodeKind::Directory).then_some(to.path.as_path());
    }

    fn paths(&self) -> impl Iterator<Item = &Path> {
        return self
            .from()
            .into_iter()
            .chain(self.to())
            .map(|place| return place.path.as_path());
    }

    fn rank(&self) -> Rank {
        match self {
            Self::Create(arrival) => return Rank::Arrives(depth(&arrival.to.path)),
            Self::Move(relocation) => return Rank::Arrives(depth(&relocation.to.path)),
            Self::Remove(departure) => {
                return Rank::Leaves(Reverse(depth(&departure.from.path)));
            }
        }
    }

    /// The path of a removed folder: the items under it leave first.
    fn removes_folder(&self) -> Option<&Path> {
        match self {
            Self::Create(_) | Self::Move(_) => return None,
            Self::Remove(departure) => {
                return (departure.known.kind == NodeKind::Directory).then_some(departure.from.path.as_path());
            }
        }
    }

    /// The new name.
    const fn to(&self) -> Option<&Place> {
        match self {
            Self::Create(arrival) => return Some(&arrival.to),
            Self::Move(relocation) => return Some(&relocation.to),
            Self::Remove(_) => return None,
        }
    }
}

/// A new item: `mkdir`, `mknod` or `symlink`. Its name is hidden until then.
pub(crate) struct Arrival {
    pub item: Box<NewItem>,
    pub to: Place,
}

/// An item that went away: `unlink` or `rmdir`. Its name is a ghost until then.
pub(crate) struct Departure {
    pub from: Place,
    pub known: Known,
}

/// A name as the kernel knows it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Known {
    pub inode: Inode,
    pub kind: NodeKind,
}

impl Known {
    #[must_use = "it only copies the inode and the kind of the node"]
    pub(crate) const fn of(node: &Node) -> Self {
        return Self {
            inode: node.inode,
            kind: node.kind,
        };
    }
}

/// A new item, and the target of its link when it is a shortcut.
pub(crate) struct NewItem {
    pub link: Option<String>,
    pub node: Node,
}

/// A name in a folder, and its path from the root of the mount.
pub(crate) struct Place {
    pub name: LocalName,
    pub parent: Inode,
    pub path: PathBuf,
}

impl Place {
    const fn key(&self) -> NameKey<'_> {
        return NameKey {
            name: &self.name,
            parent: self.parent,
        };
    }
}

/// An item with a new name or folder: `rename`. The old name is a ghost until then.
pub(crate) struct Relocation {
    pub from: Place,
    pub known: Known,
    pub to: Place,
}

/// The names that the kernel knows, and the changes that wait for their replay.
#[derive(Default)]
pub(crate) struct Reveal {
    /// Not the device number: the kernel can give that of an old mount to a new mount.
    mount: OnceLock<MountId>,
    /// One pass at a time: the filesystem must know which thread replays.
    pass: Mutex<()>,
    /// The thread ID of the pass that runs, or 0.
    revealer: AtomicI32,
    state: Mutex<State>,
    /// The daemon stops: no system call through the mount from now on.
    stopped: AtomicBool,
}

impl Reveal {
    /// The kernel no longer knows `name` in `parent`.
    pub(crate) fn forget(
        &self,
        name: &LocalName,
        parent: Inode,
    ) {
        match self.state().known.get_mut(&parent) {
            None => {}
            Some(listing) => {
                listing.names.remove(name);
            }
        }
    }

    /// The old name of a removed or moved item: only the pass sees it, to replay the change.
    pub(crate) fn ghost(
        &self,
        name: &LocalName,
        parent: Inode,
    ) -> Option<Known> {
        return self
            .state()
            .ghosts
            .get(&parent)
            .and_then(|names| return names.get(name))
            .copied();
    }

    /// The pass replayed the change of this old name: it goes away.
    pub(crate) fn gone(
        &self,
        name: &LocalName,
        parent: Inode,
    ) {
        let mut state = self.state();
        match state.ghosts.get_mut(&parent) {
            None => {}
            Some(ghosts) => {
                ghosts.remove(name);
                if ghosts.is_empty() {
                    state.ghosts.remove(&parent);
                }
            }
        }
        match state.known.get_mut(&parent) {
            None => {}
            Some(listing) => {
                listing.names.remove(name);
            }
        }
    }

    /// Whether the name waits for its replay. Nobody sees it before: a cached entry would stop
    /// the system call through the mount.
    pub(crate) fn hides(
        &self,
        name: &LocalName,
        parent: Inode,
    ) -> bool {
        return self
            .state()
            .hidden
            .get(&parent)
            .is_some_and(|names| return names.contains(name));
    }

    /// Whether this request comes from the pass that replays.
    pub(crate) fn is_revealer(
        &self,
        pid: Pid,
    ) -> bool {
        return pid.as_raw() != 0 && pid.as_raw() == self.revealer.load(Ordering::Acquire);
    }

    /// The names of `parent` that the kernel knows, if it listed `parent`.
    pub(crate) fn known(
        &self,
        parent: Inode,
    ) -> Option<BTreeMap<LocalName, Known>> {
        let state = self.state();
        return state.known.get(&parent).map(|listing| {
            return listing
                .names
                .iter()
                .map(|(name, known)| return (name.clone(), *known))
                .collect();
        });
    }

    /// Whether the kernel listed `parent`: only then a program can watch it.
    pub(crate) fn knows(
        &self,
        parent: Inode,
    ) -> bool {
        return self.state().known.contains_key(&parent);
    }

    /// The kernel knows `name` in `parent`. Only kept for a folder that the kernel listed.
    pub(crate) fn learn(
        &self,
        known: Known,
        name: &LocalName,
        parent: Inode,
    ) {
        let mut state = self.state();
        let names = match state.known.get_mut(&parent) {
            None => return,
            Some(listing) => &mut listing.names,
        };
        // Lookups come in bursts: most of them find the same item.
        if names.get(name) != Some(&known) {
            names.insert(name.clone(), known);
        }
        drop(state);
    }

    /// The kernel listed `parent`: it knows these names, and only these.
    pub(crate) fn listed(
        &self,
        names: HashMap<LocalName, Known>,
        parent: Inode,
    ) {
        let mut state = self.state();
        state.tick = state.tick.saturating_add(1);
        let tick = state.tick;
        state.known.insert(parent, Listing { names, tick });
        state.forget_the_oldest(parent);
    }

    /// Keeps the unique ID of the mount: the replay then writes only in this mount.
    pub(crate) fn mounted(
        &self,
        mount_point: &MountPoint,
    ) {
        match fuse_root(mount_point) {
            Err(error) => tracing::warn!("no replay through the mount: {error}"),
            Ok(root) => {
                self.mount.get_or_init(|| return root.mount);
            }
        }
    }

    /// One plan and its replay at a time: a plan must see the names of the replay before it.
    pub(crate) fn pass(&self) -> MutexGuard<'_, ()> {
        return self.pass.lock().unwrap_or_else(PoisonError::into_inner);
    }

    /// Hides the new names and keeps the old names as ghosts, until [`Self::replay`].
    pub(crate) fn prepare(
        &self,
        changes: &[Change],
    ) {
        let mut state = self.state();
        for change in changes {
            match change {
                Change::Create(arrival) => state.hide(&arrival.to),
                Change::Move(relocation) => {
                    state.haunt(&relocation.from, relocation.known);
                    state.hide(&relocation.to);
                }
                Change::Remove(departure) => state.haunt(&departure.from, departure.known),
            }
        }
    }

    /// Replays each change through the mount: the filesystem answers this thread from the hidden
    /// names and the ghosts, not from Drive. The caller holds [`Self::pass`].
    pub(crate) fn replay(
        &self,
        changes: &[Change],
        mount_point: &MountPoint,
    ) {
        let thread = unistd::gettid();
        self.revealer.store(thread.as_raw(), Ordering::Release);
        for change in changes {
            // A root for each call: an open root keeps the mount busy, and an eject then fails.
            if !self.stopped.load(Ordering::Acquire) {
                match open_mount(self.mount.get().copied(), mount_point)
                    .and_then(|root| return system_call(change, &root))
                {
                    Err(error) => {
                        tracing::debug!("replay through the mount failed: {error}");
                    }
                    Ok(()) => {}
                }
            }
            // Also after a failure: no name must stay hidden, and no ghost must stay.
            match change {
                // A failed creation is not planned again on the next change in the folder.
                Change::Create(Arrival { item, to }) => {
                    self.shown(
                        Known::of(&item.node),
                        &to.name,
                        to.parent,
                    );
                }
                Change::Move(Relocation { from, known, to }) => {
                    self.gone(&from.name, from.parent);
                    self.shown(*known, &to.name, to.parent);
                }
                Change::Remove(departure) => {
                    self.gone(
                        &departure.from.name,
                        departure.from.parent,
                    );
                }
            }
        }
        self.revealer.store(0, Ordering::Release);
    }

    /// The name is replayed: everybody sees it.
    pub(crate) fn shown(
        &self,
        known: Known,
        name: &LocalName,
        parent: Inode,
    ) {
        let mut state = self.state();
        match state.hidden.get_mut(&parent) {
            None => {}
            Some(names) => {
                names.remove(name);
                if names.is_empty() {
                    state.hidden.remove(&parent);
                }
            }
        }
        match state.known.get_mut(&parent) {
            None => {}
            Some(listing) => {
                listing.names.insert(name.clone(), known);
            }
        }
    }

    /// No replay from now on. Waits for the pass that runs: its root keeps the mount busy.
    pub(crate) fn stop(&self) {
        self.stopped.store(true, Ordering::Release);
        drop(self.pass());
    }

    fn state(&self) -> MutexGuard<'_, State> {
        return self.state.lock().unwrap_or_else(PoisonError::into_inner);
    }
}

/// The order when no dependency gives one: a folder before its content, and the removals last,
/// the deepest first. The values are depths of paths.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Rank {
    Arrives(usize),
    Leaves(Reverse<usize>),
}

/// The root of the mount, and the unique ID of the mount.
struct FuseRoot {
    folder: OwnedFd,
    mount: MountId,
}

/// Two changes whose order matters, by their index.
struct Link {
    first: usize,
    then: usize,
}

/// The names of a folder that the kernel listed, and when.
struct Listing {
    names: HashMap<LocalName, Known>,
    tick: u64,
}

/// The ID that the kernel gives to a mount, and never to another one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct MountId(u64);

#[derive(PartialEq, Eq, Hash)]
struct NameKey<'name> {
    name: &'name LocalName,
    parent: Inode,
}

/// A step that can go next. The order of the fields is the order of the replay: the rank, then
/// the index of the change.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct ReadyStep {
    rank: Rank,
    index: usize,
}

#[derive(Default)]
struct State {
    ghosts: HashMap<Inode, HashMap<LocalName, Known>>,
    hidden: HashMap<Inode, HashSet<LocalName>>,
    known: HashMap<Inode, Listing>,
    /// Counts the listings: the folder with the smallest tick is the oldest.
    tick: u64,
}

impl State {
    /// Keeps the limits of [`KNOWN_FOLDERS_MAX`] and [`KNOWN_NAMES_MAX`]. `kept` stays.
    fn forget_the_oldest(
        &mut self,
        kept: Inode,
    ) {
        let mut names: usize = self.known.values().map(|listing| return listing.names.len()).sum();
        while self.known.len() > KNOWN_FOLDERS_MAX || names > KNOWN_NAMES_MAX {
            let oldest = self
                .known
                .iter()
                .filter(|(folder, _)| return **folder != kept)
                .min_by_key(|(_, listing)| return listing.tick)
                .map(|(folder, _)| return *folder);
            let removed = match oldest {
                None => return,
                Some(folder) => self.known.remove(&folder),
            };
            names = names.saturating_sub(removed.map_or(0, |listing| return listing.names.len()));
        }
    }

    fn haunt(
        &mut self,
        from: &Place,
        known: Known,
    ) {
        self.ghosts
            .entry(from.parent)
            .or_default()
            .insert(from.name.clone(), known);
    }

    fn hide(
        &mut self,
        to: &Place,
    ) {
        self.hidden.entry(to.parent).or_default().insert(to.name.clone());
    }
}

/// A change that waits for its place in the replay.
struct Step {
    /// The steps that need this one first.
    after: Vec<usize>,
    /// `None` when the step has its place.
    change: Option<Change>,
    rank: Rank,
    /// The count of the steps that come before this one and have no place yet.
    waits: usize,
}

/// The order of the replay. A path goes through the new names of its folders, and a name must be
/// free before it is taken. A cycle, such as an exchange of two names, follows the ranks.
pub(crate) fn order(changes: Vec<Change>) -> Vec<Change> {
    let links = dependencies(&changes);
    let mut sequence = Vec::with_capacity(changes.len());
    let mut steps: Vec<Step> = changes
        .into_iter()
        .map(|change| {
            return Step {
                after: Vec::new(),
                rank: change.rank(),
                change: Some(change),
                waits: 0,
            };
        })
        .collect();
    for Link { first, then } in links {
        match steps.get_mut(first) {
            None => {}
            Some(step) => {
                step.after.push(then);
            }
        }
        match steps.get_mut(then) {
            None => {}
            Some(step) => {
                step.waits = step.waits.saturating_add(1);
            }
        }
    }
    let mut ready: BinaryHeap<Reverse<ReadyStep>> = steps
        .iter()
        .enumerate()
        .filter(|(_, step)| return step.waits == 0)
        .map(|(index, step)| {
            return Reverse(ReadyStep { rank: step.rank, index });
        })
        .collect();
    loop {
        let next = match next_step(&mut ready, &steps) {
            None => return sequence,
            Some(next) => next,
        };
        let (after, change) = match steps.get_mut(next).map(|step| {
            return (
                mem::take(&mut step.after),
                step.change.take(),
            );
        }) {
            Some((after, Some(change))) => (after, change),
            _ => continue,
        };
        sequence.push(change);
        for then in after {
            match steps.get_mut(then) {
                None => {}
                Some(step) => {
                    step.waits = step.waits.saturating_sub(1);
                    if step.waits == 0 && step.change.is_some() {
                        ready.push(Reverse(ReadyStep {
                            rank: step.rank,
                            index: then,
                        }));
                    }
                }
            }
        }
    }
}

/// `mkdir`, `mknod` or `symlink` of a new item.
fn create(
    arrival: &Arrival,
    root: &OwnedFd,
) -> nix::Result<()> {
    let Arrival { item, to } = arrival;
    match (&item.node.kind, &item.link) {
        (NodeKind::Directory, _) => {
            return mkdirat(
                root,
                &to.path,
                Mode::from_bits_truncate(0o755),
            );
        }
        (NodeKind::File | NodeKind::GoogleDoc, _) => {
            return mknodat(
                root,
                &to.path,
                SFlag::S_IFREG,
                Mode::from_bits_truncate(0o644),
                0,
            );
        }
        (NodeKind::Shortcut, None) => return Ok(()),
        (NodeKind::Shortcut, Some(link)) => return symlinkat(link.as_str(), root, &to.path),
    }
}

fn dependencies(changes: &[Change]) -> Vec<Link> {
    let mut emptied: HashMap<&Path, usize> = HashMap::new();
    let mut frees: HashMap<NameKey<'_>, usize> = HashMap::new();
    let mut makes: HashMap<&Path, usize> = HashMap::new();
    for (index, change) in changes.iter().enumerate() {
        match change.removes_folder() {
            None => {}
            Some(path) => {
                emptied.insert(path, index);
            }
        }
        match change.from() {
            None => {}
            Some(from) => {
                frees.insert(from.key(), index);
            }
        }
        match change.makes() {
            None => {}
            Some(path) => {
                makes.insert(path, index);
            }
        }
    }
    let mut links = Vec::new();
    for (index, change) in changes.iter().enumerate() {
        for folder in change.paths().flat_map(|path| return path.ancestors().skip(1)) {
            match makes.get(folder) {
                None => {}
                Some(first) => {
                    links.push(Link {
                        first: *first,
                        then: index,
                    });
                }
            }
        }
        let previous = change.to().and_then(|to| return frees.get(&to.key()));
        match previous {
            None => {}
            Some(first) => {
                links.push(Link {
                    first: *first,
                    then: index,
                });
            }
        }
        let folders = change.from().map(|from| return from.path.ancestors().skip(1));
        for folder in folders.into_iter().flatten() {
            match emptied.get(folder) {
                None => {}
                Some(then) => {
                    links.push(Link {
                        first: index,
                        then: *then,
                    });
                }
            }
        }
    }
    links.retain(|link| return link.first != link.then);
    return links;
}

fn depth(path: &Path) -> usize {
    return path.components().count();
}

/// The root at `mount_point`, if it is the root of a FUSE filesystem. A kernel before Linux 6.8
/// gives no unique ID: then there is no replay.
fn fuse_root(mount_point: &MountPoint) -> nix::Result<FuseRoot> {
    let flags = OFlag::O_CLOEXEC | OFlag::O_DIRECTORY | OFlag::O_PATH;
    let root = open(
        mount_point.as_path(),
        flags,
        Mode::empty(),
    )
    .or_error()?;
    let stats = fstatfs(&root).or_error()?;
    let fuse = stats.filesystem_type() == FUSE_SUPER_MAGIC;
    let unique = StatxFlags::from_bits_retain(STATX_MNT_ID_UNIQUE);
    let stat = statx(
        &root,
        "",
        AtFlags::EMPTY_PATH,
        StatxFlags::INO | unique,
    )
    .map_err(|error| return nix::Error::from_raw(error.raw_os_error()))
    .or_error()?;
    if !fuse
        || stat.stx_ino != ROOT_INODE.get()
        || !unique.intersects(StatxFlags::from_bits_retain(
            stat.stx_mask,
        ))
    {
        return Err(nix::Error::ENOTCONN);
    }
    return Ok(FuseRoot {
        folder: root,
        mount: MountId(stat.stx_mnt_id),
    });
}

/// The step that goes next, or `None` when each step has its place.
fn next_step(
    ready: &mut BinaryHeap<Reverse<ReadyStep>>,
    steps: &[Step],
) -> Option<usize> {
    match ready.pop() {
        // A cycle: the change with the smallest rank goes first.
        None => {
            return steps
                .iter()
                .enumerate()
                .filter(|(_, step)| return step.change.is_some())
                .min_by_key(|(index, step)| return (step.rank, *index))
                .map(|(index, _)| return index);
        }
        Some(Reverse(step)) => return Some(step.index),
    }
}

/// The root of the mount, only while it is this FUSE filesystem. After an unmount, the path
/// leads to the disk under it, or to another FUSE filesystem: the replay must not write there.
fn open_mount(
    mount: Option<MountId>,
    mount_point: &MountPoint,
) -> nix::Result<OwnedFd> {
    let root = fuse_root(mount_point).or_error()?;
    if mount != Some(root.mount) {
        return Err(nix::Error::ENOTCONN);
    }
    return Ok(root.folder);
}

/// The system call that the kernel reports to inotify for `change`. The paths start at `root`.
fn system_call(
    change: &Change,
    root: &OwnedFd,
) -> nix::Result<()> {
    match change {
        Change::Create(arrival) => return create(arrival, root),
        Change::Move(relocation) => {
            return renameat(
                root,
                &relocation.from.path,
                root,
                &relocation.to.path,
            );
        }
        Change::Remove(Departure { from, known }) => {
            let flag = match known.kind {
                NodeKind::Directory => UnlinkatFlags::RemoveDir,
                NodeKind::File | NodeKind::GoogleDoc | NodeKind::Shortcut => UnlinkatFlags::NoRemoveDir,
            };
            return unlinkat(root, &from.path, flag);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FILE: Known = Known {
        inode: Inode::new(10),
        kind: NodeKind::File,
    };

    #[test]
    fn a_name_is_free_before_it_is_taken() {
        // An atomic save on another computer: a.txt becomes a.txt~, and tmp becomes a.txt.
        let changes = vec![
            moved(
                place(Inode::new(2), "Docs/tmp"),
                place(Inode::new(2), "Docs/a.txt"),
            ),
            Change::Remove(Departure {
                from: place(Inode::new(2), "Docs/b.txt"),
                known: FILE,
            }),
            moved(
                place(Inode::new(2), "Docs/c.txt"),
                place(Inode::new(2), "Docs/b.txt"),
            ),
            moved(
                place(Inode::new(2), "Docs/a.txt"),
                place(Inode::new(2), "Docs/a.txt~"),
            ),
        ];
        let order = names(&order(changes));
        let before = |first: &str, then: &str| {
            let at = |name: &str| return order.iter().position(|n| return n == name).unwrap();
            assert!(
                at(first) < at(then),
                "{first} before {then}: {order:?}"
            );
        };
        before("a.txt -> a.txt~", "tmp -> a.txt");
        before("b.txt", "c.txt -> b.txt");
    }

    #[test]
    fn a_new_listed_folder_replaces_the_oldest() {
        let reveal = Reveal::default();
        let newest = u64::try_from(KNOWN_FOLDERS_MAX).unwrap().saturating_add(1);
        for folder in 1..=newest {
            reveal.listed(HashMap::new(), Inode::new(folder));
        }
        let knows = |folder: u64| return reveal.knows(Inode::new(folder));
        assert!(
            !knows(1),
            "the oldest folder is forgotten"
        );
        assert!(knows(newest));
        // A folder listed again is the newest.
        reveal.listed(HashMap::new(), Inode::new(2));
        reveal.listed(HashMap::new(), Inode::new(5000));
        assert!(knows(2));
        assert!(!knows(3));
    }

    #[test]
    fn an_exchange_of_two_names_keeps_both_changes() {
        let changes = vec![
            moved(
                place(Inode::new(2), "Docs/a.txt"),
                place(Inode::new(2), "Docs/b.txt"),
            ),
            moved(
                place(Inode::new(2), "Docs/b.txt"),
                place(Inode::new(2), "Docs/a.txt"),
            ),
        ];
        assert_eq!(order(changes).len(), 2);
    }

    #[test]
    fn an_item_leaves_a_renamed_folder_after_its_rename() {
        // The old path of x goes through the new name of its folder.
        let changes = vec![
            moved(
                place(Inode::new(3), "P/sub2/x"),
                place(ROOT_INODE, "x"),
            ),
            Change::Move(Relocation {
                from: place(Inode::new(2), "P/sub"),
                known: Known {
                    inode: Inode::new(3),
                    kind: NodeKind::Directory,
                },
                to: place(Inode::new(2), "P/sub2"),
            }),
        ];
        assert_eq!(
            names(&order(changes)),
            ["sub -> sub2", "x -> x"]
        );
    }

    fn moved(
        from: Place,
        to: Place,
    ) -> Change {
        return Change::Move(Relocation { from, known: FILE, to });
    }

    fn names(changes: &[Change]) -> Vec<String> {
        return changes
            .iter()
            .map(|change| match change {
                Change::Create(arrival) => return arrival.to.name.to_string(),
                Change::Move(relocation) => {
                    return format!(
                        "{} -> {}",
                        relocation.from.name, relocation.to.name
                    );
                }
                Change::Remove(departure) => return departure.from.name.to_string(),
            })
            .collect();
    }

    fn place(
        parent: Inode,
        path: &str,
    ) -> Place {
        let path = PathBuf::from(path);
        let name = LocalName::new(path.file_name().unwrap().to_string_lossy());
        return Place { name, parent, path };
    }
}
