use std::time::SystemTime;

use rusqlite::types::FromSql;

use super::*;
use crate::api::NodeKind;
use crate::naming::LocalName;
use crate::store::Store;
use crate::store::node::Node;
use crate::store::pending_change::ChangeTarget;
use crate::store::pending_change::Deletion;
use crate::store::values::Pin;
use crate::testing::file_id;
use crate::testing::md5_sum;
use crate::values::DriveName;

/// The rows that have only what each test needs: the other columns have their value of a new item.
const NEW_NODE: &str = "INSERT INTO nodes (inode, file_id, parent_file_id, parent_inode, name, local_name, \
     base_name, kind, mime_type, size, modified_ns, created_ns";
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
                CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);";

struct OldState {
    dir: tempfile::TempDir,
}

impl OldState {
    /// The file of the version `version`, with a root and the rows of `rows`.
    fn new(
        version: i64,
        rows: &str,
    ) -> Self {
        let state = Self {
            dir: tempfile::tempdir().unwrap(),
        };
        let conn = Connection::open(state.path()).unwrap();
        conn.execute_batch(SCHEMA_1).unwrap();
        for (step, sql) in [
            (2, SCHEMA_2),
            (3, SCHEMA_3),
            (5, SCHEMA_5),
            (6, SCHEMA_6),
            (7, SCHEMA_7),
            (8, SCHEMA_8),
            (9, SCHEMA_9),
            (10, SCHEMA_10),
        ] {
            if step <= version {
                conn.execute_batch(sql).unwrap();
            }
        }
        conn.execute_batch(&format!(
            "{NEW_NODE}) VALUES (1, 'root', NULL, NULL, '', NULL, '', 0, 'folder', 0, 0, 0);
             INSERT INTO meta VALUES ('changes_page_token', '7'), ('last_full_sync', '60'), ('syncs', '4');
             {rows}"
        ))
        .unwrap();
        conn.pragma_update(None, "user_version", version).unwrap();
        return state;
    }

    fn path(&self) -> PathBuf {
        return self.dir.path().join("state.db");
    }

    fn upgraded(&self) -> Store {
        return Store::open(&self.path()).unwrap();
    }
}

fn at(
    path: &[&str],
    store: &Store,
) -> Node {
    let names: Vec<LocalName> = path.iter().map(|name| return LocalName::new(*name)).collect();
    return store.resolve(&names).unwrap().unwrap();
}

/// One value of the file, for what no method of the store gives.
fn value_of<T>(
    sql: &str,
    store: &Store,
) -> T
where
    T: FromSql,
{
    return store.conn.query_row(sql, [], |row| return row.get(0)).unwrap();
}

#[test]
fn a_backup_copy_keeps_its_item_of_drive() {
    let state = OldState::new(
        10,
        &format!(
            "{NEW_NODE}, ignored, dirty_content, base_key, cached_key, cached_size) VALUES
             (2, 'a', 'root', 1, 'a.txt', 'a.txt~', 'a.txt~', 1, 'text', 2, 0, 0, 1, 1, 'v1', 'v1', 2);"
        ),
    );
    let mut store = state.upgraded();
    let backup = at(&["a.txt~"], &store);
    assert!(backup.is_excluded);
    assert_eq!(backup.file_id, Some(file_id("a")));
    assert_eq!(
        store.pending_stats().unwrap().uploads,
        0
    );
    let new = store
        .create_local(
            NodeKind::File,
            &LocalName::new("a.txt"),
            Inode::new(1),
        )
        .unwrap();
    assert_eq!(new.file_id, Some(file_id("a")));
}

#[test]
fn a_failed_upgrade_starts_again_from_the_old_version() {
    let state = OldState::new(3, "");
    let rename = |sql: &str| {
        Connection::open(state.path()).unwrap().execute_batch(sql).unwrap();
    };
    // The step to 8 fails without this table, after the step to 5 added its column.
    rename("ALTER TABLE tombstones RENAME TO hidden");
    assert!(Store::open(&state.path()).is_err());
    rename("ALTER TABLE hidden RENAME TO tombstones");
    assert!(state.upgraded().is_initialised().unwrap());
}

#[test]
fn an_inode_is_never_used_again_after_the_upgrade() {
    let state = OldState::new(
        10,
        &format!(
            "{NEW_NODE}) VALUES (9, 'a', 'root', 1, 'a', 'a', 'a', 1, 'text', 2, 0, 0);
             DELETE FROM nodes WHERE inode = 9;"
        ),
    );
    let mut store = state.upgraded();
    let new = store
        .create_local(
            NodeKind::File,
            &LocalName::new("new"),
            Inode::new(1),
        )
        .unwrap();
    assert_eq!(new.inode, Inode::new(10));
}

#[test]
fn the_contents_of_the_desktop_trash_of_version_9_are_local_work() {
    // Nothing says if they are: no content is lost when all of them are.
    let state = OldState::new(
        9,
        &format!(
            "{NEW_NODE}, ignored, local_only, dirty_content, trashed_from, cached_key, cached_size) VALUES
             (2, 'local-1', 'root', 1, '.Trash-1000', '.Trash-1000', '.Trash-1000', 0, 'folder', 0, 0, 0, 1, 1, 0,
                 NULL, NULL, NULL),
             (3, 'local-2', 'local-1', 2, 'here', 'here', 'here', 1, 'text', 3, 0, 0, 1, 1, 1, 'here', 'v1', 3),
             (4, 'local-3', 'local-1', 2, 'away', 'away', 'away', 1, 'text', 3, 0, 0, 1, 1, 1, 'away', NULL, NULL);"
        ),
    );
    let store = state.upgraded();
    let here = at(&[".Trash-1000", "here"], &store);
    assert!(here.edits.is_edited);
    assert!(here.drive_key.is_some());
    assert_eq!(here.trashed_id, Some(file_id("here")));
    let away = at(&[".Trash-1000", "away"], &store);
    assert!(!away.edits.is_edited);
}

#[test]
fn the_desktop_trash_of_version_3_goes_to_the_drive_trash() {
    // Version 3 recorded the folders in the trash, and the moved file, as waiting for Drive.
    let state = OldState::new(
        3,
        &format!(
            "{NEW_NODE}, ignored, local_only, dirty_meta) VALUES
             (2, 'local-1', 'root', 1, '.Trash-1000', '.Trash-1000', '.Trash-1000', 0, 'folder', 0, 0, 0, 1, 1, 0),
             (3, 'local-2', 'local-1', 2, 'files', 'files', 'files', 0, 'folder', 0, 0, 0, 0, 1, 0),
             (4, 'apk', 'local-2', 3, 'app.apk', 'app.apk', 'app.apk', 1, 'binary', 3, 0, 0, 0, 0, 1);"
        ),
    );
    let store = state.upgraded();
    let deletions = store.deletions().unwrap();
    assert_eq!(
        deletions,
        [Deletion {
            file_id: file_id("apk"),
            id: deletions[0].id,
            is_confirmed: false,
            is_ready: true,
            name: DriveName::new("app.apk"),
        }]
    );
    let apk = at(
        &[".Trash-1000", "files", "app.apk"],
        &store,
    );
    assert!(apk.is_excluded, "kept here, never sent");
    assert_eq!(apk.trashed_id, Some(file_id("apk")));
    let waiting = store.pending_stats().unwrap();
    assert_eq!(
        (waiting.folders, waiting.renames),
        (0, 0)
    );
}

#[test]
fn the_file_before_the_upgrade_stays_next_to_the_new_one() {
    let state = OldState::new(10, "");
    // What a crash during the last copy left.
    fs::write(
        copy_path(&state.path(), 10),
        b"half a copy",
    )
    .unwrap();
    drop(state.upgraded());
    let copy = Connection::open(copy_path(&state.path(), 10)).unwrap();
    let version: i64 = copy
        .pragma_query_value(None, "user_version", |row| {
            return row.get(0);
        })
        .unwrap();
    let nodes: i64 = copy
        .query_row(
            "SELECT COUNT(*) FROM nodes",
            [],
            |row| return row.get(0),
        )
        .unwrap();
    assert_eq!((version, nodes), (10, 1));
}

#[test]
fn the_state_of_the_account_goes_through_the_upgrade() {
    let store = OldState::new(10, "").upgraded();
    assert_eq!(
        store.root_file_id().unwrap(),
        Some(file_id("root"))
    );
    assert_eq!(
        store.change_token().unwrap().unwrap().as_str(),
        "7"
    );
    assert!(store.last_full_sync().unwrap().is_some());
    assert_eq!(store.sync_count().unwrap(), 4);
}

#[test]
fn the_states_in_doubt_and_the_sent_deletions_go_through_the_upgrade() {
    let state = OldState::new(
        10,
        &format!(
            "{NEW_NODE}) VALUES (2, 'a', 'root', 1, 'a', 'a', 'a', 1, 'text', 2, 0, 0);
             INSERT INTO doubts VALUES ('a'), ('unknown');
             INSERT INTO tombstones (file_id, name, deleted_at, confirmed, version) VALUES
                 ('sent', 'sent', 5, 0, 12), ('later', 'later', 7, 0, NULL), ('first', 'first', 6, 1, NULL);"
        ),
    );
    let store = state.upgraded();
    let mut doubts = store.doubts().unwrap();
    doubts.sort();
    assert_eq!(
        doubts,
        [file_id("a"), file_id("unknown")]
    );
    let waiting: Vec<_> = store
        .deletions()
        .unwrap()
        .into_iter()
        .map(|deletion| {
            return (deletion.file_id, deletion.is_confirmed);
        })
        .collect();
    assert_eq!(
        waiting,
        [
            (file_id("first"), true),
            (file_id("later"), false)
        ]
    );
    let version: i64 = value_of(
        "SELECT version FROM drive_entry WHERE drive_file_id = 'sent' AND is_trashed = 1",
        &store,
    );
    assert_eq!(
        version, 12,
        "an older state does not bring it back"
    );
}

#[test]
fn the_waiting_changes_go_through_the_upgrade() {
    let md5 = md5_sum(b"sent");
    let state = OldState::new(
        10,
        &format!(
            "{NEW_NODE}, local_only, dirty_content, dirty_meta, base_key, sent_md5, pin, last_write, write_number)
             VALUES
             (2, 'docs', 'root', 1, 'Docs', 'Docs', 'Docs', 0, 'folder', 0, 0, 0, 0, 0, 1, NULL, NULL, 1, NULL, 0),
             (3, 'local-1', 'docs', 2, 'new', 'new', 'new', 0, 'folder', 0, 0, 0, 1, 0, 0, NULL, NULL, 0, NULL, 0),
             (4, 'reserved', 'local-1', 3, 'n.txt', 'n.txt', 'n.txt', 1, 'text', 5, 0, 0, 1, 1, 0, NULL, '{md5}',
                 0, 1000, 2),
             (5, 'e', 'docs', 2, 'e.txt', 'e.txt', 'e.txt', 1, 'text', 6, 0, 0, 0, 1, 0, 'v1', NULL, 2, 1000, 1);"
        ),
    );
    let store = state.upgraded();
    let docs = at(&["Docs"], &store);
    assert!(docs.edits.is_moved);
    assert_eq!(docs.pin, Pin::Pinned);
    assert_eq!(
        store.doubts().unwrap(),
        [file_id("docs")],
        "its folder on Drive is not known"
    );
    let queue = store.ready_changes(SystemTime::now()).unwrap();
    assert_eq!(
        queue[0].target,
        ChangeTarget::Local(Inode::new(3)),
        "its folder is on Drive"
    );
    let new = at(&["Docs", "new", "n.txt"], &store);
    assert!(new.edits.is_new && new.pinned);
    assert_eq!((new.file_id, new.size), (None, 5));
    let reserved: String = value_of(
        "SELECT reserved_drive_id || ' ' || sent_md5 FROM pending_change WHERE inode = 4",
        &store,
    );
    assert_eq!(reserved, format!("reserved {md5}"));
    let edited = at(&["Docs", "e.txt"], &store);
    assert!(edited.edits.is_edited && !edited.pinned);
    assert!(edited.drive_key.is_some());
    let waiting = store.pending_stats().unwrap();
    assert_eq!(
        (
            waiting.folders,
            waiting.uploads,
            waiting.upload_bytes,
            waiting.renames
        ),
        (1, 2, 11, 1)
    );
}
