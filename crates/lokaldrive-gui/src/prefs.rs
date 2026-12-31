//! The "Preferences" tab: the settings of `config.toml`, saved and applied by the daemon.
//! Limits and the check interval apply at once; the folder and writing need a restart.

use std::cell::RefCell;
use std::ops::RangeInclusive;
use std::process::Command;
use std::rc::Rc;
use std::rc::Weak;

use adw::prelude::*;
use gtk::glib;
use lokaldrive_api::Prefs;
use lokaldrive_paths::MountPoint;

use crate::availability::tr;
use crate::daemon::Daemon;
use crate::spawn_detached;
use crate::toast;

const GB: f64 = 1e9;
/// Choices for checking Drive for changes, in seconds.
const INTERVALS: [u64; 5] = [15, 30, 60, 300, 900];
const MB: f64 = 1e6;

/// The rows of the Drive folder, with its "Change…" button, and of writing. The first-start
/// assistant shows them too.
pub(crate) struct FolderRows {
    pub choose: gtk::Button,
    pub folder: adw::ActionRow,
    pub writing: adw::SwitchRow,
}

pub(crate) struct PrefsPage {
    apply: gtk::Button,
    cache: adw::SpinRow,
    daemon: Daemon,
    folder: adw::ActionRow,
    interval: adw::ComboRow,
    /// What the daemon has saved; the "Apply" button is active when the form differs.
    loaded: RefCell<Option<Loaded>>,
    max_delete: adw::SpinRow,
    mount_point: RefCell<MountPoint>,
    restart: adw::Banner,
    root: gtk::Box,
    thumbnails: adw::SpinRow,
    toasts: adw::ToastOverlay,
    writing: adw::SwitchRow,
}

impl PrefsPage {
    /// Reads the saved preferences into the form.
    pub(crate) async fn load(&self) {
        match self.daemon.settings().await {
            Err(error) => {
                toast::show(&error.to_string(), &self.toasts);
            }
            Ok(prefs) => {
                self.fill(&prefs);
                self.restart.set_revealed(prefs.restart_needed);
                self.loaded.replace(Some(Loaded {
                    saved: Prefs {
                        restart_needed: false,
                        ..prefs
                    },
                    shown: self.form(),
                }));
                self.update_apply();
            }
        }
    }

    pub(crate) fn new(
        daemon: &Daemon,
        toasts: &adw::ToastOverlay,
        window: &adw::ApplicationWindow,
    ) -> Rc<Self> {
        let DeviceGroup {
            cache,
            group: device,
            thumbnails,
        } = device_group();
        let SyncGroup {
            group: sync,
            interval,
            max_delete,
        } = sync_group();
        let FolderGroup { group: mount, rows } = folder_group();
        let FolderRows {
            choose,
            folder,
            writing,
        } = rows;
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
            mount_point: RefCell::default(),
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
        return this;
    }

    pub(crate) const fn widget(&self) -> &gtk::Box {
        return &self.root;
    }

    fn connect(
        self: &Rc<Self>,
        choose: &gtk::Button,
        window: &adw::ApplicationWindow,
    ) {
        let edited = Rc::downgrade(self);
        let changed = move || match edited.upgrade() {
            None => {}
            Some(page) => {
                page.update_apply();
            }
        };
        let cache_changed = changed.clone();
        self.cache.connect_value_notify(move |_| cache_changed());
        let thumbnails_changed = changed.clone();
        self.thumbnails.connect_value_notify(move |_| thumbnails_changed());
        let max_delete_changed = changed.clone();
        self.max_delete.connect_value_notify(move |_| max_delete_changed());
        let interval_changed = changed.clone();
        self.interval.connect_selected_notify(move |_| interval_changed());
        self.writing.connect_active_notify(move |_| changed());

        let applied = Rc::downgrade(self);
        self.apply.connect_clicked(move |_| match applied.upgrade() {
            None => {}
            Some(page) => {
                glib::spawn_future_local(async move { page.save().await });
            }
        });
        self.restart.connect_button_clicked(|banner| {
            banner.set_revealed(false);
            restart_service();
        });
        let moved = Rc::downgrade(self);
        choose.connect_clicked(glib::clone!(
            #[weak]
            window,
            move |_| {
                let moved = Weak::clone(&moved);
                glib::spawn_future_local(async move {
                    match choose_folder(&window).await {
                        None => {}
                        Some(mount_point) => match moved.upgrade() {
                            None => {}
                            Some(page) => {
                                page.set_folder(mount_point);
                                page.update_apply();
                            }
                        },
                    }
                });
            }
        ));
    }

    fn fill(
        &self,
        prefs: &Prefs,
    ) {
        // Whole numbers, as the rows show them: a row rounds its value when it loses the focus.
        self.cache.set_value(from_bytes(prefs.cache_max_bytes, GB).round());
        self.thumbnails
            .set_value(from_bytes(prefs.thumbnail_max_bytes, MB).round());
        self.interval.set_selected(
            u32::try_from(closest_interval(
                prefs.poll_interval_secs,
            ))
            .unwrap_or(0),
        );
        self.max_delete.set_value(to_float(prefs.max_delete));
        self.set_folder(prefs.mount_point.clone());
        self.writing.set_active(!prefs.read_only);
    }

    /// The preferences as the form shows them.
    fn form(&self) -> Prefs {
        return Prefs {
            cache_max_bytes: to_bytes(GB, self.cache.value()),
            max_delete: to_bytes(1.0, self.max_delete.value()),
            mount_point: self.mount_point.borrow().clone(),
            poll_interval_secs: usize::try_from(self.interval.selected())
                .ok()
                .and_then(|position| return INTERVALS.get(position))
                .copied()
                .unwrap_or(INTERVALS[0]),
            read_only: !self.writing.is_active(),
            restart_needed: false,
            thumbnail_max_bytes: to_bytes(MB, self.thumbnails.value()),
        };
    }

    async fn save(&self) {
        let shown = self.form();
        let prefs = match self.loaded.borrow().as_ref() {
            None => return,
            Some(loaded) => loaded.edited(shown.clone()),
        };
        self.apply.set_sensitive(false);
        match self.daemon.set_settings(&prefs).await {
            Err(error) => {
                toast::show(&error.to_string(), &self.toasts);
                self.update_apply();
            }
            Ok(restart) => {
                self.loaded.replace(Some(Loaded { saved: prefs, shown }));
                self.restart.set_revealed(restart);
                toast::show(
                    tr(
                        "Preferences saved",
                        "Préférences enregistrées",
                    ),
                    &self.toasts,
                );
            }
        }
    }

    fn set_folder(
        &self,
        mount_point: MountPoint,
    ) {
        self.folder.set_subtitle(&glib::markup_escape_text(
            &mount_point.to_string(),
        ));
        self.mount_point.replace(mount_point);
    }

    fn update_apply(&self) {
        let changed = self
            .loaded
            .borrow()
            .as_ref()
            .is_some_and(|loaded| return loaded.edited(self.form()) != loaded.saved);
        self.apply.set_sensitive(changed);
    }
}

struct DeviceGroup {
    cache: adw::SpinRow,
    group: adw::PreferencesGroup,
    thumbnails: adw::SpinRow,
}

struct FolderGroup {
    group: adw::PreferencesGroup,
    rows: FolderRows,
}

/// The preferences of the daemon, and the same ones as the form rounds them.
struct Loaded {
    saved: Prefs,
    shown: Prefs,
}

impl Loaded {
    /// The preferences to save: a value that the user did not change stays as it is saved.
    fn edited(
        &self,
        form: Prefs,
    ) -> Prefs {
        let (saved, shown) = (&self.saved, &self.shown);
        return Prefs {
            cache_max_bytes: kept(
                form.cache_max_bytes,
                saved.cache_max_bytes,
                &shown.cache_max_bytes,
            ),
            max_delete: kept(
                form.max_delete,
                saved.max_delete,
                &shown.max_delete,
            ),
            mount_point: kept(
                form.mount_point,
                saved.mount_point.clone(),
                &shown.mount_point,
            ),
            poll_interval_secs: kept(
                form.poll_interval_secs,
                saved.poll_interval_secs,
                &shown.poll_interval_secs,
            ),
            read_only: form.read_only,
            restart_needed: false,
            thumbnail_max_bytes: kept(
                form.thumbnail_max_bytes,
                saved.thumbnail_max_bytes,
                &shown.thumbnail_max_bytes,
            ),
        };
    }
}

struct SyncGroup {
    group: adw::PreferencesGroup,
    interval: adw::ComboRow,
    max_delete: adw::SpinRow,
}

/// Asks for the Drive folder; `None` when the user cancels.
pub(crate) async fn choose_folder(window: &adw::ApplicationWindow) -> Option<MountPoint> {
    let dialog = gtk::FileDialog::builder()
        .title(tr("Drive folder", "Dossier Drive"))
        .build();
    match dialog.select_folder_future(Some(window)).await {
        Err(_) => return None,
        Ok(folder) => return folder.path().map(MountPoint::new),
    }
}

pub(crate) fn folder_rows() -> FolderRows {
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
    return FolderRows {
        choose,
        folder,
        writing,
    };
}

/// The choice closest to a configured interval.
fn closest_interval(secs: u64) -> usize {
    return INTERVALS
        .iter()
        .enumerate()
        .min_by_key(|(_, choice)| return choice.abs_diff(secs))
        .map_or(0, |(i, _)| return i);
}

/// "On this device": the size of the temporary copies and of the previews.
fn device_group() -> DeviceGroup {
    let cache = spin_row(
        1.0_f64..=10_000.0_f64,
        tr(
            "Files opened recently; the oldest go first. Kept files do not count.",
            "Fichiers ouverts récemment ; les plus anciens partent en premier. Les fichiers gardés ne comptent pas.",
        ),
        tr(
            "Temporary copies (GB)",
            "Copies temporaires (Go)",
        ),
    );
    let thumbnails = spin_row(
        0.0_f64..=10_000.0_f64,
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
    return DeviceGroup {
        cache,
        group,
        thumbnails,
    };
}

/// "Folder": where the Drive is mounted and whether it is writable (both need a restart).
fn folder_group() -> FolderGroup {
    let rows = folder_rows();
    let group = adw::PreferencesGroup::builder()
        .title(tr("Folder", "Dossier"))
        .description(tr(
            "A change here needs a restart of Lokal Drive: the folder is mounted again. Nothing is downloaded again.",
            "Un changement ici demande un redémarrage de Lokal Drive : le dossier est monté à nouveau. Rien n'est téléchargé à nouveau.",
        ))
        .build();
    group.add(&rows.folder);
    group.add(&rows.writing);
    return FolderGroup { group, rows };
}

fn from_bytes(
    bytes: u64,
    unit: f64,
) -> f64 {
    return to_float(bytes) / unit;
}

/// "30 s", "5 min": a non-breaking space before the unit, in English and French alike.
fn interval_label(secs: u64) -> String {
    if secs < 60 {
        return format!("{secs}\u{a0}s");
    }
    return format!("{}\u{a0}min", secs.div_euclid(60));
}

/// `form`, or `saved` when the form still shows the value that it had at the start.
fn kept<T>(
    form: T,
    saved: T,
    shown: &T,
) -> T
where
    T: PartialEq,
{
    if form == *shown {
        return saved;
    }
    return form;
}

/// Restarts the service, which mounts the folder again with the saved settings.
fn restart_service() {
    spawn_detached(
        Command::new("systemctl").args(["--user", "restart", "lokaldrive"]),
        "restart lokaldrive",
    );
}

/// A number entry with steps of 1 (10 with Page Up/Down).
fn spin_row(
    range: RangeInclusive<f64>,
    subtitle: &str,
    title: &str,
) -> adw::SpinRow {
    return adw::SpinRow::builder()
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
        .build();
}

/// "Sync": how often Drive is checked, and the safety limit on deletions.
fn sync_group() -> SyncGroup {
    let labels: Vec<String> = INTERVALS.iter().map(|secs| return interval_label(*secs)).collect();
    let labels: Vec<&str> = labels.iter().map(String::as_str).collect();
    let interval = adw::ComboRow::builder()
        .title(tr(
            "Check Drive for changes every",
            "Vérifier les changements sur Drive toutes les",
        ))
        .model(&gtk::StringList::new(&labels))
        .build();
    let max_delete = spin_row(
        1.0_f64..=100_000.0_f64,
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
    return SyncGroup {
        group,
        interval,
        max_delete,
    };
}

/// The nearest whole number of bytes. Out of range, it stops at 0 or at the largest size.
fn to_bytes(
    unit: f64,
    value: f64,
) -> u64 {
    // The text of a whole number is exact. `abs` removes the sign of `-0`, that `parse` refuses.
    let bytes = (value * unit).round().max(0.0).abs();
    return format!("{bytes:.0}").parse().unwrap_or(u64::MAX);
}

/// The nearest decimal number. The two halves are exact: only their sum rounds.
fn to_float(value: u64) -> f64 {
    let high = u32::try_from(value >> 32_u32).unwrap_or(u32::MAX);
    let low = u32::try_from(value & u64::from(u32::MAX)).unwrap_or(u32::MAX);
    return f64::from(high) * 4_294_967_296.0 + f64::from(low);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_value_that_the_user_did_not_change_stays_as_it_is_saved() {
        let saved = Prefs {
            cache_max_bytes: 1_234_567_890,
            max_delete: 50,
            mount_point: MountPoint::new("/home/me/Drive"),
            poll_interval_secs: 45,
            read_only: false,
            restart_needed: false,
            thumbnail_max_bytes: 0,
        };
        // The form shows whole gigabytes and a list of intervals.
        let shown = Prefs {
            cache_max_bytes: 1_000_000_000,
            poll_interval_secs: 30,
            ..saved.clone()
        };
        let loaded = Loaded {
            saved: saved.clone(),
            shown: shown.clone(),
        };
        assert_eq!(
            loaded.edited(shown.clone()),
            saved,
            "nothing to apply"
        );

        let form = Prefs {
            max_delete: 80,
            poll_interval_secs: 300,
            ..shown
        };
        let expected = Prefs {
            max_delete: 80,
            poll_interval_secs: 300,
            ..saved
        };
        assert_eq!(loaded.edited(form), expected);
    }

    #[test]
    fn intervals_round_to_the_closest_choice() {
        assert_eq!(INTERVALS[closest_interval(15)], 15);
        assert_eq!(INTERVALS[closest_interval(50)], 60);
        assert_eq!(INTERVALS[closest_interval(3600)], 900);
        assert_eq!(interval_label(30), "30\u{a0}s");
        assert_eq!(interval_label(300), "5\u{a0}min");
    }

    #[test]
    fn large_numbers_round_to_the_nearest_float() {
        assert_eq!(to_float(0).to_bits(), 0.0_f64.to_bits());
        assert_eq!(
            to_float(100_000).to_bits(),
            100_000.0_f64.to_bits()
        );
        assert_eq!(
            to_float(10_000_000_000).to_bits(),
            10_000_000_000.0_f64.to_bits()
        );
        // 2^53 + 1 is between two floats: the even one wins.
        assert_eq!(
            to_float(0x0020_0000_0000_0001).to_bits(),
            9_007_199_254_740_992.0_f64.to_bits()
        );
        // 2^64.
        assert_eq!(
            to_float(u64::MAX).to_bits(),
            0x43f0_0000_0000_0000
        );
    }

    #[test]
    fn sizes_out_of_range_stop_at_the_limits() {
        assert_eq!(to_bytes(1.0, -0.0), 0);
        assert_eq!(to_bytes(1.0, -0.4), 0);
        assert_eq!(to_bytes(GB, -5.0), 0);
        assert_eq!(to_bytes(1.0, 2.5), 3);
        assert_eq!(to_bytes(1.0, f64::NAN), 0);
        assert_eq!(to_bytes(1.0, f64::INFINITY), u64::MAX);
        assert_eq!(to_bytes(GB, 1e15), u64::MAX);
    }

    #[test]
    fn sizes_round_trip_through_the_form_units() {
        assert_eq!(
            to_bytes(GB, from_bytes(10_000_000_000, GB)),
            10_000_000_000
        );
        assert_eq!(to_bytes(MB, 2.5), 2_500_000);
        assert_eq!(to_bytes(MB, 0.0), 0);
    }
}
