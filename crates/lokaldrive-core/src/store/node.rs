//! An item as the folder shows it: a local entry, with what the other tables know about it.

use std::time::SystemTime;

use lokaldrive_exit::OrError as _;
use rusqlite::Connection;
use rusqlite::OptionalExtension as _;
use rusqlite::Row;
use rusqlite::params;

use super::failure::StateError;
use super::local_entry::LocalEntries;
use super::values::Inode;
use super::values::Pin;
use super::values::from_ns;
use crate::api::NodeKind;
use crate::api::google_doc_content;
use crate::naming;
use crate::naming::LocalName;
use crate::values::ContentKey;
use crate::values::DriveName;
use crate::values::DriveVersion;
use crate::values::FileId;
use crate::values::Md5Sum;
use crate::values::MimeType;

/// SQL tables of a `WITH RECURSIVE`: `kept` holds the entries kept on this device. It starts from the
/// pins, which are few. A detached entry is never kept.
pub(super) const KEPT: &str = "detached(inode) AS (
         SELECT inode FROM local_entry WHERE parent_inode IS NULL AND inode != 1
         UNION
         SELECT l.inode FROM local_entry l JOIN detached ON l.parent_inode = detached.inode
     ), kept(inode) AS (
         SELECT inode FROM local_entry WHERE pin = 1 AND inode NOT IN detached
         UNION
         SELECT l.inode FROM local_entry l JOIN kept ON l.parent_inode = kept.inode WHERE l.pin IS NOT 2
     )";
/// SQL query, without its condition: a copy in the desktop trash shows the item that it was.
const NODE: &str = "SELECT l.inode, l.parent_inode, l.drive_file_id, l.name AS local_name, l.plain_name, l.kind, \
     l.created_ns, l.modified_ns, l.pin, d.name, d.mime_type, d.size, d.md5, d.version, d.shortcut_target, \
     c.drive_key, c.size AS cached_size, x.inode IS NOT NULL AS is_excluded, x.drive_file_id AS trashed_id, \
     x.has_local_work, creation.id IS NOT NULL AS is_new, edit.id IS NOT NULL AS is_edited, \
     place.id IS NOT NULL AS is_moved, COALESCE(creation.drive_name, place.drive_name) AS new_name \
     FROM local_entry l LEFT JOIN excluded_entry x ON x.inode = l.inode \
     LEFT JOIN drive_entry d ON d.drive_file_id = COALESCE(l.drive_file_id, x.drive_file_id) \
     LEFT JOIN cache_entry c ON c.inode = l.inode \
     LEFT JOIN pending_change creation ON creation.inode = l.inode AND creation.action = 'create' \
     LEFT JOIN pending_change edit ON edit.inode = l.inode AND edit.action = 'upload' \
     LEFT JOIN pending_change place ON place.inode = l.inode AND place.action = 'move'";

/// SQL condition: the content on the disk is missing or old (mirrors [`Node::is_cached`]).
const NOT_CURRENT: &str = "(c.drive_key IS NULL OR c.drive_key IS NOT COALESCE(d.md5, 'v' || d.version))";

/// What a [`Node`] has that Drive does not have yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocalEdits {
    /// The content, or the new item in the desktop trash, is only here.
    pub is_edited: bool,
    /// The name or the folder is the one of this device.
    pub is_moved: bool,
    /// Made on this device: Drive does not have the item.
    pub is_new: bool,
}

/// An item as known locally.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Node {
    pub created: SystemTime,
    /// The version of Drive that the content on the disk comes from. It can be older than the one of now.
    pub drive_key: Option<ContentKey>,
    /// The local work not on Drive yet.
    pub edits: LocalEdits,
    /// `None`: a new item, or a copy in the desktop trash.
    pub file_id: Option<FileId>,
    pub inode: Inode,
    /// In the desktop trash, or with the name of a temporary file: never sent.
    pub is_excluded: bool,
    pub kind: NodeKind,
    /// Name exposed in the filesystem; `None` for the root and detached nodes.
    pub local_name: Option<LocalName>,
    pub md5: Option<Md5Sum>,
    pub mime_type: MimeType,
    pub modified: SystemTime,
    /// Name for Drive: the one that it has, or the one that a pending change gives.
    pub name: DriveName,
    pub parent_inode: Option<Inode>,
    /// Explicit setting on this node.
    pub pin: Pin,
    /// Effective setting: kept on this device because of itself or an ancestor.
    pub pinned: bool,
    /// Name this node would get without collision.
    pub plain_name: LocalName,
    pub shortcut_target: Option<FileId>,
    pub size: u64,
    /// The item of Drive that this copy in the desktop trash was.
    pub trashed_id: Option<FileId>,
    pub version: Option<DriveVersion>,
}

impl Node {
    /// Where the content is: `cached`, `online`, `pinned` or `pinned-pending`. The filesystem
    /// gives it as an extended attribute, and the daemon sends its changes.
    #[must_use = "it only reads the state of the node"]
    pub fn availability(&self) -> &'static str {
        let local = match self.kind {
            NodeKind::File => self.is_cached(),
            // Link files are generated locally; folders and shortcuts have no content of their own.
            NodeKind::GoogleDoc | NodeKind::Directory | NodeKind::Shortcut => true,
        };
        match (self.pinned, local) {
            (true, true) => return "pinned",
            (true, false) => return "pinned-pending",
            (false, true) if self.kind == NodeKind::File => return "cached",
            _ => return "online",
        }
    }

    /// Identifies a content version: the md5 when Drive provides one, else the version.
    #[must_use = "it only builds the key, and reads no content"]
    pub fn content_key(&self) -> Option<ContentKey> {
        return ContentKey::of(self.md5, self.version);
    }

    /// The text of the link file of a Google document. Its copy in the desktop trash has it too.
    #[must_use = "it only builds the text"]
    pub fn document_link(&self) -> Option<Vec<u8>> {
        return self
            .file_id
            .as_ref()
            .or(self.trashed_id.as_ref())
            .filter(|_| return self.kind == NodeKind::GoogleDoc)
            .map(google_doc_content);
    }

    /// The ID of an item that Drive has, for the tests.
    #[cfg(test)]
    pub(crate) fn drive_id(&self) -> FileId {
        return self.file_id.clone().unwrap();
    }

    /// The version of Drive that an edit replaces, to detect a conflict: the one that the local edits
    /// started from. Without a content here, it is the one of now.
    pub(super) fn edit_base(&self) -> Option<ContentKey> {
        if self.edits.is_new || self.edits.is_edited {
            return self.drive_key.clone();
        }
        return self.drive_key.clone().or_else(|| return self.content_key());
    }

    /// The authoritative content is the local copy (new or modified locally).
    #[must_use = "a local content that is not on Drive can be lost"]
    pub fn has_local_content(&self) -> bool {
        return self.kind == NodeKind::File && (self.is_excluded || self.edits.is_new || self.edits.is_edited);
    }

    /// The cached copy exists and matches the current remote content.
    #[must_use = "the caller must download a content that is not cached"]
    pub fn is_cached(&self) -> bool {
        return self.drive_key.is_some() && self.drive_key == self.content_key();
    }

    /// The name for the user: the local one, or the one of Drive when the node is detached.
    pub(crate) fn shown_name(&self) -> String {
        return self.local_name.as_ref().map_or_else(
            || return self.name.to_string(),
            ToString::to_string,
        );
    }

    /// Reads a row of [`NODE`].
    fn from_row(
        pinned: bool,
        row: &Row<'_>,
    ) -> rusqlite::Result<Self> {
        let kind = NodeKind::from_db(row.get("kind").or_error()?);
        let is_new = row.get("is_new").or_error()?;
        let has_edit: bool = row.get("is_edited").or_error()?;
        let has_local_work: Option<bool> = row.get("has_local_work").or_error()?;
        let plain_name: LocalName = row.get("plain_name").or_error()?;
        let new_name: Option<DriveName> = row.get("new_name").or_error()?;
        let drive_name: Option<DriveName> = row.get("name").or_error()?;
        let mut node = Self {
            created: from_ns(row.get("created_ns").or_error()?),
            drive_key: row.get("drive_key").or_error()?,
            edits: LocalEdits {
                is_edited: has_edit || has_local_work.unwrap_or(false),
                is_moved: row.get("is_moved").or_error()?,
                is_new,
            },
            file_id: row.get("drive_file_id").or_error()?,
            inode: row.get("inode").or_error()?,
            is_excluded: row.get("is_excluded").or_error()?,
            kind,
            local_name: row.get("local_name").or_error()?,
            md5: row.get("md5").or_error()?,
            mime_type: row
                .get::<_, Option<MimeType>>("mime_type")
                .or_error()?
                .unwrap_or_else(|| return mime_type_of_new(kind)),
            modified: from_ns(row.get("modified_ns").or_error()?),
            name: new_name
                .or(drive_name)
                .unwrap_or_else(|| return naming::drive_name(&plain_name)),
            parent_inode: row.get("parent_inode").or_error()?,
            pin: Pin::from_db(row.get("pin").or_error()?),
            pinned,
            plain_name,
            shortcut_target: row.get("shortcut_target").or_error()?,
            size: 0,
            trashed_id: row.get("trashed_id").or_error()?,
            version: row.get("version").or_error()?,
        };
        let drive_size: Option<u64> = row.get("size").or_error()?;
        let cached_size: Option<u64> = row.get("cached_size").or_error()?;
        node.size = node.shown_size(cached_size, drive_size);
        return Ok(node);
    }

    /// The size of the content that a reader gets.
    fn shown_size(
        &self,
        cached_size: Option<u64>,
        drive_size: Option<u64>,
    ) -> u64 {
        match self.kind {
            NodeKind::Directory | NodeKind::Shortcut => return 0,
            NodeKind::File => {
                let local_size = cached_size.filter(|_| return self.has_local_content());
                return local_size.or(drive_size).unwrap_or(0);
            }
            NodeKind::GoogleDoc => {
                return self
                    .document_link()
                    .and_then(|link| return u64::try_from(link.len()).ok())
                    .unwrap_or(0);
            }
        }
    }
}

/// Totals over effectively pinned files.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PinStats {
    pub bytes: u64,
    pub files: u64,
    pub missing_bytes: u64,
    /// Pinned files whose current content is not on this device yet.
    pub missing_files: u64,
}

/// The reader of the nodes. It writes nothing.
pub(super) struct Nodes<'store> {
    conn: &'store Connection,
    local: LocalEntries<'store>,
}

impl<'store> Nodes<'store> {
    /// The other file, not sent, that keeps the item of Drive with the name and the folder of `node`.
    pub(super) fn backup_of(
        &self,
        node: &Node,
    ) -> Result<Option<Node>, StateError> {
        let found: Option<Inode> = self
            .conn
            .query_row(
                "SELECT b.inode FROM excluded_entry x JOIN local_entry b USING (inode) \
                 LEFT JOIN drive_entry d ON d.drive_file_id = b.drive_file_id \
                 LEFT JOIN local_entry f ON f.drive_file_id = d.drive_parent_id \
                 LEFT JOIN pending_change p ON p.inode = b.inode AND p.action IN ('create', 'move') \
                 WHERE b.inode != ?1 AND b.kind = ?2 AND COALESCE(p.drive_name, d.name) = ?3 \
                 AND CASE WHEN p.id IS NULL THEN f.inode ELSE b.parent_inode END = ?4 \
                 AND COALESCE(b.drive_file_id, p.reserved_drive_id) IS NOT NULL",
                params![
                    node.inode,
                    NodeKind::File.to_db(),
                    node.name,
                    node.parent_inode
                ],
                |row| return row.get(0),
            )
            .optional()
            .or_error()?;
        match found {
            None => return Ok(None),
            Some(inode) => return self.get(inode),
        }
    }

    pub(super) fn by_file_id(
        &self,
        file_id: &FileId,
    ) -> Result<Option<Node>, StateError> {
        let found: Option<Inode> = self
            .conn
            .prepare_cached("SELECT inode FROM local_entry WHERE drive_file_id = ?1")
            .or_error()?
            .query_row([file_id], |row| return row.get(0))
            .optional()
            .or_error()?;
        match found {
            None => return Ok(None),
            Some(inode) => return self.get(inode),
        }
    }

    /// Children of a folder, in a stable order (by inode).
    pub(super) fn children(
        &self,
        parent: Inode,
    ) -> Result<Vec<Node>, StateError> {
        let is_parent_kept = self.local.lineage(parent).or_error()?;
        let mut stmt = self
            .conn
            .prepare_cached(&format!(
                "{NODE} WHERE l.parent_inode = ?1 ORDER BY l.inode"
            ))
            .or_error()?;
        let rows = stmt
            .query_map([parent], |row| {
                let pin = Pin::from_db(row.get("pin").or_error()?);
                let pinned = match pin {
                    Pin::Inherit => is_parent_kept.is_kept(),
                    Pin::OnlineOnly => false,
                    Pin::Pinned => is_parent_kept.is_visible(),
                };
                return Node::from_row(pinned, row);
            })
            .or_error()?;
        return rows.collect::<rusqlite::Result<_>>().map_err(Into::into);
    }

    pub(super) fn get(
        &self,
        inode: Inode,
    ) -> Result<Option<Node>, StateError> {
        let pinned = self.local.lineage(inode).or_error()?.is_kept();
        return self
            .conn
            .prepare_cached(&format!("{NODE} WHERE l.inode = ?1"))
            .or_error()?
            .query_row([inode], |row| {
                return Node::from_row(pinned, row);
            })
            .optional()
            .map_err(Into::into);
    }

    /// The child of `parent` with this local name.
    pub(super) fn lookup(
        &self,
        local_name: &LocalName,
        parent: Inode,
    ) -> Result<Option<Node>, StateError> {
        let found: Option<Inode> = self
            .conn
            .prepare_cached("SELECT inode FROM local_entry WHERE parent_inode = ?1 AND name = ?2")
            .or_error()?
            .query_row(params![parent, local_name], |row| {
                return row.get(0);
            })
            .optional()
            .or_error()?;
        match found {
            None => return Ok(None),
            Some(inode) => return self.get(inode),
        }
    }

    /// The files to keep whose content of now is not here, and that Drive has.
    pub(super) fn missing(&self) -> Result<Vec<Node>, StateError> {
        let mut stmt = self
            .conn
            .prepare_cached(&format!(
                "WITH RECURSIVE {KEPT} {NODE} WHERE l.inode IN kept AND l.kind = ?1 AND {NOT_CURRENT} \
                 AND x.inode IS NULL AND creation.id IS NULL AND edit.id IS NULL ORDER BY l.inode"
            ))
            .or_error()?;
        let rows = stmt
            .query_map([NodeKind::File.to_db()], |row| {
                return Node::from_row(true, row);
            })
            .or_error()?;
        return rows.collect::<rusqlite::Result<_>>().map_err(Into::into);
    }

    pub(super) const fn new(
        conn: &'store Connection,
        local: LocalEntries<'store>,
    ) -> Self {
        return Self { conn, local };
    }

    pub(super) fn pin_stats(&self) -> Result<PinStats, StateError> {
        return self
            .conn
            .prepare_cached(&format!(
                "WITH RECURSIVE {KEPT} SELECT COUNT(*), COALESCE(SUM(size), 0), \
                 COALESCE(SUM(CASE WHEN is_missing THEN size ELSE 0 END), 0), COALESCE(SUM(is_missing), 0) \
                 FROM (SELECT {NOT_CURRENT} AS is_missing, \
                     CASE WHEN x.inode IS NULL AND NOT EXISTS (SELECT 1 FROM pending_change p \
                         WHERE p.inode = l.inode AND p.action IN ('create', 'upload')) \
                     THEN COALESCE(d.size, 0) ELSE COALESCE(c.size, d.size, 0) END AS size \
                     FROM kept JOIN local_entry l USING (inode) LEFT JOIN excluded_entry x ON x.inode = l.inode \
                     LEFT JOIN drive_entry d ON d.drive_file_id = COALESCE(l.drive_file_id, x.drive_file_id) \
                     LEFT JOIN cache_entry c ON c.inode = l.inode WHERE l.kind = ?1)"
            ))
            .or_error()?
            .query_row([NodeKind::File.to_db()], |row| {
                return Ok(PinStats {
                    bytes: row.get(1).or_error()?,
                    files: row.get(0).or_error()?,
                    missing_bytes: row.get(2).or_error()?,
                    missing_files: row.get(3).or_error()?,
                });
            })
            .map_err(Into::into);
    }

    /// Like [`Self::get`], for an item that must be there.
    pub(super) fn require(
        &self,
        inode: Inode,
    ) -> Result<Node, StateError> {
        let found = self.get(inode).or_error()?;
        return found.ok_or(StateError::UnknownNode(inode));
    }
}

/// The type of an item that Drive does not have yet.
const fn mime_type_of_new(kind: NodeKind) -> MimeType {
    match kind {
        NodeKind::Directory => return MimeType::FOLDER,
        NodeKind::File | NodeKind::GoogleDoc | NodeKind::Shortcut => return MimeType::BINARY,
    }
}
