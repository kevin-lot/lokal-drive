//! The table `pending_change`: what the user did, and Drive does not have yet. A row stays until
//! Drive accepts the change. The changes of an excluded item wait.

use lokaldrive_exit::OrError as _;
use md5::Digest as _;
use md5::Md5;
use rusqlite::Connection;
use rusqlite::OptionalExtension as _;
use rusqlite::Row;
use rusqlite::ToSql;
use rusqlite::params;
use rusqlite::types::Assign;
use rusqlite::types::FromSql;
use rusqlite::types::FromSqlError;
use rusqlite::types::FromSqlResult;
use rusqlite::types::ValueRef;

use super::failure::StateError;
use super::journal::Journal;
use super::node::Node;
use super::values::Inode;
use super::values::WriteNumber;
use super::values::WriteTime;
use super::values::now_secs;
use crate::api::NodeKind;
use crate::diagnosis::FailureReason;
use crate::diagnosis::ItemFailure;
use crate::diagnosis::MAX_ATTEMPTS;
use crate::values::DriveName;
use crate::values::FileId;
use crate::values::Md5Sum;
use crate::worker::Job;

/// SQL query: the changes given up, with the number of the changes that wait for each one. A creation or
/// a move holds the new items and the moves below it. A move holds the deletions of the folders it leaves.
const GIVEN_UP: &str = "WITH RECURSIVE above(id, inode) AS (
         SELECT p.id, l.parent_inode FROM pending_change p JOIN local_entry l USING (inode)
         WHERE p.action IN ('create', 'move') AND NOT EXISTS (SELECT 1 FROM excluded_entry x WHERE x.inode = p.inode)
         UNION
         SELECT above.id, l.parent_inode FROM above JOIN local_entry l ON l.inode = above.inode
     ), left_folder(id, drive_file_id) AS (
         SELECT p.id, d.drive_parent_id FROM pending_change p JOIN local_entry l USING (inode)
         JOIN drive_entry d ON d.drive_file_id = l.drive_file_id WHERE p.action = 'move' AND p.error IS NOT NULL
         UNION
         SELECT left_folder.id, d.drive_parent_id FROM left_folder JOIN drive_entry d USING (drive_file_id)
     )
     SELECT COALESCE(l.name, p.drive_name, l.plain_name, d.name), p.error,
         (SELECT COUNT(*) FROM above WHERE above.inode = p.inode AND p.action IN ('create', 'move'))
         + (SELECT COUNT(*) FROM left_folder JOIN pending_change w USING (drive_file_id) WHERE left_folder.id = p.id)
     FROM pending_change p LEFT JOIN local_entry l ON l.inode = p.inode
     LEFT JOIN drive_entry d ON d.drive_file_id = p.drive_file_id
     WHERE p.error IS NOT NULL AND NOT EXISTS (SELECT 1 FROM excluded_entry x WHERE x.inode = p.inode)
     ORDER BY p.id";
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
/// SQL query: the creations, the contents and the moves that can go now, oldest first. `?1`: the kind of a
/// file. `?2`: the last write of a file before this time. `?3`: one change only, or all.
/// - A creation waits for the folder above: Drive must have it. An edited file does not.
/// - A move waits for the changes of the folders above: Drive refuses to put an item into its own child.
///   The move of an excluded folder never goes: no wait.
const READY: &str = "WITH RECURSIVE above(id, inode) AS (
         SELECT p.id, l.parent_inode FROM pending_change p JOIN local_entry l USING (inode)
         WHERE p.action = 'move' AND (?3 IS NULL OR p.id = ?3)
         UNION
         SELECT above.id, l.parent_inode FROM above JOIN local_entry l ON l.inode = above.inode
     )
     SELECT p.id, p.action, p.inode, p.drive_name, l.parent_inode, c.write_number,
         COALESCE(l.name, p.drive_name, l.plain_name) AS name,
         CASE WHEN p.action != 'move' AND l.kind = ?1 THEN COALESCE(c.size, 0) END AS size
     FROM pending_change p JOIN local_entry l USING (inode) LEFT JOIN local_entry f ON f.inode = l.parent_inode
     LEFT JOIN cache_entry c ON c.inode = p.inode
     WHERE (?3 IS NULL OR p.id = ?3) AND p.error IS NULL
     AND NOT EXISTS (SELECT 1 FROM excluded_entry x WHERE x.inode = p.inode)
     AND CASE p.action
         WHEN 'create' THEN f.drive_file_id IS NOT NULL AND (c.last_write IS NULL OR c.last_write <= ?2)
         WHEN 'upload' THEN c.last_write IS NULL OR c.last_write <= ?2
         WHEN 'move' THEN l.parent_inode IS NOT NULL
             AND p.id NOT IN (SELECT above.id FROM above JOIN pending_change w ON w.inode = above.inode
                 WHERE w.action = 'create'
                     OR (w.action = 'move' AND NOT EXISTS (SELECT 1 FROM excluded_entry x WHERE x.inode = w.inode)))
         ELSE 0 END
     ORDER BY p.id";

/// What the user did to an item.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Create,
    Delete,
    Move,
    Upload,
}

impl FromSql for Action {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        match value.as_str().or_error()? {
            "create" => return Ok(Self::Create),
            "delete" => return Ok(Self::Delete),
            "move" => return Ok(Self::Move),
            "upload" => return Ok(Self::Upload),
            _ => return Err(FromSqlError::InvalidType),
        }
    }
}

impl ToSql for Action {
    fn to_sql(
        &self,
        a: Assign,
    ) -> rusqlite::Result<()> {
        match self {
            Self::Create => return "create".to_sql(a),
            Self::Delete => return "delete".to_sql(a),
            Self::Move => return "move".to_sql(a),
            Self::Upload => return "upload".to_sql(a),
        }
    }
}

/// The number of a change in the queue. A new change has a larger one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ChangeId(i64);

impl FromSql for ChangeId {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        return i64::column_result(value).map(Self);
    }
}

impl ToSql for ChangeId {
    fn to_sql(
        &self,
        a: Assign,
    ) -> rusqlite::Result<()> {
        return self.0.to_sql(a);
    }
}

/// The item of a change.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ChangeTarget {
    /// A deleted item: only Drive has it.
    Drive(FileId),
    Local(Inode),
}

/// A local deletion that Drive does not have yet: the uploader moves the item to the Drive trash.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Deletion {
    pub file_id: FileId,
    pub id: ChangeId,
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

/// A change that can go now. Two readings are equal until the user changes the item again.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QueuedChange {
    pub action: Action,
    /// The new name for Drive.
    pub drive_name: Option<DriveName>,
    pub id: ChangeId,
    pub name: String,
    pub parent_inode: Option<Inode>,
    /// The bytes of the content to send. `None` without a content.
    pub size: Option<u64>,
    pub target: ChangeTarget,
    pub write_number: Option<WriteNumber>,
}

impl QueuedChange {
    fn from_row(row: &Row<'_>) -> rusqlite::Result<Self> {
        return Ok(Self {
            action: row.get("action").or_error()?,
            drive_name: row.get("drive_name").or_error()?,
            id: row.get("id").or_error()?,
            name: row.get("name").or_error()?,
            parent_inode: row.get("parent_inode").or_error()?,
            size: row.get("size").or_error()?,
            target: ChangeTarget::Local(row.get("inode").or_error()?),
            write_number: row.get("write_number").or_error()?,
        });
    }
}

impl From<Deletion> for QueuedChange {
    fn from(deletion: Deletion) -> Self {
        return Self {
            action: Action::Delete,
            drive_name: None,
            id: deletion.id,
            name: deletion.name.to_string(),
            parent_inode: None,
            size: None,
            target: ChangeTarget::Drive(deletion.file_id),
            write_number: None,
        };
    }
}

impl Job for QueuedChange {
    type Id = ChangeId;
    type Target = ChangeTarget;

    fn id(&self) -> ChangeId {
        return self.id;
    }

    fn name(&self) -> String {
        return self.name.clone();
    }

    fn size(&self) -> Option<u64> {
        return self.size;
    }

    fn target(&self) -> ChangeTarget {
        return self.target.clone();
    }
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

    /// Confirms the deletions of [`Self::deletions`]. The user did not see those given up.
    pub(super) fn confirm_deletions(&self) -> Result<(), StateError> {
        self.conn
            .execute(
                "UPDATE pending_change SET is_confirmed = 1 WHERE action = 'delete' AND error IS NULL",
                [],
            )
            .or_error()?;
        return Ok(());
    }

    /// The row of the change `id`: what its request needs.
    pub(super) fn details(
        &self,
        id: ChangeId,
    ) -> Result<Option<ChangeDetails>, StateError> {
        return self
            .conn
            .prepare_cached("SELECT inode, reserved_drive_id, sent_md5 FROM pending_change WHERE id = ?1")
            .or_error()?
            .query_row([id], |row| {
                return Ok(ChangeDetails {
                    inode: row.get(0).or_error()?,
                    reserved_id: row.get(1).or_error()?,
                    sent_md5: row.get(2).or_error()?,
                });
            })
            .optional()
            .map_err(Into::into);
    }

    /// The deletions to send, oldest first, ready or not, without those given up: all, or only `id`.
    pub(super) fn deletions(
        &self,
        id: Option<ChangeId>,
    ) -> Result<Vec<Deletion>, StateError> {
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
                         WHERE m.is_doubtful = 1), p.id
                 FROM pending_change p JOIN drive_entry d USING (drive_file_id)
                 WHERE p.action = 'delete' AND p.error IS NULL AND (?2 IS NULL OR p.id = ?2) ORDER BY p.id"
            ))
            .or_error()?;
        let rows = stmt
            .query_map(
                params![NodeKind::File.to_db(), id],
                |row| {
                    return Ok(Deletion {
                        file_id: row.get(0).or_error()?,
                        id: row.get(4).or_error()?,
                        is_confirmed: row.get(2).or_error()?,
                        is_ready: row.get(3).or_error()?,
                        name: row.get(1).or_error()?,
                    });
                },
            )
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

    /// Forgets all the failures: the changes given up go again.
    pub(super) fn forget_failures(&self) -> Result<(), StateError> {
        self.conn
            .execute(
                "UPDATE pending_change SET attempts = 0, error = NULL WHERE attempts > 0",
                [],
            )
            .or_error()?;
        return Ok(());
    }

    pub(super) fn given_up(&self) -> Result<Vec<ItemFailure>, StateError> {
        let mut stmt = self.conn.prepare_cached(GIVEN_UP).or_error()?;
        let rows = stmt
            .query_map([], |row| {
                let code: String = row.get(1).or_error()?;
                return Ok(ItemFailure {
                    name: row.get(0).or_error()?,
                    needs_user: true,
                    reason: FailureReason::from_code(&code),
                    waiting: row.get(2).or_error()?,
                });
            })
            .or_error()?;
        return rows.collect::<rusqlite::Result<_>>().map_err(Into::into);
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

    pub(super) fn has(
        &self,
        inode: Inode,
    ) -> Result<bool, StateError> {
        return self
            .conn
            .prepare_cached("SELECT 1 FROM pending_change WHERE inode = ?1")
            .or_error()?
            .exists([inode])
            .map_err(Into::into);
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

    pub(super) const fn new(
        conn: &'store Connection,
        journal: &'store Journal,
    ) -> Self {
        return Self { conn, journal };
    }

    /// The first write after `idle_since` among the files to send.
    pub(super) fn next_write(
        &self,
        idle_since: WriteTime,
    ) -> Result<Option<WriteTime>, StateError> {
        return self
            .conn
            .query_row(
                &format!(
                    "SELECT MIN(c.last_write) FROM pending_change p JOIN cache_entry c USING (inode) \
                     WHERE p.action IN ('create', 'upload') AND c.last_write > ?1 AND p.error IS NULL AND {NOT_EXCLUDED}"
                ),
                [idle_since],
                |row| return row.get(0),
            )
            .map_err(Into::into);
    }

    /// Counts a failure of `change`. Gives whether it is given up: at once when it `is_refused`, else
    /// after [`MAX_ATTEMPTS`]. A new action of the user during the request starts again without it.
    pub(super) fn note_failure(
        &self,
        change: &QueuedChange,
        is_refused: bool,
        reason: FailureReason,
    ) -> Result<bool, StateError> {
        let is_same = match &change.target {
            ChangeTarget::Drive(_) => true,
            ChangeTarget::Local(_) => {
                let now = self.ready(Some(change.id), WriteTime::now()).or_error()?;
                now.first() == Some(change)
            }
        };
        if !is_same {
            return Ok(false);
        }
        let given_up: Option<bool> = self
            .conn
            .query_row(
                "UPDATE pending_change SET attempts = attempts + 1, \
                 error = CASE WHEN ?2 OR attempts + 1 >= ?3 THEN ?4 END WHERE id = ?1 RETURNING error IS NOT NULL",
                params![
                    change.id,
                    is_refused,
                    MAX_ATTEMPTS,
                    reason.code()
                ],
                |row| return row.get(0),
            )
            .optional()
            .or_error()?;
        return Ok(given_up.unwrap_or(false));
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

    /// The creations, the contents and the moves that can go now, oldest first: all, or only `id`.
    /// A file with a write after `idle_since` waits.
    pub(super) fn ready(
        &self,
        id: Option<ChangeId>,
        idle_since: WriteTime,
    ) -> Result<Vec<QueuedChange>, StateError> {
        let mut stmt = self.conn.prepare_cached(READY).or_error()?;
        let rows = stmt
            .query_map(
                params![NodeKind::File.to_db(), idle_since, id],
                QueuedChange::from_row,
            )
            .or_error()?;
        return rows.collect::<rusqlite::Result<_>>().map_err(Into::into);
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

    /// The number of the deletions of [`Self::deletions`] that the user did not confirm.
    pub(super) fn unconfirmed(&self) -> Result<usize, StateError> {
        return self
            .conn
            .prepare_cached(
                "SELECT COUNT(*) FROM pending_change WHERE action = 'delete' AND error IS NULL AND is_confirmed = 0",
            )
            .or_error()?
            .query_row([], |row| return row.get(0))
            .map_err(Into::into);
    }
}

/// What the request of a change needs.
pub(super) struct ChangeDetails {
    pub inode: Inode,
    pub reserved_id: Option<FileId>,
    pub sent_md5: Option<Md5Sum>,
}
