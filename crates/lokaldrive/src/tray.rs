//! The icon in the system tray (`StatusNotifierItem`). GNOME shows it with `AppIndicator`.
//! The daemon owns it because the daemon always runs: a click opens the window.

use std::env;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::thread;

use ksni::TrayMethods as _;
use lokaldrive_api::Link;
use lokaldrive_api::Status;
use lokaldrive_paths::MountPoint;
use tokio::sync::watch;

use crate::notify::french;
use crate::notify::pick;
use crate::tasks::Stop;
use crate::tasks::Task;

/// Shows the icon and keeps it up to date. At login, the tray host often starts after the service:
/// the icon then waits for the host. Other errors, for example no session bus, are only logged.
pub(crate) struct TrayIcon {
    pub mount_point: MountPoint,
    pub status: watch::Receiver<Arc<Status>>,
}

impl Task for TrayIcon {
    fn name(&self) -> &'static str {
        return "tray";
    }

    async fn run(mut self) -> Option<Stop> {
        // No icon before the first state: it would show a state that is not true.
        if self.status.changed().await.is_err() {
            return None;
        }
        let tray = Tray {
            fr: french(),
            mount_point: self.mount_point,
            status: Arc::clone(&self.status.borrow_and_update()),
        };
        let handle = match tray.assume_sni_available(true).spawn().await {
            Err(error) => {
                tracing::info!("no system tray: {error}");
                return None;
            }
            Ok(handle) => handle,
        };
        while self.status.changed().await.is_ok() {
            let now = Arc::clone(&self.status.borrow_and_update());
            // It sends only what changes on the screen.
            handle.update(move |shown| shown.status = now).await;
        }
        return None;
    }
}

struct Tray {
    fr: bool,
    mount_point: MountPoint,
    status: Arc<Status>,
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
                label: summary(self.fr, &self.status),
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
        if needs_attention(&self.status) {
            return ksni::Status::NeedsAttention;
        }
        return ksni::Status::Active;
    }

    fn title(&self) -> String {
        return "Lokal Drive".to_owned();
    }

    fn tool_tip(&self) -> ksni::ToolTip {
        return ksni::ToolTip {
            description: summary(self.fr, &self.status),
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

const fn link_text(
    fr: bool,
    link: Link,
) -> &'static str {
    match (link, fr) {
        (Link::Expired, false) => return "Google login expired: open Lokal Drive to sign in again",
        (Link::Expired, true) => return "Connexion Google expirée : ouvrez Lokal Drive pour vous reconnecter",
        (Link::Offline, false) => return "Offline",
        (Link::Offline, true) => return "Hors ligne",
        (Link::Online, false) => return "Online",
        (Link::Online, true) => return "En ligne",
        (Link::Waiting, false) => return "Waiting for the keyring",
        (Link::Waiting, true) => return "En attente du trousseau",
    }
}

fn needs_attention(status: &Status) -> bool {
    return status.link() == Link::Expired || status.attention().count() > 0;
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

/// One line for the menu and the tooltip.
fn summary(
    fr: bool,
    status: &Status,
) -> String {
    let link = link_text(fr, status.link());
    // Nothing else matters until the user signs in again.
    if status.link() == Link::Expired {
        return link.to_owned();
    }
    let pending = match (status.pending(), fr) {
        (0, false) => "all sent".to_owned(),
        (0, true) => "tout est envoyé".to_owned(),
        (1, false) => "1 change to send".to_owned(),
        (1, true) => "1 modification à envoyer".to_owned(),
        (count, false) => format!("{count} changes to send"),
        (count, true) => format!("{count} modifications à envoyer"),
    };
    let problems = match (status.attention().count(), fr) {
        (0, _) => String::new(),
        (count, true) => format!(" · {count} à regarder"),
        (count, false) => format!(" · {count} to look at"),
    };
    return format!("{link} · {pending}{problems}");
}

#[cfg(test)]
mod tests {
    use lokaldrive_api::Login;

    use super::*;

    #[test]
    fn the_summary_tells_the_link_the_changes_and_problems() {
        let quiet = Status {
            online: true,
            ..Status::default()
        };
        assert_eq!(
            summary(false, &quiet),
            "Online · all sent"
        );
        assert_eq!(
            summary(true, &quiet),
            "En ligne · tout est envoyé"
        );
        assert!(!needs_attention(&quiet));

        let busy = Status {
            conflicts: vec!["a (conflict).txt".to_owned()],
            deletions_paused: Some(60),
            pending_uploads: 3,
            ..Status::default()
        };
        assert_eq!(
            summary(false, &busy),
            "Offline · 3 changes to send · 2 to look at"
        );
        assert!(needs_attention(&busy));

        let expired = Status {
            login: Login::Expired,
            ..Status::default()
        };
        assert!(summary(true, &expired).starts_with("Connexion Google expirée"));
        assert!(needs_attention(&expired));
    }
}
