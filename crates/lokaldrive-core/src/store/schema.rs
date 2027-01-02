//! The schema of the local state, and the steps that bring an old file to it.

use std::fs;
use std::fs::File;
use std::io;
use std::path::Path;
use std::path::PathBuf;

use lokaldrive_exit::OrError as _;
use rusqlite::Connection;

use super::failure::StateError;
use super::journal::Journal;
use super::tables::Tables;
use super::user_actions::UserActions;
use super::values::Inode;
use crate::holds::Holds;

/// SQL steps from the last schema with the table `nodes`. The local state of an item was on its row,
/// with the name and the folder of this device in place of those of Drive.
const FROM_NODES: &str = "
    -- An item moved here: the folder that it has on Drive is not known, so its state is to read again.
    INSERT INTO drive_entry (drive_file_id, drive_parent_id, name, mime_type, size, md5, version, modified_ns,
            shortcut_target, is_doubtful)
        SELECT file_id, CASE WHEN dirty_meta = 0 THEN parent_file_id END, name, mime_type,
            CASE WHEN kind = 1 AND dirty_content = 0 THEN size END, md5, version, modified_ns, shortcut_target,
            dirty_meta
        FROM nodes WHERE local_only = 0;
    -- A creation without an answer, that the change log showed.
    INSERT INTO drive_entry (drive_file_id, name, mime_type, version, modified_ns)
        SELECT file_id, name, mime_type, version, modified_ns FROM nodes
        WHERE local_only = 1 AND version IS NOT NULL AND trashed_from IS NULL AND file_id NOT LIKE 'local-%';
    -- The items that the copies of the desktop trash were.
    INSERT OR IGNORE INTO drive_entry (drive_file_id, drive_parent_id, name, mime_type, size, md5, version,
            modified_ns, shortcut_target, is_trashed)
        SELECT n.trashed_from,
            (SELECT COALESCE(p.trashed_from, p.file_id) FROM nodes p WHERE p.inode = n.parent_inode
                AND COALESCE(p.trashed_from, p.file_id) NOT LIKE 'local-%'),
            n.name, n.mime_type, CASE WHEN n.kind = 1 AND n.dirty_content = 0 THEN n.size END, n.md5,
            COALESCE(t.version, n.version), n.modified_ns, n.shortcut_target, t.version IS NOT NULL
        FROM nodes n LEFT JOIN tombstones t ON t.file_id = n.trashed_from
        WHERE n.trashed_from NOT LIKE 'local-%' ORDER BY n.inode;
    INSERT OR IGNORE INTO drive_entry (drive_file_id, name, mime_type, version, modified_ns, is_trashed)
        SELECT file_id, name, 'application/octet-stream', version, 0, version IS NOT NULL FROM tombstones;
    INSERT INTO drive_entry (drive_file_id, name, mime_type, modified_ns, is_doubtful)
        SELECT file_id, '', 'application/octet-stream', 0, 1 FROM doubts WHERE true
        ON CONFLICT (drive_file_id) DO UPDATE SET is_doubtful = 1;

    INSERT INTO local_entry (inode, parent_inode, drive_file_id, name, plain_name, kind, created_ns, modified_ns, pin)
        SELECT n.inode, p.inode, CASE WHEN n.local_only = 0 THEN n.file_id END,
            CASE WHEN p.inode IS NOT NULL THEN n.local_name END, n.base_name, n.kind, n.created_ns, n.modified_ns,
            NULLIF(n.pin, 0)
        FROM nodes n LEFT JOIN nodes p ON p.inode = n.parent_inode;
    -- An inode is never used again, also the one of a deleted item.
    UPDATE sqlite_sequence SET seq = MAX(seq, (SELECT old.seq FROM sqlite_sequence old WHERE old.name = 'nodes'))
        WHERE name = 'local_entry';

    INSERT INTO cache_entry (inode, drive_key, size, last_access, last_write, write_number)
        SELECT inode, CASE WHEN dirty_content = 1 THEN base_key ELSE cached_key END,
            CASE WHEN dirty_content = 1 THEN size ELSE COALESCE(cached_size, size) END,
            COALESCE(last_access, 0), last_write, write_number
        FROM nodes WHERE kind = 1 AND (dirty_content = 1 OR cached_key IS NOT NULL);

    INSERT INTO pending_change (action, inode, drive_name, reserved_drive_id, sent_md5, created_at)
        SELECT 'create', inode, name, CASE WHEN file_id NOT LIKE 'local-%' THEN file_id END, sent_md5,
            CAST(strftime('%s', 'now') AS INTEGER)
        FROM nodes WHERE local_only = 1 AND trashed_from IS NULL AND (ignored = 0 OR file_id NOT LIKE 'local-%')
        ORDER BY inode;
    INSERT INTO pending_change (action, inode, sent_md5, created_at)
        SELECT 'upload', inode, sent_md5, CAST(strftime('%s', 'now') AS INTEGER)
        FROM nodes WHERE local_only = 0 AND dirty_content = 1 AND kind = 1 ORDER BY inode;
    INSERT INTO pending_change (action, inode, drive_name, created_at)
        SELECT 'move', inode, name, CAST(strftime('%s', 'now') AS INTEGER)
        FROM nodes WHERE local_only = 0 AND dirty_meta = 1 ORDER BY inode;
    INSERT INTO pending_change (action, drive_file_id, created_at, is_confirmed)
        SELECT 'delete', file_id, deleted_at, confirmed FROM tombstones WHERE version IS NULL
        ORDER BY deleted_at, file_id;

    -- Two copies of one item: the first one stands for it, and the other ones are new items.
    INSERT INTO excluded_entry (inode, drive_file_id, has_local_work)
        SELECT n.inode, CASE WHEN n.inode = f.inode THEN n.trashed_from END,
            CASE WHEN n.trashed_from IS NULL THEN 0 WHEN n.inode = f.inode THEN n.dirty_content ELSE 1 END
        FROM nodes n LEFT JOIN (SELECT trashed_from, MIN(inode) AS inode FROM nodes
            WHERE trashed_from NOT LIKE 'local-%' GROUP BY trashed_from) f ON f.trashed_from = n.trashed_from
        WHERE n.ignored = 1;

    INSERT INTO sync_state (id, root_drive_id, changes_page_token, last_full_sync, sync_count)
        SELECT 1, file_id, (SELECT value FROM meta WHERE key = 'changes_page_token'),
            (SELECT CAST(value AS INTEGER) FROM meta WHERE key = 'last_full_sync'),
            COALESCE((SELECT CAST(value AS INTEGER) FROM meta WHERE key = 'syncs'), 0)
        FROM nodes WHERE inode = 1;

    DROP TABLE nodes;
    DROP TABLE tombstones;
    DROP TABLE doubts;
    DROP TABLE meta;";
/// The states to read again. A copy in the desktop trash says if its content is local work: for the
/// older copies, each content that is here counts as local work.
/// A file that left the trash kept its old item: it forgets it.
const SCHEMA_10: &str = "CREATE TABLE doubts (file_id TEXT PRIMARY KEY);
                 UPDATE nodes SET trashed_from = NULL WHERE ignored = 0;
                 UPDATE nodes SET base_key = cached_key
                     WHERE trashed_from IS NOT NULL AND cached_key IS NOT NULL;
                 UPDATE nodes SET dirty_content = 0
                     WHERE trashed_from IS NOT NULL AND cached_key IS NULL;";
/// One table for what Drive has, one for what the folder shows, and one for what is between them.
const SCHEMA_11: &str = "
    CREATE TABLE drive_entry (
        drive_file_id   TEXT PRIMARY KEY,
        drive_parent_id TEXT,
        name            TEXT NOT NULL,
        mime_type       TEXT NOT NULL,
        size            INTEGER,
        md5             TEXT,
        version         INTEGER,
        modified_ns     INTEGER NOT NULL,
        shortcut_target TEXT,
        is_trashed      INTEGER NOT NULL DEFAULT 0,
        is_doubtful     INTEGER NOT NULL DEFAULT 0
    ) STRICT;
    CREATE INDEX drive_entry_parent ON drive_entry(drive_parent_id);
    CREATE INDEX drive_entry_doubtful ON drive_entry(drive_file_id) WHERE is_doubtful = 1;
    CREATE TABLE local_entry (
        inode         INTEGER PRIMARY KEY AUTOINCREMENT,
        parent_inode  INTEGER REFERENCES local_entry,
        drive_file_id TEXT UNIQUE REFERENCES drive_entry,
        name          TEXT,
        plain_name    TEXT NOT NULL,
        kind          INTEGER NOT NULL,
        created_ns    INTEGER NOT NULL,
        modified_ns   INTEGER NOT NULL,
        pin           INTEGER
    ) STRICT;
    CREATE UNIQUE INDEX local_entry_name ON local_entry(parent_inode, name) WHERE parent_inode IS NOT NULL;
    CREATE INDEX local_entry_plain_name ON local_entry(parent_inode, plain_name);
    CREATE INDEX local_entry_pin ON local_entry(pin) WHERE pin IS NOT NULL;
    CREATE TABLE cache_entry (
        inode        INTEGER PRIMARY KEY REFERENCES local_entry ON DELETE CASCADE,
        drive_key    TEXT,
        size         INTEGER NOT NULL,
        last_access  INTEGER NOT NULL,
        last_write   INTEGER,
        write_number INTEGER NOT NULL DEFAULT 0
    ) STRICT;
    CREATE TABLE pending_change (
        id                INTEGER PRIMARY KEY AUTOINCREMENT,
        action            TEXT NOT NULL,
        inode             INTEGER REFERENCES local_entry ON DELETE CASCADE,
        drive_file_id     TEXT UNIQUE REFERENCES drive_entry,
        drive_name        TEXT,
        reserved_drive_id TEXT UNIQUE,
        sent_md5          TEXT,
        created_at        INTEGER NOT NULL,
        is_confirmed      INTEGER NOT NULL DEFAULT 0,
        attempts          INTEGER NOT NULL DEFAULT 0,
        error             TEXT,
        UNIQUE (inode, action),
        CHECK (CASE action
            WHEN 'create' THEN inode IS NOT NULL AND drive_file_id IS NULL AND drive_name IS NOT NULL
            WHEN 'move' THEN inode IS NOT NULL AND drive_file_id IS NULL AND drive_name IS NOT NULL
            WHEN 'upload' THEN inode IS NOT NULL AND drive_file_id IS NULL AND drive_name IS NULL
            WHEN 'delete' THEN inode IS NULL AND drive_file_id IS NOT NULL AND drive_name IS NULL
            ELSE 0 END)
    ) STRICT;
    CREATE TABLE excluded_entry (
        inode          INTEGER PRIMARY KEY REFERENCES local_entry ON DELETE CASCADE,
        drive_file_id  TEXT UNIQUE REFERENCES drive_entry,
        has_local_work INTEGER NOT NULL
    ) STRICT;
    CREATE TABLE sync_state (
        id                 INTEGER PRIMARY KEY CHECK (id = 1),
        root_drive_id      TEXT NOT NULL REFERENCES drive_entry,
        changes_page_token TEXT,
        last_full_sync     INTEGER,
        sync_count         INTEGER NOT NULL DEFAULT 0
    ) STRICT;";
/// The pins.
const SCHEMA_2: &str = "ALTER TABLE nodes ADD COLUMN pin INTEGER NOT NULL DEFAULT 0;
                 ALTER TABLE nodes ADD COLUMN pinned INTEGER NOT NULL DEFAULT 0;
                 CREATE INDEX nodes_pinned ON nodes(pinned) WHERE pinned = 1;
                ";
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
                ";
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
const SCHEMA_VERSION: i64 = 11;

/// Brings the tables from the version of the file to [`SCHEMA_VERSION`]. One transaction holds all
/// the steps: a crash leaves the old version, and the next start does them again.
pub(super) fn upgrade(
    conn: &mut Connection,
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
    if version > 0 {
        keep_copy(conn, version).or_error()?;
    }
    let tx = conn.transaction().or_error()?;
    if version > 0 {
        upgrade_nodes(&tx, version).or_error()?;
    }
    tx.execute_batch(SCHEMA_11).or_error()?;
    if version > 0 {
        tx.execute_batch(FROM_NODES).or_error()?;
    }
    if version < 4 {
        trash_excluded_folders(&Tables::new(
            &tx,
            &Holds::default(),
            journal,
        ))
        .or_error()?;
    }
    tx.pragma_update(None, "user_version", SCHEMA_VERSION).or_error()?;
    return tx.commit().map_err(Into::into);
}

/// The file before the upgrade: an older version of Lokal Drive cannot read the new one.
fn copy_path(
    path: &Path,
    version: i64,
) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(format!(".schema-{version}"));
    return PathBuf::from(name);
}

/// Copies the file before its upgrade. A store in memory has no file.
fn keep_copy(
    conn: &Connection,
    version: i64,
) -> Result<(), StateError> {
    let path = match conn.path().filter(|path| return !path.is_empty()) {
        None => return Ok(()),
        Some(path) => copy_path(Path::new(path), version),
    };
    // A copy that a crash left: SQLite does not write over a file.
    match fs::remove_file(&path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(StateError::Copy(error)),
        Ok(()) => {}
    }
    conn.execute(
        "VACUUM INTO ?1",
        [path.to_string_lossy()],
    )
    .or_error()?;
    return sync_file(&path).map_err(StateError::Copy);
}

fn sync_file(path: &Path) -> io::Result<()> {
    let file = File::open(path).or_error()?;
    return file.sync_all();
}

/// The step to the schema 4. The items inside excluded folders (the desktop trash, `.Trash-1000`)
/// waited to be sent to Drive: they now stay local, and those on Drive go to the Drive trash.
fn trash_excluded_folders(tables: &Tables<'_>) -> Result<(), StateError> {
    let inodes: Vec<Inode> = {
        let mut stmt = tables
            .conn
            .prepare(
                "SELECT l.inode FROM local_entry l JOIN excluded_entry x ON x.inode = l.parent_inode \
                 WHERE l.inode NOT IN (SELECT inode FROM excluded_entry) ORDER BY l.inode",
            )
            .or_error()?;
        let rows = stmt.query_map([], |row| return row.get(0)).or_error()?;
        rows.collect::<rusqlite::Result<_>>().or_error()?
    };
    for inode in inodes {
        UserActions::new(tables).leave_drive(inode).or_error()?;
    }
    return Ok(());
}

/// The steps of the table `nodes`, up to the schema 10.
fn upgrade_nodes(
    conn: &Connection,
    version: i64,
) -> Result<(), StateError> {
    // The step to 4 is at the end: it uses the tables of now.
    for (target, step) in [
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
            conn.execute_batch(step).or_error()?;
        }
    }
    return Ok(());
}

#[cfg(test)]
mod tests;
