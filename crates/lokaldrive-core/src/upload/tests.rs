use std::time::SystemTime;

use futures_util::FutureExt as _;

use super::*;
use crate::remote::NodeKind;
use crate::store::{Inode, ROOT_INODE};
use crate::sync::{initial_sync, poll_changes};
use crate::testing::{FakeDrive, ROOT_ID};

struct Fixture {
    _dir: tempfile::TempDir,
    changed: Arc<Notify>,
    docs_id: String,
    downloads: Arc<Downloads<FakeDrive>>,
    drive: Arc<FakeDrive>,
    store: Arc<Mutex<Store>>,
    uploader: Uploader<FakeDrive>,
}

impl Fixture {
    /// Opening a file for writing downloads it first: that sets the base version.
    async fn cache(&self, path: &[&str]) {
        let node = self.node(path);
        self.downloads.ensure_cached(&node).await.unwrap();
    }

    fn create(&self, kind: NodeKind, name: &str, parent: Inode) -> Inode {
        let node = self
            .store
            .lock()
            .unwrap()
            .create_local(kind, name, parent)
            .unwrap();
        if kind == NodeKind::File {
            std::fs::write(self.downloads.blob_path(node.inode), b"").unwrap();
        }
        node.inode
    }

    fn inode(&self, path: &[&str]) -> Inode {
        self.node(path).inode
    }

    fn node(&self, path: &[&str]) -> Node {
        self.store.lock().unwrap().resolve(path).unwrap().unwrap()
    }

    fn pending(&self) -> crate::store::PendingStats {
        self.store.lock().unwrap().pending_stats().unwrap()
    }

    async fn poll(&self) {
        poll_changes(&*self.drive, &self.store).await.unwrap();
    }

    fn remote_names(&self, parent: &str) -> Vec<String> {
        self.drive
            .children(parent)
            .into_iter()
            .map(|i| i.name)
            .collect()
    }

    /// What the filesystem does on a write.
    fn write(&self, data: &[u8], inode: Inode) {
        std::fs::write(self.downloads.blob_path(inode), data).unwrap();
        self.store
            .lock()
            .unwrap()
            .local_write(inode, SystemTime::now(), data.len() as u64)
            .unwrap();
    }
}

impl Fixture {
    /// What Nautilus and Nemo do on "Move to Trash": a `.Trash-1000/files` folder at the root
    /// of the filesystem, then a rename into it.
    fn move_to_trash(&self, path: &[&str]) -> Result<(), crate::store::StoreError> {
        // Bound first: the store lock must be released before `create` takes it.
        let existing = self
            .store
            .lock()
            .unwrap()
            .resolve(&[".Trash-1000", "files"])
            .unwrap();
        let files = existing.map_or_else(
            || {
                let trash = self.create(NodeKind::Directory, ".Trash-1000", ROOT_INODE);
                self.create(NodeKind::Directory, "files", trash)
            },
            |node| node.inode,
        );
        let node = self.node(path);
        let name = node.local_name.unwrap();
        self.store
            .lock()
            .unwrap()
            .rename_local(node.inode, &name, files)
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_confirmation_covers_only_the_deletions_it_counted() {
    let f = fixture().await;
    let docs = f.inode(&["Documents"]);
    let names = ["w", "x", "y", "z"];
    for name in names {
        let inode = f.create(NodeKind::File, name, docs);
        f.write(name.as_bytes(), inode);
    }
    f.uploader.pass().await;
    let nodes: Vec<_> = names.iter().map(|n| f.node(&["Documents", n])).collect();
    let delete = |node: &crate::store::Node| {
        f.store.lock().unwrap().delete_local(node.inode).unwrap();
    };
    nodes[1..].iter().for_each(delete);
    f.uploader.pass().await;
    assert_eq!(f.uploader.report().deletions_paused, Some(3));

    // The user confirms the 3 deletions shown; one more comes before the next pass.
    f.uploader.confirm_deletions(3);
    delete(&nodes[0]);
    f.uploader.pass().await;
    assert_eq!(f.uploader.report().deletions_paused, Some(4));
    assert!(
        nodes
            .iter()
            .all(|n| !f.drive.item(&n.file_id).unwrap().trashed),
        "nothing trashed yet"
    );

    f.uploader.confirm_deletions(4);
    f.uploader.pass().await;
    assert_eq!(f.uploader.report().deletions_paused, None);
    assert!(
        nodes
            .iter()
            .all(|n| f.drive.item(&n.file_id).unwrap().trashed)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_deleted_item_is_not_resurrected_before_the_trash_is_sent() {
    let f = fixture().await;
    let a = f.node(&["Documents", "a.txt"]);
    f.store.lock().unwrap().delete_local(a.inode).unwrap();
    f.drive.rename(&a.file_id, "renamed remotely.txt");
    f.poll().await;
    crate::sync::full_resync(&*f.drive, &f.store).await.unwrap();
    assert!(
        f.store
            .lock()
            .unwrap()
            .get_by_file_id(&a.file_id)
            .unwrap()
            .is_none()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_folder_moved_to_the_desktop_trash_counts_as_one_deletion() {
    let f = fixture().await;
    let docs = f.inode(&["Documents"]);
    let project = f.create(NodeKind::Directory, "Projet", docs);
    for name in ["x", "y", "z"] {
        let inode = f.create(NodeKind::File, name, project);
        f.write(name.as_bytes(), inode);
    }
    f.uploader.pass().await;
    let project_id = f.node(&["Documents", "Projet"]).file_id;

    f.move_to_trash(&["Documents", "Projet"]).unwrap();
    f.uploader.pass().await;
    // Below the limit of 2: Drive trashes the folder with its content.
    assert_eq!(f.uploader.report().deletions_paused, None);
    assert!(f.drive.item(&project_id).unwrap().trashed);
    let inside = f.node(&[".Trash-1000", "files", "Projet", "x"]);
    assert!(inside.ignored && inside.local_only);
    // New items in the desktop trash (its .trashinfo files) stay local too.
    let info = f.create(NodeKind::Directory, "info", f.inode(&[".Trash-1000"]));
    let note = f.create(NodeKind::File, "Projet.trashinfo", info);
    f.write(b"[Trash Info]", note);
    f.uploader.pass().await;
    assert_eq!(f.pending(), crate::store::PendingStats::default());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_higher_deletion_limit_applies_at_once() {
    let f = fixture().await;
    let docs = f.inode(&["Documents"]);
    for name in ["x", "y", "z"] {
        let inode = f.create(NodeKind::File, name, docs);
        f.write(name.as_bytes(), inode);
    }
    f.uploader.pass().await;
    for name in ["x", "y", "z"] {
        let node = f.node(&["Documents", name]);
        f.store.lock().unwrap().delete_local(node.inode).unwrap();
    }
    f.uploader.pass().await;
    assert_eq!(f.uploader.report().deletions_paused, Some(3), "limit of 2");
    f.uploader.set_max_delete(10);
    f.uploader.pass().await;
    assert_eq!(f.uploader.report().deletions_paused, None);
    assert_eq!(f.pending().deletions, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pending_local_rename_wins_over_a_remote_one() {
    let f = fixture().await;
    let a = f.node(&["Documents", "a.txt"]);
    f.store
        .lock()
        .unwrap()
        .rename_local(a.inode, "local.txt", a.parent_inode.unwrap())
        .unwrap();
    f.drive.rename(&a.file_id, "remote.txt");
    f.poll().await;
    assert_eq!(f.node(&["Documents", "local.txt"]).inode, a.inode);
    f.uploader.pass().await;
    assert_eq!(f.drive.item(&a.file_id).unwrap().name, "local.txt");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_sent_deletion_wakes_the_events_task() {
    let f = fixture().await;
    let docs = f.inode(&["Documents"]);
    let inode = f.create(NodeKind::File, "gone.txt", docs);
    f.write(b"gone", inode);
    f.uploader.pass().await;
    f.store.lock().unwrap().delete_local(inode).unwrap();
    let woken = || f.changed.notified().now_or_never().is_some();
    let _ = woken();

    f.uploader.pass().await;
    assert_eq!(f.pending().deletions, 0);
    assert!(woken(), "the count of pending deletions changed");
    f.uploader.pass().await;
    assert!(!woken(), "nothing sent: nothing new to show");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_atomic_save_from_a_drive_file_trashes_the_source() {
    let f = fixture().await;
    f.cache(&["Documents", "a.txt"]).await;
    let docs = f.inode(&["Documents"]);
    let a = f.node(&["Documents", "a.txt"]);
    let source = f.create(NodeKind::File, "b.txt", docs);
    f.write(b"new content", source);
    f.uploader.pass().await;
    let b = f.node(&["Documents", "b.txt"]);
    f.store
        .lock()
        .unwrap()
        .replace_content(b.inode, a.inode)
        .unwrap();

    f.uploader.pass().await;
    assert_eq!(f.drive.content(&a.file_id).unwrap(), b"new content");
    assert!(
        f.drive.item(&b.file_id).unwrap().trashed,
        "the source goes to the Drive trash"
    );
    assert_eq!(f.remote_names(&f.docs_id), ["a.txt"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn atomic_saves_update_the_original_file() {
    let f = fixture().await;
    f.cache(&["Documents", "a.txt"]).await;
    let docs = f.inode(&["Documents"]);
    let a = f.node(&["Documents", "a.txt"]);
    // Editor: write a temporary file, then rename it over the original.
    let temp = f.create(NodeKind::File, ".a.txt.tmp123", docs);
    f.write(b"saved atomically", temp);
    f.store
        .lock()
        .unwrap()
        .replace_content(temp, a.inode)
        .unwrap();
    let saved = f.node(&["Documents", "a.txt"]);
    assert_eq!(
        saved.inode, temp,
        "the name now designates the temporary file's inode"
    );
    assert_eq!(saved.file_id, a.file_id, "with the original Drive identity");

    f.uploader.pass().await;
    assert_eq!(f.drive.content(&a.file_id).unwrap(), b"saved atomically");
    assert_eq!(
        f.drive.writes(),
        [format!("update:{}", a.file_id)],
        "no temporary file on Drive"
    );
    assert_eq!(f.remote_names(&f.docs_id), ["a.txt"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn deletions_go_to_the_trash_and_mass_deletions_wait_for_confirmation() {
    let f = fixture().await;
    let docs = f.inode(&["Documents"]);
    let mut ids = Vec::new();
    for name in ["x", "y", "z"] {
        let inode = f.create(NodeKind::File, name, docs);
        f.write(name.as_bytes(), inode);
    }
    f.uploader.pass().await;
    for name in ["x", "y", "z"] {
        let node = f.node(&["Documents", name]);
        ids.push(node.file_id);
        f.store.lock().unwrap().delete_local(node.inode).unwrap();
    }
    f.uploader.pass().await;
    assert_eq!(f.uploader.report().deletions_paused, Some(3));
    assert!(
        ids.iter().all(|id| !f.drive.item(id).unwrap().trashed),
        "nothing trashed yet"
    );

    f.uploader.confirm_deletions(3);
    f.uploader.pass().await;
    assert_eq!(f.uploader.report().deletions_paused, None);
    assert!(
        ids.iter().all(|id| f.drive.item(id).unwrap().trashed),
        "in the Drive trash"
    );
    assert_eq!(f.pending().deletions, 0);
    // Not resurrected by the change log or a full resync.
    f.poll().await;
    crate::sync::full_resync(&*f.drive, &f.store).await.unwrap();
    assert!(
        f.store
            .lock()
            .unwrap()
            .resolve(&["Documents", "x"])
            .unwrap()
            .is_none()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn editor_temporary_files_never_reach_drive() {
    let f = fixture().await;
    let docs = f.inode(&["Documents"]);
    for name in [".~lock.a.odt#", "a.txt~", ".a.txt.swp", "4913"] {
        let inode = f.create(NodeKind::File, name, docs);
        f.write(b"temp", inode);
    }
    f.uploader.pass().await;
    assert_eq!(f.drive.writes(), Vec::<String>::new());
    assert_eq!(f.pending(), crate::store::PendingStats::default());
}

#[tokio::test(flavor = "multi_thread")]
async fn edits_on_both_sides_produce_a_conflict_copy() {
    let f = fixture().await;
    f.cache(&["Documents", "a.txt"]).await;
    let a = f.node(&["Documents", "a.txt"]);
    f.write(b"local edit", a.inode);
    f.drive.update_content(b"remote edit", &a.file_id);
    f.poll().await;
    // The pending local content is still what the filesystem shows.
    assert_eq!(f.node(&["Documents", "a.txt"]).size, 10);

    let outcome = f.uploader.pass().await;
    let report = f.uploader.report();
    assert_eq!(report.conflicts.len(), 1);
    let copy_name = &report.conflicts[0];
    // `a (conflict laptop 2026-12-03 14h05).txt`: the local date and time.
    let date = copy_name
        .strip_prefix("a (conflict laptop ")
        .and_then(|rest| rest.strip_suffix(").txt"))
        .unwrap_or_default();
    let shape: String = date
        .chars()
        .map(|c| match c {
            '0'..='9' => '9',
            other => other,
        })
        .collect();
    assert_eq!(shape, "9999-99-99 99h99", "{copy_name}");
    assert_ne!(outcome.invalidations, []);

    // The original keeps the remote edit, the copy holds the local one: nothing lost.
    assert_eq!(f.drive.content(&a.file_id).unwrap(), b"remote edit");
    let copy = f.node(&["Documents", copy_name]);
    assert_eq!(copy.inode, a.inode, "the local file keeps its inode");
    assert_eq!(f.drive.content(&copy.file_id).unwrap(), b"local edit");
    let original = f.node(&["Documents", "a.txt"]);
    assert_eq!(original.file_id, a.file_id);
    assert_ne!(original.inode, a.inode);
    assert_eq!(original.size, 11);
    let mut names = f.remote_names(&f.docs_id);
    names.sort();
    assert_eq!(names.len(), 2);
}

/// Waits until `check` holds, for 5 s at most.
async fn eventually(check: impl Fn() -> bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !check() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "still not true after 5 s"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn files_being_written_wait_for_the_idle_delay() {
    let mut f = fixture().await;
    f.uploader.config.idle = Duration::from_secs(3600);
    let docs = f.inode(&["Documents"]);
    let new = f.create(NodeKind::File, "busy.txt", docs);
    f.write(b"still typing", new);
    f.uploader.pass().await;
    assert_eq!(f.pending().uploads, 1, "written just now: not uploaded yet");
}

#[tokio::test(flavor = "multi_thread")]
async fn files_deleted_remotely_with_local_edits_are_kept() {
    let f = fixture().await;
    f.cache(&["Documents", "a.txt"]).await;
    let a = f.node(&["Documents", "a.txt"]);
    f.write(b"precious", a.inode);
    f.drive.delete(&a.file_id);
    f.poll().await;
    let kept = f.node(&["Documents", "a.txt"]);
    assert!(kept.local_only, "kept locally, to be uploaded as new");

    f.uploader.pass().await;
    let uploaded = f.node(&["Documents", "a.txt"]);
    assert!(!uploaded.local_only);
    assert_ne!(uploaded.file_id, a.file_id);
    assert_eq!(f.drive.content(&uploaded.file_id).unwrap(), b"precious");
}

async fn fixture() -> Fixture {
    let drive = Arc::new(FakeDrive::default());
    let docs_id = drive.create_folder("Documents", ROOT_ID);
    drive.create_file(b"v1", "a.txt", &docs_id);
    let store = Arc::new(Mutex::new(Store::open_in_memory().unwrap()));
    initial_sync(&*drive, &store).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let downloads = Arc::new(
        Downloads::new(
            dir.path().to_path_buf(),
            tokio::runtime::Handle::current(),
            1 << 20,
            Arc::clone(&drive),
            Arc::clone(&store),
        )
        .unwrap(),
    );
    let changed = Arc::new(Notify::new());
    let uploader = Uploader::new(
        Arc::clone(&changed),
        UploaderConfig {
            device: "laptop".to_owned(),
            idle: Duration::ZERO,
            max_delete: 2,
        },
        Arc::clone(&downloads),
        Arc::clone(&drive),
        Arc::clone(&store),
    );
    Fixture {
        _dir: dir,
        changed,
        docs_id,
        downloads,
        drive,
        store,
        uploader,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn folders_deleted_remotely_with_local_work_are_recreated() {
    let f = fixture().await;
    let docs = f.inode(&["Documents"]);
    let new = f.create(NodeKind::File, "new.txt", docs);
    f.write(b"draft", new);
    f.drive.delete(&f.docs_id);
    f.poll().await;
    assert!(f.node(&["Documents"]).local_only);

    f.uploader.pass().await;
    let docs_node = f.node(&["Documents"]);
    assert_ne!(docs_node.file_id, f.docs_id);
    assert_eq!(f.remote_names(&docs_node.file_id), ["new.txt"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn local_edits_become_new_revisions() {
    let f = fixture().await;
    f.cache(&["Documents", "a.txt"]).await;
    let a = f.node(&["Documents", "a.txt"]);
    f.write(b"v2 local", a.inode);
    f.uploader.pass().await;
    assert_eq!(f.drive.content(&a.file_id).unwrap(), b"v2 local");
    assert_eq!(f.drive.writes(), [format!("update:{}", a.file_id)]);
    assert_eq!(
        f.node(&["Documents", "a.txt"]).file_id,
        a.file_id,
        "same Drive file"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn new_folders_and_files_are_created_parents_first() {
    let f = fixture().await;
    let docs = f.inode(&["Documents"]);
    let project = f.create(NodeKind::Directory, "Projet", docs);
    let sub = f.create(NodeKind::Directory, "Sub", project);
    let note = f.create(NodeKind::File, "note.txt", sub);
    f.write(b"hello", note);
    assert_eq!(f.pending().folders, 2);

    f.uploader.pass().await;
    assert_eq!(f.uploader.report().failures, []);
    let project_id = f.node(&["Documents", "Projet"]).file_id;
    let sub_id = f.node(&["Documents", "Projet", "Sub"]).file_id;
    assert_eq!(f.remote_names(&f.docs_id), ["Projet", "a.txt"]);
    assert_eq!(f.remote_names(&project_id), ["Sub"]);
    let note_node = f.node(&["Documents", "Projet", "Sub", "note.txt"]);
    assert!(!note_node.local_only && !note_node.dirty_content);
    assert!(
        note_node.is_cached(),
        "the uploaded content is the cached copy"
    );
    assert_eq!(f.drive.content(&note_node.file_id).unwrap(), b"hello");
    assert_eq!(f.drive.item(&note_node.file_id).unwrap().parents, [sub_id]);
    assert_eq!(f.pending(), crate::store::PendingStats::default());

    // The change log echoes our own writes: nothing changes locally.
    let before = f.node(&["Documents", "Projet", "Sub", "note.txt"]);
    f.poll().await;
    assert_eq!(f.node(&["Documents", "Projet", "Sub", "note.txt"]), before);
    let writes = f.drive.writes().len();
    f.uploader.pass().await;
    assert_eq!(f.drive.writes().len(), writes, "nothing left to send");
}

#[tokio::test(flavor = "multi_thread")]
async fn offline_changes_wait_and_are_sent_later() {
    let f = fixture().await;
    let docs = f.inode(&["Documents"]);
    let new = f.create(NodeKind::File, "offline.txt", docs);
    f.write(b"written offline", new);
    f.drive.fail_uploads(true);
    f.uploader.pass().await;
    assert_eq!(f.uploader.report().failures.len(), 1);
    assert_eq!(f.pending().uploads, 1);
    let woken = || f.changed.notified().now_or_never().is_some();
    assert!(woken(), "a new failure is shown");
    f.uploader.pass().await;
    assert!(!woken(), "the same failure: nothing new to show");

    f.drive.fail_uploads(false);
    f.uploader.pass().await;
    assert_eq!(f.uploader.report().failures, []);
    assert!(woken(), "the failure is gone");
    assert_eq!(f.pending().uploads, 0);
    let node = f.node(&["Documents", "offline.txt"]);
    assert_eq!(f.drive.content(&node.file_id).unwrap(), b"written offline");
}

#[tokio::test(flavor = "multi_thread")]
async fn renames_and_moves_are_sent() {
    let f = fixture().await;
    let docs = f.inode(&["Documents"]);
    let a = f.node(&["Documents", "a.txt"]);
    f.store
        .lock()
        .unwrap()
        .rename_local(a.inode, "b.txt", crate::ROOT_INODE)
        .unwrap();
    assert_eq!(f.pending().renames, 1);
    f.uploader.pass().await;
    let item = f.drive.item(&a.file_id).unwrap();
    assert_eq!(item.name, "b.txt");
    assert_eq!(item.parents, [ROOT_ID]);
    assert_eq!(f.pending().renames, 0);
    // The echo of our own rename changes nothing.
    f.poll().await;
    assert_eq!(f.node(&["b.txt"]).inode, a.inode);
    assert!(
        f.store
            .lock()
            .unwrap()
            .resolve(&["Documents", "a.txt"])
            .unwrap()
            .is_none()
    );
    let _ = docs;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_desktop_trash_sends_items_to_the_drive_trash_and_keeps_them_here() {
    let f = fixture().await;
    f.cache(&["Documents", "a.txt"]).await;
    let a = f.node(&["Documents", "a.txt"]);
    f.move_to_trash(&["Documents", "a.txt"]).unwrap();
    assert_eq!(f.pending().deletions, 1);
    assert_eq!(f.pending().folders, 0, "the trash folder stays local");

    f.uploader.pass().await;
    assert!(
        f.drive.item(&a.file_id).unwrap().trashed,
        "in the Drive trash"
    );
    assert_eq!(f.pending(), crate::store::PendingStats::default());
    assert!(
        !f.drive
            .writes()
            .iter()
            .any(|w| w.contains("Trash") || w.starts_with("create")),
        "nothing created on Drive: {:?}",
        f.drive.writes()
    );
    // Still here, readable, and not removed by the change log nor a full resync.
    f.poll().await;
    crate::sync::full_resync(&*f.drive, &f.store).await.unwrap();
    let trashed = f.node(&[".Trash-1000", "files", "a.txt"]);
    assert_eq!(trashed.inode, a.inode);
    assert_eq!(
        std::fs::read(f.downloads.blob_path(a.inode)).unwrap(),
        b"v1"
    );

    // Restoring goes through the Drive trash, not the desktop one.
    let docs = f.inode(&["Documents"]);
    let restore = f.store.lock().unwrap().rename_local(a.inode, "a.txt", docs);
    assert!(matches!(restore, Err(crate::store::StoreError::InTrash)));
    // Emptying the desktop trash leaves Drive alone.
    f.store.lock().unwrap().delete_local(a.inode).unwrap();
    assert_eq!(f.pending().deletions, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_return_of_the_network_sends_the_waiting_changes() {
    let f = fixture().await;
    let docs = f.inode(&["Documents"]);
    let new = f.create(NodeKind::File, "offline.txt", docs);
    f.write(b"written offline", new);
    f.drive.fail_uploads(true);
    let uploader = Arc::new(Uploader::new(
        Arc::default(),
        UploaderConfig {
            device: "laptop".to_owned(),
            idle: Duration::ZERO,
            max_delete: 2,
        },
        Arc::clone(&f.downloads),
        Arc::clone(&f.drive),
        Arc::clone(&f.store),
    ));
    let running = tokio::spawn(Arc::clone(&uploader).run(|_| {}));
    eventually(|| !f.drive.connectivity().is_online()).await;
    assert_eq!(f.pending().uploads, 1);
    // No timer: the return of the network starts the next pass at once.
    f.drive.fail_uploads(false);
    eventually(|| f.pending().uploads == 0).await;
    running.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn writes_during_an_upload_trigger_another_one() {
    let f = fixture().await;
    let docs = f.inode(&["Documents"]);
    let new = f.create(NodeKind::File, "n.txt", docs);
    f.write(b"first", new);
    let stale = f.store.lock().unwrap().last_write(new).unwrap();
    std::thread::sleep(Duration::from_millis(5));
    f.write(b"second", new);
    // Simulate an upload that started before the second write.
    let item = crate::testing::item("remote-n", "text/plain", "n.txt", &f.docs_id, 99);
    f.store
        .lock()
        .unwrap()
        .finish_upload(new, &item, stale)
        .unwrap();
    let node = f.node(&["Documents", "n.txt"]);
    assert!(node.dirty_content, "written again since: upload again");
    assert!(!node.local_only);
}
