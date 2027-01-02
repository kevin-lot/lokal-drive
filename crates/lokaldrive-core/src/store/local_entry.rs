//! The table `local_entry`: the tree that the folder shows.
//! An entry without a known folder is detached: it has no name, and it stays hidden.

use lokaldrive_exit::OrError as _;
use rusqlite::Connection;
use rusqlite::OptionalExtension as _;
use rusqlite::Row;
use rusqlite::params;

use super::effects::ApplyOutcome;
use super::effects::Invalidation;
use super::failure::StateError;
use super::journal::Journal;
use super::values::Inode;
use super::values::Pin;
use super::values::ROOT_INODE;
use crate::api::NodeKind;
use crate::naming;
use crate::naming::LocalName;
use crate::values::FileId;

/// Deepest tree walked: a deeper path is a loop.
pub(super) const MAX_DEPTH: usize = 4096;
/// SQL prefix: the table `sub` holds the inode `?1` and every inode below it, with its depth.
pub(super) const SUBTREE: &str = "WITH RECURSIVE sub(inode, depth) AS (SELECT ?1, 0 UNION ALL \
     SELECT l.inode, sub.depth + 1 FROM local_entry l JOIN sub ON l.parent_inode = sub.inode)";

/// SQL query: the entries, less the root `?1` and the detached ones. The detached entries are few:
/// a walk of the whole tree costs 20 times more.
const ATTACHED_COUNT: &str = "WITH RECURSIVE detached(inode) AS (
         SELECT inode FROM local_entry WHERE parent_inode IS NULL AND inode != ?1
         UNION
         SELECT l.inode FROM local_entry l JOIN detached ON l.parent_inode = detached.inode
     )
     SELECT (SELECT COUNT(*) FROM local_entry) - 1 - (SELECT COUNT(*) FROM detached)";

/// An entry and the folders above it, the entry first.
pub(super) struct Lineage(Vec<Ancestor>);

impl Lineage {
    pub(super) fn has(
        &self,
        inode: Inode,
    ) -> bool {
        return self.0.iter().any(|ancestor| return ancestor.inode == inode);
    }

    /// Whether the content is kept on this device: the nearest setting decides. A detached entry is
    /// never kept.
    pub(super) fn is_kept(&self) -> bool {
        let nearest = self
            .0
            .iter()
            .map(|ancestor| return ancestor.pin)
            .find(|pin| return *pin != Pin::Inherit);
        return self.is_visible() && nearest == Some(Pin::Pinned);
    }

    /// Whether the root is above. An entry of a detached folder has a parent, and is not visible.
    pub(super) fn is_visible(&self) -> bool {
        return self.0.last().is_some_and(|top| return top.inode == ROOT_INODE);
    }
}

pub(super) struct LocalEntries<'store> {
    conn: &'store Connection,
    journal: &'store Journal,
}

impl<'store> LocalEntries<'store> {
    /// Number of visible entries, without the root.
    pub(super) fn attached_count(&self) -> Result<u64, StateError> {
        return self
            .conn
            .query_row(ATTACHED_COUNT, [ROOT_INODE], |row| {
                return row.get(0);
            })
            .map_err(Into::into);
    }

    /// Deletes `top` and everything below it.
    pub(super) fn delete(
        &self,
        top: Inode,
    ) -> Result<(), StateError> {
        self.journal
            .write(
                self.conn,
                &format!("{SUBTREE} DELETE FROM local_entry WHERE inode IN (SELECT inode FROM sub)"),
                [top],
            )
            .or_error()?;
        return Ok(());
    }

    /// Takes the children of `folder` out of the tree. Gives their inodes.
    pub(super) fn detach_children(
        &self,
        folder: Inode,
    ) -> Result<Vec<Inode>, StateError> {
        let children: Vec<Inode> = {
            let mut stmt = self
                .conn
                .prepare_cached("SELECT inode FROM local_entry WHERE parent_inode = ?1 ORDER BY inode")
                .or_error()?;
            let rows = stmt.query_map([folder], |row| return row.get(0)).or_error()?;
            rows.collect::<rusqlite::Result<_>>().or_error()?
        };
        self.journal
            .write(
                self.conn,
                "UPDATE local_entry SET parent_inode = NULL, name = NULL WHERE parent_inode = ?1",
                [folder],
            )
            .or_error()?;
        return Ok(children);
    }

    /// The folder that shows the folder `file_id` of Drive.
    pub(super) fn folder_of(
        &self,
        file_id: &FileId,
    ) -> Result<Option<Inode>, StateError> {
        return self
            .conn
            .prepare_cached("SELECT inode FROM local_entry WHERE drive_file_id = ?1 AND kind = ?2")
            .or_error()?
            .query_row(
                params![file_id, NodeKind::Directory.to_db()],
                |row| return row.get(0),
            )
            .optional()
            .map_err(Into::into);
    }

    /// A new entry, without a name and without a folder: [`Self::place`] or [`Self::show`] gives them.
    pub(super) fn insert(
        &self,
        entry: &NewEntry<'_>,
    ) -> Result<Inode, StateError> {
        self.journal
            .write(
                self.conn,
                "INSERT INTO local_entry (drive_file_id, plain_name, kind, created_ns, modified_ns) \
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    entry.file_id,
                    entry.plain_name,
                    entry.kind.to_db(),
                    entry.created_ns,
                    entry.modified_ns
                ],
            )
            .or_error()?;
        return Ok(Inode::new(
            self.conn.last_insert_rowid().cast_unsigned(),
        ));
    }

    /// The root, which stands for the folder `root_id` of Drive.
    pub(super) fn insert_root(
        &self,
        root_id: &FileId,
    ) -> Result<(), StateError> {
        self.journal
            .write(
                self.conn,
                "INSERT INTO local_entry (inode, drive_file_id, plain_name, kind, created_ns, modified_ns) \
                 VALUES (?1, ?2, '', ?3, 0, 0)",
                params![
                    ROOT_INODE,
                    root_id,
                    NodeKind::Directory.to_db()
                ],
            )
            .or_error()?;
        return Ok(());
    }

    pub(super) fn is_name_taken(
        &self,
        name: &LocalName,
        parent: Inode,
    ) -> Result<bool, StateError> {
        return self
            .conn
            .prepare_cached("SELECT 1 FROM local_entry WHERE parent_inode = ?1 AND name = ?2")
            .or_error()?
            .exists(params![parent, name])
            .map_err(Into::into);
    }

    /// `inode` and the folders above it. A loop has no root: its lineage stops at [`MAX_DEPTH`].
    pub(super) fn lineage(
        &self,
        inode: Inode,
    ) -> Result<Lineage, StateError> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT parent_inode, pin FROM local_entry WHERE inode = ?1")
            .or_error()?;
        let mut ancestors = Vec::new();
        let mut next = Some(inode);
        while let Some(current) = next.filter(|_| return ancestors.len() < MAX_DEPTH) {
            let found = stmt.query_row([current], OwnPlace::from_row).optional().or_error()?;
            let place = match found {
                None => break,
                Some(place) => place,
            };
            ancestors.push(Ancestor {
                inode: current,
                pin: place.pin,
            });
            next = place.parent;
        }
        return Ok(Lineage(ancestors));
    }

    /// The link to the item `file_id` of Drive. `None`: Drive does not have the item.
    pub(super) fn link(
        &self,
        file_id: Option<&FileId>,
        inode: Inode,
    ) -> Result<(), StateError> {
        self.journal
            .write(
                self.conn,
                "UPDATE local_entry SET drive_file_id = ?2 WHERE inode = ?1",
                params![inode, file_id],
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

    /// The detached entries whose folder on Drive is `folder_id`, oldest first.
    pub(super) fn orphans_of(
        &self,
        folder_id: &FileId,
    ) -> Result<Vec<NamedEntry>, StateError> {
        let mut stmt = self
            .conn
            .prepare_cached(
                "SELECT l.inode, l.plain_name FROM drive_entry d JOIN local_entry l USING (drive_file_id) \
                 WHERE d.drive_parent_id = ?1 AND l.parent_inode IS NULL AND l.inode != ?2 \
                 ORDER BY l.created_ns, d.drive_file_id",
            )
            .or_error()?;
        let rows = stmt
            .query_map(
                params![folder_id, ROOT_INODE],
                NamedEntry::from_row,
            )
            .or_error()?;
        return rows.collect::<rusqlite::Result<_>>().map_err(Into::into);
    }

    /// Puts `inode` in `parent`, with a name that is free there.
    pub(super) fn place(
        &self,
        inode: Inode,
        name: &LocalName,
        parent: Inode,
        plain_name: &LocalName,
    ) -> Result<(), StateError> {
        self.journal
            .write(
                self.conn,
                "UPDATE local_entry SET parent_inode = ?2, name = ?3, plain_name = ?4 WHERE inode = ?1",
                params![inode, parent, name, plain_name],
            )
            .or_error()?;
        return Ok(());
    }

    /// Takes the times and the kind of the item of Drive. `modified_ns`: `None` keeps the one of here.
    pub(super) fn refresh(
        &self,
        created_ns: i64,
        inode: Inode,
        kind: NodeKind,
        modified_ns: Option<i64>,
    ) -> Result<(), StateError> {
        self.journal
            .write(
                self.conn,
                "UPDATE local_entry SET created_ns = ?2, kind = ?3, modified_ns = COALESCE(?4, modified_ns) \
                 WHERE inode = ?1",
                params![
                    inode,
                    created_ns,
                    kind.to_db(),
                    modified_ns
                ],
            )
            .or_error()?;
        return Ok(());
    }

    pub(super) fn set_modified(
        &self,
        inode: Inode,
        modified_ns: i64,
    ) -> Result<(), StateError> {
        self.journal
            .write(
                self.conn,
                "UPDATE local_entry SET modified_ns = ?2 WHERE inode = ?1",
                params![inode, modified_ns],
            )
            .or_error()?;
        return Ok(());
    }

    pub(super) fn set_pin(
        &self,
        inode: Inode,
        pin: Pin,
    ) -> Result<(), StateError> {
        self.journal
            .write(
                self.conn,
                "UPDATE local_entry SET pin = ?2 WHERE inode = ?1",
                params![inode, pin.to_db()],
            )
            .or_error()?;
        return Ok(());
    }

    /// Shows `inode` in `parent` as `plain_name`, or as the first free ` (n)` variant of it.
    /// An entry with a ` (n)` name gives the plain name back to the entry that really has it.
    pub(super) fn show(
        &self,
        inode: Inode,
        outcome: &mut ApplyOutcome,
        parent: Inode,
        plain_name: &LocalName,
    ) -> Result<(), StateError> {
        let holder = self
            .conn
            .prepare_cached("SELECT inode, plain_name FROM local_entry WHERE parent_inode = ?1 AND name = ?2")
            .or_error()?
            .query_row(
                params![parent, plain_name],
                NamedEntry::from_row,
            )
            .optional()
            .or_error()?;
        let name = match holder {
            None => plain_name.clone(),
            Some(found) if found.plain_name == *plain_name => self.free_name(inode, parent, plain_name).or_error()?,
            Some(found) => {
                let displaced = self.free_name(found.inode, parent, &found.plain_name).or_error()?;
                self.place(
                    found.inode,
                    &displaced,
                    parent,
                    &found.plain_name,
                )
                .or_error()?;
                outcome.invalidate(Invalidation::Entry {
                    name: plain_name.clone(),
                    parent,
                });
                outcome.invalidate(Invalidation::Inode(found.inode));
                plain_name.clone()
            }
        };
        self.place(inode, &name, parent, plain_name).or_error()?;
        outcome.invalidate(Invalidation::Inode(parent));
        return Ok(());
    }

    /// `top` and every inode below it, parents first.
    pub(super) fn subtree(
        &self,
        top: Inode,
    ) -> Result<Vec<Inode>, StateError> {
        let mut stmt = self
            .conn
            .prepare_cached(&format!(
                "{SUBTREE} SELECT inode FROM sub ORDER BY depth, inode"
            ))
            .or_error()?;
        let rows = stmt.query_map([top], |row| return row.get(0)).or_error()?;
        return rows.collect::<rusqlite::Result<_>>().map_err(Into::into);
    }

    /// The `info/<name>.trashinfo` file next to the `files` folder of the desktop trash.
    pub(super) fn trash_info_of(
        &self,
        files: Inode,
        name: &LocalName,
    ) -> Result<Option<Inode>, StateError> {
        return self
            .conn
            .query_row(
                "SELECT info.inode FROM local_entry files
                 JOIN local_entry dir ON dir.parent_inode = files.parent_inode AND dir.name = 'info'
                 JOIN local_entry info ON info.parent_inode = dir.inode AND info.name = ?2
                 WHERE files.inode = ?1 AND files.name = 'files'",
                params![files, format!("{name}.trashinfo")],
                |row| return row.get(0),
            )
            .optional()
            .map_err(Into::into);
    }

    /// Removes the pins below `folder`: its new setting applies to everything inside.
    pub(super) fn unpin_below(
        &self,
        folder: Inode,
    ) -> Result<(), StateError> {
        self.journal
            .write(
                self.conn,
                &format!(
                    "{SUBTREE} UPDATE local_entry SET pin = NULL \
                     WHERE pin IS NOT NULL AND inode IN (SELECT inode FROM sub WHERE depth > 0)"
                ),
                [folder],
            )
            .or_error()?;
        return Ok(());
    }

    /// Takes `inode` out of the tree. Its plain name follows the one of Drive.
    pub(super) fn unplace(
        &self,
        inode: Inode,
        plain_name: &LocalName,
    ) -> Result<(), StateError> {
        self.journal
            .write(
                self.conn,
                "UPDATE local_entry SET parent_inode = NULL, name = NULL, plain_name = ?2 WHERE inode = ?1",
                params![inode, plain_name],
            )
            .or_error()?;
        return Ok(());
    }

    /// First variant of `plain_name` that is neither shown nor the plain name of another sibling.
    fn free_name(
        &self,
        except: Inode,
        parent: Inode,
        plain_name: &LocalName,
    ) -> Result<LocalName, StateError> {
        let mut stmt = self
            .conn
            .prepare_cached(
                "SELECT 1 FROM local_entry WHERE parent_inode = ?1 \
                 AND (name = ?2 OR (plain_name = ?2 AND inode != ?3))",
            )
            .or_error()?;
        let mut failure = None;
        let name = naming::first_free(plain_name, |candidate| {
            return stmt.exists(params![parent, candidate, except]).unwrap_or_else(|error| {
                failure = Some(error);
                return false;
            });
        });
        match failure {
            None => return Ok(name),
            Some(error) => return Err(error.into()),
        }
    }
}

pub(super) struct NamedEntry {
    pub inode: Inode,
    pub plain_name: LocalName,
}

impl NamedEntry {
    fn from_row(row: &Row<'_>) -> rusqlite::Result<Self> {
        return Ok(Self {
            inode: row.get(0).or_error()?,
            plain_name: row.get(1).or_error()?,
        });
    }
}

pub(super) struct NewEntry<'item> {
    pub created_ns: i64,
    pub file_id: Option<&'item FileId>,
    pub kind: NodeKind,
    pub modified_ns: i64,
    pub plain_name: &'item LocalName,
}

struct Ancestor {
    inode: Inode,
    pin: Pin,
}

struct OwnPlace {
    parent: Option<Inode>,
    pin: Pin,
}

impl OwnPlace {
    fn from_row(row: &Row<'_>) -> rusqlite::Result<Self> {
        return Ok(Self {
            parent: row.get(0).or_error()?,
            pin: Pin::from_db(row.get(1).or_error()?),
        });
    }
}
