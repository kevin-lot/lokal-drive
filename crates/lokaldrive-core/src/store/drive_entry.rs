//! The table `drive_entry`: the last state that Drive gave of each item.

use std::collections::HashMap;

use lokaldrive_exit::OrError as _;
use rusqlite::Connection;
use rusqlite::Row;
use rusqlite::params;

use super::failure::StateError;
use super::values::now_ns;
use super::values::to_ns;
use crate::api::RemoteItem;
use crate::values::DriveName;
use crate::values::DriveVersion;
use crate::values::FileId;
use crate::values::Md5Sum;
use crate::values::MimeType;

/// SQL condition: nothing needs the row any more.
const UNUSED: &str = "NOT EXISTS (SELECT 1 FROM local_entry l WHERE l.drive_file_id = drive_entry.drive_file_id) \
     AND NOT EXISTS (SELECT 1 FROM excluded_entry x WHERE x.drive_file_id = drive_entry.drive_file_id) \
     AND NOT EXISTS (SELECT 1 FROM pending_change p WHERE p.drive_file_id = drive_entry.drive_file_id) \
     AND NOT EXISTS (SELECT 1 FROM pending_change p WHERE p.reserved_drive_id = drive_entry.drive_file_id) \
     AND NOT EXISTS (SELECT 1 FROM sync_state s WHERE s.root_drive_id = drive_entry.drive_file_id)";

pub(super) struct DriveEntries<'store> {
    conn: &'store Connection,
}

impl<'store> DriveEntries<'store> {
    /// The creation of `created` got no answer: Drive can have the item, and a deletion needs its row.
    pub(super) fn expect(
        &self,
        created: &ExpectedItem<'_>,
    ) -> Result<(), StateError> {
        self.conn
            .prepare_cached(
                "INSERT OR IGNORE INTO drive_entry (drive_file_id, drive_parent_id, name, mime_type, modified_ns) \
                 VALUES (?1, ?2, ?3, ?4, ?5)",
            )
            .or_error()?
            .execute(params![
                created.file_id,
                created.parent_id,
                created.name,
                created.mime_type,
                now_ns()
            ])
            .or_error()?;
        return Ok(());
    }

    /// Deletes the row of `file_id`, if nothing needs it.
    pub(super) fn forget(
        &self,
        file_id: &FileId,
    ) -> Result<(), StateError> {
        self.conn
            .prepare_cached(&format!(
                "DELETE FROM drive_entry WHERE drive_file_id = ?1 AND {UNUSED}"
            ))
            .or_error()?
            .execute([file_id])
            .or_error()?;
        return Ok(());
    }

    /// Deletes the rows that nothing needs: the items that went to the Drive trash.
    pub(super) fn forget_unused(&self) -> Result<(), StateError> {
        self.conn
            .execute(
                &format!("DELETE FROM drive_entry WHERE is_doubtful = 0 AND {UNUSED}"),
                [],
            )
            .or_error()?;
        return Ok(());
    }

    /// The items whose state is to read again.
    pub(super) fn in_doubt(&self) -> Result<Vec<FileId>, StateError> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT drive_file_id FROM drive_entry WHERE is_doubtful = 1 ORDER BY rowid")
            .or_error()?;
        let rows = stmt.query_map([], |row| return row.get(0)).or_error()?;
        return rows.collect::<rusqlite::Result<_>>().map_err(Into::into);
    }

    /// Whether the store has a newer state of `item`. The answers of Drive do not come in the order
    /// of its changes.
    pub(super) fn is_outdated(
        &self,
        item: &RemoteItem,
    ) -> Result<bool, StateError> {
        return self
            .conn
            .prepare_cached("SELECT 1 FROM drive_entry WHERE drive_file_id = ?1 AND version > ?2")
            .or_error()?
            .exists(params![item.id, item.version])
            .map_err(Into::into);
    }

    pub(super) fn is_trashed(
        &self,
        file_id: &FileId,
    ) -> Result<bool, StateError> {
        return self
            .conn
            .prepare_cached("SELECT 1 FROM drive_entry WHERE drive_file_id = ?1 AND is_trashed = 1")
            .or_error()?
            .exists([file_id])
            .map_err(Into::into);
    }

    /// The state of each item that the folder shows, to compare it with a listing.
    pub(super) fn known(&self) -> Result<HashMap<FileId, KnownItem>, StateError> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT d.drive_file_id, d.drive_parent_id, d.name, d.mime_type, d.md5, d.version, d.modified_ns, \
                 d.shortcut_target, l.parent_inode IS NOT NULL \
                 FROM local_entry l JOIN drive_entry d ON d.drive_file_id = l.drive_file_id",
            )
            .or_error()?;
        let rows = stmt
            .query_map([], |row| {
                let file_id = row.get(0).or_error()?;
                return Ok((
                    file_id,
                    KnownItem::from_row(row).or_error()?,
                ));
            })
            .or_error()?;
        return rows.collect::<rusqlite::Result<_>>().map_err(Into::into);
    }

    /// The state of `file_id` is to read again: the one that Drive gave can be older than a deletion.
    pub(super) fn mark_doubtful(
        &self,
        file_id: &FileId,
    ) -> Result<(), StateError> {
        self.conn
            .prepare_cached("UPDATE drive_entry SET is_doubtful = 1 WHERE drive_file_id = ?1")
            .or_error()?
            .execute([file_id])
            .or_error()?;
        return Ok(());
    }

    /// Drive has the item in its trash, in the state `version`. `None`: Drive has no item any more.
    pub(super) fn mark_trashed(
        &self,
        file_id: &FileId,
        version: Option<DriveVersion>,
    ) -> Result<(), StateError> {
        self.conn
            .prepare_cached(
                "UPDATE drive_entry SET is_trashed = 1, version = COALESCE(?2, version) WHERE drive_file_id = ?1",
            )
            .or_error()?
            .execute(params![file_id, version])
            .or_error()?;
        return Ok(());
    }

    /// The item `file_id`, then the folders above it on Drive.
    pub(super) fn lineage(
        &self,
        file_id: &FileId,
    ) -> Result<Vec<FileId>, StateError> {
        let mut stmt = self
            .conn
            .prepare_cached(
                "WITH RECURSIVE above(drive_file_id) AS (
                     SELECT ?1
                     UNION
                     SELECT d.drive_parent_id FROM above JOIN drive_entry d USING (drive_file_id)
                     WHERE d.drive_parent_id IS NOT NULL
                 )
                 SELECT drive_file_id FROM above",
            )
            .or_error()?;
        let rows = stmt.query_map([file_id], |row| return row.get(0)).or_error()?;
        return rows.collect::<rusqlite::Result<_>>().map_err(Into::into);
    }

    pub(super) const fn new(conn: &'store Connection) -> Self {
        return Self { conn };
    }

    pub(super) fn settle(
        &self,
        file_id: &FileId,
    ) -> Result<(), StateError> {
        self.conn
            .prepare_cached("UPDATE drive_entry SET is_doubtful = 0 WHERE drive_file_id = ?1")
            .or_error()?
            .execute([file_id])
            .or_error()?;
        return Ok(());
    }

    /// Records the state `item`. A doubt stays until [`Self::settle`].
    pub(super) fn write(
        &self,
        item: &RemoteItem,
    ) -> Result<(), StateError> {
        self.conn
            .prepare_cached(
                "INSERT INTO drive_entry (drive_file_id, drive_parent_id, name, mime_type, size, md5, version, \
                 modified_ns, shortcut_target, is_trashed) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10) \
                 ON CONFLICT (drive_file_id) DO UPDATE SET drive_parent_id = excluded.drive_parent_id, \
                 name = excluded.name, mime_type = excluded.mime_type, size = excluded.size, md5 = excluded.md5, \
                 version = excluded.version, modified_ns = excluded.modified_ns, \
                 shortcut_target = excluded.shortcut_target, is_trashed = excluded.is_trashed",
            )
            .or_error()?
            .execute(params![
                item.id,
                item.parents.first(),
                item.name,
                item.mime_type,
                item.size,
                item.md5,
                item.version,
                to_ns(item.modified),
                item.shortcut_target,
                item.trashed,
            ])
            .or_error()?;
        return Ok(());
    }

    /// [`Self::write`], only when the store knows the item: Drive tells of items that are not in My Drive.
    pub(super) fn write_known(
        &self,
        item: &RemoteItem,
    ) -> Result<(), StateError> {
        let is_known = self
            .conn
            .prepare_cached("SELECT 1 FROM drive_entry WHERE drive_file_id = ?1")
            .or_error()?
            .exists([&item.id])
            .or_error()?;
        if is_known {
            return self.write(item);
        }
        return Ok(());
    }
}

/// An item that Drive can have: its creation got no answer.
pub(super) struct ExpectedItem<'item> {
    pub file_id: &'item FileId,
    pub mime_type: &'item MimeType,
    pub name: &'item DriveName,
    pub parent_id: Option<&'item FileId>,
}

/// What the store knows about an item, to detect differences with a listing.
pub(super) struct KnownItem {
    is_attached: bool,
    md5: Option<Md5Sum>,
    mime_type: MimeType,
    modified_ns: i64,
    name: DriveName,
    parent_id: Option<FileId>,
    shortcut_target: Option<FileId>,
    version: Option<DriveVersion>,
}

impl KnownItem {
    pub(super) fn matches(
        &self,
        item: &RemoteItem,
    ) -> bool {
        return self.is_attached
            && self.parent_id.as_ref() == item.parents.first()
            && self.name == item.name
            && self.mime_type == item.mime_type
            && self.md5 == item.md5
            && self.version == item.version
            && self.modified_ns == to_ns(item.modified)
            && self.shortcut_target == item.shortcut_target;
    }

    /// A row of [`DriveEntries::known`].
    fn from_row(row: &Row<'_>) -> rusqlite::Result<Self> {
        return Ok(Self {
            is_attached: row.get(8).or_error()?,
            md5: row.get(4).or_error()?,
            mime_type: row.get(3).or_error()?,
            modified_ns: row.get(6).or_error()?,
            name: row.get(2).or_error()?,
            parent_id: row.get(1).or_error()?,
            shortcut_target: row.get(7).or_error()?,
            version: row.get(5).or_error()?,
        });
    }
}
