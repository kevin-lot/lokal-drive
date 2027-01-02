//! The "Status" tab: what needs attention (conflicts, held-back deletions, failures), the
//! state of the synchronisation, and the space used.

use std::cell::Cell;
use std::cell::RefCell;
use std::rc::Rc;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use adw::prelude::*;
use gtk::glib;
use lokaldrive_api::Attention;
use lokaldrive_api::DeletionList;
use lokaldrive_api::Link;
use lokaldrive_api::Status;

use crate::availability::french;
use crate::availability::tr;
use crate::daemon::Daemon;
use crate::toast;

/// "2 min ago" changes with time only: the daemon sends a status when something changes.
const CLOCK_SECS: u32 = 30;

pub(crate) struct StatusPage {
    /// Rebuilt when what needs attention changes; absent when nothing does.
    attention: RefCell<Option<adw::PreferencesGroup>>,
    connection: adw::ActionRow,
    daemon: Daemon,
    drive: adw::ActionRow,
    kept: adw::ActionRow,
    last_sync: adw::ActionRow,
    /// Seconds since the Unix epoch, for the clock.
    last_sync_secs: Cell<Option<u64>>,
    page: adw::PreferencesPage,
    shown: RefCell<Option<Attention>>,
    space: adw::PreferencesGroup,
    sync: adw::PreferencesGroup,
    temporary: adw::ActionRow,
    to_send: adw::ActionRow,
    toasts: adw::ToastOverlay,
}

impl StatusPage {
    pub(crate) fn new(
        daemon: &Daemon,
        toasts: &adw::ToastOverlay,
    ) -> Rc<Self> {
        let sync = adw::PreferencesGroup::builder()
            .title(tr("Sync", "Synchronisation"))
            .build();
        let connection = row(tr("Connection", "Connexion"));
        let last_sync = row(tr(
            "Last check for changes",
            "Dernière vérification",
        ));
        let to_send = row(tr(
            "To send to Drive",
            "À envoyer sur Drive",
        ));
        let kept = row(tr(
            "Kept on this device",
            "Gardé sur cet appareil",
        ));
        for line in [&connection, &last_sync, &to_send, &kept] {
            sync.add(line);
        }
        let space = adw::PreferencesGroup::builder().title(tr("Space", "Espace")).build();
        let temporary = row(tr(
            "Temporary copies",
            "Copies temporaires",
        ));
        temporary.set_tooltip_text(Some(tr(
            "Files opened recently, removed first when space runs short",
            "Fichiers ouverts récemment, retirés en premier quand la place manque",
        )));
        let drive = row("Google Drive");
        space.add(&temporary);
        space.add(&drive);
        let page = adw::PreferencesPage::new();
        page.add(&sync);
        page.add(&space);
        let status_page = Rc::new(Self {
            attention: RefCell::default(),
            connection,
            daemon: daemon.clone(),
            drive,
            kept,
            last_sync,
            last_sync_secs: Cell::default(),
            page,
            shown: RefCell::default(),
            space,
            sync,
            temporary,
            to_send,
            toasts: toasts.clone(),
        });
        let weak = Rc::downgrade(&status_page);
        glib::timeout_add_seconds_local(CLOCK_SECS, move || {
            match weak.upgrade() {
                None => return glib::ControlFlow::Break,
                Some(this) => {
                    this.show_last_sync();
                    return glib::ControlFlow::Continue;
                }
            }
        });
        return status_page;
    }

    pub(crate) fn update(
        &self,
        status: &Status,
    ) {
        self.connection.set_subtitle(&connection(status));
        self.last_sync_secs.set(status.last_sync);
        self.show_last_sync();
        self.to_send.set_subtitle(&to_send(status));
        self.kept.set_subtitle(&kept(status));
        self.temporary.set_subtitle(&format!(
            "{} / {}",
            glib::format_size(status.evictable_bytes),
            glib::format_size(status.cache_max_bytes)
        ));
        self.drive.set_subtitle(
            &match (status.quota_used, status.quota_limit) {
                (Some(used), Some(limit)) => {
                    format!(
                        "{} / {}",
                        glib::format_size(used),
                        glib::format_size(limit)
                    )
                }
                (Some(used), None) => glib::format_size(used).to_string(),
                _ => tr("Unknown", "Inconnu").to_owned(),
            },
        );
        let attention = status.attention();
        if self.shown.borrow().as_ref() != Some(&attention) {
            self.show_attention(&attention);
            self.shown.replace(Some(attention));
        }
    }

    pub(crate) const fn widget(&self) -> &adw::PreferencesPage {
        return &self.page;
    }

    fn deletions_row(
        &self,
        count: usize,
        list: &DeletionList,
    ) -> adw::ActionRow {
        let row = problem_row(
            "user-trash-symbolic",
            tr(
                "More than the safety limit at once: check, then send them to the Drive trash",
                "Plus que la limite de sécurité d'un coup : vérifiez, puis envoyez-les à la corbeille Drive",
            ),
            &format!(
                "{count} {}",
                tr(
                    "deletions on hold",
                    "suppressions en attente"
                )
            ),
        );
        let send = gtk::Button::builder()
            .label(tr(
                "Send to trash",
                "Envoyer à la corbeille",
            ))
            .valign(gtk::Align::Center)
            .css_classes(["destructive-action"])
            .build();
        let daemon = self.daemon.clone();
        let shown = list.clone();
        let toasts = self.toasts.clone();
        send.connect_clicked(move |button| {
            button.set_sensitive(false);
            let button = button.clone();
            let daemon = daemon.clone();
            let confirmed = shown.clone();
            let toasts = toasts.clone();
            glib::spawn_future_local(async move {
                match daemon.confirm_deletions(&confirmed).await {
                    Err(error) => {
                        button.set_sensitive(true);
                        toast::show(&error.to_string(), &toasts);
                    }
                    Ok(()) => {}
                }
            });
        });
        row.add_suffix(&send);
        return row;
    }

    /// Starts again all that failed. The next status shows the result.
    fn retry_button(&self) -> gtk::Button {
        let retry = gtk::Button::builder()
            .label(tr("Try again", "Réessayer"))
            .valign(gtk::Align::Center)
            .build();
        let daemon = self.daemon.clone();
        let toasts = self.toasts.clone();
        retry.connect_clicked(move |button| {
            button.set_sensitive(false);
            let button = button.clone();
            let daemon = daemon.clone();
            let toasts = toasts.clone();
            glib::spawn_future_local(async move {
                let result = daemon.retry().await;
                // The same failures can come back: the button stays then.
                button.set_sensitive(true);
                match result {
                    Err(error) => toast::show(&error.to_string(), &toasts),
                    Ok(()) => {}
                }
            });
        });
        return retry;
    }

    /// Puts the "Needs attention" group on top, or removes it.
    fn show_attention(
        &self,
        attention: &Attention,
    ) {
        match self.attention.take() {
            None => {}
            Some(old) => {
                self.page.remove(&old);
            }
        }
        if attention.count() == 0 {
            return;
        }
        let group = adw::PreferencesGroup::builder()
            .title(tr("Needs attention", "À regarder"))
            .build();
        match attention.deletions_paused.zip(attention.deletions_paused_list.as_ref()) {
            None => {}
            Some((count, list)) => {
                group.add(&self.deletions_row(count, list));
            }
        }
        for copy in &attention.conflicts {
            group.add(&problem_row(
                "dialog-warning-symbolic",
                tr(
                    "Edited on both sides: both versions are kept, yours under this name",
                    "Modifié des deux côtés : les deux versions sont gardées, la vôtre sous ce nom",
                ),
                copy,
            ));
        }
        let problems = [
            (
                tr("Not sent yet:", "Pas encore envoyé :"),
                &attention.send_failures,
            ),
            (
                tr(
                    "Not downloaded yet:",
                    "Pas encore téléchargé :",
                ),
                &attention.download_failures,
            ),
        ];
        for (label, failures) in problems {
            for failure in failures {
                group.add(&problem_row(
                    "network-error-symbolic",
                    &format!("{label} {}", failure.detail(french())),
                    &failure.name,
                ));
            }
        }
        if !attention.send_failures.is_empty() || !attention.download_failures.is_empty() {
            group.set_header_suffix(Some(&self.retry_button()));
        }
        // Groups are shown in the order they were added: put this one first again.
        self.page.remove(&self.sync);
        self.page.remove(&self.space);
        self.page.add(&group);
        self.page.add(&self.sync);
        self.page.add(&self.space);
        self.attention.replace(Some(group));
    }

    fn show_last_sync(&self) {
        self.last_sync.set_subtitle(&ago(
            now_secs(),
            self.last_sync_secs.get(),
        ));
    }
}

/// "just now", "2 min ago"…
fn ago(
    now: u64,
    then: Option<u64>,
) -> String {
    let then = match then {
        None => return tr("Not yet", "Pas encore").to_owned(),
        Some(then) => then,
    };
    let elapsed = match now.saturating_sub(then) {
        0..60 => return tr("Just now", "À l'instant").to_owned(),
        secs @ 60..3600 => format!("{} min", secs.div_euclid(60)),
        secs => format!("{} h", secs.div_euclid(3600)),
    };
    if french() {
        return format!("il y a {elapsed}");
    }
    return format!("{elapsed} ago");
}

fn connection(status: &Status) -> String {
    let link = link(status);
    if !status.read_only {
        return link.to_owned();
    }
    return format!(
        "{link} · {}",
        tr("read-only", "lecture seule")
    );
}

fn kept(status: &Status) -> String {
    let all = format!(
        "{} {} · {}",
        status.pinned_files,
        tr("files", "fichiers"),
        glib::format_size(status.pinned_bytes)
    );
    if status.pinned_missing_files == 0 {
        return all;
    }
    return format!(
        "{all} · {} {} ({})",
        status.pinned_missing_files,
        tr("to download", "à télécharger"),
        glib::format_size(status.pinned_missing_bytes)
    );
}

/// The state of the link to Google.
fn link(status: &Status) -> &'static str {
    match status.link() {
        Link::Expired => {
            return tr(
                "Google login expired",
                "Connexion Google expirée",
            );
        }
        Link::Offline => return tr("Offline", "Hors ligne"),
        Link::Online => return tr("Online", "En ligne"),
        Link::Waiting => {
            return tr(
                "Waiting for the keyring",
                "En attente du trousseau",
            );
        }
    }
}

fn now_secs() -> u64 {
    return SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| return elapsed.as_secs());
}

fn problem_row(
    icon: &str,
    subtitle: &str,
    title: &str,
) -> adw::ActionRow {
    let row = adw::ActionRow::builder()
        .title(glib::markup_escape_text(title).as_str())
        .subtitle(glib::markup_escape_text(subtitle).as_str())
        .subtitle_lines(2)
        .build();
    row.add_prefix(&gtk::Image::from_icon_name(icon));
    return row;
}

fn row(title: &str) -> adw::ActionRow {
    return adw::ActionRow::builder().title(title).build();
}

fn to_send(status: &Status) -> String {
    match status.pending() {
        0 => {
            return tr(
                "Nothing, all sent",
                "Rien, tout est envoyé",
            )
            .to_owned();
        }
        1 => {
            return format!(
                "{} ({})",
                tr("1 change", "1 modification"),
                glib::format_size(status.pending_upload_bytes)
            );
        }
        n => {
            return format!(
                "{n} {} ({})",
                tr("changes", "modifications"),
                glib::format_size(status.pending_upload_bytes)
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pending_changes_and_kept_files_are_summed_up() {
        let status = Status {
            pending_deletions: 1,
            pending_uploads: 2,
            pinned_files: 10,
            pinned_missing_files: 3,
            ..Status::default()
        };
        assert!(to_send(&status).starts_with('3'));
        assert!(kept(&status).starts_with("10 "));
        assert!(kept(&status).contains("3 "));
        assert!(to_send(&Status::default()).contains(tr("all sent", "tout est envoyé")));
    }

    #[test]
    fn times_are_relative() {
        // Tests run with the build environment's locale: compare in both languages.
        let now = 10_000;
        assert_eq!(
            ago(now, None),
            tr("Not yet", "Pas encore")
        );
        assert_eq!(
            ago(now, Some(now - 5)),
            tr("Just now", "À l'instant")
        );
        assert_eq!(
            ago(now, Some(now - 125)),
            tr("2 min ago", "il y a 2 min")
        );
        assert_eq!(
            ago(now, Some(now - 7300)),
            tr("2 h ago", "il y a 2 h")
        );
    }
}
