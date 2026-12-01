//! The whole Drive as a tree, with a "Keep on this device" box per item.
//!
//! Folders are listed by GTK from the mount, lazily, when expanded. The state of each visible
//! row is read from the mount's extended attributes, and read again every few seconds so
//! downloads in progress show up.

use std::cell::{Cell, RefCell};
use std::cmp::Ordering;
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::time::Duration;

use adw::prelude::*;
use gtk::{gio, glib, pango};

use crate::availability::{Item, toggled, tr};
use crate::daemon::Daemon;

const ATTRIBUTES: &str = "standard::name,standard::display-name,standard::symbolic-icon,\
                          standard::type,standard::size,standard::is-hidden";
const REFRESH: Duration = Duration::from_secs(2);

/// Rows currently on screen, to refresh them together.
type Rows = Rc<RefCell<Vec<Weak<Row>>>>;

/// Builds the tree of the folder mounted at `mount`.
pub fn view(mount: &Path, daemon: &Daemon, toasts: &adw::ToastOverlay) -> gtk::Widget {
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
            let list_item = object.downcast_ref::<gtk::ListItem>().expect("a list item");
            let row = Row::new(list_item, &daemon, &toasts, &rows);
            rows.borrow_mut().push(Rc::downgrade(&row));
        }
    ));

    glib::timeout_add_local(
        REFRESH,
        glib::clone!(
            #[weak]
            toasts,
            #[upgrade_or]
            glib::ControlFlow::Break,
            move || {
                let _ = &toasts; // stops with the window
                refresh_all(&rows);
                glib::ControlFlow::Continue
            }
        ),
    );

    let list = gtk::ListView::builder()
        .model(&gtk::NoSelection::new(Some(tree)))
        .factory(&factory)
        .css_classes(["navigation-sidebar"])
        .build();
    gtk::ScrolledWindow::builder()
        .child(&list)
        .vexpand(true)
        .build()
        .upcast()
}

/// A folder's content, folders first, then by name.
fn directory(file: &gio::File) -> gio::ListModel {
    let list = gtk::DirectoryList::new(Some(ATTRIBUTES), Some(file));
    list.set_monitored(false);
    let sorter = gtk::CustomSorter::new(|a, b| {
        let (Some(a), Some(b)) = (
            a.downcast_ref::<gio::FileInfo>(),
            b.downcast_ref::<gio::FileInfo>(),
        ) else {
            return gtk::Ordering::Equal;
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

/// Folders first, then names in a case-insensitive order.
fn compare(a: (bool, &str), b: (bool, &str)) -> Ordering {
    b.0.cmp(&a.0)
        .then_with(|| a.1.to_lowercase().cmp(&b.1.to_lowercase()))
        .then_with(|| a.1.cmp(b.1))
}

/// The file behind a `DirectoryList` entry.
fn file_of(info: &gio::FileInfo) -> Option<gio::File> {
    info.attribute_object("standard::file")?
        .downcast::<gio::File>()
        .ok()
}

fn refresh_all(rows: &Rows) {
    rows.borrow_mut().retain(|row| row.strong_count() > 0);
    let visible: Vec<_> = rows.borrow().iter().filter_map(Weak::upgrade).collect();
    for row in visible {
        row.refresh();
    }
}

/// The widgets of one row, reused by GTK for whichever item scrolls into view.
struct Row {
    list_item: glib::WeakRef<gtk::ListItem>,
    expander: gtk::TreeExpander,
    icon: gtk::Image,
    name: gtk::Label,
    detail: gtk::Label,
    keep: gtk::CheckButton,
    /// Set while the box is changed by code rather than by the user.
    updating: Cell<bool>,
    path: RefCell<Option<PathBuf>>,
}

impl Row {
    fn new(
        list_item: &gtk::ListItem,
        daemon: &Daemon,
        toasts: &adw::ToastOverlay,
        rows: &Rows,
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
        let keep = gtk::CheckButton::builder()
            .tooltip_text(tr(
                "Always keep on this device",
                "Toujours garder sur cet appareil",
            ))
            .build();
        let content = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        content.append(&icon);
        content.append(&name);
        content.append(&detail);
        content.append(&keep);
        let expander = gtk::TreeExpander::builder().child(&content).build();
        list_item.set_child(Some(&expander));
        list_item.set_activatable(false);

        let row = Rc::new(Self {
            list_item: list_item.downgrade(),
            expander,
            icon,
            name,
            detail,
            keep,
            updating: Cell::new(false),
            path: RefCell::default(),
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
                    row.flip(&daemon, &toasts, &rows);
                }
            }
        ));
        list_item.connect_item_notify(glib::clone!(
            #[strong]
            row,
            move |_| row.refresh()
        ));
        row
    }

    /// Shows the item now bound to this row, with its current state.
    fn refresh(&self) {
        let Some(tree_row) = self
            .list_item
            .upgrade()
            .and_then(|item| item.item())
            .and_downcast::<gtk::TreeListRow>()
        else {
            self.path.replace(None);
            return;
        };
        if self.expander.list_row().as_ref() != Some(&tree_row) {
            self.expander.set_list_row(Some(&tree_row));
        }
        let Some(info) = tree_row.item().and_downcast::<gio::FileInfo>() else {
            return;
        };
        let path = file_of(&info).and_then(|f| f.path());
        self.name.set_label(&info.display_name());
        self.icon.set_from_gicon(
            &info
                .symbolic_icon()
                .unwrap_or_else(|| gio::ThemedIcon::new("text-x-generic-symbolic").upcast()),
        );
        let item = path.as_deref().and_then(Item::read);
        let folder = info.file_type() == gio::FileType::Directory;
        let detail = match item {
            Some(item) if folder => item.availability.label().to_owned(),
            Some(item) => format!(
                "{} · {}",
                glib::format_size(u64::try_from(info.size()).unwrap_or(0)),
                item.availability.label()
            ),
            None => String::new(),
        };
        self.detail.set_label(&detail);
        self.updating.set(true);
        self.keep.set_sensitive(item.is_some());
        self.keep
            .set_active(item.is_some_and(|i| i.availability.kept()));
        self.updating.set(false);
        self.path.replace(path);
    }

    /// The user flipped the box: sends the matching setting to the daemon.
    fn flip(&self, daemon: &Daemon, toasts: &adw::ToastOverlay, rows: &Rows) {
        let Some(path) = self.path.borrow().clone() else {
            return;
        };
        let Some(item) = Item::read(&path) else {
            self.refresh();
            return;
        };
        let parent_kept = path
            .parent()
            .and_then(Item::read)
            .is_some_and(|p| p.availability.kept());
        let setting = toggled(item, parent_kept);
        glib::spawn_future_local(glib::clone!(
            #[strong]
            daemon,
            #[weak]
            toasts,
            #[strong]
            rows,
            async move {
                let target = path.to_string_lossy().into_owned();
                if let Err(e) = daemon.set_pin(vec![target], setting).await {
                    toasts.add_toast(adw::Toast::new(&e));
                }
                // Children of a folder change too.
                refresh_all(&rows);
            }
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
