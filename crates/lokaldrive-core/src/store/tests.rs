use std::collections::BTreeMap;
use std::collections::HashSet;
use std::env;
use std::fs;
use std::iter;
use std::slice;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use futures_util::FutureExt as _;
use proptest::prelude::*;

use super::*;
use crate::naming::derives_from;
use crate::testing::ROOT;
use crate::testing::ROOT_ID;
use crate::testing::file_id;
use crate::testing::item;
use crate::testing::local_names;
use crate::testing::md5_sum;

// Names and folders of the property tests of the naming rules.
const FOLDERS: usize = 3; // root + 2 fixed folders
const NAMES: &[&str] = &[
    "a.txt",
    "a (2).txt",
    "a (3).txt",
    "a.TXT",
    "b",
    "b (2)",
    ".x",
    "a/b",
];

const PDF: &str = "application/pdf";

#[derive(Debug, Clone)]
enum Op {
    Create { name: usize, parent: usize },
    Delete { target: usize },
    Move { parent: usize, target: usize },
    Rename { name: usize, target: usize },
}

#[derive(Debug, Clone)]
enum PinOp {
    Create { is_folder: bool, parent: usize },
    Delete { target: usize },
    Move { parent: usize, target: usize },
    Pin { pin: u8, target: usize },
}

/// The folders of the desktop trash.
struct DesktopTrash {
    files: Inode,
    info: Inode,
}

struct ModelItem {
    created: u64,
    id: FileId,
    name: usize,
    parent: usize,
}

struct PinItem {
    id: FileId,
    is_folder: bool,
    parent: FileId,
}

/// The names and the folder of an attached node.
#[derive(Clone, Debug, PartialEq)]
struct Placed {
    base: LocalName,
    local: LocalName,
    parent: Inode,
}

#[test]
fn a_bad_item_does_not_stop_the_other_changes() {
    // A size that SQLite cannot hold (more than i64::MAX) makes this item fail. The change log
    // gives the same batch again until it applies: one bad item must not stop the others.
    let mut store = loaded(vec![]);
    let bad = RemoteItem {
        size: Some(u64::MAX),
        ..file("bad", "bad.pdf", ROOT, 1)
    };
    store
        .apply_changes(
            &[
                RemoteChange::Changed(bad),
                RemoteChange::Changed(file("good", "good.pdf", ROOT, 2)),
            ],
            &PageToken::at(1_u8),
        )
        .unwrap();
    assert!(store.get_by_file_id(&file_id("good")).unwrap().is_some());
    assert!(store.get_by_file_id(&file_id("bad")).unwrap().is_none());
    assert_eq!(
        store.change_token().unwrap(),
        Some(PageToken::at(1_u8))
    );
}

#[test]
fn a_database_error_gives_the_sqlite_code() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.db");
    fs::write(
        &path,
        "not a database, only text".repeat(100),
    )
    .unwrap();
    let shown = Store::open(&path).err().unwrap().to_string();
    assert_eq!(
        shown,
        "database error: file is not a database (SQLite code 26)"
    );
}

#[test]
fn a_failed_upgrade_starts_again_from_the_old_version() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.db");
    write_version_3(&path);
    let rename = |sql: &str| Connection::open(&path).unwrap().execute_batch(sql).unwrap();
    // The step to 4 fails without this table, after the step to 5 added its column.
    rename("ALTER TABLE tombstones RENAME TO hidden");
    assert!(Store::open(&path).is_err());
    rename("ALTER TABLE hidden RENAME TO tombstones");
    let store = Store::open(&path).unwrap();
    assert_eq!(store.tombstones().unwrap().len(), 1);
}

#[test]
fn a_folder_moved_into_its_own_subfolder_makes_no_loop() {
    // Drive lists each item once, at its last change: A (in B) comes, then B (at the top).
    // A loop in the tree would make the recursive queries run for ever, under the store lock.
    let mut store = loaded(vec![
        folder("a", "A", ROOT, 1),
        folder("b", "B", "a", 2),
    ]);
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        store
            .apply_changes(
                &[
                    RemoteChange::Changed(folder("a", "A", "b", 3)),
                    RemoteChange::Changed(folder("b", "B2", ROOT, 4)),
                ],
                &PageToken::at(1_u8),
            )
            .unwrap();
        let node_a = store.get_by_file_id(&file_id("a")).unwrap().unwrap();
        let node_b = store.get_by_file_id(&file_id("b")).unwrap().unwrap();
        sender
            .send((
                node_a.parent_inode,
                node_b.parent_inode,
                node_b.inode,
                store.subtree(node_b.inode).unwrap(),
            ))
            .unwrap();
    });
    let (a_parent, b_parent, inode_b, subtree) = receiver
        .recv_timeout(Duration::from_secs(5))
        .expect("the changes never ended: a loop in the tree");
    assert_eq!(b_parent, Some(ROOT_INODE));
    assert_eq!(
        a_parent,
        Some(inode_b),
        "A ends in B, as on Drive"
    );
    assert_eq!(subtree.len(), 2);
}

/// A whole folder in the desktop trash: restored on Drive, it comes back with what it held,
/// even when Drive reports the folder only. What was made inside the trash goes.
#[test]
fn a_folder_restored_on_drive_comes_back_with_its_content() {
    let mut store = loaded(vec![
        folder("projet", "Projet", ROOT, 1),
        folder("sub", "Sub", "projet", 2),
        file("x", "x.pdf", "sub", 3),
    ]);
    let files = desktop_trash(&mut store).files;
    let projet = node("projet", &store).inode;
    store.rename_local(projet, &LocalName::new("Projet"), files).unwrap();
    let sub = store
        .resolve(&[
            LocalName::new(".Trash-1000"),
            LocalName::new("files"),
            LocalName::new("Projet"),
            LocalName::new("Sub"),
        ])
        .unwrap()
        .unwrap();
    store
        .create_local(
            NodeKind::File,
            &LocalName::new("made-in-trash.txt"),
            sub.inode,
        )
        .unwrap();
    store
        .finish_deletion(
            &file_id("projet"),
            Some(DriveVersion::new(1)),
        )
        .unwrap();

    restore(
        folder("projet", "Projet", ROOT, 4),
        &mut store,
    );

    assert_eq!(
        listing(files, &store),
        Vec::<String>::new()
    );
    assert_eq!(
        listing(ROOT_INODE, &store),
        [".Trash-1000", "Projet"]
    );
    assert_eq!(node("projet", &store).inode, projet);
    let sub_back = node("sub", &store);
    assert_eq!(
        listing(sub_back.inode, &store),
        ["x.pdf"]
    );
    let x = node("x", &store);
    assert_eq!(x.parent_inode, Some(sub.inode));
    assert!(!x.ignored && !x.edits.local_only);
    assert_eq!(
        store.pending_stats().unwrap().uploads,
        0,
        "nothing to send back"
    );
}

#[test]
fn a_new_duplicate_gets_the_suffix_and_the_existing_file_keeps_its_name() {
    let mut store = loaded(vec![file("a", "rapport.pdf", ROOT, 1)]);
    // Even an *older* newcomer does not take the name of a file already exposed.
    change(
        RemoteChange::Changed(file("z", "rapport.pdf", ROOT, 0)),
        &mut store,
    );
    assert_eq!(
        local_name("a", &store).unwrap(),
        "rapport.pdf"
    );
    assert_eq!(
        local_name("z", &store).unwrap(),
        "rapport (2).pdf"
    );
}

#[test]
fn a_subtree_holds_a_folder_and_all_its_content() {
    let store = pinned_tree();
    let inode = |id| return node(id, &store).inode;
    let mut subtree = store.subtree(inode("docs")).unwrap();
    subtree.sort_unstable();
    let mut expected = vec![
        inode("docs"),
        inode("sub"),
        inode("deep"),
        inode("top"),
    ];
    expected.sort_unstable();
    assert_eq!(subtree, expected);
    assert_eq!(
        store.subtree(inode("top")).unwrap(),
        [inode("top")]
    );
}

#[test]
fn a_sync_writes_the_log_and_leaves_the_fast_mode() {
    let store = loaded(vec![]);
    store.sync().unwrap();
    store.sync().unwrap();
    let mode: i64 = store
        .conn
        .pragma_query_value(None, "synchronous", |row| {
            return row.get(0);
        })
        .unwrap();
    assert_eq!(mode, 1, "NORMAL");
    let count = store.sync_count().unwrap();
    assert_eq!(
        count.as_deref(),
        Some("2"),
        "each sync has a change to commit"
    );
}

#[test]
fn a_trashed_folder_takes_its_subtree_and_restoring_brings_it_back() {
    let mut store = loaded(vec![
        folder("f", "Docs", ROOT, 1),
        folder("sub", "Sub", "f", 2),
        file("deep", "deep.pdf", "sub", 3),
    ]);
    let mut trashed = folder("f", "Docs", ROOT, 1);
    trashed.trashed = true;
    change(
        RemoteChange::Changed(trashed),
        &mut store,
    );
    assert_eq!(
        listing(ROOT_INODE, &store),
        Vec::<String>::new()
    );
    assert!(store.get_by_file_id(&file_id("f")).unwrap().is_none());

    change(
        RemoteChange::Changed(folder("f", "Docs", ROOT, 1)),
        &mut store,
    );
    let folder_f = store.get_by_file_id(&file_id("f")).unwrap().unwrap().inode;
    assert_eq!(listing(folder_f, &store), ["Sub"]);
    let sub = store.get_by_file_id(&file_id("sub")).unwrap().unwrap().inode;
    assert_eq!(listing(sub, &store), ["deep.pdf"]);
}

/// "Move to Trash" in Nautilus or Nemo, then a restore from the Drive trash.
/// The item leaves the desktop trash, with its `.trashinfo` note.
#[test]
fn an_item_restored_on_drive_leaves_the_desktop_trash() {
    let mut store = loaded(vec![
        folder("docs", "Documents", ROOT, 1),
        file("apk", "app.apk", "docs", 2),
        file("other", "other.pdf", "docs", 3),
    ]);
    let DesktopTrash { files, info } = desktop_trash(&mut store);
    let docs = node("docs", &store).inode;
    let apk = node("apk", &store).inode;
    for (id, name) in [
        ("apk", "app.apk"),
        ("other", "other.pdf"),
    ] {
        let inode = node(id, &store).inode;
        store.rename_local(inode, &LocalName::new(name), files).unwrap();
        store
            .create_local(
                NodeKind::File,
                &LocalName::new(format!("{name}.trashinfo")),
                info,
            )
            .unwrap();
    }
    // The uploader moved both to the Drive trash; then app.apk is restored there.
    store
        .finish_deletion(
            &file_id("apk"),
            Some(DriveVersion::new(1)),
        )
        .unwrap();
    store
        .finish_deletion(
            &file_id("other"),
            Some(DriveVersion::new(1)),
        )
        .unwrap();
    let outcome = restore(
        file("apk", "app.apk", "docs", 4),
        &mut store,
    );

    assert_eq!(listing(docs, &store), ["app.apk"]);
    assert_eq!(listing(files, &store), ["other.pdf"]);
    assert_eq!(
        listing(info, &store),
        ["other.pdf.trashinfo"]
    );
    let back = node("apk", &store);
    assert_eq!(
        back.inode, apk,
        "the same file, with its cached content"
    );
    assert!(!back.ignored && !back.edits.local_only && !back.edits.dirty_content);
    assert_eq!(store.tombstones().unwrap(), []);
    for (parent, name) in [
        (files, "app.apk"),
        (info, "app.apk.trashinfo"),
    ] {
        assert!(
            outcome.invalidations.contains(&Invalidation::Entry {
                name: LocalName::new(name.to_owned()),
                parent,
            })
        );
    }
}

fn attached(store: &Store) -> usize {
    return usize::try_from(store.attached_count().unwrap()).unwrap();
}

#[test]
fn cache_accounting() {
    let mut store = loaded(vec![
        file("a", "a.pdf", ROOT, 1),
        file("b", "b.pdf", ROOT, 2),
    ]);
    let mut a_item = file("a", "a.pdf", ROOT, 1);
    a_item.md5 = Some(md5_sum(b"m1"));
    change(
        RemoteChange::Changed(a_item.clone()),
        &mut store,
    );
    let node_a = store.get_by_file_id(&file_id("a")).unwrap().unwrap();
    let node_b = store.get_by_file_id(&file_id("b")).unwrap().unwrap();

    let key = ContentKey::of(a_item.md5, None).unwrap();
    store.set_cached(node_a.inode, &key, 100).unwrap();
    store
        .set_cached(
            node_b.inode,
            &node_b.content_key().unwrap(),
            50,
        )
        .unwrap();
    assert!(store.get(node_a.inode).unwrap().unwrap().is_cached());
    assert_eq!(store.cache_usage().unwrap(), 150);
    assert_eq!(store.cached_lru().unwrap().len(), 2);

    a_item.md5 = Some(md5_sum(b"m2"));
    change(
        RemoteChange::Changed(a_item),
        &mut store,
    );
    assert!(
        !store.get(node_a.inode).unwrap().unwrap().is_cached(),
        "stale after a remote edit"
    );

    store.clear_cached(node_a.inode).unwrap();
    assert_eq!(store.cache_usage().unwrap(), 50);
    let outcome = change(
        RemoteChange::Removed { file_id: file_id("b") },
        &mut store,
    );
    assert_eq!(outcome.dropped_blobs, [node_b.inode]);
}

fn change(
    change: RemoteChange,
    store: &mut Store,
) -> ApplyOutcome {
    return store.apply_changes(&[change], &PageToken::at(1_u8)).unwrap();
}

fn check_invariants(
    before: &BTreeMap<Inode, Placed>,
    model: &[ModelItem],
    store: &Store,
    touched: Option<&FileId>,
) -> Result<(), TestCaseError> {
    let after = snapshot(store);
    let touched_inode = touched
        .and_then(|id| return known(id.as_str(), store))
        .map(|n| return n.inode);

    // Unique names per directory.
    let mut seen = HashSet::new();
    for node in after.values() {
        prop_assert!(
            seen.insert((node.parent, node.local.clone())),
            "duplicate {:?}",
            node.local
        );
    }

    // The visible tree is exactly the model, with Drive names untouched.
    prop_assert_eq!(
        after.len().saturating_add(1),
        model.len().saturating_add(FOLDERS)
    );
    for expected in model {
        let found = known(expected.id.as_str(), store);
        prop_assert!(
            found.is_some(),
            "missing {}",
            expected.id
        );
        let item = node(expected.id.as_str(), store);
        prop_assert_eq!(item.name.as_str(), NAMES[expected.name]);
        let parent = node(
            folder_id(expected.parent).as_str(),
            store,
        );
        prop_assert_eq!(item.parent_inode, Some(parent.inode));
    }

    for (inode, placed) in &after {
        let Placed { base, local, parent } = placed;
        // A local name is the item's own base name or one of its suffixed variants.
        prop_assert!(
            derives_from(base, local),
            "{local:?} does not derive from {base:?}"
        );
        // A disambiguated name is never the genuine name of a sibling.
        if local != base {
            let clash = after.iter().any(|(i, sibling)| {
                return i != inode && sibling.parent == *parent && sibling.base == *local;
            });
            prop_assert!(
                !clash,
                "{local:?} is a sibling's genuine name"
            );
        }
    }

    // A created, renamed or moved item gets its genuine name unless a true duplicate already
    // holds it. (Re-applying the same name and parent is a no-op that keeps the name stable.)
    match touched_inode.and_then(|inode| return after.get_key_value(&inode)) {
        Some((inode, Placed { base, local, parent }))
            if local != base
                && before.get(inode).is_none_or(|old| {
                    return old.parent != *parent || old.base != *base;
                }) =>
        {
            let holder = after
                .values()
                .find(|other| {
                    return other.parent == *parent && other.local == *base;
                })
                .map(|other| return other.base.clone());
            prop_assert_eq!(holder.as_ref(), Some(base));
        }
        None | Some(_) => {}
    }

    // Stability: untouched nodes keep their name, unless displaced by the genuine owner.
    for (inode, old) in before {
        if Some(*inode) == touched_inode {
            continue;
        }
        let new = match after.get(inode) {
            // Deleted.
            None => continue,
            Some(new) => new,
        };
        prop_assert_eq!(old.parent, new.parent);
        if old.local != new.local {
            let owner = touched_inode.and_then(|mover| return after.get(&mover));
            let genuine_owner = Placed {
                base: old.local.clone(),
                local: old.local.clone(),
                parent: old.parent,
            };
            prop_assert!(
                owner == Some(&genuine_owner),
                "{:?} renamed to {:?} without being displaced",
                old.local,
                new.local
            );
        }
    }
    return Ok(());
}

/// Every visible node's effective pin must equal the one recomputed from its ancestors, and
/// nothing invisible may be pinned.
fn check_pins(
    ids: &[String],
    store: &Store,
) -> Result<(), TestCaseError> {
    let root = node(ROOT, store);
    let mut queue = vec![(root.inode, root.pin == Pin::Pinned)];
    prop_assert_eq!(root.pinned, root.pin == Pin::Pinned);
    let mut visited = HashSet::new();
    while let Some((dir, dir_pinned)) = queue.pop() {
        for child in children(dir, store) {
            visited.insert(child.inode);
            let expected = match child.pin {
                Pin::Inherit => dir_pinned,
                Pin::OnlineOnly => false,
                Pin::Pinned => true,
            };
            prop_assert_eq!(child.pinned, expected, "{}", child.name);
            if child.kind == NodeKind::Directory {
                queue.push((child.inode, expected));
            }
        }
    }
    prop_assert_eq!(visited.len(), attached(store));
    for id in ids {
        match known(id, store) {
            Some(n) if !visited.contains(&n.inode) => {
                prop_assert!(
                    !n.pinned,
                    "invisible {} is pinned",
                    n.name
                );
            }
            None | Some(_) => {}
        }
    }
    return Ok(());
}

fn children(
    parent: Inode,
    store: &Store,
) -> Vec<Node> {
    return store.children(parent).unwrap();
}

#[test]
fn children_arriving_before_their_parent_are_adopted() {
    let mut store = loaded(vec![]);
    change(
        RemoteChange::Changed(file("child", "c.pdf", "later", 2)),
        &mut store,
    );
    assert_eq!(
        local_name("child", &store),
        None,
        "detached until the parent is known"
    );
    change(
        RemoteChange::Changed(folder("later", "New", ROOT, 1)),
        &mut store,
    );
    let parent = store.get_by_file_id(&file_id("later")).unwrap().unwrap().inode;
    assert_eq!(listing(parent, &store), ["c.pdf"]);
}

#[test]
fn deleting_the_original_keeps_duplicate_names_stable() {
    let mut store = loaded(vec![
        file("a", "rapport.pdf", ROOT, 1),
        file("b", "rapport.pdf", ROOT, 2),
    ]);
    change(
        RemoteChange::Removed { file_id: file_id("a") },
        &mut store,
    );
    assert_eq!(
        local_name("b", &store).unwrap(),
        "rapport (2).pdf"
    );
    assert_eq!(
        listing(ROOT_INODE, &store),
        ["rapport (2).pdf"]
    );
}

/// The desktop trash of the mount: `.Trash-1000/files` and `.Trash-1000/info`.
fn desktop_trash(store: &mut Store) -> DesktopTrash {
    let trash = store
        .create_local(
            NodeKind::Directory,
            &LocalName::new(".Trash-1000"),
            ROOT_INODE,
        )
        .unwrap();
    let files = store
        .create_local(
            NodeKind::Directory,
            &LocalName::new("files"),
            trash.inode,
        )
        .unwrap();
    let info = store
        .create_local(
            NodeKind::Directory,
            &LocalName::new("info"),
            trash.inode,
        )
        .unwrap();
    return DesktopTrash {
        files: files.inode,
        info: info.inode,
    };
}

#[test]
fn each_remote_change_is_in_the_journal() {
    let mut store = loaded(vec![file("f", "f.pdf", ROOT, 1)]);
    store.notify_changes(Arc::new(Notify::new()));
    store.take_changed();

    store
        .apply_changes(
            &[RemoteChange::Changed(file(
                "r",
                "r.pdf",
                ROOT,
                6,
            ))],
            &PageToken::at(1_u8),
        )
        .unwrap();
    let file_r = node("r", &store).inode;
    assert_eq!(store.take_changed(), [file_r]);
    store
        .apply_remote(&[RemoteChange::Removed { file_id: file_id("r") }])
        .unwrap();
    assert_eq!(store.take_changed(), [file_r]);
    store.finish_resync(&PageToken::at(2_u8), &[]).unwrap();
    assert_eq!(
        store.take_changed(),
        Vec::<Inode>::new(),
        "no difference, no write"
    );
}

/// The signals of the daemon come from the journal: each write to the nodes must be in it.
#[test]
fn each_write_has_its_own_number_also_at_the_same_time() {
    let mut store = loaded(vec![file("a", "a.txt", ROOT, 1)]);
    let target = store.get_by_file_id(&file_id("a")).unwrap().unwrap().inode;
    let source = store
        .create_local(
            NodeKind::File,
            &LocalName::new("a.tmp"),
            ROOT_INODE,
        )
        .unwrap()
        .inode;
    let now = SystemTime::now();
    let mut numbers = vec![store.write_number(source).unwrap()];
    for size in [1, 2] {
        store.local_write(source, now, size).unwrap();
        numbers.push(store.write_number(source).unwrap());
    }
    store.replace_content(source, target).unwrap();
    numbers.push(store.write_number(source).unwrap());
    assert_eq!(
        numbers,
        [0, 1, 2, 3].map(|n| return Some(WriteNumber(n)))
    );
    assert_eq!(
        store.write_number(target).unwrap(),
        None
    );
}

#[test]
fn each_write_to_the_nodes_is_in_the_journal() {
    let mut store = loaded(vec![
        folder("d", "D", ROOT, 1),
        file("f", "f.pdf", "d", 2),
        file("g", "g.pdf", ROOT, 3),
    ]);
    let changed = Arc::new(Notify::new());
    store.notify_changes(Arc::clone(&changed));
    store.take_changed();
    let inode = |id: &str, owner: &Store| return node(id, owner).inode;
    let (folder_d, file_f, file_g) = (
        inode("d", &store),
        inode("f", &store),
        inode("g", &store),
    );

    store.set_pin(folder_d, Pin::Pinned).unwrap();
    assert_eq!(
        store.take_changed(),
        [folder_d, file_f],
        "the folder and what it holds"
    );
    assert!(
        changed.notified().now_or_never().is_some(),
        "a write wakes the reader"
    );
    let key = ContentKey::of(None, Some(DriveVersion::new(2))).unwrap();
    store.set_cached(file_f, &key, 10).unwrap();
    assert_eq!(store.take_changed(), [file_f]);
    store.touch(file_f).unwrap();
    assert_eq!(
        store.take_changed(),
        [],
        "an access changes nothing that a client shows"
    );
    store.clear_cached(file_f).unwrap();
    assert_eq!(store.take_changed(), [file_f]);
    store.set_modified(file_f, SystemTime::now()).unwrap();
    assert_eq!(store.take_changed(), [file_f]);
    store.local_write(file_f, SystemTime::now(), 4).unwrap();
    assert_eq!(store.take_changed(), [file_f]);
    store
        .finish_upload(
            file_f,
            &file("f", "f.pdf", "d", 4),
            None,
            None,
        )
        .unwrap();
    assert_eq!(store.take_changed(), [file_f]);
    store
        .rename_local(
            file_g,
            &LocalName::new("h.pdf"),
            folder_d,
        )
        .unwrap();
    assert!(store.take_changed().contains(&file_g));
    store.finish_rename(file_g, &file("g", "h.pdf", "d", 5)).unwrap();
    assert_eq!(store.take_changed(), [file_g]);

    let new = store
        .create_local(
            NodeKind::File,
            &LocalName::new("new.txt"),
            ROOT_INODE,
        )
        .unwrap()
        .inode;
    assert_eq!(store.take_changed(), [new]);
    store.replace_content(new, file_g).unwrap();
    assert_eq!(
        store.take_changed(),
        [file_g, new],
        "the target goes, the source takes its place"
    );
    store
        .split_conflict(
            &LocalName::new("f (conflict).pdf"),
            file_f,
        )
        .unwrap();
    assert!(store.take_changed().contains(&file_f));
    store.delete_local(new).unwrap();
    assert_eq!(store.take_changed(), [new]);
}

proptest! {
    #[test]
    fn effective_pins_follow_the_tree(ops in prop::collection::vec(pin_op(), 1..40)) {
        let mut store = loaded(vec![]);
        let mut items: Vec<PinItem> = Vec::new();
        let folders = |known_items: &[PinItem]| -> Vec<String> {
            return iter::once(ROOT.to_owned())
                .chain(known_items.iter().filter(|i| return i.is_folder).map(|i| return i.id.as_str().to_owned()))
                .collect()
        };
        for (seq, op) in (1_u64..).zip(ops) {
            let candidates = folders(&items);
            let change = match op {
                PinOp::Create { is_folder, parent } => {
                    let parent = candidates[slot(candidates.len(), parent)].clone();
                    let id = format!("n{seq}");
                    items.push(PinItem { id: file_id(&id), is_folder, parent: file_id(&parent) });
                    let mime = mime_of(is_folder);
                    Some(RemoteChange::Changed(item(&id, mime.as_str(), &id, &parent, seq)))
                }
                _ if items.is_empty() => None,
                PinOp::Move { parent, target } => {
                    let index = slot(items.len(), target);
                    let parent = candidates[slot(candidates.len(), parent)].clone();
                    // Drive forbids cycles: never move a folder into itself or its subtree.
                    let mut ancestor = Some(file_id(&parent));
                    let mut cycle = false;
                    while let Some(current) = ancestor {
                        if current == items[index].id { cycle = true; break; }
                        ancestor = items.iter().find(|i| return i.id == current).map(|i| return i.parent.clone());
                    }
                    (!cycle).then(|| {
                        items[index].parent = file_id(&parent);
                        let moved = &items[index];
                        let mime = mime_of(moved.is_folder);
                        return RemoteChange::Changed(item(moved.id.as_str(), mime.as_str(), moved.id.as_str(), &parent, seq))
                    })
                }
                PinOp::Pin { pin, target } => {
                    let id = &items[slot(items.len(), target)].id;
                    let pin = [Pin::Inherit, Pin::Pinned, Pin::OnlineOnly][usize::from(pin)];
                    match store.get_by_file_id(id).unwrap() {
                        None => {}
                        Some(n) => {
                            let visible = store.path_of(n.inode).unwrap().is_some();
                            let result = store.set_pin(n.inode, pin);
                            prop_assert_eq!(result.is_ok(), visible, "only visible items can be pinned");
                        }
                    }
                    None
                }
                PinOp::Delete { target } => {
                    let removed = items.remove(slot(items.len(), target));
                    Some(RemoteChange::Removed { file_id: removed.id })
                }
            };
            match change {
                None => {}
                Some(change) => {
                    store.apply_changes(&[change], &PageToken::at(seq)).unwrap();
                }
            }
            let ids: Vec<String> = (1..=seq).map(|i| format!("n{i}")).collect();
            check_pins(&ids, &store).or_error()?;
        }
    }
}

fn file(
    id_text: &str,
    name: &str,
    parent: &str,
    seq: u64,
) -> RemoteItem {
    return item(id_text, PDF, name, parent, seq);
}

fn folder(
    id_text: &str,
    name: &str,
    parent: &str,
    seq: u64,
) -> RemoteItem {
    return item(
        id_text,
        MimeType::FOLDER.as_str(),
        name,
        parent,
        seq,
    );
}

fn folder_id(index: usize) -> FileId {
    if index == 0 {
        return ROOT_ID.clone();
    }
    return file_id(&format!("folder{index}"));
}

#[test]
fn google_docs_are_link_files() {
    let store = loaded(vec![item(
        "doc",
        "application/vnd.google-apps.document",
        "Plan",
        ROOT,
        1,
    )]);
    let doc = store.get_by_file_id(&file_id("doc")).unwrap().unwrap();
    assert_eq!(
        doc.local_name,
        Some(LocalName::new("Plan.gdoc"))
    );
    assert_eq!(doc.kind, NodeKind::GoogleDoc);
    let content = google_doc_content(&file_id("doc"));
    assert_eq!(
        doc.size,
        u64::try_from(content.len()).unwrap()
    );
}

#[test]
fn initial_duplicates_are_numbered_oldest_first() {
    let store = loaded(vec![
        file("c", "rapport.pdf", ROOT, 3),
        file("a", "rapport.pdf", ROOT, 1),
        file("b", "rapport.pdf", ROOT, 2),
    ]);
    assert_eq!(
        local_name("a", &store).unwrap(),
        "rapport.pdf"
    );
    assert_eq!(
        local_name("b", &store).unwrap(),
        "rapport (2).pdf"
    );
    assert_eq!(
        local_name("c", &store).unwrap(),
        "rapport (3).pdf"
    );
    let node = store.get_by_file_id(&file_id("b")).unwrap().unwrap();
    assert_eq!(
        node.name,
        DriveName::new("rapport.pdf"),
        "the Drive name is never altered"
    );
}

#[test]
fn inodes_are_never_reused() {
    let mut store = loaded(vec![file("a", "a.pdf", ROOT, 1)]);
    let first = store.get_by_file_id(&file_id("a")).unwrap().unwrap().inode;
    change(
        RemoteChange::Removed { file_id: file_id("a") },
        &mut store,
    );
    change(
        RemoteChange::Changed(file("b", "b.pdf", ROOT, 2)),
        &mut store,
    );
    assert!(store.get_by_file_id(&file_id("b")).unwrap().unwrap().inode > first);
}

#[test]
fn items_outside_my_drive_are_ignored() {
    let store = loaded(
        vec![
            file("mine", "mine.pdf", ROOT, 1),
            file(
                "shared",
                "shared.pdf",
                "someone-elses-folder",
                2,
            ),
            file("trashed", "gone.pdf", ROOT, 3),
        ]
        .into_iter()
        .map(|mut i| {
            i.trashed = i.id.as_str() == "trashed";
            return i;
        })
        .collect(),
    );
    assert_eq!(
        listing(ROOT_INODE, &store),
        ["mine.pdf"]
    );
    assert!(store.get_by_file_id(&file_id("shared")).unwrap().is_none());
}

fn known(
    id_text: &str,
    store: &Store,
) -> Option<Node> {
    return store.get_by_file_id(&file_id(id_text)).unwrap();
}

fn listing(
    parent: Inode,
    store: &Store,
) -> Vec<String> {
    let mut names: Vec<_> = store
        .children(parent)
        .unwrap()
        .into_iter()
        .filter_map(|n| return n.local_name)
        .map(|name| return name.to_string())
        .collect();
    names.sort();
    return names;
}

fn loaded(items: Vec<RemoteItem>) -> Store {
    let mut store = Store::open_in_memory().unwrap();
    store.load_initial(&PageToken::at(0_u8), items, &ROOT_ID).unwrap();
    return store;
}

fn local_name(
    id_text: &str,
    store: &Store,
) -> Option<String> {
    let n = store.get_by_file_id(&file_id(id_text)).unwrap().or_none()?;
    return n.local_name.map(|name| return name.to_string());
}

#[test]
fn metadata_updates_keep_the_inode_and_the_name() {
    let mut store = loaded(vec![file("a", "a.pdf", ROOT, 1)]);
    let before = store.get_by_file_id(&file_id("a")).unwrap().unwrap();
    let mut updated = file("a", "a.pdf", ROOT, 1);
    updated.md5 = Some(md5_sum(b"new"));
    let outcome = change(
        RemoteChange::Changed(updated),
        &mut store,
    );
    let after = store.get_by_file_id(&file_id("a")).unwrap().unwrap();
    assert_eq!(after.inode, before.inode);
    assert_eq!(after.local_name, before.local_name);
    assert_eq!(
        outcome.invalidations,
        [Invalidation::Inode(before.inode)]
    );
}

fn mime_of(is_folder: bool) -> MimeType {
    if is_folder {
        return MimeType::FOLDER;
    }
    return MimeType::new(PDF);
}

proptest! {
    // 256 cases by default; `PROPTEST_CASES=5000` for a deeper run.
    #![proptest_config(ProptestConfig {
        cases: env::var("PROPTEST_CASES").ok().and_then(|count| return count.parse().ok()).unwrap_or(256),
        ..ProptestConfig::default()
    })]

    #[test]
    fn naming_invariants_hold(ops in prop::collection::vec(op(), 1..40)) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.db");
        let mut store = Store::open(&path).unwrap();
        store.load_initial(&PageToken::at(0_u8), vec![folder("folder1", "f1", ROOT, 0), folder("folder2", "f2", ROOT, 0)], &ROOT_ID).unwrap();

        let mut model: Vec<ModelItem> = Vec::new();
        for (seq, op) in (1_u64..).zip(ops) {
            let before = snapshot(&store);
            let (change, touched) = match op {
                Op::Create { name, parent } => {
                    let model_item = ModelItem { id: file_id(&format!("file{seq}")), parent, name, created: seq };
                    let change = RemoteChange::Changed(to_remote(&model_item));
                    let id = model_item.id.clone();
                    model.push(model_item);
                    (change, Some(id))
                }
                _ if model.is_empty() => continue,
                Op::Rename { name, target } => {
                    let index = slot(model.len(), target);
                    let model_item = &mut model[index];
                    model_item.name = name;
                    (RemoteChange::Changed(to_remote(model_item)), Some(model_item.id.clone()))
                }
                Op::Move { parent, target } => {
                    let index = slot(model.len(), target);
                    let model_item = &mut model[index];
                    model_item.parent = parent;
                    (RemoteChange::Changed(to_remote(model_item)), Some(model_item.id.clone()))
                }
                Op::Delete { target } => {
                    let model_item = model.remove(slot(model.len(), target));
                    (RemoteChange::Removed { file_id: model_item.id }, None)
                }
            };
            store.apply_changes(&[change], &PageToken::at(seq)).unwrap();
            check_invariants(&before, &model, &store, touched.as_ref()).or_error()?;
        }

        // Persistence: reopening yields exactly the same names.
        let expected = snapshot(&store);
        drop(store);
        let reopened = Store::open(&path).unwrap();
        prop_assert_eq!(snapshot(&reopened), expected);
    }
}

fn node(
    id_text: &str,
    store: &Store,
) -> Node {
    return known(id_text, store).unwrap();
}

#[test]
fn online_only_is_an_exception_until_the_folder_is_pinned_again() {
    let mut store = pinned_tree();
    let docs = node("docs", &store).inode;
    store.set_pin(docs, Pin::Pinned).unwrap();
    store
        .set_pin(
            node("sub", &store).inode,
            Pin::OnlineOnly,
        )
        .unwrap();
    assert!(!node("sub", &store).pinned && !node("deep", &store).pinned);
    assert!(node("top", &store).pinned);

    store.set_pin(docs, Pin::Pinned).unwrap();
    assert_eq!(
        node("sub", &store).pin,
        Pin::Inherit,
        "explicit settings inside are reset"
    );
    assert!(node("deep", &store).pinned);

    store.set_pin(docs, Pin::Inherit).unwrap();
    assert!(!node("deep", &store).pinned);
}

fn op() -> impl Strategy<Value = Op> {
    return prop_oneof![
        3 => (0..FOLDERS, 0..NAMES.len()).prop_map(|(parent, name)| return Op::Create { name, parent }),
        2 => (any::<usize>(), 0..NAMES.len()).prop_map(|(target, name)| return Op::Rename { name, target }),
        1 => (any::<usize>(), 0..FOLDERS).prop_map(|(target, parent)| return Op::Move { parent, target }),
        1 => any::<usize>().prop_map(|target| return Op::Delete { target }),
    ];
}

#[test]
fn paths_are_resolved_through_local_names() {
    let mut store = loaded(vec![
        folder("f", "Docs", ROOT, 1),
        file("a", "r.pdf", "f", 2),
        file("b", "r.pdf", "f", 3),
    ]);
    let node_b = store.get_by_file_id(&file_id("b")).unwrap().unwrap().inode;
    assert_eq!(
        store.path_of(node_b).unwrap().unwrap(),
        local_names(&["Docs", "r (2).pdf"])
    );
    assert_eq!(
        store.path_of(ROOT_INODE).unwrap().unwrap(),
        Vec::<LocalName>::new()
    );
    change(
        RemoteChange::Changed(file("b", "r.pdf", "elsewhere", 3)),
        &mut store,
    );
    assert_eq!(
        store.path_of(node_b).unwrap(),
        None,
        "detached"
    );
}

#[test]
fn pending_counts_read_only_the_pending_rows() {
    // The daemon counts at each poll: a scan of a large Drive uses the processor for nothing.
    let store = loaded(vec![file("a", "a.pdf", ROOT, 1)]);
    let plan: String = store
        .conn
        .query_row(
            &format!("EXPLAIN QUERY PLAN {PENDING_STATS}"),
            params![
                NodeKind::Directory.to_db(),
                NodeKind::File.to_db()
            ],
            |row| return row.get("detail"),
        )
        .unwrap();
    assert!(plan.contains("nodes_pending"), "{plan}");
}

#[test]
fn pending_items_give_the_errors_of_their_rows() {
    // A silent skip would leave the item out of each pass, with no error in the status.
    let mut store = loaded(vec![
        folder("f", "F", ROOT, 1),
        file("a", "a.pdf", "f", 2),
    ]);
    let (file_a, folder_f) = (
        node("a", &store).inode,
        node("f", &store).inode,
    );
    store
        .rename_local(
            file_a,
            &LocalName::new("b.pdf"),
            folder_f,
        )
        .unwrap();
    store
        .conn
        .execute(
            "UPDATE nodes SET parent_inode = 'bad' WHERE inode = ?1",
            [file_a],
        )
        .unwrap();
    store.pending_renames().unwrap_err();
}

#[test]
fn pending_renames_hold_the_drive_items_renamed_locally() {
    let mut store = loaded(vec![file("a", "a.pdf", ROOT, 1)]);
    let node_a = node("a", &store).inode;
    let new = store
        .create_local(
            NodeKind::File,
            &LocalName::new("new.txt"),
            ROOT_INODE,
        )
        .unwrap();
    store
        .rename_local(
            node_a,
            &LocalName::new("b.pdf"),
            ROOT_INODE,
        )
        .unwrap();
    store
        .rename_local(
            new.inode,
            &LocalName::new("new2.txt"),
            ROOT_INODE,
        )
        .unwrap();
    let renames: Vec<Inode> = store
        .pending_renames()
        .unwrap()
        .iter()
        .map(|n| return n.inode)
        .collect();
    // A local-only file goes to Drive with its new name: it is an upload, not a rename.
    assert_eq!(renames, [node_a]);
}

#[test]
fn pending_uploads_wait_until_the_last_write_is_old_enough() {
    let mut store = loaded(vec![]);
    let new = store
        .create_local(
            NodeKind::File,
            &LocalName::new("new.txt"),
            ROOT_INODE,
        )
        .unwrap();
    let uploads = |idle_since: SystemTime| -> Vec<Inode> {
        return store
            .pending_uploads(idle_since)
            .unwrap()
            .iter()
            .map(|n| return n.inode)
            .collect();
    };
    let hour = Duration::from_secs(3600);
    assert_eq!(
        uploads(SystemTime::now() - hour),
        Vec::<Inode>::new()
    );
    assert_eq!(
        uploads(SystemTime::now() + hour),
        [new.inode]
    );
}

fn pin_op() -> impl Strategy<Value = PinOp> {
    return prop_oneof![
        2 => any::<usize>().prop_map(|parent| return PinOp::Create { is_folder: true, parent }),
        3 => any::<usize>().prop_map(|parent| return PinOp::Create { is_folder: false, parent }),
        2 => (any::<usize>(), any::<usize>()).prop_map(|(target, parent)| return PinOp::Move { parent, target }),
        3 => (any::<usize>(), 0_u8..3).prop_map(|(target, pin)| return PinOp::Pin { pin, target }),
        1 => any::<usize>().prop_map(|target| return PinOp::Delete { target }),
    ];
}

#[test]
fn pinned_content_tracking_and_eviction_exclusion() {
    let mut store = pinned_tree();
    store.set_pin(node("docs", &store).inode, Pin::Pinned).unwrap();
    let mut missing: Vec<_> = store
        .pinned_missing()
        .unwrap()
        .into_iter()
        .map(|n| return n.file_id.to_string())
        .collect();
    missing.sort();
    assert_eq!(missing, ["deep", "top"]);

    let deep = node("deep", &store);
    store
        .set_cached(
            deep.inode,
            &deep.content_key().unwrap(),
            10,
        )
        .unwrap();
    let outside = node("outside", &store);
    store
        .set_cached(
            outside.inode,
            &outside.content_key().unwrap(),
            5,
        )
        .unwrap();
    let ids: Vec<_> = store
        .pinned_missing()
        .unwrap()
        .into_iter()
        .map(|n| return n.file_id.to_string())
        .collect();
    assert_eq!(ids, ["top"]);

    assert_eq!(store.cache_usage().unwrap(), 15);
    assert_eq!(
        store.evictable_usage().unwrap(),
        5,
        "pinned content is outside the budget"
    );
    let lru: Vec<_> = store
        .cached_lru()
        .unwrap()
        .into_iter()
        .map(|entry| return entry.file_id.to_string())
        .collect();
    assert_eq!(lru, ["outside"]);

    let mut edited = file("deep", "deep.pdf", "sub", 3);
    edited.md5 = Some(md5_sum(b"changed"));
    change(
        RemoteChange::Changed(edited),
        &mut store,
    );
    let mut edited_missing: Vec<_> = store
        .pinned_missing()
        .unwrap()
        .into_iter()
        .map(|n| return n.file_id.to_string())
        .collect();
    edited_missing.sort();
    assert_eq!(
        edited_missing,
        ["deep", "top"],
        "a remote edit makes the pinned copy stale"
    );

    let stats = store.pin_stats().unwrap();
    assert_eq!(
        (stats.files, stats.missing_files),
        (2, 2)
    );
    let docs = node("docs", &store).inode;
    let subtree: Vec<_> = store
        .cached_in_subtree(docs)
        .unwrap()
        .into_iter()
        .map(|entry| return entry.file_id.to_string())
        .collect();
    assert_eq!(subtree, ["deep"]);
}

fn pinned_tree() -> Store {
    return loaded(vec![
        folder("docs", "Documents", ROOT, 1),
        folder("sub", "Sub", "docs", 2),
        file("deep", "deep.pdf", "sub", 3),
        file("top", "top.pdf", "docs", 4),
        file("outside", "outside.pdf", ROOT, 5),
    ]);
}

#[test]
fn pinning_a_folder_pins_everything_inside_and_new_arrivals() {
    let mut store = pinned_tree();
    store.set_pin(node("docs", &store).inode, Pin::Pinned).unwrap();
    for id in ["docs", "sub", "deep", "top"] {
        assert!(
            node(id, &store).pinned,
            "{id} should be pinned"
        );
    }
    assert!(!node("outside", &store).pinned);

    change(
        RemoteChange::Changed(file("new", "new.pdf", "sub", 6)),
        &mut store,
    );
    assert!(
        node("new", &store).pinned,
        "a file arriving in a pinned folder is pinned"
    );

    change(
        RemoteChange::Changed(file("deep", "deep.pdf", ROOT, 3)),
        &mut store,
    );
    assert!(
        !node("deep", &store).pinned,
        "moved out of the pinned folder"
    );
    change(
        RemoteChange::Changed(file("outside", "outside.pdf", "sub", 5)),
        &mut store,
    );
    assert!(
        node("outside", &store).pinned,
        "moved into the pinned folder"
    );
}

#[test]
fn rename_and_move_invalidate_the_old_entry() {
    let mut store = loaded(vec![
        folder("f", "Documents", ROOT, 1),
        file("a", "a.pdf", ROOT, 2),
    ]);
    let folder_f = store.get_by_file_id(&file_id("f")).unwrap().unwrap().inode;

    let outcome = change(
        RemoteChange::Changed(file("a", "b.pdf", ROOT, 2)),
        &mut store,
    );
    assert_eq!(
        listing(ROOT_INODE, &store),
        ["Documents", "b.pdf"]
    );
    assert!(
        outcome.invalidations.contains(&Invalidation::Entry {
            parent: ROOT_INODE,
            name: LocalName::new("a.pdf")
        })
    );

    let moved = change(
        RemoteChange::Changed(file("a", "b.pdf", "f", 2)),
        &mut store,
    );
    assert_eq!(
        listing(ROOT_INODE, &store),
        ["Documents"]
    );
    assert_eq!(listing(folder_f, &store), ["b.pdf"]);
    assert!(moved.invalidations.contains(&Invalidation::Inode(folder_f)));
}

#[test]
fn resolve_and_unknown_nodes() {
    let mut store = pinned_tree();
    assert_eq!(
        store.resolve(&[]).unwrap().unwrap().inode,
        ROOT_INODE
    );
    assert_eq!(
        store
            .resolve(&[
                LocalName::new("Documents"),
                LocalName::new("Sub"),
                LocalName::new("deep.pdf")
            ])
            .unwrap()
            .unwrap()
            .file_id,
        file_id("deep")
    );
    assert!(
        store
            .resolve(&[
                LocalName::new("Documents"),
                LocalName::new("nope")
            ])
            .unwrap()
            .is_none()
    );
    let unknown = Inode::new(9999);
    assert!(matches!(
        store.set_pin(unknown, Pin::Pinned),
        Err(StateError::UnknownNode(inode)) if inode == unknown
    ));
    store.set_pin(ROOT_INODE, Pin::Pinned).unwrap();
    assert!(
        node("outside", &store).pinned,
        "the whole drive can be pinned"
    );
}

/// What the daemon does for an item restored on Drive: its state is in doubt, then read again.
fn restore(
    item: RemoteItem,
    store: &mut Store,
) -> ApplyOutcome {
    let file_id = item.id.clone();
    let doubted = change(
        RemoteChange::Changed(item.clone()),
        store,
    );
    assert_eq!(doubted, ApplyOutcome::default());
    assert_eq!(
        store.doubts().unwrap(),
        slice::from_ref(&file_id)
    );
    let outcome = store
        .settle_doubts(&[SettledDoubt {
            change: Some(RemoteChange::Changed(item)),
            file_id,
        }])
        .unwrap();
    assert_eq!(store.doubts().unwrap(), []);
    return outcome;
}

/// The position that `seed` gives in a list of `len` items.
fn slot(
    len: usize,
    seed: usize,
) -> usize {
    return seed.checked_rem(len).unwrap();
}

/// Each attached node, by inode.
fn snapshot(store: &Store) -> BTreeMap<Inode, Placed> {
    let mut out = BTreeMap::new();
    let mut queue = vec![ROOT_INODE];
    while let Some(dir) = queue.pop() {
        for node in store.children(dir).unwrap() {
            if node.kind == NodeKind::Directory {
                queue.push(node.inode);
            }
            let base = node.base_name();
            out.insert(
                node.inode,
                Placed {
                    base,
                    local: node.local_name.unwrap(),
                    parent: dir,
                },
            );
        }
    }
    return out;
}

#[test]
fn state_survives_reopening_and_rejects_another_account() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.db");
    {
        let mut store = Store::open(&path).unwrap();
        store
            .load_initial(
                &PageToken::at(7_u8),
                vec![
                    file("a", "r.pdf", ROOT, 1),
                    file("b", "r.pdf", ROOT, 2),
                ],
                &ROOT_ID,
            )
            .unwrap();
    }
    let mut store = Store::open(&path).unwrap();
    assert!(store.is_initialised().unwrap());
    assert_eq!(
        store.change_token().unwrap(),
        Some(PageToken::at(7_u8))
    );
    assert_eq!(
        local_name("b", &store).unwrap(),
        "r (2).pdf"
    );
    assert!(matches!(
        store.load_initial(&PageToken::at(8_u8), vec![], &file_id("other-root")),
        Err(StateError::RootMismatch(roots)) if roots.actual == file_id("other-root") && roots.stored == *ROOT_ID
    ));
}

/// A content in the desktop trash of an older version can be local work: nothing says it.
#[test]
fn states_of_older_versions_keep_the_contents_of_the_desktop_trash_as_local_work() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.db");
    let mut store = Store::open(&path).unwrap();
    store
        .load_initial(
            &PageToken::at(0_u8),
            vec![
                file("here", "here.txt", ROOT, 1),
                file("away", "away.txt", ROOT, 1),
            ],
            &ROOT_ID,
        )
        .unwrap();
    let here = node("here", &store);
    store
        .set_cached(
            here.inode,
            &here.content_key().unwrap(),
            3,
        )
        .unwrap();
    let away = node("away", &store);
    let files = desktop_trash(&mut store).files;
    for item in [&here, &away] {
        store
            .rename_local(
                item.inode,
                &LocalName::new(item.name.as_str()),
                files,
            )
            .unwrap();
    }
    // What version 9 recorded.
    store
        .conn
        .execute_batch(
            "DROP TABLE doubts;
             UPDATE nodes SET base_key = NULL, md5 = NULL, version = NULL, dirty_content = 1
                 WHERE trashed_from IS NOT NULL;
             PRAGMA user_version = 9;",
        )
        .unwrap();
    drop(store);

    let upgraded = Store::open(&path).unwrap();
    let kept = upgraded.get(here.inode).unwrap().unwrap();
    assert!(kept.edits.dirty_content);
    assert_eq!(kept.base_key, here.content_key());
    let empty = upgraded.get(away.inode).unwrap().unwrap();
    assert!(!empty.edits.dirty_content);
}

#[test]
fn states_of_older_versions_send_the_desktop_trash_to_the_drive_trash() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.db");
    write_version_3(&path);
    let store = Store::open(&path).unwrap();
    let tombstones = store.tombstones().unwrap();
    assert_eq!(tombstones.len(), 1);
    assert_eq!(tombstones[0].file_id, file_id("apk"));
    let apk = store
        .resolve(&[
            LocalName::new(".Trash-1000"),
            LocalName::new("files"),
            LocalName::new("app.apk"),
        ])
        .unwrap()
        .unwrap();
    assert!(
        apk.ignored && apk.edits.local_only,
        "kept here, never sent"
    );
    assert_eq!(
        store.pending_stats().unwrap().folders,
        0
    );
    assert_eq!(
        store.pending_stats().unwrap().renames,
        0
    );
}

#[test]
fn suffixes_never_reuse_a_siblings_genuine_name() {
    let mut store = loaded(vec![
        file("x", "x", ROOT, 1),
        file("m", "x (2)", ROOT, 2),
        file("g", "x (2)", ROOT, 3),
    ]);
    assert_eq!(
        local_name("g", &store).unwrap(),
        "x (2) (2)"
    );
    change(
        RemoteChange::Removed { file_id: file_id("m") },
        &mut store,
    );
    // "x (2)" is free again, but it is the genuine name of "g": a duplicate of "x" skips it.
    change(
        RemoteChange::Changed(file("d", "x", ROOT, 4)),
        &mut store,
    );
    assert_eq!(
        local_name("d", &store).unwrap(),
        "x (3)"
    );
}

#[test]
fn the_count_of_items_leaves_out_the_detached_folders() {
    let mut store = loaded(vec![
        folder("f", "F", ROOT, 1),
        folder("g", "G", "f", 2),
        file("a", "a.pdf", "g", 3),
        file("b", "b.pdf", ROOT, 4),
    ]);
    assert_eq!(attached(&store), 4);
    change(
        RemoteChange::Changed(folder("f", "F", "unknown", 5)),
        &mut store,
    );
    assert_eq!(
        attached(&store),
        1,
        "only b.pdf can be reached"
    );
}

#[test]
fn the_genuine_name_wins_over_a_disambiguated_one() {
    let mut store = loaded(vec![
        file("a", "rapport.pdf", ROOT, 1),
        file("b", "rapport.pdf", ROOT, 2),
    ]);
    let node_b = store.get_by_file_id(&file_id("b")).unwrap().unwrap();
    let outcome = change(
        RemoteChange::Changed(file("real", "rapport (2).pdf", ROOT, 3)),
        &mut store,
    );
    assert_eq!(
        local_name("real", &store).unwrap(),
        "rapport (2).pdf"
    );
    assert_eq!(
        local_name("b", &store).unwrap(),
        "rapport (3).pdf"
    );
    assert!(
        outcome.invalidations.contains(&Invalidation::Entry {
            parent: ROOT_INODE,
            name: LocalName::new("rapport (2).pdf")
        })
    );
    assert!(outcome.invalidations.contains(&Invalidation::Inode(node_b.inode)));
}

#[test]
fn the_text_of_an_unknown_pin_gives_the_possible_values() {
    for pin in [
        Pin::Inherit,
        Pin::OnlineOnly,
        Pin::Pinned,
    ] {
        assert_eq!(
            pin.as_str().parse::<Pin>().unwrap(),
            pin
        );
    }
    assert_eq!(
        "kept".parse::<Pin>().unwrap_err().to_string(),
        "unknown pin state \"kept\" (expected inherit, pinned or online-only)"
    );
}

fn to_remote(model_item: &ModelItem) -> RemoteItem {
    return file(
        model_item.id.as_str(),
        NAMES[model_item.name],
        folder_id(model_item.parent).as_str(),
        model_item.created,
    );
}

#[test]
fn trashed_and_restored_folders_recover_their_pin() {
    let mut store = pinned_tree();
    store.set_pin(node("docs", &store).inode, Pin::Pinned).unwrap();
    let mut trashed = folder("sub", "Sub", "docs", 2);
    trashed.trashed = true;
    change(
        RemoteChange::Changed(trashed),
        &mut store,
    );
    assert!(
        !node("deep", &store).pinned,
        "detached content is not kept"
    );
    change(
        RemoteChange::Changed(folder("sub", "Sub", "docs", 2)),
        &mut store,
    );
    assert!(node("deep", &store).pinned);
}

/// A state of version 3, with a Drive file in the desktop trash.
fn write_version_3(path: &Path) {
    let mut store = Store::open(path).unwrap();
    store
        .load_initial(
            &PageToken::at(0_u8),
            vec![file("apk", "app.apk", ROOT, 1)],
            &ROOT_ID,
        )
        .unwrap();
    let trash = store
        .create_local(
            NodeKind::Directory,
            &LocalName::new(".Trash-1000"),
            ROOT_INODE,
        )
        .unwrap();
    let files = store
        .create_local(
            NodeKind::Directory,
            &LocalName::new("files"),
            trash.inode,
        )
        .unwrap();
    let apk = store.get_by_file_id(&file_id("apk")).unwrap().unwrap();
    // What version 3 recorded: the folders inside the trash, and the moved file, waiting
    // to be sent to Drive.
    store
        .conn
        .execute_batch(&format!(
            "DROP TABLE doubts;
             UPDATE nodes SET ignored = 0 WHERE inode = {files};
             UPDATE nodes SET parent_inode = {files}, parent_file_id = '{files_id}',
                 dirty_meta = 1 WHERE inode = {apk};
             DROP INDEX nodes_trashed_from;
             ALTER TABLE nodes DROP COLUMN trashed_from;
             ALTER TABLE nodes DROP COLUMN sent_md5;
             ALTER TABLE nodes DROP COLUMN write_number;
             ALTER TABLE tombstones DROP COLUMN confirmed;
             ALTER TABLE tombstones DROP COLUMN version;
             PRAGMA user_version = 3;",
            files = files.inode,
            files_id = files.file_id,
            apk = apk.inode,
        ))
        .unwrap();
}
