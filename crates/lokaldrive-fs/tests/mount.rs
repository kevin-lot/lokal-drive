//! End-to-end tests: a real FUSE mount backed by the in-memory Drive.
//!
//! They need `/dev/fuse` and `fusermount3`: run with `cargo test -- --include-ignored`.

use std::fs;
use std::io::{ErrorKind, Read as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use fuser::{BackgroundSession, Config, MountOption, Notifier};
use lokaldrive_core::cache::Downloads;
use lokaldrive_core::sync::{initial_sync, poll_changes};
use lokaldrive_core::testing::{FakeDrive, ROOT_ID};
use lokaldrive_core::{Pin, Store};
use lokaldrive_fs::{FsOptions, Invalidator, LokalFs};

struct Mounted {
    drive: Arc<FakeDrive>,
    store: Arc<Mutex<Store>>,
    invalidator: Invalidator<FakeDrive>,
    notifier: Notifier,
    session: Option<BackgroundSession>,
    mount_point: PathBuf,
    runtime: tokio::runtime::Runtime,
    _dir: tempfile::TempDir,
}

impl Mounted {
    fn new(drive: FakeDrive) -> Self {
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
                Arc::clone(&drive),
                Arc::clone(&store),
                dir.path().join("blobs"),
                1 << 30,
                runtime.handle().clone(),
            )
            .unwrap(),
        );
        let meta = fs::metadata(dir.path()).unwrap();
        let fs = LokalFs::new(
            Arc::clone(&store),
            downloads,
            FsOptions {
                ttl: Duration::from_secs(3600),
                uid: std::os::unix::fs::MetadataExt::uid(&meta),
                gid: std::os::unix::fs::MetadataExt::gid(&meta),
            },
        );
        let invalidator = fs.invalidator();
        let mount_point = dir.path().join("mnt");
        fs::create_dir(&mount_point).unwrap();
        let mut config = Config::default();
        config.mount_options.extend([
            MountOption::FSName("lokaldrive-test".into()),
            MountOption::RO,
            MountOption::DefaultPermissions,
        ]);
        config.n_threads = Some(4);
        let session = fuser::spawn_mount(fs, &mount_point, &config).unwrap();
        let notifier = session.notifier();
        Self {
            drive,
            store,
            invalidator,
            notifier,
            session: Some(session),
            mount_point,
            runtime,
            _dir: dir,
        }
    }

    fn path(&self, relative: &str) -> PathBuf {
        self.mount_point.join(relative)
    }

    fn ls(&self, relative: &str) -> Vec<String> {
        let mut names: Vec<_> = fs::read_dir(self.path(relative))
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    /// One polling cycle of the daemon.
    fn sync(&self) {
        let outcome = self
            .runtime
            .block_on(poll_changes(&*self.drive, &self.store))
            .unwrap();
        self.invalidator.apply(&self.notifier, &outcome);
    }
}

impl Drop for Mounted {
    fn drop(&mut self) {
        if let Some(session) = self.session.take() {
            session.umount_and_join().unwrap();
        }
    }
}

fn read(path: &Path) -> Vec<u8> {
    let mut out = Vec::new();
    fs::File::open(path).unwrap().read_to_end(&mut out).unwrap();
    out
}

#[test]
#[ignore = "mounts a FUSE filesystem"]
fn browse_and_read_with_duplicates_and_google_docs() {
    let drive = FakeDrive::default();
    let docs = drive.create_folder(ROOT_ID, "Documents");
    drive.create_file(&docs, "rapport.pdf", b"first");
    drive.create_file(&docs, "rapport.pdf", b"second");
    drive.create_google_doc(ROOT_ID, "Plan");
    let big: Vec<u8> = (0..3_000_000u32).map(|i| (i % 251) as u8).collect();
    drive.create_file(ROOT_ID, "big.bin", &big);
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
fn remote_changes_show_up_after_a_poll() {
    let drive = FakeDrive::default();
    let a = drive.create_file(ROOT_ID, "a.txt", b"v1");
    let gone = drive.create_file(ROOT_ID, "gone.txt", b"x");
    let m = Mounted::new(drive);
    // Prime the kernel caches (entries, attributes, pages).
    assert_eq!(read(&m.path("a.txt")), b"v1");
    assert!(m.path("gone.txt").exists());

    m.drive.update_content(&a, b"version 2");
    m.drive.rename(&a, "b.txt");
    m.drive.delete(&gone);
    m.drive.create_file(ROOT_ID, "new.txt", b"new");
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
fn the_mount_is_read_only() {
    let drive = FakeDrive::default();
    drive.create_file(ROOT_ID, "a.txt", b"v1");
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
fn large_directories_are_listed_completely() {
    let drive = FakeDrive::default();
    for i in 0..3000 {
        drive.create_file(ROOT_ID, &format!("file-{i:04}.txt"), b"");
    }
    let m = Mounted::new(drive);
    let names = m.ls("");
    assert_eq!(names.len(), 3000);
    assert_eq!(names[0], "file-0000.txt");
    assert_eq!(names[2999], "file-2999.txt");
}

#[test]
#[ignore = "mounts a FUSE filesystem"]
fn shortcuts_are_relative_symlinks() {
    let drive = FakeDrive::default();
    let projects = drive.create_folder(ROOT_ID, "Projets");
    let notes = drive.create_file(&projects, "notes.txt", b"hello");
    let inbox = drive.create_folder(ROOT_ID, "Inbox");
    drive.create_shortcut(ROOT_ID, "Raccourci projets", &projects);
    drive.create_shortcut(&inbox, "notes", &notes);
    drive.create_shortcut(ROOT_ID, "Hors de Mon Drive", "not-in-my-drive");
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
fn pin_state_is_exposed_as_xattrs() {
    let drive = FakeDrive::default();
    let docs = drive.create_folder(ROOT_ID, "Documents");
    drive.create_file(&docs, "a.txt", b"a");
    drive.create_file(ROOT_ID, "b.txt", b"b");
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
