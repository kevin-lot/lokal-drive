//! The table `pending_change`: what the user did, and Drive does not have yet. A row stays until
//! Drive accepts the change. The changes of an excluded item wait.

use std::time::SystemTime;

use lokaldrive_exit::OrError as _;
use md5::Digest as _;
use md5::Md5;
use rusqlite::Connection;
use rusqlite::OptionalExtension as _;
use rusqlite::Params;
use rusqlite::Row;
use rusqlite::ToSql;
use rusqlite::params;
use rusqlite::types::Assign;

use super::failure::StateError;
use super::journal::Journal;
use super::node::Node;
use super::values::Inode;
use super::values::WriteTime;
use super::values::now_secs;
use crate::api::NodeKind;
use crate::values::DriveName;
use crate::values::FileId;
use crate::values::Md5Sum;

/// SQL table of a `WITH`: the items that leave their folder of Drive before its deletion. An excluded file
/// (kind `?1`) does not: its content is here. An excluded folder can have items only on Drive.
const MOVING: &str = "moving(drive_file_id) AS (
         SELECT l.drive_file_id FROM pending_change p CROSS JOIN local_entry l ON l.inode = p.inode
         WHERE p.action = 'move' AND l.parent_inode IS NOT NULL AND l.drive_file_id IS NOT NULL
             AND NOT (l.kind = ?1 AND EXISTS (SELECT 1 FROM excluded_entry x WHERE x.inode = p.inode))
     )";
/// SQL condition on `p`: the item is not in the desktop trash, and has no name of a temporary file.
const NOT_EXCLUDED: &str = "NOT EXISTS (SELECT 1 FROM excluded_entry x WHERE x.inode = p.inode)";
/// SQL query: it starts from the pending rows. A large Drive has few of them.
pub(super) const PENDING_STATS: &str = "SELECT \
     COALESCE(SUM(p.action = 'create' AND l.kind = ?1), 0), \
     COALESCE(SUM(p.action IN ('create', 'upload') AND l.kind = ?2), 0), \
     COALESCE(SUM(CASE WHEN p.action IN ('create', 'upload') AND l.kind = ?2 THEN c.size ELSE 0 END), 0), \
     COALESCE(SUM(p.action = 'move' AND l.parent_inode IS NOT NULL), 0) \
     FROM pending_change p CROSS JOIN local_entry l ON l.inode = p.inode LEFT JOIN cache_entry c ON c.inode = p.inode \
     WHERE NOT EXISTS (SELECT 1 FROM excluded_entry x WHERE x.inode = p.inode)";
/// SQL query: the moves that can go now, oldest first. A folder above that waits too goes first: Drive
/// would refuse to put an item into its own child. The move of an excluded folder never goes: no wait.
const READY_MOVES: &str = "WITH RECURSIVE above(id, inode) AS (
         SELECT p.id, l.parent_inode FROM pending_change p JOIN local_entry l USING (inode) WHERE p.action = 'move'
         UNION
         SELECT above.id, l.parent_inode FROM above JOIN local_entry l ON l.inode = above.inode
     )
     SELECT p.inode, p.reserved_drive_id, p.sent_md5 FROM pending_change p JOIN local_entry l USING (inode)
     WHERE p.action = 'move' AND l.parent_inode IS NOT NULL
     AND NOT EXISTS (SELECT 1 FROM excluded_entry x WHERE x.inode = p.inode)
     AND p.id NOT IN (SELECT above.id FROM above JOIN pending_change w ON w.inode = above.inode
         WHERE w.action = 'create'
             OR (w.action = 'move' AND NOT EXISTS (SELECT 1 FROM excluded_entry x WHERE x.inode = w.inode)))
     ORDER BY p.id";

/// What the user did to an item.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Action {
    Create,
    Move,
    Upload,
}

impl ToSql for Action {
    fn to_sql(
        &self,
        a: Assign,
    ) -> rusqlite::Result<()> {
        match self {
            Self::Create => return "create".to_sql(a),
            Self::Move => return "move".to_sql(a),
            Self::Upload => return "upload".to_sql(a),
        }
    }
}

/// A local deletion that Drive does not have yet: the uploader moves the item to the Drive trash.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Deletion {
    pub file_id: FileId,
    /// The user accepted it, above the safety limit.
    pub is_confirmed: bool,
    /// `false`: Drive still has an item in this folder that the user moved out of it.
    pub is_ready: bool,
    pub name: DriveName,
}

/// The deletions that wait for the user: their number, and what names this exact list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HeldDeletions {
    pub count: usize,
    /// The md5 of the IDs: another list has another one, also after a restart.
    pub list: Md5Sum,
}

impl HeldDeletions {
    /// The ones of `deletions` that the user did not confirm yet.
    #[must_use = "it only counts the deletions"]
    pub fn of(deletions: &[Deletion]) -> Self {
        let mut ids: Vec<&str> = deletions
            .iter()
            .filter(|deletion| return !deletion.is_confirmed)
            .map(|deletion| return deletion.file_id.as_str())
            .collect();
        ids.sort_unstable();
        let mut hasher = Md5::new();
        for id in &ids {
            hasher.update(id);
            hasher.update([0]);
        }
        return Self {
            count: ids.len(),
            list: Md5Sum::from_bytes(hasher.finalize().into()),
        };
    }
}

/// An item with a change to send: its creation, its content or its place.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingChange {
    pub node: Node,
    /// The ID that the creation uses. Drive can have the item already, when the answer was lost.
    pub reserved_id: Option<FileId>,
    /// md5 of the content of the last upload, until Drive answers it.
    pub sent_md5: Option<Md5Sum>,
}

impl PendingChange {
    /// The creation of `node`, not tried yet.
    pub(crate) const fn creation(node: Node) -> Self {
        return Self {
            node,
            reserved_id: None,
            sent_md5: None,
        };
    }

    /// The item on Drive, or the one that a creation without an answer can have made there.
    pub(crate) fn drive_id(&self) -> Option<&FileId> {
        return self.node.file_id.as_ref().or(self.reserved_id.as_ref());
    }
}

/// Local work not on Drive yet.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PendingStats {
    pub deletions: u64,
    pub folders: u64,
    pub renames: u64,
    pub upload_bytes: u64,
    pub uploads: u64,
}

pub(super) struct PendingChanges<'store> {
    conn: &'store Connection,
    journal: &'store Journal,
}

impl<'store> PendingChanges<'store> {
    /// Forgets the changes of `inode`: the item is deleted, or it starts again as a new one.
    pub(super) fn clear(
        &self,
        inode: Inode,
    ) -> Result<(), StateError> {
        self.journal
            .write(
                self.conn,
                "DELETE FROM pending_change WHERE inode = ?1",
                [inode],
            )
            .or_error()?;
        return Ok(());
    }

    pub(super) fn confirm_deletions(&self) -> Result<(), StateError> {
        self.conn
            .execute(
                "UPDATE pending_change SET is_confirmed = 1 WHERE action = 'delete'",
                [],
            )
            .or_error()?;
        return Ok(());
    }

    /// The deletions to send, oldest first, ready or not.
    pub(super) fn deletions(&self) -> Result<Vec<Deletion>, StateError> {
        // Drive deletes what is in a folder too: the deletion waits for the items that leave it.
        let mut stmt = self
            .conn
            .prepare_cached(&format!(
                "WITH RECURSIVE {MOVING}, above(drive_file_id) AS (
                     SELECT d.drive_parent_id FROM moving JOIN drive_entry d USING (drive_file_id)
                     WHERE d.drive_parent_id IS NOT NULL
                     UNION
                     SELECT d.drive_parent_id FROM above JOIN drive_entry d USING (drive_file_id)
                     WHERE d.drive_parent_id IS NOT NULL
                 )
                 SELECT d.drive_file_id, d.name, p.is_confirmed,
                     d.drive_file_id NOT IN (SELECT drive_file_id FROM above)
                     AND NOT EXISTS (SELECT 1 FROM moving JOIN drive_entry m USING (drive_file_id)
                         WHERE m.is_doubtful = 1)
                 FROM pending_change p JOIN drive_entry d USING (drive_file_id)
                 WHERE p.action = 'delete' ORDER BY p.id"
            ))
            .or_error()?;
        let rows = stmt
            .query_map([NodeKind::File.to_db()], |row| {
                return Ok(Deletion {
                    file_id: row.get(0).or_error()?,
                    is_confirmed: row.get(2).or_error()?,
                    is_ready: row.get(3).or_error()?,
                    name: row.get(1).or_error()?,
                });
            })
            .or_error()?;
        return rows.collect::<rusqlite::Result<_>>().map_err(Into::into);
    }

    /// Drive accepted the change `action` of `inode`.
    pub(super) fn finish(
        &self,
        action: Action,
        inode: Inode,
    ) -> Result<(), StateError> {
        self.journal
            .write(
                self.conn,
                "DELETE FROM pending_change WHERE inode = ?1 AND action = ?2",
                params![inode, action],
            )
            .or_error()?;
        return Ok(());
    }

    pub(super) fn finish_deletion(
        &self,
        file_id: &FileId,
    ) -> Result<(), StateError> {
        self.conn
            .execute(
                "DELETE FROM pending_change WHERE drive_file_id = ?1",
                [file_id],
            )
            .or_error()?;
        return Ok(());
    }

    /// The changes of `from` become those of `to`: it takes its item of Drive.
    pub(super) fn hand_over(
        &self,
        from: Inode,
        to: Inode,
    ) -> Result<(), StateError> {
        self.clear(to).or_error()?;
        self.journal
            .write(
                self.conn,
                "UPDATE pending_change SET inode = ?2 WHERE inode = ?1",
                [from, to],
            )
            .or_error()?;
        return Ok(());
    }

    pub(super) fn is_deleted(
        &self,
        file_id: &FileId,
    ) -> Result<bool, StateError> {
        return self
            .conn
            .prepare_cached("SELECT 1 FROM pending_change WHERE drive_file_id = ?1")
            .or_error()?
            .exists([file_id])
            .map_err(Into::into);
    }

    /// Whether the deletion of a folder above `file_id` takes it to the Drive trash too, or did it. It does
    /// not take what is in a folder that leaves before it.
    pub(super) fn is_deleted_above(
        &self,
        file_id: &FileId,
    ) -> Result<bool, StateError> {
        return self
            .conn
            .prepare_cached(&format!(
                "WITH RECURSIVE {MOVING}, above(drive_file_id) AS (
                     SELECT drive_parent_id FROM drive_entry
                     WHERE drive_file_id = ?2 AND drive_file_id NOT IN (SELECT drive_file_id FROM moving)
                     UNION
                     SELECT d.drive_parent_id FROM above JOIN drive_entry d USING (drive_file_id)
                     WHERE d.drive_file_id NOT IN (SELECT drive_file_id FROM moving)
                 )
                 SELECT 1 FROM above JOIN drive_entry d USING (drive_file_id)
                 LEFT JOIN pending_change p ON p.drive_file_id = d.drive_file_id
                 WHERE d.is_trashed = 1 OR p.id IS NOT NULL"
            ))
            .or_error()?
            .exists(params![NodeKind::File.to_db(), file_id])
            .map_err(Into::into);
    }

    /// Whether the deletion that takes `file_id` to the Drive trash is still to send: its own, or the
    /// one of a folder above it ([`Self::is_deleted_above`]).
    pub(super) fn is_deletion_waiting(
        &self,
        file_id: &FileId,
    ) -> Result<bool, StateError> {
        return self
            .conn
            .prepare_cached(&format!(
                "WITH RECURSIVE {MOVING}, above(drive_file_id) AS (
                     SELECT ?2
                     UNION
                     SELECT d.drive_parent_id FROM above JOIN drive_entry d USING (drive_file_id)
                     WHERE d.drive_file_id NOT IN (SELECT drive_file_id FROM moving)
                 )
                 SELECT 1 FROM pending_change p JOIN above USING (drive_file_id)"
            ))
            .or_error()?
            .exists(params![NodeKind::File.to_db(), file_id])
            .map_err(Into::into);
    }

    /// Latest write among the files that wait for their upload.
    pub(super) fn last_write(&self) -> Result<Option<WriteTime>, StateError> {
        return self
            .conn
            .query_row(
                &format!(
                    "SELECT MAX(c.last_write) FROM pending_change p JOIN cache_entry c USING (inode) \
                     WHERE p.action IN ('create', 'upload') AND {NOT_EXCLUDED}"
                ),
                [],
                |row| return row.get(0),
            )
            .map_err(Into::into);
    }

    pub(super) const fn new(
        conn: &'store Connection,
        journal: &'store Journal,
    ) -> Self {
        return Self { conn, journal };
    }

    /// Notes the md5 of the content that an upload sends now.
    pub(super) fn note_sent(
        &self,
        inode: Inode,
        sent_md5: Md5Sum,
    ) -> Result<(), StateError> {
        self.journal
            .write(
                self.conn,
                "UPDATE pending_change SET sent_md5 = ?2 WHERE inode = ?1 AND action IN ('create', 'upload')",
                params![inode, sent_md5],
            )
            .or_error()?;
        return Ok(());
    }

    /// The creations of folders that can go now: Drive has the folder above.
    pub(super) fn ready_folders(&self) -> Result<Vec<ReadyChange>, StateError> {
        return self.ready(
            &format!(
                "SELECT p.inode, p.reserved_drive_id, p.sent_md5 FROM pending_change p \
                 JOIN local_entry l USING (inode) JOIN local_entry f ON f.inode = l.parent_inode \
                 WHERE p.action = 'create' AND l.kind = ?1 AND f.drive_file_id IS NOT NULL AND {NOT_EXCLUDED} \
                 ORDER BY p.id"
            ),
            [NodeKind::Directory.to_db()],
        );
    }

    pub(super) fn ready_moves(&self) -> Result<Vec<ReadyChange>, StateError> {
        return self.ready(READY_MOVES, []);
    }

    /// The contents that can go now: no write since `idle_since`, and Drive has the folder of a new
    /// file. An edited file can be in a folder of Drive that the store does not know.
    pub(super) fn ready_uploads(
        &self,
        idle_since: SystemTime,
    ) -> Result<Vec<ReadyChange>, StateError> {
        return self.ready(
            &format!(
                "SELECT p.inode, p.reserved_drive_id, p.sent_md5 FROM pending_change p \
                 JOIN local_entry l USING (inode) LEFT JOIN local_entry f ON f.inode = l.parent_inode \
                 LEFT JOIN cache_entry c ON c.inode = p.inode \
                 WHERE l.kind = ?1 AND (p.action = 'upload' OR (p.action = 'create' AND f.drive_file_id IS NOT NULL)) \
                 AND (c.last_write IS NULL OR c.last_write <= ?2) AND {NOT_EXCLUDED} ORDER BY p.id"
            ),
            params![
                NodeKind::File.to_db(),
                WriteTime::of(idle_since)
            ],
        );
    }

    /// Notes the ID of the creation of `inode`. Gives `false` when the item has no creation any more.
    pub(super) fn reserve(
        &self,
        file_id: &FileId,
        inode: Inode,
    ) -> Result<bool, StateError> {
        let changed = self
            .journal
            .write(
                self.conn,
                "UPDATE pending_change SET reserved_drive_id = ?2 WHERE inode = ?1 AND action = 'create'",
                params![inode, file_id],
            )
            .or_error()?;
        return Ok(changed > 0);
    }

    /// The new item whose creation uses the ID `file_id`.
    pub(super) fn reserved_by(
        &self,
        file_id: &FileId,
    ) -> Result<Option<Inode>, StateError> {
        return self
            .conn
            .prepare_cached("SELECT inode FROM pending_change WHERE reserved_drive_id = ?1")
            .or_error()?
            .query_row([file_id], |row| return row.get(0))
            .optional()
            .map_err(Into::into);
    }

    /// The ID that the creation of `inode` uses, when its request started.
    pub(super) fn reserved_id(
        &self,
        inode: Inode,
    ) -> Result<Option<FileId>, StateError> {
        let found: Option<Option<FileId>> = self
            .conn
            .prepare_cached("SELECT reserved_drive_id FROM pending_change WHERE inode = ?1 AND action = 'create'")
            .or_error()?
            .query_row([inode], |row| return row.get(0))
            .optional()
            .or_error()?;
        return Ok(found.flatten());
    }

    pub(super) fn stats(&self) -> Result<PendingStats, StateError> {
        let deletions = self
            .conn
            .query_row(
                "SELECT COUNT(*) FROM pending_change WHERE action = 'delete'",
                [],
                |row| return row.get(0),
            )
            .or_error()?;
        return self
            .conn
            .query_row(
                PENDING_STATS,
                params![
                    NodeKind::Directory.to_db(),
                    NodeKind::File.to_db()
                ],
                |row| {
                    return Ok(PendingStats {
                        deletions,
                        folders: row.get(0).or_error()?,
                        renames: row.get(3).or_error()?,
                        upload_bytes: row.get(2).or_error()?,
                        uploads: row.get(1).or_error()?,
                    });
                },
            )
            .map_err(Into::into);
    }

    /// The user deleted the item `file_id` of Drive. A deletion made again is to confirm again.
    pub(super) fn to_delete(
        &self,
        file_id: &FileId,
    ) -> Result<(), StateError> {
        self.conn
            .execute(
                "INSERT INTO pending_change (action, drive_file_id, created_at) VALUES ('delete', ?1, ?2) \
                 ON CONFLICT (drive_file_id) DO UPDATE SET is_confirmed = 0, attempts = 0, error = NULL",
                params![file_id, now_secs()],
            )
            .or_error()?;
        return Ok(());
    }

    /// The user did `action` on `inode`. A new action takes the place of the same one before it, and
    /// forgets its failures. `name`: the one that Drive gets.
    pub(super) fn to_send(
        &self,
        action: Action,
        inode: Inode,
        name: Option<&DriveName>,
    ) -> Result<(), StateError> {
        self.journal
            .write(
                self.conn,
                "INSERT INTO pending_change (action, inode, drive_name, created_at) VALUES (?1, ?2, ?3, ?4) \
                 ON CONFLICT (inode, action) DO UPDATE SET \
                     drive_name = excluded.drive_name, attempts = 0, error = NULL",
                params![action, inode, name, now_secs()],
            )
            .or_error()?;
        return Ok(());
    }

    fn ready<P>(
        &self,
        sql: &str,
        values: P,
    ) -> Result<Vec<ReadyChange>, StateError>
    where
        P: Params,
    {
        let mut stmt = self.conn.prepare_cached(sql).or_error()?;
        let rows = stmt.query_map(values, ReadyChange::from_row).or_error()?;
        return rows.collect::<rusqlite::Result<_>>().map_err(Into::into);
    }
}

/// The row of a change that can go now.
pub(super) struct ReadyChange {
    pub inode: Inode,
    pub reserved_id: Option<FileId>,
    pub sent_md5: Option<Md5Sum>,
}

impl ReadyChange {
    fn from_row(row: &Row<'_>) -> rusqlite::Result<Self> {
        return Ok(Self {
            inode: row.get(0).or_error()?,
            reserved_id: row.get(1).or_error()?,
            sent_md5: row.get(2).or_error()?,
        });
    }
}
