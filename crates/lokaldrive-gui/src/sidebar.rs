//! The window's pages, listed on the left: Drive, Preferences, Status, Trash.

use std::cell::RefCell;
use std::rc::Rc;

use adw::prelude::*;

pub(crate) struct Sidebar {
    list: gtk::ListBox,
    /// In display order.
    pages: RefCell<Vec<Page>>,
}

impl Sidebar {
    /// Adds a row for the page `name`; the first one added is selected.
    pub(crate) fn add(&self, icon: &str, name: &str, title: &str) {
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
        let first = self.pages.borrow().is_empty();
        self.pages.borrow_mut().push(Page {
            badge,
            name: name.to_owned(),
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
            pages: RefCell::default(),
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
            match sidebar.pages.borrow().get(index) {
                None => {}
                Some(page) => {
                    stack.set_visible_child_name(&page.name);
                    title.set_title(&page.title);
                }
            }
        });
        return this;
    }

    /// Shows `count` next to the page `name`, or nothing for zero.
    pub(crate) fn set_badge(&self, count: usize, name: &str) {
        match self
            .pages
            .borrow()
            .iter()
            .find(|page| return page.name == name)
        {
            None => {}
            Some(page) => {
                page.badge.set_label(&count.to_string());
                page.badge.set_visible(count > 0);
            }
        }
    }

    pub(crate) const fn widget(&self) -> &gtk::ListBox {
        return &self.list;
    }
}

/// A page of the window, and the badge of its row.
struct Page {
    badge: gtk::Label,
    name: String,
    title: String,
}
