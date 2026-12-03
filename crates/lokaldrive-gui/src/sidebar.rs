//! The window's pages, listed on the left: Drive, Status, Trash, Preferences.

use std::cell::RefCell;
use std::rc::Rc;

use adw::prelude::*;

pub struct Sidebar {
    list: gtk::ListBox,
    /// Page name, its row's badge, and its title, in display order.
    pages: RefCell<Vec<(String, gtk::Label, String)>>,
}

impl Sidebar {
    /// Adds a row for the page `name`; the first one added is selected.
    pub fn add(&self, icon: &str, name: &str, title: &str) {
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
        self.pages
            .borrow_mut()
            .push((name.to_owned(), badge, title.to_owned()));
        if first {
            self.list.select_row(Some(&row));
        }
    }

    /// A list that shows `stack`'s page when its row is selected, and its title in `title`.
    pub fn new(stack: &adw::ViewStack, title: &adw::WindowTitle) -> Rc<Self> {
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
            let (this, row) = match (weak.upgrade(), row) {
                (Some(this), Some(row)) => (this, row),
                _ => return,
            };
            let index = usize::try_from(row.index()).unwrap_or(0);
            if let Some((name, _, page_title)) = this.pages.borrow().get(index) {
                stack.set_visible_child_name(name);
                title.set_title(page_title);
            }
        });
        this
    }

    /// Shows `count` next to the page `name`, or nothing for zero.
    pub fn set_badge(&self, count: usize, name: &str) {
        if let Some((_, badge, _)) = self.pages.borrow().iter().find(|(n, ..)| n == name) {
            badge.set_label(&count.to_string());
            badge.set_visible(count > 0);
        }
    }

    pub fn widget(&self) -> &gtk::ListBox {
        &self.list
    }
}
