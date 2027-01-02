//! What a change of the local state asks of the kernel and of the disk.

use super::values::Inode;
use crate::naming::LocalName;

/// What the kernel must forget after a change.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Invalidation {
    /// The name no longer designates the same inode.
    Entry { name: LocalName, parent: Inode },
    /// Attributes or content of this inode changed (directories: their listing changed).
    Inode(Inode),
}

/// Effects of applying remote changes.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ApplyOutcome {
    /// Inodes whose cached content must be deleted from disk.
    pub dropped_blobs: Vec<Inode>,
    pub invalidations: Vec<Invalidation>,
}

impl ApplyOutcome {
    pub(super) fn invalidate(
        &mut self,
        invalidation: Invalidation,
    ) {
        if !self.invalidations.contains(&invalidation) {
            self.invalidations.push(invalidation);
        }
    }

    /// The entry `name` of the folder `parent` is not there any more. A detached item has no entry.
    pub(super) fn leave(
        &mut self,
        name: Option<&LocalName>,
        parent: Option<Inode>,
    ) {
        match (name, parent) {
            (None, _) | (_, None) => {}
            (Some(name), Some(parent)) => {
                self.invalidate(Invalidation::Entry {
                    name: name.clone(),
                    parent,
                });
                self.invalidate(Invalidation::Inode(parent));
            }
        }
    }

    pub(crate) fn merge(
        &mut self,
        other: Self,
    ) {
        for invalidation in other.invalidations {
            self.invalidate(invalidation);
        }
        self.dropped_blobs.extend(other.dropped_blobs);
    }
}
