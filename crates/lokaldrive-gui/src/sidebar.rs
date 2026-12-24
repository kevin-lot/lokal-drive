//! The window's pages, listed on the left: Drive, Preferences, Status, Trash.

use std::cell::RefCell;
use std::rc::Rc;

use adw::prelude::*;

/// A page, as the stack and the rows name it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WindowPage {
    Drive,
    Preferences,
    Status,
    Trash,
}

impl WindowPage {
    /// The name of the child of the stack.
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Drive => return "drive",
            Self::Preferences => return "preferences",
            Self::Status => return "status",
            Self::Trash => return "trash",
        }
    }
}

pub(crate) struct Sidebar {
    list: gtk::ListBox,
    /// In display order.
    rows: RefCell<Vec<PageRow>>,
}

impl Sidebar {
    /// Adds a row for `page`; the first one added is selected.
    pub(crate) fn add(&self, icon: &str, page: WindowPage, title: &str) {
        let badge = gtk::Label::builder()
            .css_classes(["dim-label", "numeric"])
            .visible(false)
            .build();
        let content = gtk::Box::builder().spacing(12).build();
        content.append(&gtk::Image::from_icon_name(icon));
        content.append(
            &gtk::Label::builder()
                .label(title)
                .xalign(0.0)
                .hexpand(true)
                .build(),
        );
        content.append(&badge);
        let row = gtk::ListBoxRow::builder().child(&content).build();
        self.list.append(&row);
        let first = self.rows.borrow().is_empty();
        self.rows.borrow_mut().push(PageRow {
            badge,
            page,
            title: title.to_owned(),
        });
        if first {
            self.list.select_row(Some(&row));
        }
    }

    /// A list that shows `stack`'s page when its row is selected, and its title in `title`.
    pub(crate) fn new(stack: &adw::ViewStack, title: &adw::WindowTitle) -> Rc<Self> {
        let list = gtk::ListBox::builder()
            .css_classes(["navigation-sidebar"])
            .selection_mode(gtk::SelectionMode::Single)
            .build();
        let this = Rc::new(Self {
            list,
            rows: RefCell::default(),
        });
        let weak = Rc::downgrade(&this);
        let stack = stack.clone();
        let title = title.clone();
        this.list.connect_row_selected(move |_, row| {
            let (sidebar, row) = match (weak.upgrade(), row) {
                (Some(sidebar), Some(row)) => (sidebar, row),
                _ => return,
            };
            let index = usize::try_from(row.index()).unwrap_or(0);
            match sidebar.rows.borrow().get(index) {
                None => {}
                Some(shown) => {
                    stack.set_visible_child_name(shown.page.name());
                    title.set_title(&shown.title);
                }
            }
        });
        return this;
    }

    /// Shows `count` next to `page`, or nothing for zero.
    pub(crate) fn set_badge(&self, count: usize, page: WindowPage) {
        match self
            .rows
            .borrow()
            .iter()
            .find(|row| return row.page == page)
        {
            None => {}
            Some(row) => {
                row.badge.set_label(&count.to_string());
                row.badge.set_visible(count > 0);
            }
        }
    }

    pub(crate) const fn widget(&self) -> &gtk::ListBox {
        return &self.list;
    }
}

/// The row of a page.
struct PageRow {
    badge: gtk::Label,
    page: WindowPage,
    title: String,
}
