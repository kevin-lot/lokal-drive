//! Local metadata store: the whole My Drive tree in SQLite. An inode is never used again.
//! A node without a known parent is detached: it has no local name, and it stays hidden.

use std::cell::RefCell;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::fmt;
use std::fmt::Display;
use std::fmt::Formatter;
use std::mem;
use std::ops::Deref;
use std::path::Path;
use std::str::FromStr;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::time::Duration;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use lokaldrive_exit::OrError as _;
use lokaldrive_exit::OrNone as _;
use md5::Digest as _;
use md5::Md5;
use rusqlite::Connection;
use rusqlite::OptionalExtension as _;
use rusqlite::Params;
use rusqlite::Row;
use rusqlite::ToSql;
use rusqlite::params;
use rusqlite::types::Assign;
use rusqlite::types::FromSql;
use rusqlite::types::FromSqlResult;
use rusqlite::types::ValueRef;
use tokio::sync::Notify;

use crate::api::NodeKind;
use crate::api::RemoteChange;
use crate::api::RemoteItem;
use crate::api::google_doc_content;
use crate::api::google_doc_extension;
use crate::holds::Holds;
use crate::naming;
use crate::naming::LocalName;
use crate::values::ContentKey;
use crate::values::DriveName;
use crate::values::DriveVersion;
use crate::values::FileId;
use crate::values::Md5Sum;
use crate::values::MimeType;
use crate::values::PageToken;

pub const ROOT_INODE: Inode = Inode(1);

/// SQL query: the nodes, less the root `?1` and the detached ones. The detached nodes are few:
/// a walk of the whole tree costs 20 times more.
const ATTACHED_COUNT: &str = "WITH RECURSIVE detached(inode) AS (
         SELECT inode FROM nodes WHERE parent_inode IS NULL AND inode != ?1
         UNION
         SELECT n.inode FROM nodes n JOIN detached ON n.parent_inode = detached.inode
     )
     SELECT (SELECT COUNT(*) FROM nodes) - 1 - (SELECT COUNT(*) FROM detached)";
/// Deepest tree walked: a deeper path is a loop.
const MAX_DEPTH: usize = 4096;
const META_CHANGE_TOKEN: &str = "changes_page_token";
const META_LAST_FULL_SYNC: &str = "last_full_sync";
const META_LOCAL_SEQ: &str = "local_seq";
/// The number of calls of [`Store::sync`].
const META_SYNCS: &str = "syncs";
const NODE_COLUMNS: &str = "inode, file_id, parent_inode, name, local_name, kind, mime_type, \
     size, modified_ns, created_ns, md5, version, shortcut_target, cached_key, pin, pinned, \
     local_only, dirty_content, dirty_meta, base_key, ignored, sent_md5";
/// SQL condition: the cached copy is missing or stale (mirrors [`Node::is_cached`]).
const NOT_CURRENT: &str = "(cached_key IS NULL OR cached_key IS NOT COALESCE(md5, 'v' || version))";
/// SQL query: the first condition is the one of the index `nodes_pending`. A condition on
/// `parent_inode` for all the rows would make SQLite read the whole table.
const PENDING_STATS: &str = "SELECT \
     COALESCE(SUM(CASE WHEN local_only = 1 AND kind = ?1 THEN 1 ELSE 0 END), 0), \
     COALESCE(SUM(CASE WHEN (local_only = 1 OR dirty_content = 1) AND kind = ?2 \
                       THEN 1 ELSE 0 END), 0), \
     COALESCE(SUM(CASE WHEN (local_only = 1 OR dirty_content = 1) AND kind = ?2 \
                       THEN size ELSE 0 END), 0), \
     COALESCE(SUM(CASE WHEN dirty_meta = 1 AND local_only = 0 AND parent_inode IS NOT NULL \
                       THEN 1 ELSE 0 END), 0) \
     FROM nodes WHERE (local_only = 1 OR dirty_content = 1 OR dirty_meta = 1) AND ignored = 0";
/// The first schema.
const SCHEMA_1: &str = "CREATE TABLE nodes (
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
                PRAGMA user_version = 1;";

/// The states to read again. A copy in the desktop trash says if its content is local work: for the
/// older copies, each content that is here counts as local work.
/// A file that left the trash kept its old item: it forgets it.
const SCHEMA_10: &str = "CREATE TABLE doubts (file_id TEXT PRIMARY KEY);
                 UPDATE nodes SET trashed_from = NULL WHERE ignored = 0;
                 UPDATE nodes SET base_key = cached_key
                     WHERE trashed_from IS NOT NULL AND cached_key IS NOT NULL;
                 UPDATE nodes SET dirty_content = 0
                     WHERE trashed_from IS NOT NULL AND cached_key IS NULL;";

/// The pins.
const SCHEMA_2: &str = "ALTER TABLE nodes ADD COLUMN pin INTEGER NOT NULL DEFAULT 0;
                 ALTER TABLE nodes ADD COLUMN pinned INTEGER NOT NULL DEFAULT 0;
                 CREATE INDEX nodes_pinned ON nodes(pinned) WHERE pinned = 1;
                 PRAGMA user_version = 2;";
/// The local changes. The contents are now cached by inode: the old cache is forgotten, and the
/// files are fetched again on demand.
const SCHEMA_3: &str = "ALTER TABLE nodes ADD COLUMN local_only INTEGER NOT NULL DEFAULT 0;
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
                 PRAGMA user_version = 3;";
/// What each desktop trash copy stood for on Drive, to take it back when restored there.
const SCHEMA_5: &str = "ALTER TABLE nodes ADD COLUMN trashed_from TEXT;
                 CREATE INDEX nodes_trashed_from ON nodes(trashed_from)
                     WHERE trashed_from IS NOT NULL;";
/// The uploads without an answer.
const SCHEMA_6: &str = "ALTER TABLE nodes ADD COLUMN sent_md5 TEXT;";
/// The number of the last write.
const SCHEMA_7: &str = "ALTER TABLE nodes ADD COLUMN write_number INTEGER NOT NULL DEFAULT 0;";
/// The deletions sent: a tombstone with a version stays until a newer state of the item comes.
const SCHEMA_8: &str = "ALTER TABLE tombstones ADD COLUMN version INTEGER;";
/// The deletions that the user confirmed.
const SCHEMA_9: &str = "ALTER TABLE tombstones ADD COLUMN confirmed INTEGER NOT NULL DEFAULT 0;";

const SCHEMA_VERSION: i64 = 10;
/// SQL prefix: the table `sub` holds the inode `?1` and every inode below it.
const SUBTREE: &str = "WITH RECURSIVE sub(inode) AS (SELECT ?1 UNION ALL \
     SELECT n.inode FROM nodes n JOIN sub ON n.parent_inode = sub.inode)";

/// What the kernel must forget after a change.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Invalidation {
    /// The name no longer designates the same inode.
    Entry { name: LocalName, parent: Inode },
    /// Attributes or content of this inode changed (directories: their listing changed).
    Inode(Inode),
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
    #[must_use = "it only gives the text of the setting"]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Inherit => return "inherit",
            Self::OnlineOnly => return "online-only",
            Self::Pinned => return "pinned",
        }
    }

    const fn from_db(value: i64) -> Self {
        match value {
            1 => return Self::Pinned,
            2 => return Self::OnlineOnly,
            _ => return Self::Inherit,
        }
    }

    const fn to_db(self) -> i64 {
        match self {
            Self::Inherit => return 0,
            Self::OnlineOnly => return 2,
            Self::Pinned => return 1,
        }
    }
}

impl FromStr for Pin {
    type Err = UnknownPinError;

    fn from_str(s: &str) -> Result<Self, UnknownPinError> {
        match s {
            "inherit" => return Ok(Self::Inherit),
            "online-only" => return Ok(Self::OnlineOnly),
            "pinned" => return Ok(Self::Pinned),
            other => return Err(UnknownPinError(other.to_owned())),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum StateError {
    /// Items of the desktop trash are in the Drive trash: they are restored from Drive.
    #[error("items in the trash folder cannot be moved out: restore them from Drive")]
    InTrash,
    #[error("an item with this name already exists")]
    NameTaken,
    #[error("the local state was created by a newer version of Lokal Drive (schema {0})")]
    NewerSchema(i64),
    #[error("the local state is not initialised")]
    NotInitialised,
    #[error("the local state belongs to another Google account (root {}, now {})", .0.stored, .0.actual)]
    RootMismatch(Roots),
    #[error("database error: {}", sqlite_text(.0))]
    Sqlite(#[from] rusqlite::Error),
    #[error("the item is no longer in the folder")]
    UnknownItem,
    #[error("no such item (inode {0})")]
    UnknownNode(Inode),
}

/// Effects of applying remote changes.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ApplyOutcome {
    /// Inodes whose cached content must be deleted from disk.
    pub dropped_blobs: Vec<Inode>,
    pub invalidations: Vec<Invalidation>,
}

impl ApplyOutcome {
    pub(crate) fn merge(
        &mut self,
        other: Self,
    ) {
        for invalidation in other.invalidations {
            self.invalidate(invalidation);
        }
        self.dropped_blobs.extend(other.dropped_blobs);
    }

    fn invalidate(
        &mut self,
        invalidation: Invalidation,
    ) {
        if !self.invalidations.contains(&invalidation) {
            self.invalidations.push(invalidation);
        }
    }
}

/// An entry of the content cache, for eviction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CachedEntry {
    pub file_id: FileId,
    pub inode: Inode,
    pub size: u64,
}

/// The deletions that wait for the user: their number, and what names this exact list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HeldDeletions {
    pub count: usize,
    /// The md5 of the IDs: another list has another one, also after a restart.
    pub list: Md5Sum,
}

impl HeldDeletions {
    /// The deletions of `tombstones` that the user did not confirm yet.
    #[must_use = "it only counts the deletions"]
    pub fn of(tombstones: &[Tombstone]) -> Self {
        let mut ids: Vec<&str> = tombstones
            .iter()
            .filter(|tombstone| return !tombstone.confirmed)
            .map(|tombstone| return tombstone.file_id.as_str())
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

/// The number of a node. It names the node in the mount and in the cache.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Inode(u64);

impl Inode {
    #[must_use = "it only gives the number of the inode"]
    pub const fn get(self) -> u64 {
        return self.0;
    }

    #[must_use = "it only wraps the number"]
    pub const fn new(number: u64) -> Self {
        return Self(number);
    }
}

impl Display for Inode {
    fn fmt(
        &self,
        f: &mut Formatter<'_>,
    ) -> fmt::Result {
        return self.0.fmt(f);
    }
}

impl FromSql for Inode {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        return u64::column_result(value).map(Self);
    }
}

impl ToSql for Inode {
    fn to_sql(
        &self,
        a: Assign,
    ) -> rusqlite::Result<()> {
        return self.0.to_sql(a);
    }
}

/// What a [`Node`] has that Drive does not have yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocalEdits {
    /// The local content has changes not uploaded yet.
    pub dirty_content: bool,
    /// The local name or location has changes not sent yet.
    pub dirty_meta: bool,
    /// Created locally and not on Drive yet (`file_id` is a local placeholder).
    pub local_only: bool,
}

/// A Drive item as known locally.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Node {
    /// Content key of the remote version the local edits started from (conflict detection).
    pub base_key: Option<ContentKey>,
    /// Content key of the locally cached copy, if any (may be stale).
    pub cached_key: Option<ContentKey>,
    pub created: SystemTime,
    /// The local work not on Drive yet.
    pub edits: LocalEdits,
    pub file_id: FileId,
    /// Matches an ignore pattern (editor temporary files…): never uploaded.
    pub ignored: bool,
    pub inode: Inode,
    pub kind: NodeKind,
    /// Name exposed in the filesystem; `None` for the root and detached nodes.
    pub local_name: Option<LocalName>,
    pub md5: Option<Md5Sum>,
    pub mime_type: MimeType,
    pub modified: SystemTime,
    /// Name on Drive (source of truth, never altered locally).
    pub name: DriveName,
    pub parent_inode: Option<Inode>,
    /// Explicit setting on this node.
    pub pin: Pin,
    /// Effective setting: kept on this device because of itself or an ancestor.
    pub pinned: bool,
    /// md5 of the content of the last upload, until Drive answers it.
    pub sent_md5: Option<Md5Sum>,
    pub shortcut_target: Option<FileId>,
    pub size: u64,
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

    /// Name this node would get without collision.
    #[must_use = "it only builds the name, and renames nothing"]
    pub fn base_name(&self) -> LocalName {
        return base_name_for(self.kind, &self.mime_type, &self.name);
    }

    /// Identifies a content version: the md5 when Drive provides one, else the version.
    #[must_use = "it only builds the key, and reads no content"]
    pub fn content_key(&self) -> Option<ContentKey> {
        return ContentKey::of(self.md5, self.version);
    }

    /// The authoritative content is the local copy (new or modified locally).
    #[must_use = "a local content that is not on Drive can be lost"]
    pub fn has_local_content(&self) -> bool {
        return self.kind == NodeKind::File && (self.edits.local_only || self.edits.dirty_content);
    }

    /// The cached copy exists and matches the current remote content.
    #[must_use = "the caller must download a content that is not cached"]
    pub fn is_cached(&self) -> bool {
        return self.cached_key.is_some() && self.cached_key == self.content_key();
    }

    /// The name for the user: the local one, or the one of Drive when the node is detached.
    pub(crate) fn shown_name(&self) -> String {
        return self.local_name.as_ref().map_or_else(
            || return self.name.to_string(),
            ToString::to_string,
        );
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
    pub listed: HashSet<FileId>,
    /// Drive IDs that the store knows and the listing does not have.
    pub removed: Vec<FileId>,
}

/// The root folders of two Google accounts.
#[derive(Debug)]
pub struct Roots {
    /// The root of the account now.
    pub actual: FileId,
    /// The root of the account in the local state.
    pub stored: FileId,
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
        let tx = self.conn.transaction().or_error()?;
        let db = Db::new(&tx, &self.holds, &self.journal);
        let root = root_file_id(&db).or_error()?;
        if root.is_none() {
            return Err(StateError::NotInitialised);
        }
        let outcome = apply_each(apply_change, changes, &db, |change| {
            return change.state().0;
        })
        .or_error()?;
        set_meta(
            &db,
            META_CHANGE_TOKEN,
            new_change_token.as_str(),
        )
        .or_error()?;
        tx.commit().or_error()?;
        return Ok(outcome);
    }

    /// Applies changes learnt outside the change log (upload results, conflict resolution).
    ///
    /// # Errors
    /// Fails when one change cannot be applied, or when the database gives an error. Then nothing
    /// changes.
    pub fn apply_remote(
        &mut self,
        changes: &[RemoteChange],
    ) -> Result<ApplyOutcome, StateError> {
        let tx = self.conn.transaction().or_error()?;
        let db = Db::new(&tx, &self.holds, &self.journal);
        let mut outcome = ApplyOutcome::default();
        for change in changes {
            apply_change(change, &db, &mut outcome).or_error()?;
        }
        tx.commit().or_error()?;
        return Ok(outcome);
    }

    /// Number of items in the visible tree (root excluded). Items inside a detached folder
    /// keep their parent but are not reachable, so they are not counted.
    ///
    /// # Errors
    /// Fails when the database cannot be read.
    pub fn attached_count(&self) -> Result<u64, StateError> {
        return self
            .conn
            .query_row(ATTACHED_COUNT, [ROOT_INODE], |row| {
                return row.get(0);
            })
            .map_err(Into::into);
    }

    /// Makes each later query on the nodes fail, for the tests of the errors of the store.
    #[cfg(test)]
    pub(crate) fn break_for_tests(&self) {
        self.conn
            .execute(
                "ALTER TABLE nodes RENAME TO broken_nodes",
                [],
            )
            .unwrap();
    }

    /// Total bytes held by the content cache, pinned content included.
    ///
    /// # Errors
    /// Fails when the database cannot be read.
    pub fn cache_usage(&self) -> Result<u64, StateError> {
        return self
            .conn
            .query_row(
                "SELECT COALESCE(SUM(cached_size), 0) FROM nodes WHERE cached_key IS NOT NULL",
                [],
                |row| return row.get(0),
            )
            .map_err(Into::into);
    }

    /// Cached entries of `inode` and everything below it.
    ///
    /// # Errors
    /// Fails when the database cannot be read.
    pub fn cached_in_subtree(
        &self,
        inode: Inode,
    ) -> Result<Vec<CachedEntry>, StateError> {
        let mut stmt = self
            .conn
            .prepare_cached(&format!(
                "{SUBTREE} SELECT inode, file_id, cached_size FROM nodes \
             WHERE inode IN sub AND cached_key IS NOT NULL"
            ))
            .or_error()?;
        let rows = stmt.query_map([inode], cached_entry).or_error()?;
        return rows.collect::<rusqlite::Result<_>>().map_err(Into::into);
    }

    /// Evictable cached entries, least recently used first.
    ///
    /// # Errors
    /// Fails when the database cannot be read.
    pub fn cached_lru(&self) -> Result<Vec<CachedEntry>, StateError> {
        let mut stmt = self
            .conn
            .prepare_cached(
                "SELECT inode, file_id, cached_size FROM nodes \
             WHERE cached_key IS NOT NULL AND pinned = 0 AND local_only = 0 \
             AND dirty_content = 0 ORDER BY last_access, inode",
            )
            .or_error()?;
        let rows = stmt.query_map([], cached_entry).or_error()?;
        return rows.collect::<rusqlite::Result<_>>().map_err(Into::into);
    }

    /// The position in the change log where the next poll starts.
    ///
    /// # Errors
    /// Fails when the database cannot be read.
    pub fn change_token(&self) -> Result<Option<PageToken>, StateError> {
        return get_meta(&self.conn, META_CHANGE_TOKEN);
    }

    /// Children of a directory, in a stable order (by inode).
    ///
    /// # Errors
    /// Fails when the database cannot be read.
    pub fn children(
        &self,
        parent: Inode,
    ) -> Result<Vec<Node>, StateError> {
        let mut stmt = self
            .conn
            .prepare_cached(&format!(
                "SELECT {NODE_COLUMNS} FROM nodes WHERE parent_inode = ?1 ORDER BY inode"
            ))
            .or_error()?;
        let rows = stmt.query_map([parent], node_from_row).or_error()?;
        return rows.collect::<rusqlite::Result<_>>().map_err(Into::into);
    }

    /// Forgets the cached content of `inode`.
    ///
    /// # Errors
    /// Fails when the database cannot be written.
    pub fn clear_cached(
        &self,
        inode: Inode,
    ) -> Result<(), StateError> {
        self.db()
            .write_nodes(
                "UPDATE nodes SET cached_key = NULL, cached_size = NULL, last_access = NULL \
             WHERE inode = ?1",
                [inode],
            )
            .or_error()?;
        return Ok(());
    }

    /// Confirms all the deletions of the list `shown`, the one that the user saw. Gives `false`, and
    /// confirms nothing, when the list is not the same any more.
    ///
    /// # Errors
    /// Fails when the database gives an error.
    pub fn confirm_deletions(
        &self,
        shown: Md5Sum,
    ) -> Result<bool, StateError> {
        let waiting = self.tombstones().or_error()?;
        if HeldDeletions::of(&waiting).list != shown {
            return Ok(false);
        }
        self.conn
            .execute(
                "UPDATE tombstones SET confirmed = 1 WHERE version IS NULL",
                [],
            )
            .or_error()?;
        return Ok(true);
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
        let tx = self.conn.transaction().or_error()?;
        let db = Db::new(&tx, &self.holds, &self.journal);
        let parent_file_id = visible_directory(&db, parent).or_error()?;
        let taken = name_taken(&db, local_name, parent).or_error()?;
        if taken {
            return Err(StateError::NameTaken);
        }
        let into_ignored_folder = is_ignored_node(&db, parent).or_error()?;
        let name = naming::drive_name(local_name);
        let mime_type = match kind {
            NodeKind::Directory => MimeType::FOLDER,
            NodeKind::File | NodeKind::GoogleDoc | NodeKind::Shortcut => MimeType::BINARY,
        };
        let now = to_ns(SystemTime::now());
        let id = new_local_id(&db).or_error()?;
        db.write_nodes(
            "INSERT INTO nodes (file_id, parent_file_id, parent_inode, name, local_name, \
             base_name, kind, mime_type, size, modified_ns, created_ns, local_only, dirty_content, \
             ignored, last_write) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 0, ?9, ?9, 1, ?10, ?11, ?12)",
            params![
                id,
                parent_file_id,
                parent,
                name,
                local_name,
                base_name_for(kind, &mime_type, &name),
                kind.to_db(),
                mime_type,
                now,
                kind == NodeKind::File,
                naming::is_ignored(local_name) || into_ignored_folder,
                WriteTime::now(),
            ],
        )
        .or_error()?;
        let inode = Inode(tx.last_insert_rowid().cast_unsigned());
        replace_backup(&db, inode).or_error()?;
        refresh_pinned(&db, inode).or_error()?;
        tx.commit().or_error()?;
        let found = self.get(inode).or_error()?;
        return found.ok_or(StateError::UnknownNode(inode));
    }

    /// Deletes an item locally. Items that exist on Drive get a tombstone so the uploader moves
    /// them to the Drive trash. Folders must be empty.
    ///
    /// # Errors
    /// Fails when the item is unknown or is the root, or when the database gives an error.
    pub fn delete_local(
        &mut self,
        inode: Inode,
    ) -> Result<Node, StateError> {
        let tx = self.conn.transaction().or_error()?;
        let db = Db::new(&tx, &self.holds, &self.journal);
        let node = delete_node(&db, inode).or_error()?;
        tx.commit().or_error()?;
        return Ok(node);
    }

    /// The Drive IDs of the states to read again, oldest first. The ones whose deletion is still to
    /// send are left out: the deletion wins until Drive has it.
    ///
    /// # Errors
    /// Fails when the database cannot be read.
    pub fn doubts(&self) -> Result<Vec<FileId>, StateError> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT file_id FROM doubts ORDER BY rowid")
            .or_error()?;
        let rows = stmt.query_map([], |row| return row.get(0)).or_error()?;
        let all: Vec<FileId> = rows.collect::<rusqlite::Result<_>>().or_error()?;
        let mut ready = Vec::new();
        for file_id in all {
            let waiting = is_deletion_waiting(&self.conn, &file_id).or_error()?;
            if !waiting {
                ready.push(file_id);
            }
        }
        return Ok(ready);
    }

    /// Bytes of evictable (not pinned) cached content: what the cache budget applies to.
    ///
    /// # Errors
    /// Fails when the database cannot be read.
    pub fn evictable_usage(&self) -> Result<u64, StateError> {
        return self
            .conn
            .query_row(
                "SELECT COALESCE(SUM(cached_size), 0) FROM nodes \
             WHERE cached_key IS NOT NULL AND pinned = 0 AND local_only = 0 \
             AND dirty_content = 0",
                [],
                |row| return row.get(0),
            )
            .map_err(Into::into);
    }

    /// Records that Drive has the item `file_id` in its trash, in the state `version`. An older
    /// state, that a poll read before, does not bring the item back. `None`: Drive has no item.
    ///
    /// # Errors
    /// Fails when the database cannot be written.
    pub fn finish_deletion(
        &self,
        file_id: &FileId,
        version: Option<DriveVersion>,
    ) -> Result<(), StateError> {
        match version {
            None => self.conn.execute(
                "DELETE FROM tombstones WHERE file_id = ?1",
                [file_id],
            ),
            Some(sent) => self.conn.execute(
                "UPDATE tombstones SET version = ?2 WHERE file_id = ?1",
                params![file_id, sent],
            ),
        }
        .or_error()?;
        return Ok(());
    }

    /// Records that a rename or move was applied on Drive, unless it changed again meanwhile.
    /// Gives `false`, and records nothing, when the store has a newer state of the item: the
    /// rename is to send again.
    ///
    /// # Errors
    /// Fails when the database gives an error.
    pub fn finish_rename(
        &self,
        inode: Inode,
        item: &RemoteItem,
    ) -> Result<bool, StateError> {
        let outdated = is_outdated(&self.conn, item).or_error()?;
        if outdated {
            return Ok(false);
        }
        self.db()
            .write_nodes(
                "UPDATE nodes SET dirty_meta = 0, version = ?4 \
             WHERE inode = ?1 AND name = ?2 AND parent_file_id IS ?3",
                params![
                    inode,
                    item.name,
                    item.parents.first(),
                    item.version
                ],
            )
            .or_error()?;
        return Ok(true);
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
        // The states read before these deletions are applied: the next ones are newer.
        self.conn
            .execute(
                "DELETE FROM tombstones WHERE version IS NOT NULL",
                [],
            )
            .or_error()?;
        set_meta(
            &self.conn,
            META_LAST_FULL_SYNC,
            &now_secs().to_string(),
        )
        .or_error()?;
        return Ok(outcome);
    }

    /// Records that Drive has the content of `sent_inode`; a write after `write_number` stays dirty.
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
        let tx = self.conn.transaction().or_error()?;
        let db = Db::new(&tx, &self.holds, &self.journal);
        let mut outcome = ApplyOutcome::default();
        let known = now.map_or(Some(item), |newer| {
            return newer.state().1;
        });
        let outdated = match known {
            None => false,
            Some(state) => is_outdated(&tx, state).or_error()?,
        };
        if outdated {
            return Ok(None);
        }
        let found = tx
            .query_row(
                "SELECT inode, name, parent_file_id, kind, ignored, write_number, \
                 local_only OR dirty_meta FROM nodes WHERE file_id = ?1",
                [&item.id],
                |row| {
                    return Ok(SentNode {
                        ignored: row.get(4).or_error()?,
                        inode: row.get(0).or_error()?,
                        kind: row.get(3).or_error()?,
                        name: row.get(1).or_error()?,
                        parent_file_id: row.get(2).or_error()?,
                        placed_here: row.get(6).or_error()?,
                        write_number: row.get(5).or_error()?,
                    });
                },
            )
            .optional()
            .or_error()?;
        let SentNode {
            ignored,
            inode,
            kind,
            name,
            parent_file_id,
            placed_here,
            write_number: last_number,
        } = match found {
            // Deleted while the request was in flight: its tombstone waits.
            None => return Ok(Some(outcome)),
            Some(row) => row,
        };
        let is_file = NodeKind::from_db(kind) == NodeKind::File;
        let key = item.content_key();
        // A backup copy keeps its content here.
        let still_dirty = is_file && (ignored || inode != sent_inode || Some(last_number) != write_number);
        // Renamed or moved locally: a place that the user chose here, and that Drive never had.
        let is_place_of = |state: &RemoteItem| {
            return name == state.name && parent_file_id.as_ref() == state.parents.first();
        };
        let meta_changed = placed_here && !is_place_of(item) && !known.is_some_and(is_place_of);
        db.write_nodes(
            "UPDATE nodes SET md5 = ?3, version = ?4, mime_type = ?5, \
             created_ns = ?6, local_only = 0, dirty_content = ?7, dirty_meta = ?8, \
             base_key = CASE WHEN ?7 THEN ?9 ELSE NULL END, sent_md5 = NULL, \
             cached_key = CASE WHEN ?10 AND NOT ?7 THEN ?9 ELSE cached_key END, \
             cached_size = CASE WHEN ?10 AND NOT ?7 THEN size ELSE cached_size END, \
             modified_ns = CASE WHEN ?7 THEN modified_ns ELSE ?2 END, \
             last_access = ?11 WHERE inode = ?1",
            params![
                inode,
                to_ns(item.modified),
                item.md5,
                item.version,
                item.mime_type,
                to_ns(item.created),
                still_dirty,
                meta_changed,
                key,
                is_file,
                now_ns(),
            ],
        )
        .or_error()?;
        match now {
            None => {}
            Some(newer) => apply_change(newer, &db, &mut outcome).or_error()?,
        }
        tx.commit().or_error()?;
        return Ok(Some(outcome));
    }

    /// Drive no longer has the item `file_id`: it is to create again, with another ID.
    ///
    /// # Errors
    /// Fails when the item is unknown, or when the database gives an error.
    pub fn forget_drive_id(
        &mut self,
        file_id: &FileId,
    ) -> Result<Node, StateError> {
        let tx = self.conn.transaction().or_error()?;
        let db = Db::new(&tx, &self.holds, &self.journal);
        let found = node_by_file_id(&db, file_id).or_error()?;
        let inode = found.ok_or(StateError::UnknownItem).or_error()?.inode;
        make_local_only(&db, inode).or_error()?;
        let node = node_by_inode(&db, inode).or_error()?;
        tx.commit().or_error()?;
        return node.ok_or(StateError::UnknownNode(inode));
    }

    /// The item `inode`.
    ///
    /// # Errors
    /// Fails when the database cannot be read.
    pub fn get(
        &self,
        inode: Inode,
    ) -> Result<Option<Node>, StateError> {
        return node_by_inode(&self.conn, inode);
    }

    /// The item with this Drive ID.
    ///
    /// # Errors
    /// Fails when the database cannot be read.
    pub fn get_by_file_id(
        &self,
        file_id: &FileId,
    ) -> Result<Option<Node>, StateError> {
        return node_by_file_id(&self.conn, file_id);
    }

    /// The contents in use. The cache shares them.
    pub(crate) fn holds(&self) -> Arc<Holds> {
        return Arc::clone(&self.holds);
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
        let stored: Option<String> = get_meta(&self.conn, META_LAST_FULL_SYNC).or_error()?;
        return Ok(stored
            .and_then(|text| return text.parse::<i64>().ok())
            .map(|secs| return from_ns(secs.saturating_mul(1_000_000_000))));
    }

    /// Latest write among files waiting to be uploaded.
    ///
    /// # Errors
    /// Fails when the database cannot be read.
    pub fn last_pending_write(&self) -> Result<Option<WriteTime>, StateError> {
        return self
            .conn
            .query_row(
                "SELECT MAX(last_write) FROM nodes WHERE kind = ?1 AND ignored = 0 \
             AND (local_only = 1 OR dirty_content = 1)",
                [NodeKind::File.to_db()],
                |row| return row.get(0),
            )
            .map_err(Into::into);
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
        let tx = self.conn.transaction().or_error()?;
        let db = Db::new(&tx, &self.holds, &self.journal);
        ensure_root(&db, root_id).or_error()?;
        let mut outcome = ApplyOutcome::default();
        for item in reachable_in_order(items, root_id) {
            upsert(&db, &item, &mut outcome).or_error()?;
        }
        set_meta(
            &db,
            META_LAST_FULL_SYNC,
            &now_secs().to_string(),
        )
        .or_error()?;
        set_meta(
            &db,
            META_CHANGE_TOKEN,
            change_token.as_str(),
        )
        .or_error()?;
        tx.commit().or_error()?;
        return Ok(());
    }

    /// Records a local write: new size and time, content to upload. The remote version the
    /// edits start from is remembered on the first write, for conflict detection.
    ///
    /// # Errors
    /// Fails when `inode` is not a known file, or when the database cannot be written.
    pub fn local_write(
        &self,
        inode: Inode,
        modified: SystemTime,
        size: u64,
    ) -> Result<(), StateError> {
        let changed = self
            .db()
            .write_nodes(
                "UPDATE nodes SET size = ?2, modified_ns = ?3, last_write = ?4, \
             write_number = write_number + 1, \
             base_key = CASE WHEN dirty_content = 0 AND local_only = 0 \
                             THEN COALESCE(cached_key, md5, 'v' || version) ELSE base_key END, \
             dirty_content = 1 WHERE inode = ?1 AND kind = ?5",
                params![
                    inode,
                    size,
                    to_ns(modified),
                    WriteTime::now(),
                    NodeKind::File.to_db()
                ],
            )
            .or_error()?;
        if changed == 0 {
            return Err(StateError::UnknownNode(inode));
        }
        return Ok(());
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
        return self
            .conn
            .query_row(
                &format!("SELECT {NODE_COLUMNS} FROM nodes WHERE parent_inode = ?1 AND local_name = ?2"),
                params![parent, local_name],
                node_from_row,
            )
            .optional()
            .map_err(Into::into);
    }

    /// Before an upload to the item `file_id`: notes the md5 of the content to send, and the
    /// version `base_key` that it replaces. When the answer is lost, the next try knows this content.
    ///
    /// # Errors
    /// Fails when the database gives an error.
    pub fn note_upload(
        &self,
        base_key: Option<&ContentKey>,
        file_id: &FileId,
        sent_md5: Md5Sum,
    ) -> Result<(), StateError> {
        self.db()
            .write_nodes(
                "UPDATE nodes SET base_key = ?2, sent_md5 = ?3 \
                 WHERE file_id = ?1 AND dirty_content = 1",
                params![file_id, base_key, sent_md5],
            )
            .or_error()?;
        return Ok(());
    }

    /// Wakes `changed` after each write to the nodes, for the signals of the daemon.
    pub fn notify_changes(
        &mut self,
        changed: Arc<Notify>,
    ) {
        self.journal.waker = Some(changed);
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

    /// Folders to create on Drive, parents before children.
    ///
    /// # Errors
    /// Fails when the database cannot be read.
    pub fn pending_folders(&self) -> Result<Vec<Node>, StateError> {
        return self.pending(
            "local_only = 1 AND kind = ?1",
            [NodeKind::Directory.to_db()],
        );
    }

    /// Items renamed or moved locally (already on Drive).
    ///
    /// # Errors
    /// Fails when the database cannot be read.
    pub fn pending_renames(&self) -> Result<Vec<Node>, StateError> {
        return self.pending(
            "dirty_meta = 1 AND local_only = 0 AND parent_inode IS NOT NULL",
            (),
        );
    }

    /// Counts the local work that waits for the uploader.
    ///
    /// # Errors
    /// Fails when the database cannot be read.
    pub fn pending_stats(&self) -> Result<PendingStats, StateError> {
        let deletions = self
            .conn
            .query_row(
                "SELECT COUNT(*) FROM tombstones WHERE version IS NULL",
                [],
                |row| {
                    return row.get(0);
                },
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

    /// Files whose local content must be uploaded, idle since `idle_since` (no write after it).
    ///
    /// # Errors
    /// Fails when the database cannot be read.
    pub fn pending_uploads(
        &self,
        idle_since: SystemTime,
    ) -> Result<Vec<Node>, StateError> {
        return self.pending(
            "(local_only = 1 OR dirty_content = 1) AND kind = ?1 \
             AND (last_write IS NULL OR last_write <= ?2)",
            params![
                NodeKind::File.to_db(),
                WriteTime::of(idle_since)
            ],
        );
    }

    /// Counts the files kept on this device.
    ///
    /// # Errors
    /// Fails when the database cannot be read.
    pub fn pin_stats(&self) -> Result<PinStats, StateError> {
        return self
            .conn
            .query_row(
                &format!(
                    "SELECT COUNT(*), COALESCE(SUM(size), 0), \
                 COALESCE(SUM(CASE WHEN {NOT_CURRENT} THEN 1 ELSE 0 END), 0), \
                 COALESCE(SUM(CASE WHEN {NOT_CURRENT} THEN size ELSE 0 END), 0) \
                 FROM nodes WHERE pinned = 1 AND kind = ?1 AND parent_inode IS NOT NULL"
                ),
                [NodeKind::File.to_db()],
                |row| {
                    return Ok(PinStats {
                        bytes: row.get(1).or_error()?,
                        files: row.get(0).or_error()?,
                        missing_bytes: row.get(3).or_error()?,
                        missing_files: row.get(2).or_error()?,
                    });
                },
            )
            .map_err(Into::into);
    }

    /// Pinned files whose current content is not cached yet.
    ///
    /// # Errors
    /// Fails when the database cannot be read.
    pub fn pinned_missing(&self) -> Result<Vec<Node>, StateError> {
        let mut stmt = self
            .conn
            .prepare_cached(&format!(
                "SELECT {NODE_COLUMNS} FROM nodes WHERE pinned = 1 AND kind = ?1 \
             AND parent_inode IS NOT NULL AND local_only = 0 AND dirty_content = 0 \
             AND {NOT_CURRENT} ORDER BY inode"
            ))
            .or_error()?;
        let rows = stmt.query_map([NodeKind::File.to_db()], node_from_row).or_error()?;
        return rows.collect::<rusqlite::Result<_>>().map_err(Into::into);
    }

    /// Drive ID of the folder holding `inode`, once that folder exists on Drive.
    ///
    /// # Errors
    /// Fails when the database cannot be read.
    pub fn remote_parent(
        &self,
        inode: Inode,
    ) -> Result<Option<FileId>, StateError> {
        return self
            .conn
            .query_row(
                "SELECT p.file_id FROM nodes n JOIN nodes p ON p.inode = n.parent_inode \
                 WHERE n.inode = ?1 AND p.local_only = 0",
                [inode],
                |row| return row.get(0),
            )
            .optional()
            .map_err(Into::into);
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
        let tx = self.conn.transaction().or_error()?;
        let db = Db::new(&tx, &self.holds, &self.journal);
        rename_node(&db, inode, new_name, new_parent).or_error()?;
        tx.commit().or_error()?;
        return Ok(());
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
        let tx = self.conn.transaction().or_error()?;
        let db = Db::new(&tx, &self.holds, &self.journal);
        let get = |inode: Inode| {
            let found = node_by_inode(&tx, inode).or_error()?;
            return found.ok_or(StateError::UnknownNode(inode));
        };
        let dst = get(target).or_error()?;
        let src = get(source).or_error()?;
        if dst.kind != NodeKind::File || src.kind != NodeKind::File {
            return Err(StateError::UnknownNode(target));
        }
        let parent = dst.parent_inode.ok_or(StateError::UnknownNode(target)).or_error()?;
        if src.file_id.is_on_drive() {
            add_tombstone(&tx, &src.file_id, &src.name).or_error()?;
        }
        let base = edit_base(&dst);
        keep_content(&db, source).or_error()?;
        // In the desktop trash, the new file stands for the same item of Drive. A file that leaves
        // the trash stands for no other item.
        let in_trash = is_ignored_node(&db, parent).or_error()?;
        db.write_nodes(
            "UPDATE nodes SET trashed_from = CASE WHEN ?3 THEN COALESCE( \
                 (SELECT trashed_from FROM nodes WHERE inode = ?2), trashed_from) ELSE NULL END \
             WHERE inode = ?1",
            params![source, target, in_trash],
        )
        .or_error()?;
        db.write_nodes(
            "DELETE FROM nodes WHERE inode = ?1",
            [target],
        )
        .or_error()?;
        db.write_nodes(
            "UPDATE nodes SET file_id = ?2, parent_inode = ?3, parent_file_id = \
                 (SELECT file_id FROM nodes WHERE inode = ?3), \
             name = ?4, local_name = ?5, base_name = ?6, mime_type = ?7, md5 = ?8, version = ?9, \
             created_ns = ?10, pin = ?11, local_only = ?12, dirty_meta = ?13, base_key = ?14, \
             ignored = ?15, dirty_content = 1, last_write = ?16, sent_md5 = ?17, \
             write_number = write_number + 1 \
             WHERE inode = ?1",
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
                dst.edits.local_only,
                dst.edits.dirty_meta,
                base,
                dst.ignored,
                WriteTime::now(),
                dst.sent_md5,
            ],
        )
        .or_error()?;
        refresh_pinned(&db, source).or_error()?;
        tx.commit().or_error()?;
        return Ok(());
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
        let tx = self.conn.transaction().or_error()?;
        let db = Db::new(&tx, &self.holds, &self.journal);
        delete_node(&db, target).or_error()?;
        rename_node(&db, source, new_name, new_parent).or_error()?;
        tx.commit().or_error()?;
        return Ok(());
    }

    /// Notes the Drive ID `file_id` before the request that creates the item. After a lost answer,
    /// the next try finds the item with it.
    ///
    /// # Errors
    /// Fails when no item has the ID `local_id` any more, or when the database gives an error.
    pub fn reserve_drive_id(
        &mut self,
        file_id: &FileId,
        local_id: &FileId,
    ) -> Result<(), StateError> {
        let tx = self.conn.transaction().or_error()?;
        let db = Db::new(&tx, &self.holds, &self.journal);
        let changed = db
            .write_nodes(
                "UPDATE nodes SET file_id = ?2 WHERE file_id = ?1",
                [local_id, file_id],
            )
            .or_error()?;
        if changed == 0 {
            return Err(StateError::UnknownItem);
        }
        move_children(&db, file_id, local_id).or_error()?;
        tx.commit().or_error()?;
        return Ok(());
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
        let local = self.snapshot().or_error()?;
        let mut removed: Vec<FileId> = local
            .iter()
            .filter(|(id, known)| {
                return *id != root_id && !known.local_only && !listed.contains(*id);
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
        return root_file_id(&self.conn);
    }

    /// Records that the content `key` of `inode` is now cached locally.
    ///
    /// # Errors
    /// Fails when the database cannot be written.
    pub fn set_cached(
        &self,
        inode: Inode,
        key: &ContentKey,
        size: u64,
    ) -> Result<(), StateError> {
        self.db()
            .write_nodes(
                "UPDATE nodes SET cached_key = ?2, cached_size = ?3, last_access = ?4 \
                 WHERE inode = ?1",
                params![inode, key, size, now_ns()],
            )
            .or_error()?;
        return Ok(());
    }

    /// Changes the modification time only (`touch`): kept locally, not sent to Drive.
    ///
    /// # Errors
    /// Fails when the database cannot be written.
    pub fn set_modified(
        &self,
        inode: Inode,
        modified: SystemTime,
    ) -> Result<(), StateError> {
        self.db()
            .write_nodes(
                "UPDATE nodes SET modified_ns = ?2 WHERE inode = ?1",
                params![inode, to_ns(modified)],
            )
            .or_error()?;
        return Ok(());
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
        let tx = self.conn.transaction().or_error()?;
        let db = Db::new(&tx, &self.holds, &self.journal);
        let visible = is_visible(&db, inode).or_error()?;
        if !visible {
            return Err(StateError::UnknownNode(inode));
        }
        db.write_nodes(
            "WITH RECURSIVE sub(inode) AS (
                 SELECT inode FROM nodes WHERE parent_inode = ?1
                 UNION ALL
                 SELECT n.inode FROM nodes n JOIN sub ON n.parent_inode = sub.inode
             )
             UPDATE nodes SET pin = 0 WHERE inode IN sub AND pin != 0",
            [inode],
        )
        .or_error()?;
        db.write_nodes(
            "UPDATE nodes SET pin = ?2 WHERE inode = ?1",
            params![inode, pin.to_db()],
        )
        .or_error()?;
        refresh_pinned(&db, inode).or_error()?;
        tx.commit().or_error()?;
        return Ok(());
    }

    /// Applies the states read again, and ends their doubts.
    ///
    /// # Errors
    /// Fails when the database gives an error. Then nothing changes.
    pub fn settle_doubts(
        &mut self,
        settled: &[SettledDoubt],
    ) -> Result<ApplyOutcome, StateError> {
        let tx = self.conn.transaction().or_error()?;
        let db = Db::new(&tx, &self.holds, &self.journal);
        let outcome = apply_each(settle_doubt, settled, &db, |doubt| {
            return &doubt.file_id;
        })
        .or_error()?;
        tx.commit().or_error()?;
        return Ok(outcome);
    }

    /// Conflict: the local edits of `inode` become a new local file named `conflict_name`.
    /// The caller then adds the remote original again with [`Self::apply_remote`].
    ///
    /// # Errors
    /// Fails when the item is unknown, or when the database gives an error.
    pub fn split_conflict(
        &mut self,
        conflict_name: &LocalName,
        inode: Inode,
    ) -> Result<ApplyOutcome, StateError> {
        let tx = self.conn.transaction().or_error()?;
        let db = Db::new(&tx, &self.holds, &self.journal);
        let found = node_by_inode(&tx, inode).or_error()?;
        let node = found.ok_or(StateError::UnknownNode(inode)).or_error()?;
        let mut outcome = ApplyOutcome::default();
        if node.parent_inode.is_none() {
            attach_to_root(&db, &node, &mut outcome).or_error()?;
        }
        let parent = node.parent_inode.unwrap_or(ROOT_INODE);
        match &node.local_name {
            None => {}
            Some(old) => {
                outcome.invalidate(Invalidation::Entry {
                    name: old.clone(),
                    parent,
                });
            }
        }
        outcome.invalidate(Invalidation::Inode(parent));
        make_local_only(&db, inode).or_error()?;
        let name = naming::drive_name(conflict_name);
        let base = base_name_for(node.kind, &node.mime_type, &name);
        db.write_nodes(
            "UPDATE nodes SET name = ?2, base_name = ?3, local_name = NULL WHERE inode = ?1",
            params![inode, name, base],
        )
        .or_error()?;
        assign_name(&base, &db, inode, &mut outcome, parent).or_error()?;
        tx.commit().or_error()?;
        return Ok(outcome);
    }

    /// `inode` and everything below it.
    ///
    /// # Errors
    /// Fails when the database cannot be read.
    pub fn subtree(
        &self,
        inode: Inode,
    ) -> Result<Vec<Inode>, StateError> {
        let mut stmt = self
            .conn
            .prepare_cached(&format!(
                "{SUBTREE} SELECT inode FROM sub"
            ))
            .or_error()?;
        let rows = stmt.query_map([inode], |row| return row.get(0)).or_error()?;
        return rows.collect::<rusqlite::Result<_>>().map_err(Into::into);
    }

    /// Puts the changes until now on the disk: `fsync` of a file. A commit puts them there only
    /// with `synchronous = FULL`, and it takes the changes before it with it.
    ///
    /// # Errors
    /// Fails when the database cannot be written.
    pub fn sync(&self) -> Result<(), StateError> {
        self.conn.pragma_update(None, "synchronous", "FULL").or_error()?;
        let written = count_sync(&self.conn);
        self.conn.pragma_update(None, "synchronous", "NORMAL").or_error()?;
        return written;
    }

    /// The number of calls of [`Self::sync`], for the tests.
    ///
    /// # Errors
    /// Fails when the database cannot be read.
    pub fn sync_count(&self) -> Result<Option<String>, StateError> {
        return get_meta(&self.conn, META_SYNCS);
    }

    /// The inodes written since the last call, deleted ones included. A write that changes
    /// nothing visible is in it too: the reader compares the states.
    pub fn take_changed(&self) -> Vec<Inode> {
        return mem::take(&mut *self.journal.inodes.borrow_mut()).into_iter().collect();
    }

    /// The local deletions that wait for the uploader, oldest first.
    ///
    /// # Errors
    /// Fails when the database cannot be read.
    pub fn tombstones(&self) -> Result<Vec<Tombstone>, StateError> {
        let mut stmt = self
            .conn
            .prepare_cached(
                "SELECT confirmed, file_id, name FROM tombstones WHERE version IS NULL ORDER BY deleted_at, file_id",
            )
            .or_error()?;
        let rows = stmt
            .query_map([], |row| {
                return Ok(Tombstone {
                    confirmed: row.get(0).or_error()?,
                    file_id: row.get(1).or_error()?,
                    name: row.get(2).or_error()?,
                });
            })
            .or_error()?;
        return rows.collect::<rusqlite::Result<_>>().map_err(Into::into);
    }

    /// Marks a cached entry as recently used (for LRU eviction).
    ///
    /// # Errors
    /// Fails when the database cannot be written.
    pub fn touch(
        &self,
        inode: Inode,
    ) -> Result<(), StateError> {
        // The only write out of the journal: the time of access changes no state and no status.
        // Each open of a file calls it, and must not make the daemon send events.
        self.conn
            .execute(
                "UPDATE nodes SET last_access = ?2 WHERE inode = ?1 AND cached_key IS NOT NULL",
                params![inode, now_ns()],
            )
            .or_error()?;
        return Ok(());
    }

    /// The number of the last write of `inode`, to detect a write during an upload.
    ///
    /// # Errors
    /// Fails when the database cannot be read.
    pub fn write_number(
        &self,
        inode: Inode,
    ) -> Result<Option<WriteNumber>, StateError> {
        return self
            .conn
            .query_row(
                "SELECT write_number FROM nodes WHERE inode = ?1",
                [inode],
                |row| return row.get(0),
            )
            .optional()
            .map_err(Into::into);
    }

    fn db(&self) -> Db<'_> {
        return Db::new(&self.conn, &self.holds, &self.journal);
    }

    fn init(conn: Connection) -> Result<Self, StateError> {
        conn.pragma_update(None, "journal_mode", "WAL").or_error()?;
        conn.pragma_update(None, "synchronous", "NORMAL").or_error()?;
        // The steps of the schema run before a reader of the journal exists: they write directly.
        let journal = Journal::default();
        upgrade_schema(&conn, &journal).or_error()?;
        return Ok(Self {
            conn,
            holds: Arc::default(),
            journal,
        });
    }

    /// The not ignored nodes that match `condition`, by inode. The detached ones are there too:
    /// an edited file can move on Drive to a folder that the store does not know.
    fn pending<P>(
        &self,
        condition: &str,
        values: P,
    ) -> Result<Vec<Node>, StateError>
    where
        P: Params,
    {
        let mut stmt = self
            .conn
            .prepare_cached(&format!(
                "SELECT {NODE_COLUMNS} FROM nodes WHERE {condition} AND ignored = 0 ORDER BY inode"
            ))
            .or_error()?;
        let rows = stmt.query_map(values, node_from_row).or_error()?;
        return rows.collect::<rusqlite::Result<_>>().map_err(Into::into);
    }

    /// Comparable metadata of every node, by file ID.
    fn snapshot(&self) -> Result<HashMap<FileId, KnownItem>, StateError> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT file_id, parent_file_id, parent_inode, name, mime_type, md5, version, \
             modified_ns, shortcut_target, local_only FROM nodes",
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
}

/// A local deletion waiting to be sent to Drive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tombstone {
    /// The user accepted it, above the safety limit.
    pub confirmed: bool,
    pub file_id: FileId,
    pub name: DriveName,
}

/// The text is not the name of a pin state (`Pin::as_str`).
#[derive(Debug, thiserror::Error)]
#[error("unknown pin state {0:?} (expected inherit, pinned or online-only)")]
pub struct UnknownPinError(pub String);

/// The number of the last write of a node: another number tells of a write during an upload.
/// A time cannot tell it: two writes can have the same one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WriteNumber(u64);

impl WriteNumber {
    #[cfg(test)]
    pub(crate) const fn new(number: u64) -> Self {
        return Self(number);
    }
}

impl FromSql for WriteNumber {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        return u64::column_result(value).map(Self);
    }
}

/// When the user last wrote a file, in milliseconds. An upload waits until this time is old enough.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct WriteTime(i64);

impl WriteTime {
    /// The write at `time`.
    #[must_use = "it only converts the time, and writes nothing"]
    pub fn of(time: SystemTime) -> Self {
        return Self(to_ns(time).saturating_div(1_000_000));
    }

    /// The time of the write. `None` before 1970.
    #[must_use = "it only converts the time"]
    pub fn time(self) -> Option<SystemTime> {
        let millis = u64::try_from(self.0).ok().or_none()?;
        return UNIX_EPOCH.checked_add(Duration::from_millis(millis));
    }

    fn now() -> Self {
        return Self::of(SystemTime::now());
    }
}

impl FromSql for WriteTime {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        return i64::column_result(value).map(Self);
    }
}

impl ToSql for WriteTime {
    fn to_sql(
        &self,
        a: Assign,
    ) -> rusqlite::Result<()> {
        return self.0.to_sql(a);
    }
}

/// A connection or a transaction, with the journal of its writes to the nodes.
struct Db<'store> {
    conn: &'store Connection,
    holds: &'store Holds,
    journal: &'store Journal,
}

impl<'store> Db<'store> {
    /// Takes the parts of a `Store`, not the `Store`: a transaction borrows its connection.
    const fn new(
        conn: &'store Connection,
        holds: &'store Holds,
        journal: &'store Journal,
    ) -> Self {
        return Self { conn, holds, journal };
    }

    /// The only way to write to the table `nodes`: the journal gets the inodes of the rows.
    fn write_nodes<P>(
        &self,
        sql: &str,
        values: P,
    ) -> Result<usize, StateError>
    where
        P: Params,
    {
        let mut stmt = self
            .conn
            .prepare_cached(&format!("{sql} RETURNING nodes.inode"))
            .or_error()?;
        let rows = stmt
            .query_map(values, |row| {
                return row.get::<_, Inode>(0);
            })
            .or_error()?;
        let inodes = rows.collect::<rusqlite::Result<Vec<_>>>().or_error()?;
        let count = inodes.len();
        if count == 0 {
            return Ok(0);
        }
        self.journal.inodes.borrow_mut().extend(inodes);
        match &self.journal.waker {
            None => {}
            Some(waker) => {
                waker.notify_one();
            }
        }
        return Ok(count);
    }
}

impl Deref for Db<'_> {
    type Target = Connection;

    fn deref(&self) -> &Connection {
        return self.conn;
    }
}

/// The columns of a node that tell if it is a directory.
struct DirectoryRow {
    file_id: FileId,
    kind: i64,
}

/// A Drive item as the store records it.
struct Incoming<'item> {
    base: LocalName,
    item: &'item RemoteItem,
    kind: NodeKind,
    parent_file_id: Option<&'item FileId>,
    /// `None` while the parent folder is unknown: detached until it arrives.
    parent_inode: Option<Inode>,
    size: u64,
}

impl<'item> Incoming<'item> {
    fn new(
        conn: &Connection,
        item: &'item RemoteItem,
    ) -> Result<Self, StateError> {
        let parent_file_id = item.parents.first();
        let parent_inode = inode_of_parent(conn, parent_file_id).or_error()?;
        let kind = item.kind();
        let size = match kind {
            NodeKind::Directory | NodeKind::Shortcut => 0,
            NodeKind::File => item.size.unwrap_or(0),
            NodeKind::GoogleDoc => google_doc_size(&item.id).or_error()?,
        };
        return Ok(Self {
            base: base_name_for(kind, &item.mime_type, &item.name),
            item,
            kind,
            parent_file_id,
            parent_inode,
            size,
        });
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
    md5: Option<Md5Sum>,
    mime_type: MimeType,
    modified_ns: i64,
    name: DriveName,
    parent_file_id: Option<FileId>,
    shortcut_target: Option<FileId>,
    version: Option<DriveVersion>,
}

impl KnownItem {
    /// The metadata of a row of [`Store::snapshot`].
    fn from_row(row: &Row<'_>) -> rusqlite::Result<Self> {
        let parent_inode: Option<Inode> = row.get(2).or_error()?;
        return Ok(Self {
            attached: parent_inode.is_some(),
            local_only: row.get(9).or_error()?,
            md5: row.get(5).or_error()?,
            mime_type: row.get(4).or_error()?,
            modified_ns: row.get(7).or_error()?,
            name: row.get(3).or_error()?,
            parent_file_id: row.get(1).or_error()?,
            shortcut_target: row.get(8).or_error()?,
            version: row.get(6).or_error()?,
        });
    }

    fn matches(
        &self,
        item: &RemoteItem,
    ) -> bool {
        return self.attached
            && self.parent_file_id.as_ref() == item.parents.first()
            && self.name == item.name
            && self.mime_type == item.mime_type
            && self.md5 == item.md5
            && self.version == item.version
            && self.modified_ns == to_ns(item.modified)
            && self.shortcut_target == item.shortcut_target;
    }
}

/// A node that leaves Drive for the desktop trash.
struct LeavingNode {
    file_id: FileId,
    inode: Inode,
    name: DriveName,
    parent: Option<Inode>,
}

struct NamedNode {
    base_name: LocalName,
    inode: Inode,
}

impl NamedNode {
    /// Reads the columns `inode, base_name`.
    fn from_row(row: &Row<'_>) -> rusqlite::Result<Self> {
        return Ok(Self {
            base_name: row.get(1).or_error()?,
            inode: row.get(0).or_error()?,
        });
    }
}

/// The pin of a node, without the one of its folder.
struct OwnPin {
    parent: Option<Inode>,
    pin: i64,
}

/// A node whose upload just ended, as the store has it now.
struct SentNode {
    ignored: bool,
    inode: Inode,
    kind: i64,
    name: DriveName,
    parent_file_id: Option<FileId>,
    /// Created, renamed or moved on this device: its place is to send.
    placed_here: bool,
    write_number: WriteNumber,
}

struct SubtreeNode {
    inode: Inode,
    is_cached: bool,
}

struct TrashNode {
    inode: Inode,
    /// The ID from before the desktop trash. `None`: made there.
    trashed_from: Option<FileId>,
}

/// The copy in the desktop trash of an item of the Drive trash.
struct TrashedCopy {
    inode: Inode,
    place: TreePlace,
}

/// Where a node shows in the tree. A detached node has no name and no parent.
struct TreePlace {
    name: Option<LocalName>,
    parent: Option<Inode>,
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

/// The state of `file_id` is to read again: the one that Drive gave can be older than a deletion.
fn add_doubt(
    conn: &Connection,
    file_id: &FileId,
) -> Result<(), StateError> {
    conn.execute(
        "INSERT OR IGNORE INTO doubts (file_id) VALUES (?1)",
        [file_id],
    )
    .or_error()?;
    return Ok(());
}

/// A local deletion for the uploader: it moves `file_id` to the Drive trash.
fn add_tombstone(
    conn: &Connection,
    file_id: &FileId,
    name: &DriveName,
) -> Result<(), StateError> {
    conn.execute(
        "INSERT OR REPLACE INTO tombstones (file_id, name, deleted_at) VALUES (?1, ?2, ?3)",
        params![file_id, name, now_secs()],
    )
    .or_error()?;
    return Ok(());
}

/// Attaches detached nodes whose Drive parent is the given folder, oldest first.
fn adopt_orphans(
    db: &Db<'_>,
    folder: Inode,
    folder_file_id: &FileId,
    outcome: &mut ApplyOutcome,
) -> Result<(), StateError> {
    let orphans: Vec<NamedNode> = {
        let mut stmt = db
            .prepare_cached(
                "SELECT inode, base_name FROM nodes \
             WHERE parent_file_id = ?1 AND parent_inode IS NULL AND inode != ?2 \
             ORDER BY created_ns, file_id",
            )
            .or_error()?;
        let rows = stmt
            .query_map(
                params![folder_file_id, ROOT_INODE],
                NamedNode::from_row,
            )
            .or_error()?;
        rows.collect::<rusqlite::Result<_>>().or_error()?
    };
    for NamedNode { base_name, inode } in orphans {
        // Never under itself: a loop (see `upsert`).
        let is_inside = inside(inode, db, folder).or_error()?;
        if is_inside {
            continue;
        }
        db.write_nodes(
            "UPDATE nodes SET parent_inode = ?2 WHERE inode = ?1",
            params![inode, folder],
        )
        .or_error()?;
        assign_name(&base_name, db, inode, outcome, folder).or_error()?;
        refresh_pinned(db, inode).or_error()?;
        outcome.invalidate(Invalidation::Inode(folder));
    }
    return Ok(());
}

/// The one entry of a state that Drive gives, whoever read it. A state older than the one of the
/// store changes nothing: the answers of Drive do not come in the order of its changes.
fn apply_change(
    change: &RemoteChange,
    db: &Db<'_>,
    outcome: &mut ApplyOutcome,
) -> Result<(), StateError> {
    match change.state().1 {
        None => {}
        Some(item) => {
            let outdated = is_outdated(db, item).or_error()?;
            if outdated {
                return Ok(());
            }
            let doubtful = !item.trashed && is_doubtful(db, &item.id).or_error()?;
            if doubtful {
                return add_doubt(db, &item.id);
            }
        }
    }
    return apply_state(change, db, outcome);
}

/// Applies each change apart. A change that fails is undone alone and left out, with a warning:
/// the change log would give the same batch again at each poll. The next full resync tries it again.
fn apply_each<T>(
    action: fn(&T, &Db<'_>, &mut ApplyOutcome) -> Result<(), StateError>,
    changes: &[T],
    db: &Db<'_>,
    id: fn(&T) -> &FileId,
) -> Result<ApplyOutcome, StateError> {
    let mut outcome = ApplyOutcome::default();
    for change in changes {
        db.execute_batch("SAVEPOINT change").or_error()?;
        let mut applied = ApplyOutcome::default();
        match action(change, db, &mut applied) {
            Err(error) => {
                tracing::warn!(
                    file_id = %id(change),
                    "a remote change is left out: {error}"
                );
                db.execute_batch("ROLLBACK TO change; RELEASE change").or_error()?;
                continue;
            }
            Ok(()) => {}
        }
        db.execute_batch("RELEASE change").or_error()?;
        outcome.merge(applied);
    }
    return Ok(outcome);
}

/// Applies a state that is not older than the store, and that is not a doubt.
fn apply_state(
    change: &RemoteChange,
    db: &Db<'_>,
    outcome: &mut ApplyOutcome,
) -> Result<(), StateError> {
    let (file_id, state) = change.state();
    // This state is newer than the deletion sent.
    db.execute(
        "DELETE FROM tombstones WHERE file_id = ?1 AND version IS NOT NULL",
        [file_id],
    )
    .or_error()?;
    match state.filter(|item| return !item.trashed) {
        None => return remove(db, file_id, outcome),
        Some(item) => return upsert(db, item, outcome),
    }
}

/// Gives `inode` its name under `parent`, or the first free ` (n)` variant of it.
/// A node with a ` (n)` name gives the plain name back to the node that really has it.
fn assign_name(
    base: &LocalName,
    db: &Db<'_>,
    inode: Inode,
    outcome: &mut ApplyOutcome,
    parent: Inode,
) -> Result<(), StateError> {
    let holder = db
        .query_row(
            "SELECT inode, base_name FROM nodes WHERE parent_inode = ?1 AND local_name = ?2",
            params![parent, base],
            NamedNode::from_row,
        )
        .optional()
        .or_error()?;
    let name = match holder {
        None => base.clone(),
        Some(found) if found.base_name == *base => free_name(base, db, inode, parent).or_error()?,
        Some(found) => {
            let displaced = free_name(
                &found.base_name,
                db,
                found.inode,
                parent,
            )
            .or_error()?;
            db.write_nodes(
                "UPDATE nodes SET local_name = ?2 WHERE inode = ?1",
                params![found.inode, displaced],
            )
            .or_error()?;
            outcome.invalidate(Invalidation::Entry {
                name: base.clone(),
                parent,
            });
            outcome.invalidate(Invalidation::Inode(found.inode));
            base.clone()
        }
    };
    db.write_nodes(
        "UPDATE nodes SET local_name = ?2 WHERE inode = ?1",
        params![inode, name],
    )
    .or_error()?;
    return Ok(());
}

/// Puts a detached node at the root of My Drive, where the user can see it.
fn attach_to_root(
    db: &Db<'_>,
    node: &Node,
    outcome: &mut ApplyOutcome,
) -> Result<(), StateError> {
    db.write_nodes(
        "UPDATE nodes SET parent_inode = ?2, \
         parent_file_id = (SELECT file_id FROM nodes WHERE inode = ?2) WHERE inode = ?1",
        params![node.inode, ROOT_INODE],
    )
    .or_error()?;
    assign_name(
        &node.base_name(),
        db,
        node.inode,
        outcome,
        ROOT_INODE,
    )
    .or_error()?;
    outcome.invalidate(Invalidation::Inode(ROOT_INODE));
    return refresh_pinned(db, node.inode);
}

/// The backup copy that keeps the Drive file with the name and the folder of `inode`.
fn backup_of(
    conn: &Connection,
    inode: Inode,
) -> Result<Option<Node>, StateError> {
    let mut stmt = conn
        .prepare_cached(
            "SELECT b.inode FROM nodes n JOIN nodes b USING (parent_file_id, name) \
             WHERE n.inode = ?1 AND b.inode != ?1 AND b.ignored = 1 AND b.kind = ?2",
        )
        .or_error()?;
    let rows = stmt
        .query_map(
            params![inode, NodeKind::File.to_db()],
            |row| {
                return row.get(0);
            },
        )
        .or_error()?;
    let inodes: Vec<Inode> = rows.collect::<rusqlite::Result<_>>().or_error()?;
    for copy in inodes {
        let found = node_by_inode(conn, copy).or_error()?;
        let backup = found.filter(|node| return node.file_id.is_on_drive());
        if backup.is_some() {
            return Ok(backup);
        }
    }
    return Ok(None);
}

fn base_name_for(
    kind: NodeKind,
    mime_type: &MimeType,
    name: &DriveName,
) -> LocalName {
    let extension = (kind == NodeKind::GoogleDoc).then(|| return google_doc_extension(mime_type));
    return naming::base_name(name, extension);
}

fn cached_entry(row: &Row<'_>) -> rusqlite::Result<CachedEntry> {
    return Ok(CachedEntry {
        file_id: row.get(1).or_error()?,
        inode: row.get(0).or_error()?,
        size: row.get::<_, Option<u64>>(2).or_error()?.unwrap_or(0),
    });
}

/// A change for the commit of [`Store::sync`]. `SQLite` skips the write of a value that is the same.
fn count_sync(conn: &Connection) -> Result<(), StateError> {
    conn.execute(
        "INSERT INTO meta (key, value) VALUES (?1, 1) \
         ON CONFLICT(key) DO UPDATE SET value = value + 1",
        [META_SYNCS],
    )
    .or_error()?;
    return Ok(());
}

/// Removes the row of `inode`, with a tombstone when Drive has the item.
fn delete_node(
    db: &Db<'_>,
    inode: Inode,
) -> Result<Node, StateError> {
    let found = node_by_inode(db, inode).or_error()?;
    let node = found
        .filter(|n| return n.inode != ROOT_INODE)
        .ok_or(StateError::UnknownNode(inode))
        .or_error()?;
    if node.file_id.is_on_drive() {
        add_tombstone(db, &node.file_id, &node.name).or_error()?;
    }
    // Children of a deleted folder: none through the filesystem (rmdir needs it empty).
    db.write_nodes(
        "UPDATE nodes SET parent_inode = NULL, local_name = NULL WHERE parent_inode = ?1",
        [inode],
    )
    .or_error()?;
    db.write_nodes(
        "DELETE FROM nodes WHERE inode = ?1",
        [inode],
    )
    .or_error()?;
    return Ok(node);
}

/// The version an edit of `node` replaces, for conflict detection: the one its local edits
/// started from, or else the cached one.
fn edit_base(node: &Node) -> Option<ContentKey> {
    if node.edits.local_only || node.edits.dirty_content {
        return node.base_key.clone();
    }
    return node.cached_key.clone().or_else(|| return node.content_key());
}

fn ensure_root(
    db: &Db<'_>,
    root_id: &FileId,
) -> Result<(), StateError> {
    let root = root_file_id(db).or_error()?;
    match root {
        Some(stored) if stored == *root_id => return Ok(()),
        Some(stored) => {
            return Err(StateError::RootMismatch(Roots {
                actual: root_id.clone(),
                stored,
            }));
        }
        None => {
            db.write_nodes(
                "INSERT INTO nodes (inode, file_id, name, base_name, kind, mime_type, size, \
                 modified_ns, created_ns) VALUES (?1, ?2, '', '', ?3, ?4, 0, 0, 0)",
                params![
                    ROOT_INODE,
                    root_id,
                    NodeKind::Directory.to_db(),
                    MimeType::FOLDER
                ],
            )
            .or_error()?;
            return Ok(());
        }
    }
}

/// Copies the Drive ID of the parent of `inode`, after the parent got a new one.
fn follow_parent_id(
    db: &Db<'_>,
    inode: Inode,
) -> Result<(), StateError> {
    db.write_nodes(
        "UPDATE nodes SET parent_file_id = \
             (SELECT p.file_id FROM nodes p WHERE p.inode = nodes.parent_inode) \
         WHERE inode = ?1",
        [inode],
    )
    .or_error()?;
    return Ok(());
}

/// Deletes a local item and everything under it, with their cached contents.
fn forget_subtree(
    db: &Db<'_>,
    outcome: &mut ApplyOutcome,
    top: Inode,
) -> Result<(), StateError> {
    let place = db
        .query_row(
            "SELECT parent_inode, local_name FROM nodes WHERE inode = ?1",
            [top],
            |row| {
                return Ok(TreePlace {
                    name: row.get(1).or_error()?,
                    parent: row.get(0).or_error()?,
                });
            },
        )
        .or_error()?;
    match (place.parent, place.name) {
        (None, _) | (_, None) => {}
        (Some(parent), Some(name)) => {
            outcome.invalidate(Invalidation::Entry { name, parent });
            outcome.invalidate(Invalidation::Inode(parent));
        }
    }
    let subtree: Vec<SubtreeNode> = {
        let mut stmt = db
            .prepare_cached(&format!(
                "{SUBTREE} SELECT n.inode, n.cached_key IS NOT NULL FROM nodes n \
             JOIN sub USING (inode)"
            ))
            .or_error()?;
        let rows = stmt
            .query_map([top], |row| {
                return Ok(SubtreeNode {
                    inode: row.get(0).or_error()?,
                    is_cached: row.get(1).or_error()?,
                });
            })
            .or_error()?;
        rows.collect::<rusqlite::Result<_>>().or_error()?
    };
    for SubtreeNode { inode, is_cached } in subtree {
        if is_cached {
            outcome.dropped_blobs.push(inode);
        }
        db.write_nodes(
            "DELETE FROM nodes WHERE inode = ?1",
            [inode],
        )
        .or_error()?;
        outcome.invalidate(Invalidation::Inode(inode));
    }
    return Ok(());
}

/// Forgets the `.trashinfo` of the item `name` of the desktop trash folder `files`.
fn forget_trash_info(
    db: &Db<'_>,
    files: Inode,
    name: &LocalName,
    outcome: &mut ApplyOutcome,
) -> Result<(), StateError> {
    let found = trash_info_of(db, files, name).or_error()?;
    match found {
        None => return Ok(()),
        Some(info) => return forget_subtree(db, outcome, info),
    }
}

/// First variant of `base` that is neither held nor the base name of another sibling.
fn free_name(
    base: &LocalName,
    conn: &Connection,
    except: Inode,
    parent: Inode,
) -> Result<LocalName, StateError> {
    let mut stmt = conn
        .prepare_cached(
            "SELECT 1 FROM nodes WHERE parent_inode = ?1 \
         AND (local_name = ?2 OR (base_name = ?2 AND inode != ?3))",
        )
        .or_error()?;
    let mut failure = None;
    let name = naming::first_free(base, |candidate| {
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

fn from_ns(ns: i64) -> SystemTime {
    let magnitude = Duration::from_nanos(ns.unsigned_abs());
    // Never out of range: an `i64` of nanoseconds is 292 years.
    if ns < 0 {
        return UNIX_EPOCH.checked_sub(magnitude).unwrap_or(UNIX_EPOCH);
    }
    return UNIX_EPOCH.checked_add(magnitude).unwrap_or(UNIX_EPOCH);
}

fn get_meta<T>(
    conn: &Connection,
    key: &str,
) -> Result<Option<T>, StateError>
where
    T: FromSql,
{
    return conn
        .query_row(
            "SELECT value FROM meta WHERE key = ?1",
            [key],
            |row| {
                return row.get(0);
            },
        )
        .optional()
        .map_err(Into::into);
}

/// The size of the local file that opens a Google document.
fn google_doc_size(file_id: &FileId) -> Result<u64, StateError> {
    return u64::try_from(google_doc_content(file_id).len())
        .map_err(|error| return rusqlite::Error::ToSqlConversionFailure(error.into()).into());
}

/// Whether `inode` or anything below it holds data that exists only on this device.
fn has_pending_work(
    conn: &Connection,
    inode: Inode,
) -> Result<bool, StateError> {
    return conn
        .query_row(
            &format!(
                "{SUBTREE} SELECT EXISTS (SELECT 1 FROM nodes WHERE inode IN sub \
             AND (local_only = 1 OR dirty_content = 1))"
            ),
            [inode],
            |row| return row.get(0),
        )
        .map_err(Into::into);
}

fn inode_of_directory(
    conn: &Connection,
    file_id: &FileId,
) -> Result<Option<Inode>, StateError> {
    return conn
        .query_row(
            "SELECT inode FROM nodes WHERE file_id = ?1 AND kind = ?2",
            params![file_id, NodeKind::Directory.to_db()],
            |row| return row.get(0),
        )
        .optional()
        .map_err(Into::into);
}

fn inode_of_parent(
    conn: &Connection,
    folder_id: Option<&FileId>,
) -> Result<Option<Inode>, StateError> {
    match folder_id {
        None => return Ok(None),
        Some(folder_id) => return inode_of_directory(conn, folder_id),
    }
}

/// An item seen for the first time.
fn insert_new(
    db: &Db<'_>,
    incoming: &Incoming<'_>,
    outcome: &mut ApplyOutcome,
) -> Result<Inode, StateError> {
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
    )
    .or_error()?;
    let inode = Inode(db.last_insert_rowid().cast_unsigned());
    match incoming.parent_inode {
        None => {}
        Some(parent) => {
            assign_name(
                &incoming.base,
                db,
                inode,
                outcome,
                parent,
            )
            .or_error()?;
            outcome.invalidate(Invalidation::Inode(parent));
        }
    }
    refresh_pinned(db, inode).or_error()?;
    return Ok(inode);
}

/// Whether `inode` is `ancestor` or below it. Too deep counts as inside: a loop.
fn inside(
    ancestor: Inode,
    conn: &Connection,
    inode: Inode,
) -> Result<bool, StateError> {
    let mut current = inode;
    for _ in 0..MAX_DEPTH {
        if current == ancestor {
            return Ok(true);
        }
        let found = conn
            .query_row(
                "SELECT parent_inode FROM nodes WHERE inode = ?1",
                [current],
                |row| return row.get(0),
            )
            .optional()
            .or_error()?;
        let parent: Option<Inode> = found.flatten();
        current = match parent {
            None => return Ok(false),
            Some(parent) => parent,
        };
    }
    return Ok(true);
}

/// Not-ignored items directly inside an ignored folder.
fn inside_ignored_folders(conn: &Connection) -> Result<Vec<Inode>, StateError> {
    let mut stmt = conn
        .prepare(
            "SELECT n.inode FROM nodes n JOIN nodes p ON n.parent_inode = p.inode \
         WHERE n.ignored = 0 AND p.ignored = 1 ORDER BY n.inode",
        )
        .or_error()?;
    let rows = stmt.query_map([], |row| return row.get(0)).or_error()?;
    return rows.collect::<rusqlite::Result<_>>().map_err(Into::into);
}

/// Whether the deletion of `file_id` is still to send: its own, or the one of a folder that went to
/// the desktop trash with it.
fn is_deletion_waiting(
    conn: &Connection,
    file_id: &FileId,
) -> Result<bool, StateError> {
    return conn
        .query_row(
            "WITH RECURSIVE up(parent, file_id) AS (
                 SELECT NULL, ?1
                 UNION
                 SELECT parent_inode, trashed_from FROM nodes WHERE trashed_from = ?1
                 UNION
                 SELECT n.parent_inode, n.trashed_from FROM nodes n JOIN up ON n.inode = up.parent
             )
             SELECT EXISTS (SELECT 1 FROM tombstones JOIN up USING (file_id) WHERE version IS NULL)",
            [file_id],
            |row| return row.get(0),
        )
        .map_err(Into::into);
}

/// Whether a state of `file_id` is to read again: its deletion is not sent, or its copy is in the
/// desktop trash. The state can be the one from before the deletion.
fn is_doubtful(
    conn: &Connection,
    file_id: &FileId,
) -> Result<bool, StateError> {
    return conn
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM tombstones WHERE file_id = ?1 AND version IS NULL \
             UNION ALL SELECT 1 FROM nodes WHERE trashed_from = ?1)",
            [file_id],
            |row| return row.get(0),
        )
        .map_err(Into::into);
}

/// Whether the place of `inode` makes it ignored: its name, or its folder.
fn is_ignored_here(
    conn: &Connection,
    inode: Inode,
) -> Result<bool, StateError> {
    let found = node_by_inode(conn, inode).or_error()?;
    let node = found.ok_or(StateError::UnknownNode(inode)).or_error()?;
    if node.local_name.as_ref().is_some_and(naming::is_ignored) {
        return Ok(true);
    }
    match node.parent_inode {
        None => return Ok(false),
        Some(parent) => return is_ignored_node(conn, parent),
    }
}

/// Whether `inode` is ignored (never sent to Drive), itself or through an ancestor.
fn is_ignored_node(
    conn: &Connection,
    inode: Inode,
) -> Result<bool, StateError> {
    let found = conn
        .query_row(
            "SELECT ignored FROM nodes WHERE inode = ?1",
            [inode],
            |row| {
                return row.get(0);
            },
        )
        .optional()
        .or_error()?;
    return Ok(found.unwrap_or(false));
}

/// Whether the folder `existing` moves to `parent`, one of its own subfolders.
fn is_moved_into_itself(
    conn: &Connection,
    existing: Option<&Node>,
    parent: Option<Inode>,
) -> Result<bool, StateError> {
    match (existing, parent) {
        (None, _) | (_, None) => return Ok(false),
        (Some(old), Some(parent)) => return inside(old.inode, conn, parent),
    }
}

/// Whether the store has a newer state of `item`: of its node, or of the deletion sent.
fn is_outdated(
    conn: &Connection,
    item: &RemoteItem,
) -> Result<bool, StateError> {
    return conn
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM nodes WHERE file_id = ?1 AND version > ?2 \
             UNION ALL SELECT 1 FROM tombstones WHERE file_id = ?1 AND version > ?2)",
            params![item.id, item.version],
            |row| return row.get(0),
        )
        .map_err(Into::into);
}

/// Whether `inode` is reachable from the root (a node inside a detached folder keeps its
/// parent but is not).
fn is_visible(
    conn: &Connection,
    inode: Inode,
) -> Result<bool, StateError> {
    let mut current = inode;
    for _ in 0..MAX_DEPTH {
        if current == ROOT_INODE {
            return Ok(true);
        }
        let parent: Option<Option<Inode>> = conn
            .query_row(
                "SELECT parent_inode FROM nodes WHERE inode = ?1",
                [current],
                |row| return row.get(0),
            )
            .optional()
            .or_error()?;
        match parent {
            Some(Some(parent)) => current = parent,
            _ => return Ok(false),
        }
    }
    return Ok(false);
}

/// An editor renames `a.txt` to `a.txt~` before it writes a new `a.txt`. The copy is not sent, and
/// it keeps the Drive ID, name and folder of `a.txt` for the new file ([`replace_backup`]).
fn keep_as_backup(
    db: &Db<'_>,
    new_name: &LocalName,
    new_parent: Inode,
    node: &Node,
) -> Result<(), StateError> {
    keep_content(db, node.inode).or_error()?;
    // As dirty, the content is never evicted, and a change on Drive does not replace it.
    db.write_nodes(
        "UPDATE nodes SET parent_inode = ?2, local_name = ?3, base_name = ?3, ignored = 1, \
         base_key = ?4, dirty_content = 1 WHERE inode = ?1",
        params![
            node.inode,
            new_parent,
            new_name,
            edit_base(node)
        ],
    )
    .or_error()?;
    return refresh_pinned(db, node.inode);
}

/// The content of the file `inode` becomes local work, with its own size: the row can have the size
/// of a newer content of Drive.
fn keep_content(
    db: &Db<'_>,
    inode: Inode,
) -> Result<(), StateError> {
    db.write_nodes(
        "UPDATE nodes SET size = COALESCE(cached_size, size), last_write = ?2, \
         write_number = write_number + 1, \
         base_key = COALESCE(cached_key, md5, 'v' || version), dirty_content = 1 \
         WHERE inode = ?1 AND kind = ?3 AND dirty_content = 0 AND local_only = 0",
        params![
            inode,
            WriteTime::now(),
            NodeKind::File.to_db()
        ],
    )
    .or_error()?;
    return Ok(());
}

/// [`keep_content`] for the contents open for writing in `top` and below it.
fn keep_opened(
    db: &Db<'_>,
    top: Inode,
) -> Result<(), StateError> {
    for inode in db.holds.opened_inodes() {
        let inside = db
            .query_row(
                &format!("{SUBTREE} SELECT EXISTS (SELECT 1 FROM sub WHERE inode = ?2)"),
                [top, inode],
                |row| return row.get(0),
            )
            .or_error()?;
        if inside {
            keep_content(db, inode).or_error()?;
        }
    }
    return Ok(());
}

/// Takes `top` and its subtree out of Drive: the uploader moves them to the Drive trash.
/// The subtree becomes local and ignored. Its cached content stays readable.
fn leave_drive(
    db: &Db<'_>,
    top: Inode,
) -> Result<(), StateError> {
    let subtree: Vec<LeavingNode> = {
        let mut stmt = db
            .prepare_cached(
                "WITH RECURSIVE sub(inode, depth) AS (
                 SELECT ?1, 0
                 UNION ALL
                 SELECT n.inode, sub.depth + 1 FROM nodes n JOIN sub ON n.parent_inode = sub.inode
             )
             SELECT n.inode, n.parent_inode, n.file_id, n.name
             FROM nodes n JOIN sub USING (inode) WHERE n.trashed_from IS NULL
             ORDER BY sub.depth, n.inode",
            )
            .or_error()?;
        let rows = stmt
            .query_map([top], |row| {
                return Ok(LeavingNode {
                    file_id: row.get(2).or_error()?,
                    inode: row.get(0).or_error()?,
                    name: row.get(3).or_error()?,
                    parent: row.get(1).or_error()?,
                });
            })
            .or_error()?;
        rows.collect::<rusqlite::Result<_>>().or_error()?
    };
    // Trashing a folder on Drive trashes its content: only the topmost Drive items count.
    let mut on_drive = HashSet::new();
    for LeavingNode {
        file_id,
        inode,
        name,
        parent,
    } in &subtree
    {
        // What each copy was before, to take it back if Drive restores it, or its folder.
        db.write_nodes(
            "UPDATE nodes SET trashed_from = ?2 WHERE inode = ?1",
            params![inode, file_id],
        )
        .or_error()?;
        if !file_id.is_on_drive() {
            continue;
        }
        on_drive.insert(*inode);
        if inode == &top || !parent.is_some_and(|folder| return on_drive.contains(&folder)) {
            add_tombstone(db, file_id, name).or_error()?;
        }
    }
    for node in &subtree {
        let found = node_by_inode(db, node.inode).or_error()?;
        let is_work = found.is_some_and(|before| return before.has_local_content());
        keep_content(db, node.inode).or_error()?;
        let local_id = new_local_id(db).or_error()?;
        // The content, its base and the state of Drive stay: the way back needs them.
        db.write_nodes(
            "UPDATE nodes SET file_id = ?2, local_only = 1, ignored = 1, dirty_meta = 0, \
             sent_md5 = NULL, pin = ?3, dirty_content = ?4 WHERE inode = ?1",
            params![
                node.inode,
                local_id,
                Pin::Inherit.to_db(),
                is_work
            ],
        )
        .or_error()?;
    }
    for node in subtree.iter().skip(1) {
        follow_parent_id(db, node.inode).or_error()?;
    }
    refresh_pinned(db, top).or_error()?;
    return Ok(());
}

/// Turns a node into a local-only one (to be uploaded as a new item), keeping its inode,
/// name and content. Its children follow its new placeholder ID.
fn make_local_only(
    db: &Db<'_>,
    inode: Inode,
) -> Result<(), StateError> {
    let old_id: FileId = db
        .query_row(
            "SELECT file_id FROM nodes WHERE inode = ?1",
            [inode],
            |row| {
                return row.get(0);
            },
        )
        .or_error()?;
    let new_id = new_local_id(db).or_error()?;
    db.write_nodes(
        "UPDATE nodes SET file_id = ?2, local_only = 1, dirty_meta = 0, base_key = NULL, \
         md5 = NULL, sent_md5 = NULL, version = NULL, \
         dirty_content = CASE WHEN kind = ?3 THEN 1 ELSE 0 END \
         WHERE inode = ?1",
        params![inode, new_id, NodeKind::File.to_db()],
    )
    .or_error()?;
    return move_children(db, &new_id, &old_id);
}

/// The children of the folder `old_id` follow it to its new ID.
fn move_children(
    db: &Db<'_>,
    new_id: &FileId,
    old_id: &FileId,
) -> Result<(), StateError> {
    db.write_nodes(
        "UPDATE nodes SET parent_file_id = ?2 WHERE parent_file_id = ?1",
        params![old_id, new_id],
    )
    .or_error()?;
    return Ok(());
}

fn name_taken(
    conn: &Connection,
    local_name: &LocalName,
    parent: Inode,
) -> Result<bool, StateError> {
    let found = conn
        .query_row(
            "SELECT 1 FROM nodes WHERE parent_inode = ?1 AND local_name = ?2",
            params![parent, local_name],
            |_| return Ok(()),
        )
        .optional()
        .or_error()?;
    return Ok(found.is_some());
}

/// A fresh placeholder ID for an item not on Drive yet (`local-<n>`, never a Drive ID).
fn new_local_id(conn: &Connection) -> Result<FileId, StateError> {
    let stored: Option<String> = get_meta(conn, META_LOCAL_SEQ).or_error()?;
    let next = stored
        .and_then(|text| return text.parse::<i64>().ok())
        .unwrap_or(0)
        .saturating_add(1);
    set_meta(conn, META_LOCAL_SEQ, &next.to_string()).or_error()?;
    return Ok(FileId::local(next));
}

fn node_by_file_id(
    conn: &Connection,
    file_id: &FileId,
) -> Result<Option<Node>, StateError> {
    return conn
        .query_row(
            &format!("SELECT {NODE_COLUMNS} FROM nodes WHERE file_id = ?1"),
            [file_id],
            node_from_row,
        )
        .optional()
        .map_err(Into::into);
}

fn node_by_inode(
    conn: &Connection,
    inode: Inode,
) -> Result<Option<Node>, StateError> {
    return conn
        .query_row(
            &format!("SELECT {NODE_COLUMNS} FROM nodes WHERE inode = ?1"),
            [inode],
            node_from_row,
        )
        .optional()
        .map_err(Into::into);
}

fn node_from_row(row: &Row<'_>) -> rusqlite::Result<Node> {
    return Ok(Node {
        base_key: row.get(19).or_error()?,
        cached_key: row.get(13).or_error()?,
        created: from_ns(row.get(9).or_error()?),
        edits: LocalEdits {
            dirty_content: row.get(17).or_error()?,
            dirty_meta: row.get(18).or_error()?,
            local_only: row.get(16).or_error()?,
        },
        file_id: row.get(1).or_error()?,
        ignored: row.get(20).or_error()?,
        inode: row.get(0).or_error()?,
        kind: NodeKind::from_db(row.get(5).or_error()?),
        local_name: row.get(4).or_error()?,
        md5: row.get(10).or_error()?,
        mime_type: row.get(6).or_error()?,
        modified: from_ns(row.get(8).or_error()?),
        name: row.get(3).or_error()?,
        parent_inode: row.get(2).or_error()?,
        pin: Pin::from_db(row.get(14).or_error()?),
        pinned: row.get(15).or_error()?,
        sent_md5: row.get(21).or_error()?,
        shortcut_target: row.get(12).or_error()?,
        size: row.get(7).or_error()?,
        version: row.get(11).or_error()?,
    });
}

/// The time of a last use. In seconds, two files opened together would have the same one.
fn now_ns() -> i64 {
    return to_ns(SystemTime::now());
}

fn now_secs() -> i64 {
    return now_ns().saturating_div(1_000_000_000);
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

/// Recomputes the effective pin of `inode` from its parent, then of its whole subtree.
/// Detached nodes are never effectively pinned.
fn refresh_pinned(
    db: &Db<'_>,
    inode: Inode,
) -> Result<(), StateError> {
    let OwnPin { parent, pin } = db
        .query_row(
            "SELECT pin, parent_inode FROM nodes WHERE inode = ?1",
            [inode],
            |row| {
                return Ok(OwnPin {
                    parent: row.get(1).or_error()?,
                    pin: row.get(0).or_error()?,
                });
            },
        )
        .or_error()?;
    let inherited = match parent {
        None => false,
        Some(parent) => db
            .query_row(
                "SELECT pinned FROM nodes WHERE inode = ?1",
                [parent],
                |row| {
                    return row.get::<_, bool>(0);
                },
            )
            .or_error()?,
    };
    let attached = is_visible(db, inode).or_error()?;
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
    )
    .or_error()?;
    return Ok(());
}

/// Removes an item; the children of a removed folder become detached, ready to be adopted
/// again if the folder comes back (e.g. restored from the trash).
fn remove(
    db: &Db<'_>,
    file_id: &FileId,
    outcome: &mut ApplyOutcome,
) -> Result<(), StateError> {
    let found = node_by_file_id(db, file_id).or_error()?;
    let node = match found {
        None => return Ok(()),
        Some(node) => node,
    };
    if node.inode == ROOT_INODE || node.edits.local_only {
        return Ok(());
    }
    keep_opened(db, node.inode).or_error()?;
    // Removed on Drive while holding local work: keep it, it will be uploaded as new.
    let pending_work = has_pending_work(db, node.inode).or_error()?;
    if pending_work {
        tracing::warn!(
            name = node.name.as_str(),
            "removed on Drive with local changes: keeping it"
        );
        make_local_only(db, node.inode).or_error()?;
        // No folder can receive it on Drive: the user finds it at the root.
        if node.parent_inode.is_none() {
            attach_to_root(db, &node, outcome).or_error()?;
        }
        return Ok(());
    }
    match (node.parent_inode, &node.local_name) {
        (None, _) | (_, None) => {}
        (Some(parent), Some(name)) => {
            outcome.invalidate(Invalidation::Entry {
                name: name.clone(),
                parent,
            });
            outcome.invalidate(Invalidation::Inode(parent));
        }
    }
    let children: Vec<Inode> = {
        let mut stmt = db
            .prepare_cached("SELECT inode FROM nodes WHERE parent_inode = ?1")
            .or_error()?;
        let rows = stmt.query_map([node.inode], |row| return row.get(0)).or_error()?;
        rows.collect::<rusqlite::Result<_>>().or_error()?
    };
    db.write_nodes(
        "UPDATE nodes SET parent_inode = NULL, local_name = NULL WHERE parent_inode = ?1",
        [node.inode],
    )
    .or_error()?;
    for child in children {
        refresh_pinned(db, child).or_error()?;
    }
    if node.cached_key.is_some() {
        outcome.dropped_blobs.push(node.inode);
    }
    db.write_nodes(
        "DELETE FROM nodes WHERE inode = ?1",
        [node.inode],
    )
    .or_error()?;
    outcome.invalidate(Invalidation::Inode(node.inode));
    return Ok(());
}

/// Gives a new name and a new parent to `inode`, typed locally (see [`Store::rename_local`]).
fn rename_node(
    db: &Db<'_>,
    inode: Inode,
    new_name: &LocalName,
    new_parent: Inode,
) -> Result<(), StateError> {
    let parent_file_id = visible_directory(db, new_parent).or_error()?;
    let visible = is_visible(db, inode).or_error()?;
    if !visible || inode == ROOT_INODE {
        return Err(StateError::UnknownNode(inode));
    }
    let taken = name_taken(db, new_name, new_parent).or_error()?;
    if taken {
        return Err(StateError::NameTaken);
    }
    let found = node_by_inode(db, inode).or_error()?;
    let node = found.ok_or(StateError::UnknownNode(inode)).or_error()?;
    let old_parent = node.parent_inode.unwrap_or(ROOT_INODE);
    let into_ignored_folder = is_ignored_node(db, new_parent).or_error()?;
    let from_ignored_folder = is_ignored_node(db, old_parent).or_error()?;
    match (from_ignored_folder, into_ignored_folder) {
        // Restoring from the desktop trash: the content may only be in the Drive trash.
        (true, false) => return Err(StateError::InTrash),
        // Moving to the desktop trash: the item goes to the Drive trash, and stays here.
        (false, true) => leave_drive(db, inode).or_error()?,
        _ => {}
    }
    let is_backup = node.kind == NodeKind::File
        && naming::is_ignored(new_name)
        && !into_ignored_folder
        && node.file_id.is_on_drive();
    if is_backup {
        return keep_as_backup(db, new_name, new_parent, &node);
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
            base_name_for(node.kind, &node.mime_type, &name),
            naming::is_ignored(new_name) || into_ignored_folder,
        ],
    )
    .or_error()?;
    replace_backup(db, inode).or_error()?;
    refresh_pinned(db, inode).or_error()?;
    return Ok(());
}

/// Gives the Drive file of a backup copy (`a.txt~`) to `inode`, the new `a.txt`: its content
/// becomes a new version. A file that is on Drive with no local change stays itself there.
fn replace_backup(
    db: &Db<'_>,
    inode: Inode,
) -> Result<(), StateError> {
    let found = node_by_inode(db, inode).or_error()?;
    let node = found.ok_or(StateError::UnknownNode(inode)).or_error()?;
    if node.kind != NodeKind::File || node.ignored {
        return Ok(());
    }
    let backup = match backup_of(db, inode).or_error()? {
        None => return Ok(()),
        Some(backup) => backup,
    };
    make_local_only(db, backup.inode).or_error()?;
    if !node.has_local_content() {
        return add_tombstone(db, &backup.file_id, &node.name);
    }
    if node.file_id.is_on_drive() {
        add_tombstone(db, &node.file_id, &node.name).or_error()?;
    }
    db.write_nodes(
        "UPDATE nodes SET file_id = ?2, mime_type = ?3, md5 = ?4, version = ?5, created_ns = ?6, \
         pin = ?7, local_only = ?8, dirty_meta = ?9, base_key = ?10, sent_md5 = ?11, \
         dirty_content = 1 WHERE inode = ?1",
        params![
            inode,
            backup.file_id,
            backup.mime_type,
            backup.md5,
            backup.version,
            to_ns(backup.created),
            backup.pin.to_db(),
            backup.edits.local_only,
            backup.edits.dirty_meta,
            edit_base(&backup),
            backup.sent_md5,
        ],
    )
    .or_error()?;
    return Ok(());
}

fn root_file_id(conn: &Connection) -> Result<Option<FileId>, StateError> {
    return conn
        .query_row(
            "SELECT file_id FROM nodes WHERE inode = ?1",
            [ROOT_INODE],
            |row| return row.get(0),
        )
        .optional()
        .map_err(Into::into);
}

fn set_meta(
    conn: &Connection,
    key: &str,
    value: &str,
) -> Result<(), StateError> {
    conn.execute(
        "INSERT INTO meta (key, value) VALUES (?1, ?2) \
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![key, value],
    )
    .or_error()?;
    return Ok(());
}

/// Applies a state read again, and ends its doubt. The doubt stays when the item is deleted again
/// meanwhile, or when Drive still gives a state from before the deletion.
fn settle_doubt(
    doubt: &SettledDoubt,
    db: &Db<'_>,
    outcome: &mut ApplyOutcome,
) -> Result<(), StateError> {
    let waiting = is_deletion_waiting(db, &doubt.file_id).or_error()?;
    let outdated = match doubt.change.as_ref().and_then(|change| return change.state().1) {
        None => false,
        Some(item) => is_outdated(db, item).or_error()?,
    };
    if waiting || outdated {
        return Ok(());
    }
    db.execute(
        "DELETE FROM doubts WHERE file_id = ?1",
        [&doubt.file_id],
    )
    .or_error()?;
    match &doubt.change {
        None => return Ok(()),
        Some(change) => return apply_state(change, db, outcome),
    }
}

/// The text of an SQLite error, with its extended code: the text alone is the same for many causes
/// (`disk I/O error`).
fn sqlite_text(error: &rusqlite::Error) -> String {
    match error.sqlite_extended_error_code() {
        None => return error.to_string(),
        Some(code) => return format!("{error} (SQLite code {code})"),
    }
}

/// An item restored from the Drive trash: its copy in the desktop trash becomes the Drive item.
/// The local work inside stays, and goes to Drive. Its `.trashinfo` goes, and the items made in the
/// desktop trash go too.
fn take_back_from_desktop_trash(
    db: &Db<'_>,
    file_id: &FileId,
    outcome: &mut ApplyOutcome,
) -> Result<(), StateError> {
    let found = db
        .query_row(
            "SELECT inode, parent_inode, local_name FROM nodes WHERE trashed_from = ?1",
            [file_id],
            |row| {
                return Ok(TrashedCopy {
                    inode: row.get(0).or_error()?,
                    place: TreePlace {
                        name: row.get(2).or_error()?,
                        parent: row.get(1).or_error()?,
                    },
                });
            },
        )
        .optional()
        .or_error()?;
    let TrashedCopy { inode: top, place } = match found {
        None => return Ok(()),
        Some(found) => found,
    };
    match (place.parent, place.name) {
        (None, _) | (_, None) => {}
        (Some(files), Some(name)) => forget_trash_info(db, files, &name, outcome).or_error()?,
    }
    let subtree = trash_copies(db, top).or_error()?;
    for TrashNode { inode, trashed_from } in &subtree {
        match trashed_from {
            None => {}
            Some(before) => {
                let is_new = !before.is_on_drive();
                let ignored = is_new && is_ignored_here(db, *inode).or_error()?;
                db.write_nodes(
                    "UPDATE nodes SET file_id = trashed_from, trashed_from = NULL, local_only = ?2, \
                     ignored = ?3, dirty_meta = 0, \
                     base_key = CASE WHEN dirty_content THEN base_key ELSE NULL END WHERE inode = ?1",
                    params![inode, is_new, ignored],
                )
                .or_error()?;
                continue;
            }
        }
        // Already gone with a folder made here.
        let still_there = db
            .query_row(
                "SELECT 1 FROM nodes WHERE inode = ?1",
                [inode],
                |_| {
                    return Ok(());
                },
            )
            .optional()
            .or_error()?;
        if still_there.is_some() {
            forget_subtree(db, outcome, *inode).or_error()?;
        }
    }
    for node in subtree.iter().skip(1) {
        follow_parent_id(db, node.inode).or_error()?;
        // Its size is the one of an older content, or its state is unknown.
        db.execute(
            &format!(
                "INSERT OR IGNORE INTO doubts (file_id) SELECT file_id FROM nodes \
                 WHERE inode = ?1 AND local_only = 0 AND dirty_content = 0 \
                 AND (version IS NULL OR (cached_key IS NOT NULL AND {NOT_CURRENT}))"
            ),
            [node.inode],
        )
        .or_error()?;
    }
    return Ok(());
}

fn to_ns(time: SystemTime) -> i64 {
    match time.duration_since(UNIX_EPOCH) {
        Err(error) => {
            return i64::try_from(error.duration().as_nanos()).map_or(i64::MIN, |ns| {
                return ns.saturating_neg();
            });
        }
        Ok(elapsed) => return i64::try_from(elapsed.as_nanos()).unwrap_or(i64::MAX),
    }
}

/// `top` and everything below it in the desktop trash, parents first.
fn trash_copies(
    db: &Db<'_>,
    top: Inode,
) -> Result<Vec<TrashNode>, StateError> {
    let mut stmt = db
        .prepare_cached(
            "WITH RECURSIVE sub(inode, depth) AS (
                 SELECT ?1, 0
                 UNION ALL
                 SELECT n.inode, sub.depth + 1 FROM nodes n JOIN sub ON n.parent_inode = sub.inode
             )
             SELECT n.inode, n.trashed_from FROM nodes n JOIN sub USING (inode)
             ORDER BY sub.depth, n.inode",
        )
        .or_error()?;
    let rows = stmt
        .query_map([top], |row| {
            return Ok(TrashNode {
                inode: row.get(0).or_error()?,
                trashed_from: row.get(1).or_error()?,
            });
        })
        .or_error()?;
    return rows.collect::<rusqlite::Result<_>>().map_err(Into::into);
}

/// The step to the schema 4. The items inside ignored folders (the desktop trash, `.Trash-1000`)
/// waited to be sent to Drive: they now stay local, and those on Drive go to the Drive trash.
fn trash_ignored_folders(db: &Db<'_>) -> Result<(), StateError> {
    let inodes = inside_ignored_folders(db).or_error()?;
    for inode in inodes {
        leave_drive(db, inode).or_error()?;
    }
    return Ok(());
}

/// The `info/<name>.trashinfo` file next to the `files` folder holding a trashed item.
fn trash_info_of(
    conn: &Connection,
    files: Inode,
    name: &LocalName,
) -> Result<Option<Inode>, StateError> {
    return conn
        .query_row(
            "SELECT info.inode FROM nodes files
             JOIN nodes dir ON dir.parent_inode = files.parent_inode AND dir.local_name = 'info'
             JOIN nodes info ON info.parent_inode = dir.inode AND info.local_name = ?2
             WHERE files.inode = ?1 AND files.local_name = 'files'",
            params![files, format!("{name}.trashinfo")],
            |row| return row.get(0),
        )
        .optional()
        .map_err(Into::into);
}

/// An item already known: renamed, moved or edited on Drive, unless local changes wait.
fn update_known(
    db: &Db<'_>,
    incoming: &Incoming<'_>,
    old: &Node,
    outcome: &mut ApplyOutcome,
) -> Result<Inode, StateError> {
    let item = incoming.item;
    // Pending local renames and moves win over remote ones.
    // A backup copy keeps its local name too.
    let keep_local_meta = old.edits.dirty_meta || old.ignored;
    // Pending local content wins: keep its size and time, only track the remote state.
    let keep_local_content = old.has_local_content();
    let relocated = !keep_local_meta && (old.parent_inode != incoming.parent_inode || old.base_name() != incoming.base);
    if relocated {
        match (old.parent_inode, &old.local_name) {
            (None, _) | (_, None) => {}
            (Some(parent), Some(name)) => {
                outcome.invalidate(Invalidation::Entry {
                    name: name.clone(),
                    parent,
                });
                outcome.invalidate(Invalidation::Inode(parent));
            }
        }
        db.write_nodes(
            "UPDATE nodes SET local_name = NULL, parent_inode = ?2 WHERE inode = ?1",
            params![old.inode, incoming.parent_inode],
        )
        .or_error()?;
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
    )
    .or_error()?;
    if !keep_local_meta {
        db.write_nodes(
            "UPDATE nodes SET parent_file_id = ?2, name = ?3, base_name = ?4 WHERE inode = ?1",
            params![
                old.inode,
                incoming.parent_file_id,
                item.name,
                incoming.base
            ],
        )
        .or_error()?;
    }
    if !keep_local_content {
        db.write_nodes(
            "UPDATE nodes SET size = ?2, modified_ns = ?3 WHERE inode = ?1",
            params![
                old.inode,
                incoming.size,
                to_ns(item.modified)
            ],
        )
        .or_error()?;
    }
    if relocated {
        match incoming.parent_inode {
            None => {}
            Some(parent) => {
                assign_name(
                    &incoming.base,
                    db,
                    old.inode,
                    outcome,
                    parent,
                )
                .or_error()?;
                outcome.invalidate(Invalidation::Inode(parent));
            }
        }
        refresh_pinned(db, old.inode).or_error()?;
    }
    let content_changed = !keep_local_content
        && (old.md5 != item.md5
            || old.version != item.version
            || old.size != incoming.size
            || old.modified != from_ns(to_ns(item.modified)));
    if content_changed {
        outcome.invalidate(Invalidation::Inode(old.inode));
    }
    return Ok(old.inode);
}

/// Brings the tables from the version of the file to [`SCHEMA_VERSION`]. One transaction holds all
/// the steps: a crash leaves the old version, and the next start does them again.
fn upgrade_schema(
    conn: &Connection,
    journal: &Journal,
) -> Result<(), StateError> {
    let version: i64 = conn
        .pragma_query_value(None, "user_version", |row| {
            return row.get(0);
        })
        .or_error()?;
    if version > SCHEMA_VERSION {
        return Err(StateError::NewerSchema(version));
    }
    if version == SCHEMA_VERSION {
        return Ok(());
    }
    let tx = conn.unchecked_transaction().or_error()?;
    // The step to 4 moves items to the desktop trash, and needs the column of the step to 5.
    for (target, step) in [
        (1, SCHEMA_1),
        (2, SCHEMA_2),
        (3, SCHEMA_3),
        (5, SCHEMA_5),
        (6, SCHEMA_6),
        (7, SCHEMA_7),
        (8, SCHEMA_8),
        (9, SCHEMA_9),
        (10, SCHEMA_10),
    ] {
        if version < target {
            tx.execute_batch(step).or_error()?;
        }
    }
    if version < 4 {
        trash_ignored_folders(&Db::new(
            &tx,
            &Holds::default(),
            journal,
        ))
        .or_error()?;
    }
    tx.pragma_update(None, "user_version", SCHEMA_VERSION).or_error()?;
    return tx.commit().map_err(Into::into);
}

/// Inserts or updates an item, assigning or keeping its local name.
fn upsert(
    db: &Db<'_>,
    item: &RemoteItem,
    outcome: &mut ApplyOutcome,
) -> Result<(), StateError> {
    take_back_from_desktop_trash(db, &item.id, outcome).or_error()?;
    let existing = node_by_file_id(db, &item.id).or_error()?;
    if existing.as_ref().is_some_and(|n| return n.inode == ROOT_INODE) {
        return Ok(());
    }
    // Its creation got no answer: the uploader finds it at its next try, with the content. The
    // version tells it that this state exists.
    if existing.as_ref().is_some_and(|n| return n.edits.local_only) {
        db.write_nodes(
            "UPDATE nodes SET version = ?2 WHERE file_id = ?1",
            params![item.id, item.version],
        )
        .or_error()?;
        return Ok(());
    }
    let mut incoming = Incoming::new(db, item).or_error()?;
    // A folder moved into its own subfolder waits detached until `adopt_orphans` finds its parent.
    // Drive lists each item once, at its last change. A loop would make the queries run for ever.
    let loops = is_moved_into_itself(
        db,
        existing.as_ref(),
        incoming.parent_inode,
    )
    .or_error()?;
    if loops {
        incoming.parent_inode = None;
    }
    let inode = match &existing {
        None => insert_new(db, &incoming, outcome).or_error()?,
        Some(old) => update_known(db, &incoming, old, outcome).or_error()?,
    };
    if incoming.kind == NodeKind::Directory {
        adopt_orphans(db, inode, &item.id, outcome).or_error()?;
    }
    return Ok(());
}

/// File ID of a visible directory, for local creations and moves into it.
fn visible_directory(
    conn: &Connection,
    inode: Inode,
) -> Result<FileId, StateError> {
    let found = conn
        .query_row(
            "SELECT file_id, kind FROM nodes WHERE inode = ?1",
            [inode],
            |row| {
                return Ok(DirectoryRow {
                    file_id: row.get(0).or_error()?,
                    kind: row.get(1).or_error()?,
                });
            },
        )
        .optional()
        .or_error()?;
    let file_id = match found {
        Some(row) if NodeKind::from_db(row.kind) == NodeKind::Directory => row.file_id,
        _ => return Err(StateError::UnknownNode(inode)),
    };
    let visible = is_visible(conn, inode).or_error()?;
    if !visible {
        return Err(StateError::UnknownNode(inode));
    }
    return Ok(file_id);
}

#[cfg(test)]
mod tests;
