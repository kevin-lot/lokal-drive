//! The "Trash" tab: the Drive trash, to restore items or delete them for good. Deleting for
//! good is irreversible, so it is always confirmed, naming what goes.

use std::cell::RefCell;
use std::rc::Rc;

use adw::prelude::*;
use gtk::glib;

use crate::availability::tr;
use crate::daemon::{Daemon, TrashItem};

pub struct TrashPage {
    daemon: Daemon,
    /// Rebuilt at every load.
    group: RefCell<Option<adw::PreferencesGroup>>,
    list: adw::PreferencesPage,
    root: gtk::Stack,
    toasts: adw::ToastOverlay,
    window: adw::ApplicationWindow,
}

impl TrashPage {
    pub fn new(
        daemon: &Daemon,
        toasts: &adw::ToastOverlay,
        window: &adw::ApplicationWindow,
    ) -> Rc<Self> {
        let empty = adw::StatusPage::builder()
            .icon_name("user-trash-symbolic")
            .title(tr(
                "The Drive trash is empty",
                "La corbeille Drive est vide",
            ))
            .description(tr(
                "Items moved to the trash, from here or from drive.google.com, stay 30 days.",
                "Les éléments mis à la corbeille, ici ou sur drive.google.com, y restent 30 jours.",
            ))
            .build();
        let list = adw::PreferencesPage::new();
        let root = gtk::Stack::new();
        root.add_named(&list, Some("list"));
        root.add_named(&empty, Some("empty"));
        Rc::new(Self {
            daemon: daemon.clone(),
            group: RefCell::default(),
            list,
            root,
            toasts: toasts.clone(),
            window: window.clone(),
        })
    }

    pub fn widget(&self) -> &gtk::Stack {
        &self.root
    }

    /// Reads the Drive trash again.
    pub async fn load(self: &Rc<Self>) {
        match self.daemon.trash().await {
            Ok(items) => self.show(&items),
            Err(e) => self.toasts.add_toast(adw::Toast::new(&e)),
        }
    }

    fn show(self: &Rc<Self>, items: &[TrashItem]) {
        if let Some(old) = self.group.take() {
            self.list.remove(&old);
        }
        if items.is_empty() {
            self.root.set_visible_child_name("empty");
            return;
        }
        let group = adw::PreferencesGroup::builder()
            .title(tr("Drive trash", "Corbeille Drive"))
            .description(tr(
                "Drive deletes items for good after 30 days.",
                "Drive les supprime définitivement après 30 jours.",
            ))
            .build();
        let empty_all = gtk::Button::builder()
            .label(tr("Empty trash", "Vider la corbeille"))
            .valign(gtk::Align::Center)
            .css_classes(["destructive-action"])
            .build();
        let this = Rc::clone(self);
        let count = items.len();
        empty_all.connect_clicked(move |_| {
            let this = Rc::clone(&this);
            glib::spawn_future_local(async move { this.empty_all(count).await });
        });
        group.set_header_suffix(Some(&empty_all));
        for item in items {
            group.add(&self.row(item));
        }
        self.list.add(&group);
        self.group.replace(Some(group));
        self.root.set_visible_child_name("list");
    }

    fn row(self: &Rc<Self>, item: &TrashItem) -> adw::ActionRow {
        let row = adw::ActionRow::builder()
            .title(glib::markup_escape_text(&item.name).as_str())
            .subtitle(glib::markup_escape_text(&details(item)).as_str())
            .build();
        let icon = if item.folder {
            "folder-symbolic"
        } else {
            "text-x-generic-symbolic"
        };
        row.add_prefix(&gtk::Image::from_icon_name(icon));
        let restore = gtk::Button::builder()
            .icon_name("edit-undo-symbolic")
            .tooltip_text(tr("Restore", "Restaurer"))
            .valign(gtk::Align::Center)
            .css_classes(["flat"])
            .build();
        let delete = gtk::Button::builder()
            .icon_name("edit-delete-symbolic")
            .tooltip_text(if item.owned {
                tr("Delete for good", "Supprimer définitivement")
            } else {
                tr(
                    "Shared with you: only its owner can delete it for good",
                    "Partagé avec vous : seul son propriétaire peut le supprimer définitivement",
                )
            })
            .sensitive(item.owned)
            .valign(gtk::Align::Center)
            .css_classes(["flat"])
            .build();
        let this = Rc::clone(self);
        let target = item.clone();
        restore.connect_clicked(move |_| {
            let this = Rc::clone(&this);
            let target = target.clone();
            glib::spawn_future_local(async move { this.restore(&target).await });
        });
        let this = Rc::clone(self);
        let target = item.clone();
        delete.connect_clicked(move |_| {
            let this = Rc::clone(&this);
            let target = target.clone();
            glib::spawn_future_local(async move { this.delete(&target).await });
        });
        row.add_suffix(&restore);
        row.add_suffix(&delete);
        row
    }

    async fn restore(self: &Rc<Self>, item: &TrashItem) {
        match self.daemon.restore(vec![item.id.clone()]).await {
            Ok(()) => self.toasts.add_toast(adw::Toast::new(&format!(
                "{} « {} » {}",
                tr("Restored:", "Restauré :"),
                item.name,
                tr(
                    "comes back in the Drive folder shortly",
                    "revient dans le dossier Drive sous peu"
                )
            ))),
            Err(e) => self.toasts.add_toast(adw::Toast::new(&e)),
        }
        self.load().await;
    }

    async fn delete(self: &Rc<Self>, item: &TrashItem) {
        let body = format!(
            "« {} » {}",
            item.name,
            if item.folder {
                tr(
                    "and everything in it will be deleted for good. This cannot be undone.",
                    "et tout son contenu seront supprimés définitivement. C'est irréversible.",
                )
            } else {
                tr(
                    "will be deleted for good. This cannot be undone.",
                    "sera supprimé définitivement. C'est irréversible.",
                )
            }
        );
        if !self
            .confirm(tr("Delete for good?", "Supprimer définitivement ?"), &body)
            .await
        {
            return;
        }
        if let Err(e) = self.daemon.delete_forever(vec![item.id.clone()]).await {
            self.toasts.add_toast(adw::Toast::new(&e));
        }
        self.load().await;
    }

    async fn empty_all(self: &Rc<Self>, count: usize) {
        let body = format!(
            "{count} {}",
            tr(
                "items and their content will be deleted for good. This cannot be undone.",
                "éléments et leur contenu seront supprimés définitivement. C'est irréversible.",
            )
        );
        if !self
            .confirm(
                tr("Empty the Drive trash?", "Vider la corbeille Drive ?"),
                &body,
            )
            .await
        {
            return;
        }
        if let Err(e) = self.daemon.empty_trash().await {
            self.toasts.add_toast(adw::Toast::new(&e));
        }
        self.load().await;
    }

    /// Asks before an irreversible action; cancelling is the default.
    async fn confirm(&self, heading: &str, body: &str) -> bool {
        let dialog = adw::AlertDialog::new(Some(heading), Some(body));
        dialog.add_responses(&[
            ("cancel", tr("Cancel", "Annuler")),
            ("delete", tr("Delete for good", "Supprimer définitivement")),
        ]);
        dialog.set_response_appearance("delete", adw::ResponseAppearance::Destructive);
        dialog.set_default_response(Some("cancel"));
        dialog.set_close_response("cancel");
        dialog.choose_future(Some(&self.window)).await == "delete"
    }
}

/// "Folder · trashed on 20 November 2026" or "12 MB · modified on …" (My Drive does not give
/// the trashing time).
fn details(item: &TrashItem) -> String {
    let what = if item.folder {
        tr("Folder", "Dossier").to_owned()
    } else {
        item.size
            .map(glib::format_size)
            .map_or_else(String::new, |s| s.to_string())
    };
    let (label, time) = match (&item.trashed_time, &item.modified_time) {
        (Some(t), _) => (tr("trashed on", "mis à la corbeille le"), Some(t)),
        (None, t) => (tr("modified on", "modifié le"), t.as_ref()),
    };
    let when = time
        .and_then(|t| glib::DateTime::from_iso8601(t, None).ok())
        .and_then(|t| t.to_local().ok())
        .and_then(|t| t.format("%e %B %Y").ok())
        .map(|t| format!("{label} {}", t.trim()));
    [Some(what), when]
        .into_iter()
        .flatten()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" · ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(folder: bool, size: Option<u64>, time: Option<&str>) -> TrashItem {
        TrashItem {
            folder,
            id: "x".to_owned(),
            modified_time: None,
            name: "x".to_owned(),
            owned: true,
            size,
            trashed_time: time.map(str::to_owned),
        }
    }

    #[test]
    fn my_drive_items_show_their_modification_date() {
        let mut file = item(false, None, None);
        file.modified_time = Some("2026-11-10T10:00:00.000Z".to_owned());
        let text = details(&file);
        assert!(text.starts_with(tr("modified on", "modifié le")), "{text}");
    }

    #[test]
    fn details_name_the_kind_size_and_date() {
        let file = details(&item(
            false,
            Some(12_000_000),
            Some("2026-11-20T10:00:00.000Z"),
        ));
        assert!(file.contains("12") && file.contains("2026"), "{file}");
        assert!(file.contains(" · "));
        let folder = details(&item(true, None, None));
        assert_eq!(folder, tr("Folder", "Dossier"));
        assert_eq!(details(&item(false, None, None)), "");
    }
}
