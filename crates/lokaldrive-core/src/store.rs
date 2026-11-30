//! Local metadata store: the whole My Drive tree in SQLite.
//!
//! The tree is a forest: the node with inode [`ROOT_INODE`] is "My Drive"; nodes whose parent is
//! unknown or was removed are *detached* (no parent inode, no local name) and invisible until
//! their parent shows up again. Inodes are never reused.

use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OptionalExtension, Row, Transaction, params};

use crate::naming;
use crate::remote::{NodeKind, RemoteChange, RemoteItem, google_doc_content, google_doc_extension};

pub type Inode = u64;
pub const ROOT_INODE: Inode = 1;

const SCHEMA_VERSION: i64 = 1;
const META_CHANGE_TOKEN: &str = "changes_page_token";

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("database error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("the local state belongs to another Google account (root {stored}, now {actual})")]
    RootMismatch { stored: String, actual: String },
    #[error("the local state was created by a newer version of Lokal Drive (schema {0})")]
    NewerSchema(i64),
    #[error("the local state is not initialised")]
    NotInitialised,
}

pub type Result<T> = std::result::Result<T, StoreError>;

/// A Drive item as known locally.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Node {
    pub inode: Inode,
    pub file_id: String,
    pub parent_inode: Option<Inode>,
    /// Name on Drive (source of truth, never altered locally).
    pub name: String,
    /// Name exposed in the filesystem; `None` for the root and detached nodes.
    pub local_name: Option<String>,
    pub kind: NodeKind,
    pub mime_type: String,
    pub size: u64,
    pub modified: SystemTime,
    pub created: SystemTime,
    pub md5: Option<String>,
    pub version: Option<i64>,
    pub shortcut_target: Option<String>,
    /// Content key of the locally cached copy, if any (may be stale).
    pub cached_key: Option<String>,
}

impl Node {
    /// Identifies a content version: the md5 when Drive provides one, else the version.
    #[must_use]
    pub fn content_key(&self) -> Option<String> {
        self.md5
            .clone()
            .or_else(|| self.version.map(|v| format!("v{v}")))
    }

    /// The cached copy exists and matches the current remote content.
    #[must_use]
    pub fn is_cached(&self) -> bool {
        self.cached_key.is_some() && self.cached_key == self.content_key()
    }

    /// Name this node would get without collision.
    #[must_use]
    pub fn base_name(&self) -> String {
        base_name_for(&self.name, self.kind, &self.mime_type)
    }
}

fn base_name_for(name: &str, kind: NodeKind, mime_type: &str) -> String {
    let extension = (kind == NodeKind::GoogleDoc).then(|| google_doc_extension(mime_type));
    naming::base_name(name, extension)
}

/// What the kernel must forget after a change.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Invalidation {
    /// The name no longer designates the same inode.
    Entry { parent: Inode, name: String },
    /// Attributes or content of this inode changed (directories: their listing changed).
    Inode(Inode),
}

/// Effects of applying remote changes.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ApplyOutcome {
    pub invalidations: Vec<Invalidation>,
    /// File IDs whose cached content must be deleted from disk.
    pub dropped_blobs: Vec<String>,
}

impl ApplyOutcome {
    fn invalidate(&mut self, invalidation: Invalidation) {
        if !self.invalidations.contains(&invalidation) {
            self.invalidations.push(invalidation);
        }
    }
}

/// An entry of the content cache, for eviction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CachedEntry {
    pub inode: Inode,
    pub file_id: String,
    pub size: u64,
}

pub struct Store {
    conn: Connection,
}

const NODE_COLUMNS: &str = "inode, file_id, parent_inode, name, local_name, kind, mime_type, \
     size, modified_ns, created_ns, md5, version, shortcut_target, cached_key";

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        Self::init(Connection::open(path)?)
    }

    pub fn open_in_memory() -> Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(conn: Connection) -> Result<Self> {
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        let version: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
        if version > SCHEMA_VERSION {
            return Err(StoreError::NewerSchema(version));
        }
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
        Ok(Self { conn })
    }

    /// Whether the initial listing has been loaded.
    pub fn is_initialised(&self) -> Result<bool> {
        Ok(self.change_token()?.is_some())
    }

    pub fn root_file_id(&self) -> Result<Option<String>> {
        root_file_id(&self.conn)
    }

    pub fn change_token(&self) -> Result<Option<String>> {
        get_meta(&self.conn, META_CHANGE_TOKEN)
    }

    /// Loads the complete listing of My Drive and records where the change log resumes.
    ///
    /// Items unreachable from the root (shared with me, parent outside My Drive) are skipped.
    /// Siblings are inserted by creation time then ID, so duplicate names are assigned
    /// deterministically: the oldest item keeps the plain name.
    pub fn load_initial(
        &mut self,
        root_id: &str,
        items: Vec<RemoteItem>,
        change_token: &str,
    ) -> Result<()> {
        let tx = self.conn.transaction()?;
        ensure_root(&tx, root_id)?;
        let mut by_parent: HashMap<String, Vec<RemoteItem>> = HashMap::new();
        for item in items.into_iter().filter(|i| !i.trashed && i.id != root_id) {
            if let Some(parent) = item.parents.first() {
                by_parent.entry(parent.clone()).or_default().push(item);
            }
        }
        let mut outcome = ApplyOutcome::default();
        let mut queue = VecDeque::from([root_id.to_owned()]);
        while let Some(folder) = queue.pop_front() {
            let Some(mut children) = by_parent.remove(&folder) else {
                continue;
            };
            children.sort_by(|a, b| a.created.cmp(&b.created).then_with(|| a.id.cmp(&b.id)));
            for child in children {
                if child.kind() == NodeKind::Directory {
                    queue.push_back(child.id.clone());
                }
                upsert(&tx, &child, &mut outcome)?;
            }
        }
        set_meta(&tx, META_CHANGE_TOKEN, change_token)?;
        tx.commit()?;
        Ok(())
    }

    /// Applies a batch of changes atomically together with the new change token.
    pub fn apply_changes(
        &mut self,
        changes: &[RemoteChange],
        new_change_token: &str,
    ) -> Result<ApplyOutcome> {
        let tx = self.conn.transaction()?;
        if root_file_id(&tx)?.is_none() {
            return Err(StoreError::NotInitialised);
        }
        let mut outcome = ApplyOutcome::default();
        for change in changes {
            match change {
                RemoteChange::Removed { file_id } => remove(&tx, file_id, &mut outcome)?,
                RemoteChange::Changed(item) if item.trashed => {
                    remove(&tx, &item.id, &mut outcome)?;
                }
                RemoteChange::Changed(item) => upsert(&tx, item, &mut outcome)?,
            }
        }
        set_meta(&tx, META_CHANGE_TOKEN, new_change_token)?;
        tx.commit()?;
        Ok(outcome)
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

    pub fn lookup(&self, parent: Inode, local_name: &str) -> Result<Option<Node>> {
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

    /// Children of a directory, in a stable order (by inode).
    pub fn children(&self, parent: Inode) -> Result<Vec<Node>> {
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT {NODE_COLUMNS} FROM nodes WHERE parent_inode = ?1 ORDER BY inode"
        ))?;
        let rows = stmt.query_map([parent], node_from_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Number of attached nodes (the visible tree, root excluded).
    pub fn attached_count(&self) -> Result<u64> {
        Ok(self.conn.query_row(
            "SELECT COUNT(*) FROM nodes WHERE parent_inode IS NOT NULL",
            [],
            |r| r.get(0),
        )?)
    }

    /// Records that the content `key` of `inode` is now cached locally.
    pub fn set_cached(&self, inode: Inode, key: &str, size: u64) -> Result<()> {
        self.conn.execute(
            "UPDATE nodes SET cached_key = ?2, cached_size = ?3, last_access = ?4 WHERE inode = ?1",
            params![inode, key, size, now_secs()],
        )?;
        Ok(())
    }

    pub fn clear_cached(&self, inode: Inode) -> Result<()> {
        self.conn.execute(
            "UPDATE nodes SET cached_key = NULL, cached_size = NULL, last_access = NULL \
             WHERE inode = ?1",
            [inode],
        )?;
        Ok(())
    }

    /// Marks a cached entry as recently used (for LRU eviction).
    pub fn touch(&self, inode: Inode) -> Result<()> {
        self.conn.execute(
            "UPDATE nodes SET last_access = ?2 WHERE inode = ?1 AND cached_key IS NOT NULL",
            params![inode, now_secs()],
        )?;
        Ok(())
    }

    /// Total bytes held by the content cache.
    pub fn cache_usage(&self) -> Result<u64> {
        Ok(self.conn.query_row(
            "SELECT COALESCE(SUM(cached_size), 0) FROM nodes WHERE cached_key IS NOT NULL",
            [],
            |r| r.get(0),
        )?)
    }

    /// Cached entries, least recently used first.
    pub fn cached_lru(&self) -> Result<Vec<CachedEntry>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT inode, file_id, cached_size FROM nodes WHERE cached_key IS NOT NULL \
             ORDER BY last_access, inode",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(CachedEntry {
                inode: r.get(0)?,
                file_id: r.get(1)?,
                size: r.get::<_, Option<u64>>(2)?.unwrap_or(0),
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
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

fn ensure_root(tx: &Transaction<'_>, root_id: &str) -> Result<()> {
    match root_file_id(tx)? {
        Some(stored) if stored == root_id => Ok(()),
        Some(stored) => Err(StoreError::RootMismatch {
            stored,
            actual: root_id.to_owned(),
        }),
        None => {
            tx.execute(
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

/// Inserts or updates an item, assigning or keeping its local name per `PLAN.md` §5.1.
fn upsert(tx: &Transaction<'_>, item: &RemoteItem, outcome: &mut ApplyOutcome) -> Result<()> {
    let existing = node_by_file_id(tx, &item.id)?;
    if existing.as_ref().is_some_and(|n| n.inode == ROOT_INODE) {
        return Ok(());
    }
    let parent_file_id = item.parents.first();
    let parent_inode = match parent_file_id {
        Some(p) => inode_of_directory(tx, p)?,
        None => None,
    };
    let kind = item.kind();
    let size = match kind {
        NodeKind::GoogleDoc => google_doc_content(&item.id).len() as u64,
        NodeKind::Directory | NodeKind::Shortcut => 0,
        NodeKind::File => item.size.unwrap_or(0),
    };
    let base = base_name_for(&item.name, kind, &item.mime_type);

    let inode = match &existing {
        None => {
            tx.execute(
                "INSERT INTO nodes (file_id, parent_file_id, parent_inode, name, base_name, kind, \
                 mime_type, size, modified_ns, created_ns, md5, version, shortcut_target) \
                 VALUES (?1, ?2, ?3, ?4, ?13, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                params![
                    item.id,
                    parent_file_id,
                    parent_inode,
                    item.name,
                    kind.to_db(),
                    item.mime_type,
                    size,
                    to_ns(item.modified),
                    to_ns(item.created),
                    item.md5,
                    item.version,
                    item.shortcut_target,
                    base,
                ],
            )?;
            let inode: Inode = tx.last_insert_rowid().try_into().expect("positive rowid");
            if let Some(parent) = parent_inode {
                assign_name(tx, inode, parent, &base, outcome)?;
                outcome.invalidate(Invalidation::Inode(parent));
            }
            inode
        }
        Some(old) => {
            let relocated = old.parent_inode != parent_inode || old.base_name() != base;
            if relocated {
                if let (Some(parent), Some(name)) = (old.parent_inode, &old.local_name) {
                    outcome.invalidate(Invalidation::Entry {
                        parent,
                        name: name.clone(),
                    });
                    outcome.invalidate(Invalidation::Inode(parent));
                }
                tx.execute(
                    "UPDATE nodes SET local_name = NULL, parent_inode = ?2 WHERE inode = ?1",
                    params![old.inode, parent_inode],
                )?;
            }
            tx.execute(
                "UPDATE nodes SET parent_file_id = ?2, name = ?3, kind = ?4, mime_type = ?5, \
                 size = ?6, modified_ns = ?7, created_ns = ?8, md5 = ?9, version = ?10, \
                 shortcut_target = ?11, base_name = ?12 WHERE inode = ?1",
                params![
                    old.inode,
                    parent_file_id,
                    item.name,
                    kind.to_db(),
                    item.mime_type,
                    size,
                    to_ns(item.modified),
                    to_ns(item.created),
                    item.md5,
                    item.version,
                    item.shortcut_target,
                    base,
                ],
            )?;
            if relocated && let Some(parent) = parent_inode {
                assign_name(tx, old.inode, parent, &base, outcome)?;
                outcome.invalidate(Invalidation::Inode(parent));
            }
            let content_changed = old.md5 != item.md5
                || old.version != item.version
                || old.size != size
                || old.modified != from_ns(to_ns(item.modified));
            if content_changed {
                outcome.invalidate(Invalidation::Inode(old.inode));
            }
            old.inode
        }
    };
    if kind == NodeKind::Directory {
        adopt_orphans(tx, inode, &item.id, outcome)?;
    }
    Ok(())
}

/// Removes an item; the children of a removed folder become detached, ready to be adopted
/// again if the folder comes back (e.g. restored from the trash).
fn remove(tx: &Transaction<'_>, file_id: &str, outcome: &mut ApplyOutcome) -> Result<()> {
    let Some(node) = node_by_file_id(tx, file_id)? else {
        return Ok(());
    };
    if node.inode == ROOT_INODE {
        return Ok(());
    }
    if let (Some(parent), Some(name)) = (node.parent_inode, &node.local_name) {
        outcome.invalidate(Invalidation::Entry {
            parent,
            name: name.clone(),
        });
        outcome.invalidate(Invalidation::Inode(parent));
    }
    tx.execute(
        "UPDATE nodes SET parent_inode = NULL, local_name = NULL WHERE parent_inode = ?1",
        [node.inode],
    )?;
    if node.cached_key.is_some() {
        outcome.dropped_blobs.push(node.file_id.clone());
    }
    tx.execute("DELETE FROM nodes WHERE inode = ?1", [node.inode])?;
    outcome.invalidate(Invalidation::Inode(node.inode));
    Ok(())
}

/// Attaches detached nodes whose Drive parent is the given folder, oldest first.
fn adopt_orphans(
    tx: &Transaction<'_>,
    folder: Inode,
    folder_file_id: &str,
    outcome: &mut ApplyOutcome,
) -> Result<()> {
    let orphans: Vec<(Inode, String)> = {
        let mut stmt = tx.prepare_cached(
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
        tx.execute(
            "UPDATE nodes SET parent_inode = ?2 WHERE inode = ?1",
            params![inode, folder],
        )?;
        assign_name(tx, inode, folder, &base, outcome)?;
        outcome.invalidate(Invalidation::Inode(folder));
    }
    Ok(())
}

/// Gives `inode` (already moved under `parent`, without local name) its local name.
///
/// - a free base name is taken as is;
/// - a base name held by a *disambiguated* node (whose own base differs) is taken back from it,
///   that node moving to its next free suffix: the genuine name wins;
/// - otherwise the first free ` (n)` variant is used.
///
/// Suffixed names never reuse the base name of a sibling, so a disambiguated node can never
/// occupy a name that another item genuinely has.
fn assign_name(
    tx: &Transaction<'_>,
    inode: Inode,
    parent: Inode,
    base: &str,
    outcome: &mut ApplyOutcome,
) -> Result<()> {
    let holder: Option<(Inode, String)> = tx
        .query_row(
            "SELECT inode, base_name FROM nodes WHERE parent_inode = ?1 AND local_name = ?2",
            params![parent, base],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let name = match holder {
        None => base.to_owned(),
        Some((_, holder_base)) if holder_base == base => free_name(tx, parent, base, inode)?,
        Some((holder_inode, holder_base)) => {
            let displaced = free_name(tx, parent, &holder_base, holder_inode)?;
            tx.execute(
                "UPDATE nodes SET local_name = ?2 WHERE inode = ?1",
                params![holder_inode, displaced],
            )?;
            outcome.invalidate(Invalidation::Entry {
                parent,
                name: base.to_owned(),
            });
            outcome.invalidate(Invalidation::Inode(holder_inode));
            base.to_owned()
        }
    };
    tx.execute(
        "UPDATE nodes SET local_name = ?2 WHERE inode = ?1",
        params![inode, name],
    )?;
    Ok(())
}

/// First variant of `base` that is neither held nor the base name of another sibling.
fn free_name(tx: &Transaction<'_>, parent: Inode, base: &str, except: Inode) -> Result<String> {
    let mut stmt = tx.prepare_cached(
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
        Some(e) => Err(e.into()),
        None => Ok(name),
    }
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
        inode: r.get(0)?,
        file_id: r.get(1)?,
        parent_inode: r.get(2)?,
        name: r.get(3)?,
        local_name: r.get(4)?,
        kind: NodeKind::from_db(r.get(5)?),
        mime_type: r.get(6)?,
        size: r.get(7)?,
        modified: from_ns(r.get(8)?),
        created: from_ns(r.get(9)?),
        md5: r.get(10)?,
        version: r.get(11)?,
        shortcut_target: r.get(12)?,
        cached_key: r.get(13)?,
    })
}

fn get_meta(conn: &Connection, key: &str) -> Result<Option<String>> {
    Ok(conn
        .query_row("SELECT value FROM meta WHERE key = ?1", [key], |r| r.get(0))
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

fn to_ns(time: SystemTime) -> i64 {
    match time.duration_since(UNIX_EPOCH) {
        Ok(d) => i64::try_from(d.as_nanos()).unwrap_or(i64::MAX),
        Err(e) => i64::try_from(e.duration().as_nanos()).map_or(i64::MIN, |ns| -ns),
    }
}

fn from_ns(ns: i64) -> SystemTime {
    let magnitude = Duration::from_nanos(ns.unsigned_abs());
    if ns >= 0 {
        UNIX_EPOCH + magnitude
    } else {
        UNIX_EPOCH - magnitude
    }
}

fn now_secs() -> i64 {
    to_ns(SystemTime::now()) / 1_000_000_000
}

#[cfg(test)]
mod tests;
