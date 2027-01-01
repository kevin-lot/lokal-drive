//! The "Trash" tab: the Drive trash, to restore items or delete them for good. Deleting for
//! good is irreversible, so it is always confirmed, naming what goes.

use std::cell::RefCell;
use std::rc::Rc;
use std::slice;

use adw::prelude::*;
use gtk::glib;
use lokaldrive_api::TrashId;
use lokaldrive_api::TrashItem;

use crate::availability::either;
use crate::availability::tr;
use crate::daemon::Daemon;
use crate::toast;

pub(crate) struct TrashPage {
    daemon: Daemon,
    /// Rebuilt at every load.
    group: RefCell<Option<adw::PreferencesGroup>>,
    list: adw::PreferencesPage,
    root: gtk::Stack,
    toasts: adw::ToastOverlay,
    window: adw::ApplicationWindow,
}

impl TrashPage {
    /// Reads the Drive trash again.
    pub(crate) async fn load(self: &Rc<Self>) {
        match self.daemon.trash().await {
            Err(error) => {
                toast::show(&error.to_string(), &self.toasts);
            }
            Ok(items) => {
                self.show(&items);
            }
        }
    }

    pub(crate) fn new(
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
        return Rc::new(Self {
            daemon: daemon.clone(),
            group: RefCell::default(),
            list,
            root,
            toasts: toasts.clone(),
            window: window.clone(),
        });
    }

    pub(crate) const fn widget(&self) -> &gtk::Stack {
        return &self.root;
    }

    /// Asks before an irreversible action; cancelling is the default.
    async fn confirm(
        &self,
        body: &str,
        heading: &str,
    ) -> bool {
        let dialog = adw::AlertDialog::new(Some(heading), Some(body));
        dialog.add_responses(&[
            ("cancel", tr("Cancel", "Annuler")),
            (
                "delete",
                tr(
                    "Delete for good",
                    "Supprimer définitivement",
                ),
            ),
        ]);
        dialog.set_response_appearance(
            "delete",
            adw::ResponseAppearance::Destructive,
        );
        dialog.set_default_response(Some("cancel"));
        dialog.set_close_response("cancel");
        return dialog.choose_future(Some(&self.window)).await == "delete";
    }

    async fn delete(
        self: &Rc<Self>,
        item: &TrashItem,
    ) {
        let body = format!(
            "« {} » {}",
            item.name,
            either(
                item.folder,
                tr(
                    "will be deleted for good. This cannot be undone.",
                    "sera supprimé définitivement. C'est irréversible.",
                ),
                tr(
                    "and everything in it will be deleted for good. This cannot be undone.",
                    "et tout son contenu seront supprimés définitivement. C'est irréversible.",
                )
            )
        );
        if !self
            .confirm(
                &body,
                tr(
                    "Delete for good?",
                    "Supprimer définitivement ?",
                ),
            )
            .await
        {
            return;
        }
        match self.daemon.delete_forever(slice::from_ref(&item.id)).await {
            Err(error) => {
                toast::show(&error.to_string(), &self.toasts);
            }
            Ok(()) => {}
        }
        self.load().await;
    }

    async fn empty_all(
        self: &Rc<Self>,
        ids: &[TrashId],
    ) {
        let body = format!(
            "{} {}",
            ids.len(),
            tr(
                "items and their content will be deleted for good. This cannot be undone.",
                "éléments et leur contenu seront supprimés définitivement. C'est irréversible.",
            )
        );
        if !self
            .confirm(
                &body,
                tr(
                    "Empty the Drive trash?",
                    "Vider la corbeille Drive ?",
                ),
            )
            .await
        {
            return;
        }
        match self.daemon.delete_forever(ids).await {
            Err(error) => {
                toast::show(&error.to_string(), &self.toasts);
            }
            Ok(()) => {}
        }
        self.load().await;
    }

    async fn restore(
        self: &Rc<Self>,
        item: &TrashItem,
    ) {
        match self.daemon.restore(slice::from_ref(&item.id)).await {
            Err(error) => toast::show(&error.to_string(), &self.toasts),
            Ok(()) => toast::show(
                &format!(
                    "{} « {} » {}",
                    tr("Restored:", "Restauré :"),
                    item.name,
                    tr(
                        "comes back in the Drive folder shortly",
                        "revient dans le dossier Drive sous peu"
                    )
                ),
                &self.toasts,
            ),
        }
        self.load().await;
    }

    fn row(
        self: &Rc<Self>,
        item: &TrashItem,
    ) -> adw::ActionRow {
        let row = adw::ActionRow::builder()
            .title(glib::markup_escape_text(&item.name).as_str())
            .subtitle(glib::markup_escape_text(&details(item)).as_str())
            .build();
        let icon = either(
            item.folder,
            "text-x-generic-symbolic",
            "folder-symbolic",
        );
        row.add_prefix(&gtk::Image::from_icon_name(icon));
        let restore = gtk::Button::builder()
            .icon_name("edit-undo-symbolic")
            .tooltip_text(tr("Restore", "Restaurer"))
            .valign(gtk::Align::Center)
            .css_classes(["flat"])
            .build();
        let delete = gtk::Button::builder()
            .icon_name("edit-delete-symbolic")
            .tooltip_text(either(
                item.owned,
                tr(
                    "Shared with you: only its owner can delete it for good",
                    "Partagé avec vous : seul son propriétaire peut le supprimer définitivement",
                ),
                tr(
                    "Delete for good",
                    "Supprimer définitivement",
                ),
            ))
            .sensitive(item.owned)
            .valign(gtk::Align::Center)
            .css_classes(["flat"])
            .build();
        let restore_page = Rc::clone(self);
        let restore_item = item.clone();
        restore.connect_clicked(move |_| {
            let this = Rc::clone(&restore_page);
            let target = restore_item.clone();
            glib::spawn_future_local(async move { this.restore(&target).await });
        });
        let delete_page = Rc::clone(self);
        let delete_item = item.clone();
        delete.connect_clicked(move |_| {
            let this = Rc::clone(&delete_page);
            let target = delete_item.clone();
            glib::spawn_future_local(async move { this.delete(&target).await });
        });
        row.add_suffix(&restore);
        row.add_suffix(&delete);
        return row;
    }

    fn show(
        self: &Rc<Self>,
        items: &[TrashItem],
    ) {
        match self.group.take() {
            None => {}
            Some(old) => {
                self.list.remove(&old);
            }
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
        // The items of the list, and no other. Only its owner can delete an item for good.
        let ids: Rc<[TrashId]> = items
            .iter()
            .filter(|item| return item.owned)
            .map(|item| return item.id.clone())
            .collect();
        empty_all.set_sensitive(!ids.is_empty());
        empty_all.connect_clicked(move |_| {
            let ids = Rc::clone(&ids);
            let this = Rc::clone(&this);
            glib::spawn_future_local(async move { this.empty_all(&ids).await });
        });
        group.set_header_suffix(Some(&empty_all));
        for item in items {
            group.add(&self.row(item));
        }
        self.list.add(&group);
        self.group.replace(Some(group));
        self.root.set_visible_child_name("list");
    }
}

/// "Folder · trashed on 20 November 2026" or "12 MB · modified on …".
/// My Drive does not give the time of the trashing.
fn details(item: &TrashItem) -> String {
    let size = item.size.map(glib::format_size);
    let what = either(
        item.folder,
        size.map_or_else(String::new, |size| {
            return size.to_string();
        }),
        tr("Folder", "Dossier").to_owned(),
    );
    let (label, time) = match (&item.trashed_time, &item.modified_time) {
        (Some(trashed), _) => (
            tr("trashed on", "mis à la corbeille le"),
            Some(trashed),
        ),
        (None, modified) => (
            tr("modified on", "modifié le"),
            modified.as_ref(),
        ),
    };
    let when = time
        .and_then(|text| return glib::DateTime::from_iso8601(text, None).ok())
        .and_then(|date| return date.to_local().ok())
        .and_then(|date| return date.format("%e %B %Y").ok())
        .map(|date| format!("{label} {}", date.trim()));
    return [Some(what), when]
        .into_iter()
        .flatten()
        .filter(|part| return !part.is_empty())
        .collect::<Vec<_>>()
        .join(" · ");
}

#[cfg(test)]
mod tests {
    use lokaldrive_api::TrashId;

    use super::*;

    #[test]
    fn details_name_the_kind_size_and_date() {
        let file = details(&item(
            false,
            Some(12_000_000),
            Some("2026-11-20T10:00:00.000Z"),
        ));
        assert!(
            file.contains("12") && file.contains("2026"),
            "{file}"
        );
        assert!(file.contains(" · "));
        let folder = details(&item(true, None, None));
        assert_eq!(folder, tr("Folder", "Dossier"));
        assert_eq!(details(&item(false, None, None)), "");
    }

    fn item(
        folder: bool,
        size: Option<u64>,
        time: Option<&str>,
    ) -> TrashItem {
        return TrashItem {
            folder,
            id: TrashId::new("x"),
            modified_time: None,
            name: "x".to_owned(),
            owned: true,
            size,
            trashed_time: time.map(str::to_owned),
        };
    }

    #[test]
    fn my_drive_items_show_their_modification_date() {
        let mut file = item(false, None, None);
        file.modified_time = Some("2026-11-10T10:00:00.000Z".to_owned());
        let text = details(&file);
        assert!(
            text.starts_with(tr("modified on", "modifié le")),
            "{text}"
        );
    }
}
