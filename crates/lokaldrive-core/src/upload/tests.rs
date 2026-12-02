use std::time::SystemTime;

use super::*;
use crate::remote::NodeKind;
use crate::store::{Inode, ROOT_INODE};
use crate::sync::{initial_sync, poll_changes};
use crate::testing::{FakeDrive, ROOT_ID};

struct Fixture {
    drive: Arc<FakeDrive>,
    store: Arc<Mutex<Store>>,
    downloads: Arc<Downloads<FakeDrive>>,
    uploader: Uploader<FakeDrive>,
    docs_id: String,
    _dir: tempfile::TempDir,
}

impl Fixture {
    fn node(&self, path: &[&str]) -> Node {
        self.store.lock().unwrap().resolve(path).unwrap().unwrap()
    }

    fn inode(&self, path: &[&str]) -> Inode {
        self.node(path).inode
    }

    /// What the filesystem does on a write.
    fn write(&self, inode: Inode, data: &[u8]) {
        std::fs::write(self.downloads.blob_path(inode), data).unwrap();
        self.store
            .lock()
            .unwrap()
            .local_write(inode, data.len() as u64, SystemTime::now())
            .unwrap();
    }

    fn create(&self, parent: Inode, name: &str, kind: NodeKind) -> Inode {
        let node = self
            .store
            .lock()
            .unwrap()
            .create_local(parent, name, kind)
            .unwrap();
        if kind == NodeKind::File {
            std::fs::write(self.downloads.blob_path(node.inode), b"").unwrap();
        }
        node.inode
    }

    /// Opening a file for writing downloads it first: that sets the base version.
    async fn cache(&self, path: &[&str]) {
        let node = self.node(path);
        self.downloads.ensure_cached(&node).await.unwrap();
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

    fn pending(&self) -> crate::store::PendingStats {
        self.store.lock().unwrap().pending_stats().unwrap()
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
                let trash = self.create(ROOT_INODE, ".Trash-1000", NodeKind::Directory);
                self.create(trash, "files", NodeKind::Directory)
            },
            |node| node.inode,
        );
        let node = self.node(path);
        let name = node.local_name.unwrap();
        self.store
            .lock()
            .unwrap()
            .rename_local(node.inode, files, &name)
    }
}

async fn fixture() -> Fixture {
    let drive = Arc::new(FakeDrive::default());
    let docs_id = drive.create_folder(ROOT_ID, "Documents");
    drive.create_file(&docs_id, "a.txt", b"v1");
    let store = Arc::new(Mutex::new(Store::open_in_memory().unwrap()));
    initial_sync(&*drive, &store).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let downloads = Arc::new(
        Downloads::new(
            Arc::clone(&drive),
            Arc::clone(&store),
            dir.path().to_path_buf(),
            1 << 20,
            tokio::runtime::Handle::current(),
        )
        .unwrap(),
    );
    let uploader = Uploader::new(
        Arc::clone(&drive),
        Arc::clone(&store),
        Arc::clone(&downloads),
        UploaderConfig {
            idle: Duration::ZERO,
            max_delete: 2,
            device: "laptop".to_owned(),
        },
    );
    Fixture {
        drive,
        store,
        downloads,
        uploader,
        docs_id,
        _dir: dir,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn new_folders_and_files_are_created_parents_first() {
    let f = fixture().await;
    let docs = f.inode(&["Documents"]);
    let project = f.create(docs, "Projet", NodeKind::Directory);
    let sub = f.create(project, "Sub", NodeKind::Directory);
    let note = f.create(sub, "note.txt", NodeKind::File);
    f.write(note, b"hello");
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
async fn local_edits_become_new_revisions() {
    let f = fixture().await;
    f.cache(&["Documents", "a.txt"]).await;
    let a = f.node(&["Documents", "a.txt"]);
    f.write(a.inode, b"v2 local");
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
async fn edits_on_both_sides_produce_a_conflict_copy() {
    let f = fixture().await;
    f.cache(&["Documents", "a.txt"]).await;
    let a = f.node(&["Documents", "a.txt"]);
    f.write(a.inode, b"local edit");
    f.drive.update_content(&a.file_id, b"remote edit");
    f.poll().await;
    // The pending local content is still what the filesystem shows.
    assert_eq!(f.node(&["Documents", "a.txt"]).size, 10);

    let outcome = f.uploader.pass().await;
    let report = f.uploader.report();
    assert_eq!(report.conflicts.len(), 1);
    let copy_name = &report.conflicts[0];
    assert!(copy_name.starts_with("a (conflict laptop "), "{copy_name}");
    assert!(copy_name.ends_with(").txt"));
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

#[tokio::test(flavor = "multi_thread")]
async fn files_deleted_remotely_with_local_edits_are_kept() {
    let f = fixture().await;
    f.cache(&["Documents", "a.txt"]).await;
    let a = f.node(&["Documents", "a.txt"]);
    f.write(a.inode, b"precious");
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

#[tokio::test(flavor = "multi_thread")]
async fn folders_deleted_remotely_with_local_work_are_recreated() {
    let f = fixture().await;
    let docs = f.inode(&["Documents"]);
    let new = f.create(docs, "new.txt", NodeKind::File);
    f.write(new, b"draft");
    f.drive.delete(&f.docs_id);
    f.poll().await;
    assert!(f.node(&["Documents"]).local_only);

    f.uploader.pass().await;
    let docs_node = f.node(&["Documents"]);
    assert_ne!(docs_node.file_id, f.docs_id);
    assert_eq!(f.remote_names(&docs_node.file_id), ["new.txt"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn renames_and_moves_are_sent() {
    let f = fixture().await;
    let docs = f.inode(&["Documents"]);
    let a = f.node(&["Documents", "a.txt"]);
    f.store
        .lock()
        .unwrap()
        .rename_local(a.inode, crate::ROOT_INODE, "b.txt")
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
async fn a_pending_local_rename_wins_over_a_remote_one() {
    let f = fixture().await;
    let a = f.node(&["Documents", "a.txt"]);
    f.store
        .lock()
        .unwrap()
        .rename_local(a.inode, a.parent_inode.unwrap(), "local.txt")
        .unwrap();
    f.drive.rename(&a.file_id, "remote.txt");
    f.poll().await;
    assert_eq!(f.node(&["Documents", "local.txt"]).inode, a.inode);
    f.uploader.pass().await;
    assert_eq!(f.drive.item(&a.file_id).unwrap().name, "local.txt");
}

#[tokio::test(flavor = "multi_thread")]
async fn deletions_go_to_the_trash_and_mass_deletions_wait_for_confirmation() {
    let f = fixture().await;
    let docs = f.inode(&["Documents"]);
    let mut ids = Vec::new();
    for name in ["x", "y", "z"] {
        let inode = f.create(docs, name, NodeKind::File);
        f.write(inode, name.as_bytes());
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

    f.uploader.confirm_deletions();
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
async fn a_higher_deletion_limit_applies_at_once() {
    let f = fixture().await;
    let docs = f.inode(&["Documents"]);
    for name in ["x", "y", "z"] {
        let inode = f.create(docs, name, NodeKind::File);
        f.write(inode, name.as_bytes());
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
async fn offline_changes_wait_and_are_sent_later() {
    let f = fixture().await;
    let docs = f.inode(&["Documents"]);
    let new = f.create(docs, "offline.txt", NodeKind::File);
    f.write(new, b"written offline");
    f.drive.fail_uploads(true);
    f.uploader.pass().await;
    assert_eq!(f.uploader.report().failures.len(), 1);
    assert_eq!(f.pending().uploads, 1);

    f.drive.fail_uploads(false);
    f.uploader.pass().await;
    assert_eq!(f.uploader.report().failures, []);
    assert_eq!(f.pending().uploads, 0);
    let node = f.node(&["Documents", "offline.txt"]);
    assert_eq!(f.drive.content(&node.file_id).unwrap(), b"written offline");
}

#[tokio::test(flavor = "multi_thread")]
async fn files_being_written_wait_for_the_idle_delay() {
    let mut f = fixture().await;
    f.uploader.config.idle = Duration::from_secs(3600);
    let docs = f.inode(&["Documents"]);
    let new = f.create(docs, "busy.txt", NodeKind::File);
    f.write(new, b"still typing");
    f.uploader.pass().await;
    assert_eq!(f.pending().uploads, 1, "written just now: not uploaded yet");
}

#[tokio::test(flavor = "multi_thread")]
async fn editor_temporary_files_never_reach_drive() {
    let f = fixture().await;
    let docs = f.inode(&["Documents"]);
    for name in [".~lock.a.odt#", "a.txt~", ".a.txt.swp", "4913"] {
        let inode = f.create(docs, name, NodeKind::File);
        f.write(inode, b"temp");
    }
    f.uploader.pass().await;
    assert_eq!(f.drive.writes(), Vec::<String>::new());
    assert_eq!(f.pending(), crate::store::PendingStats::default());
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
    let restore = f.store.lock().unwrap().rename_local(a.inode, docs, "a.txt");
    assert!(matches!(restore, Err(crate::store::StoreError::InTrash)));
    // Emptying the desktop trash leaves Drive alone.
    f.store.lock().unwrap().delete_local(a.inode).unwrap();
    assert_eq!(f.pending().deletions, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_folder_moved_to_the_desktop_trash_counts_as_one_deletion() {
    let f = fixture().await;
    let docs = f.inode(&["Documents"]);
    let project = f.create(docs, "Projet", NodeKind::Directory);
    for name in ["x", "y", "z"] {
        let inode = f.create(project, name, NodeKind::File);
        f.write(inode, name.as_bytes());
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
    let info = f.create(f.inode(&[".Trash-1000"]), "info", NodeKind::Directory);
    let note = f.create(info, "Projet.trashinfo", NodeKind::File);
    f.write(note, b"[Trash Info]");
    f.uploader.pass().await;
    assert_eq!(f.pending(), crate::store::PendingStats::default());
}

#[tokio::test(flavor = "multi_thread")]
async fn atomic_saves_update_the_original_file() {
    let f = fixture().await;
    f.cache(&["Documents", "a.txt"]).await;
    let docs = f.inode(&["Documents"]);
    let a = f.node(&["Documents", "a.txt"]);
    // Editor: write a temporary file, then rename it over the original.
    let temp = f.create(docs, ".a.txt.tmp123", NodeKind::File);
    f.write(temp, b"saved atomically");
    f.store
        .lock()
        .unwrap()
        .replace_content(a.inode, temp)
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
async fn writes_during_an_upload_trigger_another_one() {
    let f = fixture().await;
    let docs = f.inode(&["Documents"]);
    let new = f.create(docs, "n.txt", NodeKind::File);
    f.write(new, b"first");
    let stale = f.store.lock().unwrap().last_write(new).unwrap();
    std::thread::sleep(Duration::from_millis(5));
    f.write(new, b"second");
    // Simulate an upload that started before the second write.
    let item = crate::testing::item("remote-n", &f.docs_id, "n.txt", "text/plain", 99);
    f.store
        .lock()
        .unwrap()
        .finish_upload(new, &item, stale)
        .unwrap();
    let node = f.node(&["Documents", "n.txt"]);
    assert!(node.dirty_content, "written again since: upload again");
    assert!(!node.local_only);
}
