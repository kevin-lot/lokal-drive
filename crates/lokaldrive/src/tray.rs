//! The icon in the system tray (`StatusNotifierItem`). GNOME shows it with `AppIndicator`.
//! The daemon owns it because the daemon always runs: a click opens the window.

use std::env;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::thread;

use ksni::TrayMethods as _;
use lokaldrive_api::Login;
use lokaldrive_core::api::RemoteDrive as _;
use lokaldrive_core::pins::PinKeeper;
use lokaldrive_core::store::Store;
use lokaldrive_core::store::locked;
use lokaldrive_core::upload::Uploader;
use lokaldrive_gdrive::files::DriveClient;
use lokaldrive_paths::MountPoint;
use tokio::sync::watch;

use crate::dbus;
use crate::dbus::SyncState;
use crate::notify::french;
use crate::notify::pick;
use crate::tasks::Stop;
use crate::tasks::Task;

/// Shows the icon and keeps it up to date. At login, the tray host often starts after the service:
/// the icon then waits for the host. Other errors, for example no session bus, are only logged.
pub(crate) struct TrayIcon {
    pub keeper: Arc<PinKeeper<DriveClient>>,
    pub mount_point: MountPoint,
    pub remote: Arc<DriveClient>,
    pub store: Arc<Mutex<Store>>,
    pub sync: Arc<Mutex<SyncState>>,
    /// Changes after each batch of events (`events.rs`).
    pub updated: watch::Receiver<()>,
    pub uploader: Option<Arc<Uploader<DriveClient>>>,
}

impl Task for TrayIcon {
    fn name(&self) -> &'static str {
        return "tray";
    }

    async fn run(mut self) -> Option<Stop> {
        let tray = Tray {
            fr: french(),
            mount_point: self.mount_point.clone(),
            state: State::default(),
        };
        let handle = match tray.assume_sni_available(true).spawn().await {
            Err(error) => {
                tracing::info!("no system tray: {error}");
                return None;
            }
            Ok(handle) => handle,
        };
        let mut shown = None;
        loop {
            let state = read(&self);
            if shown.as_ref() != Some(&state) {
                let next = state.clone();
                handle.update(move |shown_tray| shown_tray.state = next).await;
                shown = Some(state);
            }
            if self.updated.changed().await.is_err() {
                return None;
            }
        }
    }
}

/// What the icon shows.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct State {
    /// Conflicts, failures, held-back deletions: something in the window's Status tab.
    pub attention: usize,
    pub login_expired: bool,
    pub online: bool,
    pub pending: u64,
    pub waiting_for_keyring: bool,
}

impl State {
    /// One line for the menu and the tooltip.
    #[must_use = "it only builds the text to show"]
    pub(crate) fn summary(
        &self,
        fr: bool,
    ) -> String {
        if self.login_expired {
            return pick(
                "Google login expired: open Lokal Drive to sign in again",
                fr,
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
            (count, false) => format!("{count} changes to send"),
            (count, true) => format!("{count} modifications à envoyer"),
        };
        let problems = match (self.attention, fr) {
            (0, _) => String::new(),
            (count, true) => format!(" · {count} à regarder"),
            (count, false) => format!(" · {count} to look at"),
        };
        return format!("{link} · {pending}{problems}");
    }

    /// The state of the link to Google, the login aside.
    fn link(
        &self,
        fr: bool,
    ) -> &'static str {
        if self.waiting_for_keyring {
            return pick(
                "Waiting for the keyring",
                fr,
                "En attente du trousseau",
            );
        }
        if self.online {
            return pick("Online", fr, "En ligne");
        }
        return pick("Offline", fr, "Hors ligne");
    }

    const fn needs_attention(&self) -> bool {
        return self.login_expired || self.attention > 0;
    }
}

struct Tray {
    fr: bool,
    mount_point: MountPoint,
    state: State,
}

impl Tray {
    fn open_folder(&self) {
        let mut command = Command::new("xdg-open");
        command.arg(self.mount_point.as_path());
        spawn(command);
    }

    fn open_window() {
        let program = env::current_exe()
            .ok()
            .map(|exe| return exe.with_file_name("lokaldrive-gui"))
            .filter(|path| return path.exists())
            .unwrap_or_else(|| return PathBuf::from("lokaldrive-gui"));
        spawn(Command::new(program));
    }

    fn text(
        &self,
        en: &str,
        fr: &str,
    ) -> String {
        return pick(en, self.fr, fr).to_owned();
    }
}

impl ksni::Tray for Tray {
    fn activate(
        &mut self,
        _x: i32,
        _y: i32,
    ) {
        Self::open_window();
    }

    fn attention_icon_name(&self) -> String {
        return "dialog-warning-symbolic".to_owned();
    }

    fn category(&self) -> ksni::Category {
        return ksni::Category::ApplicationStatus;
    }

    fn icon_name(&self) -> String {
        return "folder-remote-symbolic".to_owned();
    }

    fn id(&self) -> String {
        return "lokaldrive".to_owned();
    }

    fn menu(&self) -> Vec<ksni::MenuItem<Self>> {
        use ksni::menu::StandardItem;
        return vec![
            StandardItem {
                enabled: false,
                label: self.state.summary(self.fr),
                ..StandardItem::default()
            }
            .into(),
            ksni::MenuItem::Separator,
            StandardItem {
                activate: Box::new(|_: &mut Self| Self::open_window()),
                icon_name: "folder-remote-symbolic".to_owned(),
                label: self.text("Open Lokal Drive", "Ouvrir Lokal Drive"),
                ..StandardItem::default()
            }
            .into(),
            StandardItem {
                activate: Box::new(|tray: &mut Self| tray.open_folder()),
                icon_name: "folder-open-symbolic".to_owned(),
                label: self.text(
                    "Open the Drive folder",
                    "Ouvrir le dossier Drive",
                ),
                ..StandardItem::default()
            }
            .into(),
        ];
    }

    fn status(&self) -> ksni::Status {
        if self.state.needs_attention() {
            return ksni::Status::NeedsAttention;
        }
        return ksni::Status::Active;
    }

    fn title(&self) -> String {
        return "Lokal Drive".to_owned();
    }

    fn tool_tip(&self) -> ksni::ToolTip {
        return ksni::ToolTip {
            description: self.state.summary(self.fr),
            title: "Lokal Drive".to_owned(),
            ..ksni::ToolTip::default()
        };
    }

    fn watcher_offline(
        &self,
        reason: ksni::OfflineReason,
    ) -> bool {
        tracing::info!("no tray host yet, the icon waits for it: {reason:?}");
        return true;
    }

    fn watcher_online(&self) {
        tracing::info!("tray host ready: the icon shows");
    }
}

fn read(sources: &TrayIcon) -> State {
    let uploads = sources
        .uploader
        .as_ref()
        .map_or_default(|uploader| return uploader.report());
    let pending = match locked(&sources.store, |store| {
        return store.pending_stats();
    }) {
        Err(error) => {
            tracing::warn!("cannot read the pending changes: {error}");
            0
        }
        Ok(stats) => dbus::pending_count(&stats),
    };
    let attention = [
        uploads.conflicts.len(),
        uploads.failures.len(),
        usize::from(uploads.deletions_paused.is_some()),
        sources.keeper.report().failures.len(),
    ];
    let login = sources.sync.lock().unwrap_or_else(PoisonError::into_inner).login();
    return State {
        attention: attention.into_iter().sum(),
        login_expired: login == Login::Expired,
        online: sources.remote.connectivity().is_online(),
        pending,
        waiting_for_keyring: login == Login::Waiting,
    };
}

/// Starts `command` and reaps it in the background.
fn spawn(mut command: Command) {
    match command.spawn() {
        Err(error) => tracing::warn!("cannot start {command:?}: {error}"),
        Ok(mut child) => {
            thread::spawn(move || match child.wait() {
                Err(error) => {
                    tracing::debug!("cannot wait for a program: {error}");
                }
                Ok(_) => {}
            });
        }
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
        assert_eq!(
            quiet.summary(false),
            "Online · all sent"
        );
        assert_eq!(
            quiet.summary(true),
            "En ligne · tout est envoyé"
        );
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
        assert!(expired.summary(true).starts_with("Connexion Google expirée"));
        assert!(expired.needs_attention());
    }
}
