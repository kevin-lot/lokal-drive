use std::collections::{HashMap, HashSet};

use proptest::prelude::*;

use super::*;
use crate::naming::derives_from;
use crate::remote::FOLDER_MIME;
use crate::testing::{ROOT_ID, item};

const PDF: &str = "application/pdf";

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
    assert_eq!(outcome.dropped_blobs, ["b"]);
}

// ---------------------------------------------------------------------------------------------
// Property tests of the naming rules (PLAN.md §5.1).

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

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        3 => (0..FOLDERS, 0..NAMES.len()).prop_map(|(parent, name)| Op::Create { parent, name }),
        2 => (any::<usize>(), 0..NAMES.len()).prop_map(|(target, name)| Op::Rename { target, name }),
        1 => (any::<usize>(), 0..FOLDERS).prop_map(|(target, parent)| Op::Move { target, parent }),
        1 => any::<usize>().prop_map(|target| Op::Delete { target }),
    ]
}

struct ModelItem {
    id: String,
    parent: usize,
    name: usize,
    created: u64,
}

fn folder_id(index: usize) -> String {
    if index == 0 {
        ROOT_ID.to_owned()
    } else {
        format!("folder{index}")
    }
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
