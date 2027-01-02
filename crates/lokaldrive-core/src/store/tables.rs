//! The tables of the local state, for one transaction. Each table has one owner, and only this owner
//! writes it. `UserActions` and `DriveStates` call the owners.

use lokaldrive_exit::OrError as _;
use rusqlite::Connection;

use super::cache_entry::CacheEntries;
use super::drive_entry::DriveEntries;
use super::excluded_entry::ExcludedEntries;
use super::failure::StateError;
use super::journal::Journal;
use super::local_entry::LocalEntries;
use super::node::Nodes;
use super::pending_change::ChangeId;
use super::pending_change::PendingChange;
use super::pending_change::PendingChanges;
use super::sync_state::SyncState;
use crate::holds::Holds;

pub(super) struct Tables<'store> {
    pub cache: CacheEntries<'store>,
    pub conn: &'store Connection,
    pub drive: DriveEntries<'store>,
    pub excluded: ExcludedEntries<'store>,
    /// The contents in use: a change of Drive must not lose them.
    pub holds: &'store Holds,
    pub journal: &'store Journal,
    pub local: LocalEntries<'store>,
    pub nodes: Nodes<'store>,
    pub pending: PendingChanges<'store>,
    pub state: SyncState<'store>,
}

impl<'store> Tables<'store> {
    /// Takes the parts of a `Store`, not the `Store`: a transaction borrows its connection.
    pub(super) const fn new(
        conn: &'store Connection,
        holds: &'store Holds,
        journal: &'store Journal,
    ) -> Self {
        return Self {
            cache: CacheEntries::new(conn, journal),
            conn,
            drive: DriveEntries::new(conn),
            excluded: ExcludedEntries::new(conn, journal),
            holds,
            journal,
            local: LocalEntries::new(conn, journal),
            nodes: Nodes::new(conn, LocalEntries::new(conn, journal)),
            pending: PendingChanges::new(conn, journal),
            state: SyncState::new(conn),
        };
    }

    /// The full form of the change `id`.
    pub(super) fn pending_change(
        &self,
        id: ChangeId,
    ) -> Result<Option<PendingChange>, StateError> {
        let details = match self.pending.details(id).or_error()? {
            None => return Ok(None),
            Some(details) => details,
        };
        return Ok(Some(PendingChange {
            node: self.nodes.require(details.inode).or_error()?,
            reserved_id: details.reserved_id,
            sent_md5: details.sent_md5,
        }));
    }
}
