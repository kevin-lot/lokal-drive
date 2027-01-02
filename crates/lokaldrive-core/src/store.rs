//! The local state: what Drive has, what the folder shows, and the changes that wait between them.
//! An inode is never used again.

pub mod cache_entry;
pub mod effects;
pub mod failure;
pub mod node;
pub mod pending_change;
pub mod values;

mod drive_entry;
mod drive_states;
mod excluded_entry;
mod journal;
mod local_entry;
mod schema;
mod sync_state;
mod tables;
mod user_actions;

use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::path::Path;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::time::SystemTime;

use lokaldrive_exit::OrError as _;
use rusqlite::Connection;
use tokio::sync::Notify;

use self::cache_entry::CachedEntry;
use self::drive_states::DriveStates;
use self::drive_states::SentItem;
use self::effects::ApplyOutcome;
use self::failure::Roots;
use self::failure::StateError;
use self::journal::Journal;
use self::local_entry::MAX_DEPTH;
use self::node::Node;
use self::node::PinStats;
use self::pending_change::ChangeId;
use self::pending_change::Deletion;
use self::pending_change::HeldDeletions;
use self::pending_change::PendingChange;
use self::pending_change::PendingStats;
use self::pending_change::QueuedChange;
use self::tables::Tables;
use self::user_actions::UserActions;
use self::values::Inode;
use self::values::Pin;
use self::values::ROOT_INODE;
use self::values::WriteNumber;
use self::values::WriteTime;
use self::values::to_ns;
use crate::api::NodeKind;
use crate::api::RemoteChange;
use crate::api::RemoteItem;
use crate::diagnosis::FailureReason;
use crate::diagnosis::ItemFailure;
use crate::holds::Holds;
use crate::naming::LocalName;
use crate::values::ContentKey;
use crate::values::DriveVersion;
use crate::values::FileId;
use crate::values::Md5Sum;
use crate::values::PageToken;

/// The SQL statements kept ready: more than the store has. The default is 16.
const STATEMENTS: usize = 128;

/// What a complete listing would change in the store. The listing can be minutes old: each
/// difference is checked with Drive before it is applied (`sync::full_resync`).
#[derive(Debug, Default)]
pub struct ResyncDifferences {
    /// Listed items that differ from the store, parents before children.
    pub changed: Vec<RemoteItem>,
    /// Drive IDs of the listed items that are reachable from My Drive.
    pub listed: HashSet<FileId>,
    /// Drive IDs that the store knows and the listing does not have.
    pub removed: Vec<FileId>,
}

/// An item whose state was in doubt, as Drive has it now.
#[derive(Debug)]
pub struct SettledDoubt {
    /// `None`: Drive gives a value that is not correct. The last known state stays.
    pub change: Option<RemoteChange>,
    pub file_id: FileId,
}

pub struct Store {
    conn: Connection,
    /// The contents in use: a change of Drive must not lose them.
    holds: Arc<Holds>,
    journal: Journal,
}

impl Store {
    /// Applies a batch of changes atomically together with the new change token.
    ///
    /// # Errors
    /// Fails when the store has no listing yet, or when the database gives an error. Then nothing
    /// changes.
    pub fn apply_changes(
        &mut self,
        changes: &[RemoteChange],
        new_change_token: &PageToken,
    ) -> Result<ApplyOutcome, StateError> {
        return self.atomically(|tables| {
            let root = tables.state.root_id().or_error()?;
            if root.is_none() {
                return Err(StateError::NotInitialised);
            }
            let outcome = DriveStates::new(tables)
                .apply_each(
                    DriveStates::apply_change,
                    changes,
                    |change| {
                        return change.state().0;
                    },
                )
                .or_error()?;
            tables.state.set_page_token(new_change_token).or_error()?;
            return Ok(outcome);
        });
    }

    /// Applies states of Drive without a change token, for the tests.
    #[cfg(test)]
    pub(crate) fn apply_remote(
        &mut self,
        changes: &[RemoteChange],
    ) -> Result<ApplyOutcome, StateError> {
        return self.atomically(|tables| {
            let mut outcome = ApplyOutcome::default();
            for change in changes {
                DriveStates::new(tables).apply_change(change, &mut outcome).or_error()?;
            }
            return Ok(outcome);
        });
    }

    /// Number of items in the visible tree (root excluded). Items inside a detached folder
    /// keep their parent but are not reachable, so they are not counted.
    ///
    /// # Errors
    /// Fails when the database cannot be read.
    pub fn attached_count(&self) -> Result<u64, StateError> {
        return self.tables().local.attached_count();
    }

    /// Makes each later query on the nodes fail, for the tests of the errors of the store.
    #[cfg(test)]
    pub(crate) fn break_for_tests(&self) {
        self.conn
            .execute(
                "ALTER TABLE local_entry RENAME TO broken_entry",
                [],
            )
            .unwrap();
    }

    /// Total bytes held by the content cache, pinned content included.
    ///
    /// # Errors
    /// Fails when the database cannot be read.
    pub fn cache_usage(&self) -> Result<u64, StateError> {
        return self.tables().cache.usage();
    }

    /// Cached entries of `inode` and everything below it.
    ///
    /// # Errors
    /// Fails when the database cannot be read.
    pub fn cached_in_subtree(
        &self,
        inode: Inode,
    ) -> Result<Vec<CachedEntry>, StateError> {
        return self.tables().cache.in_subtree(inode);
    }

    /// Evictable cached entries, least recently used first.
    ///
    /// # Errors
    /// Fails when the database cannot be read.
    pub fn cached_lru(&self) -> Result<Vec<CachedEntry>, StateError> {
        return self.tables().cache.evictable();
    }

    /// The position in the change log where the next poll starts.
    ///
    /// # Errors
    /// Fails when the database cannot be read.
    pub fn change_token(&self) -> Result<Option<PageToken>, StateError> {
        return self.tables().state.page_token();
    }

    /// Children of a directory, in a stable order (by inode).
    ///
    /// # Errors
    /// Fails when the database cannot be read.
    pub fn children(
        &self,
        parent: Inode,
    ) -> Result<Vec<Node>, StateError> {
        return self.tables().nodes.children(parent);
    }

    /// Forgets the cached content of `inode`.
    ///
    /// # Errors
    /// Fails when the database cannot be written.
    pub fn clear_cached(
        &mut self,
        inode: Inode,
    ) -> Result<(), StateError> {
        return self.atomically(|tables| {
            return tables.cache.forget(inode);
        });
    }

    /// Confirms all the deletions of the list `shown`, the one that the user saw. Gives `false`, and
    /// confirms nothing, when the list is not the same any more.
    ///
    /// # Errors
    /// Fails when the database gives an error.
    pub fn confirm_deletions(
        &mut self,
        shown: Md5Sum,
    ) -> Result<bool, StateError> {
        return self.atomically(|tables| {
            let waiting = tables.pending.deletions(None).or_error()?;
            if HeldDeletions::of(&waiting).list != shown {
                return Ok(false);
            }
            tables.pending.confirm_deletions().or_error()?;
            return Ok(true);
        });
    }

    /// Creates a file or folder under `parent` with the exact name typed locally.
    ///
    /// # Errors
    /// Fails when the parent is not a visible folder, when the name is taken, or when the database
    /// gives an error.
    pub fn create_local(
        &mut self,
        kind: NodeKind,
        local_name: &LocalName,
        parent: Inode,
    ) -> Result<Node, StateError> {
        return self.atomically(|tables| {
            let inode = UserActions::new(tables).create(kind, local_name, parent).or_error()?;
            return tables.nodes.require(inode);
        });
    }

    /// Deletes an item locally. The uploader then moves the items that Drive has
    /// to the Drive trash. Folders must be empty.
    ///
    /// # Errors
    /// Fails when the item is unknown or is the root, or when the database gives an error.
    pub fn delete_local(
        &mut self,
        inode: Inode,
    ) -> Result<Node, StateError> {
        return self.atomically(|tables| {
            return UserActions::new(tables).delete(inode);
        });
    }

    /// The local deletion `id`, if it still waits for the uploader.
    ///
    /// # Errors
    /// Fails when the database cannot be read.
    pub fn deletion(
        &self,
        id: ChangeId,
    ) -> Result<Option<Deletion>, StateError> {
        return Ok(self.tables().pending.deletions(Some(id)).or_error()?.pop());
    }

    /// The local deletions that wait for the uploader, oldest first. Some are not ready to send.
    ///
    /// # Errors
    /// Fails when the database cannot be read.
    pub fn deletions(&self) -> Result<Vec<Deletion>, StateError> {
        return self.tables().pending.deletions(None);
    }

    /// The Drive IDs of the states to read again, oldest first. The ones whose deletion is still to
    /// send are left out: the deletion wins until Drive has it.
    ///
    /// # Errors
    /// Fails when the database cannot be read.
    pub fn doubts(&self) -> Result<Vec<FileId>, StateError> {
        let tables = self.tables();
        let mut ready = Vec::new();
        for file_id in tables.drive.in_doubt().or_error()? {
            let is_waiting = tables.pending.is_deletion_waiting(&file_id).or_error()?;
            if !is_waiting {
                ready.push(file_id);
            }
        }
        return Ok(ready);
    }

    /// The item `file_id`, then the folders above it on Drive.
    ///
    /// # Errors
    /// Fails when the database cannot be read.
    pub fn drive_lineage(
        &self,
        file_id: &FileId,
    ) -> Result<Vec<FileId>, StateError> {
        return self.tables().drive.lineage(file_id);
    }

    /// Bytes of evictable (not pinned) cached content: what the cache budget applies to.
    ///
    /// # Errors
    /// Fails when the database cannot be read.
    pub fn evictable_usage(&self) -> Result<u64, StateError> {
        let contents = self.cached_lru().or_error()?;
        return Ok(contents.iter().map(|content| return content.size).sum());
    }

    /// Records that Drive has the item `file_id` in its trash, in the state `version`. An older
    /// state, that a poll read before, does not bring the item back. `None`: Drive has no item.
    ///
    /// # Errors
    /// Fails when the database cannot be written.
    pub fn finish_deletion(
        &mut self,
        file_id: &FileId,
        version: Option<DriveVersion>,
    ) -> Result<(), StateError> {
        return self.atomically(|tables| {
            return DriveStates::new(tables).finish_deletion(file_id, version);
        });
    }

    /// Records that a rename or move was applied on Drive, unless it changed again meanwhile.
    /// Gives `None`, and records nothing, when the store has a newer state of the item: the
    /// rename is to send again.
    ///
    /// # Errors
    /// Fails when the database gives an error.
    pub fn finish_rename(
        &mut self,
        inode: Inode,
        item: &RemoteItem,
    ) -> Result<Option<ApplyOutcome>, StateError> {
        return self.atomically(|tables| return DriveStates::new(tables).finish_move(inode, item));
    }

    /// Applies the differences of a full resync, as checked with Drive, and records it.
    ///
    /// # Errors
    /// Fails when the changes cannot be applied, or when the database cannot be written.
    pub fn finish_resync(
        &mut self,
        change_token: &PageToken,
        changes: &[RemoteChange],
    ) -> Result<ApplyOutcome, StateError> {
        if !changes.is_empty() {
            tracing::info!(
                count = changes.len(),
                "full resync found differences"
            );
        }
        let outcome = self.apply_changes(changes, change_token).or_error()?;
        return self.atomically(|tables| {
            // The states read before the last deletions are applied: the next ones are newer.
            tables.drive.forget_unused().or_error()?;
            tables.state.set_full_sync().or_error()?;
            return Ok(outcome);
        });
    }

    /// Records that Drive has the content of `sent_inode`; a write after `write_number` stays to send.
    /// An atomic save can give the Drive ID to another node during the request.
    ///
    /// Gives `None`, and records nothing, when the store has a newer state: another device
    /// changed the item. The caller then reads it again, and gives it in `now`.
    ///
    /// # Errors
    /// Fails when the database gives an error.
    pub fn finish_upload(
        &mut self,
        sent_inode: Inode,
        item: &RemoteItem,
        now: Option<&RemoteChange>,
        write_number: Option<WriteNumber>,
    ) -> Result<Option<ApplyOutcome>, StateError> {
        return self.atomically(|tables| {
            return DriveStates::new(tables).finish_upload(&SentItem {
                inode: sent_inode,
                item,
                now,
                write_number,
            });
        });
    }

    /// Drive no longer has the item `file_id`: it is to create again, with another ID.
    ///
    /// # Errors
    /// Fails when the item is unknown, or when the database gives an error.
    pub fn forget_drive_id(
        &mut self,
        file_id: &FileId,
    ) -> Result<Node, StateError> {
        return self.atomically(|tables| {
            let found = DriveStates::new(tables).sent_node(file_id).or_error()?;
            let node = found.ok_or(StateError::UnknownItem).or_error()?;
            UserActions::new(tables).make_new(&node.name, &node).or_error()?;
            tables.drive.forget(file_id).or_error()?;
            return tables.nodes.require(node.inode);
        });
    }

    /// Forgets the failures of the changes: those given up go again.
    ///
    /// # Errors
    /// Fails when the database gives an error.
    pub fn forget_failures(&mut self) -> Result<(), StateError> {
        return self.tables().pending.forget_failures();
    }

    /// The item `inode`.
    ///
    /// # Errors
    /// Fails when the database cannot be read.
    pub fn get(
        &self,
        inode: Inode,
    ) -> Result<Option<Node>, StateError> {
        return self.tables().nodes.get(inode);
    }

    /// The item with this Drive ID.
    ///
    /// # Errors
    /// Fails when the database cannot be read.
    pub fn get_by_file_id(
        &self,
        file_id: &FileId,
    ) -> Result<Option<Node>, StateError> {
        return self.tables().nodes.by_file_id(file_id);
    }

    /// The contents in use. The cache shares them.
    pub(crate) fn holds(&self) -> Arc<Holds> {
        return Arc::clone(&self.holds);
    }

    /// The changes that the uploader does not send any more, and the number of those that wait for each.
    ///
    /// # Errors
    /// Fails when the database cannot be read.
    pub fn given_up(&self) -> Result<Vec<ItemFailure>, StateError> {
        return self.tables().pending.given_up();
    }

    /// Whether a change of `inode` waits for Drive.
    ///
    /// # Errors
    /// Fails when the database cannot be read.
    pub fn has_change(
        &self,
        inode: Inode,
    ) -> Result<bool, StateError> {
        return self.tables().pending.has(inode);
    }

    /// Whether the initial listing has been loaded.
    ///
    /// # Errors
    /// Fails when the database cannot be read.
    pub fn is_initialised(&self) -> Result<bool, StateError> {
        let stored = self.change_token().or_error()?;
        return Ok(stored.is_some());
    }

    /// When the store last matched a complete listing.
    ///
    /// # Errors
    /// Fails when the database cannot be read.
    pub fn last_full_sync(&self) -> Result<Option<SystemTime>, StateError> {
        return self.tables().state.last_full_sync();
    }

    /// Loads the full listing of My Drive, and the position where the change log starts.
    /// The oldest item keeps the plain name, so the duplicate names are always the same.
    ///
    /// # Errors
    /// Fails when the store belongs to another account, or when the database gives an error.
    pub fn load_initial(
        &mut self,
        change_token: &PageToken,
        items: Vec<RemoteItem>,
        root_id: &FileId,
    ) -> Result<(), StateError> {
        return self.atomically(|tables| {
            DriveStates::new(tables).ensure_root(root_id).or_error()?;
            let mut outcome = ApplyOutcome::default();
            for item in reachable_in_order(items, root_id) {
                DriveStates::new(tables).upsert(&item, &mut outcome).or_error()?;
            }
            tables.state.set_full_sync().or_error()?;
            return tables.state.set_page_token(change_token);
        });
    }

    /// Records a local write: new size and time, content to upload. The remote version the
    /// edits start from is remembered on the first write, for conflict detection.
    ///
    /// # Errors
    /// Fails when `inode` is not a known file, or when the database cannot be written.
    pub fn local_write(
        &mut self,
        inode: Inode,
        modified: SystemTime,
        size: u64,
    ) -> Result<(), StateError> {
        return self.atomically(|tables| {
            return UserActions::new(tables).write_content(inode, modified, size);
        });
    }

    /// The child of `parent` with this local name.
    ///
    /// # Errors
    /// Fails when the database cannot be read.
    pub fn lookup(
        &self,
        local_name: &LocalName,
        parent: Inode,
    ) -> Result<Option<Node>, StateError> {
        return self.tables().nodes.lookup(local_name, parent);
    }

    /// The first write after `idle_since` among the files to send: when to read the queue again.
    ///
    /// # Errors
    /// Fails when the database cannot be read.
    pub fn next_write(
        &self,
        idle_since: SystemTime,
    ) -> Result<Option<WriteTime>, StateError> {
        return self.tables().pending.next_write(WriteTime::of(idle_since));
    }

    /// Counts a failure of `change`. Gives whether it is given up: at once when it `is_refused`, else
    /// after the last attempt.
    ///
    /// # Errors
    /// Fails when the database gives an error.
    pub fn note_failure(
        &mut self,
        change: &QueuedChange,
        is_refused: bool,
        reason: FailureReason,
    ) -> Result<bool, StateError> {
        return self.atomically(|tables| {
            return tables.pending.note_failure(change, is_refused, reason);
        });
    }

    /// Before an upload to the item `file_id`: notes the md5 of the content to send, and the
    /// version `base_key` that it replaces. When the answer is lost, the next try knows this content.
    ///
    /// # Errors
    /// Fails when the database gives an error.
    pub fn note_upload(
        &mut self,
        base_key: Option<&ContentKey>,
        file_id: &FileId,
        sent_md5: Md5Sum,
    ) -> Result<(), StateError> {
        return self.atomically(|tables| {
            return DriveStates::new(tables).note_upload(base_key, file_id, sent_md5);
        });
    }

    /// Wakes `changed` after each write to the nodes, for the signals of the daemon.
    pub fn notify_changes(
        &mut self,
        changed: Arc<Notify>,
    ) {
        self.journal.wake(changed);
    }

    /// Opens the store, and brings its schema up to date.
    ///
    /// # Errors
    /// Fails when the file cannot be opened, or when a newer version of Lokal Drive made it.
    pub fn open(path: &Path) -> Result<Self, StateError> {
        let conn = Connection::open(path).or_error()?;
        return Self::init(conn);
    }

    /// A store without a file, for the tests.
    ///
    /// # Errors
    /// Fails when SQLite cannot make the database.
    pub fn open_in_memory() -> Result<Self, StateError> {
        let conn = Connection::open_in_memory().or_error()?;
        return Self::init(conn);
    }

    /// The entry that has the item `file_id` now, or whose creation uses this ID.
    ///
    /// # Errors
    /// Fails when the database cannot be read.
    pub fn owner_of(
        &self,
        file_id: &FileId,
    ) -> Result<Option<Inode>, StateError> {
        let tables = self.tables();
        let found = DriveStates::new(&tables).sent_node(file_id).or_error()?;
        return Ok(found.map(|node| return node.inode));
    }

    /// Local path from the root to `inode`, empty for the root. `None` if the node is detached.
    ///
    /// # Errors
    /// Fails when the database cannot be read.
    pub fn path_of(
        &self,
        inode: Inode,
    ) -> Result<Option<Vec<LocalName>>, StateError> {
        let mut components = Vec::new();
        let mut current = inode;
        while current != ROOT_INODE {
            if components.len() > MAX_DEPTH {
                return Ok(None);
            }
            let found = self.get(current).or_error()?;
            let node = match found {
                None => return Ok(None),
                Some(node) => node,
            };
            match (node.parent_inode, node.local_name) {
                (Some(parent), Some(name)) => {
                    components.push(name);
                    current = parent;
                }
                _ => return Ok(None),
            }
        }
        components.reverse();
        return Ok(Some(components));
    }

    /// Counts the local work that waits for the uploader.
    ///
    /// # Errors
    /// Fails when the database cannot be read.
    pub fn pending_stats(&self) -> Result<PendingStats, StateError> {
        return self.tables().pending.stats();
    }

    /// Counts the files kept on this device.
    ///
    /// # Errors
    /// Fails when the database cannot be read.
    pub fn pin_stats(&self) -> Result<PinStats, StateError> {
        return self.tables().nodes.pin_stats();
    }

    /// Pinned files whose current content is not cached yet.
    ///
    /// # Errors
    /// Fails when the database cannot be read.
    pub fn pinned_missing(&self) -> Result<Vec<Node>, StateError> {
        return self.tables().nodes.missing();
    }

    /// The full form of the creation, the content or the move `id`, if it can still go now.
    ///
    /// # Errors
    /// Fails when the database cannot be read.
    pub fn ready_change(
        &self,
        id: ChangeId,
        idle_since: SystemTime,
    ) -> Result<Option<PendingChange>, StateError> {
        let tables = self.tables();
        let ready = tables.pending.ready(Some(id), WriteTime::of(idle_since)).or_error()?;
        if ready.is_empty() {
            return Ok(None);
        }
        return tables.pending_change(id);
    }

    /// The creations, the contents and the moves that no other change must come before, oldest first.
    /// A file with a write after `idle_since` waits.
    ///
    /// # Errors
    /// Fails when the database cannot be read.
    pub fn ready_changes(
        &self,
        idle_since: SystemTime,
    ) -> Result<Vec<QueuedChange>, StateError> {
        return self.tables().pending.ready(None, WriteTime::of(idle_since));
    }

    /// Drive ID of the folder holding `inode`, once that folder exists on Drive.
    ///
    /// # Errors
    /// Fails when the database cannot be read.
    pub fn remote_parent(
        &self,
        inode: Inode,
    ) -> Result<Option<FileId>, StateError> {
        let node = self.get(inode).or_error()?;
        let parent = match node.and_then(|found| return found.parent_inode) {
            None => return Ok(None),
            Some(parent) => self.get(parent).or_error()?,
        };
        return Ok(parent.and_then(|folder| return folder.file_id));
    }

    /// Renames and/or moves an item to a free name typed locally.
    ///
    /// # Errors
    /// Fails when the item or its new parent is not visible, when the name is taken, when the item
    /// leaves the desktop trash, or when the database gives an error.
    pub fn rename_local(
        &mut self,
        inode: Inode,
        new_name: &LocalName,
        new_parent: Inode,
    ) -> Result<(), StateError> {
        return self.atomically(|tables| {
            return UserActions::new(tables).rename(inode, new_name, new_parent);
        });
    }

    /// Atomic save (`rename(temp, target)`): `source` takes the place and the Drive ID of `target`.
    /// Its content becomes a new version of the file. A `source` on Drive goes to the trash.
    ///
    /// # Errors
    /// Fails when one of the items is not a known file, or when the database gives an error.
    pub fn replace_content(
        &mut self,
        source: Inode,
        target: Inode,
    ) -> Result<(), StateError> {
        return self.atomically(|tables| {
            return UserActions::new(tables).replace_content(source, target);
        });
    }

    /// Puts `source` in the place of `target` (`rename` over an entry). When the rename is refused,
    /// `target` stays.
    ///
    /// # Errors
    /// Fails as [`Self::delete_local`] and [`Self::rename_local`].
    pub fn replace_local(
        &mut self,
        new_name: &LocalName,
        new_parent: Inode,
        source: Inode,
        target: Inode,
    ) -> Result<(), StateError> {
        return self.atomically(|tables| {
            UserActions::new(tables).delete(target).or_error()?;
            return UserActions::new(tables).rename(source, new_name, new_parent);
        });
    }

    /// Notes the Drive ID `file_id` before the request that creates the item `inode`. After a lost
    /// answer, the next try finds the item with it.
    ///
    /// # Errors
    /// Fails when the item has no creation to send any more, or when the database gives an error.
    pub fn reserve_drive_id(
        &mut self,
        file_id: &FileId,
        inode: Inode,
    ) -> Result<(), StateError> {
        return self.atomically(|tables| {
            let is_waiting = tables.pending.reserve(file_id, inode).or_error()?;
            if is_waiting {
                return Ok(());
            }
            return Err(StateError::UnknownItem);
        });
    }

    /// Follows local names from the root (`[]` is the root itself).
    ///
    /// # Errors
    /// Fails when the database cannot be read.
    pub fn resolve(
        &self,
        components: &[LocalName],
    ) -> Result<Option<Node>, StateError> {
        let mut node = self.get(ROOT_INODE).or_error()?;
        for component in components {
            node = match node {
                None => return Ok(None),
                Some(parent) => self.lookup(component, parent.inode).or_error()?,
            };
        }
        return Ok(node);
    }

    /// The differences between a full listing and the store: what the change log missed.
    /// Only they are applied, so the other items keep their inode and their local name.
    ///
    /// # Errors
    /// Fails when the store has no listing yet, when it belongs to another account, or when the
    /// database cannot be read.
    pub fn resync_differences(
        &self,
        items: Vec<RemoteItem>,
        root_id: &FileId,
    ) -> Result<ResyncDifferences, StateError> {
        let root = self.root_file_id().or_error()?;
        match root {
            None => return Err(StateError::NotInitialised),
            Some(stored) if stored != *root_id => {
                return Err(StateError::RootMismatch(Roots {
                    actual: root_id.clone(),
                    stored,
                }));
            }
            Some(_) => {}
        }
        let remote = reachable_in_order(items, root_id);
        let listed: HashSet<FileId> = remote.iter().map(|i| return i.id.clone()).collect();
        let local = self.tables().drive.known().or_error()?;
        let mut removed: Vec<FileId> = local
            .iter()
            .filter(|(id, _)| {
                return *id != root_id && !listed.contains(*id);
            })
            .map(|(id, _)| return id.clone())
            .collect();
        removed.sort();
        let changed = remote
            .into_iter()
            .filter(|item| {
                return local.get(&item.id).is_none_or(|known| return !known.matches(item));
            })
            .collect();
        return Ok(ResyncDifferences {
            changed,
            listed,
            removed,
        });
    }

    /// The Drive ID of the root, once the listing is loaded.
    ///
    /// # Errors
    /// Fails when the database cannot be read.
    pub fn root_file_id(&self) -> Result<Option<FileId>, StateError> {
        return self.tables().state.root_id();
    }

    /// Records that the content `key` of `inode` is now cached locally.
    ///
    /// # Errors
    /// Fails when the database cannot be written.
    pub fn set_cached(
        &mut self,
        inode: Inode,
        key: &ContentKey,
        size: u64,
    ) -> Result<(), StateError> {
        return self.atomically(|tables| {
            return tables.cache.download(inode, key, size);
        });
    }

    /// Changes the modification time only (`touch`): kept locally, not sent to Drive.
    ///
    /// # Errors
    /// Fails when the database cannot be written.
    pub fn set_modified(
        &mut self,
        inode: Inode,
        modified: SystemTime,
    ) -> Result<(), StateError> {
        return self.atomically(|tables| {
            return tables.local.set_modified(inode, to_ns(modified));
        });
    }

    /// Sets the explicit pin of `inode`. Settings inside it are reset, as on Windows: pinning
    /// or freeing a folder applies to everything it contains.
    ///
    /// # Errors
    /// Fails when the item is not visible, or when the database gives an error.
    pub fn set_pin(
        &mut self,
        inode: Inode,
        pin: Pin,
    ) -> Result<(), StateError> {
        return self.atomically(|tables| {
            return UserActions::new(tables).set_pin(inode, pin);
        });
    }

    /// Applies the states read again, and ends their doubts.
    ///
    /// # Errors
    /// Fails when the database gives an error. Then nothing changes.
    pub fn settle_doubts(
        &mut self,
        settled: &[SettledDoubt],
    ) -> Result<ApplyOutcome, StateError> {
        return self.atomically(|tables| {
            return DriveStates::new(tables).apply_each(
                DriveStates::settle_doubt,
                settled,
                |doubt| {
                    return &doubt.file_id;
                },
            );
        });
    }

    /// Conflict: the local edits of `inode` become a new local file named `conflict_name`, and the
    /// original comes back in the state `remote`.
    /// Gives `None`, and records nothing, when the store has a newer state: it is to read again.
    ///
    /// # Errors
    /// Fails when the item is unknown, or when the database gives an error.
    pub fn split_conflict(
        &mut self,
        conflict_name: &LocalName,
        inode: Inode,
        remote: &RemoteItem,
    ) -> Result<Option<ApplyOutcome>, StateError> {
        return self.atomically(|tables| {
            return DriveStates::new(tables).split_conflict(conflict_name, inode, remote);
        });
    }

    /// `inode` and everything below it.
    ///
    /// # Errors
    /// Fails when the database cannot be read.
    pub fn subtree(
        &self,
        inode: Inode,
    ) -> Result<Vec<Inode>, StateError> {
        return self.tables().local.subtree(inode);
    }

    /// Puts the changes until now on the disk: `fsync` of a file. A commit puts them there only
    /// with `synchronous = FULL`, and it takes the changes before it with it.
    ///
    /// # Errors
    /// Fails when the database cannot be written.
    pub fn sync(&self) -> Result<(), StateError> {
        self.conn.pragma_update(None, "synchronous", "FULL").or_error()?;
        let written = self.tables().state.count_sync();
        self.conn.pragma_update(None, "synchronous", "NORMAL").or_error()?;
        return written;
    }

    /// The number of calls of [`Self::sync`], for the tests.
    ///
    /// # Errors
    /// Fails when the database cannot be read.
    pub fn sync_count(&self) -> Result<u64, StateError> {
        return self.tables().state.sync_count();
    }

    /// The inodes written since the last call, deleted ones included. A write that changes
    /// nothing visible is in it too: the reader compares the states.
    pub fn take_changed(&self) -> Vec<Inode> {
        return self.journal.take();
    }

    /// Marks a cached entry as recently used (for LRU eviction).
    ///
    /// # Errors
    /// Fails when the database cannot be written.
    pub fn touch(
        &self,
        inode: Inode,
    ) -> Result<(), StateError> {
        return self.tables().cache.touch(inode);
    }

    /// The number of the deletions that the user did not confirm, without those given up.
    ///
    /// # Errors
    /// Fails when the database cannot be read.
    pub fn unconfirmed_deletions(&self) -> Result<usize, StateError> {
        return self.tables().pending.unconfirmed();
    }

    /// The number of the last write of `inode`, to detect a write during an upload.
    ///
    /// # Errors
    /// Fails when the database cannot be read.
    pub fn write_number(
        &self,
        inode: Inode,
    ) -> Result<Option<WriteNumber>, StateError> {
        return self.tables().cache.write_number(inode);
    }

    /// Runs `action` in one transaction: with an error, nothing changes.
    fn atomically<T, F>(
        &mut self,
        action: F,
    ) -> Result<T, StateError>
    where
        F: FnOnce(&Tables<'_>) -> Result<T, StateError>,
    {
        let tx = self.conn.transaction().or_error()?;
        let result = action(&Tables::new(
            &tx,
            &self.holds,
            &self.journal,
        ))
        .or_error()?;
        tx.commit().or_error()?;
        return Ok(result);
    }

    fn init(mut conn: Connection) -> Result<Self, StateError> {
        conn.pragma_update(None, "foreign_keys", "ON").or_error()?;
        conn.pragma_update(None, "journal_mode", "WAL").or_error()?;
        conn.pragma_update(None, "synchronous", "NORMAL").or_error()?;
        conn.set_prepared_statement_cache_capacity(STATEMENTS);
        // The steps of the schema run before a reader of the journal exists.
        let journal = Journal::default();
        schema::upgrade(&mut conn, &journal).or_error()?;
        return Ok(Self {
            conn,
            holds: Arc::default(),
            journal,
        });
    }

    fn tables(&self) -> Tables<'_> {
        return Tables::new(&self.conn, &self.holds, &self.journal);
    }
}

/// Runs `action` on the store, and gives the lock back before the caller uses the result.
pub fn locked<T, F>(
    store: &Mutex<Store>,
    action: F,
) -> T
where
    F: FnOnce(&mut Store) -> T,
{
    let mut state = store.lock().unwrap_or_else(PoisonError::into_inner);
    return action(&mut state);
}

/// The items reachable from the root and not in the trash, parents first.
/// Siblings are sorted by creation time then ID, so the duplicate names are always the same.
fn reachable_in_order(
    items: Vec<RemoteItem>,
    root_id: &FileId,
) -> Vec<RemoteItem> {
    let mut by_parent: HashMap<FileId, Vec<RemoteItem>> = HashMap::new();
    for item in items.into_iter().filter(|i| return !i.trashed && i.id != *root_id) {
        match item.parents.first() {
            None => {}
            Some(parent) => {
                by_parent.entry(parent.clone()).or_default().push(item);
            }
        }
    }
    let mut ordered = Vec::new();
    let mut queue = VecDeque::from([root_id.clone()]);
    while let Some(folder) = queue.pop_front() {
        let mut children = match by_parent.remove(&folder) {
            None => continue,
            Some(children) => children,
        };
        children.sort_by(|left, right| {
            return left
                .created
                .cmp(&right.created)
                .then_with(|| return left.id.cmp(&right.id));
        });
        for child in children {
            if child.kind() == NodeKind::Directory {
                queue.push_back(child.id.clone());
            }
            ordered.push(child);
        }
    }
    return ordered;
}

#[cfg(test)]
mod tests;
