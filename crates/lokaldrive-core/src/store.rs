//! Local metadata store: the whole My Drive tree in SQLite. An inode is never used again.
//! A node without a known parent is detached: it has no local name, and it stays hidden.

use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::ops::Deref;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OptionalExtension, Row, params};
use tokio::sync::Notify;

use crate::naming;
use crate::remote::{NodeKind, RemoteChange, RemoteItem, google_doc_content, google_doc_extension};

/// Prefix of placeholder IDs for items not on Drive yet.
pub const LOCAL_ID_PREFIX: &str = "local-";

pub const ROOT_INODE: Inode = 1;

const META_CHANGE_TOKEN: &str = "changes_page_token";
const META_LAST_FULL_SYNC: &str = "last_full_sync";
const META_LOCAL_SEQ: &str = "local_seq";
const NODE_COLUMNS: &str = "inode, file_id, parent_inode, name, local_name, kind, mime_type, \
     size, modified_ns, created_ns, md5, version, shortcut_target, cached_key, pin, pinned, \
     local_only, dirty_content, dirty_meta, base_key, ignored";
/// SQL condition: the cached copy is missing or stale (mirrors [`Node::is_cached`]).
const NOT_CURRENT: &str = "(cached_key IS NULL OR cached_key IS NOT COALESCE(md5, 'v' || version))";
const SCHEMA_VERSION: i64 = 5;

pub type Inode = u64;

pub type Result<T> = std::result::Result<T, StoreError>;

/// Effects of applying remote changes.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ApplyOutcome {
    /// Inodes whose cached content must be deleted from disk.
    pub dropped_blobs: Vec<Inode>,
    pub invalidations: Vec<Invalidation>,
}

impl ApplyOutcome {
    fn invalidate(&mut self, invalidation: Invalidation) {
        if !self.invalidations.contains(&invalidation) {
            self.invalidations.push(invalidation);
        }
    }

    fn merge(&mut self, other: Self) {
        for invalidation in other.invalidations {
            self.invalidate(invalidation);
        }
        self.dropped_blobs.extend(other.dropped_blobs);
    }
}

/// An entry of the content cache, for eviction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CachedEntry {
    pub file_id: String,
    pub inode: Inode,
    pub size: u64,
}

/// What the kernel must forget after a change.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Invalidation {
    /// The name no longer designates the same inode.
    Entry { name: String, parent: Inode },
    /// Attributes or content of this inode changed (directories: their listing changed).
    Inode(Inode),
}

/// A Drive item as known locally.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)] // mirrors the database row
pub struct Node {
    /// Content key of the remote version the local edits started from (conflict detection).
    pub base_key: Option<String>,
    /// Content key of the locally cached copy, if any (may be stale).
    pub cached_key: Option<String>,
    pub created: SystemTime,
    /// The local content has changes not uploaded yet.
    pub dirty_content: bool,
    /// The local name or location has changes not sent yet.
    pub dirty_meta: bool,
    pub file_id: String,
    /// Matches an ignore pattern (editor temporary files…): never uploaded.
    pub ignored: bool,
    pub inode: Inode,
    pub kind: NodeKind,
    /// Name exposed in the filesystem; `None` for the root and detached nodes.
    pub local_name: Option<String>,
    /// Created locally and not on Drive yet (`file_id` is a local placeholder).
    pub local_only: bool,
    pub md5: Option<String>,
    pub mime_type: String,
    pub modified: SystemTime,
    /// Name on Drive (source of truth, never altered locally).
    pub name: String,
    pub parent_inode: Option<Inode>,
    /// Explicit setting on this node.
    pub pin: Pin,
    /// Effective setting: kept on this device because of itself or an ancestor.
    pub pinned: bool,
    pub shortcut_target: Option<String>,
    pub size: u64,
    pub version: Option<i64>,
}

impl Node {
    /// Where the content is: `cached`, `online`, `pinned` or `pinned-pending`. The filesystem
    /// gives it as an extended attribute, and the daemon sends its changes.
    #[must_use]
    pub fn availability(&self) -> &'static str {
        let local = match self.kind {
            NodeKind::File => self.is_cached(),
            // Link files are generated locally; folders and shortcuts have no content of their own.
            NodeKind::GoogleDoc | NodeKind::Directory | NodeKind::Shortcut => true,
        };
        match (self.pinned, local) {
            (true, true) => "pinned",
            (true, false) => "pinned-pending",
            (false, true) if self.kind == NodeKind::File => "cached",
            _ => "online",
        }
    }

    /// Name this node would get without collision.
    #[must_use]
    pub fn base_name(&self) -> String {
        base_name_for(self.kind, &self.mime_type, &self.name)
    }

    /// Identifies a content version: the md5 when Drive provides one, else the version.
    #[must_use]
    pub fn content_key(&self) -> Option<String> {
        self.md5
            .clone()
            .or_else(|| self.version.map(|v| format!("v{v}")))
    }

    /// The authoritative content is the local copy (new or modified locally).
    #[must_use]
    pub fn has_local_content(&self) -> bool {
        self.kind == NodeKind::File && (self.local_only || self.dirty_content)
    }

    /// The cached copy exists and matches the current remote content.
    #[must_use]
    pub fn is_cached(&self) -> bool {
        self.cached_key.is_some() && self.cached_key == self.content_key()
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

/// Whether an item's content is kept on this device. Folders pass their
/// setting down to everything inside, unless a descendant has its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Pin {
    /// Follow the parent folder.
    Inherit,
    /// Never keep, even inside a pinned folder.
    OnlineOnly,
    /// Always keep on this device.
    Pinned,
}

impl Pin {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Inherit => "inherit",
            Self::OnlineOnly => "online-only",
            Self::Pinned => "pinned",
        }
    }

    fn from_db(value: i64) -> Self {
        match value {
            1 => Self::Pinned,
            2 => Self::OnlineOnly,
            _ => Self::Inherit,
        }
    }

    fn to_db(self) -> i64 {
        match self {
            Self::Inherit => 0,
            Self::OnlineOnly => 2,
            Self::Pinned => 1,
        }
    }
}

impl std::str::FromStr for Pin {
    type Err = String;

    fn from_str(s: &str) -> std::result::Result<Self, String> {
        match s {
            "inherit" => Ok(Self::Inherit),
            "online-only" => Ok(Self::OnlineOnly),
            "pinned" => Ok(Self::Pinned),
            other => Err(format!(
                "unknown pin state {other:?} (expected inherit, pinned or online-only)"
            )),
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

/// What a complete listing would change in the store. The listing can be minutes old: each
/// difference is checked with Drive before it is applied (`sync::full_resync`).
#[derive(Debug, Default)]
pub struct ResyncDifferences {
    /// Listed items that differ from the store, parents before children.
    pub changed: Vec<RemoteItem>,
    /// Drive IDs of the listed items that are reachable from My Drive.
    pub listed: HashSet<String>,
    /// Drive IDs that the store knows and the listing does not have.
    pub removed: Vec<String>,
}

pub struct Store {
    conn: Connection,
    journal: Journal,
}

impl Store {
    /// Applies a batch of changes atomically together with the new change token.
    pub fn apply_changes(
        &mut self,
        changes: &[RemoteChange],
        new_change_token: &str,
    ) -> Result<ApplyOutcome> {
        let tx = self.conn.transaction()?;
        let db = Db {
            conn: &tx,
            journal: &self.journal,
        };
        if root_file_id(&db)?.is_none() {
            return Err(StoreError::NotInitialised);
        }
        let mut outcome = ApplyOutcome::default();
        for change in changes {
            // A change that fails is undone alone and left out, with a warning: the change log
            // would give the same batch again at each poll. The next full resync tries it again.
            tx.execute_batch("SAVEPOINT change")?;
            let mut applied = ApplyOutcome::default();
            if let Err(e) = apply_change(change, &db, &mut applied) {
                tracing::warn!(
                    file_id = change_file_id(change),
                    "a remote change is left out: {e}"
                );
                tx.execute_batch("ROLLBACK TO change; RELEASE change")?;
                continue;
            }
            tx.execute_batch("RELEASE change")?;
            outcome.merge(applied);
        }
        set_meta(&db, META_CHANGE_TOKEN, new_change_token)?;
        tx.commit()?;
        Ok(outcome)
    }

    /// Applies changes learnt outside the change log (upload results, conflict resolution).
    pub fn apply_remote(&mut self, changes: &[RemoteChange]) -> Result<ApplyOutcome> {
        let tx = self.conn.transaction()?;
        let db = Db {
            conn: &tx,
            journal: &self.journal,
        };
        let mut outcome = ApplyOutcome::default();
        for change in changes {
            apply_change(change, &db, &mut outcome)?;
        }
        tx.commit()?;
        Ok(outcome)
    }

    /// Number of items in the visible tree (root excluded). Items inside a detached folder
    /// keep their parent but are not reachable, so they are not counted.
    pub fn attached_count(&self) -> Result<u64> {
        Ok(self.conn.query_row(
            "WITH RECURSIVE sub(inode) AS (
                 SELECT ?1
                 UNION ALL
                 SELECT n.inode FROM nodes n JOIN sub ON n.parent_inode = sub.inode
             )
             SELECT COUNT(*) - 1 FROM sub",
            [ROOT_INODE],
            |r| r.get(0),
        )?)
    }

    /// Makes each later query on the nodes fail, for the tests of the errors of the store.
    #[cfg(test)]
    pub(crate) fn break_for_tests(&self) {
        let _ = self
            .conn
            .execute("ALTER TABLE nodes RENAME TO broken_nodes", []);
    }

    /// Total bytes held by the content cache, pinned content included.
    pub fn cache_usage(&self) -> Result<u64> {
        Ok(self.conn.query_row(
            "SELECT COALESCE(SUM(cached_size), 0) FROM nodes WHERE cached_key IS NOT NULL",
            [],
            |r| r.get(0),
        )?)
    }

    /// Cached entries of `inode` and everything below it.
    pub fn cached_in_subtree(&self, inode: Inode) -> Result<Vec<CachedEntry>> {
        let mut stmt = self.conn.prepare_cached(
            "WITH RECURSIVE sub(inode) AS (
                 SELECT ?1
                 UNION ALL
                 SELECT n.inode FROM nodes n JOIN sub ON n.parent_inode = sub.inode
             )
             SELECT inode, file_id, cached_size FROM nodes
             WHERE inode IN sub AND cached_key IS NOT NULL",
        )?;
        let rows = stmt.query_map([inode], cached_entry)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Evictable cached entries, least recently used first.
    pub fn cached_lru(&self) -> Result<Vec<CachedEntry>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT inode, file_id, cached_size FROM nodes \
             WHERE cached_key IS NOT NULL AND pinned = 0 AND local_only = 0 \
             AND dirty_content = 0 ORDER BY last_access, inode",
        )?;
        let rows = stmt.query_map([], cached_entry)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn change_token(&self) -> Result<Option<String>> {
        get_meta(&self.conn, META_CHANGE_TOKEN)
    }

    /// Children of a directory, in a stable order (by inode).
    pub fn children(&self, parent: Inode) -> Result<Vec<Node>> {
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT {NODE_COLUMNS} FROM nodes WHERE parent_inode = ?1 ORDER BY inode"
        ))?;
        let rows = stmt.query_map([parent], node_from_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn clear_cached(&self, inode: Inode) -> Result<()> {
        self.db().write_nodes(
            "UPDATE nodes SET cached_key = NULL, cached_size = NULL, last_access = NULL \
             WHERE inode = ?1",
            [inode],
        )?;
        Ok(())
    }

    pub fn clear_tombstone(&self, file_id: &str) -> Result<()> {
        self.conn
            .execute("DELETE FROM tombstones WHERE file_id = ?1", [file_id])?;
        Ok(())
    }

    /// Creates a file or folder under `parent` with the exact name typed locally.
    pub fn create_local(
        &mut self,
        kind: NodeKind,
        local_name: &str,
        parent: Inode,
    ) -> Result<Node> {
        let tx = self.conn.transaction()?;
        let db = Db {
            conn: &tx,
            journal: &self.journal,
        };
        let parent_file_id = visible_directory(&db, parent)?;
        if name_taken(&db, local_name, parent)? {
            return Err(StoreError::NameTaken);
        }
        let name = naming::drive_name(local_name);
        let mime_type = match kind {
            NodeKind::Directory => crate::remote::FOLDER_MIME,
            _ => "application/octet-stream",
        };
        let now = to_ns(SystemTime::now());
        let id = new_local_id(&db)?;
        db.write_nodes(
            "INSERT INTO nodes (file_id, parent_file_id, parent_inode, name, local_name, base_name, \
             kind, mime_type, size, modified_ns, created_ns, local_only, dirty_content, ignored, \
             last_write) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 0, ?9, ?9, 1, ?10, ?11, ?12)",
            params![
                id,
                parent_file_id,
                parent,
                name,
                local_name,
                base_name_for(kind, mime_type, &name),
                kind.to_db(),
                mime_type,
                now,
                kind == NodeKind::File,
                naming::is_ignored(local_name) || is_ignored_node(&db, parent)?,
                now_ms(),
            ],
        )?;
        let inode: Inode = tx.last_insert_rowid().cast_unsigned();
        refresh_pinned(&db, inode)?;
        tx.commit()?;
        self.get(inode)?.ok_or(StoreError::UnknownNode(inode))
    }

    /// Deletes an item locally. Items that exist on Drive get a tombstone so the uploader moves
    /// them to the Drive trash. Folders must be empty.
    pub fn delete_local(&mut self, inode: Inode) -> Result<Node> {
        let tx = self.conn.transaction()?;
        let db = Db {
            conn: &tx,
            journal: &self.journal,
        };
        let node = tx
            .query_row(
                &format!("SELECT {NODE_COLUMNS} FROM nodes WHERE inode = ?1"),
                [inode],
                node_from_row,
            )
            .optional()?
            .filter(|n| n.inode != ROOT_INODE)
            .ok_or(StoreError::UnknownNode(inode))?;
        if !node.local_only && !node.ignored {
            tx.execute(
                "INSERT OR REPLACE INTO tombstones (file_id, name, deleted_at) VALUES (?1, ?2, ?3)",
                params![node.file_id, node.name, now_secs()],
            )?;
        }
        // Children of a deleted folder: none through the filesystem (rmdir needs it empty).
        db.write_nodes(
            "UPDATE nodes SET parent_inode = NULL, local_name = NULL WHERE parent_inode = ?1",
            [inode],
        )?;
        db.write_nodes("DELETE FROM nodes WHERE inode = ?1", [inode])?;
        tx.commit()?;
        Ok(node)
    }

    /// Bytes of evictable (not pinned) cached content: what the cache budget applies to.
    pub fn evictable_usage(&self) -> Result<u64> {
        Ok(self.conn.query_row(
            "SELECT COALESCE(SUM(cached_size), 0) FROM nodes \
             WHERE cached_key IS NOT NULL AND pinned = 0 AND local_only = 0 \
             AND dirty_content = 0",
            [],
            |r| r.get(0),
        )?)
    }

    /// Records that a rename or move was applied on Drive, unless it changed again meanwhile.
    pub fn finish_rename(&self, inode: Inode, item: &RemoteItem) -> Result<()> {
        self.db().write_nodes(
            "UPDATE nodes SET dirty_meta = 0, version = ?4 \
             WHERE inode = ?1 AND name = ?2 AND parent_file_id IS ?3",
            params![inode, item.name, item.parents.first(), item.version],
        )?;
        Ok(())
    }

    /// Applies the differences of a full resync, as checked with Drive, and records it.
    pub fn finish_resync(
        &mut self,
        change_token: &str,
        changes: &[RemoteChange],
    ) -> Result<ApplyOutcome> {
        if !changes.is_empty() {
            tracing::info!(count = changes.len(), "full resync found differences");
        }
        let outcome = self.apply_changes(changes, change_token)?;
        set_meta(&self.conn, META_LAST_FULL_SYNC, &now_secs().to_string())?;
        Ok(outcome)
    }

    /// Records the result of the creation or the upload of `inode` on Drive.
    /// If the file changed after `written_at`, it stays dirty for the next upload.
    pub fn finish_upload(
        &mut self,
        inode: Inode,
        item: &RemoteItem,
        written_at: Option<i64>,
    ) -> Result<()> {
        let tx = self.conn.transaction()?;
        let db = Db {
            conn: &tx,
            journal: &self.journal,
        };
        let (old_id, last_write, name, parent_file_id, kind): (String, Option<i64>, String, Option<String>, i64) =
            tx.query_row(
                "SELECT file_id, last_write, name, parent_file_id, kind FROM nodes WHERE inode = ?1",
                [inode],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .optional()?
            .ok_or(StoreError::UnknownNode(inode))?;
        let is_file = NodeKind::from_db(kind) == NodeKind::File;
        let key = item
            .md5
            .clone()
            .or_else(|| item.version.map(|v| format!("v{v}")));
        let still_dirty = is_file && last_write != written_at;
        // Renamed or moved locally while the request was in flight.
        let meta_changed = name != item.name || parent_file_id.as_ref() != item.parents.first();
        db.write_nodes(
            "UPDATE nodes SET file_id = ?2, md5 = ?3, version = ?4, mime_type = ?5, \
             created_ns = ?6, local_only = 0, dirty_content = ?7, dirty_meta = ?8, \
             base_key = CASE WHEN ?7 THEN ?9 ELSE NULL END, \
             cached_key = CASE WHEN ?10 AND NOT ?7 THEN ?9 ELSE cached_key END, \
             cached_size = CASE WHEN ?10 AND NOT ?7 THEN size ELSE cached_size END, \
             modified_ns = CASE WHEN ?7 THEN modified_ns ELSE ?12 END, \
             last_access = ?11 WHERE inode = ?1",
            params![
                inode,
                item.id,
                item.md5,
                item.version,
                item.mime_type,
                to_ns(item.created),
                still_dirty,
                meta_changed,
                key,
                is_file,
                now_secs(),
                to_ns(item.modified),
            ],
        )?;
        if old_id != item.id {
            db.write_nodes(
                "UPDATE nodes SET parent_file_id = ?2 WHERE parent_file_id = ?1",
                params![old_id, item.id],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn get(&self, inode: Inode) -> Result<Option<Node>> {
        Ok(self
            .conn
            .query_row(
                &format!("SELECT {NODE_COLUMNS} FROM nodes WHERE inode = ?1"),
                [inode],
                node_from_row,
            )
            .optional()?)
    }

    pub fn get_by_file_id(&self, file_id: &str) -> Result<Option<Node>> {
        node_by_file_id(&self.conn, file_id)
    }

    /// Whether the initial listing has been loaded.
    pub fn is_initialised(&self) -> Result<bool> {
        Ok(self.change_token()?.is_some())
    }

    /// When the store last matched a complete listing.
    pub fn last_full_sync(&self) -> Result<Option<SystemTime>> {
        Ok(get_meta(&self.conn, META_LAST_FULL_SYNC)?
            .and_then(|v| v.parse::<i64>().ok())
            .map(|secs| from_ns(secs.saturating_mul(1_000_000_000))))
    }

    /// Latest write (milliseconds) among files waiting to be uploaded.
    pub fn last_pending_write(&self) -> Result<Option<i64>> {
        Ok(self.conn.query_row(
            "SELECT MAX(last_write) FROM nodes WHERE kind = ?1 AND ignored = 0 \
             AND (local_only = 1 OR dirty_content = 1)",
            [NodeKind::File.to_db()],
            |r| r.get(0),
        )?)
    }

    /// Time of the last local write (milliseconds), to detect writes during an upload.
    pub fn last_write(&self, inode: Inode) -> Result<Option<i64>> {
        Ok(self
            .conn
            .query_row(
                "SELECT last_write FROM nodes WHERE inode = ?1",
                [inode],
                |r| r.get(0),
            )
            .optional()?
            .flatten())
    }

    /// Loads the full listing of My Drive, and the position where the change log starts.
    /// The oldest item keeps the plain name, so the duplicate names are always the same.
    pub fn load_initial(
        &mut self,
        change_token: &str,
        items: Vec<RemoteItem>,
        root_id: &str,
    ) -> Result<()> {
        let tx = self.conn.transaction()?;
        let db = Db {
            conn: &tx,
            journal: &self.journal,
        };
        ensure_root(&db, root_id)?;
        let mut outcome = ApplyOutcome::default();
        for item in reachable_in_order(items, root_id) {
            upsert(&db, &item, &mut outcome)?;
        }
        set_meta(&db, META_LAST_FULL_SYNC, &now_secs().to_string())?;
        set_meta(&db, META_CHANGE_TOKEN, change_token)?;
        tx.commit()?;
        Ok(())
    }

    /// Records a local write: new size and time, content to upload. The remote version the
    /// edits start from is remembered on the first write, for conflict detection.
    pub fn local_write(&self, inode: Inode, modified: SystemTime, size: u64) -> Result<()> {
        let changed = self.db().write_nodes(
            "UPDATE nodes SET size = ?2, modified_ns = ?3, last_write = ?4, \
             base_key = CASE WHEN dirty_content = 0 AND local_only = 0 \
                             THEN COALESCE(cached_key, md5, 'v' || version) ELSE base_key END, \
             dirty_content = 1 WHERE inode = ?1 AND kind = ?5",
            params![
                inode,
                size,
                to_ns(modified),
                now_ms(),
                NodeKind::File.to_db()
            ],
        )?;
        if changed == 0 {
            return Err(StoreError::UnknownNode(inode));
        }
        Ok(())
    }

    pub fn lookup(&self, local_name: &str, parent: Inode) -> Result<Option<Node>> {
        Ok(self
            .conn
            .query_row(
                &format!(
                    "SELECT {NODE_COLUMNS} FROM nodes WHERE parent_inode = ?1 AND local_name = ?2"
                ),
                params![parent, local_name],
                node_from_row,
            )
            .optional()?)
    }

    /// Wakes `changed` after each write to the nodes, for the signals of the daemon.
    pub fn notify_changes(&mut self, changed: Arc<Notify>) {
        self.journal.waker = Some(changed);
    }

    pub fn open(path: &Path) -> Result<Self> {
        Self::init(Connection::open(path)?)
    }

    pub fn open_in_memory() -> Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    /// Local path from the root to `inode`, empty for the root. `None` if the node is detached.
    pub fn path_of(&self, inode: Inode) -> Result<Option<Vec<String>>> {
        const MAX_DEPTH: usize = 4096;
        let mut components = Vec::new();
        let mut current = inode;
        while current != ROOT_INODE {
            if components.len() > MAX_DEPTH {
                return Ok(None);
            }
            let node = match self.get(current)? {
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
        Ok(Some(components))
    }

    /// Folders to create on Drive, parents before children.
    pub fn pending_folders(&self) -> Result<Vec<Node>> {
        self.pending("local_only = 1 AND kind = ?1", NodeKind::Directory)
    }

    /// Items renamed or moved locally (already on Drive).
    pub fn pending_renames(&self) -> Result<Vec<Node>> {
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT {NODE_COLUMNS} FROM nodes WHERE dirty_meta = 1 AND local_only = 0 \
             AND ignored = 0 ORDER BY inode"
        ))?;
        let rows = stmt.query_map([], node_from_row)?;
        Ok(rows
            .collect::<rusqlite::Result<Vec<_>>>()?
            .into_iter()
            .filter(|n| is_visible(&self.conn, n.inode).unwrap_or(false))
            .collect())
    }

    pub fn pending_stats(&self) -> Result<PendingStats> {
        let (folders, uploads, upload_bytes, renames): (u64, u64, u64, u64) = self.conn.query_row(
            "SELECT \
               COALESCE(SUM(CASE WHEN local_only = 1 AND kind = ?1 THEN 1 ELSE 0 END), 0), \
               COALESCE(SUM(CASE WHEN (local_only = 1 OR dirty_content = 1) AND kind = ?2 \
                                 THEN 1 ELSE 0 END), 0), \
               COALESCE(SUM(CASE WHEN (local_only = 1 OR dirty_content = 1) AND kind = ?2 \
                                 THEN size ELSE 0 END), 0), \
               COALESCE(SUM(CASE WHEN dirty_meta = 1 AND local_only = 0 THEN 1 ELSE 0 END), 0) \
             FROM nodes WHERE ignored = 0 AND parent_inode IS NOT NULL",
            params![NodeKind::Directory.to_db(), NodeKind::File.to_db()],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )?;
        let deletions = self
            .conn
            .query_row("SELECT COUNT(*) FROM tombstones", [], |r| r.get(0))?;
        Ok(PendingStats {
            deletions,
            folders,
            renames,
            upload_bytes,
            uploads,
        })
    }

    /// Files whose local content must be uploaded, idle since `idle_since` (no write after it).
    pub fn pending_uploads(&self, idle_since: SystemTime) -> Result<Vec<Node>> {
        let mut nodes = self.pending(
            "(local_only = 1 OR dirty_content = 1) AND kind = ?1",
            NodeKind::File,
        )?;
        let limit = to_ns(idle_since) / 1_000_000;
        let mut stmt = self
            .conn
            .prepare_cached("SELECT last_write FROM nodes WHERE inode = ?1")?;
        let mut idle = Vec::with_capacity(nodes.len());
        for node in nodes.drain(..) {
            let last: Option<i64> = stmt.query_row([node.inode], |r| r.get(0))?;
            if last.is_none_or(|t| t <= limit) {
                idle.push(node);
            }
        }
        Ok(idle)
    }

    pub fn pin_stats(&self) -> Result<PinStats> {
        Ok(self.conn.query_row(
            &format!(
                "SELECT COUNT(*), COALESCE(SUM(size), 0), \
                 COALESCE(SUM(CASE WHEN {NOT_CURRENT} THEN 1 ELSE 0 END), 0), \
                 COALESCE(SUM(CASE WHEN {NOT_CURRENT} THEN size ELSE 0 END), 0) \
                 FROM nodes WHERE pinned = 1 AND kind = ?1 AND parent_inode IS NOT NULL"
            ),
            [NodeKind::File.to_db()],
            |r| {
                Ok(PinStats {
                    bytes: r.get(1)?,
                    files: r.get(0)?,
                    missing_bytes: r.get(3)?,
                    missing_files: r.get(2)?,
                })
            },
        )?)
    }

    /// Pinned files whose current content is not cached yet.
    pub fn pinned_missing(&self) -> Result<Vec<Node>> {
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT {NODE_COLUMNS} FROM nodes WHERE pinned = 1 AND kind = ?1 \
             AND parent_inode IS NOT NULL AND local_only = 0 AND dirty_content = 0 \
             AND {NOT_CURRENT} ORDER BY inode"
        ))?;
        let rows = stmt.query_map([NodeKind::File.to_db()], node_from_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Drive ID of the folder holding `inode`, once that folder exists on Drive.
    pub fn remote_parent(&self, inode: Inode) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "SELECT p.file_id FROM nodes n JOIN nodes p ON p.inode = n.parent_inode \
                 WHERE n.inode = ?1 AND p.local_only = 0",
                [inode],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// Renames and/or moves an item to a free name typed locally.
    pub fn rename_local(&mut self, inode: Inode, new_name: &str, new_parent: Inode) -> Result<()> {
        let tx = self.conn.transaction()?;
        let db = Db {
            conn: &tx,
            journal: &self.journal,
        };
        let parent_file_id = visible_directory(&db, new_parent)?;
        if !is_visible(&db, inode)? || inode == ROOT_INODE {
            return Err(StoreError::UnknownNode(inode));
        }
        if name_taken(&db, new_name, new_parent)? {
            return Err(StoreError::NameTaken);
        }
        let (kind, mime_type, old_parent): (i64, String, Inode) = tx.query_row(
            "SELECT kind, mime_type, parent_inode FROM nodes WHERE inode = ?1",
            [inode],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        let into_ignored_folder = is_ignored_node(&db, new_parent)?;
        match (is_ignored_node(&db, old_parent)?, into_ignored_folder) {
            // Restoring from the desktop trash: the content may only be in the Drive trash.
            (true, false) => return Err(StoreError::InTrash),
            // Moving to the desktop trash: the item goes to the Drive trash, and stays here.
            (false, true) => leave_drive(&db, inode)?,
            _ => {}
        }
        let name = naming::drive_name(new_name);
        db.write_nodes(
            "UPDATE nodes SET parent_inode = ?2, parent_file_id = ?3, name = ?4, local_name = ?5, \
             base_name = ?6, ignored = ?7, dirty_meta = CASE WHEN local_only = 1 THEN 0 ELSE 1 END \
             WHERE inode = ?1",
            params![
                inode,
                new_parent,
                parent_file_id,
                name,
                new_name,
                base_name_for(NodeKind::from_db(kind), &mime_type, &name),
                naming::is_ignored(new_name) || into_ignored_folder,
            ],
        )?;
        refresh_pinned(&db, inode)?;
        tx.commit()?;
        Ok(())
    }

    /// Atomic save (`rename(temp, target)`): `source` takes the place and the Drive ID of `target`.
    /// Its content becomes a new version of the file. A `source` on Drive goes to the trash.
    pub fn replace_content(&mut self, source: Inode, target: Inode) -> Result<()> {
        let tx = self.conn.transaction()?;
        let db = Db {
            conn: &tx,
            journal: &self.journal,
        };
        let get = |inode: Inode| {
            tx.query_row(
                &format!("SELECT {NODE_COLUMNS} FROM nodes WHERE inode = ?1"),
                [inode],
                node_from_row,
            )
            .optional()?
            .ok_or(StoreError::UnknownNode(inode))
        };
        let (dst, src) = (get(target)?, get(source)?);
        if dst.kind != NodeKind::File || src.kind != NodeKind::File {
            return Err(StoreError::UnknownNode(target));
        }
        let parent = dst.parent_inode.ok_or(StoreError::UnknownNode(target))?;
        if !src.local_only && !src.ignored {
            tx.execute(
                "INSERT OR REPLACE INTO tombstones (file_id, name, deleted_at) VALUES (?1, ?2, ?3)",
                params![src.file_id, src.name, now_secs()],
            )?;
        }
        let base = edit_base(&dst);
        db.write_nodes("DELETE FROM nodes WHERE inode = ?1", [target])?;
        db.write_nodes(
            "UPDATE nodes SET file_id = ?2, parent_inode = ?3, parent_file_id = \
                 (SELECT file_id FROM nodes WHERE inode = ?3), \
             name = ?4, local_name = ?5, base_name = ?6, mime_type = ?7, md5 = ?8, version = ?9, \
             created_ns = ?10, pin = ?11, local_only = ?12, dirty_meta = ?13, base_key = ?14, \
             ignored = ?15, dirty_content = 1, last_write = ?16 WHERE inode = ?1",
            params![
                source,
                dst.file_id,
                parent,
                dst.name,
                dst.local_name,
                dst.base_name(),
                dst.mime_type,
                dst.md5,
                dst.version,
                to_ns(dst.created),
                dst.pin.to_db(),
                dst.local_only,
                dst.dirty_meta,
                base,
                dst.ignored,
                now_ms(),
            ],
        )?;
        refresh_pinned(&db, source)?;
        tx.commit()?;
        Ok(())
    }

    /// Follows local names from the root (`[]` is the root itself).
    pub fn resolve(&self, components: &[&str]) -> Result<Option<Node>> {
        let mut node = self.get(ROOT_INODE)?;
        for component in components {
            node = match node {
                None => return Ok(None),
                Some(parent) => self.lookup(component, parent.inode)?,
            };
        }
        Ok(node)
    }

    /// The differences between a full listing and the store: what the change log missed.
    /// Only they are applied, so the other items keep their inode and their local name.
    pub fn resync_differences(
        &self,
        items: Vec<RemoteItem>,
        root_id: &str,
    ) -> Result<ResyncDifferences> {
        match self.root_file_id()? {
            None => return Err(StoreError::NotInitialised),
            Some(stored) if stored != root_id => {
                return Err(StoreError::RootMismatch {
                    actual: root_id.to_owned(),
                    stored,
                });
            }
            Some(_) => {}
        }
        let remote = reachable_in_order(items, root_id);
        let listed: HashSet<String> = remote.iter().map(|i| i.id.clone()).collect();
        let local = self.snapshot()?;
        let mut removed: Vec<String> = local
            .iter()
            .filter(|(id, known)| *id != root_id && !known.local_only && !listed.contains(*id))
            .map(|(id, _)| id.clone())
            .collect();
        removed.sort();
        let changed = remote
            .into_iter()
            .filter(|item| local.get(&item.id).is_none_or(|known| !known.matches(item)))
            .collect();
        Ok(ResyncDifferences {
            changed,
            listed,
            removed,
        })
    }

    pub fn root_file_id(&self) -> Result<Option<String>> {
        root_file_id(&self.conn)
    }

    /// Records that the content `key` of `inode` is now cached locally.
    pub fn set_cached(&self, inode: Inode, key: &str, size: u64) -> Result<()> {
        self.db().write_nodes(
            "UPDATE nodes SET cached_key = ?2, cached_size = ?3, last_access = ?4 WHERE inode = ?1",
            params![inode, key, size, now_secs()],
        )?;
        Ok(())
    }

    /// Changes the modification time only (`touch`): kept locally, not sent to Drive.
    pub fn set_modified(&self, inode: Inode, modified: SystemTime) -> Result<()> {
        self.db().write_nodes(
            "UPDATE nodes SET modified_ns = ?2 WHERE inode = ?1",
            params![inode, to_ns(modified)],
        )?;
        Ok(())
    }

    /// Sets the explicit pin of `inode`. Settings inside it are reset, as on Windows: pinning
    /// or freeing a folder applies to everything it contains.
    pub fn set_pin(&mut self, inode: Inode, pin: Pin) -> Result<()> {
        let tx = self.conn.transaction()?;
        let db = Db {
            conn: &tx,
            journal: &self.journal,
        };
        if !is_visible(&db, inode)? {
            return Err(StoreError::UnknownNode(inode));
        }
        db.write_nodes(
            "WITH RECURSIVE sub(inode) AS (
                 SELECT inode FROM nodes WHERE parent_inode = ?1
                 UNION ALL
                 SELECT n.inode FROM nodes n JOIN sub ON n.parent_inode = sub.inode
             )
             UPDATE nodes SET pin = 0 WHERE inode IN sub AND pin != 0",
            [inode],
        )?;
        db.write_nodes(
            "UPDATE nodes SET pin = ?2 WHERE inode = ?1",
            params![inode, pin.to_db()],
        )?;
        refresh_pinned(&db, inode)?;
        tx.commit()?;
        Ok(())
    }

    /// Conflict: the local edits of `inode` become a new local file named `conflict_name`.
    /// The caller then adds the remote original again with [`Self::apply_remote`].
    pub fn split_conflict(&mut self, conflict_name: &str, inode: Inode) -> Result<ApplyOutcome> {
        let tx = self.conn.transaction()?;
        let db = Db {
            conn: &tx,
            journal: &self.journal,
        };
        let node = tx
            .query_row(
                &format!("SELECT {NODE_COLUMNS} FROM nodes WHERE inode = ?1"),
                [inode],
                node_from_row,
            )
            .optional()?
            .ok_or(StoreError::UnknownNode(inode))?;
        let parent = node.parent_inode.ok_or(StoreError::UnknownNode(inode))?;
        let mut outcome = ApplyOutcome::default();
        if let Some(old) = &node.local_name {
            outcome.invalidate(Invalidation::Entry {
                name: old.clone(),
                parent,
            });
        }
        outcome.invalidate(Invalidation::Inode(parent));
        make_local_only(&db, inode)?;
        let name = naming::drive_name(conflict_name);
        let base = base_name_for(node.kind, &node.mime_type, &name);
        db.write_nodes(
            "UPDATE nodes SET name = ?2, base_name = ?3, local_name = NULL WHERE inode = ?1",
            params![inode, name, base],
        )?;
        assign_name(&base, &db, inode, &mut outcome, parent)?;
        tx.commit()?;
        Ok(outcome)
    }

    /// `inode` and everything below it.
    pub fn subtree(&self, inode: Inode) -> Result<Vec<Inode>> {
        let mut stmt = self.conn.prepare_cached(
            "WITH RECURSIVE sub(inode) AS (
                 SELECT ?1
                 UNION ALL
                 SELECT n.inode FROM nodes n JOIN sub ON n.parent_inode = sub.inode
             )
             SELECT inode FROM sub",
        )?;
        let rows = stmt.query_map([inode], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// The inodes written since the last call, deleted ones included. A write that changes
    /// nothing visible is in it too: the reader compares the states.
    pub fn take_changed(&self) -> Vec<Inode> {
        std::mem::take(&mut *self.journal.inodes.borrow_mut())
            .into_iter()
            .collect()
    }

    pub fn tombstones(&self) -> Result<Vec<Tombstone>> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT file_id, name FROM tombstones ORDER BY deleted_at, file_id")?;
        let rows = stmt.query_map([], |r| {
            Ok(Tombstone {
                file_id: r.get(0)?,
                name: r.get(1)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Marks a cached entry as recently used (for LRU eviction).
    pub fn touch(&self, inode: Inode) -> Result<()> {
        // The only write out of the journal: the time of access changes no state and no status.
        // Each open of a file calls it, and must not make the daemon send events.
        self.conn.execute(
            "UPDATE nodes SET last_access = ?2 WHERE inode = ?1 AND cached_key IS NOT NULL",
            params![inode, now_secs()],
        )?;
        Ok(())
    }

    fn db(&self) -> Db<'_> {
        Db {
            conn: &self.conn,
            journal: &self.journal,
        }
    }

    fn init(conn: Connection) -> Result<Self> {
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        let version: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
        if version > SCHEMA_VERSION {
            return Err(StoreError::NewerSchema(version));
        }
        // The steps of the schema run before a reader of the journal exists: they write directly.
        let journal = Journal::default();
        if version < 1 {
            conn.execute_batch(
                "CREATE TABLE nodes (
                    inode           INTEGER PRIMARY KEY AUTOINCREMENT,
                    file_id         TEXT NOT NULL UNIQUE,
                    parent_file_id  TEXT,
                    parent_inode    INTEGER,
                    name            TEXT NOT NULL,
                    local_name      TEXT,
                    base_name       TEXT NOT NULL,
                    kind            INTEGER NOT NULL,
                    mime_type       TEXT NOT NULL,
                    size            INTEGER NOT NULL,
                    modified_ns     INTEGER NOT NULL,
                    created_ns      INTEGER NOT NULL,
                    md5             TEXT,
                    version         INTEGER,
                    shortcut_target TEXT,
                    cached_key      TEXT,
                    cached_size     INTEGER,
                    last_access     INTEGER
                );
                CREATE UNIQUE INDEX nodes_local_name ON nodes(parent_inode, local_name)
                    WHERE parent_inode IS NOT NULL;
                CREATE INDEX nodes_base_name ON nodes(parent_inode, base_name);
                CREATE INDEX nodes_parent_file_id ON nodes(parent_file_id);
                CREATE INDEX nodes_cache ON nodes(last_access) WHERE cached_key IS NOT NULL;
                CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
                PRAGMA user_version = 1;",
            )?;
        }
        if version < 2 {
            conn.execute_batch(
                "ALTER TABLE nodes ADD COLUMN pin INTEGER NOT NULL DEFAULT 0;
                 ALTER TABLE nodes ADD COLUMN pinned INTEGER NOT NULL DEFAULT 0;
                 CREATE INDEX nodes_pinned ON nodes(pinned) WHERE pinned = 1;
                 PRAGMA user_version = 2;",
            )?;
        }
        if version < 3 {
            // Contents are now cached by inode (stable when a local file gets its Drive ID):
            // forget the old cache, the files are fetched again on demand.
            conn.execute_batch(
                "ALTER TABLE nodes ADD COLUMN local_only INTEGER NOT NULL DEFAULT 0;
                 ALTER TABLE nodes ADD COLUMN dirty_content INTEGER NOT NULL DEFAULT 0;
                 ALTER TABLE nodes ADD COLUMN dirty_meta INTEGER NOT NULL DEFAULT 0;
                 ALTER TABLE nodes ADD COLUMN base_key TEXT;
                 ALTER TABLE nodes ADD COLUMN ignored INTEGER NOT NULL DEFAULT 0;
                 ALTER TABLE nodes ADD COLUMN last_write INTEGER;
                 CREATE INDEX nodes_pending ON nodes(inode)
                     WHERE local_only = 1 OR dirty_content = 1 OR dirty_meta = 1;
                 CREATE TABLE tombstones (
                     file_id    TEXT PRIMARY KEY,
                     name       TEXT NOT NULL,
                     deleted_at INTEGER NOT NULL
                 );
                 UPDATE nodes SET cached_key = NULL, cached_size = NULL, last_access = NULL;
                 PRAGMA user_version = 3;",
            )?;
        }
        if version < 5 {
            // What each desktop trash copy stood for on Drive, to take it back when restored
            // there. Before the step to 4, which already moves items to the desktop trash.
            conn.execute_batch(
                "ALTER TABLE nodes ADD COLUMN trashed_from TEXT;
                 CREATE INDEX nodes_trashed_from ON nodes(trashed_from)
                     WHERE trashed_from IS NOT NULL;",
            )?;
        }
        if version < 4 {
            // Items inside ignored folders (the desktop trash, `.Trash-1000`) were waiting to be
            // sent to Drive: they now stay local, and those on Drive go to the Drive trash.
            let tx = conn.unchecked_transaction()?;
            let db = Db {
                conn: &tx,
                journal: &journal,
            };
            for inode in inside_ignored_folders(&tx)? {
                leave_drive(&db, inode)?;
            }
            tx.execute_batch("PRAGMA user_version = 4;")?;
            tx.commit()?;
        }
        if version < 5 {
            conn.execute_batch("PRAGMA user_version = 5;")?;
        }
        Ok(Self { conn, journal })
    }

    fn pending(&self, condition: &str, kind: NodeKind) -> Result<Vec<Node>> {
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT {NODE_COLUMNS} FROM nodes WHERE {condition} AND ignored = 0 ORDER BY inode"
        ))?;
        let rows = stmt.query_map([kind.to_db()], node_from_row)?;
        Ok(rows
            .collect::<rusqlite::Result<Vec<_>>>()?
            .into_iter()
            .filter(|n| is_visible(&self.conn, n.inode).unwrap_or(false))
            .collect())
    }

    /// Comparable metadata of every node, by file ID.
    fn snapshot(&self) -> Result<HashMap<String, KnownItem>> {
        let mut stmt = self.conn.prepare(
            "SELECT file_id, parent_file_id, parent_inode, name, mime_type, md5, version, \
             modified_ns, shortcut_target, local_only FROM nodes",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                KnownItem {
                    attached: r.get::<_, Option<Inode>>(2)?.is_some(),
                    local_only: r.get(9)?,
                    md5: r.get(5)?,
                    mime_type: r.get(4)?,
                    modified_ns: r.get(7)?,
                    name: r.get(3)?,
                    parent_file_id: r.get(1)?,
                    shortcut_target: r.get(8)?,
                    version: r.get(6)?,
                },
            ))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    /// Items of the desktop trash are in the Drive trash: they are restored from Drive.
    #[error("items in the trash folder cannot be moved out: restore them from Drive")]
    InTrash,
    #[error("an item with this name already exists")]
    NameTaken,
    #[error("the local state was created by a newer version of Lokal Drive (schema {0})")]
    NewerSchema(i64),
    #[error("the local state is not initialised")]
    NotInitialised,
    #[error("the local state belongs to another Google account (root {stored}, now {actual})")]
    RootMismatch { actual: String, stored: String },
    #[error("database error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("no such item (inode {0})")]
    UnknownNode(Inode),
}

/// A local deletion waiting to be sent to Drive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tombstone {
    pub file_id: String,
    pub name: String,
}

/// A connection or a transaction, with the journal of its writes to the nodes.
struct Db<'a> {
    conn: &'a Connection,
    journal: &'a Journal,
}

impl Db<'_> {
    /// The only way to write to the table `nodes`: the journal gets the inodes of the rows.
    fn write_nodes(&self, sql: &str, values: impl rusqlite::Params) -> Result<usize> {
        let mut stmt = self
            .conn
            .prepare_cached(&format!("{sql} RETURNING nodes.inode"))?;
        let inodes = stmt
            .query_map(values, |r| r.get::<_, Inode>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let count = inodes.len();
        if count == 0 {
            return Ok(0);
        }
        self.journal.inodes.borrow_mut().extend(inodes);
        if let Some(waker) = &self.journal.waker {
            waker.notify_one();
        }
        Ok(count)
    }
}

impl Deref for Db<'_> {
    type Target = Connection;

    fn deref(&self) -> &Connection {
        self.conn
    }
}

/// A Drive item as the store records it.
struct Incoming<'a> {
    base: String,
    item: &'a RemoteItem,
    kind: NodeKind,
    parent_file_id: Option<&'a String>,
    /// `None` while the parent folder is unknown: detached until it arrives.
    parent_inode: Option<Inode>,
    size: u64,
}

impl<'a> Incoming<'a> {
    fn new(conn: &Connection, item: &'a RemoteItem) -> Result<Self> {
        let parent_file_id = item.parents.first();
        let parent_inode = match parent_file_id {
            None => None,
            Some(p) => inode_of_directory(conn, p)?,
        };
        let kind = item.kind();
        let size = match kind {
            NodeKind::Directory | NodeKind::Shortcut => 0,
            NodeKind::File => item.size.unwrap_or(0),
            NodeKind::GoogleDoc => google_doc_content(&item.id).len() as u64,
        };
        Ok(Self {
            base: base_name_for(kind, &item.mime_type, &item.name),
            item,
            kind,
            parent_file_id,
            parent_inode,
            size,
        })
    }
}

/// The inodes written since the last [`Store::take_changed`].
#[derive(Default)]
struct Journal {
    inodes: RefCell<BTreeSet<Inode>>,
    /// Wakes the reader of the journal.
    waker: Option<Arc<Notify>>,
}

/// What the store knows about an item, to detect differences with a listing.
struct KnownItem {
    attached: bool,
    local_only: bool,
    md5: Option<String>,
    mime_type: String,
    modified_ns: i64,
    name: String,
    parent_file_id: Option<String>,
    shortcut_target: Option<String>,
    version: Option<i64>,
}

impl KnownItem {
    fn matches(&self, item: &RemoteItem) -> bool {
        self.attached
            && self.parent_file_id.as_ref() == item.parents.first()
            && self.name == item.name
            && self.mime_type == item.mime_type
            && self.md5 == item.md5
            && self.version == item.version
            && self.modified_ns == to_ns(item.modified)
            && self.shortcut_target == item.shortcut_target
    }
}

/// Attaches detached nodes whose Drive parent is the given folder, oldest first.
fn adopt_orphans(
    db: &Db<'_>,
    folder: Inode,
    folder_file_id: &str,
    outcome: &mut ApplyOutcome,
) -> Result<()> {
    let orphans: Vec<(Inode, String)> = {
        let mut stmt = db.prepare_cached(
            "SELECT inode, base_name FROM nodes \
             WHERE parent_file_id = ?1 AND parent_inode IS NULL AND inode != ?2 \
             ORDER BY created_ns, file_id",
        )?;
        let rows = stmt.query_map(params![folder_file_id, ROOT_INODE], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    for (inode, base) in orphans {
        // Never under itself: a loop (see `upsert`).
        if inside(inode, db, folder)? {
            continue;
        }
        db.write_nodes(
            "UPDATE nodes SET parent_inode = ?2 WHERE inode = ?1",
            params![inode, folder],
        )?;
        assign_name(&base, db, inode, outcome, folder)?;
        refresh_pinned(db, inode)?;
        outcome.invalidate(Invalidation::Inode(folder));
    }
    Ok(())
}

/// Applies one remote change to the store.
fn apply_change(change: &RemoteChange, db: &Db<'_>, outcome: &mut ApplyOutcome) -> Result<()> {
    match change {
        RemoteChange::Removed { file_id } => remove(db, file_id, outcome),
        RemoteChange::Changed(item) if item.trashed => remove(db, &item.id, outcome),
        RemoteChange::Changed(item) => upsert(db, item, outcome),
    }
}

/// Gives `inode` its name under `parent`, or the first free ` (n)` variant of it.
/// A node with a ` (n)` name gives the plain name back to the node that really has it.
fn assign_name(
    base: &str,
    db: &Db<'_>,
    inode: Inode,
    outcome: &mut ApplyOutcome,
    parent: Inode,
) -> Result<()> {
    let holder: Option<(Inode, String)> = db
        .query_row(
            "SELECT inode, base_name FROM nodes WHERE parent_inode = ?1 AND local_name = ?2",
            params![parent, base],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let name = match holder {
        None => base.to_owned(),
        Some((_, holder_base)) if holder_base == base => free_name(base, db, inode, parent)?,
        Some((holder_inode, holder_base)) => {
            let displaced = free_name(&holder_base, db, holder_inode, parent)?;
            db.write_nodes(
                "UPDATE nodes SET local_name = ?2 WHERE inode = ?1",
                params![holder_inode, displaced],
            )?;
            outcome.invalidate(Invalidation::Entry {
                name: base.to_owned(),
                parent,
            });
            outcome.invalidate(Invalidation::Inode(holder_inode));
            base.to_owned()
        }
    };
    db.write_nodes(
        "UPDATE nodes SET local_name = ?2 WHERE inode = ?1",
        params![inode, name],
    )?;
    Ok(())
}

fn base_name_for(kind: NodeKind, mime_type: &str, name: &str) -> String {
    let extension = (kind == NodeKind::GoogleDoc).then(|| google_doc_extension(mime_type));
    naming::base_name(name, extension)
}

fn cached_entry(r: &Row<'_>) -> rusqlite::Result<CachedEntry> {
    Ok(CachedEntry {
        file_id: r.get(1)?,
        inode: r.get(0)?,
        size: r.get::<_, Option<u64>>(2)?.unwrap_or(0),
    })
}

/// The Drive ID of the item of `change`.
fn change_file_id(change: &RemoteChange) -> &str {
    match change {
        RemoteChange::Changed(item) => &item.id,
        RemoteChange::Removed { file_id } => file_id,
    }
}

/// The version an edit of `node` replaces, for conflict detection: the one its local edits
/// started from, or else the cached one.
fn edit_base(node: &Node) -> Option<String> {
    if node.local_only || node.dirty_content {
        return node.base_key.clone();
    }
    node.cached_key.clone().or_else(|| node.content_key())
}

fn ensure_root(db: &Db<'_>, root_id: &str) -> Result<()> {
    match root_file_id(db)? {
        Some(stored) if stored == root_id => Ok(()),
        Some(stored) => Err(StoreError::RootMismatch {
            actual: root_id.to_owned(),
            stored,
        }),
        None => {
            db.write_nodes(
                "INSERT INTO nodes (inode, file_id, name, base_name, kind, mime_type, size, \
                 modified_ns, created_ns) VALUES (?1, ?2, '', '', ?3, ?4, 0, 0, 0)",
                params![
                    ROOT_INODE,
                    root_id,
                    NodeKind::Directory.to_db(),
                    crate::remote::FOLDER_MIME
                ],
            )?;
            Ok(())
        }
    }
}

/// Deletes a local item and everything under it, with their cached contents.
fn forget_subtree(db: &Db<'_>, outcome: &mut ApplyOutcome, top: Inode) -> Result<()> {
    let (parent, name): (Option<Inode>, Option<String>) = db.query_row(
        "SELECT parent_inode, local_name FROM nodes WHERE inode = ?1",
        [top],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    if let (Some(parent), Some(name)) = (parent, name) {
        outcome.invalidate(Invalidation::Entry { name, parent });
        outcome.invalidate(Invalidation::Inode(parent));
    }
    let subtree: Vec<(Inode, bool)> = {
        let mut stmt = db.prepare_cached(
            "WITH RECURSIVE sub(inode) AS (
                 SELECT ?1
                 UNION ALL
                 SELECT n.inode FROM nodes n JOIN sub ON n.parent_inode = sub.inode
             )
             SELECT n.inode, n.cached_key IS NOT NULL FROM nodes n JOIN sub USING (inode)",
        )?;
        let rows = stmt.query_map([top], |r| Ok((r.get(0)?, r.get(1)?)))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    for (inode, cached) in subtree {
        if cached {
            outcome.dropped_blobs.push(inode);
        }
        db.write_nodes("DELETE FROM nodes WHERE inode = ?1", [inode])?;
        outcome.invalidate(Invalidation::Inode(inode));
    }
    Ok(())
}

/// First variant of `base` that is neither held nor the base name of another sibling.
fn free_name(base: &str, conn: &Connection, except: Inode, parent: Inode) -> Result<String> {
    let mut stmt = conn.prepare_cached(
        "SELECT 1 FROM nodes WHERE parent_inode = ?1 \
         AND (local_name = ?2 OR (base_name = ?2 AND inode != ?3))",
    )?;
    let mut error = None;
    let name = naming::first_free(base, |candidate| {
        stmt.exists(params![parent, candidate, except])
            .unwrap_or_else(|e| {
                error = Some(e);
                false
            })
    });
    match error {
        None => Ok(name),
        Some(e) => Err(e.into()),
    }
}

fn from_ns(ns: i64) -> SystemTime {
    let magnitude = Duration::from_nanos(ns.unsigned_abs());
    if ns < 0 {
        return UNIX_EPOCH - magnitude;
    }
    UNIX_EPOCH + magnitude
}

fn get_meta(conn: &Connection, key: &str) -> Result<Option<String>> {
    Ok(conn
        .query_row("SELECT value FROM meta WHERE key = ?1", [key], |r| r.get(0))
        .optional()?)
}

/// Whether `inode` or anything below it holds data that exists only on this device.
fn has_pending_work(conn: &Connection, inode: Inode) -> Result<bool> {
    Ok(conn.query_row(
        "WITH RECURSIVE sub(inode) AS (
             SELECT ?1
             UNION ALL
             SELECT n.inode FROM nodes n JOIN sub ON n.parent_inode = sub.inode
         )
         SELECT EXISTS (SELECT 1 FROM nodes WHERE inode IN sub
                        AND (local_only = 1 OR dirty_content = 1))",
        [inode],
        |r| r.get(0),
    )?)
}

fn inode_of_directory(conn: &Connection, file_id: &str) -> Result<Option<Inode>> {
    Ok(conn
        .query_row(
            "SELECT inode FROM nodes WHERE file_id = ?1 AND kind = ?2",
            params![file_id, NodeKind::Directory.to_db()],
            |r| r.get(0),
        )
        .optional()?)
}

/// An item seen for the first time.
fn insert_new(db: &Db<'_>, incoming: &Incoming<'_>, outcome: &mut ApplyOutcome) -> Result<Inode> {
    let item = incoming.item;
    db.write_nodes(
        "INSERT INTO nodes (file_id, parent_file_id, parent_inode, name, base_name, kind, \
         mime_type, size, modified_ns, created_ns, md5, version, shortcut_target) \
         VALUES (?1, ?2, ?3, ?4, ?13, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
        params![
            item.id,
            incoming.parent_file_id,
            incoming.parent_inode,
            item.name,
            incoming.kind.to_db(),
            item.mime_type,
            incoming.size,
            to_ns(item.modified),
            to_ns(item.created),
            item.md5,
            item.version,
            item.shortcut_target,
            incoming.base,
        ],
    )?;
    let inode: Inode = db.last_insert_rowid().cast_unsigned();
    if let Some(parent) = incoming.parent_inode {
        assign_name(&incoming.base, db, inode, outcome, parent)?;
        outcome.invalidate(Invalidation::Inode(parent));
    }
    refresh_pinned(db, inode)?;
    Ok(inode)
}

/// Whether `inode` is `ancestor` or below it. Too deep counts as inside: a loop.
fn inside(ancestor: Inode, conn: &Connection, inode: Inode) -> Result<bool> {
    const MAX_DEPTH: usize = 4096;
    let mut current = inode;
    for _ in 0..MAX_DEPTH {
        if current == ancestor {
            return Ok(true);
        }
        let parent: Option<Inode> = conn
            .query_row(
                "SELECT parent_inode FROM nodes WHERE inode = ?1",
                [current],
                |r| r.get(0),
            )
            .optional()?
            .flatten();
        current = match parent {
            None => return Ok(false),
            Some(parent) => parent,
        };
    }
    Ok(true)
}

/// Not-ignored items directly inside an ignored folder.
fn inside_ignored_folders(conn: &Connection) -> Result<Vec<Inode>> {
    let mut stmt = conn.prepare(
        "SELECT n.inode FROM nodes n JOIN nodes p ON n.parent_inode = p.inode \
         WHERE n.ignored = 0 AND p.ignored = 1 ORDER BY n.inode",
    )?;
    let rows = stmt.query_map([], |r| r.get(0))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Whether `inode` is ignored (never sent to Drive), itself or through an ancestor.
fn is_ignored_node(conn: &Connection, inode: Inode) -> Result<bool> {
    Ok(conn
        .query_row("SELECT ignored FROM nodes WHERE inode = ?1", [inode], |r| {
            r.get(0)
        })
        .optional()?
        .unwrap_or(false))
}

fn is_tombstoned(conn: &Connection, file_id: &str) -> Result<bool> {
    Ok(conn
        .query_row(
            "SELECT 1 FROM tombstones WHERE file_id = ?1",
            [file_id],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

/// Whether `inode` is reachable from the root (a node inside a detached folder keeps its
/// parent but is not).
fn is_visible(conn: &Connection, inode: Inode) -> Result<bool> {
    let mut current = inode;
    for _ in 0..4096 {
        if current == ROOT_INODE {
            return Ok(true);
        }
        let parent: Option<Option<Inode>> = conn
            .query_row(
                "SELECT parent_inode FROM nodes WHERE inode = ?1",
                [current],
                |r| r.get(0),
            )
            .optional()?;
        match parent {
            Some(Some(parent)) => current = parent,
            _ => return Ok(false),
        }
    }
    Ok(false)
}

/// Takes `top` and its subtree out of Drive: the uploader moves them to the Drive trash.
/// The subtree becomes local and ignored. Its cached content stays readable.
fn leave_drive(db: &Db<'_>, top: Inode) -> Result<()> {
    let subtree: Vec<(Inode, Option<Inode>, String, String, bool, bool)> = {
        let mut stmt = db.prepare_cached(
            "WITH RECURSIVE sub(inode, depth) AS (
                 SELECT ?1, 0
                 UNION ALL
                 SELECT n.inode, sub.depth + 1 FROM nodes n JOIN sub ON n.parent_inode = sub.inode
             )
             SELECT n.inode, n.parent_inode, n.file_id, n.name, n.local_only, n.ignored
             FROM nodes n JOIN sub USING (inode) ORDER BY sub.depth, n.inode",
        )?;
        let rows = stmt.query_map([top], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
            ))
        })?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    // Trashing a folder on Drive trashes its content: only the topmost Drive items count.
    let mut on_drive = std::collections::HashSet::new();
    for (inode, parent, file_id, name, local_only, ignored) in &subtree {
        if *local_only || *ignored {
            continue;
        }
        on_drive.insert(*inode);
        // What each copy stood for on Drive, to take it back if it is restored there.
        db.write_nodes(
            "UPDATE nodes SET trashed_from = ?2 WHERE inode = ?1",
            params![inode, file_id],
        )?;
        if inode == &top || !parent.is_some_and(|p| on_drive.contains(&p)) {
            db.execute(
                "INSERT OR REPLACE INTO tombstones (file_id, name, deleted_at) VALUES (?1, ?2, ?3)",
                params![file_id, name, now_secs()],
            )?;
        }
    }
    for (inode, ..) in &subtree {
        db.write_nodes(
            "UPDATE nodes SET file_id = ?2, local_only = 1, ignored = 1, dirty_meta = 0, \
             base_key = NULL, md5 = NULL, version = NULL, pin = ?3, \
             dirty_content = CASE WHEN kind = ?4 THEN 1 ELSE 0 END WHERE inode = ?1",
            params![
                inode,
                new_local_id(db)?,
                Pin::Inherit.to_db(),
                NodeKind::File.to_db()
            ],
        )?;
    }
    for (inode, ..) in subtree.iter().skip(1) {
        db.write_nodes(
            "UPDATE nodes SET parent_file_id = \
                 (SELECT p.file_id FROM nodes p WHERE p.inode = nodes.parent_inode) \
             WHERE inode = ?1",
            [inode],
        )?;
    }
    refresh_pinned(db, top)?;
    Ok(())
}

/// Turns a node into a local-only one (to be uploaded as a new item), keeping its inode,
/// name and content. Its children follow its new placeholder ID.
fn make_local_only(db: &Db<'_>, inode: Inode) -> Result<()> {
    let old_id: String =
        db.query_row("SELECT file_id FROM nodes WHERE inode = ?1", [inode], |r| {
            r.get(0)
        })?;
    let new_id = new_local_id(db)?;
    db.write_nodes(
        "UPDATE nodes SET file_id = ?2, local_only = 1, dirty_meta = 0, base_key = NULL, \
         md5 = NULL, version = NULL, dirty_content = CASE WHEN kind = ?3 THEN 1 ELSE 0 END \
         WHERE inode = ?1",
        params![inode, new_id, NodeKind::File.to_db()],
    )?;
    db.write_nodes(
        "UPDATE nodes SET parent_file_id = ?2 WHERE parent_file_id = ?1",
        params![old_id, new_id],
    )?;
    Ok(())
}

fn name_taken(conn: &Connection, local_name: &str, parent: Inode) -> Result<bool> {
    Ok(conn
        .query_row(
            "SELECT 1 FROM nodes WHERE parent_inode = ?1 AND local_name = ?2",
            params![parent, local_name],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

/// A fresh placeholder ID for an item not on Drive yet (`local-<n>`, never a Drive ID).
fn new_local_id(conn: &Connection) -> Result<String> {
    let next: i64 = get_meta(conn, META_LOCAL_SEQ)?
        .and_then(|v| v.parse().ok())
        .unwrap_or(0)
        + 1;
    set_meta(conn, META_LOCAL_SEQ, &next.to_string())?;
    Ok(format!("{LOCAL_ID_PREFIX}{next}"))
}

fn node_by_file_id(conn: &Connection, file_id: &str) -> Result<Option<Node>> {
    Ok(conn
        .query_row(
            &format!("SELECT {NODE_COLUMNS} FROM nodes WHERE file_id = ?1"),
            [file_id],
            node_from_row,
        )
        .optional()?)
}

fn node_from_row(r: &Row<'_>) -> rusqlite::Result<Node> {
    Ok(Node {
        base_key: r.get(19)?,
        cached_key: r.get(13)?,
        created: from_ns(r.get(9)?),
        dirty_content: r.get(17)?,
        dirty_meta: r.get(18)?,
        file_id: r.get(1)?,
        ignored: r.get(20)?,
        inode: r.get(0)?,
        kind: NodeKind::from_db(r.get(5)?),
        local_name: r.get(4)?,
        local_only: r.get(16)?,
        md5: r.get(10)?,
        mime_type: r.get(6)?,
        modified: from_ns(r.get(8)?),
        name: r.get(3)?,
        parent_inode: r.get(2)?,
        pin: Pin::from_db(r.get(14)?),
        pinned: r.get(15)?,
        shortcut_target: r.get(12)?,
        size: r.get(7)?,
        version: r.get(11)?,
    })
}

fn now_ms() -> i64 {
    to_ns(SystemTime::now()) / 1_000_000
}

fn now_secs() -> i64 {
    to_ns(SystemTime::now()) / 1_000_000_000
}

/// The items reachable from the root and not in the trash, parents first.
/// Siblings are sorted by creation time then ID, so the duplicate names are always the same.
fn reachable_in_order(items: Vec<RemoteItem>, root_id: &str) -> Vec<RemoteItem> {
    let mut by_parent: HashMap<String, Vec<RemoteItem>> = HashMap::new();
    for item in items.into_iter().filter(|i| !i.trashed && i.id != root_id) {
        if let Some(parent) = item.parents.first() {
            by_parent.entry(parent.clone()).or_default().push(item);
        }
    }
    let mut ordered = Vec::new();
    let mut queue = VecDeque::from([root_id.to_owned()]);
    while let Some(folder) = queue.pop_front() {
        let mut children = match by_parent.remove(&folder) {
            None => continue,
            Some(children) => children,
        };
        children.sort_by(|a, b| a.created.cmp(&b.created).then_with(|| a.id.cmp(&b.id)));
        for child in children {
            if child.kind() == NodeKind::Directory {
                queue.push_back(child.id.clone());
            }
            ordered.push(child);
        }
    }
    ordered
}

/// Recomputes the effective pin of `inode` from its parent, then of its whole subtree.
/// Detached nodes are never effectively pinned.
fn refresh_pinned(db: &Db<'_>, inode: Inode) -> Result<()> {
    let (pin, parent): (i64, Option<Inode>) = db.query_row(
        "SELECT pin, parent_inode FROM nodes WHERE inode = ?1",
        [inode],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let inherited = match parent {
        None => false,
        Some(parent) => {
            db.query_row("SELECT pinned FROM nodes WHERE inode = ?1", [parent], |r| {
                r.get::<_, bool>(0)
            })?
        }
    };
    let attached = is_visible(db, inode)?;
    let effective = attached
        && match Pin::from_db(pin) {
            Pin::Inherit => inherited,
            Pin::OnlineOnly => false,
            Pin::Pinned => true,
        };
    db.write_nodes(
        "WITH RECURSIVE sub(inode, eff) AS (
             SELECT ?1, ?2
             UNION ALL
             SELECT n.inode,
                    CASE WHEN ?3 = 0 THEN 0 WHEN n.pin = 1 THEN 1 WHEN n.pin = 2 THEN 0
                         ELSE sub.eff END
             FROM nodes n JOIN sub ON n.parent_inode = sub.inode
         )
         UPDATE nodes SET pinned = sub.eff FROM sub
         WHERE nodes.inode = sub.inode AND nodes.pinned != sub.eff",
        // A detached subtree is invisible: nothing in it is kept, whatever its own settings.
        params![inode, effective, attached],
    )?;
    Ok(())
}

/// Removes an item; the children of a removed folder become detached, ready to be adopted
/// again if the folder comes back (e.g. restored from the trash).
fn remove(db: &Db<'_>, file_id: &str, outcome: &mut ApplyOutcome) -> Result<()> {
    let node = match node_by_file_id(db, file_id)? {
        None => return Ok(()),
        Some(node) => node,
    };
    if node.inode == ROOT_INODE || node.local_only {
        return Ok(());
    }
    // Removed on Drive while holding local work: keep it, it will be uploaded as new.
    if has_pending_work(db, node.inode)? {
        tracing::warn!(
            name = node.name,
            "removed on Drive with local changes: keeping it"
        );
        make_local_only(db, node.inode)?;
        return Ok(());
    }
    if let (Some(parent), Some(name)) = (node.parent_inode, &node.local_name) {
        outcome.invalidate(Invalidation::Entry {
            name: name.clone(),
            parent,
        });
        outcome.invalidate(Invalidation::Inode(parent));
    }
    let children: Vec<Inode> = {
        let mut stmt = db.prepare_cached("SELECT inode FROM nodes WHERE parent_inode = ?1")?;
        let rows = stmt.query_map([node.inode], |r| r.get(0))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    db.write_nodes(
        "UPDATE nodes SET parent_inode = NULL, local_name = NULL WHERE parent_inode = ?1",
        [node.inode],
    )?;
    for child in children {
        refresh_pinned(db, child)?;
    }
    if node.cached_key.is_some() {
        outcome.dropped_blobs.push(node.inode);
    }
    db.write_nodes("DELETE FROM nodes WHERE inode = ?1", [node.inode])?;
    outcome.invalidate(Invalidation::Inode(node.inode));
    Ok(())
}

fn root_file_id(conn: &Connection) -> Result<Option<String>> {
    Ok(conn
        .query_row(
            "SELECT file_id FROM nodes WHERE inode = ?1",
            [ROOT_INODE],
            |r| r.get(0),
        )
        .optional()?)
}

fn set_meta(conn: &Connection, key: &str, value: &str) -> Result<()> {
    conn.execute(
        "INSERT INTO meta (key, value) VALUES (?1, ?2) \
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![key, value],
    )?;
    Ok(())
}

/// An item restored from the Drive trash: its copy in the desktop trash becomes the Drive item.
/// Its `.trashinfo` goes. The items made in the desktop trash, never on Drive, go too.
fn take_back_from_desktop_trash(
    db: &Db<'_>,
    file_id: &str,
    outcome: &mut ApplyOutcome,
) -> Result<()> {
    let (top, parent, local_name) = match db
        .query_row(
            "SELECT inode, parent_inode, local_name FROM nodes WHERE trashed_from = ?1",
            [file_id],
            |r| {
                Ok((
                    r.get::<_, Inode>(0)?,
                    r.get::<_, Option<Inode>>(1)?,
                    r.get::<_, Option<String>>(2)?,
                ))
            },
        )
        .optional()?
    {
        Some((top, parent, local_name)) => (top, parent, local_name),
        _ => return Ok(()),
    };
    if let (Some(files), Some(name)) = (parent, local_name)
        && let Some(info) = trash_info_of(db, files, &name)?
    {
        forget_subtree(db, outcome, info)?;
    }
    let subtree: Vec<(Inode, bool)> = {
        let mut stmt = db.prepare_cached(
            "WITH RECURSIVE sub(inode, depth) AS (
                 SELECT ?1, 0
                 UNION ALL
                 SELECT n.inode, sub.depth + 1 FROM nodes n JOIN sub ON n.parent_inode = sub.inode
             )
             SELECT n.inode, n.trashed_from IS NOT NULL FROM nodes n JOIN sub USING (inode)
             ORDER BY sub.depth, n.inode",
        )?;
        let rows = stmt.query_map([top], |r| Ok((r.get(0)?, r.get(1)?)))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    for (inode, from_drive) in &subtree {
        if *from_drive {
            db.write_nodes(
                "UPDATE nodes SET file_id = trashed_from, trashed_from = NULL, local_only = 0, \
                 ignored = 0, dirty_content = 0, dirty_meta = 0 WHERE inode = ?1",
                [inode],
            )?;
            continue;
        }
        // Already gone with a folder made here.
        if db
            .query_row("SELECT 1 FROM nodes WHERE inode = ?1", [inode], |_| Ok(()))
            .optional()?
            .is_some()
        {
            forget_subtree(db, outcome, *inode)?;
        }
    }
    for (inode, _) in subtree.iter().skip(1) {
        db.write_nodes(
            "UPDATE nodes SET parent_file_id = \
                 (SELECT p.file_id FROM nodes p WHERE p.inode = nodes.parent_inode) \
             WHERE inode = ?1",
            [inode],
        )?;
    }
    Ok(())
}

fn to_ns(time: SystemTime) -> i64 {
    match time.duration_since(UNIX_EPOCH) {
        Err(e) => i64::try_from(e.duration().as_nanos()).map_or(i64::MIN, |ns| -ns),
        Ok(d) => i64::try_from(d.as_nanos()).unwrap_or(i64::MAX),
    }
}

/// The `info/<name>.trashinfo` file next to the `files` folder holding a trashed item.
fn trash_info_of(conn: &Connection, files: Inode, name: &str) -> Result<Option<Inode>> {
    Ok(conn
        .query_row(
            "SELECT info.inode FROM nodes files
             JOIN nodes dir ON dir.parent_inode = files.parent_inode AND dir.local_name = 'info'
             JOIN nodes info ON info.parent_inode = dir.inode AND info.local_name = ?2
             WHERE files.inode = ?1 AND files.local_name = 'files'",
            params![files, format!("{name}.trashinfo")],
            |r| r.get(0),
        )
        .optional()?)
}

/// An item already known: renamed, moved or edited on Drive, unless local changes wait.
fn update_known(
    db: &Db<'_>,
    incoming: &Incoming<'_>,
    old: &Node,
    outcome: &mut ApplyOutcome,
) -> Result<Inode> {
    let item = incoming.item;
    // Pending local renames and moves win over remote ones.
    let keep_local_meta = old.dirty_meta;
    // Pending local content wins: keep its size and time, only track the remote state.
    let keep_local_content = old.has_local_content();
    let relocated = !keep_local_meta
        && (old.parent_inode != incoming.parent_inode || old.base_name() != incoming.base);
    if relocated {
        if let (Some(parent), Some(name)) = (old.parent_inode, &old.local_name) {
            outcome.invalidate(Invalidation::Entry {
                name: name.clone(),
                parent,
            });
            outcome.invalidate(Invalidation::Inode(parent));
        }
        db.write_nodes(
            "UPDATE nodes SET local_name = NULL, parent_inode = ?2 WHERE inode = ?1",
            params![old.inode, incoming.parent_inode],
        )?;
    }
    db.write_nodes(
        "UPDATE nodes SET kind = ?2, mime_type = ?3, created_ns = ?4, md5 = ?5, \
         version = ?6, shortcut_target = ?7 WHERE inode = ?1",
        params![
            old.inode,
            incoming.kind.to_db(),
            item.mime_type,
            to_ns(item.created),
            item.md5,
            item.version,
            item.shortcut_target,
        ],
    )?;
    if !keep_local_meta {
        db.write_nodes(
            "UPDATE nodes SET parent_file_id = ?2, name = ?3, base_name = ?4 WHERE inode = ?1",
            params![old.inode, incoming.parent_file_id, item.name, incoming.base],
        )?;
    }
    if !keep_local_content {
        db.write_nodes(
            "UPDATE nodes SET size = ?2, modified_ns = ?3 WHERE inode = ?1",
            params![old.inode, incoming.size, to_ns(item.modified)],
        )?;
    }
    if relocated {
        if let Some(parent) = incoming.parent_inode {
            assign_name(&incoming.base, db, old.inode, outcome, parent)?;
            outcome.invalidate(Invalidation::Inode(parent));
        }
        refresh_pinned(db, old.inode)?;
    }
    let content_changed = !keep_local_content
        && (old.md5 != item.md5
            || old.version != item.version
            || old.size != incoming.size
            || old.modified != from_ns(to_ns(item.modified)));
    if content_changed {
        outcome.invalidate(Invalidation::Inode(old.inode));
    }
    Ok(old.inode)
}

/// Inserts or updates an item, assigning or keeping its local name.
fn upsert(db: &Db<'_>, item: &RemoteItem, outcome: &mut ApplyOutcome) -> Result<()> {
    if is_tombstoned(db, &item.id)? {
        // Deleted locally, trash pending: do not bring it back.
        return Ok(());
    }
    take_back_from_desktop_trash(db, &item.id, outcome)?;
    let existing = node_by_file_id(db, &item.id)?;
    if existing.as_ref().is_some_and(|n| n.inode == ROOT_INODE) {
        return Ok(());
    }
    let mut incoming = Incoming::new(db, item)?;
    // A folder moved into its own subfolder waits detached until `adopt_orphans` finds its parent.
    // Drive lists each item once, at its last change. A loop would make the queries run for ever.
    if let (Some(old), Some(parent)) = (&existing, incoming.parent_inode)
        && inside(old.inode, db, parent)?
    {
        incoming.parent_inode = None;
    }
    let inode = match &existing {
        None => insert_new(db, &incoming, outcome)?,
        Some(old) => update_known(db, &incoming, old, outcome)?,
    };
    if incoming.kind == NodeKind::Directory {
        adopt_orphans(db, inode, &item.id, outcome)?;
    }
    Ok(())
}

/// File ID of a visible directory, for local creations and moves into it.
fn visible_directory(conn: &Connection, inode: Inode) -> Result<String> {
    let found: Option<(String, i64)> = conn
        .query_row(
            "SELECT file_id, kind FROM nodes WHERE inode = ?1",
            [inode],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    match found {
        Some((file_id, kind))
            if NodeKind::from_db(kind) == NodeKind::Directory && is_visible(conn, inode)? =>
        {
            Ok(file_id)
        }
        _ => Err(StoreError::UnknownNode(inode)),
    }
}

#[cfg(test)]
mod tests;
