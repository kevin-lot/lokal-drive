//! Shows the changes of Drive in the folders that a program watches.
//! A FUSE notification makes no inotify event. Thus the daemon replays each change of a name
//! through the mount. The kernel then sends the inotify event to Nautilus, Nemo and the others.

use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};

use lokaldrive_core::{Inode, Node, NodeKind};
use nix::sys::stat::{Mode, SFlag, mknod};

/// The folders whose names are kept. A folder above this number is forgotten: no reveal in it.
const KNOWN_FOLDERS_MAX: usize = 1000;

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

/// A name in a folder, and its path through the mount.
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
        if let Some(names) = self.state().known.get_mut(&parent) {
            names.remove(name);
        }
    }

    /// The old name of a removed or moved item: only the pass sees it, to replay the change.
    pub(crate) fn ghost(&self, name: &str, parent: Inode) -> Option<Known> {
        self.state().ghosts.get(&(parent, name.to_owned())).copied()
    }

    /// The pass replayed the change of this old name: it goes away.
    pub(crate) fn gone(&self, name: &str, parent: Inode) {
        let mut state = self.state();
        let key = (parent, name.to_owned());
        state.ghosts.remove(&key);
        if let Some(names) = state.known.get_mut(&parent) {
            names.remove(&key.1);
        }
    }

    /// Whether the name waits for its replay. Nobody sees it before: a cached entry would stop
    /// the system call through the mount.
    pub(crate) fn hides(&self, name: &str, parent: Inode) -> bool {
        self.state().hidden.contains(&(parent, name.to_owned()))
    }

    /// Whether this request comes from the pass that replays.
    pub(crate) fn is_revealer(&self, pid: u32) -> bool {
        pid != 0 && pid == self.revealer.load(Ordering::Acquire)
    }

    /// The names of `parent` that the kernel knows, if it listed `parent`.
    pub(crate) fn known(&self, parent: Inode) -> Option<HashMap<String, Known>> {
        self.state().known.get(&parent).cloned()
    }

    /// Whether the kernel listed `parent`: only then a program can watch it.
    pub(crate) fn knows(&self, parent: Inode) -> bool {
        self.state().known.contains_key(&parent)
    }

    /// The kernel knows `name` in `parent`. Only kept for a folder that the kernel listed.
    pub(crate) fn learn(&self, known: Known, name: &str, parent: Inode) {
        if let Some(names) = self.state().known.get_mut(&parent) {
            names.insert(name.to_owned(), known);
        }
    }

    /// The kernel listed `parent`: it knows these names, and only these.
    pub(crate) fn listed(&self, names: HashMap<String, Known>, parent: Inode) {
        let mut state = self.state();
        if state.known.len() >= KNOWN_FOLDERS_MAX && !state.known.contains_key(&parent) {
            return;
        }
        state.known.insert(parent, names);
    }

    /// Hides the new names and keeps the old names as ghosts, until [`Self::replay`].
    pub(crate) fn prepare(&self, changes: &[Change]) {
        let mut state = self.state();
        for change in changes {
            match change {
                Change::Create { to, .. } => {
                    state.hidden.insert((to.parent, to.name.clone()));
                }
                Change::Move { from, known, to } => {
                    state
                        .ghosts
                        .insert((from.parent, from.name.clone()), *known);
                    state.hidden.insert((to.parent, to.name.clone()));
                }
                Change::Remove { from, known } => {
                    state
                        .ghosts
                        .insert((from.parent, from.name.clone()), *known);
                }
            }
        }
    }

    /// Replays each change through the mount. The filesystem answers the requests of this
    /// thread from the hidden names and the ghosts, and changes nothing on Drive.
    pub(crate) fn replay(&self, changes: &[Change]) {
        let _pass = self.pass.lock().unwrap_or_else(PoisonError::into_inner);
        let tid = u32::try_from(nix::unistd::gettid().as_raw()).unwrap_or(0);
        self.revealer.store(tid, Ordering::Release);
        for change in changes {
            if let Err(e) = system_call(change) {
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
        let key = (parent, name.to_owned());
        state.hidden.remove(&key);
        if let (Some(names), Some(known)) = (state.known.get_mut(&parent), known) {
            names.insert(key.1, known);
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[derive(Default)]
struct State {
    ghosts: HashMap<(Inode, String), Known>,
    hidden: HashSet<(Inode, String)>,
    known: HashMap<Inode, HashMap<String, Known>>,
}

fn create(item: &NewItem, path: &Path) -> io::Result<()> {
    match item.node.kind {
        NodeKind::Directory => std::fs::create_dir(path),
        NodeKind::File | NodeKind::GoogleDoc => {
            mknod(path, SFlag::S_IFREG, Mode::from_bits_truncate(0o644), 0).map_err(io::Error::from)
        }
        NodeKind::Shortcut => match &item.link {
            None => Ok(()),
            Some(link) => std::os::unix::fs::symlink(link, path),
        },
    }
}

/// The system call that the kernel reports to inotify for `change`.
fn system_call(change: &Change) -> io::Result<()> {
    match change {
        Change::Create { item, to } => create(item, &to.path),
        Change::Move { from, to, .. } => std::fs::rename(&from.path, &to.path),
        Change::Remove { from, known } => match known.kind {
            NodeKind::Directory => std::fs::remove_dir(&from.path),
            NodeKind::File | NodeKind::GoogleDoc | NodeKind::Shortcut => {
                std::fs::remove_file(&from.path)
            }
        },
    }
}
