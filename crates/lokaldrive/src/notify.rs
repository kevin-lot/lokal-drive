//! Desktop notifications for what needs the user's attention: conflicts, held-back deletions,
//! changes or pinned files that cannot be synchronised. Quiet otherwise.

use std::collections::{HashMap, HashSet};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};

use futures_util::StreamExt as _;
use zbus::Variant as Value;
use zbus::proxy;

/// Action key of the "Sign in again" button; "default" is a click on the notification itself.
const LOGIN_ACTIONS: [&str; 2] = ["default", "login"];

/// What the notifier compares between two checks.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Snapshot {
    pub conflicts: Vec<String>,
    pub deletions_paused: Option<usize>,
    /// Google revoked the login (7 days in Testing mode, or access removed).
    pub login_expired: bool,
    pub pin_failures: usize,
    pub upload_failures: usize,
}

/// A notification to show.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Event {
    pub summary: String,
    pub body: String,
    /// Offers a button that starts `lokaldrive login`.
    pub login: bool,
}

impl Event {
    fn new(summary: String, body: String) -> Self {
        Self {
            summary,
            body,
            login: false,
        }
    }
}

/// Sends notifications; failures (no notification server) are only logged.
pub struct Notifier {
    proxy: Option<NotificationsProxy<'static>>,
    fr: bool,
    /// Notifications whose click starts a login.
    login_ids: Arc<Mutex<HashSet<u32>>>,
}

impl Notifier {
    pub async fn new(connection: &zbus::Connection) -> Self {
        let proxy = NotificationsProxy::new(connection).await.ok();
        Self {
            proxy,
            fr: french(),
            login_ids: Arc::default(),
        }
    }

    /// Starts `lokaldrive login` when a login notification is clicked. Runs until the bus closes.
    pub async fn handle_actions(&self) {
        let Some(proxy) = &self.proxy else { return };
        let mut actions = match proxy.receive_action_invoked().await {
            Ok(actions) => actions,
            Err(e) => {
                tracing::debug!("cannot follow notification actions: {e}");
                return;
            }
        };
        let mut login: Option<Child> = None;
        while let Some(signal) = actions.next().await {
            let Ok(args) = signal.args() else { continue };
            let ours = self.login_ids.lock().expect("ids").contains(&args.id);
            if ours && LOGIN_ACTIONS.contains(&args.action_key) {
                start_login(&mut login);
            }
        }
    }

    /// The buttons of a notification: "Sign in again" for an expired login, none otherwise.
    fn actions(&self, login: bool) -> Vec<&'static str> {
        if !login {
            return Vec::new();
        }
        let sign_in = pick(self.fr, "Sign in again", "Se reconnecter");
        vec!["default", sign_in, "login", sign_in]
    }

    pub async fn report(&self, before: &Snapshot, now: &Snapshot) {
        for event in events(before, now, self.fr) {
            let actions = self.actions(event.login);
            if let Some(id) = self.send_with(&event.summary, &event.body, &actions).await
                && event.login
            {
                self.login_ids.lock().expect("ids").insert(id);
            }
        }
    }

    /// The daemon stopped because its folder was ejected from the file manager.
    pub async fn ejected(&self) {
        self.send(
            pick(self.fr, "Lokal Drive stopped", "Lokal Drive arrêté"),
            pick(
                self.fr,
                "The folder was ejected. Start Lokal Drive again from the applications menu.",
                "Le dossier a été éjecté. Relancez Lokal Drive depuis le menu des applications.",
            ),
        )
        .await;
    }

    async fn send(&self, summary: &str, body: &str) {
        self.send_with(summary, body, &[]).await;
    }

    /// Shows a notification; its id, when shown.
    async fn send_with(&self, summary: &str, body: &str, actions: &[&str]) -> Option<u32> {
        tracing::info!("{summary}: {body}");
        let proxy = self.proxy.as_ref()?;
        match proxy
            .notify(
                "Lokal Drive",
                0,
                "folder-remote",
                summary,
                body,
                actions,
                &HashMap::new(),
                -1,
            )
            .await
        {
            Ok(id) => Some(id),
            Err(e) => {
                tracing::debug!("cannot show a notification: {e}");
                None
            }
        }
    }
}

#[proxy(
    interface = "org.freedesktop.Notifications",
    default_service = "org.freedesktop.Notifications",
    default_path = "/org/freedesktop/Notifications"
)]
trait Notifications {
    #[allow(clippy::too_many_arguments)] // the freedesktop specification
    fn notify(
        &self,
        app_name: &str,
        replaces_id: u32,
        app_icon: &str,
        summary: &str,
        body: &str,
        actions: &[&str],
        hints: &HashMap<&str, Value<'_>>,
        expire_timeout: i32,
    ) -> zbus::Result<u32>;

    #[zbus(signal)]
    fn action_invoked(&self, id: u32, action_key: &str) -> zbus::Result<()>;
}

pub(crate) fn french() -> bool {
    ["LC_ALL", "LC_MESSAGES", "LANG", "LANGUAGE"]
        .iter()
        .filter_map(|v| std::env::var(v).ok())
        .find(|v| !v.is_empty())
        .is_some_and(|v| v.starts_with("fr"))
}

/// The French value when `fr`, the English one otherwise.
pub(crate) fn pick<T>(fr: bool, en: T, fr_value: T) -> T {
    if fr {
        return fr_value;
    }
    en
}

/// Notifications warranted by the change from `before` to `now`.
#[must_use]
pub fn events(before: &Snapshot, now: &Snapshot, fr: bool) -> Vec<Event> {
    let t = |en: &str, fr_text: &str| pick(fr, en, fr_text).to_owned();
    let mut out = Vec::new();
    for copy in now
        .conflicts
        .iter()
        .filter(|c| !before.conflicts.contains(c))
    {
        out.push(Event::new(
            t("Edited on both sides", "Modifié des deux côtés"),
            pick(
                fr,
                format!("Both versions are kept. Yours is in “{copy}”."),
                format!("Les deux versions sont gardées. La vôtre est dans « {copy} »."),
            ),
        ));
    }
    if let (None, Some(count)) = (before.deletions_paused, now.deletions_paused) {
        out.push(Event::new(
            pick(
                fr,
                format!("{count} deletions on hold"),
                format!("{count} suppressions en attente"),
            ),
            t(
                "Run `lokaldrive resume --confirm` to send them to the Drive trash.",
                "Lancez `lokaldrive resume --confirm` pour les envoyer à la corbeille Drive.",
            ),
        ));
    }
    if !before.login_expired && now.login_expired {
        out.push(Event {
            login: true,
            ..Event::new(
                t("Google login expired", "Connexion Google expirée"),
                t(
                    "Sign in again to resume syncing. Nothing is lost meanwhile.",
                    "Reconnectez-vous pour reprendre la synchronisation. Rien n'est perdu en attendant.",
                ),
            )
        });
    }
    if before.upload_failures == 0 && now.upload_failures > 0 {
        out.push(Event::new(
            t(
                "Changes not on Drive yet",
                "Modifications pas encore sur Drive",
            ),
            t(
                "They will be retried. Details: `lokaldrive status`.",
                "Elles seront renvoyées. Détails : `lokaldrive status`.",
            ),
        ));
    }
    if before.pin_failures == 0 && now.pin_failures > 0 {
        out.push(Event::new(
            t(
                "Pinned files not downloaded",
                "Fichiers épinglés non téléchargés",
            ),
            t(
                "They will be retried. Details: `lokaldrive status`.",
                "Nouvel essai bientôt. Détails : `lokaldrive status`.",
            ),
        ));
    }
    out
}

/// Runs `lokaldrive login`, which opens the browser; at most one at a time. The daemon picks
/// up the new login by itself.
fn start_login(running: &mut Option<Child>) {
    if let Some(child) = running
        && matches!(child.try_wait(), Ok(None))
    {
        tracing::info!("a login is already waiting for the browser");
        return;
    }
    let program = std::env::current_exe()
        .ok()
        .filter(|p| p.exists())
        .unwrap_or_else(|| "lokaldrive".into());
    match Command::new(program)
        .arg("login")
        .stdin(Stdio::null())
        .spawn()
    {
        Ok(child) => *running = Some(child),
        Err(e) => tracing::warn!("cannot start `lokaldrive login`: {e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_new_problems_are_notified() {
        let quiet = Snapshot::default();
        assert_eq!(events(&quiet, &quiet, false), []);

        let troubled = Snapshot {
            conflicts: vec!["a (conflict x).txt".into()],
            deletions_paused: Some(60),
            login_expired: true,
            pin_failures: 1,
            upload_failures: 2,
        };
        let first = events(&quiet, &troubled, false);
        assert_eq!(first.len(), 5);
        let login: Vec<_> = first.iter().filter(|e| e.login).collect();
        assert_eq!(login.len(), 1);
        assert_eq!(login[0].summary, "Google login expired");
        assert!(first[0].body.contains("a (conflict x).txt"));
        assert!(first[1].summary.contains("60"));
        // The same situation is not notified again.
        assert_eq!(events(&troubled, &troubled, false), []);

        let another = Snapshot {
            conflicts: vec!["b (conflict x).txt".into(), "a (conflict x).txt".into()],
            ..troubled.clone()
        };
        let next = events(&troubled, &another, true);
        assert_eq!(next.len(), 1);
        assert!(next[0].body.contains("b (conflict x).txt"));
        assert!(next[0].summary.contains("Modifié"));
        assert!(!next[0].login);
    }
}
