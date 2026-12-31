//! The whole Drive as a tree, with a "Keep on this device" box for each item. The rows read their
//! state from extended attributes off the main loop: a busy daemon is slow.

use std::cell::Cell;
use std::cell::RefCell;
use std::cmp::Ordering;
use std::collections::HashSet;
use std::mem;
use std::rc::Rc;
use std::rc::Weak;
use std::slice;

use adw::prelude::*;
use gtk::gio;
use gtk::glib;
use gtk::pango;
use lokaldrive_exit::OrNone as _;
use lokaldrive_paths::MountPoint;
use lokaldrive_paths::SyncedPath;

use crate::availability::Availability;
use crate::availability::tr;
use crate::daemon::Daemon;
use crate::daemon::Event;
use crate::toast;

const ATTRIBUTES: &str = "standard::name,standard::display-name,standard::symbolic-icon,\
                          standard::type,standard::size,standard::is-hidden";

/// Reads the rows again when the daemon signals a change of their file. The window gives it
/// the events of its one subscription.
#[derive(Default)]
pub(crate) struct Follower {
    /// A new daemon mounts after it takes its name: its first status says that it is ready.
    restarted: bool,
    rows: Weak<Refresher>,
}

impl Follower {
    pub(crate) fn follow(
        &mut self,
        event: &Event,
    ) {
        let rows = match self.rows.upgrade() {
            None => return,
            Some(rows) => rows,
        };
        match self.wanted(event) {
            None => {}
            Some(wanted) => {
                rows.request(wanted);
            }
        }
    }

    /// The rows that `event` makes read again.
    fn wanted(
        &mut self,
        event: &Event,
    ) -> Option<Wanted> {
        match event {
            Event::Failed => return None,
            // The folder is gone: each state too.
            Event::Running(false) => return Some(Wanted::All),
            Event::Running(true) => {
                self.restarted = true;
                return None;
            }
            Event::States(paths) => {
                return Some(Wanted::Paths(
                    paths.iter().cloned().collect(),
                ));
            }
            Event::Status(_) => return mem::take(&mut self.restarted).then_some(Wanted::All),
        }
    }
}

/// The tree, and what reads its rows again after the events of the daemon.
pub(crate) struct TreeView {
    pub follower: Follower,
    pub widget: gtk::Widget,
}

/// The rows to read.
#[derive(Debug, PartialEq, Eq)]
enum Wanted {
    /// After a start or a stop of the daemon: each state can be different.
    All,
    Paths(HashSet<SyncedPath>),
}

impl Wanted {
    fn add(
        &mut self,
        other: Self,
    ) {
        match (self, other) {
            (Self::All, _) => {}
            (wanted, Self::All) => *wanted = Self::All,
            (Self::Paths(paths), Self::Paths(more)) => paths.extend(more),
        }
    }

    fn contains(
        &self,
        path: &SyncedPath,
    ) -> bool {
        match self {
            Self::All => return true,
            Self::Paths(paths) => return paths.contains(path),
        }
    }
}

impl Default for Wanted {
    fn default() -> Self {
        return Self::Paths(HashSet::new());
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
        return false;
    }

    /// Whether to start a batch now.
    fn request(&self) -> bool {
        if self.running.get() {
            self.again.set(true);
            return false;
        }
        self.running.set(true);
        return true;
    }
}

/// An entry of a folder.
#[derive(Debug, PartialEq, Eq)]
struct Entry<'name> {
    is_folder: bool,
    name: &'name str,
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
    fn add(
        &self,
        row: &Rc<Row>,
    ) {
        self.rows.borrow_mut().push(Rc::downgrade(row));
    }

    async fn read_batch(&self) {
        self.rows.borrow_mut().retain(|row| return row.strong_count() > 0);
        let wanted = self.wanted.take();
        let wanted_rows: Vec<WantedRow> = self
            .rows
            .borrow()
            .iter()
            .filter_map(Weak::upgrade)
            .filter_map(|row| {
                let path = row.path.borrow().clone().or_none()?;
                return wanted.contains(&path).then_some(WantedRow { path, row });
            })
            .collect();
        let paths: Vec<SyncedPath> = wanted_rows
            .iter()
            .map(|wanted_row| return wanted_row.path.clone())
            .collect();
        let read = gio::spawn_blocking(move || {
            return paths
                .into_iter()
                .map(|path| return Availability::read(&path))
                .collect::<Vec<_>>();
        });
        let states = match read.await {
            Err(_) => return,
            Ok(states) => states,
        };
        for (WantedRow { path, row }, state) in wanted_rows.iter().zip(states) {
            row.show_availability(state, path);
        }
        return;
    }

    fn request(
        self: &Rc<Self>,
        wanted: Wanted,
    ) {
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
    path: RefCell<Option<SyncedPath>>,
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
            .and_then(|item| return item.item())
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
                .unwrap_or_else(|| return gio::ThemedIcon::new("text-x-generic-symbolic").upcast()),
        );
        self.folder.set(info.file_type() == gio::FileType::Directory);
        self.size.set(u64::try_from(info.size()).unwrap_or(0));
        let path = file_of(&info).and_then(|file| return file.path()).map(SyncedPath::new);
        if *self.path.borrow() == path {
            return; // the same item: keep its state until the next read
        }
        self.path.replace(path);
        self.show_state(None);
    }

    /// The user flipped the box: the daemon applies it.
    fn flip(
        &self,
        daemon: &Daemon,
        rows: &Rc<Refresher>,
        toasts: &adw::ToastOverlay,
    ) {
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
                // When it works, the daemon signals the new states, also of the children.
                match daemon.set_kept(kept, slice::from_ref(&path)).await {
                    Err(error) => {
                        toast::show(&error.to_string(), &toasts);
                        rows.request(Wanted::Paths(HashSet::from([path])));
                    }
                    Ok(()) => {}
                }
            }
        ));
    }

    /// "Loading…" while the folder is expanded and its listing not done.
    fn follow_listing(
        &self,
        tree_row: &gtk::TreeListRow,
    ) {
        let mut watch = self.watch.borrow_mut();
        let watch = match watch.as_mut() {
            None => return,
            Some(watch) => watch,
        };
        match watch.loading.take() {
            None => {}
            Some(loading) => {
                loading.unbind();
            }
        }
        self.loading.set_visible(false);
        if !tree_row.is_expanded() {
            return;
        }
        let list = match listing(tree_row) {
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
        rows: &Rc<Refresher>,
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
                match weak.upgrade() {
                    Some(this) if !this.updating.get() => {
                        this.flip(&daemon, &rows, &toasts);
                    }
                    None | Some(_) => {}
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
                match row.path.borrow().clone() {
                    None => {}
                    Some(path) => {
                        rows.request(Wanted::Paths(HashSet::from([path])));
                    }
                }
            }
        ));
        return row;
    }

    /// The state read for `path`, unless the row shows another item by now.
    fn show_availability(
        &self,
        availability: Option<Availability>,
        path: &SyncedPath,
    ) {
        if self.path.borrow().as_ref() != Some(path) {
            return;
        }
        self.show_state(availability);
    }

    fn show_state(
        &self,
        availability: Option<Availability>,
    ) {
        self.detail.set_label(&detail(
            availability,
            self.folder.get(),
            self.size.get(),
        ));
        self.updating.set(true);
        self.keep.set_sensitive(availability.is_some());
        self.keep.set_active(availability.is_some_and(Availability::kept));
        self.updating.set(false);
    }

    fn unwatch(&self) {
        self.loading.set_visible(false);
        let watch = match self.watch.take() {
            None => return,
            Some(watch) => watch,
        };
        watch.tree_row.disconnect(watch.expanded);
        match watch.loading {
            None => {}
            Some(loading) => {
                loading.unbind();
            }
        }
    }

    /// Follows `tree_row` being expanded, to show while its listing loads.
    fn watch(
        self: &Rc<Self>,
        tree_row: &gtk::TreeListRow,
    ) {
        if self
            .watch
            .borrow()
            .as_ref()
            .is_some_and(|watch| return &watch.tree_row == tree_row)
        {
            return;
        }
        self.unwatch();
        let weak = Rc::downgrade(self);
        let expanded = tree_row.connect_expanded_notify(move |tree_row| match weak.upgrade() {
            None => {}
            Some(row) => {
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

/// A row to read, and the path of its item.
struct WantedRow {
    path: SyncedPath,
    row: Rc<Row>,
}

/// What a row follows of its folder: being expanded, and its listing still loading.
struct Watch {
    expanded: glib::SignalHandlerId,
    loading: Option<glib::Binding>,
    tree_row: gtk::TreeListRow,
}

/// The tree of the folder mounted at `mount`.
pub(crate) fn view(
    daemon: &Daemon,
    mount: &MountPoint,
    toasts: &adw::ToastOverlay,
) -> TreeView {
    let tree = gtk::TreeListModel::new(
        directory(&gio::File::for_path(mount.as_path())),
        false,
        false,
        |item| {
            let info = item.downcast_ref::<gio::FileInfo>().or_none()?;
            if info.file_type() != gio::FileType::Directory {
                return None;
            }
            return file_of(info).map(|file| return directory(&file));
        },
    );

    let rows: Rc<Refresher> = Rc::default();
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
    let widget = gtk::ScrolledWindow::builder()
        .child(&list)
        .vexpand(true)
        .build()
        .upcast();
    let follower = Follower {
        restarted: false,
        rows: Rc::downgrade(&rows),
    };
    return TreeView { follower, widget };
}

/// Folders first, then names in a case-insensitive order.
fn compare(
    left: &Entry<'_>,
    right: &Entry<'_>,
) -> Ordering {
    return right
        .is_folder
        .cmp(&left.is_folder)
        .then_with(|| {
            return left.name.to_lowercase().cmp(&right.name.to_lowercase());
        })
        .then_with(|| return left.name.cmp(right.name));
}

/// "12 MB · On this device", or only the state for a folder; nothing while unknown.
fn detail(
    availability: Option<Availability>,
    folder: bool,
    size: u64,
) -> String {
    let availability = match availability {
        None => return String::new(),
        Some(availability) => availability,
    };
    if folder {
        return availability.label().to_owned();
    }
    return format!(
        "{} · {}",
        glib::format_size(size),
        availability.label()
    );
}

/// A folder's content, folders first, then by name.
fn directory(file: &gio::File) -> gio::ListModel {
    let list = gtk::DirectoryList::new(Some(ATTRIBUTES), Some(file));
    list.set_monitored(false);
    let sorter = gtk::CustomSorter::new(|left, right| {
        let (left, right) = match (
            left.downcast_ref::<gio::FileInfo>(),
            right.downcast_ref::<gio::FileInfo>(),
        ) {
            (Some(left), Some(right)) => (left, right),
            _ => return gtk::Ordering::Equal,
        };
        return compare(
            &Entry {
                is_folder: left.file_type() == gio::FileType::Directory,
                name: &left.display_name(),
            },
            &Entry {
                is_folder: right.file_type() == gio::FileType::Directory,
                name: &right.display_name(),
            },
        )
        .into();
    });
    // Like the file manager: no hidden items (such as the desktop trash, `.Trash-1000`).
    let visible = gtk::CustomFilter::new(|item| {
        return item
            .downcast_ref::<gio::FileInfo>()
            .is_some_and(|info| return !info.is_hidden());
    });
    let shown = gtk::FilterListModel::new(Some(list), Some(visible));
    return gtk::SortListModel::new(Some(shown), Some(sorter)).upcast();
}

/// The file behind a `DirectoryList` entry.
fn file_of(info: &gio::FileInfo) -> Option<gio::File> {
    return info.attribute_object("standard::file").and_downcast::<gio::File>();
}

/// The listing behind an expanded folder (see `directory`).
fn listing(tree_row: &gtk::TreeListRow) -> Option<gtk::DirectoryList> {
    return tree_row
        .children()
        .and_downcast::<gtk::SortListModel>()
        .and_then(|sorted| return sorted.model())
        .and_downcast::<gtk::FilterListModel>()
        .and_then(|shown| return shown.model())
        .and_downcast::<gtk::DirectoryList>();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_daemon_makes_all_rows_read_again_once_it_is_ready() {
        let mut follower = Follower::default();
        let status = || return Event::Status(Box::default());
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
        assert_eq!(
            follower.wanted(&status()),
            Some(Wanted::All)
        );
        assert_eq!(
            follower.wanted(&status()),
            None,
            "only the first status"
        );
        assert_eq!(
            follower.wanted(&Event::Running(false)),
            Some(Wanted::All)
        );
        let path = SyncedPath::new("/home/u/Drive/a.txt");
        assert_eq!(
            follower.wanted(&Event::States(vec![path.clone()])),
            Some(Wanted::Paths(HashSet::from([path])))
        );
    }

    #[test]
    fn a_signal_reads_its_files_again_and_a_restart_reads_all() {
        let path = |name: &str| return SyncedPath::new(format!("/home/u/Drive/{name}"));
        let mut wanted = Wanted::default();
        assert!(
            !wanted.contains(&path("a.txt")),
            "nothing until a change"
        );
        wanted.add(Wanted::Paths(HashSet::from([path(
            "a.txt",
        )])));
        wanted.add(Wanted::Paths(HashSet::from([path(
            "b.txt",
        )])));
        assert!(wanted.contains(&path("a.txt")) && wanted.contains(&path("b.txt")));
        assert!(!wanted.contains(&path("c.txt")));
        wanted.add(Wanted::All);
        wanted.add(Wanted::Paths(HashSet::from([path(
            "a.txt",
        )])));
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
        assert_eq!(
            detail(Some(state), true, 4096),
            state.label()
        );
        assert_eq!(
            detail(Some(state), false, 12_000_000),
            format!("12.0\u{a0}MB · {}", state.label())
        );
    }

    const fn file(name: &str) -> Entry<'_> {
        return Entry { is_folder: false, name };
    }

    const fn folder(name: &str) -> Entry<'_> {
        return Entry { is_folder: true, name };
    }

    #[test]
    fn folders_come_first_then_names_ignoring_case() {
        let mut items = vec![
            file("b.txt"),
            folder("Photos"),
            file("A.txt"),
            folder("archives"),
            file("a.txt"),
        ];
        items.sort_by(|left, right| return compare(left, right));
        assert_eq!(
            items,
            [
                folder("archives"),
                folder("Photos"),
                file("A.txt"),
                file("a.txt"),
                file("b.txt"),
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
        assert!(
            batches.done(),
            "one more for the requests meanwhile"
        );
        assert!(!batches.done(), "then it stops");
        assert!(batches.request(), "idle again: starts");
        assert!(!batches.done());
    }
}
