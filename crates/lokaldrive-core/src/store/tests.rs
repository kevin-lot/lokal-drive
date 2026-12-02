use std::collections::{HashMap, HashSet};

use proptest::prelude::*;

use super::*;
use crate::naming::derives_from;
use crate::remote::FOLDER_MIME;
use crate::testing::{ROOT_ID, item};

const PDF: &str = "application/pdf";

// Names and folders of the property tests of the naming rules.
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
const FOLDERS: usize = 3; // root + 2 fixed folders

#[derive(Debug, Clone)]
enum Op {
    Create { parent: usize, name: usize },
    Rename { target: usize, name: usize },
    Move { target: usize, parent: usize },
    Delete { target: usize },
}

struct ModelItem {
    id: String,
    parent: usize,
    name: usize,
    created: u64,
}

#[derive(Debug, Clone)]
enum PinOp {
    Folder { parent: usize },
    File { parent: usize },
    Move { target: usize, parent: usize },
    Pin { target: usize, pin: u8 },
    Delete { target: usize },
}

fn file(id: &str, parent: &str, name: &str, seq: u64) -> RemoteItem {
    item(id, parent, name, PDF, seq)
}

fn folder(id: &str, parent: &str, name: &str, seq: u64) -> RemoteItem {
    item(id, parent, name, FOLDER_MIME, seq)
}

fn loaded(items: Vec<RemoteItem>) -> Store {
    let mut store = Store::open_in_memory().unwrap();
    store.load_initial(ROOT_ID, items, "t0").unwrap();
    store
}

fn change(store: &mut Store, change: RemoteChange) -> ApplyOutcome {
    store.apply_changes(&[change], "t").unwrap()
}

fn local_name(store: &Store, file_id: &str) -> Option<String> {
    store
        .get_by_file_id(file_id)
        .unwrap()
        .and_then(|n| n.local_name)
}

fn listing(store: &Store, parent: Inode) -> Vec<String> {
    let mut names: Vec<_> = store
        .children(parent)
        .unwrap()
        .into_iter()
        .filter_map(|n| n.local_name)
        .collect();
    names.sort();
    names
}

#[test]
fn initial_duplicates_are_numbered_oldest_first() {
    let store = loaded(vec![
        file("c", ROOT_ID, "rapport.pdf", 3),
        file("a", ROOT_ID, "rapport.pdf", 1),
        file("b", ROOT_ID, "rapport.pdf", 2),
    ]);
    assert_eq!(local_name(&store, "a").unwrap(), "rapport.pdf");
    assert_eq!(local_name(&store, "b").unwrap(), "rapport (2).pdf");
    assert_eq!(local_name(&store, "c").unwrap(), "rapport (3).pdf");
    let node = store.get_by_file_id("b").unwrap().unwrap();
    assert_eq!(node.name, "rapport.pdf", "the Drive name is never altered");
}

#[test]
fn deleting_the_original_keeps_duplicate_names_stable() {
    let mut store = loaded(vec![
        file("a", ROOT_ID, "rapport.pdf", 1),
        file("b", ROOT_ID, "rapport.pdf", 2),
    ]);
    change(
        &mut store,
        RemoteChange::Removed {
            file_id: "a".into(),
        },
    );
    assert_eq!(local_name(&store, "b").unwrap(), "rapport (2).pdf");
    assert_eq!(listing(&store, ROOT_INODE), ["rapport (2).pdf"]);
}

#[test]
fn a_new_duplicate_gets_the_suffix_and_the_existing_file_keeps_its_name() {
    let mut store = loaded(vec![file("a", ROOT_ID, "rapport.pdf", 1)]);
    // Even an *older* newcomer does not take the name of a file already exposed.
    change(
        &mut store,
        RemoteChange::Changed(file("z", ROOT_ID, "rapport.pdf", 0)),
    );
    assert_eq!(local_name(&store, "a").unwrap(), "rapport.pdf");
    assert_eq!(local_name(&store, "z").unwrap(), "rapport (2).pdf");
}

#[test]
fn the_genuine_name_wins_over_a_disambiguated_one() {
    let mut store = loaded(vec![
        file("a", ROOT_ID, "rapport.pdf", 1),
        file("b", ROOT_ID, "rapport.pdf", 2),
    ]);
    let b = store.get_by_file_id("b").unwrap().unwrap();
    let outcome = change(
        &mut store,
        RemoteChange::Changed(file("real", ROOT_ID, "rapport (2).pdf", 3)),
    );
    assert_eq!(local_name(&store, "real").unwrap(), "rapport (2).pdf");
    assert_eq!(local_name(&store, "b").unwrap(), "rapport (3).pdf");
    assert!(outcome.invalidations.contains(&Invalidation::Entry {
        parent: ROOT_INODE,
        name: "rapport (2).pdf".into()
    }));
    assert!(
        outcome
            .invalidations
            .contains(&Invalidation::Inode(b.inode))
    );
}

#[test]
fn suffixes_never_reuse_a_siblings_genuine_name() {
    let mut store = loaded(vec![
        file("x", ROOT_ID, "x", 1),
        file("m", ROOT_ID, "x (2)", 2),
        file("g", ROOT_ID, "x (2)", 3),
    ]);
    assert_eq!(local_name(&store, "g").unwrap(), "x (2) (2)");
    change(
        &mut store,
        RemoteChange::Removed {
            file_id: "m".into(),
        },
    );
    // "x (2)" is free again, but it is the genuine name of "g": a duplicate of "x" skips it.
    change(
        &mut store,
        RemoteChange::Changed(file("d", ROOT_ID, "x", 4)),
    );
    assert_eq!(local_name(&store, "d").unwrap(), "x (3)");
}

#[test]
fn rename_and_move_invalidate_the_old_entry() {
    let mut store = loaded(vec![
        folder("f", ROOT_ID, "Documents", 1),
        file("a", ROOT_ID, "a.pdf", 2),
    ]);
    let f = store.get_by_file_id("f").unwrap().unwrap().inode;

    let outcome = change(
        &mut store,
        RemoteChange::Changed(file("a", ROOT_ID, "b.pdf", 2)),
    );
    assert_eq!(listing(&store, ROOT_INODE), ["Documents", "b.pdf"]);
    assert!(outcome.invalidations.contains(&Invalidation::Entry {
        parent: ROOT_INODE,
        name: "a.pdf".into()
    }));

    let outcome = change(
        &mut store,
        RemoteChange::Changed(file("a", "f", "b.pdf", 2)),
    );
    assert_eq!(listing(&store, ROOT_INODE), ["Documents"]);
    assert_eq!(listing(&store, f), ["b.pdf"]);
    assert!(outcome.invalidations.contains(&Invalidation::Inode(f)));
}

#[test]
fn metadata_updates_keep_the_inode_and_the_name() {
    let mut store = loaded(vec![file("a", ROOT_ID, "a.pdf", 1)]);
    let before = store.get_by_file_id("a").unwrap().unwrap();
    let mut updated = file("a", ROOT_ID, "a.pdf", 1);
    updated.md5 = Some("new".into());
    let outcome = change(&mut store, RemoteChange::Changed(updated));
    let after = store.get_by_file_id("a").unwrap().unwrap();
    assert_eq!(after.inode, before.inode);
    assert_eq!(after.local_name, before.local_name);
    assert_eq!(outcome.invalidations, [Invalidation::Inode(before.inode)]);
}

#[test]
fn children_arriving_before_their_parent_are_adopted() {
    let mut store = loaded(vec![]);
    change(
        &mut store,
        RemoteChange::Changed(file("child", "later", "c.pdf", 2)),
    );
    assert_eq!(
        local_name(&store, "child"),
        None,
        "detached until the parent is known"
    );
    change(
        &mut store,
        RemoteChange::Changed(folder("later", ROOT_ID, "New", 1)),
    );
    let parent = store.get_by_file_id("later").unwrap().unwrap().inode;
    assert_eq!(listing(&store, parent), ["c.pdf"]);
}

#[test]
fn a_trashed_folder_takes_its_subtree_and_restoring_brings_it_back() {
    let mut store = loaded(vec![
        folder("f", ROOT_ID, "Docs", 1),
        folder("sub", "f", "Sub", 2),
        file("deep", "sub", "deep.pdf", 3),
    ]);
    let mut trashed = folder("f", ROOT_ID, "Docs", 1);
    trashed.trashed = true;
    change(&mut store, RemoteChange::Changed(trashed));
    assert_eq!(listing(&store, ROOT_INODE), Vec::<String>::new());
    assert!(store.get_by_file_id("f").unwrap().is_none());

    change(
        &mut store,
        RemoteChange::Changed(folder("f", ROOT_ID, "Docs", 1)),
    );
    let f = store.get_by_file_id("f").unwrap().unwrap().inode;
    assert_eq!(listing(&store, f), ["Sub"]);
    let sub = store.get_by_file_id("sub").unwrap().unwrap().inode;
    assert_eq!(listing(&store, sub), ["deep.pdf"]);
}

#[test]
fn items_outside_my_drive_are_ignored() {
    let store = loaded(
        vec![
            file("mine", ROOT_ID, "mine.pdf", 1),
            file("shared", "someone-elses-folder", "shared.pdf", 2),
            file("trashed", ROOT_ID, "gone.pdf", 3),
        ]
        .into_iter()
        .map(|mut i| {
            i.trashed = i.id == "trashed";
            i
        })
        .collect(),
    );
    assert_eq!(listing(&store, ROOT_INODE), ["mine.pdf"]);
    assert!(store.get_by_file_id("shared").unwrap().is_none());
}

#[test]
fn google_docs_are_link_files() {
    let store = loaded(vec![item(
        "doc",
        ROOT_ID,
        "Plan",
        "application/vnd.google-apps.document",
        1,
    )]);
    let doc = store.get_by_file_id("doc").unwrap().unwrap();
    assert_eq!(doc.local_name.as_deref(), Some("Plan.gdoc"));
    assert_eq!(doc.kind, NodeKind::GoogleDoc);
    assert_eq!(doc.size, google_doc_content("doc").len() as u64);
}

#[test]
fn state_survives_reopening_and_rejects_another_account() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.db");
    {
        let mut store = Store::open(&path).unwrap();
        store
            .load_initial(
                ROOT_ID,
                vec![
                    file("a", ROOT_ID, "r.pdf", 1),
                    file("b", ROOT_ID, "r.pdf", 2),
                ],
                "tok",
            )
            .unwrap();
    }
    let mut store = Store::open(&path).unwrap();
    assert!(store.is_initialised().unwrap());
    assert_eq!(store.change_token().unwrap().as_deref(), Some("tok"));
    assert_eq!(local_name(&store, "b").unwrap(), "r (2).pdf");
    assert!(matches!(
        store.load_initial("other-root", vec![], "x"),
        Err(StoreError::RootMismatch { .. })
    ));
}

#[test]
fn paths_are_resolved_through_local_names() {
    let mut store = loaded(vec![
        folder("f", ROOT_ID, "Docs", 1),
        file("a", "f", "r.pdf", 2),
        file("b", "f", "r.pdf", 3),
    ]);
    let b = store.get_by_file_id("b").unwrap().unwrap().inode;
    assert_eq!(store.path_of(b).unwrap().unwrap(), ["Docs", "r (2).pdf"]);
    assert_eq!(
        store.path_of(ROOT_INODE).unwrap().unwrap(),
        Vec::<String>::new()
    );
    change(
        &mut store,
        RemoteChange::Changed(file("b", "elsewhere", "r.pdf", 3)),
    );
    assert_eq!(store.path_of(b).unwrap(), None, "detached");
}

#[test]
fn inodes_are_never_reused() {
    let mut store = loaded(vec![file("a", ROOT_ID, "a.pdf", 1)]);
    let first = store.get_by_file_id("a").unwrap().unwrap().inode;
    change(
        &mut store,
        RemoteChange::Removed {
            file_id: "a".into(),
        },
    );
    change(
        &mut store,
        RemoteChange::Changed(file("b", ROOT_ID, "b.pdf", 2)),
    );
    assert!(store.get_by_file_id("b").unwrap().unwrap().inode > first);
}

#[test]
fn cache_accounting() {
    let mut store = loaded(vec![
        file("a", ROOT_ID, "a.pdf", 1),
        file("b", ROOT_ID, "b.pdf", 2),
    ]);
    let mut a_item = file("a", ROOT_ID, "a.pdf", 1);
    a_item.md5 = Some("m1".into());
    change(&mut store, RemoteChange::Changed(a_item.clone()));
    let a = store.get_by_file_id("a").unwrap().unwrap();
    let b = store.get_by_file_id("b").unwrap().unwrap();

    store.set_cached(a.inode, "m1", 100).unwrap();
    store
        .set_cached(b.inode, &b.content_key().unwrap(), 50)
        .unwrap();
    assert!(store.get(a.inode).unwrap().unwrap().is_cached());
    assert_eq!(store.cache_usage().unwrap(), 150);
    assert_eq!(store.cached_lru().unwrap().len(), 2);

    a_item.md5 = Some("m2".into());
    change(&mut store, RemoteChange::Changed(a_item));
    assert!(
        !store.get(a.inode).unwrap().unwrap().is_cached(),
        "stale after a remote edit"
    );

    store.clear_cached(a.inode).unwrap();
    assert_eq!(store.cache_usage().unwrap(), 50);
    let outcome = change(
        &mut store,
        RemoteChange::Removed {
            file_id: "b".into(),
        },
    );
    assert_eq!(outcome.dropped_blobs, [b.inode]);
}

// ---------------------------------------------------------------------------------------------
// Property tests of the naming rules.

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        3 => (0..FOLDERS, 0..NAMES.len()).prop_map(|(parent, name)| Op::Create { parent, name }),
        2 => (any::<usize>(), 0..NAMES.len()).prop_map(|(target, name)| Op::Rename { target, name }),
        1 => (any::<usize>(), 0..FOLDERS).prop_map(|(target, parent)| Op::Move { target, parent }),
        1 => any::<usize>().prop_map(|target| Op::Delete { target }),
    ]
}

fn folder_id(index: usize) -> String {
    if index == 0 {
        return ROOT_ID.to_owned();
    }
    format!("folder{index}")
}

fn mime_of(is_folder: bool) -> &'static str {
    if is_folder {
        return FOLDER_MIME;
    }
    PDF
}

fn to_remote(m: &ModelItem) -> RemoteItem {
    file(&m.id, &folder_id(m.parent), NAMES[m.name], m.created)
}

/// inode → (parent inode, local name, base name), for every attached node.
fn snapshot(store: &Store) -> HashMap<Inode, (Inode, String, String)> {
    let mut out = HashMap::new();
    let mut queue = vec![ROOT_INODE];
    while let Some(dir) = queue.pop() {
        for node in store.children(dir).unwrap() {
            if node.kind == NodeKind::Directory {
                queue.push(node.inode);
            }
            let base = node.base_name();
            out.insert(node.inode, (dir, node.local_name.unwrap(), base));
        }
    }
    out
}

fn check_invariants(
    store: &Store,
    model: &[ModelItem],
    before: &HashMap<Inode, (Inode, String, String)>,
    touched: Option<&str>,
) -> std::result::Result<(), TestCaseError> {
    let after = snapshot(store);
    let touched_inode = touched
        .and_then(|id| store.get_by_file_id(id).unwrap())
        .map(|n| n.inode);

    // Unique names per directory.
    let mut seen = HashSet::new();
    for (parent, local, _) in after.values() {
        prop_assert!(seen.insert((*parent, local.clone())), "duplicate {local:?}");
    }

    // The visible tree is exactly the model, with Drive names untouched.
    prop_assert_eq!(after.len(), model.len() + FOLDERS - 1);
    for m in model {
        let node = store.get_by_file_id(&m.id).unwrap();
        prop_assert!(node.is_some(), "missing {}", m.id);
        let node = node.unwrap();
        prop_assert_eq!(&node.name, NAMES[m.name]);
        let parent = store.get_by_file_id(&folder_id(m.parent)).unwrap().unwrap();
        prop_assert_eq!(node.parent_inode, Some(parent.inode));
    }

    for (inode, (parent, local, base)) in &after {
        // A local name is the item's own base name or one of its suffixed variants.
        prop_assert!(
            derives_from(local, base),
            "{local:?} does not derive from {base:?}"
        );
        // A disambiguated name is never the genuine name of a sibling.
        if local != base {
            let clash = after
                .iter()
                .any(|(i, (p, _, b))| i != inode && p == parent && b == local);
            prop_assert!(!clash, "{local:?} is a sibling's genuine name");
        }
    }

    // A created, renamed or moved item gets its genuine name unless a true duplicate already
    // holds it. (Re-applying the same name and parent is a no-op that keeps the name stable.)
    if let Some(t) = touched_inode
        && let Some((parent, local, base)) = after.get(&t)
        && local != base
        && before
            .get(&t)
            .is_none_or(|(p, _, b)| p != parent || b != base)
    {
        let holder = after
            .iter()
            .find(|(_, (p, l, _))| p == parent && l == base)
            .map(|(_, (_, _, b))| b.clone());
        prop_assert_eq!(holder.as_deref(), Some(base.as_str()));
    }

    // Stability: untouched nodes keep their name, unless displaced by the genuine owner.
    for (inode, (parent, old_local, _)) in before {
        if Some(*inode) == touched_inode {
            continue;
        }
        let Some((new_parent, new_local, _)) = after.get(inode) else {
            continue; // deleted
        };
        prop_assert_eq!(parent, new_parent);
        if old_local != new_local {
            let owner = touched_inode.and_then(|t| after.get(&t));
            prop_assert!(
                owner.is_some_and(|(p, l, b)| p == parent && l == old_local && b == old_local),
                "{old_local:?} renamed to {new_local:?} without being displaced"
            );
        }
    }
    Ok(())
}

proptest! {
    // 256 cases by default; `PROPTEST_CASES=5000` for a deeper run.
    #![proptest_config(ProptestConfig {
        cases: std::env::var("PROPTEST_CASES").ok().and_then(|v| v.parse().ok()).unwrap_or(256),
        ..ProptestConfig::default()
    })]

    #[test]
    fn naming_invariants_hold(ops in prop::collection::vec(op(), 1..40)) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.db");
        let mut store = Store::open(&path).unwrap();
        store.load_initial(
            ROOT_ID,
            vec![folder("folder1", ROOT_ID, "f1", 0), folder("folder2", ROOT_ID, "f2", 0)],
            "0",
        ).unwrap();

        let mut model: Vec<ModelItem> = Vec::new();
        let mut seq = 0;
        for op in ops {
            seq += 1;
            let before = snapshot(&store);
            let (change, touched) = match op {
                Op::Create { parent, name } => {
                    let m = ModelItem { id: format!("file{seq}"), parent, name, created: seq };
                    let change = RemoteChange::Changed(to_remote(&m));
                    let id = m.id.clone();
                    model.push(m);
                    (change, Some(id))
                }
                Op::Rename { .. } | Op::Move { .. } | Op::Delete { .. } if model.is_empty() => {
                    continue;
                }
                Op::Rename { target, name } => {
                    let index = target % model.len();
                    let m = &mut model[index];
                    m.name = name;
                    (RemoteChange::Changed(to_remote(m)), Some(m.id.clone()))
                }
                Op::Move { target, parent } => {
                    let index = target % model.len();
                    let m = &mut model[index];
                    m.parent = parent;
                    (RemoteChange::Changed(to_remote(m)), Some(m.id.clone()))
                }
                Op::Delete { target } => {
                    let m = model.remove(target % model.len());
                    (RemoteChange::Removed { file_id: m.id }, None)
                }
            };
            store.apply_changes(&[change], &seq.to_string()).unwrap();
            check_invariants(&store, &model, &before, touched.as_deref())?;
        }

        // Persistence: reopening yields exactly the same names.
        let expected = snapshot(&store);
        drop(store);
        let reopened = Store::open(&path).unwrap();
        prop_assert_eq!(snapshot(&reopened), expected);
    }
}

// ---------------------------------------------------------------------------------------------
// Pinning.

fn node(store: &Store, file_id: &str) -> Node {
    store.get_by_file_id(file_id).unwrap().unwrap()
}

fn pinned_tree() -> Store {
    loaded(vec![
        folder("docs", ROOT_ID, "Documents", 1),
        folder("sub", "docs", "Sub", 2),
        file("deep", "sub", "deep.pdf", 3),
        file("top", "docs", "top.pdf", 4),
        file("outside", ROOT_ID, "outside.pdf", 5),
    ])
}

#[test]
fn pinning_a_folder_pins_everything_inside_and_new_arrivals() {
    let mut store = pinned_tree();
    store
        .set_pin(node(&store, "docs").inode, Pin::Pinned)
        .unwrap();
    for id in ["docs", "sub", "deep", "top"] {
        assert!(node(&store, id).pinned, "{id} should be pinned");
    }
    assert!(!node(&store, "outside").pinned);

    change(
        &mut store,
        RemoteChange::Changed(file("new", "sub", "new.pdf", 6)),
    );
    assert!(
        node(&store, "new").pinned,
        "a file arriving in a pinned folder is pinned"
    );

    change(
        &mut store,
        RemoteChange::Changed(file("deep", ROOT_ID, "deep.pdf", 3)),
    );
    assert!(
        !node(&store, "deep").pinned,
        "moved out of the pinned folder"
    );
    change(
        &mut store,
        RemoteChange::Changed(file("outside", "sub", "outside.pdf", 5)),
    );
    assert!(
        node(&store, "outside").pinned,
        "moved into the pinned folder"
    );
}

#[test]
fn online_only_is_an_exception_until_the_folder_is_pinned_again() {
    let mut store = pinned_tree();
    let docs = node(&store, "docs").inode;
    store.set_pin(docs, Pin::Pinned).unwrap();
    store
        .set_pin(node(&store, "sub").inode, Pin::OnlineOnly)
        .unwrap();
    assert!(!node(&store, "sub").pinned && !node(&store, "deep").pinned);
    assert!(node(&store, "top").pinned);

    store.set_pin(docs, Pin::Pinned).unwrap();
    assert_eq!(
        node(&store, "sub").pin,
        Pin::Inherit,
        "explicit settings inside are reset"
    );
    assert!(node(&store, "deep").pinned);

    store.set_pin(docs, Pin::Inherit).unwrap();
    assert!(!node(&store, "deep").pinned);
}

#[test]
fn trashed_and_restored_folders_recover_their_pin() {
    let mut store = pinned_tree();
    store
        .set_pin(node(&store, "docs").inode, Pin::Pinned)
        .unwrap();
    let mut trashed = folder("sub", "docs", "Sub", 2);
    trashed.trashed = true;
    change(&mut store, RemoteChange::Changed(trashed));
    assert!(!node(&store, "deep").pinned, "detached content is not kept");
    change(
        &mut store,
        RemoteChange::Changed(folder("sub", "docs", "Sub", 2)),
    );
    assert!(node(&store, "deep").pinned);
}

#[test]
fn pinned_content_tracking_and_eviction_exclusion() {
    let mut store = pinned_tree();
    store
        .set_pin(node(&store, "docs").inode, Pin::Pinned)
        .unwrap();
    let mut missing: Vec<_> = store
        .pinned_missing()
        .unwrap()
        .into_iter()
        .map(|n| n.file_id)
        .collect();
    missing.sort();
    assert_eq!(missing, ["deep", "top"]);

    let deep = node(&store, "deep");
    store
        .set_cached(deep.inode, &deep.content_key().unwrap(), 10)
        .unwrap();
    let outside = node(&store, "outside");
    store
        .set_cached(outside.inode, &outside.content_key().unwrap(), 5)
        .unwrap();
    let ids: Vec<_> = store
        .pinned_missing()
        .unwrap()
        .into_iter()
        .map(|n| n.file_id)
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
        .map(|e| e.file_id)
        .collect();
    assert_eq!(lru, ["outside"]);

    let mut edited = file("deep", "sub", "deep.pdf", 3);
    edited.md5 = Some("changed".into());
    change(&mut store, RemoteChange::Changed(edited));
    let mut ids: Vec<_> = store
        .pinned_missing()
        .unwrap()
        .into_iter()
        .map(|n| n.file_id)
        .collect();
    ids.sort();
    assert_eq!(
        ids,
        ["deep", "top"],
        "a remote edit makes the pinned copy stale"
    );

    let stats = store.pin_stats().unwrap();
    assert_eq!((stats.files, stats.missing_files), (2, 2));
    let docs = node(&store, "docs").inode;
    let subtree: Vec<_> = store
        .cached_in_subtree(docs)
        .unwrap()
        .into_iter()
        .map(|e| e.file_id)
        .collect();
    assert_eq!(subtree, ["deep"]);
}

#[test]
fn a_subtree_holds_a_folder_and_all_its_content() {
    let store = pinned_tree();
    let inode = |id| node(&store, id).inode;
    let mut subtree = store.subtree(inode("docs")).unwrap();
    subtree.sort_unstable();
    let mut expected = vec![inode("docs"), inode("sub"), inode("deep"), inode("top")];
    expected.sort_unstable();
    assert_eq!(subtree, expected);
    assert_eq!(store.subtree(inode("top")).unwrap(), [inode("top")]);
}

#[test]
fn resolve_and_unknown_nodes() {
    let mut store = pinned_tree();
    assert_eq!(store.resolve(&[]).unwrap().unwrap().inode, ROOT_INODE);
    assert_eq!(
        store
            .resolve(&["Documents", "Sub", "deep.pdf"])
            .unwrap()
            .unwrap()
            .file_id,
        "deep"
    );
    assert!(store.resolve(&["Documents", "nope"]).unwrap().is_none());
    assert!(matches!(
        store.set_pin(9999, Pin::Pinned),
        Err(StoreError::UnknownNode(9999))
    ));
    store.set_pin(ROOT_INODE, Pin::Pinned).unwrap();
    assert!(
        node(&store, "outside").pinned,
        "the whole drive can be pinned"
    );
}

fn pin_op() -> impl Strategy<Value = PinOp> {
    prop_oneof![
        2 => any::<usize>().prop_map(|parent| PinOp::Folder { parent }),
        3 => any::<usize>().prop_map(|parent| PinOp::File { parent }),
        2 => (any::<usize>(), any::<usize>()).prop_map(|(target, parent)| PinOp::Move { target, parent }),
        3 => (any::<usize>(), 0u8..3).prop_map(|(target, pin)| PinOp::Pin { target, pin }),
        1 => any::<usize>().prop_map(|target| PinOp::Delete { target }),
    ]
}

/// Every visible node's effective pin must equal the one recomputed from its ancestors, and
/// nothing invisible may be pinned.
fn check_pins(store: &Store, ids: &[String]) -> std::result::Result<(), TestCaseError> {
    let root = store.get(ROOT_INODE).unwrap().unwrap();
    let mut queue = vec![(root.inode, root.pin == Pin::Pinned)];
    prop_assert_eq!(root.pinned, root.pin == Pin::Pinned);
    let mut visited = HashSet::new();
    while let Some((dir, dir_pinned)) = queue.pop() {
        for child in store.children(dir).unwrap() {
            visited.insert(child.inode);
            let expected = match child.pin {
                Pin::Pinned => true,
                Pin::OnlineOnly => false,
                Pin::Inherit => dir_pinned,
            };
            prop_assert_eq!(child.pinned, expected, "{}", child.name);
            if child.kind == NodeKind::Directory {
                queue.push((child.inode, expected));
            }
        }
    }
    prop_assert_eq!(visited.len() as u64, store.attached_count().unwrap());
    for id in ids {
        if let Some(n) = store.get_by_file_id(id).unwrap()
            && !visited.contains(&n.inode)
        {
            prop_assert!(!n.pinned, "invisible {} is pinned", n.name);
        }
    }
    Ok(())
}

proptest! {
    #[test]
    fn effective_pins_follow_the_tree(ops in prop::collection::vec(pin_op(), 1..40)) {
        let mut store = loaded(vec![]);
        // (file id, is folder, parent id)
        let mut items: Vec<(String, bool, String)> = Vec::new();
        let folders = |items: &[(String, bool, String)]| -> Vec<String> {
            std::iter::once(ROOT_ID.to_owned())
                .chain(items.iter().filter(|i| i.1).map(|i| i.0.clone()))
                .collect()
        };
        for (seq, op) in ops.into_iter().enumerate() {
            let seq = seq as u64 + 1;
            let candidates = folders(&items);
            let change = match op {
                PinOp::Folder { parent } | PinOp::File { parent } => {
                    let is_folder = matches!(op, PinOp::Folder { .. });
                    let parent = candidates[parent % candidates.len()].clone();
                    let id = format!("n{seq}");
                    items.push((id.clone(), is_folder, parent.clone()));
                    let mime = mime_of(is_folder);
                    Some(RemoteChange::Changed(item(&id, &parent, &id, mime, seq)))
                }
                _ if items.is_empty() => None,
                PinOp::Move { target, parent } => {
                    let index = target % items.len();
                    let parent = candidates[parent % candidates.len()].clone();
                    // Drive forbids cycles: never move a folder into itself or its subtree.
                    let mut ancestor = Some(parent.clone());
                    let mut cycle = false;
                    while let Some(a) = ancestor {
                        if a == items[index].0 { cycle = true; break; }
                        ancestor = items.iter().find(|i| i.0 == a).map(|i| i.2.clone());
                    }
                    (!cycle).then(|| {
                        items[index].2 = parent.clone();
                        let (id, is_folder, _) = &items[index];
                        RemoteChange::Changed(item(id, &parent, id, mime_of(*is_folder), seq))
                    })
                }
                PinOp::Pin { target, pin } => {
                    let (id, _, _) = &items[target % items.len()];
                    let pin = [Pin::Inherit, Pin::Pinned, Pin::OnlineOnly][pin as usize];
                    if let Some(n) = store.get_by_file_id(id).unwrap() {
                        let visible = store.path_of(n.inode).unwrap().is_some();
                        let result = store.set_pin(n.inode, pin);
                        prop_assert_eq!(result.is_ok(), visible, "only visible items can be pinned");
                    }
                    None
                }
                PinOp::Delete { target } => {
                    let (id, _, _) = items.remove(target % items.len());
                    Some(RemoteChange::Removed { file_id: id })
                }
            };
            if let Some(change) = change {
                store.apply_changes(&[change], &seq.to_string()).unwrap();
            }
            let ids: Vec<String> = (1..=seq).map(|i| format!("n{i}")).collect();
            check_pins(&store, &ids)?;
        }
    }
}

#[test]
fn states_of_older_versions_send_the_desktop_trash_to_the_drive_trash() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.db");
    {
        let mut store = Store::open(&path).unwrap();
        store
            .load_initial(ROOT_ID, vec![file("apk", ROOT_ID, "app.apk", 1)], "t0")
            .unwrap();
        let trash = store
            .create_local(ROOT_INODE, ".Trash-1000", NodeKind::Directory)
            .unwrap();
        let files = store
            .create_local(trash.inode, "files", NodeKind::Directory)
            .unwrap();
        let apk = store.get_by_file_id("apk").unwrap().unwrap();
        // What version 3 recorded: the folders inside the trash, and the moved file, waiting
        // to be sent to Drive.
        store
            .conn
            .execute_batch(&format!(
                "UPDATE nodes SET ignored = 0 WHERE inode = {files};
                 UPDATE nodes SET parent_inode = {files}, parent_file_id = '{files_id}',
                     dirty_meta = 1 WHERE inode = {apk};
                 DROP INDEX nodes_trashed_from;
                 ALTER TABLE nodes DROP COLUMN trashed_from;
                 PRAGMA user_version = 3;",
                files = files.inode,
                files_id = files.file_id,
                apk = apk.inode,
            ))
            .unwrap();
    }
    let store = Store::open(&path).unwrap();
    let tombstones = store.tombstones().unwrap();
    assert_eq!(tombstones.len(), 1);
    assert_eq!(tombstones[0].file_id, "apk");
    let apk = store
        .resolve(&[".Trash-1000", "files", "app.apk"])
        .unwrap()
        .unwrap();
    assert!(apk.ignored && apk.local_only, "kept here, never sent");
    assert_eq!(store.pending_stats().unwrap().folders, 0);
    assert_eq!(store.pending_stats().unwrap().renames, 0);
}

/// The desktop trash of the mount: `.Trash-1000/files` and `.Trash-1000/info`.
fn desktop_trash(store: &mut Store) -> (Inode, Inode) {
    let trash = store
        .create_local(ROOT_INODE, ".Trash-1000", NodeKind::Directory)
        .unwrap();
    let files = store
        .create_local(trash.inode, "files", NodeKind::Directory)
        .unwrap();
    let info = store
        .create_local(trash.inode, "info", NodeKind::Directory)
        .unwrap();
    (files.inode, info.inode)
}

/// What Nautilus and Nemo do on "Move to Trash", then the item restored from the Drive trash
/// (the window, or drive.google.com): it leaves the desktop trash, its note too.
#[test]
fn an_item_restored_on_drive_leaves_the_desktop_trash() {
    let mut store = loaded(vec![
        folder("docs", ROOT_ID, "Documents", 1),
        file("apk", "docs", "app.apk", 2),
        file("other", "docs", "other.pdf", 3),
    ]);
    let (files, info) = desktop_trash(&mut store);
    let docs = node(&store, "docs").inode;
    let apk = node(&store, "apk").inode;
    for (id, name) in [("apk", "app.apk"), ("other", "other.pdf")] {
        let inode = node(&store, id).inode;
        store.rename_local(inode, files, name).unwrap();
        store
            .create_local(info, &format!("{name}.trashinfo"), NodeKind::File)
            .unwrap();
    }
    // The uploader moved both to the Drive trash; then app.apk is restored there.
    store.clear_tombstone("apk").unwrap();
    store.clear_tombstone("other").unwrap();
    let outcome = change(
        &mut store,
        RemoteChange::Changed(file("apk", "docs", "app.apk", 4)),
    );

    assert_eq!(listing(&store, docs), ["app.apk"]);
    assert_eq!(listing(&store, files), ["other.pdf"]);
    assert_eq!(listing(&store, info), ["other.pdf.trashinfo"]);
    let back = node(&store, "apk");
    assert_eq!(back.inode, apk, "the same file, with its cached content");
    assert!(!back.ignored && !back.local_only && !back.dirty_content);
    assert_eq!(store.tombstones().unwrap(), []);
    for (parent, name) in [(files, "app.apk"), (info, "app.apk.trashinfo")] {
        assert!(outcome.invalidations.contains(&Invalidation::Entry {
            parent,
            name: name.to_owned(),
        }));
    }
}

/// A whole folder in the desktop trash: restored on Drive, it comes back with what it held,
/// even when Drive reports the folder only. What was made inside the trash goes.
#[test]
fn a_folder_restored_on_drive_comes_back_with_its_content() {
    let mut store = loaded(vec![
        folder("projet", ROOT_ID, "Projet", 1),
        folder("sub", "projet", "Sub", 2),
        file("x", "sub", "x.pdf", 3),
    ]);
    let (files, _) = desktop_trash(&mut store);
    let projet = node(&store, "projet").inode;
    store.rename_local(projet, files, "Projet").unwrap();
    let sub = store
        .resolve(&[".Trash-1000", "files", "Projet", "Sub"])
        .unwrap()
        .unwrap();
    store
        .create_local(sub.inode, "made-in-trash.txt", NodeKind::File)
        .unwrap();
    store.clear_tombstone("projet").unwrap();

    change(
        &mut store,
        RemoteChange::Changed(folder("projet", ROOT_ID, "Projet", 4)),
    );

    assert_eq!(listing(&store, files), Vec::<String>::new());
    assert_eq!(listing(&store, ROOT_INODE), [".Trash-1000", "Projet"]);
    assert_eq!(node(&store, "projet").inode, projet);
    let sub = node(&store, "sub");
    assert_eq!(listing(&store, sub.inode), ["x.pdf"]);
    let x = node(&store, "x");
    assert_eq!(x.parent_inode, Some(sub.inode));
    assert!(!x.ignored && !x.local_only);
    assert_eq!(
        store.pending_stats().unwrap().uploads,
        0,
        "nothing to send back"
    );
}
