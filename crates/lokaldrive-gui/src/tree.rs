//! The whole Drive as a tree, with a "Keep on this device" box for each item.
//! Rows read their state from extended attributes off the main loop: a busy daemon is slow.
//! They read it again when the daemon signals a change of their file.

use std::cell::{Cell, RefCell};
use std::cmp::Ordering;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};

use adw::prelude::*;
use gtk::{gio, glib, pango};

use crate::availability::{Availability, tr};
use crate::daemon::{Daemon, Event};

const ATTRIBUTES: &str = "standard::name,standard::display-name,standard::symbolic-icon,\
                          standard::type,standard::size,standard::is-hidden";

type Rows = Rc<Refresher>;

/// Reads the rows again when the daemon signals a change of their file. The window gives it
/// the events of its one subscription.
#[derive(Default)]
pub struct Follower {
    /// A new daemon mounts after it takes its name: its first status says that it is ready.
    restarted: bool,
    rows: Weak<Refresher>,
}

impl Follower {
    pub fn follow(&mut self, event: &Event) {
        let rows = match self.rows.upgrade() {
            None => return,
            Some(rows) => rows,
        };
        if let Some(wanted) = self.wanted(event) {
            rows.request(wanted);
        }
    }

    /// The rows that `event` makes read again.
    fn wanted(&mut self, event: &Event) -> Option<Wanted> {
        match event {
            Event::Failed => None,
            // The folder is gone: each state too.
            Event::Running(false) => Some(Wanted::All),
            Event::Running(true) => {
                self.restarted = true;
                None
            }
            Event::States(paths) => Some(Wanted::Paths(paths.iter().cloned().collect())),
            Event::Status(_) => std::mem::take(&mut self.restarted).then_some(Wanted::All),
        }
    }
}

/// One batch at a time: requests during a batch ask for one more batch, however many came.
/// So a slow daemon does not get a pile of reads.
#[derive(Default)]
struct Batches {
    again: Cell<bool>,
    running: Cell<bool>,
}

impl Batches {
    /// A batch ended: whether to run another one at once.
    fn done(&self) -> bool {
        if self.again.replace(false) {
            return true;
        }
        self.running.set(false);
        false
    }

    /// Whether to start a batch now.
    fn request(&self) -> bool {
        if self.running.get() {
            self.again.set(true);
            return false;
        }
        self.running.set(true);
        true
    }
}

/// Reads the state of the rows on screen in batches, on a worker thread.
#[derive(Default)]
struct Refresher {
    batches: Batches,
    rows: RefCell<Vec<Weak<Row>>>,
    /// The rows that the next batch reads.
    wanted: RefCell<Wanted>,
}

impl Refresher {
    fn add(&self, row: &Rc<Row>) {
        self.rows.borrow_mut().push(Rc::downgrade(row));
    }

    async fn read_batch(&self) {
        self.rows.borrow_mut().retain(|row| row.strong_count() > 0);
        let wanted = self.wanted.take();
        let targets: Vec<(Rc<Row>, PathBuf)> = self
            .rows
            .borrow()
            .iter()
            .filter_map(Weak::upgrade)
            .filter_map(|row| {
                let path = row.path.borrow().clone()?;
                wanted.contains(&path).then_some((row, path))
            })
            .collect();
        let paths: Vec<PathBuf> = targets.iter().map(|(_, path)| path.clone()).collect();
        let read = gio::spawn_blocking(move || {
            paths
                .iter()
                .map(|path| Availability::read(path))
                .collect::<Vec<_>>()
        });
        let states = match read.await {
            Err(_) => return,
            Ok(states) => states,
        };
        for ((row, path), state) in targets.iter().zip(states) {
            row.show_availability(state, path);
        }
    }

    fn request(self: &Rc<Self>, wanted: Wanted) {
        self.wanted.borrow_mut().add(wanted);
        if self.batches.request() {
            glib::spawn_future_local(Rc::clone(self).run());
        }
    }

    async fn run(self: Rc<Self>) {
        loop {
            self.read_batch().await;
            if !self.batches.done() {
                return;
            }
        }
    }
}

/// The widgets of one row, reused by GTK for whichever item scrolls into view.
struct Row {
    detail: gtk::Label,
    expander: gtk::TreeExpander,
    folder: Cell<bool>,
    icon: gtk::Image,
    keep: gtk::CheckButton,
    list_item: glib::WeakRef<gtk::ListItem>,
    /// "Loading…" under an expanded folder whose listing waits for the daemon.
    loading: gtk::Box,
    name: gtk::Label,
    /// The item shown; its state arrives later, from a worker thread.
    path: RefCell<Option<PathBuf>>,
    size: Cell<u64>,
    /// Set while the box is changed by code rather than by the user.
    updating: Cell<bool>,
    watch: RefCell<Option<Watch>>,
}

impl Row {
    /// Shows the item now bound to this row: its name and icon at once, its state once read.
    fn bind(self: &Rc<Self>) {
        let tree_row = match self
            .list_item
            .upgrade()
            .and_then(|item| item.item())
            .and_downcast::<gtk::TreeListRow>()
        {
            None => {
                self.path.replace(None);
                self.unwatch();
                return;
            }
            Some(tree_row) => tree_row,
        };
        if self.expander.list_row().as_ref() != Some(&tree_row) {
            self.expander.set_list_row(Some(&tree_row));
        }
        self.watch(&tree_row);
        let info = match tree_row.item().and_downcast::<gio::FileInfo>() {
            None => return,
            Some(info) => info,
        };
        self.name.set_label(&info.display_name());
        self.icon.set_from_gicon(
            &info
                .symbolic_icon()
                .unwrap_or_else(|| gio::ThemedIcon::new("text-x-generic-symbolic").upcast()),
        );
        self.folder
            .set(info.file_type() == gio::FileType::Directory);
        self.size.set(u64::try_from(info.size()).unwrap_or(0));
        let path = file_of(&info).and_then(|f| f.path());
        if *self.path.borrow() == path {
            return; // the same item: keep its state until the next read
        }
        self.path.replace(path);
        self.show_state(None);
    }

    /// The user flipped the box: the daemon applies it.
    fn flip(&self, daemon: &Daemon, rows: &Rows, toasts: &adw::ToastOverlay) {
        let path = match self.path.borrow().clone() {
            None => return,
            Some(path) => path,
        };
        let kept = self.keep.is_active();
        glib::spawn_future_local(glib::clone!(
            #[strong]
            daemon,
            #[weak]
            toasts,
            #[strong]
            rows,
            async move {
                let target = path.to_string_lossy().into_owned();
                // When it works, the daemon signals the new states, also of the children.
                if let Err(e) = daemon.set_kept(kept, vec![target]).await {
                    toasts.add_toast(adw::Toast::new(&e));
                    rows.request(Wanted::Paths(HashSet::from([path])));
                }
            }
        ));
    }

    /// "Loading…" while the folder is expanded and its listing not done.
    fn follow_listing(&self, tree_row: &gtk::TreeListRow) {
        let mut watch = self.watch.borrow_mut();
        let watch = match watch.as_mut() {
            None => return,
            Some(watch) => watch,
        };
        if let Some(loading) = watch.loading.take() {
            loading.unbind();
        }
        self.loading.set_visible(false);
        let list = match tree_row.is_expanded().then(|| listing(tree_row)).flatten() {
            None => return,
            Some(list) => list,
        };
        watch.loading = Some(
            list.bind_property("loading", &self.loading, "visible")
                .sync_create()
                .build(),
        );
    }

    fn new(
        daemon: &Daemon,
        list_item: &gtk::ListItem,
        rows: &Rows,
        toasts: &adw::ToastOverlay,
    ) -> Rc<Self> {
        let icon = gtk::Image::new();
        let name = gtk::Label::builder()
            .xalign(0.0)
            .hexpand(true)
            .ellipsize(pango::EllipsizeMode::Middle)
            .build();
        let detail = gtk::Label::builder()
            .xalign(1.0)
            .css_classes(["dim-label", "caption"])
            .build();
        let loading = gtk::Box::builder()
            .spacing(6)
            .visible(false)
            .tooltip_text(tr(
                "The folder's content waits for Lokal Drive",
                "Le contenu du dossier attend Lokal Drive",
            ))
            .build();
        loading.append(&gtk::Spinner::builder().spinning(true).build());
        loading.append(
            &gtk::Label::builder()
                .label(tr("Loading…", "Chargement…"))
                .css_classes(["dim-label", "caption"])
                .build(),
        );
        let keep = gtk::CheckButton::builder()
            .tooltip_text(tr(
                "Always keep on this device",
                "Toujours garder sur cet appareil",
            ))
            .build();
        let content = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        content.append(&icon);
        content.append(&name);
        content.append(&loading);
        content.append(&detail);
        content.append(&keep);
        let expander = gtk::TreeExpander::builder().child(&content).build();
        list_item.set_child(Some(&expander));
        list_item.set_activatable(false);

        let row = Rc::new(Self {
            detail,
            expander,
            folder: Cell::new(false),
            icon,
            keep,
            list_item: list_item.downgrade(),
            loading,
            name,
            path: RefCell::default(),
            size: Cell::new(0),
            updating: Cell::new(false),
            watch: RefCell::default(),
        });
        let weak = Rc::downgrade(&row);
        row.keep.connect_toggled(glib::clone!(
            #[strong]
            daemon,
            #[weak]
            toasts,
            #[strong]
            rows,
            #[strong]
            weak,
            move |_| {
                if let Some(row) = weak.upgrade()
                    && !row.updating.get()
                {
                    row.flip(&daemon, &rows, &toasts);
                }
            }
        ));
        list_item.connect_item_notify(glib::clone!(
            #[strong]
            row,
            #[strong]
            rows,
            move |_| {
                row.bind();
                if let Some(path) = row.path.borrow().clone() {
                    rows.request(Wanted::Paths(HashSet::from([path])));
                }
            }
        ));
        row
    }

    /// The state read for `path`, unless the row shows another item by now.
    fn show_availability(&self, availability: Option<Availability>, path: &Path) {
        if self.path.borrow().as_deref() != Some(path) {
            return;
        }
        self.show_state(availability);
    }

    fn show_state(&self, availability: Option<Availability>) {
        self.detail
            .set_label(&detail(availability, self.folder.get(), self.size.get()));
        self.updating.set(true);
        self.keep.set_sensitive(availability.is_some());
        self.keep
            .set_active(availability.is_some_and(Availability::kept));
        self.updating.set(false);
    }

    fn unwatch(&self) {
        self.loading.set_visible(false);
        let watch = match self.watch.take() {
            None => return,
            Some(watch) => watch,
        };
        watch.tree_row.disconnect(watch.expanded);
        if let Some(loading) = watch.loading {
            loading.unbind();
        }
    }

    /// Follows `tree_row` being expanded, to show while its listing loads.
    fn watch(self: &Rc<Self>, tree_row: &gtk::TreeListRow) {
        if self
            .watch
            .borrow()
            .as_ref()
            .is_some_and(|watch| &watch.tree_row == tree_row)
        {
            return;
        }
        self.unwatch();
        let weak = Rc::downgrade(self);
        let expanded = tree_row.connect_expanded_notify(move |tree_row| {
            if let Some(row) = weak.upgrade() {
                row.follow_listing(tree_row);
            }
        });
        self.watch.replace(Some(Watch {
            expanded,
            loading: None,
            tree_row: tree_row.clone(),
        }));
        self.follow_listing(tree_row);
    }
}

/// The rows to read.
#[derive(Debug, PartialEq, Eq)]
enum Wanted {
    /// After a start or a stop of the daemon: each state can be different.
    All,
    Paths(HashSet<PathBuf>),
}

impl Wanted {
    fn add(&mut self, other: Self) {
        match (self, other) {
            (Self::All, _) => {}
            (wanted, Self::All) => *wanted = Self::All,
            (Self::Paths(paths), Self::Paths(more)) => paths.extend(more),
        }
    }

    fn contains(&self, path: &Path) -> bool {
        match self {
            Self::All => true,
            Self::Paths(paths) => paths.contains(path),
        }
    }
}

impl Default for Wanted {
    fn default() -> Self {
        Self::Paths(HashSet::new())
    }
}

/// What a row follows of its folder: being expanded, and its listing still loading.
struct Watch {
    expanded: glib::SignalHandlerId,
    loading: Option<glib::Binding>,
    tree_row: gtk::TreeListRow,
}

/// Builds the tree of the folder mounted at `mount`.
/// The tree, and what reads its rows again after the events of the daemon.
pub fn view(daemon: &Daemon, mount: &Path, toasts: &adw::ToastOverlay) -> (gtk::Widget, Follower) {
    let tree = gtk::TreeListModel::new(
        directory(&gio::File::for_path(mount)),
        false,
        false,
        |item| {
            let info = item.downcast_ref::<gio::FileInfo>()?;
            (info.file_type() == gio::FileType::Directory)
                .then(|| file_of(info))
                .flatten()
                .map(|file| directory(&file))
        },
    );

    let rows: Rows = Rc::default();
    let factory = gtk::SignalListItemFactory::new();
    factory.connect_setup(glib::clone!(
        #[strong]
        rows,
        #[strong]
        daemon,
        #[weak]
        toasts,
        move |_, object| {
            let list_item = match object.downcast_ref::<gtk::ListItem>() {
                None => return,
                Some(list_item) => list_item,
            };
            let row = Row::new(&daemon, list_item, &rows, &toasts);
            rows.add(&row);
        }
    ));

    let list = gtk::ListView::builder()
        .model(&gtk::NoSelection::new(Some(tree)))
        .factory(&factory)
        .css_classes(["navigation-sidebar"])
        .build();
    let view = gtk::ScrolledWindow::builder()
        .child(&list)
        .vexpand(true)
        .build()
        .upcast();
    let follower = Follower {
        restarted: false,
        rows: Rc::downgrade(&rows),
    };
    (view, follower)
}

/// Folders first, then names in a case-insensitive order.
fn compare(a: (bool, &str), b: (bool, &str)) -> Ordering {
    b.0.cmp(&a.0)
        .then_with(|| a.1.to_lowercase().cmp(&b.1.to_lowercase()))
        .then_with(|| a.1.cmp(b.1))
}

/// "12 MB · On this device", or only the state for a folder; nothing while unknown.
fn detail(availability: Option<Availability>, folder: bool, size: u64) -> String {
    let availability = match availability {
        None => return String::new(),
        Some(availability) => availability,
    };
    if folder {
        return availability.label().to_owned();
    }
    format!("{} · {}", glib::format_size(size), availability.label())
}

/// A folder's content, folders first, then by name.
fn directory(file: &gio::File) -> gio::ListModel {
    let list = gtk::DirectoryList::new(Some(ATTRIBUTES), Some(file));
    list.set_monitored(false);
    let sorter = gtk::CustomSorter::new(|a, b| {
        let (a, b) = match (
            a.downcast_ref::<gio::FileInfo>(),
            b.downcast_ref::<gio::FileInfo>(),
        ) {
            (Some(a), Some(b)) => (a, b),
            _ => return gtk::Ordering::Equal,
        };
        compare(
            (a.file_type() == gio::FileType::Directory, &a.display_name()),
            (b.file_type() == gio::FileType::Directory, &b.display_name()),
        )
        .into()
    });
    // Like the file manager: no hidden items (such as the desktop trash, `.Trash-1000`).
    let visible = gtk::CustomFilter::new(|item| {
        item.downcast_ref::<gio::FileInfo>()
            .is_some_and(|info| !info.is_hidden())
    });
    let shown = gtk::FilterListModel::new(Some(list), Some(visible));
    gtk::SortListModel::new(Some(shown), Some(sorter)).upcast()
}

/// The file behind a `DirectoryList` entry.
fn file_of(info: &gio::FileInfo) -> Option<gio::File> {
    info.attribute_object("standard::file")?
        .downcast::<gio::File>()
        .ok()
}

/// The listing behind an expanded folder (see `directory`).
fn listing(tree_row: &gtk::TreeListRow) -> Option<gtk::DirectoryList> {
    tree_row
        .children()?
        .downcast::<gtk::SortListModel>()
        .ok()?
        .model()?
        .downcast::<gtk::FilterListModel>()
        .ok()?
        .model()?
        .downcast::<gtk::DirectoryList>()
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_daemon_makes_all_rows_read_again_once_it_is_ready() {
        let mut follower = Follower::default();
        let status = || Event::Status(Box::default());
        assert_eq!(
            follower.wanted(&status()),
            None,
            "a status alone changes no row"
        );
        assert_eq!(
            follower.wanted(&Event::Running(true)),
            None,
            "not mounted yet"
        );
        assert_eq!(follower.wanted(&status()), Some(Wanted::All));
        assert_eq!(follower.wanted(&status()), None, "only the first status");
        assert_eq!(follower.wanted(&Event::Running(false)), Some(Wanted::All));
        let path = PathBuf::from("/home/u/Drive/a.txt");
        assert_eq!(
            follower.wanted(&Event::States(vec![path.clone()])),
            Some(Wanted::Paths(HashSet::from([path])))
        );
    }

    #[test]
    fn a_signal_reads_its_files_again_and_a_restart_reads_all() {
        let path = |name: &str| PathBuf::from(format!("/home/u/Drive/{name}"));
        let mut wanted = Wanted::default();
        assert!(!wanted.contains(&path("a.txt")), "nothing until a change");
        wanted.add(Wanted::Paths(HashSet::from([path("a.txt")])));
        wanted.add(Wanted::Paths(HashSet::from([path("b.txt")])));
        assert!(wanted.contains(&path("a.txt")) && wanted.contains(&path("b.txt")));
        assert!(!wanted.contains(&path("c.txt")));
        wanted.add(Wanted::All);
        wanted.add(Wanted::Paths(HashSet::from([path("a.txt")])));
        assert_eq!(wanted, Wanted::All);
        assert!(wanted.contains(&path("c.txt")));
    }

    #[test]
    fn detail_is_empty_until_the_state_is_read() {
        assert_eq!(detail(None, false, 12_000_000), "");
        assert_eq!(detail(None, true, 0), "");
    }

    #[test]
    fn detail_shows_the_size_of_files_only() {
        let state = Availability::Cached;
        assert_eq!(detail(Some(state), true, 4096), state.label());
        assert_eq!(
            detail(Some(state), false, 12_000_000),
            format!("12.0\u{a0}MB · {}", state.label())
        );
    }

    #[test]
    fn folders_come_first_then_names_ignoring_case() {
        let mut items = vec![
            (false, "b.txt"),
            (true, "Photos"),
            (false, "A.txt"),
            (true, "archives"),
            (false, "a.txt"),
        ];
        items.sort_by(|a, b| compare(*a, *b));
        assert_eq!(
            items,
            [
                (true, "archives"),
                (true, "Photos"),
                (false, "A.txt"),
                (false, "a.txt"),
                (false, "b.txt"),
            ]
        );
    }

    #[test]
    fn one_batch_at_a_time_and_one_more_for_requests_meanwhile() {
        let batches = Batches::default();
        assert!(batches.request(), "idle: starts");
        // A slow daemon: requests pile up during the batch, and make one more batch only.
        assert!(!batches.request());
        assert!(!batches.request());
        assert!(batches.done(), "one more for the requests meanwhile");
        assert!(!batches.done(), "then it stops");
        assert!(batches.request(), "idle again: starts");
        assert!(!batches.done());
    }
}
