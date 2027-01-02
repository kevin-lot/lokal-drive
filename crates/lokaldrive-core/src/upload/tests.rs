use std::fs;
use std::slice;
use std::time::SystemTime;

use futures_util::FutureExt as _;
use tokio::runtime::Handle;
use tokio::time;

use super::*;
use crate::api::NodeKind;
use crate::api::RemoteCause;
use crate::api::RemoteChange;
use crate::api::RemoteError;
use crate::api::RemoteItem;
use crate::store::failure::StateError;
use crate::store::node::Node;
use crate::store::pending_change::PendingStats;
use crate::store::values::Inode;
use crate::store::values::ROOT_INODE;
use crate::store::values::WriteNumber;
use crate::sync;
use crate::sync::initial_load;
use crate::sync::poll_changes;
use crate::testing;
use crate::testing::FakeDrive;
use crate::testing::ROOT_ID;
use crate::testing::file_id;
use crate::testing::local_names;
use crate::values::DriveName;
use crate::values::DriveVersion;
use crate::values::FileId;

/// Longer than the wait after a lost network (10 s): it ends only in a test that fails.
const LIMIT: Duration = Duration::from_secs(30);

struct Fixture {
    _dir: tempfile::TempDir,
    changed: Arc<Notify>,
    docs_id: FileId,
    downloads: Arc<Downloads<FakeDrive>>,
    drive: Arc<FakeDrive>,
    store: Arc<Mutex<Store>>,
    uploader: Uploader<FakeDrive>,
}

impl Fixture {
    /// The first step of a save with a backup copy: `a.txt` becomes `a.txt~`. Gives `a.txt`.
    async fn back_up(&self) -> Node {
        self.cache(&["Documents", "a.txt"]).await;
        let file = self.node(&["Documents", "a.txt"]);
        let docs = self.inode(&["Documents"]);
        locked(&self.store, |store| {
            return store.rename_local(
                file.inode,
                &LocalName::new("a.txt~"),
                docs,
            );
        })
        .unwrap();
        return file;
    }

    /// Opening a file for writing downloads it first: that sets the base version.
    async fn cache(
        &self,
        path: &[&str],
    ) {
        let node = self.node(path);
        self.downloads.ensure_cached(&node).await.unwrap();
    }

    /// The user confirms the deletions that the last report shows.
    fn confirm_shown(&self) -> bool {
        let shown = self.report().deletions_paused.unwrap();
        return self.uploader.confirm_deletions(shown.list).unwrap();
    }

    fn create(
        &self,
        kind: NodeKind,
        name: &str,
        parent: Inode,
    ) -> Inode {
        let node = self
            .store
            .lock()
            .unwrap()
            .create_local(kind, &LocalName::new(name), parent)
            .unwrap();
        if kind == NodeKind::File {
            fs::write(
                self.downloads.blob_path(node.inode),
                b"",
            )
            .unwrap();
        }
        return node.inode;
    }

    fn find(
        &self,
        path: &[&str],
    ) -> Option<Node> {
        return self.store.lock().unwrap().resolve(&local_names(path)).unwrap();
    }

    /// The number of deletions that wait for the user.
    fn held(&self) -> Option<usize> {
        return self.report().deletions_paused.map(|held| return held.count);
    }

    fn inode(
        &self,
        path: &[&str],
    ) -> Inode {
        return self.node(path).inode;
    }

    /// What Nautilus and Nemo do on "Move to Trash": a `.Trash-1000/files` folder at the root
    /// of the filesystem, then a rename into it.
    fn move_to_trash(
        &self,
        path: &[&str],
    ) -> Result<(), StateError> {
        // Bound first: the store lock must be released before `create` takes it.
        let existing = self.find(&[".Trash-1000", "files"]);
        let files = existing.map_or_else(
            || {
                let trash = self.create(
                    NodeKind::Directory,
                    ".Trash-1000",
                    ROOT_INODE,
                );
                return self.create(NodeKind::Directory, "files", trash);
            },
            |node| return node.inode,
        );
        let node = self.node(path);
        let name = node.local_name.unwrap();
        return locked(&self.store, |store| {
            return store.rename_local(node.inode, &name, files);
        });
    }

    fn node(
        &self,
        path: &[&str],
    ) -> Node {
        return self.find(path).unwrap();
    }

    fn pending(&self) -> PendingStats {
        return self.store.lock().unwrap().pending_stats().unwrap();
    }

    /// Another device writes `content` in the next file sent, and a poll reads it, before the
    /// uploader has the answer of Drive.
    fn overtake_next_upload(
        &self,
        content: &'static [u8],
        name: &'static str,
    ) {
        let drive = Arc::clone(&self.drive);
        let folder = self.docs_id.clone();
        let store = Arc::clone(&self.store);
        self.drive.before_next_answer(move || {
            let sent = drive
                .children(&folder)
                .into_iter()
                .find(|i| return i.name.as_str() == name);
            drive.update_content(content, &sent.unwrap().id);
            poll_changes(&*drive, &store).now_or_never().unwrap().unwrap();
        });
    }

    async fn poll(&self) {
        poll_changes(&*self.drive, &self.store).await.unwrap();
    }

    fn remote_names(
        &self,
        parent: &FileId,
    ) -> Vec<String> {
        return self
            .drive
            .children(parent)
            .into_iter()
            .map(|i| return i.name.to_string())
            .collect();
    }

    fn rename(
        &self,
        inode: Inode,
        name: &str,
        parent: Inode,
    ) {
        locked(&self.store, |store| {
            return store.rename_local(inode, &LocalName::new(name), parent);
        })
        .unwrap();
    }

    /// The Drive ID of a creation that got no answer.
    fn reserved_id(
        &self,
        inode: Inode,
    ) -> FileId {
        let creation = locked(&self.store, |store| {
            let now = SystemTime::now();
            let queue = store.ready_changes(now).unwrap();
            let target = ChangeTarget::Local(inode);
            let found = queue.into_iter().find(|change| return change.target == target);
            return store.ready_change(found.unwrap().id, now);
        })
        .unwrap();
        return creation.unwrap().reserved_id.unwrap();
    }

    fn report(&self) -> SendReport {
        return self.uploader.report().unwrap();
    }

    /// What the filesystem does on a write.
    fn write(
        &self,
        data: &[u8],
        inode: Inode,
    ) {
        fs::write(self.downloads.blob_path(inode), data).unwrap();
        self.store
            .lock()
            .unwrap()
            .local_write(
                inode,
                SystemTime::now(),
                u64::try_from(data.len()).unwrap(),
            )
            .unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_backup_copy_deleted_without_a_new_file_goes_to_the_trash() {
    let fixture = fixture().await;
    let file_a = fixture.back_up().await;
    fixture.uploader.pass().await;
    assert_eq!(
        fixture.drive.writes(),
        Vec::<String>::new()
    );
    fixture.poll().await;
    locked(&fixture.store, |store| {
        return store.delete_local(file_a.inode);
    })
    .unwrap();

    fixture.uploader.pass().await;
    assert!(fixture.drive.item(&file_a.drive_id()).unwrap().trashed);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_backup_copy_renamed_back_is_the_same_drive_file() {
    let fixture = fixture().await;
    let file_a = fixture.back_up().await;
    let docs = fixture.inode(&["Documents"]);
    locked(&fixture.store, |store| {
        store
            .rename_local(
                file_a.inode,
                &LocalName::new("old~"),
                docs,
            )
            .unwrap();
        store
            .rename_local(
                file_a.inode,
                &LocalName::new("a.txt"),
                docs,
            )
            .unwrap();
    });

    fixture.uploader.pass().await;
    assert_eq!(
        fixture.pending(),
        PendingStats::default()
    );
    let back = fixture.node(&["Documents", "a.txt"]);
    assert_eq!(
        (&back.drive_id(), back.is_excluded),
        (&file_a.drive_id(), false)
    );
    assert_eq!(
        fixture.remote_names(&fixture.docs_id),
        ["a.txt"]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_change_on_drive_leaves_the_backup_copy_as_it_is() {
    let fixture = fixture().await;
    let file_a = fixture.back_up().await;
    fixture.drive.update_content(b"remote", &file_a.drive_id());
    fixture.poll().await;
    assert_eq!(
        fixture.find(&["Documents", "a.txt"]),
        None
    );
    assert_eq!(
        fixture.node(&["Documents", "a.txt~"]).size,
        2
    );

    let docs = fixture.inode(&["Documents"]);
    let new = fixture.create(NodeKind::File, "a.txt", docs);
    fixture.write(b"local", new);
    fixture.uploader.pass().await;
    assert_eq!(
        fixture.report().conflicts.len(),
        1,
        "both changed"
    );
    assert_eq!(
        fixture.drive.content(&file_a.drive_id()).unwrap(),
        b"remote"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_confirmation_covers_only_the_deletions_shown() {
    let fixture = fixture().await;
    let deleted = |names: &[&str]| {
        return names
            .iter()
            .map(|name| {
                let node = fixture.node(&["Documents", name]);
                fixture.store.lock().unwrap().delete_local(node.inode).unwrap();
                return node.drive_id();
            })
            .collect::<Vec<_>>();
    };
    let is_trashed = |id: &FileId| return fixture.drive.item(id).unwrap().trashed;
    let docs = fixture.inode(&["Documents"]);
    for name in ["s", "t", "u", "v", "w", "x", "y"] {
        let inode = fixture.create(NodeKind::File, name, docs);
        fixture.write(name.as_bytes(), inode);
    }
    fixture.uploader.pass().await;
    let mut first = deleted(&["s", "t", "u"]);
    fixture.uploader.pass().await;
    assert_eq!(fixture.held(), Some(3));

    // One more comes before the user confirms the 3 deletions shown.
    first.extend(deleted(&["v"]));
    assert!(!fixture.confirm_shown());
    fixture.uploader.pass().await;
    assert_eq!(fixture.held(), Some(4), "the new list");
    assert!(
        !first.iter().any(is_trashed),
        "nothing trashed yet"
    );

    // More come after the confirmation: they wait for their own.
    assert!(fixture.confirm_shown());
    let second = deleted(&["w", "x", "y"]);
    fixture.uploader.pass().await;
    assert_eq!(fixture.held(), Some(3));
    assert!(first.iter().all(is_trashed));
    assert!(!second.iter().any(is_trashed));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_deleted_item_is_not_resurrected_before_the_trash_is_sent() {
    let fixture = fixture().await;
    let file_a = fixture.node(&["Documents", "a.txt"]);
    fixture.store.lock().unwrap().delete_local(file_a.inode).unwrap();
    fixture.drive.rename(
        &file_a.drive_id(),
        "renamed remotely.txt",
    );
    fixture.poll().await;
    sync::full_resync(&*fixture.drive, &fixture.store).await.unwrap();
    assert!(
        fixture
            .store
            .lock()
            .unwrap()
            .get_by_file_id(&file_a.drive_id())
            .unwrap()
            .is_none()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_deletion_does_not_wait_for_a_backup_copy() {
    let fixture = fixture().await;
    let file_a = fixture.inode(&["Documents", "a.txt"]);
    fixture.rename(file_a, "a.txt", ROOT_INODE);
    // Its move is never sent.
    fixture.rename(file_a, "a.txt~", ROOT_INODE);
    fixture.move_to_trash(&["Documents"]).unwrap();

    fixture.uploader.pass().await;
    assert!(fixture.drive.item(&fixture.docs_id).unwrap().trashed);
    fixture.poll().await;
    assert_eq!(
        fixture.node(&["a.txt~"]).inode,
        file_a,
        "the copy stays here"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_deletion_waits_for_a_file_that_left_a_folder_below() {
    let fixture = fixture().await;
    let sub_id = fixture.drive.add_folder("Sub", &fixture.docs_id);
    let kept_id = fixture.drive.create_file(b"kept", "kept.txt", &sub_id);
    fixture.poll().await;
    fixture.drive.make_unmovable(&kept_id);
    let kept = fixture.inode(&["Documents", "Sub", "kept.txt"]);
    fixture.rename(kept, "kept.txt", ROOT_INODE);
    // One deletion, of the folder above the one that the file left.
    fixture.move_to_trash(&["Documents"]).unwrap();
    assert_eq!(fixture.pending().deletions, 1);

    fixture.uploader.pass().await;
    assert!(!fixture.drive.item(&fixture.docs_id).unwrap().trashed);
    fixture.drive.make_movable(&kept_id);
    fixture.uploader.retry().unwrap();
    fixture.uploader.pass().await;
    assert!(fixture.drive.item(&fixture.docs_id).unwrap().trashed);
    assert_eq!(
        fixture.drive.item(&kept_id).unwrap().parents,
        slice::from_ref(&*ROOT_ID)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_deletion_waits_for_a_folder_with_a_temporary_name() {
    // What the folder has can be only on Drive. The name and the folder can change in any order.
    for first in [None, Some("Sub"), Some("Sub~")] {
        let fixture = fixture().await;
        let sub_id = fixture.drive.add_folder("Sub", &fixture.docs_id);
        fixture.poll().await;
        let sub = fixture.inode(&["Documents", "Sub"]);
        match first {
            None => {}
            Some("Sub") => fixture.rename(sub, "Sub", ROOT_INODE),
            Some(name) => {
                fixture.rename(sub, name, fixture.inode(&["Documents"]));
            }
        }
        fixture.rename(sub, "Sub~", ROOT_INODE);
        fixture.move_to_trash(&["Documents"]).unwrap();

        fixture.uploader.pass().await;
        assert!(
            !fixture.drive.item(&fixture.docs_id).unwrap().trashed,
            "{first:?}"
        );
        fixture.rename(sub, "Sub", ROOT_INODE);
        fixture.uploader.pass().await;
        assert!(fixture.drive.item(&fixture.docs_id).unwrap().trashed);
        assert_eq!(
            fixture.drive.item(&sub_id).unwrap().parents,
            slice::from_ref(&*ROOT_ID)
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_deletion_waits_for_the_file_that_left_the_folder() {
    // Drive deletes what a folder holds: the file that is still there would go with it.
    let fixture = fixture().await;
    let sub_id = fixture.drive.add_folder("Sub", &fixture.docs_id);
    let kept_id = fixture.drive.create_file(b"kept", "kept.txt", &sub_id);
    fixture.poll().await;
    fixture.drive.make_unmovable(&kept_id);
    let kept = fixture.inode(&["Documents", "Sub", "kept.txt"]);
    fixture.rename(kept, "kept.txt", ROOT_INODE);
    for path in [
        &["Documents", "Sub"][..],
        &["Documents", "a.txt"],
    ] {
        let inode = fixture.inode(path);
        fixture.store.lock().unwrap().delete_local(inode).unwrap();
    }

    fixture.uploader.pass().await;
    let is_trashed = |id: &FileId| return fixture.drive.item(id).unwrap().trashed;
    assert!(!is_trashed(&sub_id) && !is_trashed(&kept_id));
    assert_eq!(fixture.pending().deletions, 1);
    assert_eq!(fixture.report().failures.len(), 1);

    fixture.drive.make_movable(&kept_id);
    fixture.uploader.retry().unwrap();
    fixture.uploader.pass().await;
    assert!(is_trashed(&sub_id) && !is_trashed(&kept_id));
    assert_eq!(
        fixture.pending(),
        PendingStats::default()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_drive_file_moved_to_the_name_of_a_backup_copy_stays_itself() {
    let fixture = fixture().await;
    let id_b = fixture.drive.create_file(b"b", "b.txt", &fixture.docs_id);
    fixture.poll().await;
    let file_a = fixture.back_up().await;
    let docs = fixture.inode(&["Documents"]);
    let file_b = fixture.inode(&["Documents", "b.txt"]);
    locked(&fixture.store, |store| {
        return store.rename_local(file_b, &LocalName::new("a.txt"), docs);
    })
    .unwrap();

    fixture.uploader.pass().await;
    assert_eq!(
        fixture.node(&["Documents", "a.txt"]).drive_id(),
        id_b
    );
    assert_eq!(
        fixture.remote_names(&fixture.docs_id),
        ["a.txt"]
    );
    assert!(fixture.drive.item(&file_a.drive_id()).unwrap().trashed);
    assert!(fixture.find(&["Documents", "a.txt~"]).is_some());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_upload_reads_the_file_again_only_after_a_change() {
    let fixture = fixture().await;
    fixture.cache(&["Documents", "a.txt"]).await;
    let file_a = fixture.node(&["Documents", "a.txt"]);
    fixture.write(b"v2", file_a.inode);
    let blob = fixture.downloads.blob_path(file_a.inode);
    let first = fixture
        .uploader
        .worker
        .work()
        .sender
        .local_md5(&file_a, Some(WriteNumber::new(1)))
        .await
        .unwrap();
    assert_eq!(first, testing::md5_sum(b"v2"));
    fs::write(&blob, b"v3").unwrap();
    let same = fixture
        .uploader
        .worker
        .work()
        .sender
        .local_md5(&file_a, Some(WriteNumber::new(1)))
        .await
        .unwrap();
    assert_eq!(same, first, "not read again");
    let changed = fixture
        .uploader
        .worker
        .work()
        .sender
        .local_md5(&file_a, Some(WriteNumber::new(2)))
        .await
        .unwrap();
    assert_eq!(changed, testing::md5_sum(b"v3"));

    fixture.uploader.pass().await;
    assert!(
        fixture.uploader.worker.work().sender.sending.lock().unwrap().is_empty(),
        "forgotten once sent"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_file_changed_after_a_lost_answer_makes_no_conflict() {
    let fixture = fixture().await;
    fixture.cache(&["Documents", "a.txt"]).await;
    let docs = fixture.inode(&["Documents"]);
    let file_a = fixture.node(&["Documents", "a.txt"]);
    fixture.drive.lose_answers(true);
    for content in [b"v2", b"v3"] {
        fixture.write(content, file_a.inode);
        fixture.uploader.pass().await;
        fixture.poll().await;
    }
    fixture.drive.lose_answers(false);
    // An editor saves `v4` with a temporary file: another inode takes the Drive file.
    let temp = fixture.create(NodeKind::File, ".a.txt.tmp", docs);
    fixture.write(b"v4", temp);
    locked(&fixture.store, |store| {
        return store.replace_content(temp, file_a.inode);
    })
    .unwrap();

    fixture.uploader.pass().await;
    assert_eq!(fixture.report().conflicts, []);
    assert_eq!(
        fixture.pending(),
        PendingStats::default()
    );
    assert_eq!(
        fixture.remote_names(&fixture.docs_id),
        ["a.txt"]
    );
    assert_eq!(
        fixture.drive.content(&file_a.drive_id()).unwrap(),
        b"v4"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_file_deleted_in_a_folder_that_left_goes_to_the_trash() {
    // Its folder leaves first: the deletion of the old folder above does not take the file.
    let fixture = fixture().await;
    let sub_id = fixture.drive.add_folder("Sub", &fixture.docs_id);
    let old_id = fixture.drive.create_file(b"old", "old.txt", &sub_id);
    fixture.poll().await;
    let sub = fixture.inode(&["Documents", "Sub"]);
    fixture.rename(sub, "Sub", ROOT_INODE);
    fixture.move_to_trash(&["Documents"]).unwrap();
    fixture.move_to_trash(&["Sub", "old.txt"]).unwrap();

    fixture.uploader.pass().await;
    let is_trashed = |id: &FileId| return fixture.drive.item(id).unwrap().trashed;
    assert!(is_trashed(&fixture.docs_id) && is_trashed(&old_id));
    assert!(!is_trashed(&sub_id));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_file_moved_into_a_folder_removed_on_drive_stays() {
    let fixture = fixture().await;
    let old_id = fixture.drive.add_folder("Old", &ROOT_ID);
    fixture.poll().await;
    let file_a = fixture.node(&["Documents", "a.txt"]);
    fixture.rename(
        file_a.inode,
        "a.txt",
        fixture.inode(&["Old"]),
    );
    fixture.drive.put_in_trash(&old_id);
    fixture.poll().await;
    assert_eq!(
        fixture.node(&["Old", "a.txt"]).inode,
        file_a.inode
    );

    fixture.uploader.pass().await;
    let folder = fixture.node(&["Old"]).drive_id();
    assert_ne!(folder, old_id, "created again");
    assert_eq!(fixture.remote_names(&folder), ["a.txt"]);
    assert_eq!(
        fixture.pending(),
        PendingStats::default()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_folder_goes_into_its_old_subfolder_after_it_left() {
    // Drive refuses to put a folder into its own subfolder.
    let fixture = fixture().await;
    let sub_id = fixture.drive.add_folder("Sub", &fixture.docs_id);
    fixture.poll().await;
    let docs = fixture.inode(&["Documents"]);
    let sub = fixture.inode(&["Documents", "Sub"]);
    // The change of the folder is the oldest one.
    fixture.rename(docs, "Docs", ROOT_INODE);
    fixture.rename(sub, "Sub", ROOT_INODE);
    fixture.rename(docs, "Docs", sub);

    fixture.uploader.pass().await;
    assert_eq!(
        fixture.drive.writes(),
        [
            format!("meta:{sub_id}:Sub"),
            format!("meta:{}:Docs", fixture.docs_id)
        ]
    );
    assert_eq!(
        fixture.pending(),
        PendingStats::default()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_folder_moved_to_the_desktop_trash_counts_as_one_deletion() {
    let fixture = fixture().await;
    let docs = fixture.inode(&["Documents"]);
    let project = fixture.create(NodeKind::Directory, "Projet", docs);
    for name in ["x", "y", "z"] {
        let inode = fixture.create(NodeKind::File, name, project);
        fixture.write(name.as_bytes(), inode);
    }
    fixture.uploader.pass().await;
    let project_id = fixture.node(&["Documents", "Projet"]).drive_id();

    fixture.move_to_trash(&["Documents", "Projet"]).unwrap();
    fixture.uploader.pass().await;
    // Below the limit of 2: Drive trashes the folder with its content.
    assert_eq!(fixture.held(), None);
    assert!(fixture.drive.item(&project_id).unwrap().trashed);
    let inside = fixture.node(&[".Trash-1000", "files", "Projet", "x"]);
    assert!(inside.is_excluded && inside.trashed_id.is_some());
    // New items in the desktop trash (its .trashinfo files) stay local too.
    let info = fixture.create(
        NodeKind::Directory,
        "info",
        fixture.inode(&[".Trash-1000"]),
    );
    let note = fixture.create(NodeKind::File, "Projet.trashinfo", info);
    fixture.write(b"[Trash Info]", note);
    fixture.uploader.pass().await;
    assert_eq!(
        fixture.pending(),
        PendingStats::default()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_higher_deletion_limit_applies_at_once() {
    let fixture = fixture().await;
    let docs = fixture.inode(&["Documents"]);
    for name in ["x", "y", "z"] {
        let inode = fixture.create(NodeKind::File, name, docs);
        fixture.write(name.as_bytes(), inode);
    }
    fixture.uploader.pass().await;
    for name in ["x", "y", "z"] {
        let node = fixture.node(&["Documents", name]);
        fixture.store.lock().unwrap().delete_local(node.inode).unwrap();
    }
    fixture.uploader.pass().await;
    assert_eq!(fixture.held(), Some(3), "limit of 2");
    fixture.uploader.set_max_delete(10);
    fixture.uploader.pass().await;
    assert_eq!(fixture.held(), None);
    assert_eq!(fixture.pending().deletions, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lost_answer_before_a_save_with_a_backup_copy_makes_no_conflict() {
    let fixture = fixture().await;
    let docs = fixture.inode(&["Documents"]);
    fixture.cache(&["Documents", "a.txt"]).await;
    let file_a = fixture.node(&["Documents", "a.txt"]);
    fixture.write(b"v2", file_a.inode);
    fixture.drive.lose_answers(true);
    fixture.uploader.pass().await;
    fixture.drive.lose_answers(false);
    fixture.back_up().await;
    let new = fixture.create(NodeKind::File, "a.txt", docs);
    fixture.write(b"v3", new);

    fixture.uploader.pass().await;
    assert_eq!(fixture.report().conflicts, []);
    assert_eq!(
        fixture.remote_names(&fixture.docs_id),
        ["a.txt"]
    );
    assert_eq!(
        fixture.drive.content(&file_a.drive_id()).unwrap(),
        b"v3"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lost_answer_does_not_hide_a_change_of_another_device() {
    let fixture = fixture().await;
    fixture.cache(&["Documents", "a.txt"]).await;
    let file_a = fixture.node(&["Documents", "a.txt"]);
    fixture.write(b"v2", file_a.inode);
    fixture.drive.lose_answers(true);
    fixture.uploader.pass().await;
    fixture.drive.lose_answers(false);
    fixture.drive.update_content(b"theirs", &file_a.drive_id());
    fixture.write(b"v3", file_a.inode);

    fixture.uploader.pass().await;
    assert_eq!(fixture.report().conflicts.len(), 1);
    assert_eq!(
        fixture.drive.content(&file_a.drive_id()).unwrap(),
        b"theirs"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lost_answer_of_a_change_makes_no_conflict() {
    let fixture = fixture().await;
    fixture.cache(&["Documents", "a.txt"]).await;
    let file_a = fixture.node(&["Documents", "a.txt"]);
    fixture.write(b"v2", file_a.inode);
    fixture.drive.lose_answers(true);
    fixture.uploader.pass().await;
    assert_eq!(
        fixture.pending().uploads,
        1,
        "not known as sent"
    );
    fixture.drive.lose_answers(false);
    fixture.poll().await;

    fixture.uploader.pass().await;
    assert_eq!(fixture.report().conflicts, []);
    assert_eq!(
        fixture.pending(),
        PendingStats::default()
    );
    assert_eq!(
        fixture.remote_names(&fixture.docs_id),
        ["a.txt"]
    );
    assert_eq!(
        fixture.drive.content(&file_a.drive_id()).unwrap(),
        b"v2"
    );
    assert_eq!(
        fixture.drive.writes().len(),
        1,
        "not sent again"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lost_answer_of_a_creation_keeps_the_change_of_another_device() {
    let fixture = fixture().await;
    let docs = fixture.inode(&["Documents"]);
    let new = fixture.create(NodeKind::File, "n.txt", docs);
    fixture.write(b"mine", new);
    fixture.drive.lose_answers(true);
    fixture.uploader.pass().await;
    fixture.drive.lose_answers(false);
    let id = fixture.reserved_id(new);
    fixture.drive.update_content(b"theirs", &id);
    fixture.poll().await;

    fixture.uploader.pass().await;
    assert_eq!(fixture.report().conflicts.len(), 1);
    assert_eq!(
        fixture.pending(),
        PendingStats::default()
    );
    assert_eq!(
        fixture.drive.content(&id).unwrap(),
        b"theirs"
    );
    assert_eq!(
        fixture.node(&["Documents", "n.txt"]).drive_id(),
        id
    );
    let copy = fixture.node(&[
        "Documents",
        fixture.report().conflicts[0].as_str(),
    ]);
    assert_eq!(
        copy.inode, new,
        "the local version keeps its inode"
    );
    assert_eq!(
        fixture.drive.content(&copy.drive_id()).unwrap(),
        b"mine"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lost_answer_of_a_creation_makes_no_duplicate() {
    let fixture = fixture().await;
    let docs = fixture.inode(&["Documents"]);
    fixture.drive.lose_answers(true);
    let folder = fixture.create(NodeKind::Directory, "Photos", docs);
    let same = fixture.create(NodeKind::File, "same.txt", docs);
    fixture.write(b"same", same);
    let edited = fixture.create(NodeKind::File, "edited.txt", docs);
    fixture.write(b"first", edited);
    fixture.uploader.pass().await;
    // The change log gives the items before the next try.
    fixture.poll().await;
    fixture.write(b"second", edited);
    let inside = fixture.create(NodeKind::File, "inside.txt", folder);
    fixture.write(b"inside", inside);
    fixture.drive.lose_answers(false);

    fixture.uploader.pass().await;
    fixture.poll().await;
    assert_eq!(
        fixture.pending(),
        PendingStats::default()
    );
    let mut names = fixture.remote_names(&fixture.docs_id);
    names.sort();
    assert_eq!(
        names,
        [
            "Photos",
            "a.txt",
            "edited.txt",
            "same.txt"
        ]
    );
    let content = |path: &[&str]| {
        let id = fixture.node(path).drive_id();
        return fixture.drive.content(&id).unwrap();
    };
    assert_eq!(
        content(&["Documents", "same.txt"]),
        b"same"
    );
    assert_eq!(
        content(&["Documents", "edited.txt"]),
        b"second"
    );
    let photos = fixture.node(&["Documents", "Photos"]);
    assert_eq!(photos.inode, folder);
    assert_eq!(
        fixture.remote_names(&photos.drive_id()),
        ["inside.txt"]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_move_in_a_folder_with_a_temporary_name_is_sent() {
    let fixture = fixture().await;
    let docs = fixture.inode(&["Documents"]);
    let file_a = fixture.node(&["Documents", "a.txt"]);
    fixture.rename(docs, "Docs", ROOT_INODE);
    fixture.rename(file_a.inode, "b.txt", docs);
    // The move of the folder is never sent now.
    fixture.rename(docs, "Docs~", ROOT_INODE);

    fixture.uploader.pass().await;
    assert_eq!(
        fixture.drive.item(&file_a.drive_id()).unwrap().name.as_str(),
        "b.txt"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_file_changed_after_two_lost_answers_makes_no_conflict() {
    let fixture = fixture().await;
    let docs = fixture.inode(&["Documents"]);
    let new = fixture.create(NodeKind::File, "n.txt", docs);
    fixture.drive.lose_answers(true);
    for content in [b"v1", b"v2"] {
        fixture.write(content, new);
        fixture.uploader.pass().await;
    }
    fixture.drive.lose_answers(false);
    fixture.write(b"v3", new);

    fixture.uploader.pass().await;
    assert_eq!(fixture.report().conflicts, []);
    assert_eq!(
        fixture.pending(),
        PendingStats::default()
    );
    assert_eq!(
        fixture.remote_names(&fixture.docs_id),
        ["a.txt", "n.txt"]
    );
    let id = fixture.node(&["Documents", "n.txt"]).drive_id();
    assert_eq!(
        fixture.drive.content(&id).unwrap(),
        b"v3"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lost_network_keeps_the_confirmation() {
    let fixture = fixture().await;
    let docs = fixture.inode(&["Documents"]);
    let names = ["x", "y", "z"];
    for name in names {
        let inode = fixture.create(NodeKind::File, name, docs);
        fixture.write(name.as_bytes(), inode);
    }
    fixture.uploader.pass().await;
    for name in names {
        let inode = fixture.inode(&["Documents", name]);
        fixture.store.lock().unwrap().delete_local(inode).unwrap();
    }
    fixture.uploader.pass().await;
    assert!(fixture.confirm_shown());
    fixture.drive.fail_uploads(true);
    fixture.uploader.pass().await;
    assert_eq!(fixture.pending().deletions, 3);
    fixture.drive.fail_uploads(false);
    fixture.uploader.pass().await;
    assert_eq!(fixture.held(), None);
    assert_eq!(fixture.pending().deletions, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pending_local_rename_wins_over_a_remote_one() {
    let fixture = fixture().await;
    let file_a = fixture.node(&["Documents", "a.txt"]);
    fixture
        .store
        .lock()
        .unwrap()
        .rename_local(
            file_a.inode,
            &LocalName::new("local.txt"),
            file_a.parent_inode.unwrap(),
        )
        .unwrap();
    fixture.drive.rename(&file_a.drive_id(), "remote.txt");
    fixture.poll().await;
    assert_eq!(
        fixture.node(&["Documents", "local.txt"]).inode,
        file_a.inode
    );
    fixture.uploader.pass().await;
    assert_eq!(
        fixture.drive.item(&file_a.drive_id()).unwrap().name,
        DriveName::new("local.txt")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_return_to_an_answered_content_is_a_change_of_another_device() {
    let fixture = fixture().await;
    fixture.cache(&["Documents", "a.txt"]).await;
    let file_a = fixture.node(&["Documents", "a.txt"]);
    fixture.write(b"v2", file_a.inode);
    fixture.uploader.pass().await;
    fixture.drive.update_content(b"theirs", &file_a.drive_id());
    fixture.poll().await;
    fixture.cache(&["Documents", "a.txt"]).await;
    fixture.write(b"v3", file_a.inode);
    // Another device puts the old version back.
    fixture.drive.update_content(b"v2", &file_a.drive_id());

    fixture.uploader.pass().await;
    assert_eq!(fixture.report().conflicts.len(), 1);
    assert_eq!(
        fixture.drive.content(&file_a.drive_id()).unwrap(),
        b"v2"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_save_during_an_upload_makes_no_conflict() {
    let fixture = fixture().await;
    fixture.cache(&["Documents", "a.txt"]).await;
    let docs = fixture.inode(&["Documents"]);
    let file_a = fixture.node(&["Documents", "a.txt"]);
    fixture.write(b"v2", file_a.inode);
    let write_number = locked(&fixture.store, |store| {
        return store.write_number(file_a.inode).unwrap();
    });
    // The upload of `v2` runs, and an editor saves `v3` with a temporary file.
    fixture.drive.update_content(b"v2", &file_a.drive_id());
    let sent = fixture.drive.item(&file_a.drive_id()).unwrap();
    let temp = fixture.create(NodeKind::File, ".a.txt.tmp", docs);
    fixture.write(b"v3", temp);
    locked(&fixture.store, |store| {
        store.replace_content(temp, file_a.inode).unwrap();
        store.finish_upload(file_a.inode, &sent, None, write_number).unwrap();
    });

    fixture.uploader.pass().await;
    assert_eq!(fixture.report().conflicts, []);
    assert_eq!(
        fixture.remote_names(&fixture.docs_id),
        ["a.txt"]
    );
    assert_eq!(
        fixture.drive.content(&file_a.drive_id()).unwrap(),
        b"v3"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_save_with_a_backup_copy_during_an_upload_makes_no_conflict() {
    let fixture = fixture().await;
    let docs = fixture.inode(&["Documents"]);
    let first = fixture.create(NodeKind::File, "n.txt", docs);
    fixture.write(b"v1", first);
    fixture.drive.lose_answers(true);
    fixture.uploader.pass().await;
    fixture.drive.lose_answers(false);
    let id = fixture.reserved_id(first);
    let sent = fixture.drive.item(&id).unwrap();
    locked(&fixture.store, |store| {
        let write_number = store.write_number(first).unwrap();
        store.rename_local(first, &LocalName::new("n.txt~"), docs).unwrap();
        // The answer comes between the two steps of the save.
        store.finish_upload(first, &sent, None, write_number).unwrap();
    });
    let second = fixture.create(NodeKind::File, "n.txt", docs);
    fixture.write(b"v2", second);

    fixture.uploader.pass().await;
    assert_eq!(fixture.report().conflicts, []);
    assert_eq!(
        fixture.remote_names(&fixture.docs_id),
        ["a.txt", "n.txt"]
    );
    assert_eq!(
        fixture.drive.content(&id).unwrap(),
        b"v2"
    );
    assert!(fixture.find(&["Documents", "n.txt~"]).is_some());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_save_with_a_temporary_file_that_is_being_sent_keeps_the_drive_file() {
    let fixture = fixture().await;
    fixture.cache(&["Documents", "a.txt"]).await;
    let docs = fixture.inode(&["Documents"]);
    let file_a = fixture.node(&["Documents", "a.txt"]);
    let temp = fixture.create(NodeKind::File, ".a.txt.tmp", docs);
    fixture.write(b"v2", temp);
    fixture.drive.lose_answers(true);
    fixture.uploader.pass().await;
    fixture.drive.lose_answers(false);
    let sent = fixture.reserved_id(temp);
    let item = fixture.drive.item(&sent).unwrap();
    locked(&fixture.store, |store| {
        store.replace_content(temp, file_a.inode).unwrap();
        store.finish_upload(temp, &item, None, None).unwrap();
    });

    fixture.uploader.pass().await;
    let saved = fixture.node(&["Documents", "a.txt"]);
    assert_eq!(saved.drive_id(), file_a.drive_id());
    assert_eq!(
        fixture.drive.content(&file_a.drive_id()).unwrap(),
        b"v2"
    );
    assert_eq!(
        fixture.remote_names(&fixture.docs_id),
        ["a.txt"]
    );
    assert!(fixture.drive.item(&sent).unwrap().trashed);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_sent_deletion_wakes_the_events_task() {
    let fixture = fixture().await;
    let docs = fixture.inode(&["Documents"]);
    let inode = fixture.create(NodeKind::File, "gone.txt", docs);
    fixture.write(b"gone", inode);
    fixture.uploader.pass().await;
    fixture.store.lock().unwrap().delete_local(inode).unwrap();
    let woken = || return fixture.changed.notified().now_or_never().is_some();
    // The creation of the fixture can wake it already.
    let _woken: bool = woken();

    fixture.uploader.pass().await;
    assert_eq!(fixture.pending().deletions, 0);
    assert!(
        woken(),
        "the count of pending deletions changed"
    );
    fixture.uploader.pass().await;
    assert!(
        !woken(),
        "nothing sent: nothing new to show"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_trash_copy_stays_while_the_deletion_of_its_old_folder_waits() {
    let fixture = fixture().await;
    let kept_id = fixture.drive.create_file(b"kept", "kept.txt", &fixture.docs_id);
    fixture.poll().await;
    fixture.drive.make_unmovable(&kept_id);
    let file_a = fixture.node(&["Documents", "a.txt"]);
    for (inode, name) in [
        (file_a.inode, "a.txt"),
        (
            fixture.inode(&["Documents", "kept.txt"]),
            "kept.txt",
        ),
    ] {
        fixture.rename(inode, name, ROOT_INODE);
    }
    fixture.move_to_trash(&["Documents"]).unwrap();
    // The deletion of its old folder on Drive takes it too.
    fixture.move_to_trash(&["a.txt"]).unwrap();
    assert_eq!(fixture.pending().deletions, 1);

    fixture.drive.update_content(b"of the phone", &file_a.drive_id());
    fixture.poll().await;
    fixture.poll().await;
    let copy = fixture.node(&[".Trash-1000", "files", "a.txt"]);
    assert_eq!(copy.inode, file_a.inode);
    assert!(copy.is_excluded);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_atomic_save_from_a_drive_file_trashes_the_source() {
    let fixture = fixture().await;
    fixture.cache(&["Documents", "a.txt"]).await;
    let docs = fixture.inode(&["Documents"]);
    let file_a = fixture.node(&["Documents", "a.txt"]);
    let source = fixture.create(NodeKind::File, "b.txt", docs);
    fixture.write(b"new content", source);
    fixture.uploader.pass().await;
    let file_b = fixture.node(&["Documents", "b.txt"]);
    fixture
        .store
        .lock()
        .unwrap()
        .replace_content(file_b.inode, file_a.inode)
        .unwrap();

    fixture.uploader.pass().await;
    assert_eq!(
        fixture.drive.content(&file_a.drive_id()).unwrap(),
        b"new content"
    );
    assert!(
        fixture.drive.item(&file_b.drive_id()).unwrap().trashed,
        "the source goes to the Drive trash"
    );
    assert_eq!(
        fixture.remote_names(&fixture.docs_id),
        ["a.txt"]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_item_deleted_after_a_lost_answer_goes_to_the_trash() {
    let fixture = fixture().await;
    let docs = fixture.inode(&["Documents"]);
    let new = fixture.create(NodeKind::File, "n.txt", docs);
    fixture.write(b"new", new);
    fixture.drive.lose_answers(true);
    fixture.uploader.pass().await;
    fixture.drive.lose_answers(false);
    locked(&fixture.store, |store| {
        return store.delete_local(new);
    })
    .unwrap();
    fixture.poll().await;
    assert_eq!(
        fixture.find(&["Documents", "n.txt"]),
        None
    );

    fixture.uploader.pass().await;
    assert_eq!(
        fixture.remote_names(&fixture.docs_id),
        ["a.txt"]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_item_deleted_on_drive_after_a_lost_answer_is_sent_as_new() {
    let fixture = fixture().await;
    let docs = fixture.inode(&["Documents"]);
    let new = fixture.create(NodeKind::File, "n.txt", docs);
    fixture.write(b"new", new);
    fixture.drive.lose_answers(true);
    fixture.uploader.pass().await;
    fixture.drive.lose_answers(false);
    let first = fixture.reserved_id(new);
    fixture.drive.put_in_trash(&first);

    fixture.uploader.pass().await;
    assert_eq!(fixture.report().failures, []);
    fixture.uploader.pass().await;
    let second = fixture.node(&["Documents", "n.txt"]).drive_id();
    assert_ne!(first, second);
    assert_eq!(
        fixture.drive.content(&second).unwrap(),
        b"new"
    );
    assert_eq!(
        fixture.remote_names(&fixture.docs_id),
        ["a.txt", "n.txt"]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_rename_of_another_device_before_an_upload_stays() {
    let fixture = fixture().await;
    fixture.cache(&["Documents", "a.txt"]).await;
    let node = fixture.node(&["Documents", "a.txt"]);
    fixture.write(b"mine", node.inode);
    // No poll read it yet.
    fixture.drive.rename(&node.drive_id(), "phone.txt");
    fixture.uploader.pass().await;
    fixture.poll().await;
    fixture.uploader.pass().await;
    assert_eq!(
        fixture.node(&["Documents", "phone.txt"]).inode,
        node.inode
    );
    let item = fixture.drive.item(&node.drive_id()).unwrap();
    assert_eq!(item.name, DriveName::new("phone.txt"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_rename_of_another_device_during_an_upload_stays() {
    let fixture = fixture().await;
    let docs = fixture.inode(&["Documents"]);
    let new = fixture.create(NodeKind::File, "new.txt", docs);
    fixture.write(b"mine", new);
    let drive = Arc::clone(&fixture.drive);
    let folder = fixture.docs_id.clone();
    let store = Arc::clone(&fixture.store);
    fixture.drive.before_next_answer(move || {
        let sent = drive
            .children(&folder)
            .into_iter()
            .find(|i| return i.name.as_str() == "new.txt");
        drive.rename(&sent.unwrap().id, "phone.txt");
        poll_changes(&*drive, &store).now_or_never().unwrap().unwrap();
    });
    fixture.uploader.pass().await;
    assert_eq!(
        fixture.node(&["Documents", "phone.txt"]).inode,
        new
    );
    assert_eq!(
        fixture.pending(),
        PendingStats::default()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_older_answer_does_not_hide_a_change_of_another_device() {
    let fixture = fixture().await;
    fixture.cache(&["Documents", "a.txt"]).await;
    let docs = fixture.inode(&["Documents"]);
    for name in ["a.txt", "new.txt"] {
        // Created only now: two files to send go at the same time, in any order.
        let known = fixture.find(&["Documents", name]);
        let inode = known.map_or_else(
            || return fixture.create(NodeKind::File, name, docs),
            |node| return node.inode,
        );
        fixture.write(b"mine", inode);
        fixture.overtake_next_upload(b"of the phone", name);
        fixture.uploader.pass().await;

        assert_eq!(fixture.report().failures, []);
        let node = fixture.node(&["Documents", name]);
        assert_eq!(
            (node.size, node.md5),
            (
                12,
                Some(testing::md5_sum(b"of the phone"))
            ),
            "{name}"
        );
        assert!(
            !node.is_cached(),
            "{name}: the content here is the older one"
        );
        assert_eq!(
            fixture.pending(),
            PendingStats::default()
        );
    }
}

#[tokio::test(start_paused = true)]
async fn an_answer_that_stays_older_waits_for_the_next_try() {
    let fixture = fixture().await;
    fixture.cache(&["Documents", "a.txt"]).await;
    let node = fixture.node(&["Documents", "a.txt"]);
    // A poll read a newer state than the one that the next answers give.
    let newer = RemoteItem {
        version: Some(DriveVersion::new(1_000)),
        ..fixture.drive.item(&node.drive_id()).unwrap()
    };
    locked(&fixture.store, |store| {
        return store.apply_remote(&[RemoteChange::Changed(newer)]);
    })
    .unwrap();
    fixture.write(b"mine", node.inode);
    fixture.uploader.pass().await;
    assert_eq!(fixture.report().failures.len(), 1);
    assert_eq!(fixture.pending().uploads, 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_older_page_does_not_undo_what_was_sent() {
    let fixture = fixture().await;
    let kept = fixture.node(&["Documents", "a.txt"]);
    let gone = fixture.drive.create_file(b"g", "gone.txt", &fixture.docs_id);
    fixture.poll().await;
    fixture.drive.update_content(b"v2", &kept.drive_id());
    fixture.drive.update_content(b"g2", &gone);
    let token = locked(&fixture.store, |store| {
        return store.change_token();
    })
    .unwrap()
    .unwrap();
    // The poll reads the page. Before it writes it, the uploader sends a rename and a deletion.
    let page = fixture.drive.changes(&token).await.unwrap();
    assert_eq!(page.changes.len(), 2);
    let docs = fixture.inode(&["Documents"]);
    let deleted = fixture.inode(&["Documents", "gone.txt"]);
    locked(&fixture.store, |store| {
        store
            .rename_local(
                kept.inode,
                &LocalName::new("b.txt"),
                docs,
            )
            .unwrap();
        store.delete_local(deleted).unwrap();
    });
    fixture.uploader.pass().await;
    locked(&fixture.store, |store| {
        return store.apply_changes(
            &page.changes,
            &page.new_start_page_token.unwrap(),
        );
    })
    .unwrap();
    assert_eq!(
        fixture.find(&["Documents", "a.txt"]),
        None
    );
    assert_eq!(
        fixture.node(&["Documents", "b.txt"]).inode,
        kept.inode
    );
    assert_eq!(
        fixture.find(&["Documents", "gone.txt"]),
        None
    );

    // A restore on Drive is newer than the deletion.
    fixture.poll().await;
    fixture.drive.untrash(&gone);
    fixture.poll().await;
    assert!(fixture.find(&["Documents", "gone.txt"]).is_some());
}

#[tokio::test(flavor = "multi_thread")]
async fn atomic_saves_update_the_original_file() {
    let fixture = fixture().await;
    fixture.cache(&["Documents", "a.txt"]).await;
    let docs = fixture.inode(&["Documents"]);
    let file_a = fixture.node(&["Documents", "a.txt"]);
    // Editor: write a temporary file, then rename it over the original.
    let temp = fixture.create(NodeKind::File, ".a.txt.tmp123", docs);
    fixture.write(b"saved atomically", temp);
    fixture
        .store
        .lock()
        .unwrap()
        .replace_content(temp, file_a.inode)
        .unwrap();
    let saved = fixture.node(&["Documents", "a.txt"]);
    assert_eq!(
        saved.inode, temp,
        "the name now designates the temporary file's inode"
    );
    assert_eq!(
        saved.drive_id(),
        file_a.drive_id(),
        "with the original Drive identity"
    );

    fixture.uploader.pass().await;
    assert_eq!(
        fixture.drive.content(&file_a.drive_id()).unwrap(),
        b"saved atomically"
    );
    assert_eq!(
        fixture.drive.writes(),
        [format!("update:{}", file_a.drive_id())],
        "no temporary file on Drive"
    );
    assert_eq!(
        fixture.remote_names(&fixture.docs_id),
        ["a.txt"]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn deletions_go_to_the_trash_and_mass_deletions_wait_for_confirmation() {
    let fixture = fixture().await;
    let docs = fixture.inode(&["Documents"]);
    let mut ids = Vec::new();
    for name in ["x", "y", "z"] {
        let inode = fixture.create(NodeKind::File, name, docs);
        fixture.write(name.as_bytes(), inode);
    }
    fixture.uploader.pass().await;
    for name in ["x", "y", "z"] {
        let node = fixture.node(&["Documents", name]);
        ids.push(node.drive_id());
        fixture.store.lock().unwrap().delete_local(node.inode).unwrap();
    }
    fixture.uploader.pass().await;
    assert_eq!(fixture.held(), Some(3));
    assert!(
        ids.iter().all(|id| return !fixture.drive.item(id).unwrap().trashed),
        "nothing trashed yet"
    );

    assert!(fixture.confirm_shown());
    fixture.uploader.pass().await;
    assert_eq!(fixture.held(), None);
    assert!(
        ids.iter().all(|id| return fixture.drive.item(id).unwrap().trashed),
        "in the Drive trash"
    );
    assert_eq!(fixture.pending().deletions, 0);
    // Not resurrected by the change log or a full resync.
    fixture.poll().await;
    sync::full_resync(&*fixture.drive, &fixture.store).await.unwrap();
    assert!(
        fixture
            .store
            .lock()
            .unwrap()
            .resolve(&[
                LocalName::new("Documents"),
                LocalName::new("x")
            ])
            .unwrap()
            .is_none()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn editor_temporary_files_never_reach_drive() {
    let fixture = fixture().await;
    let docs = fixture.inode(&["Documents"]);
    for name in [
        ".~lock.a.odt#",
        "a.txt~",
        ".a.txt.swp",
        "4913",
    ] {
        let inode = fixture.create(NodeKind::File, name, docs);
        fixture.write(b"temp", inode);
    }
    fixture.uploader.pass().await;
    assert_eq!(
        fixture.drive.writes(),
        Vec::<String>::new()
    );
    assert_eq!(
        fixture.pending(),
        PendingStats::default()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn edits_of_a_file_moved_out_of_the_tree_are_sent() {
    let fixture = fixture().await;
    fixture.cache(&["Documents", "a.txt"]).await;
    let file = fixture.node(&["Documents", "a.txt"]);
    fixture.write(b"precious", file.inode);
    // On the web, the file goes to a folder that My Drive does not show.
    fixture.drive.move_to(
        &file.drive_id(),
        &file_id("unknown-folder"),
    );
    fixture.poll().await;
    assert_eq!(
        fixture.find(&["Documents", "a.txt"]),
        None
    );
    assert_eq!(
        fixture.pending().uploads,
        1,
        "the status shows it"
    );

    fixture.uploader.pass().await;
    assert_eq!(
        fixture.drive.content(&file.drive_id()).unwrap(),
        b"precious",
        "the edit follows the file"
    );
    assert_eq!(
        fixture.pending(),
        PendingStats::default()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn edits_of_a_file_that_left_the_tree_are_kept_at_the_root() {
    let fixture = fixture().await;
    fixture.cache(&["Documents", "a.txt"]).await;
    let file = fixture.node(&["Documents", "a.txt"]);
    fixture.write(b"precious", file.inode);
    fixture.drive.move_to(
        &file.drive_id(),
        &file_id("unknown-folder"),
    );
    fixture.poll().await;
    // Gone from Drive before the upload: no folder can receive the edit.
    fixture.drive.delete(&file.drive_id());
    fixture.poll().await;
    assert_eq!(
        fixture.node(&["a.txt"]).inode,
        file.inode
    );

    fixture.uploader.pass().await;
    let sent = fixture.node(&["a.txt"]);
    assert_eq!(
        fixture.drive.content(&sent.drive_id()).unwrap(),
        b"precious"
    );
    assert_eq!(
        fixture.remote_names(&ROOT_ID),
        ["Documents", "a.txt"]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn edits_on_both_sides_of_a_file_that_left_the_tree_are_kept_at_the_root() {
    let fixture = fixture().await;
    fixture.cache(&["Documents", "a.txt"]).await;
    let file = fixture.node(&["Documents", "a.txt"]);
    fixture.write(b"precious", file.inode);
    fixture.drive.move_to(
        &file.drive_id(),
        &file_id("unknown-folder"),
    );
    fixture.drive.update_content(b"theirs", &file.drive_id());
    fixture.poll().await;

    fixture.uploader.pass().await;
    assert_eq!(
        fixture.drive.content(&file.drive_id()).unwrap(),
        b"theirs"
    );
    let names = fixture.remote_names(&ROOT_ID);
    let copy = names.iter().find(|name| return name.contains("conflict")).unwrap();
    let sent = fixture.node(&[copy.as_str()]);
    assert_eq!(sent.inode, file.inode);
    assert_eq!(
        fixture.drive.content(&sent.drive_id()).unwrap(),
        b"precious"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn edits_on_both_sides_produce_a_conflict_copy() {
    let fixture = fixture().await;
    fixture.cache(&["Documents", "a.txt"]).await;
    let file_a = fixture.node(&["Documents", "a.txt"]);
    fixture.write(b"local edit", file_a.inode);
    fixture.drive.update_content(b"remote edit", &file_a.drive_id());
    fixture.poll().await;
    // The pending local content is still what the filesystem shows.
    assert_eq!(
        fixture.node(&["Documents", "a.txt"]).size,
        10
    );

    let outcome = fixture.uploader.pass().await;
    let report = fixture.report();
    assert_eq!(report.conflicts.len(), 1);
    let copy_name = &report.conflicts[0];
    // `a (conflict laptop 2026-12-03 14h05).txt`: the local date and time.
    let date = copy_name
        .as_str()
        .strip_prefix("a (conflict laptop ")
        .and_then(|rest| return rest.strip_suffix(").txt"))
        .unwrap_or_default();
    let shape: String = date
        .chars()
        .map(|character| match character {
            '0'..='9' => return '9',
            other => return other,
        })
        .collect();
    assert_eq!(shape, "9999-99-99 99h99", "{copy_name}");
    assert_ne!(outcome.invalidations, []);

    // The original keeps the remote edit, the copy holds the local one: nothing lost.
    assert_eq!(
        fixture.drive.content(&file_a.drive_id()).unwrap(),
        b"remote edit"
    );
    let copy = fixture.node(&["Documents", copy_name.as_str()]);
    assert_eq!(
        copy.inode, file_a.inode,
        "the local file keeps its inode"
    );
    assert_eq!(
        fixture.drive.content(&copy.drive_id()).unwrap(),
        b"local edit"
    );
    let original = fixture.node(&["Documents", "a.txt"]);
    assert_eq!(original.drive_id(), file_a.drive_id());
    assert_ne!(original.inode, file_a.inode);
    assert_eq!(original.size, 11);
    let mut names = fixture.remote_names(&fixture.docs_id);
    names.sort();
    assert_eq!(names.len(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn files_being_written_wait_for_the_idle_delay() {
    let fixture = fixture_idle(Duration::from_hours(1)).await;
    let docs = fixture.inode(&["Documents"]);
    let new = fixture.create(NodeKind::File, "busy.txt", docs);
    fixture.write(b"still typing", new);
    fixture.uploader.pass().await;
    assert_eq!(
        fixture.pending().uploads,
        1,
        "written just now: not uploaded yet"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn files_deleted_remotely_with_local_edits_are_kept() {
    let fixture = fixture().await;
    fixture.cache(&["Documents", "a.txt"]).await;
    let file_a = fixture.node(&["Documents", "a.txt"]);
    fixture.write(b"precious", file_a.inode);
    fixture.drive.delete(&file_a.drive_id());
    fixture.poll().await;
    let kept = fixture.node(&["Documents", "a.txt"]);
    assert!(
        kept.edits.is_new,
        "kept locally, to be uploaded as new"
    );

    fixture.uploader.pass().await;
    let uploaded = fixture.node(&["Documents", "a.txt"]);
    assert!(!uploaded.edits.is_new);
    assert_ne!(uploaded.drive_id(), file_a.drive_id());
    assert_eq!(
        fixture.drive.content(&uploaded.drive_id()).unwrap(),
        b"precious"
    );
}

async fn fixture() -> Fixture {
    return fixture_idle(Duration::ZERO).await;
}

/// A file goes to Drive after `idle` without a write.
async fn fixture_idle(idle: Duration) -> Fixture {
    let drive = Arc::new(FakeDrive::default());
    let docs_id = drive.add_folder("Documents", &ROOT_ID);
    drive.create_file(b"v1", "a.txt", &docs_id);
    let store = Arc::new(Mutex::new(
        Store::open_in_memory().unwrap(),
    ));
    initial_load(&*drive, &store).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let downloads = Arc::new(
        Downloads::new(
            dir.path().to_path_buf(),
            Handle::current(),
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
            idle,
            max_delete: 2,
        },
        Arc::clone(&downloads),
        Arc::clone(&drive),
        Arc::clone(&store),
    );
    return Fixture {
        _dir: dir,
        changed,
        docs_id,
        downloads,
        drive,
        store,
        uploader,
    };
}

#[tokio::test(flavor = "multi_thread")]
async fn folders_deleted_remotely_with_local_work_are_recreated() {
    let fixture = fixture().await;
    let docs = fixture.inode(&["Documents"]);
    let new = fixture.create(NodeKind::File, "new.txt", docs);
    fixture.write(b"draft", new);
    fixture.drive.delete(&fixture.docs_id);
    fixture.poll().await;
    assert!(fixture.node(&["Documents"]).edits.is_new);

    fixture.uploader.pass().await;
    let docs_node = fixture.node(&["Documents"]);
    assert_ne!(docs_node.drive_id(), fixture.docs_id);
    assert_eq!(
        fixture.remote_names(&docs_node.drive_id()),
        ["new.txt"]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn local_edits_become_new_revisions() {
    let fixture = fixture().await;
    fixture.cache(&["Documents", "a.txt"]).await;
    let file_a = fixture.node(&["Documents", "a.txt"]);
    fixture.write(b"v2 local", file_a.inode);
    fixture.uploader.pass().await;
    assert_eq!(
        fixture.drive.content(&file_a.drive_id()).unwrap(),
        b"v2 local"
    );
    assert_eq!(
        fixture.drive.writes(),
        [format!("update:{}", file_a.drive_id())]
    );
    assert_eq!(
        fixture.node(&["Documents", "a.txt"]).drive_id(),
        file_a.drive_id(),
        "same Drive file"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn new_folders_and_files_are_created_parents_first() {
    let fixture = fixture().await;
    let docs = fixture.inode(&["Documents"]);
    let project = fixture.create(NodeKind::Directory, "Projet", docs);
    let sub = fixture.create(NodeKind::Directory, "Sub", project);
    let note = fixture.create(NodeKind::File, "note.txt", sub);
    fixture.write(b"hello", note);
    assert_eq!(fixture.pending().folders, 2);

    fixture.uploader.pass().await;
    assert_eq!(fixture.report().failures, []);
    let project_id = fixture.node(&["Documents", "Projet"]).drive_id();
    let sub_id = fixture.node(&["Documents", "Projet", "Sub"]).drive_id();
    assert_eq!(
        fixture.remote_names(&fixture.docs_id),
        ["Projet", "a.txt"]
    );
    assert_eq!(
        fixture.remote_names(&project_id),
        ["Sub"]
    );
    let note_node = fixture.node(&["Documents", "Projet", "Sub", "note.txt"]);
    assert!(!note_node.edits.is_new && !note_node.edits.is_edited);
    assert!(
        note_node.is_cached(),
        "the uploaded content is the cached copy"
    );
    assert_eq!(
        fixture.drive.content(&note_node.drive_id()).unwrap(),
        b"hello"
    );
    assert_eq!(
        fixture.drive.item(&note_node.drive_id()).unwrap().parents,
        [sub_id]
    );
    assert_eq!(
        fixture.pending(),
        PendingStats::default()
    );

    // The change log echoes our own writes: nothing changes locally.
    let before = fixture.node(&["Documents", "Projet", "Sub", "note.txt"]);
    fixture.poll().await;
    assert_eq!(
        fixture.node(&["Documents", "Projet", "Sub", "note.txt"]),
        before
    );
    let writes = fixture.drive.writes().len();
    fixture.uploader.pass().await;
    assert_eq!(
        fixture.drive.writes().len(),
        writes,
        "nothing left to send"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn offline_changes_wait_and_are_sent_later() {
    let fixture = fixture().await;
    let docs = fixture.inode(&["Documents"]);
    let new = fixture.create(NodeKind::File, "offline.txt", docs);
    fixture.write(b"written offline", new);
    fixture.drive.fail_uploads(true);
    fixture.uploader.pass().await;
    assert_eq!(
        fixture.report().failures,
        [],
        "the network is not a failure of the file"
    );
    assert_eq!(fixture.pending().uploads, 1);

    fixture.drive.fail_uploads(false);
    fixture.uploader.pass().await;
    assert_eq!(fixture.pending().uploads, 0);
    let node = fixture.node(&["Documents", "offline.txt"]);
    assert_eq!(
        fixture.drive.content(&node.drive_id()).unwrap(),
        b"written offline"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn renames_and_moves_are_sent() {
    let fixture = fixture().await;
    let file_a = fixture.node(&["Documents", "a.txt"]);
    fixture
        .store
        .lock()
        .unwrap()
        .rename_local(
            file_a.inode,
            &LocalName::new("b.txt"),
            ROOT_INODE,
        )
        .unwrap();
    assert_eq!(fixture.pending().renames, 1);
    fixture.uploader.pass().await;
    let item = fixture.drive.item(&file_a.drive_id()).unwrap();
    assert_eq!(item.name, DriveName::new("b.txt"));
    assert_eq!(item.parents, slice::from_ref(&*ROOT_ID));
    assert_eq!(fixture.pending().renames, 0);
    // The echo of our own rename changes nothing.
    fixture.poll().await;
    assert_eq!(
        fixture.node(&["b.txt"]).inode,
        file_a.inode
    );
    assert!(
        fixture
            .store
            .lock()
            .unwrap()
            .resolve(&[
                LocalName::new("Documents"),
                LocalName::new("a.txt")
            ])
            .unwrap()
            .is_none()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_desktop_trash_sends_items_to_the_drive_trash_and_keeps_them_here() {
    let fixture = fixture().await;
    fixture.cache(&["Documents", "a.txt"]).await;
    let file_a = fixture.node(&["Documents", "a.txt"]);
    fixture.move_to_trash(&["Documents", "a.txt"]).unwrap();
    assert_eq!(fixture.pending().deletions, 1);
    assert_eq!(
        fixture.pending().folders,
        0,
        "the trash folder stays local"
    );

    fixture.uploader.pass().await;
    assert!(
        fixture.drive.item(&file_a.drive_id()).unwrap().trashed,
        "in the Drive trash"
    );
    assert_eq!(
        fixture.pending(),
        PendingStats::default()
    );
    assert!(
        !fixture
            .drive
            .writes()
            .iter()
            .any(|w| return w.contains("Trash") || w.starts_with("create")),
        "nothing created on Drive: {:?}",
        fixture.drive.writes()
    );
    // Still here, readable, and not removed by the change log nor a full resync.
    fixture.poll().await;
    sync::full_resync(&*fixture.drive, &fixture.store).await.unwrap();
    let trashed = fixture.node(&[".Trash-1000", "files", "a.txt"]);
    assert_eq!(trashed.inode, file_a.inode);
    assert_eq!(
        fs::read(fixture.downloads.blob_path(file_a.inode)).unwrap(),
        b"v1"
    );

    // Restoring goes through the Drive trash, not the desktop one.
    let docs = fixture.inode(&["Documents"]);
    let restore = fixture.store.lock().unwrap().rename_local(
        file_a.inode,
        &LocalName::new("a.txt"),
        docs,
    );
    assert!(matches!(
        restore,
        Err(StateError::InTrash)
    ));
    // Emptying the desktop trash leaves Drive alone.
    fixture.store.lock().unwrap().delete_local(file_a.inode).unwrap();
    assert_eq!(fixture.pending().deletions, 0);
}

#[tokio::test]
async fn the_restart_of_the_daemon_stops_the_uploads() {
    let fixture = fixture().await;
    fixture.create(NodeKind::Directory, "New", ROOT_INODE);
    assert!(fixture.uploader.pause());
    assert!(
        !fixture.uploader.pause(),
        "already stopped"
    );
    fixture.uploader.pass().await;
    assert_eq!(
        fixture.drive.children(&ROOT_ID).len(),
        1
    );

    fixture.uploader.resume();
    fixture.uploader.pass().await;
    assert_eq!(
        fixture.drive.children(&ROOT_ID).len(),
        2
    );
    assert!(fixture.uploader.pause(), "nothing runs");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_return_of_the_network_sends_the_waiting_changes() {
    let fixture = fixture().await;
    let docs = fixture.inode(&["Documents"]);
    let new = fixture.create(NodeKind::File, "offline.txt", docs);
    fixture.write(b"written offline", new);
    fixture.drive.fail_uploads(true);
    let changed = Arc::new(Notify::new());
    let uploader = Arc::new(Uploader::new(
        Arc::clone(&changed),
        UploaderConfig {
            device: "laptop".to_owned(),
            idle: Duration::ZERO,
            max_delete: 2,
        },
        Arc::clone(&fixture.downloads),
        Arc::clone(&fixture.drive),
        Arc::clone(&fixture.store),
    ));
    let running = tokio::spawn(Arc::clone(&uploader).run(|_| {}));
    // The first try could not send the file.
    time::timeout(
        LIMIT,
        fixture.drive.connectivity().offline(),
    )
    .await
    .unwrap();
    assert_eq!(fixture.pending().uploads, 1);
    // At once, or after `LOST_RETRY` when the network returns before the uploader waits for it.
    fixture.drive.fail_uploads(false);
    let sent = async {
        while fixture.pending().uploads > 0 {
            changed.notified().await;
        }
    };
    time::timeout(LIMIT, sent).await.unwrap();
    running.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn writes_during_an_upload_trigger_another_one() {
    let fixture = fixture().await;
    let docs = fixture.inode(&["Documents"]);
    let new = fixture.create(NodeKind::File, "n.txt", docs);
    fixture.write(b"first", new);
    let stale = fixture.store.lock().unwrap().write_number(new).unwrap();
    fixture.write(b"second", new);
    // Simulate an upload that started before the second write.
    locked(&fixture.store, |store| {
        return store.reserve_drive_id(&file_id("remote-n"), new);
    })
    .unwrap();
    let item = testing::item(
        "remote-n",
        "text/plain",
        "n.txt",
        fixture.docs_id.as_str(),
        99,
    );
    fixture
        .store
        .lock()
        .unwrap()
        .finish_upload(new, &item, None, stale)
        .unwrap();
    let node = fixture.node(&["Documents", "n.txt"]);
    assert!(
        node.edits.is_edited,
        "written again since: upload again"
    );
    assert!(!node.edits.is_new);
}

/// `mv -f` from the desktop trash over a file of Drive.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_that_leaves_the_desktop_trash_forgets_its_old_item() {
    let fixture = fixture().await;
    let id_b = fixture.drive.create_file(b"b", "b.txt", &fixture.docs_id);
    fixture.poll().await;
    fixture.cache(&["Documents", "a.txt"]).await;
    let file_a = fixture.node(&["Documents", "a.txt"]);
    let file_b = fixture.inode(&["Documents", "b.txt"]);
    fixture.move_to_trash(&["Documents", "a.txt"]).unwrap();
    fixture.uploader.pass().await;
    locked(&fixture.store, |store| {
        return store.replace_content(file_a.inode, file_b);
    })
    .unwrap();
    fixture.uploader.pass().await;

    fixture.drive.untrash(&file_a.drive_id());
    fixture.poll().await;
    assert_eq!(
        fixture.node(&["Documents", "a.txt"]).drive_id(),
        file_a.drive_id()
    );
    assert_eq!(
        fixture.node(&["Documents", "b.txt"]).drive_id(),
        id_b
    );
    fixture.move_to_trash(&["Documents", "b.txt"]).unwrap();
    fixture.uploader.pass().await;
    assert!(fixture.drive.item(&id_b).unwrap().trashed);
}

/// A page of changes read before the move to the desktop trash, and applied after it.
#[tokio::test(flavor = "multi_thread")]
async fn an_older_page_leaves_a_trashed_folder_whole() {
    for sent_first in [false, true] {
        let fixture = fixture().await;
        let file_a = fixture.node(&["Documents", "a.txt"]);
        fixture.drive.update_content(b"v2", &file_a.drive_id());
        let token = locked(&fixture.store, |store| {
            return store.change_token();
        })
        .unwrap()
        .unwrap();
        let page = fixture.drive.changes(&token).await.unwrap();
        fixture.move_to_trash(&["Documents"]).unwrap();
        if sent_first {
            fixture.uploader.pass().await;
        }
        locked(&fixture.store, |store| {
            return store.apply_changes(
                &page.changes,
                &page.new_start_page_token.unwrap(),
            );
        })
        .unwrap();
        fixture.uploader.pass().await;
        let trashed = fixture.node(&[
            ".Trash-1000",
            "files",
            "Documents",
            "a.txt",
        ]);
        assert_eq!(
            trashed.inode, file_a.inode,
            "sent first: {sent_first}"
        );
    }
}

/// Drive reports the folder only.
#[tokio::test(flavor = "multi_thread")]
async fn a_restored_folder_comes_back_with_its_contents_and_its_local_work() {
    let fixture = fixture().await;
    fixture.cache(&["Documents", "a.txt"]).await;
    let docs = fixture.inode(&["Documents"]);
    for name in ["new.txt", ".~lock.new.txt"] {
        let inode = fixture.create(NodeKind::File, name, docs);
        fixture.write(b"draft", inode);
    }
    fixture.move_to_trash(&["Documents"]).unwrap();
    fixture.uploader.pass().await;
    fixture.drive.untrash(&fixture.docs_id);
    fixture.poll().await;

    assert!(fixture.node(&["Documents", "a.txt"]).is_cached());
    assert!(
        fixture.node(&["Documents", ".~lock.new.txt"]).is_excluded,
        "never sent to Drive"
    );
    fixture.uploader.pass().await;
    assert_eq!(
        fixture.remote_names(&fixture.docs_id),
        ["a.txt", "new.txt"]
    );
    let sent = fixture.node(&["Documents", "new.txt"]);
    assert_eq!(
        fixture.drive.content(&sent.drive_id()).unwrap(),
        b"draft"
    );
}

#[tokio::test]
async fn an_item_restored_before_the_answer_to_its_deletion_comes_back() {
    let fixture = fixture().await;
    let file_a = fixture.node(&["Documents", "a.txt"]);
    locked(&fixture.store, |store| {
        return store.delete_local(file_a.inode);
    })
    .unwrap();
    let answer = fixture.drive.trash(&file_a.drive_id()).await.unwrap();
    fixture.drive.untrash(&file_a.drive_id());
    fixture.poll().await;
    assert_eq!(
        fixture.find(&["Documents", "a.txt"]),
        None,
        "the deletion wins until its answer"
    );

    locked(&fixture.store, |store| {
        return store.finish_deletion(&file_a.drive_id(), answer);
    })
    .unwrap();
    fixture.poll().await;
    assert_eq!(
        fixture.node(&["Documents", "a.txt"]).drive_id(),
        file_a.drive_id()
    );
    assert_eq!(
        locked(&fixture.store, |store| {
            return store.doubts();
        })
        .unwrap(),
        []
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn text_of_the_desktop_trash_goes_to_drive_with_the_restored_file() {
    for changed_on_drive in [false, true] {
        for edited_in_trash in [false, true] {
            let fixture = fixture().await;
            fixture.cache(&["Documents", "a.txt"]).await;
            let file_a = fixture.node(&["Documents", "a.txt"]);
            if !edited_in_trash {
                fixture.write(b"edited", file_a.inode);
            }
            fixture.move_to_trash(&["Documents", "a.txt"]).unwrap();
            if edited_in_trash {
                fixture.write(b"edited", file_a.inode);
            }
            fixture.uploader.pass().await;
            if changed_on_drive {
                fixture.drive.update_content(b"phone", &file_a.drive_id());
            }
            fixture.drive.untrash(&file_a.drive_id());
            fixture.poll().await;
            fixture.uploader.pass().await;

            let mut contents: Vec<Vec<u8>> = fixture
                .drive
                .children(&fixture.docs_id)
                .iter()
                .map(|item| return fixture.drive.content(&item.id).unwrap())
                .collect();
            contents.sort();
            let mut expected = vec![b"edited".to_vec()];
            expected.extend(changed_on_drive.then(|| return b"phone".to_vec()));
            assert_eq!(
                contents, expected,
                "edited in the trash: {edited_in_trash}"
            );
            assert_eq!(
                fixture.pending(),
                PendingStats::default()
            );
        }
    }
}

/// An editor that writes a new file, then renames it over the old one.
#[tokio::test(flavor = "multi_thread")]
async fn text_saved_in_a_trashed_folder_goes_to_drive_with_the_restored_folder() {
    let fixture = fixture().await;
    fixture.cache(&["Documents", "a.txt"]).await;
    let file_a = fixture.node(&["Documents", "a.txt"]);
    let docs = fixture.inode(&["Documents"]);
    fixture.move_to_trash(&["Documents"]).unwrap();
    let saved = fixture.create(NodeKind::File, "a.txt.tmp", docs);
    fixture.write(b"edited", saved);
    locked(&fixture.store, |store| {
        return store.replace_content(saved, file_a.inode);
    })
    .unwrap();
    fixture.uploader.pass().await;
    fixture.drive.untrash(&fixture.docs_id);
    fixture.poll().await;
    fixture.uploader.pass().await;

    assert_eq!(
        fixture.remote_names(&fixture.docs_id),
        ["a.txt"]
    );
    assert_eq!(
        fixture.drive.content(&file_a.drive_id()).unwrap(),
        b"edited"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_change_that_drive_refuses_is_shown_until_a_new_try() {
    let fixture = fixture().await;
    fixture.drive.refuse(
        Some(RemoteError::refused(
            RemoteCause::AccessDenied,
            "no right",
        )),
        "mkdir:Shared",
    );
    let docs = fixture.inode(&["Documents"]);
    let shared = fixture.create(NodeKind::Directory, "Shared", docs);
    let below = fixture.create(NodeKind::Directory, "Below", shared);
    fixture.create(NodeKind::File, "n.txt", below);
    fixture.uploader.pass().await;
    let refused = ItemFailure {
        name: "Shared".to_owned(),
        needs_user: true,
        reason: FailureReason::AccessDenied,
        waiting: 2,
    };
    assert_eq!(fixture.report().failures, [refused]);
    fixture.uploader.pass().await;
    assert_eq!(
        fixture.drive.writes(),
        ["mkdir:Shared"],
        "not tried again"
    );

    fixture.drive.refuse(None, "mkdir:Shared");
    fixture.uploader.retry().unwrap();
    fixture.uploader.pass().await;
    assert_eq!(fixture.report().failures, []);
    assert_eq!(
        fixture.pending(),
        PendingStats::default()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_name_starts_a_refused_change_again() {
    let fixture = fixture().await;
    let refusal = RemoteError::refused(RemoteCause::AccessDenied, "no right");
    fixture.drive.refuse(Some(refusal), "mkdir:Bad");
    let folder = fixture.create(NodeKind::Directory, "Bad", ROOT_INODE);
    fixture.uploader.pass().await;
    assert_eq!(fixture.report().failures.len(), 1);

    fixture.rename(folder, "Good", ROOT_INODE);
    fixture.uploader.pass().await;
    assert_eq!(fixture.report().failures, []);
    assert!(fixture.node(&["Good"]).file_id.is_some());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_full_drive_lets_the_folders_and_the_moves_go() {
    let fixture = fixture().await;
    let full = RemoteError::refused(RemoteCause::DriveFull, "quota");
    fixture.drive.refuse(Some(full), "create:");
    let docs = fixture.inode(&["Documents"]);
    let new = fixture.create(NodeKind::File, "n.txt", docs);
    fixture.write(b"new", new);
    fixture.create(NodeKind::Directory, "Folder", docs);
    let file_a = fixture.inode(&["Documents", "a.txt"]);
    fixture.rename(file_a, "b.txt", docs);
    fixture.uploader.pass().await;
    assert_eq!(
        fixture.pending(),
        PendingStats {
            upload_bytes: 3,
            uploads: 1,
            ..PendingStats::default()
        }
    );
    assert_eq!(
        fixture.report().failures[0].reason,
        FailureReason::DriveFull
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_conflict_is_shown_although_its_copy_cannot_go() {
    let fixture = fixture().await;
    fixture.cache(&["Documents", "a.txt"]).await;
    let file_a = fixture.node(&["Documents", "a.txt"]);
    fixture.write(b"local edit", file_a.inode);
    fixture.drive.update_content(b"remote edit", &file_a.drive_id());
    let full = RemoteError::refused(RemoteCause::DriveFull, "quota");
    fixture.drive.refuse(Some(full), "create:");
    let outcome = fixture.uploader.pass().await;
    assert_ne!(outcome.invalidations, []);
    assert_eq!(fixture.report().conflicts.len(), 1);
    assert_eq!(fixture.pending().uploads, 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_move_during_the_reading_of_the_queue_stops_the_deletion() {
    let fixture = fixture().await;
    let sub_id = fixture.drive.add_folder("Sub", &fixture.docs_id);
    fixture.drive.create_file(b"kept", "kept.txt", &sub_id);
    fixture.poll().await;
    let sub = fixture.inode(&["Documents", "Sub"]);
    let kept = fixture.inode(&["Documents", "Sub", "kept.txt"]);
    fixture.rename(kept, "kept.txt", ROOT_INODE);
    fixture.store.lock().unwrap().delete_local(sub).unwrap();
    let work = fixture.uploader.worker.work();
    let deletion = locked(&fixture.store, |store| {
        return store.deletions();
    })
    .unwrap()
    .remove(0);
    let job = QueuedChange::from(deletion);
    assert_eq!(work.run(&job).await, Ok(None));
    assert!(!fixture.drive.item(&sub_id).unwrap().trashed);
    fixture.uploader.pass().await;
    assert!(fixture.drive.item(&sub_id).unwrap().trashed);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_deletion_waits_for_the_requests_that_use_its_folder() {
    let fixture = Arc::new(fixture().await);
    let gone = fixture.create(NodeKind::Directory, "Gone", ROOT_INODE);
    fixture.uploader.pass().await;
    let docs = fixture.inode(&["Documents"]);
    let new = fixture.create(NodeKind::File, "new.txt", gone);
    fixture.write(b"new", new);
    let during = Arc::clone(&fixture);
    // Drive puts the file into the folder, and the user takes it out and deletes the folder.
    fixture.drive.before_next_answer(move || {
        during.rename(new, "new.txt", docs);
        during.store.lock().unwrap().delete_local(gone).unwrap();
        let ready = during.uploader.worker.work().ready().unwrap();
        let is_going = ready.jobs.iter().any(|job| return job.action == Action::Delete);
        assert!(!is_going, "the folder is in use");
    });
    fixture.uploader.pass().await;
    assert_eq!(
        fixture.remote_names(&fixture.docs_id),
        ["a.txt", "new.txt"]
    );
    assert_eq!(
        fixture.remote_names(&ROOT_ID),
        ["Documents"]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_file_deleted_during_its_creation_does_not_come_back() {
    let fixture = Arc::new(fixture().await);
    let docs = fixture.inode(&["Documents"]);
    let new = fixture.create(NodeKind::File, "new.txt", docs);
    fixture.write(b"new", new);
    let during = Arc::clone(&fixture);
    fixture.drive.before_next_answer(move || {
        during.store.lock().unwrap().delete_local(new).unwrap();
        let ready = during.uploader.worker.work().ready().unwrap();
        assert_eq!(
            ready.jobs,
            [],
            "the creation is not done"
        );
    });
    fixture.uploader.pass().await;
    assert_eq!(
        fixture.remote_names(&fixture.docs_id),
        ["a.txt"]
    );
    assert_eq!(
        fixture.pending(),
        PendingStats::default()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_atomic_save_waits_for_the_upload_before_it() {
    let fixture = Arc::new(fixture().await);
    fixture.cache(&["Documents", "a.txt"]).await;
    let file = fixture.inode(&["Documents", "a.txt"]);
    fixture.write(b"first save", file);
    let docs = fixture.inode(&["Documents"]);
    let during = Arc::clone(&fixture);
    fixture.drive.before_next_answer(move || {
        let temp = during.create(NodeKind::File, "temp.txt", docs);
        during.write(b"second save", temp);
        during.store.lock().unwrap().replace_content(temp, file).unwrap();
        let ready = during.uploader.worker.work().ready().unwrap();
        assert_eq!(
            ready.jobs,
            [],
            "one request at a time for an item"
        );
    });
    fixture.uploader.pass().await;
    let item = fixture.drive.children(&fixture.docs_id).pop().unwrap();
    assert_eq!(item.size, Some(11));
    assert_eq!(
        fixture.pending(),
        PendingStats::default()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn one_deletion_is_read_as_in_the_full_list() {
    let fixture = fixture().await;
    let store = || return fixture.store.lock().unwrap();
    let docs = fixture.inode(&["Documents"]);
    store().delete_local(docs).unwrap();
    let all = store().deletions().unwrap();
    assert_eq!(all.len(), 1);
    assert_eq!(
        store().deletion(all[0].id).unwrap().as_ref(),
        all.first()
    );
    assert_eq!(
        store().unconfirmed_deletions().unwrap(),
        HeldDeletions::of(&all).count
    );
    fixture.uploader.pass().await;
    assert_eq!(
        store().deletion(all[0].id).unwrap(),
        None
    );
    assert_eq!(
        store().unconfirmed_deletions().unwrap(),
        0
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_confirmation_leaves_out_a_deletion_given_up() {
    let fixture = fixture().await;
    let refusal = RemoteError::refused(RemoteCause::AccessDenied, "no right");
    fixture.drive.refuse(Some(refusal), "trash:");
    let file = fixture.inode(&["Documents", "a.txt"]);
    fixture.store.lock().unwrap().delete_local(file).unwrap();
    fixture.uploader.pass().await;
    assert_eq!(fixture.report().failures.len(), 1);

    let none_shown = HeldDeletions::of(&[]);
    assert!(fixture.uploader.confirm_deletions(none_shown.list).unwrap());
    fixture.uploader.retry().unwrap();
    let waiting = fixture.store.lock().unwrap().deletions().unwrap();
    assert!(!waiting[0].is_confirmed);
}

#[tokio::test(start_paused = true)]
async fn the_deletions_wait_until_the_user_stops() {
    let fixture = fixture_idle(Duration::from_secs(2)).await;
    let work = fixture.uploader.worker.work();
    let file = fixture.inode(&["Documents", "a.txt"]);
    fixture.store.lock().unwrap().delete_local(file).unwrap();
    let ready = work.ready().unwrap();
    assert_eq!(ready.jobs, []);
    assert_eq!(ready.next, Some(Duration::from_secs(2)));

    time::sleep(Duration::from_secs(1)).await;
    let docs = fixture.inode(&["Documents"]);
    fixture.store.lock().unwrap().delete_local(docs).unwrap();
    assert_eq!(
        work.ready().unwrap().next,
        Some(Duration::from_secs(2)),
        "another deletion starts the wait again"
    );
    time::sleep(Duration::from_secs(2)).await;
    let waiting = work.ready().unwrap();
    assert_eq!(waiting.jobs.len(), 2);
    assert_eq!(waiting.next, None);
}
