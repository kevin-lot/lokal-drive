//! The contents in use on this device: the cache and the changes of Drive leave them in place.

use std::collections::HashMap;
use std::fs::File;
use std::fs::OpenOptions;
use std::io;
use std::path::Path;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::PoisonError;
use std::sync::Weak;

use lokaldrive_exit::OrError as _;
use lokaldrive_exit::OrNone as _;

use crate::store::values::Inode;

/// The inodes of the contents that are held. Its lock is the last one: nothing else is locked under it.
#[derive(Debug, Default)]
pub(crate) struct Holds(Mutex<HashMap<Inode, Held>>);

impl Holds {
    pub(crate) fn add(
        &self,
        inode: Inode,
    ) {
        let mut contents = self.contents();
        let held = contents.entry(inode).or_default();
        held.count = held.count.saturating_add(1);
        drop(contents);
    }

    pub(crate) fn has(
        &self,
        inode: Inode,
    ) -> bool {
        return self.contents().contains_key(&inode);
    }

    /// Opens the held content of `inode`, at `path`, for reading and writing. All its writers share one file.
    pub(crate) fn open(
        &self,
        inode: Inode,
        path: &Path,
    ) -> io::Result<Arc<File>> {
        let mut contents = self.contents();
        let held = contents.entry(inode).or_default();
        match held.writers.upgrade() {
            None => {}
            Some(file) => return Ok(file),
        }
        let opened = OpenOptions::new().read(true).write(true).open(path).or_error()?;
        let file = Arc::new(opened);
        held.writers = Arc::downgrade(&file);
        drop(contents);
        return Ok(file);
    }

    /// The content of `inode` that is open for writing.
    pub(crate) fn opened(
        &self,
        inode: Inode,
    ) -> Option<Arc<File>> {
        return self
            .contents()
            .get(&inode)
            .and_then(|held| return held.writers.upgrade());
    }

    /// The inodes of all the contents that are open for writing.
    pub(crate) fn opened_inodes(&self) -> Vec<Inode> {
        return self
            .contents()
            .iter()
            .filter(|(_, held)| return held.writers.strong_count() > 0)
            .map(|(inode, _)| return *inode)
            .collect();
    }

    /// The size of the content of `inode` that is open for writing.
    pub(crate) fn opened_size(
        &self,
        inode: Inode,
    ) -> Option<u64> {
        let file = self.opened(inode).or_none()?;
        return file.metadata().ok().map(|meta| return meta.len());
    }

    pub(crate) fn remove(
        &self,
        inode: Inode,
    ) {
        let mut contents = self.contents();
        let held = match contents.get_mut(&inode) {
            None => return,
            Some(held) => held,
        };
        held.count = held.count.saturating_sub(1);
        if held.count == 0 {
            contents.remove(&inode);
        }
    }

    fn contents(&self) -> MutexGuard<'_, HashMap<Inode, Held>> {
        return self.0.lock().unwrap_or_else(PoisonError::into_inner);
    }
}

#[derive(Debug, Default)]
struct Held {
    count: usize,
    /// The file that the writers share. It goes away with the last writer: another hold can stay longer.
    writers: Weak<File>,
}
