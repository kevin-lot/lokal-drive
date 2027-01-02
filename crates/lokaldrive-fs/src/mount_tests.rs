//! End-to-end tests: a real FUSE mount on the in-memory Drive.
//! They need `/dev/fuse` and `fusermount3`: run `cargo test -- --include-ignored`.

use std::fs;
use std::fs::DirBuilder;
use std::io;
use std::io::ErrorKind;
use std::io::Read as _;
use std::io::Write as _;
use std::os::fd::AsFd as _;
use std::os::unix::fs::FileExt as _;
use std::os::unix::fs::MetadataExt as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::os::unix::fs::symlink;
use std::path::Path;
use std::path::PathBuf;
use std::process::Child;
use std::process::Command;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;
use std::time::Instant;
use std::time::UNIX_EPOCH;

use fuser::BackgroundSession;
use fuser::Config;
use fuser::MountOption;
use fuser::Notifier;
use lokaldrive_core::api::Quota;
use lokaldrive_core::api::RemoteItem;
use lokaldrive_core::cache::Content;
use lokaldrive_core::cache::Downloads;
use lokaldrive_core::cache::Reader;
use lokaldrive_core::naming::LocalName;
use lokaldrive_core::pins::PinError;
use lokaldrive_core::store::Store;
use lokaldrive_core::store::locked;
use lokaldrive_core::store::node::Node;
use lokaldrive_core::store::values::Inode;
use lokaldrive_core::store::values::Pin;
use lokaldrive_core::store::values::ROOT_INODE;
use lokaldrive_core::sync::initial_load;
use lokaldrive_core::sync::poll_changes;
use lokaldrive_core::testing::FakeDrive;
use lokaldrive_core::testing::ROOT_ID;
use lokaldrive_core::testing::file_id;
use lokaldrive_core::testing::local_names;
use lokaldrive_core::upload::Uploader;
use lokaldrive_core::upload::UploaderConfig;
use lokaldrive_core::values::FileId;
use lokaldrive_exit::OrError as _;
use lokaldrive_paths::MountPoint;
use nix::fcntl::OFlag;
use nix::poll::PollFd;
use nix::poll::PollFlags;
use nix::poll::poll;
use nix::sys::inotify::AddWatchFlags;
use nix::sys::inotify::InitFlags;
use nix::sys::inotify::Inotify;
use nix::unistd::truncate;
use tokio::runtime;
use tokio::runtime::Runtime;
use tokio::sync::Semaphore;
use tokio::time;

use crate::filesystem::FsOptions;
use crate::filesystem::Hooks;
use crate::filesystem::Invalidator;
use crate::filesystem::LokalFs;
use crate::filesystem::Owner;
use crate::reveal::Arrival;
use crate::reveal::Change;
use crate::reveal::Departure;
use crate::reveal::Known;
use crate::reveal::NewItem;
use crate::reveal::Place;
use crate::reveal::Relocation;
use crate::unmount;
use crate::unmount::Unmounted;
use crate::unmount::unmount;

const DIRECT_ROUNDS: u32 = 20;
/// Files that a test changes while the cache deletes what it can.
const EVICTED_ROUNDS: u32 = 60;
/// Short, so that the cache deletes contents during each change.
const EVICTION_PAUSE: Duration = Duration::from_micros(50);
/// The kernel sends the events at once: this wait ends only in a test that fails.
const EVENT_WAIT: u16 = 10_000;
/// The kernel reads a file of this size in the background.
const READAHEAD: usize = 256 * 1024;
/// As [`EVENT_WAIT`], for a use of the folder.
const USE_WAIT: Duration = Duration::from_secs(10);
/// More than the threads of the daemon, and than the requests that the kernel sends at once.
const WAITS: u32 = 64;
const WAITS_PAUSE: Duration = Duration::from_millis(500);

/// A program that waits for the content of `notes.txt`, which comes with the permits of `gate`.
struct Blocked {
    gate: Arc<Semaphore>,
    mounted: Mounted,
    program: Child,
}

struct Mounted {
    dir: tempfile::TempDir,
    downloads: Arc<Downloads<FakeDrive>>,
    drive: Arc<FakeDrive>,
    hooks: Arc<TestHooks>,
    invalidator: Invalidator<FakeDrive>,
    mount_point: MountPoint,
    notifier: Notifier,
    runtime: Runtime,
    session: Option<BackgroundSession>,
    store: Arc<Mutex<Store>>,
    uploader: Uploader<FakeDrive>,
}

impl Mounted {
    fn ls(
        &self,
        relative: &str,
    ) -> Vec<String> {
        let mut names: Vec<_> = fs::read_dir(self.path(relative))
            .unwrap()
            .map(|entry| return entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        return names;
    }

    fn new(drive: FakeDrive) -> Self {
        return Self::with_mode(drive, false);
    }

    /// The item at the top of the folder.
    fn node(
        &self,
        name: &str,
    ) -> Node {
        return locked(&self.store, |store| {
            return store.resolve(&local_names(&[name]));
        })
        .unwrap()
        .unwrap();
    }

    /// A mount at `mount_point`, or at a new folder.
    fn on(
        drive: FakeDrive,
        mount_point: Option<MountPoint>,
        writable: bool,
    ) -> Self {
        let runtime = runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let drive = Arc::new(drive);
        let store = Arc::new(Mutex::new(
            Store::open(&dir.path().join("state.db")).unwrap(),
        ));
        runtime.block_on(initial_load(&*drive, &store)).unwrap();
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
            closes: AtomicUsize::new(0),
            store: Arc::clone(&store),
        });
        let mount_point = mount_point.unwrap_or_else(|| {
            let new = dir.path().join("mnt");
            fs::create_dir_all(&new).unwrap();
            return MountPoint::new(new);
        });
        let registered: Arc<dyn Hooks> = Arc::<TestHooks>::clone(&hooks);
        let fs = LokalFs::new(
            Arc::clone(&downloads),
            registered,
            FsOptions {
                mount_point: mount_point.clone(),
                owner: Owner::of(&meta),
                thumbnail_max_bytes: Arc::new(AtomicU64::new(u64::MAX)),
                ttl: Duration::from_secs(3600),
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
        let served = fs.on_runtime(runtime.handle().clone());
        let session = fuser::spawn_mount(served, mount_point.as_path(), &config).unwrap();
        invalidator.mounted();
        let notifier = session.notifier();
        return Self {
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
        };
    }

    fn path(
        &self,
        relative: &str,
    ) -> PathBuf {
        return self.mount_point.as_path().join(relative);
    }

    /// One pass of the uploader, then one poll (as the daemon would do).
    fn push(&self) {
        let outcome = self.runtime.block_on(self.uploader.pass());
        self.invalidator.apply(&self.notifier, &outcome);
        assert_eq!(
            self.uploader.report().unwrap().failures,
            []
        );
        self.sync();
    }

    fn remote_child(
        &self,
        name: &str,
        parent: &FileId,
    ) -> Option<RemoteItem> {
        return self
            .drive
            .children(parent)
            .into_iter()
            .find(|i| return i.name.as_str() == name);
    }

    /// Waits for the end of the download of `name`: a reader has its bytes before it.
    fn settle(
        &self,
        name: &str,
    ) {
        let inode = self.node(name).inode;
        drop(self.runtime.block_on(self.downloads.hold_settled(&[inode])));
    }

    /// One polling cycle of the daemon.
    fn sync(&self) {
        let outcome = self.runtime.block_on(poll_changes(&*self.drive, &self.store)).unwrap();
        self.invalidator.apply(&self.notifier, &outcome);
    }

    /// The download that runs for an item at the top of the folder.
    fn transfer(
        &self,
        name: &str,
    ) -> Reader {
        return match self.downloads.open(&self.node(name)).unwrap() {
            Content::Downloading { file, transfer } => {
                drop(file);
                transfer
            }
            Content::Edited(_) | Content::Local(_) => panic!("{name}: no download runs"),
        };
    }

    fn with_mode(
        drive: FakeDrive,
        writable: bool,
    ) -> Self {
        return Self::on(drive, None, writable);
    }

    fn writable(drive: FakeDrive) -> Self {
        return Self::with_mode(drive, true);
    }
}

impl Drop for Mounted {
    fn drop(&mut self) {
        match self.session.take() {
            None => {}
            Some(session) => {
                self.invalidator.stop();
                session.umount_and_join().unwrap();
            }
        }
    }
}

/// Runs `script` in a shell, with the path of the file in `$0`, until it waits.
fn blocked(script: &str) -> Blocked {
    let gate = Arc::new(Semaphore::new(0));
    let drive = FakeDrive::with_gate(Arc::clone(&gate), 4);
    drive.create_file(b"text", "notes.txt", &ROOT_ID);
    let mounted = Mounted::writable(drive);
    let transfer = mounted.transfer("notes.txt");
    let program = Command::new("sh")
        .arg("-c")
        .arg(script)
        .arg(mounted.path("notes.txt"))
        .spawn()
        .unwrap();
    assert!(transfer.wait_awaited());
    return Blocked { gate, mounted, program };
}

/// Each change of a content that Drive has: append, cut, and put it in the place of another file.
fn change_each_way<P>(path: &P) -> io::Result<()>
where
    P: Fn(&str) -> PathBuf,
{
    fs::OpenOptions::new()
        .append(true)
        .open(path("append"))?
        .write_all(b"+")?;
    truncate(&path("cut"), 4).or_error()?;
    return fs::rename(path("from"), path("to"));
}

/// What a folder watcher sees: the kind of the event, and the name of the item.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
struct NameEvent {
    kind: &'static str,
    name: String,
}

/// Records local changes; pins go straight to the store.
struct TestHooks {
    changes: AtomicUsize,
    closes: AtomicUsize,
    store: Arc<Mutex<Store>>,
}

impl Hooks for TestHooks {
    fn closed_for_writing(&self) {
        self.closes.fetch_add(1, Ordering::SeqCst);
    }

    fn local_change(&self) {
        self.changes.fetch_add(1, Ordering::SeqCst);
    }

    fn set_pin(
        &self,
        inode: Inode,
        pin: Pin,
    ) -> Result<(), PinError> {
        return locked(&self.store, |store| {
            return store.set_pin(inode, pin);
        })
        .map_err(PinError::Store);
    }
}

#[test]
#[ignore = "mounts a FUSE filesystem"]
fn a_deleted_file_stays_writable_while_it_is_open() {
    let drive = FakeDrive::default();
    drive.create_file(b"old", "b.txt", &ROOT_ID);
    let mounted = Mounted::writable(drive);
    let open = |name: &str| {
        return fs::OpenOptions::new()
            .create(true)
            .read(true)
            .truncate(false)
            .write(true)
            .open(mounted.path(name))
            .unwrap();
    };

    // A temporary file without a name.
    let temporary = open("a.tmp");
    fs::remove_file(mounted.path("a.tmp")).unwrap();
    // A file that an atomic save replaces while a program writes in it.
    let replaced = open("b.txt");
    fs::write(mounted.path("new"), b"new").unwrap();
    fs::rename(
        mounted.path("new"),
        mounted.path("b.txt"),
    )
    .unwrap();

    for file in [&temporary, &replaced] {
        file.write_all_at(b"12345", 0).unwrap();
        file.set_len(4).unwrap();
        file.set_modified(UNIX_EPOCH).unwrap();
        file.sync_all().unwrap();
        let meta = file.metadata().unwrap();
        assert_eq!((meta.len(), meta.nlink()), (4, 0));
        assert_eq!(meta.modified().unwrap(), UNIX_EPOCH);
        let mut content = [0; 4];
        file.read_exact_at(&mut content, 0).unwrap();
        assert_eq!(&content, b"1234");
    }
    drop((temporary, replaced));

    assert_eq!(mounted.ls(""), ["b.txt"]);
    assert_eq!(read(&mounted.path("b.txt")), b"new");
    mounted.push();
    assert_eq!(
        mounted.drive.children(&ROOT_ID).len(),
        1,
        "nothing more"
    );
}

#[test]
#[ignore = "mounts a FUSE filesystem"]
fn a_download_still_running_lands_in_the_desktop_trash() {
    // The download is held after its first chunk while the file goes to the trash.
    let gate = Arc::new(Semaphore::new(1));
    let drive = FakeDrive::with_gate(Arc::clone(&gate), 4);
    drive.create_file(
        b"first, then the rest",
        "notes.txt",
        &ROOT_ID,
    );
    let mounted = Mounted::writable(drive);
    let open = fs::File::open(mounted.path("notes.txt")).unwrap();

    fs::create_dir_all(mounted.path(".Trash-1000/files")).unwrap();
    let transfer = mounted.transfer("notes.txt");
    let release = thread::spawn(move || {
        // The rest comes only when the move waits for it.
        assert!(transfer.wait_awaited());
        gate.add_permits(64);
    });
    fs::rename(
        mounted.path("notes.txt"),
        mounted.path(".Trash-1000/files/notes.txt"),
    )
    .unwrap();
    // The move waited for the download: the trash copy is whole at once.
    assert_eq!(
        read(&mounted.path(".Trash-1000/files/notes.txt")),
        b"first, then the rest"
    );
    release.join().unwrap();
    drop(open);
}

#[test]
#[ignore = "mounts a FUSE filesystem"]
fn a_file_open_for_writing_keeps_its_content() {
    let drive = FakeDrive::default();
    drive.create_file(b"old content", "notes.txt", &ROOT_ID);
    let mounted = Mounted::writable(drive);
    assert_eq!(
        read(&mounted.path("notes.txt")),
        b"old content"
    );
    // Open for writing, not written yet: "free up space" runs on the folder.
    let mut file = fs::OpenOptions::new()
        .write(true)
        .open(mounted.path("notes.txt"))
        .unwrap();
    mounted.downloads.free(ROOT_INODE).unwrap();
    file.write_all(b"NEW").unwrap();
    drop(file);
    assert_eq!(
        read(&mounted.path("notes.txt")),
        b"NEW content"
    );
}

#[test]
#[ignore = "mounts a FUSE filesystem"]
fn a_file_open_for_writing_keeps_its_content_until_it_closes() {
    let drive = FakeDrive::default();
    let id = drive.create_file(b"first", "a.txt", &ROOT_ID);
    let mounted = Mounted::writable(drive);
    let path = mounted.path("a.txt");
    let writer = append(&path);
    mounted.drive.update_content(b"of the phone", &id);
    mounted.sync();
    // One file has one content: also for the readers and for a second writer.
    assert_eq!(read(&path), b"first");
    assert_eq!(
        append(&path).metadata().unwrap().len(),
        5
    );
    wait_closes(1, &mounted);

    drop(writer);
    wait_closes(2, &mounted);
    assert_eq!(read(&path), b"of the phone");
    assert_eq!(fs::metadata(&path).unwrap().len(), 12);
    mounted.push();
    assert_eq!(mounted.ls(""), ["a.txt"]);
}

#[test]
#[ignore = "mounts a FUSE filesystem"]
fn a_file_open_for_writing_moves_with_its_content() {
    let drive = FakeDrive::default();
    let names = ["backup", "replacing", "trashed"];
    let ids = names.map(|name| return drive.create_file(b"first", name, &ROOT_ID));
    drive.create_file(b"target", "target", &ROOT_ID);
    let mounted = Mounted::writable(drive);
    fs::create_dir_all(mounted.path(".Trash-1000/files")).unwrap();
    let writers = names.map(|name| return append(&mounted.path(name)));
    for id in &ids {
        mounted.drive.update_content(b"of the phone", id);
    }
    mounted.sync();
    for (name, to) in [
        ("backup", "backup~"),
        ("replacing", "target"),
        ("trashed", ".Trash-1000/files/trashed"),
    ] {
        fs::rename(mounted.path(name), mounted.path(to)).unwrap();
        assert_eq!(
            read(&mounted.path(to)),
            b"first",
            "{to}"
        );
    }
    drop(writers);
}

#[test]
#[ignore = "mounts a FUSE filesystem"]
fn a_file_goes_to_the_desktop_trash_with_the_size_of_its_content() {
    let drive = FakeDrive::default();
    let id = drive.create_file(b"first", "a.txt", &ROOT_ID);
    let mounted = Mounted::writable(drive);
    fs::create_dir_all(mounted.path(".Trash-1000/files")).unwrap();
    read(&mounted.path("a.txt"));
    mounted.settle("a.txt");
    mounted.drive.update_content(b"of the phone", &id);
    mounted.sync();
    let trashed = mounted.path(".Trash-1000/files/a.txt");
    fs::rename(mounted.path("a.txt"), &trashed).unwrap();
    assert_eq!(fs::metadata(&trashed).unwrap().len(), 5);
    assert_eq!(read(&trashed), b"first");
}

#[test]
#[ignore = "mounts a FUSE filesystem"]
fn a_file_removed_on_drive_while_it_is_open_for_writing_comes_back() {
    let drive = FakeDrive::default();
    let id = drive.create_file(b"first", "a.txt", &ROOT_ID);
    let mounted = Mounted::writable(drive);
    let mut writer = append(&mounted.path("a.txt"));
    // The size of this version must not stay on the content that is here.
    mounted.drive.update_content(b"of the phone", &id);
    mounted.sync();
    mounted.drive.put_in_trash(&id);
    mounted.sync();
    assert_eq!(read(&mounted.path("a.txt")), b"first");
    writer.write_all(b"+mine").unwrap();
    drop(writer);
    mounted.push();
    let back = mounted.remote_child("a.txt", &ROOT_ID).unwrap();
    assert_eq!(
        mounted.drive.content(&back.id).unwrap(),
        b"first+mine"
    );
}

#[test]
#[ignore = "mounts a FUSE filesystem"]
fn a_kill_ends_the_wait_of_a_program() {
    let Blocked {
        gate: _gate,
        mounted: _mounted,
        mut program,
    } = blocked("printf + >> \"$0\"");
    program.kill().unwrap();
    let started = Instant::now();
    while program.try_wait().unwrap().is_none() {
        assert!(started.elapsed() < USE_WAIT);
        thread::sleep(Duration::from_millis(20));
    }
}

#[test]
#[ignore = "mounts a FUSE filesystem"]
fn a_rename_acts_on_the_state_after_its_wait() {
    let gate = Arc::new(Semaphore::new(0));
    let drive = FakeDrive::with_gate(Arc::clone(&gate), 4);
    drive.create_file(b"new", "from.txt", &ROOT_ID);
    let replaced = drive.create_file(b"old", "to.txt", &ROOT_ID);
    let mounted = Mounted::writable(drive);
    let transfer = mounted.transfer("from.txt");
    thread::scope(|scope| {
        let rename = scope.spawn(|| {
            return fs::rename(
                mounted.path("from.txt"),
                mounted.path("to.txt"),
            );
        });
        assert!(transfer.wait_awaited());
        // The file to replace goes away on Drive during the wait.
        mounted.drive.delete(&replaced);
        mounted
            .runtime
            .block_on(poll_changes(
                &*mounted.drive,
                &mounted.store,
            ))
            .unwrap();
        gate.add_permits(1000);
        rename.join().unwrap().unwrap();
    });
    assert_eq!(mounted.ls(""), ["to.txt"]);
    assert_eq!(read(&mounted.path("to.txt")), b"new");
}

#[test]
#[ignore = "mounts a FUSE filesystem"]
fn a_signal_that_the_program_handles_does_not_end_its_wait() {
    let Blocked {
        gate,
        mounted,
        mut program,
    } = blocked("trap : USR1; printf + >> \"$0\"");
    let sent = Command::new("kill")
        .args(["-USR1", &program.id().to_string()])
        .status()
        .unwrap();
    assert!(sent.success());
    thread::sleep(WAITS_PAUSE);
    assert_eq!(program.try_wait().unwrap(), None);
    gate.add_permits(1000);
    assert!(program.wait().unwrap().success());
    assert_eq!(
        read(&mounted.path("notes.txt")),
        b"text+"
    );
}

#[test]
#[ignore = "mounts a FUSE filesystem"]
fn a_stop_ends_a_change_that_waits_for_a_request() {
    let Blocked {
        gate: _gate,
        mounted,
        mut program,
    } = blocked(
        "ls \"${0%/*}\" > /dev/null; mkdir -p \"${0%/*}/.Trash-1000/files\"; mv \"$0\" \"${0%/*}/.Trash-1000/files/notes.txt\"",
    );
    // The kernel locks the folder during the move: the change from Drive waits for this lock.
    mounted.drive.create_file(b"new", "new.txt", &ROOT_ID);
    thread::scope(|scope| {
        let change = scope.spawn(|| mounted.sync());
        thread::sleep(WAITS_PAUSE);
        assert!(!change.is_finished());
        mounted.invalidator.stop();
        change.join().unwrap();
    });
    program.wait().unwrap();
}

#[test]
#[ignore = "mounts a FUSE filesystem"]
fn a_stop_ends_the_waits() {
    let Blocked {
        gate: _gate,
        mounted,
        mut program,
    } = blocked("printf + >> \"$0\"");
    mounted.invalidator.stop();
    assert!(!program.wait().unwrap().success());
}

#[test]
#[ignore = "mounts a FUSE filesystem"]
fn a_write_after_a_change_of_another_device_makes_a_conflict_copy() {
    let drive = FakeDrive::default();
    let id = drive.create_file(b"first", "a.txt", &ROOT_ID);
    let mounted = Mounted::writable(drive);
    let path = mounted.path("a.txt");
    let mut writer = append(&path);
    mounted.drive.update_content(b"of the phone", &id);
    mounted.sync();
    read(&path);
    writer.write_all(b"+mine").unwrap();
    drop(writer);
    mounted.push();
    let mut contents: Vec<_> = mounted
        .ls("")
        .iter()
        .map(|name| return read(&mounted.path(name)))
        .collect();
    contents.sort();
    assert_eq!(
        contents,
        [
            b"first+mine".to_vec(),
            b"of the phone".to_vec()
        ]
    );
    assert_eq!(
        mounted.drive.content(&id).unwrap(),
        b"of the phone"
    );
}

#[test]
#[ignore = "mounts a FUSE filesystem"]
fn a_folder_with_only_hidden_shortcuts_is_empty() {
    // A shortcut to an item outside the Drive is not shown: the folder looks empty.
    let drive = FakeDrive::default();
    let old = drive.add_folder("Old", &ROOT_ID);
    drive.create_shortcut(
        "Hors de Mon Drive",
        &old,
        &file_id("not-in-my-drive"),
    );
    let target = drive.add_folder("Target", &ROOT_ID);
    drive.create_shortcut(
        "Hors de Mon Drive",
        &target,
        &file_id("not-in-my-drive"),
    );
    drive.add_folder("New", &ROOT_ID);
    let mounted = Mounted::writable(drive);
    assert_eq!(mounted.ls("Old"), Vec::<String>::new());

    fs::remove_dir(mounted.path("Old")).unwrap();
    fs::rename(
        mounted.path("New"),
        mounted.path("Target"),
    )
    .unwrap();
    assert_eq!(mounted.ls(""), ["Target"]);
}

#[test]
#[ignore = "mounts a FUSE filesystem"]
fn a_new_item_in_a_renamed_folder_wakes_the_folder_watchers() {
    let drive = FakeDrive::default();
    let projets = drive.add_folder("Projets", &ROOT_ID);
    let mounted = Mounted::writable(drive);
    assert_eq!(mounted.ls(""), ["Projets"]);
    assert_eq!(
        mounted.ls("Projets"),
        Vec::<String>::new()
    );
    let inotify = Inotify::init(InitFlags::IN_NONBLOCK).unwrap();
    for folder in ["", "Projets"] {
        inotify
            .add_watch(
                &mounted.path(folder),
                AddWatchFlags::IN_ALL_EVENTS,
            )
            .unwrap();
    }

    mounted.drive.rename(&projets, "Projects");
    mounted.drive.create_file(b"new", "new.txt", &projets);
    mounted.sync();
    assert_eq!(mounted.ls(""), ["Projects"]);
    assert_eq!(mounted.ls("Projects"), ["new.txt"]);
    assert_eq!(
        name_events(3, &inotify),
        [
            name_event("create", "new.txt"),
            name_event("moved_from", "Projets"),
            name_event("moved_to", "Projects"),
        ]
    );
}

#[test]
#[ignore = "mounts a FUSE filesystem"]
fn a_new_remote_folder_wakes_the_folder_watchers() {
    // Nautilus and Nemo add an item to an open folder only on an inotify event.
    let drive = FakeDrive::default();
    let docs = drive.add_folder("Documents", &ROOT_ID);
    let mounted = Mounted::writable(drive);
    assert_eq!(
        mounted.ls("Documents"),
        Vec::<String>::new()
    );
    let inotify = Inotify::init(InitFlags::IN_NONBLOCK).unwrap();
    inotify
        .add_watch(
            &mounted.path("Documents"),
            AddWatchFlags::IN_ALL_EVENTS,
        )
        .unwrap();

    let famille = mounted.drive.add_folder("famille", &docs);
    mounted.drive.create_file(b"hello", "notes.txt", &docs);
    mounted.drive.create_shortcut("raccourci", &docs, &famille);
    mounted.sync();
    assert_eq!(
        mounted.ls("Documents"),
        ["famille", "notes.txt", "raccourci"]
    );
    assert_eq!(
        name_events(3, &inotify),
        [
            name_event("create", "famille"),
            name_event("create", "notes.txt"),
            name_event("create", "raccourci"),
        ]
    );
    // The reveal changes nothing on Drive.
    assert_eq!(
        mounted.hooks.changes.load(Ordering::SeqCst),
        0
    );
    assert_eq!(
        read(&mounted.path("Documents/notes.txt")),
        b"hello"
    );
    assert_eq!(
        fs::read_link(mounted.path("Documents/raccourci")).unwrap(),
        PathBuf::from("famille")
    );
}

#[test]
#[ignore = "mounts a FUSE filesystem"]
fn a_read_only_mount_shows_new_remote_items() {
    let drive = FakeDrive::default();
    let docs = drive.add_folder("Documents", &ROOT_ID);
    let mounted = Mounted::new(drive);
    assert_eq!(
        mounted.ls("Documents"),
        Vec::<String>::new()
    );

    mounted.drive.create_file(b"new", "new.txt", &docs);
    mounted.sync();
    assert_eq!(mounted.ls("Documents"), ["new.txt"]);
    assert_eq!(
        read(&mounted.path("Documents/new.txt")),
        b"new"
    );
}

#[test]
#[ignore = "mounts a FUSE filesystem"]
fn a_refused_rename_keeps_its_target() {
    let drive = FakeDrive::default();
    drive.create_google_doc("Plan", &ROOT_ID);
    drive.create_file(b"kept", "b.txt", &ROOT_ID);
    let mounted = Mounted::writable(drive);
    fs::create_dir_all(mounted.path(".Trash-1000/files")).unwrap();
    let trashed = mounted.path(".Trash-1000/files/Plan.gdoc");
    fs::rename(mounted.path("Plan.gdoc"), &trashed).unwrap();

    let refused = fs::rename(&trashed, mounted.path("b.txt"));
    assert_eq!(
        refused.unwrap_err().raw_os_error(),
        Some(libc_exdev())
    );
    // The store, not the folder: the kernel can still show a name that is gone.
    let target = locked(&mounted.store, |store| {
        return store.lookup(&LocalName::new("b.txt"), ROOT_INODE);
    });
    assert!(target.unwrap().is_some());
    assert_eq!(read(&mounted.path("b.txt")), b"kept");
    mounted.push();
    assert!(mounted.remote_child("b.txt", &ROOT_ID).is_some());
}

#[test]
#[ignore = "mounts a FUSE filesystem"]
fn a_remote_atomic_save_keeps_the_new_file_in_the_folder() {
    // An editor on another computer renames a.txt to a.txt~, then writes a new a.txt.
    let drive = FakeDrive::default();
    let docs = drive.add_folder("Documents", &ROOT_ID);
    let first = drive.create_file(b"old", "a.txt", &docs);
    let mounted = Mounted::writable(drive);
    assert_eq!(mounted.ls("Documents"), ["a.txt"]);
    let inotify = Inotify::init(InitFlags::IN_NONBLOCK).unwrap();
    inotify
        .add_watch(
            &mounted.path("Documents"),
            AddWatchFlags::IN_ALL_EVENTS,
        )
        .unwrap();

    mounted.drive.rename(&first, "a.txt~");
    mounted.drive.create_file(b"new", "a.txt", &docs);
    mounted.sync();
    assert_eq!(
        mounted.ls("Documents"),
        ["a.txt", "a.txt~"]
    );
    assert_eq!(
        name_events(3, &inotify),
        [
            name_event("create", "a.txt"),
            name_event("moved_from", "a.txt"),
            name_event("moved_to", "a.txt~"),
        ]
    );
    assert_eq!(
        read(&mounted.path("Documents/a.txt")),
        b"new"
    );
    assert_eq!(
        mounted.hooks.changes.load(Ordering::SeqCst),
        0
    );
}

#[test]
#[ignore = "mounts a FUSE filesystem"]
fn a_remote_move_into_a_new_folder_wakes_the_folder_watchers() {
    let drive = FakeDrive::default();
    let docs = drive.add_folder("Documents", &ROOT_ID);
    let photo = drive.create_file(b"jpg", "a.jpg", &docs);
    let mounted = Mounted::writable(drive);
    assert_eq!(mounted.ls("Documents"), ["a.jpg"]);
    let inotify = Inotify::init(InitFlags::IN_NONBLOCK).unwrap();
    inotify
        .add_watch(
            &mounted.path("Documents"),
            AddWatchFlags::IN_ALL_EVENTS,
        )
        .unwrap();

    let photos = mounted.drive.add_folder("Photos", &docs);
    mounted.drive.move_to(&photo, &photos);
    mounted.sync();
    assert_eq!(mounted.ls("Documents"), ["Photos"]);
    assert_eq!(
        mounted.ls("Documents/Photos"),
        ["a.jpg"]
    );
    assert_eq!(
        name_events(2, &inotify),
        [
            name_event("create", "Photos"),
            name_event("moved_from", "a.jpg"),
        ]
    );
}

#[test]
#[ignore = "mounts a FUSE filesystem"]
fn a_remote_removal_wakes_the_folder_watchers() {
    let drive = FakeDrive::default();
    let docs = drive.add_folder("Documents", &ROOT_ID);
    let first = drive.create_file(b"a", "a.txt", &docs);
    let old = drive.add_folder("Old", &docs);
    drive.create_file(b"b", "b.txt", &old);
    let mounted = Mounted::writable(drive);
    assert_eq!(
        mounted.ls("Documents"),
        ["Old", "a.txt"]
    );
    let inotify = Inotify::init(InitFlags::IN_NONBLOCK).unwrap();
    inotify
        .add_watch(
            &mounted.path("Documents"),
            AddWatchFlags::IN_ALL_EVENTS,
        )
        .unwrap();

    mounted.drive.delete(&first);
    mounted.drive.put_in_trash(&old);
    mounted.sync();
    assert_eq!(
        mounted.ls("Documents"),
        Vec::<String>::new()
    );
    assert_eq!(
        name_events(2, &inotify),
        [
            name_event("delete", "Old"),
            name_event("delete", "a.txt")
        ]
    );
    assert_eq!(
        mounted.hooks.changes.load(Ordering::SeqCst),
        0
    );
}

#[test]
#[ignore = "mounts a FUSE filesystem"]
fn a_remote_rename_wakes_the_folder_watchers() {
    let drive = FakeDrive::default();
    let docs = drive.add_folder("Documents", &ROOT_ID);
    let first = drive.create_file(b"a", "a.txt", &docs);
    let third = drive.create_file(b"c", "c.txt", &docs);
    let other = drive.add_folder("Other", &ROOT_ID);
    let mounted = Mounted::writable(drive);
    assert_eq!(
        mounted.ls("Documents"),
        ["a.txt", "c.txt"]
    );
    assert_eq!(
        mounted.ls("Other"),
        Vec::<String>::new()
    );
    let inotify = Inotify::init(InitFlags::IN_NONBLOCK).unwrap();
    for folder in ["Documents", "Other"] {
        inotify
            .add_watch(
                &mounted.path(folder),
                AddWatchFlags::IN_ALL_EVENTS,
            )
            .unwrap();
    }

    mounted.drive.rename(&first, "b.txt");
    mounted.drive.move_to(&third, &other);
    mounted.sync();
    assert_eq!(mounted.ls("Documents"), ["b.txt"]);
    assert_eq!(mounted.ls("Other"), ["c.txt"]);
    assert_eq!(
        name_events(4, &inotify),
        [
            name_event("moved_from", "a.txt"),
            name_event("moved_from", "c.txt"),
            name_event("moved_to", "b.txt"),
            name_event("moved_to", "c.txt"),
        ]
    );
    assert_eq!(
        read(&mounted.path("Documents/b.txt")),
        b"a"
    );
    assert_eq!(read(&mounted.path("Other/c.txt")), b"c");
    assert_eq!(
        mounted.hooks.changes.load(Ordering::SeqCst),
        0
    );
}

#[test]
#[ignore = "mounts a FUSE filesystem"]
fn a_remote_replacement_by_the_same_name_wakes_the_folder_watchers() {
    let drive = FakeDrive::default();
    let docs = drive.add_folder("Documents", &ROOT_ID);
    let first = drive.create_file(b"old", "a.txt", &docs);
    let mounted = Mounted::writable(drive);
    assert_eq!(mounted.ls("Documents"), ["a.txt"]);
    let inotify = Inotify::init(InitFlags::IN_NONBLOCK).unwrap();
    inotify
        .add_watch(
            &mounted.path("Documents"),
            AddWatchFlags::IN_ALL_EVENTS,
        )
        .unwrap();

    mounted.drive.delete(&first);
    mounted.drive.create_file(b"new", "a.txt", &docs);
    mounted.sync();
    assert_eq!(mounted.ls("Documents"), ["a.txt"]);
    // The removal comes first: the folder keeps the new a.txt.
    assert_eq!(
        name_events(2, &inotify),
        [
            name_event("create", "a.txt"),
            name_event("delete", "a.txt")
        ]
    );
    assert_eq!(
        read(&mounted.path("Documents/a.txt")),
        b"new"
    );
    assert_eq!(
        mounted.hooks.changes.load(Ordering::SeqCst),
        0
    );
}

#[test]
#[ignore = "mounts a FUSE filesystem"]
fn a_replay_after_a_new_mount_writes_nothing_in_it() {
    // After an eject, another FUSE filesystem can take the mount point. It can get the device
    // number of the old mount, but not its unique mount ID.
    let mut mounted = Mounted::writable(FakeDrive::default());
    assert_eq!(mounted.ls(""), Vec::<String>::new());
    mounted.drive.add_folder("famille", &ROOT_ID);
    unmount(mounted.session.take().unwrap()).unwrap();
    let other = Mounted::on(
        FakeDrive::default(),
        Some(mounted.mount_point.clone()),
        true,
    );
    assert_eq!(other.ls(""), Vec::<String>::new());

    mounted.sync();
    assert_eq!(other.ls(""), Vec::<String>::new());
    assert_eq!(
        other.hooks.changes.load(Ordering::SeqCst),
        0
    );
}

#[test]
#[ignore = "mounts a FUSE filesystem"]
fn a_replay_after_the_unmount_writes_nothing_on_the_disk() {
    let mut mounted = Mounted::writable(FakeDrive::default());
    assert_eq!(mounted.ls(""), Vec::<String>::new());
    mounted.drive.add_folder("famille", &ROOT_ID);
    let session = mounted.session.take().unwrap();
    unmount(session).unwrap();

    // The poll ends after the unmount: the folder under the mount point must stay empty.
    mounted.sync();
    assert_eq!(
        fs::read_dir(mounted.mount_point.as_path()).unwrap().count(),
        0
    );
}

#[test]
#[ignore = "mounts a FUSE filesystem"]
fn a_replay_without_its_plan_changes_nothing_on_drive() {
    // A second plan of the same change finds no hidden name and no ghost.
    let drive = FakeDrive::default();
    let docs = drive.add_folder("Documents", &ROOT_ID);
    drive.create_file(b"a", "a.txt", &docs);
    drive.create_file(b"b", "b.txt", &docs);
    let mounted = Mounted::writable(drive);
    assert_eq!(
        mounted.ls("Documents"),
        ["a.txt", "b.txt"]
    );
    let find = |name: &str, parent: Inode| {
        return locked(&mounted.store, |store| {
            return store.lookup(&LocalName::new(name), parent);
        })
        .unwrap()
        .unwrap();
    };
    let folder = find("Documents", ROOT_INODE);
    let moved = find("a.txt", folder.inode);
    let removed = find("b.txt", folder.inode);
    let place = |name: &str| {
        return Place {
            name: LocalName::new(name),
            parent: folder.inode,
            path: PathBuf::from("Documents").join(name),
        };
    };

    mounted.invalidator.replay(&[
        Change::Create(Arrival {
            item: Box::new(NewItem {
                link: None,
                node: folder.clone(),
            }),
            to: place("new"),
        }),
        Change::Move(Relocation {
            from: place("a.txt"),
            known: Known::of(&moved),
            to: place("c.txt"),
        }),
        Change::Remove(Departure {
            from: place("b.txt"),
            known: Known::of(&removed),
        }),
    ]);
    assert_eq!(
        mounted.ls("Documents"),
        ["a.txt", "b.txt"]
    );
    assert_eq!(
        mounted.hooks.changes.load(Ordering::SeqCst),
        0
    );
}

#[test]
#[ignore = "mounts a FUSE filesystem"]
fn a_swap_of_two_remote_names_keeps_both_items() {
    let drive = FakeDrive::default();
    let docs = drive.add_folder("Documents", &ROOT_ID);
    let first = drive.create_file(b"a", "a.txt", &docs);
    let second = drive.create_file(b"b", "b.txt", &docs);
    let mounted = Mounted::writable(drive);
    assert_eq!(
        mounted.ls("Documents"),
        ["a.txt", "b.txt"]
    );

    mounted.drive.rename(&first, "b.txt");
    mounted.drive.rename(&second, "a.txt");
    mounted.sync();
    // The store may give a free name such as "b (2).txt". No name must stay hidden.
    let names = mounted.ls("Documents");
    let mut contents: Vec<Vec<u8>> = names
        .iter()
        .map(|name| return read(&mounted.path(&format!("Documents/{name}"))))
        .collect();
    contents.sort();
    assert_eq!(contents, [b"a".to_vec(), b"b".to_vec()]);
}

#[test]
#[ignore = "mounts a FUSE filesystem"]
fn a_sync_of_a_file_or_a_folder_saves_the_store() {
    let mounted = Mounted::writable(FakeDrive::default());
    let syncs = || return mounted.store.lock().unwrap().sync_count().unwrap();
    fs::write(mounted.path("a.txt"), b"content").unwrap();
    assert_eq!(syncs(), 0, "a write alone waits");
    let file = fs::OpenOptions::new().write(true).open(mounted.path("a.txt")).unwrap();
    file.sync_all().unwrap();
    assert_eq!(syncs(), 1);
    let folder = fs::File::open(mounted.path("")).unwrap();
    folder.sync_all().unwrap();
    assert_eq!(syncs(), 2, "for the renames");
}

#[test]
#[ignore = "mounts a FUSE filesystem"]
fn a_truncation_by_path_wins_over_a_running_download() {
    // truncate(2) by path, without a file handle, while a reader holds the download at one chunk.
    // O_TRUNC and ftruncate(2) open the file first, and the open waits for the download.
    let gate = Arc::new(Semaphore::new(1));
    let drive = FakeDrive::with_gate(Arc::clone(&gate), 4);
    drive.create_file(
        b"old content from Drive",
        "notes.txt",
        &ROOT_ID,
    );
    let mounted = Mounted::writable(drive);
    let reader = fs::File::open(mounted.path("notes.txt")).unwrap();
    let transfer = mounted.transfer("notes.txt");
    // The standard library has no truncate(2); Python's os.truncate calls it with a path.
    let truncated = Command::new("python3")
        .arg("-I")
        .arg("-c")
        .arg("import os, sys; os.truncate(sys.argv[1], 0)")
        .arg(mounted.path("notes.txt"))
        .status()
        .unwrap();
    assert!(truncated.success());
    fs::OpenOptions::new()
        .write(true)
        .open(mounted.path("notes.txt"))
        .and_then(|mut file| return file.write_all(b"new"))
        .unwrap();
    gate.add_permits(64);
    // The download ends: its part file goes away.
    mounted.runtime.block_on(transfer.wait_until(u64::MAX)).unwrap();
    let blobs = mounted.dir.path().join("blobs");
    let has_part = fs::read_dir(blobs).unwrap().any(|entry| {
        return entry
            .unwrap()
            .path()
            .extension()
            .is_some_and(|extension| return extension == "part");
    });
    assert!(!has_part);
    // The end of the download did not replace the new content.
    assert_eq!(read(&mounted.path("notes.txt")), b"new");
    drop(reader);
}

fn access(writable: bool) -> MountOption {
    if writable {
        return MountOption::RW;
    }
    return MountOption::RO;
}

fn append(path: &Path) -> fs::File {
    return fs::OpenOptions::new().append(true).open(path).unwrap();
}

#[test]
#[ignore = "mounts a FUSE filesystem"]
fn an_item_that_leaves_a_renamed_folder_wakes_the_folder_watchers() {
    let drive = FakeDrive::default();
    let projets = drive.add_folder("Projets", &ROOT_ID);
    let sub = drive.add_folder("sub", &projets);
    let x = drive.create_file(b"x", "x.txt", &sub);
    let mounted = Mounted::writable(drive);
    assert_eq!(mounted.ls(""), ["Projets"]);
    assert_eq!(mounted.ls("Projets"), ["sub"]);
    assert_eq!(mounted.ls("Projets/sub"), ["x.txt"]);
    let inotify = Inotify::init(InitFlags::IN_NONBLOCK).unwrap();
    for folder in ["", "Projets", "Projets/sub"] {
        inotify
            .add_watch(
                &mounted.path(folder),
                AddWatchFlags::IN_ALL_EVENTS,
            )
            .unwrap();
    }

    mounted.drive.rename(&sub, "sub2");
    mounted.drive.move_to(&x, &ROOT_ID);
    mounted.sync();
    assert_eq!(mounted.ls(""), ["Projets", "x.txt"]);
    assert_eq!(mounted.ls("Projets"), ["sub2"]);
    assert_eq!(
        name_events(4, &inotify),
        [
            name_event("moved_from", "sub"),
            name_event("moved_from", "x.txt"),
            name_event("moved_to", "sub2"),
            name_event("moved_to", "x.txt"),
        ]
    );
}

#[test]
#[ignore = "mounts a FUSE filesystem"]
fn an_unused_folder_is_unmounted_and_a_used_one_is_not() {
    let drive = FakeDrive::default();
    drive.create_file(b"frames", "film.mkv", &ROOT_ID);
    let mut mounted = Mounted::new(drive);

    let open = fs::File::open(mounted.path("film.mkv")).unwrap();
    let refused = unmount::if_unused(&mounted.mount_point).unwrap_err();
    assert!(
        refused.to_string().contains("busy"),
        "{refused}"
    );
    drop(open);

    // A terminal or a script in the folder, with no file open.
    let mut script = Command::new("sleep")
        .arg("60")
        .current_dir(mounted.mount_point.as_path())
        .spawn()
        .unwrap();
    let in_use = unmount::if_unused(&mounted.mount_point);
    script.kill().unwrap();
    script.wait().unwrap();
    assert!(in_use.unwrap_err().to_string().contains("busy"));
    assert_eq!(
        read(&mounted.path("film.mkv")),
        b"frames",
        "still served"
    );

    // A file manager that watches the folder does not hold it.
    let inotify = Inotify::init(InitFlags::IN_NONBLOCK).unwrap();
    inotify
        .add_watch(
            mounted.mount_point.as_path(),
            AddWatchFlags::IN_CREATE,
        )
        .unwrap();
    // The kernel can close the files some milliseconds after the program.
    let closed = Instant::now();
    while unmount::if_unused(&mounted.mount_point).is_err() {
        assert!(
            closed.elapsed() < Duration::from_secs(10),
            "still in use"
        );
        thread::sleep(Duration::from_millis(20));
    }
    assert!(!mounted_at(
        mounted.mount_point.as_path()
    ));
    mounted.session.take().unwrap().join().unwrap();
}

#[test]
#[ignore = "mounts a FUSE filesystem"]
fn a_truncation_that_fails_changes_nothing() {
    let mounted = Mounted::writable(FakeDrive::default());
    let path = mounted.path("a.txt");
    fs::write(&path, b"v1").unwrap();
    let node = mounted.node("a.txt");
    let blob = mounted.dir.path().join("blobs").join(node.inode.to_string());
    let aside = mounted.dir.path().join("aside");
    // A folder in the place of the content: it does not open for writing, also for root.
    fs::rename(&blob, &aside).unwrap();
    fs::create_dir_all(&blob).unwrap();
    truncate(&path, 0).unwrap_err();
    fs::remove_dir(&blob).unwrap();
    fs::rename(&aside, &blob).unwrap();
    assert_eq!(mounted.node("a.txt").size, node.size);
    assert_eq!(read(&path), b"v1");
}

#[test]
#[ignore = "mounts a FUSE filesystem"]
fn atomic_saves_keep_the_drive_identity() {
    let drive = FakeDrive::default();
    let docs = drive.add_folder("Documents", &ROOT_ID);
    let report = drive.create_file(b"v1", "report.txt", &docs);
    let mounted = Mounted::writable(drive);
    assert_eq!(
        read(&mounted.path("Documents/report.txt")),
        b"v1"
    );

    // What editors do: write a temporary file, then rename it over the original.
    fs::write(
        mounted.path("Documents/.report.txt.swp~tmp"),
        b"v2 saved",
    )
    .unwrap();
    fs::rename(
        mounted.path("Documents/.report.txt.swp~tmp"),
        mounted.path("Documents/report.txt"),
    )
    .unwrap();
    assert_eq!(
        read(&mounted.path("Documents/report.txt")),
        b"v2 saved"
    );
    assert_eq!(mounted.ls("Documents"), ["report.txt"]);

    mounted.push();
    assert_eq!(
        mounted.drive.content(&report).unwrap(),
        b"v2 saved",
        "same Drive file, new version"
    );
    assert_eq!(
        mounted.drive.children(&docs).len(),
        1,
        "no temporary file on Drive"
    );
}

#[test]
#[ignore = "mounts a FUSE filesystem"]
fn a_backup_copy_stays_when_the_cache_is_full() {
    let drive = FakeDrive::default();
    drive.create_file(b"v0", "a.txt", &ROOT_ID);
    let mounted = Mounted::writable(drive);
    let (file, copy) = (
        mounted.path("a.txt"),
        mounted.path("a.txt~"),
    );
    fs::rename(&file, &copy).unwrap();
    // Between the two steps of the save.
    mounted.downloads.set_max_bytes(0).unwrap();
    fs::write(&file, b"v1").unwrap();
    assert_eq!(read(&copy), b"v0");
    assert_eq!(read(&file), b"v1");
}

#[test]
#[ignore = "mounts a FUSE filesystem"]
fn a_changed_content_stays_when_the_cache_is_full() {
    let drive = FakeDrive::default();
    for round in 0..EVICTED_ROUNDS {
        for kind in ["append", "cut", "from", "to"] {
            drive.create_file(
                b"0123456789",
                &format!("{kind}{round}"),
                &ROOT_ID,
            );
        }
    }
    let mounted = Mounted::writable(drive);
    let done = AtomicBool::new(false);
    thread::scope(|scope| {
        scope.spawn(|| {
            while !done.load(Ordering::SeqCst) {
                mounted.downloads.set_max_bytes(0).unwrap();
                // Without a pause, this loop takes the lock of the store again before the others.
                thread::sleep(EVICTION_PAUSE);
            }
        });
        for round in 0..EVICTED_ROUNDS {
            let path = |kind: &str| return mounted.path(&format!("{kind}{round}"));
            let changed = change_each_way(&path);
            done.fetch_or(changed.is_err(), Ordering::SeqCst);
            changed.unwrap();
        }
        done.store(true, Ordering::SeqCst);
    });
    for round in 0..EVICTED_ROUNDS {
        let content = |kind: &str| return read(&mounted.path(&format!("{kind}{round}")));
        assert_eq!(content("append"), b"0123456789+");
        assert_eq!(content("cut"), b"0123");
        assert_eq!(content("to"), b"0123456789");
    }
}

#[test]
#[ignore = "mounts a FUSE filesystem"]
fn backup_saves_keep_the_drive_identity() {
    let drive = FakeDrive::default();
    let id = drive.create_file(b"v0", "a.txt", &ROOT_ID);
    let mounted = Mounted::writable(drive);
    let (file, copy) = (
        mounted.path("a.txt"),
        mounted.path("a.txt~"),
    );
    // The first save downloads the old content. The second one replaces the copy of the first.
    for (old, new) in [("v0", "v1"), ("v1", "v2")] {
        fs::rename(&file, &copy).unwrap();
        fs::write(&file, new).unwrap();
        mounted.push();
        assert_eq!(mounted.ls(""), ["a.txt", "a.txt~"]);
        assert_eq!(read(&copy), old.as_bytes());
        assert_eq!(read(&file), new.as_bytes());
        assert_eq!(
            mounted.drive.content(&id).unwrap(),
            new.as_bytes()
        );
    }
    fs::remove_file(&copy).unwrap();
    mounted.push();
    let on_drive = mounted.drive.children(&ROOT_ID);
    assert_eq!(
        on_drive.len(),
        1,
        "one file, not in the trash"
    );
    assert_eq!(on_drive[0].id, id);
    let update = format!("update:{id}");
    assert_eq!(
        mounted.drive.writes(),
        [update.clone(), update]
    );
}

#[test]
#[ignore = "mounts a FUSE filesystem"]
fn browse_and_read_with_duplicates_and_google_docs() {
    let drive = FakeDrive::default();
    let docs = drive.add_folder("Documents", &ROOT_ID);
    drive.create_file(b"first", "rapport.pdf", &docs);
    drive.create_file(b"second", "rapport.pdf", &docs);
    drive.create_google_doc("Plan", &ROOT_ID);
    let big: Vec<u8> = (0..3_000_000_u32)
        .map(|i| return u8::try_from(i % 251).unwrap())
        .collect();
    drive.create_file(&big, "big.bin", &ROOT_ID);
    let mounted = Mounted::new(drive);

    assert_eq!(
        mounted.ls(""),
        ["Documents", "Plan.gdoc", "big.bin"]
    );
    assert_eq!(
        mounted.ls("Documents"),
        ["rapport (2).pdf", "rapport.pdf"]
    );
    assert_eq!(
        read(&mounted.path("Documents/rapport.pdf")),
        b"first"
    );
    assert_eq!(
        read(&mounted.path("Documents/rapport (2).pdf")),
        b"second"
    );

    // First read downloads (several chunks), second read is served from the cache.
    assert_eq!(read(&mounted.path("big.bin")), big);
    assert_eq!(read(&mounted.path("big.bin")), big);

    let doc = String::from_utf8(read(&mounted.path("Plan.gdoc"))).unwrap();
    assert!(doc.contains("https://drive.google.com/open?id="));
    let meta = fs::metadata(mounted.path("Plan.gdoc")).unwrap();
    assert_eq!(
        usize::try_from(meta.len()).unwrap(),
        doc.len()
    );
    assert!(fs::metadata(mounted.path("Documents")).unwrap().is_dir());
}

#[test]
#[ignore = "mounts a FUSE filesystem"]
fn direct_writes_keep_the_full_size() {
    let mounted = Mounted::writable(FakeDrive::default());
    let data = vec![7; 8 * 1024 * 1024];
    // The kernel sends the parts of each write in parallel.
    for round in 0..DIRECT_ROUNDS {
        let path = mounted.path("disk.img");
        fs::OpenOptions::new()
            .create(true)
            .custom_flags(OFlag::O_DIRECT.bits())
            .truncate(true)
            .write(true)
            .open(&path)
            .unwrap()
            .write_all(&data)
            .unwrap();
        let node = locked(&mounted.store, |store| {
            return store.lookup(&LocalName::new("disk.img"), ROOT_INODE);
        });
        assert_eq!(
            node.unwrap().unwrap().size,
            8 * 1024 * 1024,
            "{round}"
        );
    }
}

#[test]
#[ignore = "mounts a FUSE filesystem"]
fn files_created_and_edited_locally_reach_drive() {
    let drive = FakeDrive::default();
    let docs = drive.add_folder("Documents", &ROOT_ID);
    let existing = drive.create_file(b"line 1\n", "notes.txt", &docs);
    let mounted = Mounted::writable(drive);

    fs::write(
        mounted.path("Documents/new.txt"),
        b"brand new",
    )
    .unwrap();
    fs::create_dir_all(mounted.path("Documents/Projet/Sub")).unwrap();
    fs::write(
        mounted.path("Documents/Projet/Sub/deep.txt"),
        b"deep",
    )
    .unwrap();
    let mut append = fs::OpenOptions::new()
        .append(true)
        .open(mounted.path("Documents/notes.txt"))
        .unwrap();
    append.write_all(b"line 2\n").unwrap();
    drop(append);
    assert!(
        mounted.hooks.changes.load(Ordering::SeqCst) > 0,
        "the uploader is woken up"
    );
    // Visible locally right away.
    assert_eq!(
        read(&mounted.path("Documents/notes.txt")),
        b"line 1\nline 2\n"
    );
    assert_eq!(
        mounted.ls("Documents"),
        ["Projet", "new.txt", "notes.txt"]
    );

    mounted.push();
    let new = mounted.remote_child("new.txt", &docs).unwrap();
    assert_eq!(
        mounted.drive.content(&new.id).unwrap(),
        b"brand new"
    );
    assert_eq!(
        mounted.drive.content(&existing).unwrap(),
        b"line 1\nline 2\n"
    );
    let projet = mounted.remote_child("Projet", &docs).unwrap();
    let sub = mounted.remote_child("Sub", &projet.id).unwrap();
    let deep = mounted.remote_child("deep.txt", &sub.id).unwrap();
    assert_eq!(
        mounted.drive.content(&deep.id).unwrap(),
        b"deep"
    );
    // Still readable after the upload (the local copy became the cached one).
    assert_eq!(
        read(&mounted.path("Documents/Projet/Sub/deep.txt")),
        b"deep"
    );
}

#[test]
#[ignore = "mounts a FUSE filesystem"]
fn large_directories_are_listed_completely() {
    let drive = FakeDrive::default();
    for i in 0_u32..3000 {
        drive.create_file(
            b"",
            &format!("file-{i:04}.txt"),
            &ROOT_ID,
        );
    }
    let mounted = Mounted::new(drive);
    let names = mounted.ls("");
    assert_eq!(names.len(), 3000);
    assert_eq!(names[0], "file-0000.txt");
    assert_eq!(names[2999], "file-2999.txt");
}

/// `EXDEV` on Linux.
const fn libc_exdev() -> i32 {
    return 18;
}

fn mounted_at(path: &Path) -> bool {
    let table = fs::read_to_string("/proc/self/mountinfo").unwrap();
    return table
        .lines()
        .any(|line| return line.split(' ').nth(4) == Some(path.to_str().unwrap()));
}

fn name_event(
    kind: &'static str,
    name: &str,
) -> NameEvent {
    return NameEvent {
        kind,
        name: name.to_owned(),
    };
}

/// The first `count` name events of `inotify`, sorted: what a folder watcher sees.
fn name_events(
    count: usize,
    inotify: &Inotify,
) -> Vec<NameEvent> {
    let mut seen = Vec::new();
    while seen.len() < count {
        let mut watched = [PollFd::new(
            inotify.as_fd(),
            PollFlags::POLLIN,
        )];
        // No event in time: the caller shows what is missing.
        if poll(&mut watched, EVENT_WAIT).unwrap() == 0_i32 {
            break;
        }
        for event in inotify.read_events().unwrap() {
            let kind = [
                (AddWatchFlags::IN_CREATE, "create"),
                (AddWatchFlags::IN_DELETE, "delete"),
                (
                    AddWatchFlags::IN_MOVED_FROM,
                    "moved_from",
                ),
                (AddWatchFlags::IN_MOVED_TO, "moved_to"),
            ]
            .into_iter()
            .find(|(flag, _)| return event.mask.contains(*flag));
            match (kind, event.name) {
                (None, _) | (_, None) => {}
                (Some((_, kind)), Some(name)) => {
                    seen.push(name_event(
                        kind,
                        &name.to_string_lossy(),
                    ));
                }
            }
        }
    }
    seen.sort();
    return seen;
}

#[test]
#[ignore = "mounts a FUSE filesystem"]
fn many_waits_do_not_freeze_the_folder() {
    // Only the first download gets its content: the others wait for the gate.
    let gate = Arc::new(Semaphore::new(1));
    let drive = FakeDrive::with_gate(Arc::clone(&gate), READAHEAD);
    let here = vec![b'h'; READAHEAD];
    let waited = vec![b'w'; READAHEAD];
    drive.create_file(&here, "here.txt", &ROOT_ID);
    for file in 0..WAITS {
        drive.create_file(
            &waited,
            &format!("read{file}"),
            &ROOT_ID,
        );
        drive.create_file(
            &waited,
            &format!("write{file}"),
            &ROOT_ID,
        );
    }
    let mounted = Mounted::writable(drive);
    assert_eq!(read(&mounted.path("here.txt")), here);
    let (sender, receiver) = mpsc::channel();
    thread::scope(|scope| {
        for file in 0..WAITS {
            let reader = mounted.path(&format!("read{file}"));
            scope.spawn(move || return read(&reader));
            let writer = mounted.path(&format!("write{file}"));
            scope.spawn(move || return fs::OpenOptions::new().append(true).open(writer).unwrap());
        }
        // Without this pause, the requests of this thread can come before the waits.
        thread::sleep(WAITS_PAUSE);
        scope.spawn(|| {
            // A change from Drive comes too, through the replay.
            mounted.drive.create_file(b"new", "new.txt", &ROOT_ID);
            mounted.sync();
            let names = mounted.ls("").len();
            // The content is here, and the kernel does not have it.
            sender.send((names, read(&mounted.path("here.txt")))).unwrap();
        });
        let answer = receiver.recv_timeout(USE_WAIT);
        // Before the check: else the threads of a test that fails never end.
        gate.add_permits(1000);
        assert_eq!(answer, Ok((130, here)));
    });
}

#[test]
#[ignore = "mounts a FUSE filesystem"]
fn pin_state_is_exposed_as_xattrs() {
    let drive = FakeDrive::default();
    let docs = drive.add_folder("Documents", &ROOT_ID);
    drive.create_file(b"a", "a.txt", &docs);
    drive.create_file(b"b", "b.txt", &ROOT_ID);
    let mounted = Mounted::new(drive);
    let get = |path: &str, name: &str| {
        return String::from_utf8(xattr::get(mounted.path(path), name).unwrap().unwrap()).unwrap();
    };
    assert_eq!(
        get(
            "Documents/a.txt",
            "user.lokaldrive.state"
        ),
        "online"
    );
    assert_eq!(
        get("Documents", "user.lokaldrive.pin"),
        "inherit"
    );

    let docs_inode = mounted
        .store
        .lock()
        .unwrap()
        .resolve(&local_names(&["Documents"]))
        .unwrap()
        .unwrap()
        .inode;
    mounted.store.lock().unwrap().set_pin(docs_inode, Pin::Pinned).unwrap();
    assert_eq!(
        get("Documents", "user.lokaldrive.pin"),
        "pinned"
    );
    assert_eq!(
        get("Documents/a.txt", "user.lokaldrive.pin"),
        "inherit"
    );
    assert_eq!(
        get(
            "Documents/a.txt",
            "user.lokaldrive.state"
        ),
        "pinned-pending"
    );

    read(&mounted.path("b.txt"));
    mounted.settle("b.txt");
    assert_eq!(
        get("b.txt", "user.lokaldrive.state"),
        "cached"
    );

    let mut names: Vec<_> = xattr::list(mounted.path("b.txt"))
        .unwrap()
        .map(|n| return n.into_string().unwrap())
        .collect();
    names.sort();
    assert_eq!(
        names,
        [
            "user.lokaldrive.pin",
            "user.lokaldrive.state"
        ]
    );
    assert!(xattr::get(mounted.path("b.txt"), "user.other").unwrap().is_none());
}

#[test]
#[ignore = "mounts a FUSE filesystem"]
fn pins_can_be_set_with_setfattr_and_df_reports_the_quota() {
    let drive = FakeDrive::default();
    let docs = drive.add_folder("Documents", &ROOT_ID);
    drive.create_file(b"a", "a.txt", &docs);
    let mounted = Mounted::writable(drive);
    xattr::set(
        mounted.path("Documents"),
        "user.lokaldrive.pin",
        b"pinned",
    )
    .unwrap();
    assert_eq!(
        xattr::get(
            mounted.path("Documents"),
            "user.lokaldrive.pin"
        )
        .unwrap()
        .unwrap(),
        b"pinned"
    );
    assert!(
        xattr::set(
            mounted.path("Documents"),
            "user.lokaldrive.pin",
            b"nonsense"
        )
        .is_err()
    );
    xattr::remove(
        mounted.path("Documents"),
        "user.lokaldrive.pin",
    )
    .unwrap();
    assert_eq!(
        xattr::get(
            mounted.path("Documents"),
            "user.lokaldrive.pin"
        )
        .unwrap()
        .unwrap(),
        b"inherit"
    );

    mounted.invalidator.set_quota(Quota {
        limit: Some(15_u64 << 30_u32),
        used: 5_u64 << 30_u32,
    });
    let out = Command::new("df")
        .args(["-B1", "--output=size,avail"])
        .arg(mounted.mount_point.as_path())
        .output()
        .unwrap();
    let text = String::from_utf8(out.stdout).unwrap();
    let numbers: Vec<u64> = text.split_whitespace().filter_map(|w| return w.parse().ok()).collect();
    assert_eq!(
        numbers,
        [15_u64 << 30_u32, 10_u64 << 30_u32]
    );
}

fn read(path: &Path) -> Vec<u8> {
    let mut out = Vec::new();
    fs::File::open(path).unwrap().read_to_end(&mut out).unwrap();
    return out;
}

#[test]
#[ignore = "mounts a FUSE filesystem"]
fn remote_changes_show_up_after_a_poll() {
    let drive = FakeDrive::default();
    let first = drive.create_file(b"v1", "a.txt", &ROOT_ID);
    let gone = drive.create_file(b"x", "gone.txt", &ROOT_ID);
    let mounted = Mounted::new(drive);
    // Prime the kernel caches (entries, attributes, pages).
    assert_eq!(read(&mounted.path("a.txt")), b"v1");
    assert!(mounted.path("gone.txt").exists());

    mounted.drive.update_content(b"version 2", &first);
    mounted.drive.rename(&first, "b.txt");
    mounted.drive.delete(&gone);
    mounted.drive.create_file(b"new", "new.txt", &ROOT_ID);
    mounted.sync();

    assert_eq!(mounted.ls(""), ["b.txt", "new.txt"]);
    assert_eq!(
        fs::metadata(mounted.path("a.txt")).unwrap_err().kind(),
        ErrorKind::NotFound
    );
    assert!(!mounted.path("gone.txt").exists());
    assert_eq!(
        fs::metadata(mounted.path("b.txt")).unwrap().len(),
        9
    );
    assert_eq!(
        read(&mounted.path("b.txt")),
        b"version 2"
    );
}

#[test]
#[ignore = "mounts a FUSE filesystem"]
fn renames_moves_and_deletions_reach_drive() {
    let drive = FakeDrive::default();
    let docs = drive.add_folder("Documents", &ROOT_ID);
    let first = drive.create_file(b"a", "a.txt", &docs);
    let second = drive.create_file(b"b", "b.txt", &docs);
    let old = drive.add_folder("Old", &docs);
    let mounted = Mounted::writable(drive);

    fs::rename(
        mounted.path("Documents/a.txt"),
        mounted.path("renamed.txt"),
    )
    .unwrap();
    fs::remove_file(mounted.path("Documents/b.txt")).unwrap();
    fs::remove_dir(mounted.path("Documents/Old")).unwrap();
    assert_eq!(
        mounted.ls(""),
        ["Documents", "renamed.txt"]
    );
    assert_eq!(
        mounted.ls("Documents"),
        Vec::<String>::new()
    );
    assert_eq!(
        fs::read(mounted.path("Documents/b.txt")).unwrap_err().kind(),
        ErrorKind::NotFound
    );

    mounted.push();
    let moved = mounted.drive.item(&first).unwrap();
    assert_eq!(
        (moved.name.as_str(), &moved.parents[0]),
        ("renamed.txt", &*ROOT_ID)
    );
    assert!(
        mounted.drive.item(&second).unwrap().trashed,
        "deleted files go to the Drive trash"
    );
    assert!(mounted.drive.item(&old).unwrap().trashed);
    assert_eq!(read(&mounted.path("renamed.txt")), b"a");
}

#[test]
#[ignore = "mounts a FUSE filesystem"]
fn seeking_far_ahead_does_not_wait_for_the_download() {
    // The sequential download is stuck: only direct range reads can answer.
    let gate = Arc::new(Semaphore::new(0));
    let drive = FakeDrive::with_gate(Arc::clone(&gate), 1 << 20);
    let video: Vec<u8> = (0..40_u32 << 20_u32)
        .map(|i| return u8::try_from(i % 253).unwrap())
        .collect();
    drive.create_file(&video, "video.mp4", &ROOT_ID);
    let mounted = Mounted::new(drive);

    let file = fs::File::open(mounted.path("video.mp4")).unwrap();
    let mut tail = vec![0_u8; 100_000];
    let at = video.len().checked_sub(200_000).unwrap();
    let offset = u64::try_from(at).unwrap();
    let started = Instant::now();
    file.read_exact_at(&mut tail, offset).unwrap();
    assert_eq!(tail, video[at..][..100_000]);
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "{:?}",
        started.elapsed()
    );
    // The beginning still comes from the regular download once it moves on.
    gate.add_permits(64);
    let mut head = vec![0_u8; 1000];
    file.read_exact_at(&mut head, 0).unwrap();
    assert_eq!(head, video[..1000]);
}

#[test]
#[ignore = "mounts a FUSE filesystem"]
fn shortcuts_are_relative_symlinks() {
    let drive = FakeDrive::default();
    let projects = drive.add_folder("Projets", &ROOT_ID);
    let notes = drive.create_file(b"hello", "notes.txt", &projects);
    let inbox = drive.add_folder("Inbox", &ROOT_ID);
    drive.create_shortcut("Raccourci projets", &ROOT_ID, &projects);
    drive.create_shortcut("notes", &inbox, &notes);
    drive.create_shortcut(
        "Hors de Mon Drive",
        &ROOT_ID,
        &file_id("not-in-my-drive"),
    );
    let mounted = Mounted::new(drive);

    assert_eq!(
        mounted.ls(""),
        ["Inbox", "Projets", "Raccourci projets"]
    );
    assert_eq!(
        fs::read_link(mounted.path("Raccourci projets")).unwrap(),
        PathBuf::from("Projets")
    );
    assert_eq!(
        fs::read_link(mounted.path("Inbox/notes")).unwrap(),
        PathBuf::from("../Projets/notes.txt")
    );
    assert!(fs::symlink_metadata(mounted.path("Inbox/notes")).unwrap().is_symlink());
    // The kernel follows the links.
    assert_eq!(
        read(&mounted.path("Inbox/notes")),
        b"hello"
    );
    assert_eq!(
        mounted.ls("Raccourci projets"),
        ["notes.txt"]
    );
}

#[test]
#[ignore = "mounts a FUSE filesystem"]
fn stopping_frees_the_folder_even_with_files_open() {
    let drive = FakeDrive::default();
    drive.create_file(b"frames", "film.mkv", &ROOT_ID);
    let mut mounted = Mounted::new(drive);
    // A video player keeps the file open while the daemon stops.
    let open = fs::File::open(mounted.path("film.mkv")).unwrap();
    let session = mounted.session.take().unwrap();
    assert_eq!(
        unmount(session).unwrap(),
        Unmounted::Detached
    );
    assert!(
        !mounted_at(mounted.mount_point.as_path()),
        "free for the next mount at once"
    );
    drop(open);

    // Nothing open: a clean unmount.
    let mut unused = Mounted::new(FakeDrive::default());
    assert_eq!(
        unmount(unused.session.take().unwrap()).unwrap(),
        Unmounted::Clean
    );
    assert!(!mounted_at(
        unused.mount_point.as_path()
    ));
}

#[test]
#[ignore = "mounts a FUSE filesystem"]
fn the_file_manager_trash_is_the_drive_trash() {
    let drive = FakeDrive::default();
    let docs = drive.add_folder("Documents", &ROOT_ID);
    let first = drive.create_file(b"kept", "a.txt", &docs);
    let mounted = Mounted::writable(drive);
    assert_eq!(
        read(&mounted.path("Documents/a.txt")),
        b"kept"
    );

    // What GIO does on "Move to Trash" in a filesystem without a home trash.
    fs::create_dir_all(mounted.path(".Trash-1000/files")).unwrap();
    fs::create_dir_all(mounted.path(".Trash-1000/info")).unwrap();
    fs::rename(
        mounted.path("Documents/a.txt"),
        mounted.path(".Trash-1000/files/a.txt"),
    )
    .unwrap();
    fs::write(
        mounted.path(".Trash-1000/info/a.txt.trashinfo"),
        b"[Trash Info]",
    )
    .unwrap();
    mounted.push();
    assert!(
        mounted.drive.item(&first).unwrap().trashed,
        "in the Drive trash"
    );
    assert_eq!(
        mounted.drive.children(&ROOT_ID).len(),
        1,
        "no trash folder on Drive"
    );
    assert_eq!(
        read(&mounted.path(".Trash-1000/files/a.txt")),
        b"kept"
    );

    // Restoring from the desktop trash is refused like a move to another disk.
    let restore = fs::rename(
        mounted.path(".Trash-1000/files/a.txt"),
        mounted.path("Documents/a.txt"),
    );
    assert_eq!(
        restore.unwrap_err().raw_os_error(),
        Some(libc_exdev())
    );
    // Restored from the Drive trash (the window, drive.google.com): back in its folder, gone
    // from the desktop trash with its note.
    mounted.drive.untrash(&first);
    mounted.sync();
    assert_eq!(
        read(&mounted.path("Documents/a.txt")),
        b"kept"
    );
    assert_eq!(
        mounted.ls(".Trash-1000/files"),
        Vec::<String>::new()
    );
    assert_eq!(
        mounted.ls(".Trash-1000/info"),
        Vec::<String>::new()
    );
    // Emptying it, or deleting the folder, stays local.
    fs::remove_dir_all(mounted.path(".Trash-1000")).unwrap();
    mounted.push();
    assert_eq!(mounted.ls(""), ["Documents"]);
}

#[test]
#[ignore = "mounts a FUSE filesystem"]
fn the_last_use_follows_the_files_and_the_changes() {
    let drive = FakeDrive::default();
    drive.create_file(b"hello", "notes.txt", &ROOT_ID);
    let mounted = Mounted::writable(drive);
    let mut last_use = mounted.invalidator.uses();
    let mut used = |what: &str| {
        // The release of a file comes after its close.
        let use_seen = mounted
            .runtime
            .block_on(async { return time::timeout(USE_WAIT, last_use.changed()).await });
        assert!(use_seen.is_ok(), "{what}");
    };

    assert_eq!(mounted.ls(""), ["notes.txt"]);
    used("list");
    let open = fs::File::open(mounted.path("notes.txt")).unwrap();
    used("open");
    drop(open);
    used("close");
    fs::create_dir_all(mounted.path("new")).unwrap();
    used("create a folder");
    fs::rename(mounted.path("new"), mounted.path("old")).unwrap();
    used("rename");
}

#[test]
#[ignore = "mounts a FUSE filesystem"]
fn the_mount_is_read_only() {
    let drive = FakeDrive::default();
    drive.create_file(b"v1", "a.txt", &ROOT_ID);
    let mounted = Mounted::new(drive);
    let erofs = |error: io::Error| return error.raw_os_error() == Some(30);
    assert!(fs::File::create(mounted.path("new.txt")).map_err(erofs).unwrap_err());
    assert!(
        fs::OpenOptions::new()
            .append(true)
            .open(mounted.path("a.txt"))
            .map_err(erofs)
            .unwrap_err()
    );
    assert!(fs::remove_file(mounted.path("a.txt")).map_err(erofs).unwrap_err());
}

#[test]
#[ignore = "mounts a FUSE filesystem"]
fn truncation_touch_and_errors() {
    let drive = FakeDrive::default();
    let docs = drive.add_folder("Documents", &ROOT_ID);
    let file = drive.create_file(b"0123456789", "data.bin", &docs);
    drive.create_google_doc("Plan", &docs);
    let mounted = Mounted::writable(drive);

    fs::OpenOptions::new()
        .write(true)
        .open(mounted.path("Documents/data.bin"))
        .unwrap()
        .set_len(4)
        .unwrap();
    assert_eq!(
        read(&mounted.path("Documents/data.bin")),
        b"0123"
    );
    fs::write(mounted.path("Documents/data.bin"), b"").unwrap();
    assert_eq!(
        fs::metadata(mounted.path("Documents/data.bin")).unwrap().len(),
        0
    );
    mounted.push();
    assert_eq!(
        mounted.drive.content(&file).unwrap(),
        b""
    );

    // Google Docs link files are generated: not editable.
    let err = fs::OpenOptions::new()
        .write(true)
        .open(mounted.path("Documents/Plan.gdoc"))
        .unwrap_err();
    assert_eq!(err.kind(), ErrorKind::PermissionDenied);
    // No symlinks or hard links on Drive.
    assert!(symlink("x", mounted.path("Documents/link")).is_err());
    // Directories must be empty to be removed, names must be free.
    fs::write(mounted.path("Documents/x"), b"x").unwrap();
    assert_eq!(
        fs::remove_dir(mounted.path("Documents")).unwrap_err().raw_os_error(),
        Some(39_i32) // ENOTEMPTY
    );
    assert_eq!(
        DirBuilder::new()
            .create(mounted.path("Documents/x"))
            .unwrap_err()
            .kind(),
        ErrorKind::AlreadyExists
    );
}

/// The kernel tells the close of a file after `close` returns.
fn wait_closes(
    count: usize,
    mounted: &Mounted,
) {
    let start = Instant::now();
    while mounted.hooks.closes.load(Ordering::SeqCst) < count {
        assert!(
            start.elapsed() < USE_WAIT,
            "no close in time"
        );
        thread::yield_now();
    }
}
