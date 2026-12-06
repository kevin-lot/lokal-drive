//! Shows the items that are new on Drive in the folders that a program watches.
//! A FUSE notification makes no inotify event. Thus the daemon creates each new name through the
//! mount: the kernel then sends `IN_CREATE` to Nautilus, Nemo and the other watchers.

use std::collections::{HashMap, HashSet};
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};

use lokaldrive_core::{Inode, Node, NodeKind};
use nix::sys::stat::{Mode, SFlag, mknod};

/// The folders whose names are kept. A folder above this number is forgotten: no reveal in it.
const KNOWN_FOLDERS_MAX: usize = 1000;

/// A new item, and the target of its link when it is a shortcut.
pub(crate) struct NewItem {
    pub(crate) link: Option<String>,
    pub(crate) node: Node,
}

/// The names that the kernel knows, and the new names that wait for their reveal.
#[derive(Default)]
pub(crate) struct Reveal {
    /// One pass at a time: the filesystem must know which thread reveals.
    pass: Mutex<()>,
    /// The thread ID of the pass that runs, or 0.
    revealer: AtomicU32,
    state: Mutex<State>,
}

impl Reveal {
    /// The new children of `parent` that the kernel does not know. They stay hidden until
    /// [`Self::reveal`] creates them. Only for a folder that the kernel listed.
    pub(crate) fn hide_new(&self, children: Vec<NewItem>, parent: Inode) -> Vec<NewItem> {
        let mut state = self.state();
        let State { hidden, known } = &mut *state;
        let names = match known.get(&parent) {
            None => return Vec::new(),
            Some(names) => names,
        };
        let new: Vec<NewItem> = children
            .into_iter()
            .filter(|item| !names.contains(name(&item.node)))
            .collect();
        for item in &new {
            hidden.insert((parent, name(&item.node).to_owned()));
        }
        new
    }

    /// Whether the name waits for its reveal. Nobody sees it before: a cached entry would stop
    /// the creation through the mount.
    pub(crate) fn hides(&self, name: &str, parent: Inode) -> bool {
        self.state().hidden.contains(&(parent, name.to_owned()))
    }

    /// Whether this request comes from the pass that reveals.
    pub(crate) fn is_revealer(&self, pid: u32) -> bool {
        pid != 0 && pid == self.revealer.load(Ordering::Acquire)
    }

    /// Whether the kernel listed `parent`: only then a program can watch it.
    pub(crate) fn knows(&self, parent: Inode) -> bool {
        self.state().known.contains_key(&parent)
    }

    /// The kernel knows `name` in `parent`. Only kept for a folder that the kernel listed.
    pub(crate) fn learn(&self, name: &str, parent: Inode) {
        if let Some(names) = self.state().known.get_mut(&parent) {
            names.insert(name.to_owned());
        }
    }

    /// The kernel listed `parent`: it knows these names, and only these.
    pub(crate) fn listed(&self, names: HashSet<String>, parent: Inode) {
        let mut state = self.state();
        if state.known.len() >= KNOWN_FOLDERS_MAX && !state.known.contains_key(&parent) {
            return;
        }
        state.known.insert(parent, names);
    }

    /// Creates each item through the mount, in the folder at `dir_path`.
    /// The filesystem answers with the existing item: [`Self::shown`].
    pub(crate) fn reveal(&self, dir_path: &Path, items: &[NewItem], parent: Inode) {
        let _pass = self.pass.lock().unwrap_or_else(PoisonError::into_inner);
        let tid = u32::try_from(nix::unistd::gettid().as_raw()).unwrap_or(0);
        self.revealer.store(tid, Ordering::Release);
        for item in items {
            let name = name(&item.node);
            if let Err(e) = create(item, &dir_path.join(name)) {
                tracing::debug!(name, "reveal through the mount failed: {e}");
            }
            // Also after a failure: a hidden name must not stay hidden.
            self.shown(name, parent);
        }
        self.revealer.store(0, Ordering::Release);
    }

    /// The name is revealed: everybody sees it.
    pub(crate) fn shown(&self, name: &str, parent: Inode) {
        let mut state = self.state();
        let key = (parent, name.to_owned());
        state.hidden.remove(&key);
        if let Some(names) = state.known.get_mut(&parent) {
            names.insert(key.1);
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[derive(Default)]
struct State {
    hidden: HashSet<(Inode, String)>,
    known: HashMap<Inode, HashSet<String>>,
}

/// The system call that the kernel reports to inotify as a new name.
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

fn name(node: &Node) -> &str {
    node.local_name.as_deref().unwrap_or_default()
}
