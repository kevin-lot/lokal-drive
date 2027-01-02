//! The table `excluded_entry`: the local items that are not sent to Drive. They are in the desktop
//! trash, or they have the name of a temporary file. Their pending changes wait.

use lokaldrive_exit::OrError as _;
use rusqlite::Connection;
use rusqlite::OptionalExtension as _;
use rusqlite::params;

use super::failure::StateError;
use super::journal::Journal;
use super::values::Inode;
use crate::values::FileId;

pub(super) struct ExcludedEntries<'store> {
    conn: &'store Connection,
    journal: &'store Journal,
}

impl<'store> ExcludedEntries<'store> {
    pub(super) fn get(
        &self,
        inode: Inode,
    ) -> Result<Option<Exclusion>, StateError> {
        return self
            .conn
            .prepare_cached("SELECT drive_file_id, has_local_work FROM excluded_entry WHERE inode = ?1")
            .or_error()?
            .query_row([inode], |row| {
                return Ok(Exclusion {
                    file_id: row.get(0).or_error()?,
                    has_local_work: row.get(1).or_error()?,
                });
            })
            .optional()
            .map_err(Into::into);
    }

    pub(super) fn has(
        &self,
        inode: Inode,
    ) -> Result<bool, StateError> {
        let found = self.get(inode).or_error()?;
        return Ok(found.is_some());
    }

    /// The item goes back to Drive, or its exclusion goes to another item.
    pub(super) fn include(
        &self,
        inode: Inode,
    ) -> Result<(), StateError> {
        self.journal
            .write(
                self.conn,
                "DELETE FROM excluded_entry WHERE inode = ?1",
                [inode],
            )
            .or_error()?;
        return Ok(());
    }

    /// Whether the deletion of `file_id` is still to send: its own, or the one of a folder that went
    /// to the desktop trash with it.
    pub(super) fn is_deletion_waiting(
        &self,
        file_id: &FileId,
    ) -> Result<bool, StateError> {
        return self
            .conn
            .prepare_cached(
                "WITH RECURSIVE up(inode, drive_file_id) AS (
                     SELECT NULL, ?1
                     UNION
                     SELECT inode, drive_file_id FROM excluded_entry WHERE drive_file_id = ?1
                     UNION
                     SELECT l.parent_inode, x.drive_file_id FROM up JOIN local_entry l ON l.inode = up.inode
                         JOIN excluded_entry x ON x.inode = l.parent_inode
                 )
                 SELECT 1 FROM pending_change p JOIN up ON p.drive_file_id = up.drive_file_id",
            )
            .or_error()?
            .exists([file_id])
            .map_err(Into::into);
    }

    /// An item of the desktop trash was written there.
    pub(super) fn mark_written(
        &self,
        inode: Inode,
    ) -> Result<(), StateError> {
        self.journal
            .write(
                self.conn,
                "UPDATE excluded_entry SET has_local_work = 1 WHERE inode = ?1 AND drive_file_id IS NOT NULL",
                [inode],
            )
            .or_error()?;
        return Ok(());
    }

    pub(super) const fn new(
        conn: &'store Connection,
        journal: &'store Journal,
    ) -> Self {
        return Self { conn, journal };
    }

    /// The copy in the desktop trash of the item `file_id` of Drive.
    pub(super) fn trash_copy_of(
        &self,
        file_id: &FileId,
    ) -> Result<Option<Inode>, StateError> {
        return self
            .conn
            .prepare_cached("SELECT inode FROM excluded_entry WHERE drive_file_id = ?1")
            .or_error()?
            .query_row([file_id], |row| return row.get(0))
            .optional()
            .map_err(Into::into);
    }

    pub(super) fn write(
        &self,
        exclusion: &Exclusion,
        inode: Inode,
    ) -> Result<(), StateError> {
        self.journal
            .write(
                self.conn,
                "INSERT OR REPLACE INTO excluded_entry (inode, drive_file_id, has_local_work) VALUES (?1, ?2, ?3)",
                params![
                    inode,
                    exclusion.file_id,
                    exclusion.has_local_work
                ],
            )
            .or_error()?;
        return Ok(());
    }
}

/// Why and how an item is not sent. The default: it was made with the name of a temporary file, or
/// in the desktop trash.
#[derive(Default)]
pub(super) struct Exclusion {
    /// The item of Drive that a copy in the desktop trash was.
    pub file_id: Option<FileId>,
    /// The copy has something that Drive never had: it goes to Drive if its folder comes back.
    pub has_local_work: bool,
}
