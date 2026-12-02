//! End-to-end tests: a real FUSE mount backed by the in-memory Drive.
//!
//! They need `/dev/fuse` and `fusermount3`: run with `cargo test -- --include-ignored`.

use std::fs;
use std::io::{ErrorKind, Read as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use fuser::{BackgroundSession, Config, MountOption, Notifier};
use lokaldrive_core::cache::Downloads;
use lokaldrive_core::remote::Quota;
use lokaldrive_core::sync::{initial_sync, poll_changes};
use lokaldrive_core::testing::{FakeDrive, ROOT_ID};
use lokaldrive_core::upload::{Uploader, UploaderConfig};
use lokaldrive_core::{Inode, Pin, Store};
use lokaldrive_fs::{FsOptions, Hooks, Invalidator, LokalFs};

/// Records local changes; pins go straight to the store.
struct TestHooks {
    store: Arc<Mutex<Store>>,
    changes: AtomicUsize,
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

struct Mounted {
    drive: Arc<FakeDrive>,
    store: Arc<Mutex<Store>>,
    uploader: Uploader<FakeDrive>,
    hooks: Arc<TestHooks>,
    invalidator: Invalidator<FakeDrive>,
    notifier: Notifier,
    session: Option<BackgroundSession>,
    mount_point: PathBuf,
    runtime: tokio::runtime::Runtime,
    _dir: tempfile::TempDir,
}

impl Mounted {
    fn new(drive: FakeDrive) -> Self {
        Self::with_mode(drive, false)
    }

    fn writable(drive: FakeDrive) -> Self {
        Self::with_mode(drive, true)
    }

    fn with_mode(drive: FakeDrive, writable: bool) -> Self {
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
        let uploader = Uploader::new(
            Arc::clone(&drive),
            Arc::clone(&store),
            Arc::clone(&downloads),
            UploaderConfig {
                idle: Duration::ZERO,
                max_delete: 50,
                device: "test".to_owned(),
            },
        );
        let hooks = Arc::new(TestHooks {
            store: Arc::clone(&store),
            changes: AtomicUsize::new(0),
        });
        let fs = LokalFs::new(
            Arc::clone(&store),
            downloads,
            FsOptions {
                ttl: Duration::from_secs(3600),
                uid: std::os::unix::fs::MetadataExt::uid(&meta),
                gid: std::os::unix::fs::MetadataExt::gid(&meta),
                writable,
                thumbnail_max_bytes: Arc::new(std::sync::atomic::AtomicU64::new(u64::MAX)),
            },
            Arc::clone(&hooks) as Arc<dyn Hooks>,
        );
        let invalidator = fs.invalidator();
        let mount_point = dir.path().join("mnt");
        fs::create_dir(&mount_point).unwrap();
        let mut config = Config::default();
        config.mount_options.extend([
            MountOption::FSName("lokaldrive-test".into()),
            access(writable),
            MountOption::DefaultPermissions,
        ]);
        config.n_threads = Some(4);
        let session = fuser::spawn_mount(fs, &mount_point, &config).unwrap();
        let notifier = session.notifier();
        Self {
            drive,
            store,
            uploader,
            hooks,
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

    fn remote_child(&self, parent: &str, name: &str) -> Option<lokaldrive_core::RemoteItem> {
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
}

impl Drop for Mounted {
    fn drop(&mut self) {
        if let Some(session) = self.session.take() {
            session.umount_and_join().unwrap();
        }
    }
}

fn access(writable: bool) -> MountOption {
    if writable {
        return MountOption::RW;
    }
    MountOption::RO
}

fn read(path: &Path) -> Vec<u8> {
    let mut out = Vec::new();
    fs::File::open(path).unwrap().read_to_end(&mut out).unwrap();
    out
}

fn mounted_at(path: &Path) -> bool {
    let table = fs::read_to_string("/proc/self/mountinfo").unwrap();
    table
        .lines()
        .any(|line| line.split(' ').nth(4) == Some(path.to_str().unwrap()))
}

#[test]
#[ignore = "mounts a FUSE filesystem"]
fn stopping_frees_the_folder_even_with_files_open() {
    let drive = FakeDrive::default();
    drive.create_file(ROOT_ID, "film.mkv", b"frames");
    let mut m = Mounted::new(drive);
    // A video player keeps the file open while the daemon stops.
    let open = fs::File::open(m.path("film.mkv")).unwrap();
    let session = m.session.take().unwrap();
    assert_eq!(
        lokaldrive_fs::unmount(session).unwrap(),
        lokaldrive_fs::Unmounted::Detached
    );
    assert!(
        !mounted_at(&m.mount_point),
        "free for the next mount at once"
    );
    drop(open);

    // Nothing open: a clean unmount.
    let mut m = Mounted::new(FakeDrive::default());
    let session = m.session.take().unwrap();
    assert_eq!(
        lokaldrive_fs::unmount(session).unwrap(),
        lokaldrive_fs::Unmounted::Clean
    );
    assert!(!mounted_at(&m.mount_point));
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

#[test]
#[ignore = "mounts a FUSE filesystem"]
fn files_created_and_edited_locally_reach_drive() {
    let drive = FakeDrive::default();
    let docs = drive.create_folder(ROOT_ID, "Documents");
    let existing = drive.create_file(&docs, "notes.txt", b"line 1\n");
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
    let new = m.remote_child(&docs, "new.txt").unwrap();
    assert_eq!(m.drive.content(&new.id).unwrap(), b"brand new");
    assert_eq!(m.drive.content(&existing).unwrap(), b"line 1\nline 2\n");
    let projet = m.remote_child(&docs, "Projet").unwrap();
    let sub = m.remote_child(&projet.id, "Sub").unwrap();
    let deep = m.remote_child(&sub.id, "deep.txt").unwrap();
    assert_eq!(m.drive.content(&deep.id).unwrap(), b"deep");
    // Still readable after the upload (the local copy became the cached one).
    assert_eq!(read(&m.path("Documents/Projet/Sub/deep.txt")), b"deep");
}

#[test]
#[ignore = "mounts a FUSE filesystem"]
fn renames_moves_and_deletions_reach_drive() {
    let drive = FakeDrive::default();
    let docs = drive.create_folder(ROOT_ID, "Documents");
    let a = drive.create_file(&docs, "a.txt", b"a");
    let b = drive.create_file(&docs, "b.txt", b"b");
    let old = drive.create_folder(&docs, "Old");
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
fn the_file_manager_trash_is_the_drive_trash() {
    let drive = FakeDrive::default();
    let docs = drive.create_folder(ROOT_ID, "Documents");
    let a = drive.create_file(&docs, "a.txt", b"kept");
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
fn a_download_still_running_lands_in_the_desktop_trash() {
    // The download is held after its first chunk while the file goes to the trash.
    let gate = Arc::new(tokio::sync::Semaphore::new(1));
    let mut drive = FakeDrive::default();
    drive.chunk_gate = Some(Arc::clone(&gate));
    drive.create_file(ROOT_ID, "notes.txt", b"first, then the rest");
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

/// `EXDEV` on Linux.
const fn libc_exdev() -> i32 {
    18
}

#[test]
#[ignore = "mounts a FUSE filesystem"]
fn atomic_saves_keep_the_drive_identity() {
    let drive = FakeDrive::default();
    let docs = drive.create_folder(ROOT_ID, "Documents");
    let report = drive.create_file(&docs, "report.txt", b"v1");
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
fn truncation_touch_and_errors() {
    let drive = FakeDrive::default();
    let docs = drive.create_folder(ROOT_ID, "Documents");
    let file = drive.create_file(&docs, "data.bin", b"0123456789");
    drive.create_google_doc(&docs, "Plan");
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

#[test]
#[ignore = "mounts a FUSE filesystem"]
fn pins_can_be_set_with_setfattr_and_df_reports_the_quota() {
    let drive = FakeDrive::default();
    let docs = drive.create_folder(ROOT_ID, "Documents");
    drive.create_file(&docs, "a.txt", b"a");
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
        used: 5 << 30,
        limit: Some(15 << 30),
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
    drive.create_file(ROOT_ID, "video.mp4", &video);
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
