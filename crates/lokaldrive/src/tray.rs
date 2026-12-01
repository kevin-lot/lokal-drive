//! The icon in the system tray (`StatusNotifierItem`): shown by KDE, Cinnamon and others, and
//! by GNOME with the `AppIndicator` extension. It belongs to the daemon, which always runs: a
//! click opens the window; the menu opens the window or the folder, and tells the state.

use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ksni::TrayMethods as _;
use lokaldrive_core::Store;
use lokaldrive_core::pins::PinKeeper;
use lokaldrive_core::upload::Uploader;
use lokaldrive_gdrive::DriveClient;

use crate::dbus::SyncState;
use crate::notify::{french, pick};

/// What the icon shows.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct State {
    /// Conflicts, failures, held-back deletions: something in the window's Status tab.
    pub attention: usize,
    pub login_expired: bool,
    pub online: bool,
    pub pending: u64,
    pub waiting_for_keyring: bool,
}

impl State {
    /// One line for the menu and the tooltip.
    #[must_use]
    pub fn summary(&self, fr: bool) -> String {
        if self.login_expired {
            return pick(
                fr,
                "Google login expired: open Lokal Drive to sign in again",
                "Connexion Google expirée : ouvrez Lokal Drive pour vous reconnecter",
            )
            .to_owned();
        }
        let link = self.link(fr);
        let pending = match (self.pending, fr) {
            (0, false) => "all sent".to_owned(),
            (0, true) => "tout est envoyé".to_owned(),
            (1, false) => "1 change to send".to_owned(),
            (1, true) => "1 modification à envoyer".to_owned(),
            (n, false) => format!("{n} changes to send"),
            (n, true) => format!("{n} modifications à envoyer"),
        };
        let problems = match (self.attention, fr) {
            (0, _) => String::new(),
            (n, true) => format!(" · {n} à regarder"),
            (n, false) => format!(" · {n} to look at"),
        };
        format!("{link} · {pending}{problems}")
    }

    /// The state of the link to Google, the login aside.
    fn link(&self, fr: bool) -> &'static str {
        if self.waiting_for_keyring {
            return pick(fr, "Waiting for the keyring", "En attente du trousseau");
        }
        if self.online {
            return pick(fr, "Online", "En ligne");
        }
        pick(fr, "Offline", "Hors ligne")
    }

    fn needs_attention(&self) -> bool {
        self.login_expired || self.attention > 0
    }
}

struct Tray {
    fr: bool,
    mount_point: PathBuf,
    state: State,
}

impl Tray {
    fn open_window() {
        let program = std::env::current_exe()
            .ok()
            .map(|exe| exe.with_file_name("lokaldrive-gui"))
            .filter(|p| p.exists())
            .unwrap_or_else(|| PathBuf::from("lokaldrive-gui"));
        spawn(Command::new(program));
    }

    fn open_folder(&self) {
        let mut command = Command::new("xdg-open");
        command.arg(&self.mount_point);
        spawn(command);
    }

    fn t(&self, en: &str, fr: &str) -> String {
        pick(self.fr, en, fr).to_owned()
    }
}

/// Starts `command` and reaps it in the background.
fn spawn(mut command: Command) {
    match command.spawn() {
        Ok(mut child) => {
            std::thread::spawn(move || child.wait());
        }
        Err(e) => tracing::warn!("cannot start {command:?}: {e}"),
    }
}

impl ksni::Tray for Tray {
    fn id(&self) -> String {
        "lokaldrive".to_owned()
    }

    fn title(&self) -> String {
        "Lokal Drive".to_owned()
    }

    fn category(&self) -> ksni::Category {
        ksni::Category::ApplicationStatus
    }

    fn icon_name(&self) -> String {
        "folder-remote-symbolic".to_owned()
    }

    fn attention_icon_name(&self) -> String {
        "dialog-warning-symbolic".to_owned()
    }

    fn status(&self) -> ksni::Status {
        if self.state.needs_attention() {
            return ksni::Status::NeedsAttention;
        }
        ksni::Status::Active
    }

    fn tool_tip(&self) -> ksni::ToolTip {
        ksni::ToolTip {
            title: "Lokal Drive".to_owned(),
            description: self.state.summary(self.fr),
            ..ksni::ToolTip::default()
        }
    }

    fn activate(&mut self, _x: i32, _y: i32) {
        Self::open_window();
    }

    fn menu(&self) -> Vec<ksni::MenuItem<Self>> {
        use ksni::menu::StandardItem;
        vec![
            StandardItem {
                label: self.state.summary(self.fr),
                enabled: false,
                ..StandardItem::default()
            }
            .into(),
            ksni::MenuItem::Separator,
            StandardItem {
                label: self.t("Open Lokal Drive", "Ouvrir Lokal Drive"),
                icon_name: "folder-remote-symbolic".to_owned(),
                activate: Box::new(|_: &mut Self| Self::open_window()),
                ..StandardItem::default()
            }
            .into(),
            StandardItem {
                label: self.t("Open the Drive folder", "Ouvrir le dossier Drive"),
                icon_name: "folder-open-symbolic".to_owned(),
                activate: Box::new(|tray: &mut Self| tray.open_folder()),
                ..StandardItem::default()
            }
            .into(),
        ]
    }
}

/// What the tray reads, every few seconds.
pub struct Sources {
    pub keeper: Arc<PinKeeper<DriveClient>>,
    pub mount_point: PathBuf,
    pub store: Arc<Mutex<Store>>,
    pub sync: Arc<Mutex<SyncState>>,
    pub uploader: Option<Arc<Uploader<DriveClient>>>,
}

/// Shows the icon and keeps it up to date; without a tray host, it just logs it once.
pub async fn run(sources: Sources) {
    let tray = Tray {
        fr: french(),
        mount_point: sources.mount_point.clone(),
        state: State::default(),
    };
    let handle = match tray.spawn().await {
        Ok(handle) => handle,
        Err(e) => {
            tracing::info!("no system tray: {e}");
            return;
        }
    };
    let mut ticker = tokio::time::interval(Duration::from_secs(5));
    let mut shown = None;
    loop {
        ticker.tick().await;
        let state = read(&sources);
        if shown.as_ref() != Some(&state) {
            let next = state.clone();
            handle.update(move |tray| tray.state = next).await;
            shown = Some(state);
        }
    }
}

fn read(sources: &Sources) -> State {
    let uploads = sources
        .uploader
        .as_ref()
        .map(|u| u.report())
        .unwrap_or_default();
    let pending = sources
        .store
        .lock()
        .expect("store mutex poisoned")
        .pending_stats()
        .map_or(0, |p| p.folders + p.uploads + p.renames + p.deletions);
    let sync = sources.sync.lock().expect("sync mutex poisoned");
    let error = sync.last_error.as_deref().unwrap_or_default();
    State {
        attention: uploads.conflicts.len()
            + uploads.failures.len()
            + usize::from(uploads.deletions_paused.is_some())
            + sources.keeper.report().failures.len(),
        login_expired: error.contains("invalid_grant"),
        online: sync.online,
        pending,
        waiting_for_keyring: error.contains(crate::keyring::WAITING),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_summary_tells_the_link_the_changes_and_problems() {
        let quiet = State {
            online: true,
            ..State::default()
        };
        assert_eq!(quiet.summary(false), "Online · all sent");
        assert_eq!(quiet.summary(true), "En ligne · tout est envoyé");
        assert!(!quiet.needs_attention());

        let busy = State {
            attention: 2,
            pending: 3,
            ..State::default()
        };
        assert_eq!(
            busy.summary(false),
            "Offline · 3 changes to send · 2 to look at"
        );
        assert!(busy.needs_attention());

        let expired = State {
            login_expired: true,
            ..State::default()
        };
        assert!(
            expired
                .summary(true)
                .starts_with("Connexion Google expirée")
        );
        assert!(expired.needs_attention());
    }
}
