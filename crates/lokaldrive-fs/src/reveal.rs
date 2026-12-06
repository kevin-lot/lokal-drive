//! A FUSE notification makes no inotify event. Thus the daemon replays each change of a name
//! through the mount, and the kernel sends the event: see decision 0004.

use std::collections::{HashMap, HashSet};
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};

use lokaldrive_core::{Inode, Node, NodeKind, ROOT_INODE};
use nix::fcntl::{OFlag, open, renameat};
use nix::sys::stat::{Mode, SFlag, fstat, mkdirat, mknodat};
use nix::sys::statfs::{FUSE_SUPER_MAGIC, fstatfs};
use nix::unistd::{UnlinkatFlags, symlinkat, unlinkat};

/// The folders whose names are kept. Above, the folder listed first is forgotten.
const KNOWN_FOLDERS_MAX: usize = 1000;
/// The names kept in all the folders. Above, the folder listed first is forgotten.
const KNOWN_NAMES_MAX: usize = 200_000;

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
    /// The order of the replay. A path goes through the new names of its folders, thus a folder
    /// comes before its content. A removed folder comes after its content.
    #[must_use]
    pub(crate) fn rank(&self) -> (u8, usize) {
        match self {
            Change::Create { to, .. } | Change::Move { to, .. } => (0, depth(&to.path)),
            Change::Remove { from, .. } => (1, usize::MAX - depth(&from.path)),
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
    /// One pass at a time: the filesystem must know which thread replays.
    pass: Mutex<()>,
    /// The thread ID of the pass that runs, or 0.
    revealer: AtomicU32,
    state: Mutex<State>,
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
    /// thread from the hidden names and the ghosts, and changes nothing on Drive.
    pub(crate) fn replay(&self, changes: &[Change], mount_point: &Path) {
        let _pass = self.pass.lock().unwrap_or_else(PoisonError::into_inner);
        let root = match open_mount(mount_point) {
            Err(e) => {
                tracing::debug!("no replay through the mount: {e}");
                None
            }
            Ok(root) => Some(root),
        };
        let tid = u32::try_from(nix::unistd::gettid().as_raw()).unwrap_or(0);
        self.revealer.store(tid, Ordering::Release);
        for change in changes {
            if let Some(root) = &root
                && let Err(e) = system_call(change, root)
            {
                tracing::debug!("replay through the mount failed: {e}");
            }
            // Also after a failure: no name must stay hidden, and no ghost must stay.
            match change {
                Change::Create { to, .. } => self.shown(None, &to.name, to.parent),
                Change::Move { from, known, to } => {
                    self.gone(&from.name, from.parent);
                    self.shown(Some(*known), &to.name, to.parent);
                }
                Change::Remove { from, .. } => self.gone(&from.name, from.parent),
            }
        }
        self.revealer.store(0, Ordering::Release);
    }

    /// The name is replayed: everybody sees it.
    pub(crate) fn shown(&self, known: Option<Known>, name: &str, parent: Inode) {
        let mut state = self.state();
        if let Some(names) = state.hidden.get_mut(&parent) {
            names.remove(name);
            if names.is_empty() {
                state.hidden.remove(&parent);
            }
        }
        if let (Some(listing), Some(known)) = (state.known.get_mut(&parent), known) {
            listing.names.insert(name.to_owned(), known);
        }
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

fn depth(path: &Path) -> usize {
    path.components().count()
}

/// The root of the mount, only while it is this FUSE filesystem. After an unmount, the path
/// leads to the disk under it: the replay must not write there.
fn open_mount(mount_point: &Path) -> nix::Result<OwnedFd> {
    let flags = OFlag::O_CLOEXEC | OFlag::O_DIRECTORY | OFlag::O_PATH;
    let root = open(mount_point, flags, Mode::empty())?;
    let fuse = fstatfs(&root)?.filesystem_type() == FUSE_SUPER_MAGIC;
    if !fuse || fstat(&root)?.st_ino != ROOT_INODE {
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
}
