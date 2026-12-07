//! End-to-end tests: a real FUSE mount on the in-memory Drive.
//! They need `/dev/fuse` and `fusermount3`: run `cargo test -- --include-ignored`.

use std::fs;
use std::io::{ErrorKind, Read as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::reveal::{Change, Known, NewItem, Place};
use crate::{FsOptions, Hooks, Invalidator, LokalFs};
use fuser::{BackgroundSession, Config, MountOption, Notifier};
use lokaldrive_core::cache::Downloads;
use lokaldrive_core::remote::Quota;
use lokaldrive_core::sync::{initial_sync, poll_changes};
use lokaldrive_core::testing::{FakeDrive, ROOT_ID};
use lokaldrive_core::upload::{Uploader, UploaderConfig};
use lokaldrive_core::{Inode, Pin, ROOT_INODE, Store};
use nix::sys::inotify::{AddWatchFlags, InitFlags, Inotify};

struct Mounted {
    dir: tempfile::TempDir,
    downloads: Arc<Downloads<FakeDrive>>,
    drive: Arc<FakeDrive>,
    hooks: Arc<TestHooks>,
    invalidator: Invalidator<FakeDrive>,
    mount_point: PathBuf,
    notifier: Notifier,
    runtime: tokio::runtime::Runtime,
    session: Option<BackgroundSession>,
    store: Arc<Mutex<Store>>,
    uploader: Uploader<FakeDrive>,
}

impl Mounted {
    fn ls(&self, relative: &str) -> Vec<String> {
        let mut names: Vec<_> = fs::read_dir(self.path(relative))
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    fn new(drive: FakeDrive) -> Self {
        Self::with_mode(drive, false)
    }

    /// A mount at `mount_point`, or at a new folder.
    fn on(drive: FakeDrive, mount_point: Option<PathBuf>, writable: bool) -> Self {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let drive = Arc::new(drive);
        let store = Arc::new(Mutex::new(
            Store::open(&dir.path().join("state.db")).unwrap(),
        ));
        runtime.block_on(initial_sync(&*drive, &store)).unwrap();
        let downloads = Arc::new(
            Downloads::new(
                dir.path().join("blobs"),
                runtime.handle().clone(),
                1 << 30,
                Arc::clone(&drive),
                Arc::clone(&store),
            )
            .unwrap(),
        );
        let meta = fs::metadata(dir.path()).unwrap();
        let uploader = Uploader::new(
            Arc::default(),
            UploaderConfig {
                device: "test".to_owned(),
                idle: Duration::ZERO,
                max_delete: 50,
            },
            Arc::clone(&downloads),
            Arc::clone(&drive),
            Arc::clone(&store),
        );
        let hooks = Arc::new(TestHooks {
            changes: AtomicUsize::new(0),
            store: Arc::clone(&store),
        });
        let mount_point = mount_point.unwrap_or_else(|| {
            let new = dir.path().join("mnt");
            fs::create_dir(&new).unwrap();
            new
        });
        let fs = LokalFs::new(
            Arc::clone(&downloads),
            Arc::clone(&hooks) as Arc<dyn Hooks>,
            FsOptions {
                gid: std::os::unix::fs::MetadataExt::gid(&meta),
                mount_point: mount_point.clone(),
                thumbnail_max_bytes: Arc::new(std::sync::atomic::AtomicU64::new(u64::MAX)),
                ttl: Duration::from_secs(3600),
                uid: std::os::unix::fs::MetadataExt::uid(&meta),
                writable,
            },
            Arc::clone(&store),
        );
        let invalidator = fs.invalidator();
        let mut config = Config::default();
        config.mount_options.extend([
            MountOption::FSName("lokaldrive-test".into()),
            access(writable),
            MountOption::DefaultPermissions,
        ]);
        config.n_threads = Some(4);
        let session = fuser::spawn_mount(fs, &mount_point, &config).unwrap();
        invalidator.mounted();
        let notifier = session.notifier();
        Self {
            dir,
            downloads,
            drive,
            hooks,
            invalidator,
            mount_point,
            notifier,
            runtime,
            session: Some(session),
            store,
            uploader,
        }
    }

    fn path(&self, relative: &str) -> PathBuf {
        self.mount_point.join(relative)
    }

    /// One pass of the uploader, then one poll (as the daemon would do).
    fn push(&self) {
        let outcome = self.runtime.block_on(self.uploader.pass());
        self.invalidator.apply(&self.notifier, &outcome);
        assert_eq!(
            self.uploader.report().failures,
            Vec::<(String, String)>::new()
        );
        self.sync();
    }

    fn remote_child(&self, name: &str, parent: &str) -> Option<lokaldrive_core::RemoteItem> {
        self.drive
            .children(parent)
            .into_iter()
            .find(|i| i.name == name)
    }

    /// One polling cycle of the daemon.
    fn sync(&self) {
        let outcome = self
            .runtime
            .block_on(poll_changes(&*self.drive, &self.store))
            .unwrap();
        self.invalidator.apply(&self.notifier, &outcome);
    }

    fn with_mode(drive: FakeDrive, writable: bool) -> Self {
        Self::on(drive, None, writable)
    }

    fn writable(drive: FakeDrive) -> Self {
        Self::with_mode(drive, true)
    }
}

impl Drop for Mounted {
    fn drop(&mut self) {
        if let Some(session) = self.session.take() {
            session.umount_and_join().unwrap();
        }
    }
}

/// Records local changes; pins go straight to the store.
struct TestHooks {
    changes: AtomicUsize,
    store: Arc<Mutex<Store>>,
}

impl Hooks for TestHooks {
    fn local_change(&self) {
        self.changes.fetch_add(1, Ordering::SeqCst);
    }

    fn set_pin(&self, inode: Inode, pin: Pin) -> Result<(), String> {
        self.store
            .lock()
            .unwrap()
            .set_pin(inode, pin)
            .map_err(|e| e.to_string())
    }
}

#[test]
#[ignore = "mounts a FUSE filesystem"]
fn a_download_still_running_lands_in_the_desktop_trash() {
    // The download is held after its first chunk while the file goes to the trash.
    let gate = Arc::new(tokio::sync::Semaphore::new(1));
    let mut drive = FakeDrive::default();
    drive.chunk_gate = Some(Arc::clone(&gate));
    drive.create_file(b"first, then the rest", "notes.txt", ROOT_ID);
    let m = Mounted::writable(drive);
    let open = fs::File::open(m.path("notes.txt")).unwrap();

    fs::create_dir_all(m.path(".Trash-1000/files")).unwrap();
    let release = {
        let gate = Arc::clone(&gate);
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            gate.add_permits(64);
        })
    };
    fs::rename(m.path("notes.txt"), m.path(".Trash-1000/files/notes.txt")).unwrap();
    // The move waited for the download: the trash copy is whole at once.
    assert_eq!(
        read(&m.path(".Trash-1000/files/notes.txt")),
        b"first, then the rest"
    );
    release.join().unwrap();
    drop(open);
}

#[test]
#[ignore = "mounts a FUSE filesystem"]
fn a_file_open_for_writing_keeps_its_content() {
    let drive = FakeDrive::default();
    drive.create_file(b"old content", "notes.txt", ROOT_ID);
    let m = Mounted::writable(drive);
    assert_eq!(read(&m.path("notes.txt")), b"old content");
    // Open for writing, not written yet: "free up space" runs on the folder.
    let mut file = fs::OpenOptions::new()
        .write(true)
        .open(m.path("notes.txt"))
        .unwrap();
    m.downloads.free(lokaldrive_core::ROOT_INODE).unwrap();
    std::io::Write::write_all(&mut file, b"NEW").unwrap();
    drop(file);
    assert_eq!(read(&m.path("notes.txt")), b"NEW content");
}

#[test]
#[ignore = "mounts a FUSE filesystem"]
fn a_folder_with_only_hidden_shortcuts_is_empty() {
    // A shortcut to an item outside the Drive is not shown: the folder looks empty.
    let drive = FakeDrive::default();
    let old = drive.create_folder("Old", ROOT_ID);
    drive.create_shortcut("Hors de Mon Drive", &old, "not-in-my-drive");
    let target = drive.create_folder("Target", ROOT_ID);
    drive.create_shortcut("Hors de Mon Drive", &target, "not-in-my-drive");
    drive.create_folder("New", ROOT_ID);
    let m = Mounted::writable(drive);
    assert_eq!(m.ls("Old"), Vec::<String>::new());

    fs::remove_dir(m.path("Old")).unwrap();
    fs::rename(m.path("New"), m.path("Target")).unwrap();
    assert_eq!(m.ls(""), ["Target"]);
}

#[test]
#[ignore = "mounts a FUSE filesystem"]
fn a_new_item_in_a_renamed_folder_wakes_the_folder_watchers() {
    let drive = FakeDrive::default();
    let projets = drive.create_folder("Projets", ROOT_ID);
    let m = Mounted::writable(drive);
    assert_eq!(m.ls(""), ["Projets"]);
    assert_eq!(m.ls("Projets"), Vec::<String>::new());
    let inotify = Inotify::init(InitFlags::IN_NONBLOCK).unwrap();
    for folder in ["", "Projets"] {
        inotify
            .add_watch(&m.path(folder), AddWatchFlags::IN_ALL_EVENTS)
            .unwrap();
    }

    m.drive.rename(&projets, "Projects");
    m.drive.create_file(b"new", "new.txt", &projets);
    m.sync();
    assert_eq!(m.ls(""), ["Projects"]);
    assert_eq!(m.ls("Projects"), ["new.txt"]);
    assert_eq!(
        name_events(3, &inotify),
        [
            ("create", "new.txt".to_owned()),
            ("moved_from", "Projets".to_owned()),
            ("moved_to", "Projects".to_owned()),
        ]
    );
}

#[test]
#[ignore = "mounts a FUSE filesystem"]
fn a_new_remote_folder_wakes_the_folder_watchers() {
    // Nautilus and Nemo add an item to an open folder only on an inotify event.
    let drive = FakeDrive::default();
    let docs = drive.create_folder("Documents", ROOT_ID);
    let m = Mounted::writable(drive);
    assert_eq!(m.ls("Documents"), Vec::<String>::new());
    let inotify = Inotify::init(InitFlags::IN_NONBLOCK).unwrap();
    inotify
        .add_watch(&m.path("Documents"), AddWatchFlags::IN_ALL_EVENTS)
        .unwrap();

    let famille = m.drive.create_folder("famille", &docs);
    m.drive.create_file(b"hello", "notes.txt", &docs);
    m.drive.create_shortcut("raccourci", &docs, &famille);
    m.sync();
    assert_eq!(m.ls("Documents"), ["famille", "notes.txt", "raccourci"]);
    assert_eq!(
        name_events(3, &inotify),
        [
            ("create", "famille".to_owned()),
            ("create", "notes.txt".to_owned()),
            ("create", "raccourci".to_owned()),
        ]
    );
    // The reveal changes nothing on Drive.
    assert_eq!(m.hooks.changes.load(Ordering::SeqCst), 0);
    assert_eq!(read(&m.path("Documents/notes.txt")), b"hello");
    assert_eq!(
        fs::read_link(m.path("Documents/raccourci")).unwrap(),
        PathBuf::from("famille")
    );
}

#[test]
#[ignore = "mounts a FUSE filesystem"]
fn a_read_only_mount_shows_new_remote_items() {
    let drive = FakeDrive::default();
    let docs = drive.create_folder("Documents", ROOT_ID);
    let m = Mounted::new(drive);
    assert_eq!(m.ls("Documents"), Vec::<String>::new());

    m.drive.create_file(b"new", "new.txt", &docs);
    m.sync();
    assert_eq!(m.ls("Documents"), ["new.txt"]);
    assert_eq!(read(&m.path("Documents/new.txt")), b"new");
}

#[test]
#[ignore = "mounts a FUSE filesystem"]
fn a_remote_atomic_save_keeps_the_new_file_in_the_folder() {
    // An editor on another computer renames a.txt to a.txt~, then writes a new a.txt.
    let drive = FakeDrive::default();
    let docs = drive.create_folder("Documents", ROOT_ID);
    let a = drive.create_file(b"old", "a.txt", &docs);
    let m = Mounted::writable(drive);
    assert_eq!(m.ls("Documents"), ["a.txt"]);
    let inotify = Inotify::init(InitFlags::IN_NONBLOCK).unwrap();
    inotify
        .add_watch(&m.path("Documents"), AddWatchFlags::IN_ALL_EVENTS)
        .unwrap();

    m.drive.rename(&a, "a.txt~");
    m.drive.create_file(b"new", "a.txt", &docs);
    m.sync();
    assert_eq!(m.ls("Documents"), ["a.txt", "a.txt~"]);
    assert_eq!(
        name_events(3, &inotify),
        [
            ("create", "a.txt".to_owned()),
            ("moved_from", "a.txt".to_owned()),
            ("moved_to", "a.txt~".to_owned()),
        ]
    );
    assert_eq!(read(&m.path("Documents/a.txt")), b"new");
    assert_eq!(m.hooks.changes.load(Ordering::SeqCst), 0);
}

#[test]
#[ignore = "mounts a FUSE filesystem"]
fn a_remote_move_into_a_new_folder_wakes_the_folder_watchers() {
    let drive = FakeDrive::default();
    let docs = drive.create_folder("Documents", ROOT_ID);
    let photo = drive.create_file(b"jpg", "a.jpg", &docs);
    let m = Mounted::writable(drive);
    assert_eq!(m.ls("Documents"), ["a.jpg"]);
    let inotify = Inotify::init(InitFlags::IN_NONBLOCK).unwrap();
    inotify
        .add_watch(&m.path("Documents"), AddWatchFlags::IN_ALL_EVENTS)
        .unwrap();

    let photos = m.drive.create_folder("Photos", &docs);
    m.drive.move_to(&photo, &photos);
    m.sync();
    assert_eq!(m.ls("Documents"), ["Photos"]);
    assert_eq!(m.ls("Documents/Photos"), ["a.jpg"]);
    assert_eq!(
        name_events(2, &inotify),
        [
            ("create", "Photos".to_owned()),
            ("moved_from", "a.jpg".to_owned()),
        ]
    );
}

#[test]
#[ignore = "mounts a FUSE filesystem"]
fn a_remote_removal_wakes_the_folder_watchers() {
    let drive = FakeDrive::default();
    let docs = drive.create_folder("Documents", ROOT_ID);
    let a = drive.create_file(b"a", "a.txt", &docs);
    let old = drive.create_folder("Old", &docs);
    drive.create_file(b"b", "b.txt", &old);
    let m = Mounted::writable(drive);
    assert_eq!(m.ls("Documents"), ["Old", "a.txt"]);
    let inotify = Inotify::init(InitFlags::IN_NONBLOCK).unwrap();
    inotify
        .add_watch(&m.path("Documents"), AddWatchFlags::IN_ALL_EVENTS)
        .unwrap();

    m.drive.delete(&a);
    m.drive.trash(&old);
    m.sync();
    assert_eq!(m.ls("Documents"), Vec::<String>::new());
    assert_eq!(
        name_events(2, &inotify),
        [("delete", "Old".to_owned()), ("delete", "a.txt".to_owned())]
    );
    assert_eq!(m.hooks.changes.load(Ordering::SeqCst), 0);
}

#[test]
#[ignore = "mounts a FUSE filesystem"]
fn a_remote_rename_wakes_the_folder_watchers() {
    let drive = FakeDrive::default();
    let docs = drive.create_folder("Documents", ROOT_ID);
    let a = drive.create_file(b"a", "a.txt", &docs);
    let c = drive.create_file(b"c", "c.txt", &docs);
    let other = drive.create_folder("Other", ROOT_ID);
    let m = Mounted::writable(drive);
    assert_eq!(m.ls("Documents"), ["a.txt", "c.txt"]);
    assert_eq!(m.ls("Other"), Vec::<String>::new());
    let inotify = Inotify::init(InitFlags::IN_NONBLOCK).unwrap();
    for folder in ["Documents", "Other"] {
        inotify
            .add_watch(&m.path(folder), AddWatchFlags::IN_ALL_EVENTS)
            .unwrap();
    }

    m.drive.rename(&a, "b.txt");
    m.drive.move_to(&c, &other);
    m.sync();
    assert_eq!(m.ls("Documents"), ["b.txt"]);
    assert_eq!(m.ls("Other"), ["c.txt"]);
    assert_eq!(
        name_events(4, &inotify),
        [
            ("moved_from", "a.txt".to_owned()),
            ("moved_from", "c.txt".to_owned()),
            ("moved_to", "b.txt".to_owned()),
            ("moved_to", "c.txt".to_owned()),
        ]
    );
    assert_eq!(read(&m.path("Documents/b.txt")), b"a");
    assert_eq!(read(&m.path("Other/c.txt")), b"c");
    assert_eq!(m.hooks.changes.load(Ordering::SeqCst), 0);
}

#[test]
#[ignore = "mounts a FUSE filesystem"]
fn a_remote_replacement_by_the_same_name_wakes_the_folder_watchers() {
    let drive = FakeDrive::default();
    let docs = drive.create_folder("Documents", ROOT_ID);
    let a = drive.create_file(b"old", "a.txt", &docs);
    let m = Mounted::writable(drive);
    assert_eq!(m.ls("Documents"), ["a.txt"]);
    let inotify = Inotify::init(InitFlags::IN_NONBLOCK).unwrap();
    inotify
        .add_watch(&m.path("Documents"), AddWatchFlags::IN_ALL_EVENTS)
        .unwrap();

    m.drive.delete(&a);
    m.drive.create_file(b"new", "a.txt", &docs);
    m.sync();
    assert_eq!(m.ls("Documents"), ["a.txt"]);
    // The removal comes first: the folder keeps the new a.txt.
    assert_eq!(
        name_events(2, &inotify),
        [
            ("create", "a.txt".to_owned()),
            ("delete", "a.txt".to_owned())
        ]
    );
    assert_eq!(read(&m.path("Documents/a.txt")), b"new");
    assert_eq!(m.hooks.changes.load(Ordering::SeqCst), 0);
}

#[test]
#[ignore = "mounts a FUSE filesystem"]
fn a_replay_after_a_new_mount_writes_nothing_in_it() {
    // After an eject, another FUSE filesystem can take the mount point.
    // The first replay comes after it: the device of the mount comes from the mount.
    let mut m = Mounted::writable(FakeDrive::default());
    assert_eq!(m.ls(""), Vec::<String>::new());
    m.drive.create_folder("famille", ROOT_ID);
    crate::unmount(m.session.take().unwrap()).unwrap();
    let other = Mounted::on(FakeDrive::default(), Some(m.mount_point.clone()), true);
    assert_eq!(other.ls(""), Vec::<String>::new());

    m.sync();
    assert_eq!(other.ls(""), Vec::<String>::new());
    assert_eq!(other.hooks.changes.load(Ordering::SeqCst), 0);
}

#[test]
#[ignore = "mounts a FUSE filesystem"]
fn a_replay_after_the_unmount_writes_nothing_on_the_disk() {
    let mut m = Mounted::writable(FakeDrive::default());
    assert_eq!(m.ls(""), Vec::<String>::new());
    m.drive.create_folder("famille", ROOT_ID);
    let session = m.session.take().unwrap();
    crate::unmount(session).unwrap();

    // The poll ends after the unmount: the folder under the mount point must stay empty.
    m.sync();
    assert_eq!(fs::read_dir(&m.mount_point).unwrap().count(), 0);
}

#[test]
#[ignore = "mounts a FUSE filesystem"]
fn a_replay_without_its_plan_changes_nothing_on_drive() {
    // A second plan of the same change finds no hidden name and no ghost.
    let drive = FakeDrive::default();
    let docs = drive.create_folder("Documents", ROOT_ID);
    drive.create_file(b"a", "a.txt", &docs);
    drive.create_file(b"b", "b.txt", &docs);
    let m = Mounted::writable(drive);
    assert_eq!(m.ls("Documents"), ["a.txt", "b.txt"]);
    let (folder, a, b) = {
        let store = m.store.lock().unwrap();
        let folder = store.lookup("Documents", ROOT_INODE).unwrap().unwrap();
        let a = store.lookup("a.txt", folder.inode).unwrap().unwrap();
        let b = store.lookup("b.txt", folder.inode).unwrap().unwrap();
        (folder, a, b)
    };
    let place = |name: &str| Place {
        name: name.to_owned(),
        parent: folder.inode,
        path: PathBuf::from("Documents").join(name),
    };

    m.invalidator.replay(&[
        Change::Create {
            item: Box::new(NewItem {
                link: None,
                node: folder.clone(),
            }),
            to: place("new"),
        },
        Change::Move {
            from: place("a.txt"),
            known: Known::of(&a),
            to: place("c.txt"),
        },
        Change::Remove {
            from: place("b.txt"),
            known: Known::of(&b),
        },
    ]);
    assert_eq!(m.ls("Documents"), ["a.txt", "b.txt"]);
    assert_eq!(m.hooks.changes.load(Ordering::SeqCst), 0);
}

#[test]
#[ignore = "mounts a FUSE filesystem"]
fn a_swap_of_two_remote_names_keeps_both_items() {
    let drive = FakeDrive::default();
    let docs = drive.create_folder("Documents", ROOT_ID);
    let a = drive.create_file(b"a", "a.txt", &docs);
    let b = drive.create_file(b"b", "b.txt", &docs);
    let m = Mounted::writable(drive);
    assert_eq!(m.ls("Documents"), ["a.txt", "b.txt"]);

    m.drive.rename(&a, "b.txt");
    m.drive.rename(&b, "a.txt");
    m.sync();
    // The store may give a free name such as "b (2).txt". No name must stay hidden.
    let names = m.ls("Documents");
    let mut contents: Vec<Vec<u8>> = names
        .iter()
        .map(|name| read(&m.path(&format!("Documents/{name}"))))
        .collect();
    contents.sort();
    assert_eq!(contents, [b"a".to_vec(), b"b".to_vec()]);
}

#[test]
#[ignore = "mounts a FUSE filesystem"]
fn a_truncation_by_path_wins_over_a_running_download() {
    // truncate(2) by path, without a file handle, while a reader holds the download at one chunk.
    // O_TRUNC and ftruncate(2) open the file first, and the open waits for the download.
    let gate = Arc::new(tokio::sync::Semaphore::new(1));
    let mut drive = FakeDrive::default();
    drive.chunk_gate = Some(Arc::clone(&gate));
    drive.create_file(b"old content from Drive", "notes.txt", ROOT_ID);
    let m = Mounted::writable(drive);
    let reader = fs::File::open(m.path("notes.txt")).unwrap();
    // The standard library has no truncate(2); Python's os.truncate calls it with a path.
    let truncated = std::process::Command::new("python3")
        .arg("-I")
        .arg("-c")
        .arg("import os, sys; os.truncate(sys.argv[1], 0)")
        .arg(m.path("notes.txt"))
        .status()
        .unwrap();
    assert!(truncated.success());
    fs::OpenOptions::new()
        .write(true)
        .open(m.path("notes.txt"))
        .and_then(|mut file| std::io::Write::write_all(&mut file, b"new"))
        .unwrap();
    gate.add_permits(64);
    // The download ends: its part file goes away.
    let blobs = m.dir.path().join("blobs");
    let downloading = || {
        fs::read_dir(&blobs).unwrap().any(|entry| {
            entry
                .unwrap()
                .path()
                .extension()
                .is_some_and(|e| e == "part")
        })
    };
    for _ in 0..200 {
        if !downloading() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(!downloading());
    // The end of the download did not replace the new content.
    assert_eq!(read(&m.path("notes.txt")), b"new");
    drop(reader);
}

fn access(writable: bool) -> MountOption {
    if writable {
        return MountOption::RW;
    }
    MountOption::RO
}

#[test]
#[ignore = "mounts a FUSE filesystem"]
fn an_item_that_leaves_a_renamed_folder_wakes_the_folder_watchers() {
    let drive = FakeDrive::default();
    let projets = drive.create_folder("Projets", ROOT_ID);
    let sub = drive.create_folder("sub", &projets);
    let x = drive.create_file(b"x", "x.txt", &sub);
    let m = Mounted::writable(drive);
    assert_eq!(m.ls(""), ["Projets"]);
    assert_eq!(m.ls("Projets"), ["sub"]);
    assert_eq!(m.ls("Projets/sub"), ["x.txt"]);
    let inotify = Inotify::init(InitFlags::IN_NONBLOCK).unwrap();
    for folder in ["", "Projets", "Projets/sub"] {
        inotify
            .add_watch(&m.path(folder), AddWatchFlags::IN_ALL_EVENTS)
            .unwrap();
    }

    m.drive.rename(&sub, "sub2");
    m.drive.move_to(&x, ROOT_ID);
    m.sync();
    assert_eq!(m.ls(""), ["Projets", "x.txt"]);
    assert_eq!(m.ls("Projets"), ["sub2"]);
    assert_eq!(
        name_events(4, &inotify),
        [
            ("moved_from", "sub".to_owned()),
            ("moved_from", "x.txt".to_owned()),
            ("moved_to", "sub2".to_owned()),
            ("moved_to", "x.txt".to_owned()),
        ]
    );
}

#[test]
#[ignore = "mounts a FUSE filesystem"]
fn atomic_saves_keep_the_drive_identity() {
    let drive = FakeDrive::default();
    let docs = drive.create_folder("Documents", ROOT_ID);
    let report = drive.create_file(b"v1", "report.txt", &docs);
    let m = Mounted::writable(drive);
    assert_eq!(read(&m.path("Documents/report.txt")), b"v1");

    // What editors do: write a temporary file, then rename it over the original.
    fs::write(m.path("Documents/.report.txt.swp~tmp"), b"v2 saved").unwrap();
    fs::rename(
        m.path("Documents/.report.txt.swp~tmp"),
        m.path("Documents/report.txt"),
    )
    .unwrap();
    assert_eq!(read(&m.path("Documents/report.txt")), b"v2 saved");
    assert_eq!(m.ls("Documents"), ["report.txt"]);

    m.push();
    assert_eq!(
        m.drive.content(&report).unwrap(),
        b"v2 saved",
        "same Drive file, new version"
    );
    assert_eq!(
        m.drive.children(&docs).len(),
        1,
        "no temporary file on Drive"
    );
}

#[test]
#[ignore = "mounts a FUSE filesystem"]
fn browse_and_read_with_duplicates_and_google_docs() {
    let drive = FakeDrive::default();
    let docs = drive.create_folder("Documents", ROOT_ID);
    drive.create_file(b"first", "rapport.pdf", &docs);
    drive.create_file(b"second", "rapport.pdf", &docs);
    drive.create_google_doc("Plan", ROOT_ID);
    let big: Vec<u8> = (0..3_000_000u32).map(|i| (i % 251) as u8).collect();
    drive.create_file(&big, "big.bin", ROOT_ID);
    let m = Mounted::new(drive);

    assert_eq!(m.ls(""), ["Documents", "Plan.gdoc", "big.bin"]);
    assert_eq!(m.ls("Documents"), ["rapport (2).pdf", "rapport.pdf"]);
    assert_eq!(read(&m.path("Documents/rapport.pdf")), b"first");
    assert_eq!(read(&m.path("Documents/rapport (2).pdf")), b"second");

    // First read downloads (several chunks), second read is served from the cache.
    assert_eq!(read(&m.path("big.bin")), big);
    assert_eq!(read(&m.path("big.bin")), big);

    let doc = String::from_utf8(read(&m.path("Plan.gdoc"))).unwrap();
    assert!(doc.contains("https://drive.google.com/open?id="));
    let meta = fs::metadata(m.path("Plan.gdoc")).unwrap();
    assert_eq!(usize::try_from(meta.len()).unwrap(), doc.len());
    assert!(fs::metadata(m.path("Documents")).unwrap().is_dir());
}

#[test]
#[ignore = "mounts a FUSE filesystem"]
fn files_created_and_edited_locally_reach_drive() {
    let drive = FakeDrive::default();
    let docs = drive.create_folder("Documents", ROOT_ID);
    let existing = drive.create_file(b"line 1\n", "notes.txt", &docs);
    let m = Mounted::writable(drive);

    fs::write(m.path("Documents/new.txt"), b"brand new").unwrap();
    fs::create_dir_all(m.path("Documents/Projet/Sub")).unwrap();
    fs::write(m.path("Documents/Projet/Sub/deep.txt"), b"deep").unwrap();
    let mut append = fs::OpenOptions::new()
        .append(true)
        .open(m.path("Documents/notes.txt"))
        .unwrap();
    std::io::Write::write_all(&mut append, b"line 2\n").unwrap();
    drop(append);
    assert!(
        m.hooks.changes.load(Ordering::SeqCst) > 0,
        "the uploader is woken up"
    );
    // Visible locally right away.
    assert_eq!(read(&m.path("Documents/notes.txt")), b"line 1\nline 2\n");
    assert_eq!(m.ls("Documents"), ["Projet", "new.txt", "notes.txt"]);

    m.push();
    let new = m.remote_child("new.txt", &docs).unwrap();
    assert_eq!(m.drive.content(&new.id).unwrap(), b"brand new");
    assert_eq!(m.drive.content(&existing).unwrap(), b"line 1\nline 2\n");
    let projet = m.remote_child("Projet", &docs).unwrap();
    let sub = m.remote_child("Sub", &projet.id).unwrap();
    let deep = m.remote_child("deep.txt", &sub.id).unwrap();
    assert_eq!(m.drive.content(&deep.id).unwrap(), b"deep");
    // Still readable after the upload (the local copy became the cached one).
    assert_eq!(read(&m.path("Documents/Projet/Sub/deep.txt")), b"deep");
}

#[test]
#[ignore = "mounts a FUSE filesystem"]
fn large_directories_are_listed_completely() {
    let drive = FakeDrive::default();
    for i in 0..3000 {
        drive.create_file(b"", &format!("file-{i:04}.txt"), ROOT_ID);
    }
    let m = Mounted::new(drive);
    let names = m.ls("");
    assert_eq!(names.len(), 3000);
    assert_eq!(names[0], "file-0000.txt");
    assert_eq!(names[2999], "file-2999.txt");
}

/// `EXDEV` on Linux.
const fn libc_exdev() -> i32 {
    18
}

fn mounted_at(path: &Path) -> bool {
    let table = fs::read_to_string("/proc/self/mountinfo").unwrap();
    table
        .lines()
        .any(|line| line.split(' ').nth(4) == Some(path.to_str().unwrap()))
}

/// The first `count` name events of `inotify`, sorted: what a folder watcher sees.
fn name_events(count: usize, inotify: &Inotify) -> Vec<(&'static str, String)> {
    let mut seen = Vec::new();
    for _ in 0..100 {
        for event in inotify.read_events().unwrap_or_default() {
            let kind = [
                (AddWatchFlags::IN_CREATE, "create"),
                (AddWatchFlags::IN_DELETE, "delete"),
                (AddWatchFlags::IN_MOVED_FROM, "moved_from"),
                (AddWatchFlags::IN_MOVED_TO, "moved_to"),
            ]
            .into_iter()
            .find(|(flag, _)| event.mask.contains(*flag));
            if let (Some((_, kind)), Some(name)) = (kind, event.name) {
                seen.push((kind, name.to_string_lossy().into_owned()));
            }
        }
        if seen.len() >= count {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    seen.sort();
    seen
}

#[test]
#[ignore = "mounts a FUSE filesystem"]
fn pin_state_is_exposed_as_xattrs() {
    let drive = FakeDrive::default();
    let docs = drive.create_folder("Documents", ROOT_ID);
    drive.create_file(b"a", "a.txt", &docs);
    drive.create_file(b"b", "b.txt", ROOT_ID);
    let m = Mounted::new(drive);
    let get = |path: &str, name: &str| {
        String::from_utf8(xattr::get(m.path(path), name).unwrap().unwrap()).unwrap()
    };
    assert_eq!(get("Documents/a.txt", "user.lokaldrive.state"), "online");
    assert_eq!(get("Documents", "user.lokaldrive.pin"), "inherit");

    let docs_inode = m
        .store
        .lock()
        .unwrap()
        .resolve(&["Documents"])
        .unwrap()
        .unwrap()
        .inode;
    m.store
        .lock()
        .unwrap()
        .set_pin(docs_inode, Pin::Pinned)
        .unwrap();
    assert_eq!(get("Documents", "user.lokaldrive.pin"), "pinned");
    assert_eq!(get("Documents/a.txt", "user.lokaldrive.pin"), "inherit");
    assert_eq!(
        get("Documents/a.txt", "user.lokaldrive.state"),
        "pinned-pending"
    );

    read(&m.path("b.txt"));
    let mut cached = false;
    for _ in 0..100 {
        if get("b.txt", "user.lokaldrive.state") == "cached" {
            cached = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        cached,
        "b.txt should be reported as cached after a full read"
    );

    let mut names: Vec<_> = xattr::list(m.path("b.txt"))
        .unwrap()
        .map(|n| n.into_string().unwrap())
        .collect();
    names.sort();
    assert_eq!(names, ["user.lokaldrive.pin", "user.lokaldrive.state"]);
    assert!(xattr::get(m.path("b.txt"), "user.other").unwrap().is_none());
}

#[test]
#[ignore = "mounts a FUSE filesystem"]
fn pins_can_be_set_with_setfattr_and_df_reports_the_quota() {
    let drive = FakeDrive::default();
    let docs = drive.create_folder("Documents", ROOT_ID);
    drive.create_file(b"a", "a.txt", &docs);
    let m = Mounted::writable(drive);
    xattr::set(m.path("Documents"), "user.lokaldrive.pin", b"pinned").unwrap();
    assert_eq!(
        xattr::get(m.path("Documents"), "user.lokaldrive.pin")
            .unwrap()
            .unwrap(),
        b"pinned"
    );
    assert!(xattr::set(m.path("Documents"), "user.lokaldrive.pin", b"nonsense").is_err());
    xattr::remove(m.path("Documents"), "user.lokaldrive.pin").unwrap();
    assert_eq!(
        xattr::get(m.path("Documents"), "user.lokaldrive.pin")
            .unwrap()
            .unwrap(),
        b"inherit"
    );

    m.invalidator.set_quota(Quota {
        limit: Some(15 << 30),
        used: 5 << 30,
    });
    let out = std::process::Command::new("df")
        .args(["-B1", "--output=size,avail"])
        .arg(&m.mount_point)
        .output()
        .unwrap();
    let text = String::from_utf8(out.stdout).unwrap();
    let numbers: Vec<u64> = text
        .split_whitespace()
        .filter_map(|w| w.parse().ok())
        .collect();
    assert_eq!(numbers, [15 << 30, 10 << 30]);
}

fn read(path: &Path) -> Vec<u8> {
    let mut out = Vec::new();
    fs::File::open(path).unwrap().read_to_end(&mut out).unwrap();
    out
}

#[test]
#[ignore = "mounts a FUSE filesystem"]
fn remote_changes_show_up_after_a_poll() {
    let drive = FakeDrive::default();
    let a = drive.create_file(b"v1", "a.txt", ROOT_ID);
    let gone = drive.create_file(b"x", "gone.txt", ROOT_ID);
    let m = Mounted::new(drive);
    // Prime the kernel caches (entries, attributes, pages).
    assert_eq!(read(&m.path("a.txt")), b"v1");
    assert!(m.path("gone.txt").exists());

    m.drive.update_content(b"version 2", &a);
    m.drive.rename(&a, "b.txt");
    m.drive.delete(&gone);
    m.drive.create_file(b"new", "new.txt", ROOT_ID);
    m.sync();

    assert_eq!(m.ls(""), ["b.txt", "new.txt"]);
    assert_eq!(
        fs::metadata(m.path("a.txt")).unwrap_err().kind(),
        ErrorKind::NotFound
    );
    assert!(!m.path("gone.txt").exists());
    assert_eq!(fs::metadata(m.path("b.txt")).unwrap().len(), 9);
    assert_eq!(read(&m.path("b.txt")), b"version 2");
}

#[test]
#[ignore = "mounts a FUSE filesystem"]
fn renames_moves_and_deletions_reach_drive() {
    let drive = FakeDrive::default();
    let docs = drive.create_folder("Documents", ROOT_ID);
    let a = drive.create_file(b"a", "a.txt", &docs);
    let b = drive.create_file(b"b", "b.txt", &docs);
    let old = drive.create_folder("Old", &docs);
    let m = Mounted::writable(drive);

    fs::rename(m.path("Documents/a.txt"), m.path("renamed.txt")).unwrap();
    fs::remove_file(m.path("Documents/b.txt")).unwrap();
    fs::remove_dir(m.path("Documents/Old")).unwrap();
    assert_eq!(m.ls(""), ["Documents", "renamed.txt"]);
    assert_eq!(m.ls("Documents"), Vec::<String>::new());
    assert_eq!(
        fs::read(m.path("Documents/b.txt")).unwrap_err().kind(),
        ErrorKind::NotFound
    );

    m.push();
    let moved = m.drive.item(&a).unwrap();
    assert_eq!(
        (moved.name.as_str(), moved.parents[0].as_str()),
        ("renamed.txt", ROOT_ID)
    );
    assert!(
        m.drive.item(&b).unwrap().trashed,
        "deleted files go to the Drive trash"
    );
    assert!(m.drive.item(&old).unwrap().trashed);
    assert_eq!(read(&m.path("renamed.txt")), b"a");
}

#[test]
#[ignore = "mounts a FUSE filesystem"]
fn seeking_far_ahead_does_not_wait_for_the_download() {
    use std::os::unix::fs::FileExt as _;
    // The sequential download is stuck: only direct range reads can answer.
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let mut drive = FakeDrive::default();
    drive.chunk_size = 1 << 20;
    drive.chunk_gate = Some(Arc::clone(&gate));
    let video: Vec<u8> = (0..40u32 << 20).map(|i| (i % 253) as u8).collect();
    drive.create_file(&video, "video.mp4", ROOT_ID);
    let m = Mounted::new(drive);

    let file = fs::File::open(m.path("video.mp4")).unwrap();
    let mut tail = vec![0u8; 100_000];
    let offset = video.len() as u64 - 200_000;
    let started = std::time::Instant::now();
    file.read_exact_at(&mut tail, offset).unwrap();
    let at = usize::try_from(offset).unwrap();
    assert_eq!(tail, video[at..at + 100_000]);
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "{:?}",
        started.elapsed()
    );
    // The beginning still comes from the regular download once it moves on.
    gate.add_permits(64);
    let mut head = vec![0u8; 1000];
    file.read_exact_at(&mut head, 0).unwrap();
    assert_eq!(head, video[..1000]);
}

#[test]
#[ignore = "mounts a FUSE filesystem"]
fn shortcuts_are_relative_symlinks() {
    let drive = FakeDrive::default();
    let projects = drive.create_folder("Projets", ROOT_ID);
    let notes = drive.create_file(b"hello", "notes.txt", &projects);
    let inbox = drive.create_folder("Inbox", ROOT_ID);
    drive.create_shortcut("Raccourci projets", ROOT_ID, &projects);
    drive.create_shortcut("notes", &inbox, &notes);
    drive.create_shortcut("Hors de Mon Drive", ROOT_ID, "not-in-my-drive");
    let m = Mounted::new(drive);

    assert_eq!(m.ls(""), ["Inbox", "Projets", "Raccourci projets"]);
    assert_eq!(
        fs::read_link(m.path("Raccourci projets")).unwrap(),
        PathBuf::from("Projets")
    );
    assert_eq!(
        fs::read_link(m.path("Inbox/notes")).unwrap(),
        PathBuf::from("../Projets/notes.txt")
    );
    assert!(
        fs::symlink_metadata(m.path("Inbox/notes"))
            .unwrap()
            .is_symlink()
    );
    // The kernel follows the links.
    assert_eq!(read(&m.path("Inbox/notes")), b"hello");
    assert_eq!(m.ls("Raccourci projets"), ["notes.txt"]);
}

#[test]
#[ignore = "mounts a FUSE filesystem"]
fn stopping_frees_the_folder_even_with_files_open() {
    let drive = FakeDrive::default();
    drive.create_file(b"frames", "film.mkv", ROOT_ID);
    let mut m = Mounted::new(drive);
    // A video player keeps the file open while the daemon stops.
    let open = fs::File::open(m.path("film.mkv")).unwrap();
    let session = m.session.take().unwrap();
    assert_eq!(crate::unmount(session).unwrap(), crate::Unmounted::Detached);
    assert!(
        !mounted_at(&m.mount_point),
        "free for the next mount at once"
    );
    drop(open);

    // Nothing open: a clean unmount.
    let mut m = Mounted::new(FakeDrive::default());
    let session = m.session.take().unwrap();
    assert_eq!(crate::unmount(session).unwrap(), crate::Unmounted::Clean);
    assert!(!mounted_at(&m.mount_point));
}

#[test]
#[ignore = "mounts a FUSE filesystem"]
fn the_file_manager_trash_is_the_drive_trash() {
    let drive = FakeDrive::default();
    let docs = drive.create_folder("Documents", ROOT_ID);
    let a = drive.create_file(b"kept", "a.txt", &docs);
    let m = Mounted::writable(drive);
    assert_eq!(read(&m.path("Documents/a.txt")), b"kept");

    // What GIO does on "Move to Trash" in a filesystem without a home trash.
    fs::create_dir_all(m.path(".Trash-1000/files")).unwrap();
    fs::create_dir_all(m.path(".Trash-1000/info")).unwrap();
    fs::rename(m.path("Documents/a.txt"), m.path(".Trash-1000/files/a.txt")).unwrap();
    fs::write(m.path(".Trash-1000/info/a.txt.trashinfo"), b"[Trash Info]").unwrap();
    m.push();
    assert!(m.drive.item(&a).unwrap().trashed, "in the Drive trash");
    assert_eq!(
        m.drive.children(ROOT_ID).len(),
        1,
        "no trash folder on Drive"
    );
    assert_eq!(read(&m.path(".Trash-1000/files/a.txt")), b"kept");

    // Restoring from the desktop trash is refused like a move to another disk.
    let restore = fs::rename(m.path(".Trash-1000/files/a.txt"), m.path("Documents/a.txt"));
    assert_eq!(restore.unwrap_err().raw_os_error(), Some(libc_exdev()));
    // Restored from the Drive trash (the window, drive.google.com): back in its folder, gone
    // from the desktop trash with its note.
    m.drive.untrash(&a);
    m.sync();
    assert_eq!(read(&m.path("Documents/a.txt")), b"kept");
    assert_eq!(m.ls(".Trash-1000/files"), Vec::<String>::new());
    assert_eq!(m.ls(".Trash-1000/info"), Vec::<String>::new());
    // Emptying it, or deleting the folder, stays local.
    fs::remove_dir_all(m.path(".Trash-1000")).unwrap();
    m.push();
    assert_eq!(m.ls(""), ["Documents"]);
}

#[test]
#[ignore = "mounts a FUSE filesystem"]
fn the_mount_is_read_only() {
    let drive = FakeDrive::default();
    drive.create_file(b"v1", "a.txt", ROOT_ID);
    let m = Mounted::new(drive);
    let erofs = |e: std::io::Error| e.raw_os_error() == Some(30);
    assert!(
        fs::File::create(m.path("new.txt"))
            .map_err(erofs)
            .unwrap_err()
    );
    assert!(
        fs::OpenOptions::new()
            .append(true)
            .open(m.path("a.txt"))
            .map_err(erofs)
            .unwrap_err()
    );
    assert!(fs::remove_file(m.path("a.txt")).map_err(erofs).unwrap_err());
}

#[test]
#[ignore = "mounts a FUSE filesystem"]
fn truncation_touch_and_errors() {
    let drive = FakeDrive::default();
    let docs = drive.create_folder("Documents", ROOT_ID);
    let file = drive.create_file(b"0123456789", "data.bin", &docs);
    drive.create_google_doc("Plan", &docs);
    let m = Mounted::writable(drive);

    fs::OpenOptions::new()
        .write(true)
        .open(m.path("Documents/data.bin"))
        .unwrap()
        .set_len(4)
        .unwrap();
    assert_eq!(read(&m.path("Documents/data.bin")), b"0123");
    fs::write(m.path("Documents/data.bin"), b"").unwrap();
    assert_eq!(fs::metadata(m.path("Documents/data.bin")).unwrap().len(), 0);
    m.push();
    assert_eq!(m.drive.content(&file).unwrap(), b"");

    // Google Docs link files are generated: not editable.
    let err = fs::OpenOptions::new()
        .write(true)
        .open(m.path("Documents/Plan.gdoc"))
        .unwrap_err();
    assert_eq!(err.kind(), ErrorKind::PermissionDenied);
    // No symlinks or hard links on Drive.
    assert!(std::os::unix::fs::symlink("x", m.path("Documents/link")).is_err());
    // Directories must be empty to be removed, names must be free.
    fs::write(m.path("Documents/x"), b"x").unwrap();
    assert_eq!(
        fs::remove_dir(m.path("Documents"))
            .unwrap_err()
            .raw_os_error(),
        Some(39) // ENOTEMPTY
    );
    assert_eq!(
        fs::create_dir(m.path("Documents/x")).unwrap_err().kind(),
        ErrorKind::AlreadyExists
    );
}
