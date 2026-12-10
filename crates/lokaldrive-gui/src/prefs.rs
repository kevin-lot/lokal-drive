//! The "Preferences" tab: the settings of `config.toml`, saved and applied by the daemon.
//! Limits and the check interval apply at once; the folder and writing need a restart.

use std::cell::RefCell;
use std::path::PathBuf;
use std::process::Command;
use std::rc::Rc;

use adw::prelude::*;
use gtk::glib;

use crate::availability::tr;
use crate::daemon::{Daemon, Prefs};
use crate::spawn_detached;

const GB: f64 = 1e9;
/// Choices for checking Drive for changes, in seconds.
const INTERVALS: [u64; 5] = [15, 30, 60, 300, 900];
const MB: f64 = 1e6;

pub struct PrefsPage {
    apply: gtk::Button,
    cache: adw::SpinRow,
    daemon: Daemon,
    folder: adw::ActionRow,
    folder_path: RefCell<String>,
    interval: adw::ComboRow,
    /// What the daemon has saved; the "Apply" button is active when the form differs.
    loaded: RefCell<Option<Prefs>>,
    max_delete: adw::SpinRow,
    restart: adw::Banner,
    root: gtk::Box,
    thumbnails: adw::SpinRow,
    toasts: adw::ToastOverlay,
    writing: adw::SwitchRow,
}

impl PrefsPage {
    /// Reads the saved preferences into the form.
    pub async fn load(&self) {
        match self.daemon.settings().await {
            Err(e) => self.toasts.add_toast(adw::Toast::new(&e)),
            Ok(prefs) => {
                self.fill(&prefs);
                self.restart.set_revealed(prefs.restart_needed);
                self.loaded.replace(Some(Prefs {
                    restart_needed: false,
                    ..prefs
                }));
                self.update_apply();
            }
        }
    }

    pub fn new(
        daemon: &Daemon,
        toasts: &adw::ToastOverlay,
        window: &adw::ApplicationWindow,
    ) -> Rc<Self> {
        let (device, cache, thumbnails) = device_group();
        let (sync, interval, max_delete) = sync_group();
        let (mount, folder, choose, writing) = folder_group();
        let page = adw::PreferencesPage::builder().vexpand(true).build();
        page.add(&device);
        page.add(&sync);
        page.add(&mount);

        let restart = adw::Banner::builder()
            .title(tr(
                "Restart Lokal Drive to use the new folder or writing setting. Close the files open from the Drive folder first.",
                "Redémarrez Lokal Drive pour le nouveau dossier ou l'écriture. Fermez d'abord les fichiers ouverts depuis le dossier Drive.",
            ))
            .button_label(tr("Restart", "Redémarrer"))
            .build();
        let apply = gtk::Button::builder()
            .label(tr("Apply", "Appliquer"))
            .css_classes(["suggested-action"])
            .sensitive(false)
            .build();
        let bar = gtk::ActionBar::new();
        bar.pack_end(&apply);
        let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
        root.append(&restart);
        root.append(&page);
        root.append(&bar);

        let this = Rc::new(Self {
            apply,
            cache,
            daemon: daemon.clone(),
            folder,
            folder_path: RefCell::default(),
            interval,
            loaded: RefCell::default(),
            max_delete,
            restart,
            root,
            thumbnails,
            toasts: toasts.clone(),
            writing,
        });
        this.connect(&choose, window);
        this
    }

    pub fn widget(&self) -> &gtk::Box {
        &self.root
    }

    fn connect(self: &Rc<Self>, choose: &gtk::Button, window: &adw::ApplicationWindow) {
        let weak = Rc::downgrade(self);
        let changed = move || {
            if let Some(page) = weak.upgrade() {
                page.update_apply();
            }
        };
        let c = changed.clone();
        self.cache.connect_value_notify(move |_| c());
        let c = changed.clone();
        self.thumbnails.connect_value_notify(move |_| c());
        let c = changed.clone();
        self.max_delete.connect_value_notify(move |_| c());
        let c = changed.clone();
        self.interval.connect_selected_notify(move |_| c());
        self.writing.connect_active_notify(move |_| changed());

        let weak = Rc::downgrade(self);
        self.apply.connect_clicked(move |_| {
            if let Some(page) = weak.upgrade() {
                glib::spawn_future_local(async move { page.save().await });
            }
        });
        self.restart.connect_button_clicked(|banner| {
            banner.set_revealed(false);
            restart_service();
        });
        let weak = Rc::downgrade(self);
        choose.connect_clicked(glib::clone!(
            #[weak]
            window,
            move |_| {
                let weak = weak.clone();
                glib::spawn_future_local(async move {
                    if let Some(path) = choose_folder(&window).await
                        && let Some(page) = weak.upgrade()
                    {
                        page.set_folder(&path.display().to_string());
                        page.update_apply();
                    }
                });
            }
        ));
    }

    fn fill(&self, prefs: &Prefs) {
        self.cache.set_value(from_bytes(prefs.cache_max_bytes, GB));
        self.thumbnails
            .set_value(from_bytes(prefs.thumbnail_max_bytes, MB));
        self.interval
            .set_selected(u32::try_from(closest_interval(prefs.poll_interval_secs)).unwrap_or(0));
        #[allow(clippy::cast_precision_loss)] // limits far below 2^52
        self.max_delete.set_value(prefs.max_delete as f64);
        self.set_folder(&prefs.mount_point);
        self.writing.set_active(!prefs.read_only);
    }

    /// The preferences as the form shows them.
    fn form(&self) -> Prefs {
        Prefs {
            cache_max_bytes: to_bytes(GB, self.cache.value()),
            max_delete: to_bytes(1.0, self.max_delete.value()),
            mount_point: self.folder_path.borrow().clone(),
            poll_interval_secs: INTERVALS
                .get(self.interval.selected() as usize)
                .copied()
                .unwrap_or(INTERVALS[0]),
            read_only: !self.writing.is_active(),
            restart_needed: false,
            thumbnail_max_bytes: to_bytes(MB, self.thumbnails.value()),
        }
    }

    async fn save(&self) {
        let prefs = self.form();
        self.apply.set_sensitive(false);
        match self.daemon.set_settings(&prefs).await {
            Err(e) => {
                self.toasts.add_toast(adw::Toast::new(&e));
                self.update_apply();
            }
            Ok(restart) => {
                self.loaded.replace(Some(prefs));
                self.restart.set_revealed(restart);
                self.toasts.add_toast(adw::Toast::new(tr(
                    "Preferences saved",
                    "Préférences enregistrées",
                )));
            }
        }
    }

    fn set_folder(&self, path: &str) {
        self.folder.set_subtitle(&glib::markup_escape_text(path));
        self.folder_path.replace(path.to_owned());
    }

    fn update_apply(&self) {
        let changed = self
            .loaded
            .borrow()
            .as_ref()
            .is_some_and(|loaded| *loaded != self.form());
        self.apply.set_sensitive(changed);
    }
}

/// Asks for the Drive folder; `None` when the user cancels.
pub async fn choose_folder(window: &adw::ApplicationWindow) -> Option<PathBuf> {
    let dialog = gtk::FileDialog::builder()
        .title(tr("Drive folder", "Dossier Drive"))
        .build();
    dialog.select_folder_future(Some(window)).await.ok()?.path()
}

/// The rows of the Drive folder, with its "Change…" button, and of writing.
/// The first-start assistant shows them too.
pub fn folder_rows() -> (adw::ActionRow, gtk::Button, adw::SwitchRow) {
    let folder = adw::ActionRow::builder()
        .title(tr("Drive folder", "Dossier Drive"))
        .build();
    let choose = gtk::Button::builder()
        .label(tr("Change…", "Changer…"))
        .valign(gtk::Align::Center)
        .build();
    folder.add_suffix(&choose);
    let writing = adw::SwitchRow::builder()
        .title(tr(
            "Send local changes to Drive",
            "Envoyer les modifications locales sur Drive",
        ))
        .subtitle(tr(
            "Off: the folder is read-only",
            "Désactivé : le dossier est en lecture seule",
        ))
        .build();
    (folder, choose, writing)
}

/// The choice closest to a configured interval.
fn closest_interval(secs: u64) -> usize {
    INTERVALS
        .iter()
        .enumerate()
        .min_by_key(|(_, s)| s.abs_diff(secs))
        .map_or(0, |(i, _)| i)
}

/// "On this device": the size of the temporary copies and of the previews.
fn device_group() -> (adw::PreferencesGroup, adw::SpinRow, adw::SpinRow) {
    let cache = spin_row(
        1.0..=10_000.0,
        tr(
            "Files opened recently; the oldest go first. Kept files do not count.",
            "Fichiers ouverts récemment ; les plus anciens partent en premier. Les fichiers gardés ne comptent pas.",
        ),
        tr("Temporary copies (GB)", "Copies temporaires (Go)"),
    );
    let thumbnails = spin_row(
        0.0..=10_000.0,
        tr(
            "Largest file a preview may download; 0: never",
            "Plus gros fichier qu'un aperçu peut télécharger ; 0 : jamais",
        ),
        tr(
            "Previews of online files (MB)",
            "Aperçus des fichiers en ligne (Mo)",
        ),
    );
    let group = adw::PreferencesGroup::builder()
        .title(tr("On this device", "Sur cet appareil"))
        .build();
    group.add(&cache);
    group.add(&thumbnails);
    (group, cache, thumbnails)
}

/// "Folder": where the Drive is mounted and whether it is writable (both need a restart).
fn folder_group() -> (
    adw::PreferencesGroup,
    adw::ActionRow,
    gtk::Button,
    adw::SwitchRow,
) {
    let (folder, choose, writing) = folder_rows();
    let group = adw::PreferencesGroup::builder()
        .title(tr("Folder", "Dossier"))
        .description(tr(
            "Changing these restarts Lokal Drive: the folder is mounted again. Nothing is downloaded again.",
            "Les changer redémarre Lokal Drive : le dossier est monté à nouveau. Rien n'est téléchargé à nouveau.",
        ))
        .build();
    group.add(&folder);
    group.add(&writing);
    (group, folder, choose, writing)
}

#[allow(clippy::cast_precision_loss)] // displayed with a few digits
fn from_bytes(bytes: u64, unit: f64) -> f64 {
    bytes as f64 / unit
}

/// "30 s", "5 min": a non-breaking space before the unit, in English and French alike.
fn interval_label(secs: u64) -> String {
    if secs < 60 {
        return format!("{secs}\u{a0}s");
    }
    format!("{}\u{a0}min", secs / 60)
}

/// Restarts the service, which mounts the folder again with the saved settings.
fn restart_service() {
    spawn_detached(
        Command::new("systemctl").args(["--user", "restart", "lokaldrive"]),
        "restart lokaldrive",
    );
}

/// A number entry with steps of 1 (10 with Page Up/Down).
fn spin_row(range: std::ops::RangeInclusive<f64>, subtitle: &str, title: &str) -> adw::SpinRow {
    adw::SpinRow::builder()
        .title(title)
        .subtitle(subtitle)
        .adjustment(&gtk::Adjustment::new(
            *range.start(),
            *range.start(),
            *range.end(),
            1.0,
            10.0,
            0.0,
        ))
        .build()
}

/// "Sync": how often Drive is checked, and the safety limit on deletions.
fn sync_group() -> (adw::PreferencesGroup, adw::ComboRow, adw::SpinRow) {
    let labels: Vec<String> = INTERVALS.iter().map(|s| interval_label(*s)).collect();
    let labels: Vec<&str> = labels.iter().map(String::as_str).collect();
    let interval = adw::ComboRow::builder()
        .title(tr(
            "Check Drive for changes every",
            "Vérifier les changements sur Drive toutes les",
        ))
        .model(&gtk::StringList::new(&labels))
        .build();
    let max_delete = spin_row(
        1.0..=100_000.0,
        tr(
            "More at once wait for your confirmation in the Status tab",
            "Au-delà, elles attendent votre confirmation dans l'onglet État",
        ),
        tr(
            "Deletions sent without asking",
            "Suppressions envoyées sans demander",
        ),
    );
    let group = adw::PreferencesGroup::builder()
        .title(tr("Sync", "Synchronisation"))
        .build();
    group.add(&interval);
    group.add(&max_delete);
    (group, interval, max_delete)
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // from bounded spin rows
fn to_bytes(unit: f64, value: f64) -> u64 {
    (value * unit).round().max(0.0) as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn intervals_round_to_the_closest_choice() {
        assert_eq!(INTERVALS[closest_interval(15)], 15);
        assert_eq!(INTERVALS[closest_interval(50)], 60);
        assert_eq!(INTERVALS[closest_interval(3600)], 900);
        assert_eq!(interval_label(30), "30\u{a0}s");
        assert_eq!(interval_label(300), "5\u{a0}min");
    }

    #[test]
    fn sizes_round_trip_through_the_form_units() {
        assert_eq!(to_bytes(GB, from_bytes(10_000_000_000, GB)), 10_000_000_000);
        assert_eq!(to_bytes(MB, 2.5), 2_500_000);
        assert_eq!(to_bytes(MB, 0.0), 0);
    }
}
