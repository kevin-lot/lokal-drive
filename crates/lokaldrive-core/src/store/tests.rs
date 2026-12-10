use std::collections::{HashMap, HashSet};

use futures_util::FutureExt as _;
use proptest::prelude::*;

use super::*;
use crate::naming::derives_from;
use crate::remote::FOLDER_MIME;
use crate::testing::{ROOT_ID, item};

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

struct ModelItem {
    created: u64,
    id: String,
    name: usize,
    parent: usize,
}

#[derive(Debug, Clone)]
enum Op {
    Create { name: usize, parent: usize },
    Delete { target: usize },
    Move { parent: usize, target: usize },
    Rename { name: usize, target: usize },
}

#[derive(Debug, Clone)]
enum PinOp {
    Delete { target: usize },
    File { parent: usize },
    Folder { parent: usize },
    Move { parent: usize, target: usize },
    Pin { pin: u8, target: usize },
}

/// A whole folder in the desktop trash: restored on Drive, it comes back with what it held,
/// even when Drive reports the folder only. What was made inside the trash goes.
#[test]
fn a_bad_item_does_not_stop_the_other_changes() {
    // A size that SQLite cannot hold (more than i64::MAX) makes this item fail. The change log
    // gives the same batch again until it applies: one bad item must not stop the others.
    let mut store = loaded(vec![]);
    let bad = RemoteItem {
        size: Some(u64::MAX),
        ..file("bad", "bad.pdf", ROOT_ID, 1)
    };
    store
        .apply_changes(
            &[
                RemoteChange::Changed(bad),
                RemoteChange::Changed(file("good", "good.pdf", ROOT_ID, 2)),
            ],
            "t1",
        )
        .unwrap();
    assert!(store.get_by_file_id("good").unwrap().is_some());
    assert!(store.get_by_file_id("bad").unwrap().is_none());
    assert_eq!(store.change_token().unwrap().as_deref(), Some("t1"));
}

#[test]
fn a_folder_moved_into_its_own_subfolder_makes_no_loop() {
    // Drive lists each item once, at its last change: A (in B) comes, then B (at the top).
    // A loop in the tree would make the recursive queries run for ever, under the store lock.
    let mut store = loaded(vec![folder("a", "A", ROOT_ID, 1), folder("b", "B", "a", 2)]);
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        store
            .apply_changes(
                &[
                    RemoteChange::Changed(folder("a", "A", "b", 3)),
                    RemoteChange::Changed(folder("b", "B2", ROOT_ID, 4)),
                ],
                "t1",
            )
            .unwrap();
        let a = store.get_by_file_id("a").unwrap().unwrap();
        let b = store.get_by_file_id("b").unwrap().unwrap();
        sender
            .send((
                a.parent_inode,
                b.parent_inode,
                b.inode,
                store.subtree(b.inode).unwrap(),
            ))
            .unwrap();
    });
    let (a_parent, b_parent, b, subtree) = receiver
        .recv_timeout(std::time::Duration::from_secs(5))
        .expect("the changes never ended: a loop in the tree");
    assert_eq!(b_parent, Some(ROOT_INODE));
    assert_eq!(a_parent, Some(b), "A ends in B, as on Drive");
    assert_eq!(subtree.len(), 2);
}

#[test]
fn a_folder_restored_on_drive_comes_back_with_its_content() {
    let mut store = loaded(vec![
        folder("projet", "Projet", ROOT_ID, 1),
        folder("sub", "Sub", "projet", 2),
        file("x", "x.pdf", "sub", 3),
    ]);
    let (files, _) = desktop_trash(&mut store);
    let projet = node("projet", &store).inode;
    store.rename_local(projet, "Projet", files).unwrap();
    let sub = store
        .resolve(&[".Trash-1000", "files", "Projet", "Sub"])
        .unwrap()
        .unwrap();
    store
        .create_local(NodeKind::File, "made-in-trash.txt", sub.inode)
        .unwrap();
    store.clear_tombstone("projet").unwrap();

    change(
        RemoteChange::Changed(folder("projet", "Projet", ROOT_ID, 4)),
        &mut store,
    );

    assert_eq!(listing(files, &store), Vec::<String>::new());
    assert_eq!(listing(ROOT_INODE, &store), [".Trash-1000", "Projet"]);
    assert_eq!(node("projet", &store).inode, projet);
    let sub = node("sub", &store);
    assert_eq!(listing(sub.inode, &store), ["x.pdf"]);
    let x = node("x", &store);
    assert_eq!(x.parent_inode, Some(sub.inode));
    assert!(!x.ignored && !x.local_only);
    assert_eq!(
        store.pending_stats().unwrap().uploads,
        0,
        "nothing to send back"
    );
}

#[test]
fn a_new_duplicate_gets_the_suffix_and_the_existing_file_keeps_its_name() {
    let mut store = loaded(vec![file("a", "rapport.pdf", ROOT_ID, 1)]);
    // Even an *older* newcomer does not take the name of a file already exposed.
    change(
        RemoteChange::Changed(file("z", "rapport.pdf", ROOT_ID, 0)),
        &mut store,
    );
    assert_eq!(local_name("a", &store).unwrap(), "rapport.pdf");
    assert_eq!(local_name("z", &store).unwrap(), "rapport (2).pdf");
}

#[test]
fn a_subtree_holds_a_folder_and_all_its_content() {
    let store = pinned_tree();
    let inode = |id| node(id, &store).inode;
    let mut subtree = store.subtree(inode("docs")).unwrap();
    subtree.sort_unstable();
    let mut expected = vec![inode("docs"), inode("sub"), inode("deep"), inode("top")];
    expected.sort_unstable();
    assert_eq!(subtree, expected);
    assert_eq!(store.subtree(inode("top")).unwrap(), [inode("top")]);
}

#[test]
fn a_trashed_folder_takes_its_subtree_and_restoring_brings_it_back() {
    let mut store = loaded(vec![
        folder("f", "Docs", ROOT_ID, 1),
        folder("sub", "Sub", "f", 2),
        file("deep", "deep.pdf", "sub", 3),
    ]);
    let mut trashed = folder("f", "Docs", ROOT_ID, 1);
    trashed.trashed = true;
    change(RemoteChange::Changed(trashed), &mut store);
    assert_eq!(listing(ROOT_INODE, &store), Vec::<String>::new());
    assert!(store.get_by_file_id("f").unwrap().is_none());

    change(
        RemoteChange::Changed(folder("f", "Docs", ROOT_ID, 1)),
        &mut store,
    );
    let f = store.get_by_file_id("f").unwrap().unwrap().inode;
    assert_eq!(listing(f, &store), ["Sub"]);
    let sub = store.get_by_file_id("sub").unwrap().unwrap().inode;
    assert_eq!(listing(sub, &store), ["deep.pdf"]);
}

/// "Move to Trash" in Nautilus or Nemo, then a restore from the Drive trash.
/// The item leaves the desktop trash, with its `.trashinfo` note.
#[test]
fn an_item_restored_on_drive_leaves_the_desktop_trash() {
    let mut store = loaded(vec![
        folder("docs", "Documents", ROOT_ID, 1),
        file("apk", "app.apk", "docs", 2),
        file("other", "other.pdf", "docs", 3),
    ]);
    let (files, info) = desktop_trash(&mut store);
    let docs = node("docs", &store).inode;
    let apk = node("apk", &store).inode;
    for (id, name) in [("apk", "app.apk"), ("other", "other.pdf")] {
        let inode = node(id, &store).inode;
        store.rename_local(inode, name, files).unwrap();
        store
            .create_local(NodeKind::File, &format!("{name}.trashinfo"), info)
            .unwrap();
    }
    // The uploader moved both to the Drive trash; then app.apk is restored there.
    store.clear_tombstone("apk").unwrap();
    store.clear_tombstone("other").unwrap();
    let outcome = change(
        RemoteChange::Changed(file("apk", "app.apk", "docs", 4)),
        &mut store,
    );

    assert_eq!(listing(docs, &store), ["app.apk"]);
    assert_eq!(listing(files, &store), ["other.pdf"]);
    assert_eq!(listing(info, &store), ["other.pdf.trashinfo"]);
    let back = node("apk", &store);
    assert_eq!(back.inode, apk, "the same file, with its cached content");
    assert!(!back.ignored && !back.local_only && !back.dirty_content);
    assert_eq!(store.tombstones().unwrap(), []);
    for (parent, name) in [(files, "app.apk"), (info, "app.apk.trashinfo")] {
        assert!(outcome.invalidations.contains(&Invalidation::Entry {
            name: name.to_owned(),
            parent,
        }));
    }
}

#[test]
fn cache_accounting() {
    let mut store = loaded(vec![
        file("a", "a.pdf", ROOT_ID, 1),
        file("b", "b.pdf", ROOT_ID, 2),
    ]);
    let mut a_item = file("a", "a.pdf", ROOT_ID, 1);
    a_item.md5 = Some("m1".into());
    change(RemoteChange::Changed(a_item.clone()), &mut store);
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
    change(RemoteChange::Changed(a_item), &mut store);
    assert!(
        !store.get(a.inode).unwrap().unwrap().is_cached(),
        "stale after a remote edit"
    );

    store.clear_cached(a.inode).unwrap();
    assert_eq!(store.cache_usage().unwrap(), 50);
    let outcome = change(
        RemoteChange::Removed {
            file_id: "b".into(),
        },
        &mut store,
    );
    assert_eq!(outcome.dropped_blobs, [b.inode]);
}

fn change(change: RemoteChange, store: &mut Store) -> ApplyOutcome {
    store.apply_changes(&[change], "t").unwrap()
}

fn check_invariants(
    before: &HashMap<Inode, (Inode, String, String)>,
    model: &[ModelItem],
    store: &Store,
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
            derives_from(base, local),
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
        let (new_parent, new_local) = match after.get(inode) {
            Some((new_parent, new_local, _)) => (new_parent, new_local),
            _ => {
                continue; // deleted
            }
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

/// Every visible node's effective pin must equal the one recomputed from its ancestors, and
/// nothing invisible may be pinned.
fn check_pins(ids: &[String], store: &Store) -> std::result::Result<(), TestCaseError> {
    let root = store.get(ROOT_INODE).unwrap().unwrap();
    let mut queue = vec![(root.inode, root.pin == Pin::Pinned)];
    prop_assert_eq!(root.pinned, root.pin == Pin::Pinned);
    let mut visited = HashSet::new();
    while let Some((dir, dir_pinned)) = queue.pop() {
        for child in store.children(dir).unwrap() {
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
        RemoteChange::Changed(folder("later", "New", ROOT_ID, 1)),
        &mut store,
    );
    let parent = store.get_by_file_id("later").unwrap().unwrap().inode;
    assert_eq!(listing(parent, &store), ["c.pdf"]);
}

#[test]
fn deleting_the_original_keeps_duplicate_names_stable() {
    let mut store = loaded(vec![
        file("a", "rapport.pdf", ROOT_ID, 1),
        file("b", "rapport.pdf", ROOT_ID, 2),
    ]);
    change(
        RemoteChange::Removed {
            file_id: "a".into(),
        },
        &mut store,
    );
    assert_eq!(local_name("b", &store).unwrap(), "rapport (2).pdf");
    assert_eq!(listing(ROOT_INODE, &store), ["rapport (2).pdf"]);
}

/// The desktop trash of the mount: `.Trash-1000/files` and `.Trash-1000/info`.
fn desktop_trash(store: &mut Store) -> (Inode, Inode) {
    let trash = store
        .create_local(NodeKind::Directory, ".Trash-1000", ROOT_INODE)
        .unwrap();
    let files = store
        .create_local(NodeKind::Directory, "files", trash.inode)
        .unwrap();
    let info = store
        .create_local(NodeKind::Directory, "info", trash.inode)
        .unwrap();
    (files.inode, info.inode)
}

/// The signals of the daemon come from the journal: each write to the nodes must be in it.
#[test]
fn each_write_to_the_nodes_is_in_the_journal() {
    let mut store = loaded(vec![
        folder("d", "D", ROOT_ID, 1),
        file("f", "f.pdf", "d", 2),
        file("g", "g.pdf", ROOT_ID, 3),
    ]);
    let changed = Arc::new(Notify::new());
    store.notify_changes(Arc::clone(&changed));
    store.take_changed();
    let inode = |id: &str, store: &Store| store.get_by_file_id(id).unwrap().unwrap().inode;
    let (d, f, g) = (inode("d", &store), inode("f", &store), inode("g", &store));

    store.set_pin(d, Pin::Pinned).unwrap();
    assert_eq!(store.take_changed(), [d, f], "the folder and what it holds");
    assert!(
        changed.notified().now_or_never().is_some(),
        "a write wakes the reader"
    );
    store.set_cached(f, "v2", 10).unwrap();
    assert_eq!(store.take_changed(), [f]);
    store.touch(f).unwrap();
    assert_eq!(
        store.take_changed(),
        [],
        "an access changes nothing that a client shows"
    );
    store.clear_cached(f).unwrap();
    assert_eq!(store.take_changed(), [f]);
    store.set_modified(f, SystemTime::now()).unwrap();
    assert_eq!(store.take_changed(), [f]);
    store.local_write(f, SystemTime::now(), 4).unwrap();
    assert_eq!(store.take_changed(), [f]);
    store
        .finish_upload(f, &file("f", "f.pdf", "d", 4), None)
        .unwrap();
    assert_eq!(store.take_changed(), [f]);
    store.rename_local(g, "h.pdf", d).unwrap();
    assert!(store.take_changed().contains(&g));
    store.finish_rename(g, &file("g", "h.pdf", "d", 5)).unwrap();
    assert_eq!(store.take_changed(), [g]);

    let new = store
        .create_local(NodeKind::File, "new.txt", ROOT_INODE)
        .unwrap()
        .inode;
    assert_eq!(store.take_changed(), [new]);
    store.replace_content(new, g).unwrap();
    assert_eq!(
        store.take_changed(),
        [g, new],
        "the target goes, the source takes its place"
    );
    store.split_conflict("f (conflict).pdf", f).unwrap();
    assert!(store.take_changed().contains(&f));
    store.delete_local(new).unwrap();
    assert_eq!(store.take_changed(), [new]);

    store
        .apply_changes(
            &[RemoteChange::Changed(file("r", "r.pdf", ROOT_ID, 6))],
            "t1",
        )
        .unwrap();
    let r = inode("r", &store);
    assert_eq!(store.take_changed(), [r]);
    store
        .apply_remote(&[RemoteChange::Removed {
            file_id: "r".to_owned(),
        }])
        .unwrap();
    assert_eq!(store.take_changed(), [r]);
    store.finish_resync("t2", &[]).unwrap();
    assert_eq!(
        store.take_changed(),
        Vec::<Inode>::new(),
        "no difference, no write"
    );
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
                    Some(RemoteChange::Changed(item(&id, mime, &id, &parent, seq)))
                }
                _ if items.is_empty() => None,
                PinOp::Move { parent, target } => {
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
                        RemoteChange::Changed(item(id, mime_of(*is_folder), id, &parent, seq))
                    })
                }
                PinOp::Pin { pin, target } => {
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
            check_pins(&ids, &store)?;
        }
    }
}

fn file(id: &str, name: &str, parent: &str, seq: u64) -> RemoteItem {
    item(id, PDF, name, parent, seq)
}

fn folder(id: &str, name: &str, parent: &str, seq: u64) -> RemoteItem {
    item(id, FOLDER_MIME, name, parent, seq)
}

fn folder_id(index: usize) -> String {
    if index == 0 {
        return ROOT_ID.to_owned();
    }
    format!("folder{index}")
}

#[test]
fn google_docs_are_link_files() {
    let store = loaded(vec![item(
        "doc",
        "application/vnd.google-apps.document",
        "Plan",
        ROOT_ID,
        1,
    )]);
    let doc = store.get_by_file_id("doc").unwrap().unwrap();
    assert_eq!(doc.local_name.as_deref(), Some("Plan.gdoc"));
    assert_eq!(doc.kind, NodeKind::GoogleDoc);
    assert_eq!(doc.size, google_doc_content("doc").len() as u64);
}

#[test]
fn initial_duplicates_are_numbered_oldest_first() {
    let store = loaded(vec![
        file("c", "rapport.pdf", ROOT_ID, 3),
        file("a", "rapport.pdf", ROOT_ID, 1),
        file("b", "rapport.pdf", ROOT_ID, 2),
    ]);
    assert_eq!(local_name("a", &store).unwrap(), "rapport.pdf");
    assert_eq!(local_name("b", &store).unwrap(), "rapport (2).pdf");
    assert_eq!(local_name("c", &store).unwrap(), "rapport (3).pdf");
    let node = store.get_by_file_id("b").unwrap().unwrap();
    assert_eq!(node.name, "rapport.pdf", "the Drive name is never altered");
}

#[test]
fn inodes_are_never_reused() {
    let mut store = loaded(vec![file("a", "a.pdf", ROOT_ID, 1)]);
    let first = store.get_by_file_id("a").unwrap().unwrap().inode;
    change(
        RemoteChange::Removed {
            file_id: "a".into(),
        },
        &mut store,
    );
    change(
        RemoteChange::Changed(file("b", "b.pdf", ROOT_ID, 2)),
        &mut store,
    );
    assert!(store.get_by_file_id("b").unwrap().unwrap().inode > first);
}

#[test]
fn items_outside_my_drive_are_ignored() {
    let store = loaded(
        vec![
            file("mine", "mine.pdf", ROOT_ID, 1),
            file("shared", "shared.pdf", "someone-elses-folder", 2),
            file("trashed", "gone.pdf", ROOT_ID, 3),
        ]
        .into_iter()
        .map(|mut i| {
            i.trashed = i.id == "trashed";
            i
        })
        .collect(),
    );
    assert_eq!(listing(ROOT_INODE, &store), ["mine.pdf"]);
    assert!(store.get_by_file_id("shared").unwrap().is_none());
}

fn listing(parent: Inode, store: &Store) -> Vec<String> {
    let mut names: Vec<_> = store
        .children(parent)
        .unwrap()
        .into_iter()
        .filter_map(|n| n.local_name)
        .collect();
    names.sort();
    names
}

fn loaded(items: Vec<RemoteItem>) -> Store {
    let mut store = Store::open_in_memory().unwrap();
    store.load_initial("t0", items, ROOT_ID).unwrap();
    store
}

fn local_name(file_id: &str, store: &Store) -> Option<String> {
    store
        .get_by_file_id(file_id)
        .unwrap()
        .and_then(|n| n.local_name)
}

#[test]
fn metadata_updates_keep_the_inode_and_the_name() {
    let mut store = loaded(vec![file("a", "a.pdf", ROOT_ID, 1)]);
    let before = store.get_by_file_id("a").unwrap().unwrap();
    let mut updated = file("a", "a.pdf", ROOT_ID, 1);
    updated.md5 = Some("new".into());
    let outcome = change(RemoteChange::Changed(updated), &mut store);
    let after = store.get_by_file_id("a").unwrap().unwrap();
    assert_eq!(after.inode, before.inode);
    assert_eq!(after.local_name, before.local_name);
    assert_eq!(outcome.invalidations, [Invalidation::Inode(before.inode)]);
}

fn mime_of(is_folder: bool) -> &'static str {
    if is_folder {
        return FOLDER_MIME;
    }
    PDF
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
        store.load_initial("0", vec![folder("folder1", "f1", ROOT_ID, 0), folder("folder2", "f2", ROOT_ID, 0)], ROOT_ID).unwrap();

        let mut model: Vec<ModelItem> = Vec::new();
        let mut seq = 0;
        for op in ops {
            seq += 1;
            let before = snapshot(&store);
            let (change, touched) = match op {
                Op::Create { name, parent } => {
                    let m = ModelItem { id: format!("file{seq}"), parent, name, created: seq };
                    let change = RemoteChange::Changed(to_remote(&m));
                    let id = m.id.clone();
                    model.push(m);
                    (change, Some(id))
                }
                Op::Rename { .. } | Op::Move { .. } | Op::Delete { .. } if model.is_empty() => continue,
                Op::Rename { name, target } => {
                    let index = target % model.len();
                    let m = &mut model[index];
                    m.name = name;
                    (RemoteChange::Changed(to_remote(m)), Some(m.id.clone()))
                }
                Op::Move { parent, target } => {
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
            check_invariants(&before, &model, &store, touched.as_deref())?;
        }

        // Persistence: reopening yields exactly the same names.
        let expected = snapshot(&store);
        drop(store);
        let reopened = Store::open(&path).unwrap();
        prop_assert_eq!(snapshot(&reopened), expected);
    }
}

fn node(file_id: &str, store: &Store) -> Node {
    store.get_by_file_id(file_id).unwrap().unwrap()
}

#[test]
fn online_only_is_an_exception_until_the_folder_is_pinned_again() {
    let mut store = pinned_tree();
    let docs = node("docs", &store).inode;
    store.set_pin(docs, Pin::Pinned).unwrap();
    store
        .set_pin(node("sub", &store).inode, Pin::OnlineOnly)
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
    prop_oneof![
        3 => (0..FOLDERS, 0..NAMES.len()).prop_map(|(parent, name)| Op::Create { name, parent }),
        2 => (any::<usize>(), 0..NAMES.len()).prop_map(|(target, name)| Op::Rename { name, target }),
        1 => (any::<usize>(), 0..FOLDERS).prop_map(|(target, parent)| Op::Move { parent, target }),
        1 => any::<usize>().prop_map(|target| Op::Delete { target }),
    ]
}

#[test]
fn paths_are_resolved_through_local_names() {
    let mut store = loaded(vec![
        folder("f", "Docs", ROOT_ID, 1),
        file("a", "r.pdf", "f", 2),
        file("b", "r.pdf", "f", 3),
    ]);
    let b = store.get_by_file_id("b").unwrap().unwrap().inode;
    assert_eq!(store.path_of(b).unwrap().unwrap(), ["Docs", "r (2).pdf"]);
    assert_eq!(
        store.path_of(ROOT_INODE).unwrap().unwrap(),
        Vec::<String>::new()
    );
    change(
        RemoteChange::Changed(file("b", "r.pdf", "elsewhere", 3)),
        &mut store,
    );
    assert_eq!(store.path_of(b).unwrap(), None, "detached");
}

#[test]
fn pending_items_give_the_errors_of_the_tree_walk() {
    // A silent skip would leave the item out of each pass, with no error in the status.
    let mut store = loaded(vec![
        folder("f", "F", ROOT_ID, 1),
        file("a", "a.pdf", "f", 2),
    ]);
    let (a, f) = (node("a", &store).inode, node("f", &store).inode);
    store.rename_local(a, "b.pdf", f).unwrap();
    store
        .conn
        .execute(
            "UPDATE nodes SET parent_inode = 'bad' WHERE inode = ?1",
            [f],
        )
        .unwrap();
    assert!(store.pending_renames().is_err());
}

#[test]
fn pending_renames_hold_the_drive_items_renamed_locally() {
    let mut store = loaded(vec![file("a", "a.pdf", ROOT_ID, 1)]);
    let a = node("a", &store).inode;
    let new = store
        .create_local(NodeKind::File, "new.txt", ROOT_INODE)
        .unwrap();
    store.rename_local(a, "b.pdf", ROOT_INODE).unwrap();
    store
        .rename_local(new.inode, "new2.txt", ROOT_INODE)
        .unwrap();
    let renames: Vec<Inode> = store
        .pending_renames()
        .unwrap()
        .iter()
        .map(|n| n.inode)
        .collect();
    // A local-only file goes to Drive with its new name: it is an upload, not a rename.
    assert_eq!(renames, [a]);
}

#[test]
fn pending_uploads_wait_until_the_last_write_is_old_enough() {
    let mut store = loaded(vec![]);
    let new = store
        .create_local(NodeKind::File, "new.txt", ROOT_INODE)
        .unwrap();
    let uploads = |idle_since: SystemTime| -> Vec<Inode> {
        store
            .pending_uploads(idle_since)
            .unwrap()
            .iter()
            .map(|n| n.inode)
            .collect()
    };
    let hour = std::time::Duration::from_secs(3600);
    assert_eq!(uploads(SystemTime::now() - hour), Vec::<Inode>::new());
    assert_eq!(uploads(SystemTime::now() + hour), [new.inode]);
}

fn pin_op() -> impl Strategy<Value = PinOp> {
    prop_oneof![
        2 => any::<usize>().prop_map(|parent| PinOp::Folder { parent }),
        3 => any::<usize>().prop_map(|parent| PinOp::File { parent }),
        2 => (any::<usize>(), any::<usize>()).prop_map(|(target, parent)| PinOp::Move { parent, target }),
        3 => (any::<usize>(), 0u8..3).prop_map(|(target, pin)| PinOp::Pin { pin, target }),
        1 => any::<usize>().prop_map(|target| PinOp::Delete { target }),
    ]
}

#[test]
fn pinned_content_tracking_and_eviction_exclusion() {
    let mut store = pinned_tree();
    store
        .set_pin(node("docs", &store).inode, Pin::Pinned)
        .unwrap();
    let mut missing: Vec<_> = store
        .pinned_missing()
        .unwrap()
        .into_iter()
        .map(|n| n.file_id)
        .collect();
    missing.sort();
    assert_eq!(missing, ["deep", "top"]);

    let deep = node("deep", &store);
    store
        .set_cached(deep.inode, &deep.content_key().unwrap(), 10)
        .unwrap();
    let outside = node("outside", &store);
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

    let mut edited = file("deep", "deep.pdf", "sub", 3);
    edited.md5 = Some("changed".into());
    change(RemoteChange::Changed(edited), &mut store);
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
    let docs = node("docs", &store).inode;
    let subtree: Vec<_> = store
        .cached_in_subtree(docs)
        .unwrap()
        .into_iter()
        .map(|e| e.file_id)
        .collect();
    assert_eq!(subtree, ["deep"]);
}

fn pinned_tree() -> Store {
    loaded(vec![
        folder("docs", "Documents", ROOT_ID, 1),
        folder("sub", "Sub", "docs", 2),
        file("deep", "deep.pdf", "sub", 3),
        file("top", "top.pdf", "docs", 4),
        file("outside", "outside.pdf", ROOT_ID, 5),
    ])
}

#[test]
fn pinning_a_folder_pins_everything_inside_and_new_arrivals() {
    let mut store = pinned_tree();
    store
        .set_pin(node("docs", &store).inode, Pin::Pinned)
        .unwrap();
    for id in ["docs", "sub", "deep", "top"] {
        assert!(node(id, &store).pinned, "{id} should be pinned");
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
        RemoteChange::Changed(file("deep", "deep.pdf", ROOT_ID, 3)),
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
        folder("f", "Documents", ROOT_ID, 1),
        file("a", "a.pdf", ROOT_ID, 2),
    ]);
    let f = store.get_by_file_id("f").unwrap().unwrap().inode;

    let outcome = change(
        RemoteChange::Changed(file("a", "b.pdf", ROOT_ID, 2)),
        &mut store,
    );
    assert_eq!(listing(ROOT_INODE, &store), ["Documents", "b.pdf"]);
    assert!(outcome.invalidations.contains(&Invalidation::Entry {
        parent: ROOT_INODE,
        name: "a.pdf".into()
    }));

    let outcome = change(
        RemoteChange::Changed(file("a", "b.pdf", "f", 2)),
        &mut store,
    );
    assert_eq!(listing(ROOT_INODE, &store), ["Documents"]);
    assert_eq!(listing(f, &store), ["b.pdf"]);
    assert!(outcome.invalidations.contains(&Invalidation::Inode(f)));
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
        node("outside", &store).pinned,
        "the whole drive can be pinned"
    );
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

#[test]
fn state_survives_reopening_and_rejects_another_account() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.db");
    {
        let mut store = Store::open(&path).unwrap();
        store
            .load_initial(
                "tok",
                vec![
                    file("a", "r.pdf", ROOT_ID, 1),
                    file("b", "r.pdf", ROOT_ID, 2),
                ],
                ROOT_ID,
            )
            .unwrap();
    }
    let mut store = Store::open(&path).unwrap();
    assert!(store.is_initialised().unwrap());
    assert_eq!(store.change_token().unwrap().as_deref(), Some("tok"));
    assert_eq!(local_name("b", &store).unwrap(), "r (2).pdf");
    assert!(matches!(
        store.load_initial("x", vec![], "other-root"),
        Err(StoreError::RootMismatch { .. })
    ));
}

#[test]
fn states_of_older_versions_send_the_desktop_trash_to_the_drive_trash() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.db");
    {
        let mut store = Store::open(&path).unwrap();
        store
            .load_initial("t0", vec![file("apk", "app.apk", ROOT_ID, 1)], ROOT_ID)
            .unwrap();
        let trash = store
            .create_local(NodeKind::Directory, ".Trash-1000", ROOT_INODE)
            .unwrap();
        let files = store
            .create_local(NodeKind::Directory, "files", trash.inode)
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

#[test]
fn suffixes_never_reuse_a_siblings_genuine_name() {
    let mut store = loaded(vec![
        file("x", "x", ROOT_ID, 1),
        file("m", "x (2)", ROOT_ID, 2),
        file("g", "x (2)", ROOT_ID, 3),
    ]);
    assert_eq!(local_name("g", &store).unwrap(), "x (2) (2)");
    change(
        RemoteChange::Removed {
            file_id: "m".into(),
        },
        &mut store,
    );
    // "x (2)" is free again, but it is the genuine name of "g": a duplicate of "x" skips it.
    change(
        RemoteChange::Changed(file("d", "x", ROOT_ID, 4)),
        &mut store,
    );
    assert_eq!(local_name("d", &store).unwrap(), "x (3)");
}

#[test]
fn the_genuine_name_wins_over_a_disambiguated_one() {
    let mut store = loaded(vec![
        file("a", "rapport.pdf", ROOT_ID, 1),
        file("b", "rapport.pdf", ROOT_ID, 2),
    ]);
    let b = store.get_by_file_id("b").unwrap().unwrap();
    let outcome = change(
        RemoteChange::Changed(file("real", "rapport (2).pdf", ROOT_ID, 3)),
        &mut store,
    );
    assert_eq!(local_name("real", &store).unwrap(), "rapport (2).pdf");
    assert_eq!(local_name("b", &store).unwrap(), "rapport (3).pdf");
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

fn to_remote(m: &ModelItem) -> RemoteItem {
    file(&m.id, NAMES[m.name], &folder_id(m.parent), m.created)
}

#[test]
fn trashed_and_restored_folders_recover_their_pin() {
    let mut store = pinned_tree();
    store
        .set_pin(node("docs", &store).inode, Pin::Pinned)
        .unwrap();
    let mut trashed = folder("sub", "Sub", "docs", 2);
    trashed.trashed = true;
    change(RemoteChange::Changed(trashed), &mut store);
    assert!(!node("deep", &store).pinned, "detached content is not kept");
    change(
        RemoteChange::Changed(folder("sub", "Sub", "docs", 2)),
        &mut store,
    );
    assert!(node("deep", &store).pinned);
}
