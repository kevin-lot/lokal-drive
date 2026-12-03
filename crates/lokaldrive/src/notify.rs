//! Desktop notifications for what needs the user's attention: conflicts, held-back deletions,
//! changes or pinned files that cannot be synchronised. Quiet otherwise.

use std::collections::{HashMap, HashSet};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, PoisonError};

use futures_util::StreamExt as _;
use zbus::Variant as Value;
use zbus::proxy;

/// Action key of the "Sign in again" button; "default" is a click on the notification itself.
const LOGIN_ACTIONS: [&str; 2] = ["default", "login"];

/// A notification to show.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Event {
    pub body: String,
    /// Offers a button that starts `lokaldrive login`.
    pub login: bool,
    pub summary: String,
}

impl Event {
    fn new(body: String, summary: String) -> Self {
        Self {
            body,
            login: false,
            summary,
        }
    }
}

/// Sends notifications; failures (no notification server) are only logged.
pub struct Notifier {
    fr: bool,
    /// Notifications whose click starts a login.
    login_ids: Arc<Mutex<HashSet<u32>>>,
    /// The server reads markup in the body (`body-markup`).
    markup: bool,
    proxy: Option<NotificationsProxy<'static>>,
}

impl Notifier {
    /// The daemon stopped because its folder was ejected from the file manager.
    pub async fn ejected(&self) {
        self.send(
            pick(
                "The folder was ejected. Start Lokal Drive again from the applications menu.",
                self.fr,
                "Le dossier a été éjecté. Relancez Lokal Drive depuis le menu des applications.",
            ),
            pick("Lokal Drive stopped", self.fr, "Lokal Drive arrêté"),
        )
        .await;
    }

    /// Starts `lokaldrive login` when a login notification is clicked. Runs until the bus closes.
    pub async fn handle_actions(&self) {
        let proxy = match &self.proxy {
            None => return,
            Some(proxy) => proxy,
        };
        let mut actions = match proxy.receive_action_invoked().await {
            Err(e) => {
                tracing::debug!("cannot follow notification actions: {e}");
                return;
            }
            Ok(actions) => actions,
        };
        let mut login: Option<Child> = None;
        while let Some(signal) = actions.next().await {
            let args = match signal.args() {
                Err(_) => continue,
                Ok(args) => args,
            };
            let ours = self
                .login_ids
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .contains(&args.id);
            if ours && LOGIN_ACTIONS.contains(&args.action_key) {
                start_login(&mut login);
            }
        }
    }

    pub async fn new(connection: &zbus::Connection) -> Self {
        let proxy = NotificationsProxy::new(connection).await.ok();
        let markup = match &proxy {
            None => false,
            Some(proxy) => proxy
                .get_capabilities()
                .await
                .is_ok_and(|capabilities| capabilities.iter().any(|c| c == "body-markup")),
        };
        Self {
            fr: french(),
            login_ids: Arc::default(),
            markup,
            proxy,
        }
    }

    pub async fn report(&self, before: &Snapshot, now: &Snapshot) {
        for event in events(before, self.fr, now) {
            let actions = self.actions(event.login);
            if let Some(id) = self.send_with(&actions, &event.body, &event.summary).await
                && event.login
            {
                self.login_ids
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .insert(id);
            }
        }
    }

    /// The buttons of a notification: "Sign in again" for an expired login, none otherwise.
    fn actions(&self, login: bool) -> Vec<&'static str> {
        if !login {
            return Vec::new();
        }
        let sign_in = pick("Sign in again", self.fr, "Se reconnecter");
        vec!["default", sign_in, "login", sign_in]
    }

    async fn send(&self, body: &str, summary: &str) {
        self.send_with(&[], body, summary).await;
    }

    /// Shows a notification; its id, when shown.
    async fn send_with(&self, actions: &[&str], body: &str, summary: &str) -> Option<u32> {
        tracing::info!("{summary}: {body}");
        let proxy = self.proxy.as_ref()?;
        let body = body_text(body, self.markup);
        match proxy
            .notify(
                "Lokal Drive",
                0,
                "folder-remote",
                summary,
                &body,
                actions,
                &HashMap::new(),
                -1,
            )
            .await
        {
            Err(e) => {
                tracing::debug!("cannot show a notification: {e}");
                None
            }
            Ok(id) => Some(id),
        }
    }
}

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

#[proxy(
    interface = "org.freedesktop.Notifications",
    default_service = "org.freedesktop.Notifications",
    default_path = "/org/freedesktop/Notifications"
)]
trait Notifications {
    fn get_capabilities(&self) -> zbus::Result<Vec<String>>;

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

/// Notifications warranted by the change from `before` to `now`.
#[must_use]
pub fn events(before: &Snapshot, fr: bool, now: &Snapshot) -> Vec<Event> {
    let t = |en: &str, fr_text: &str| pick(en, fr, fr_text).to_owned();
    let mut out = Vec::new();
    for copy in now
        .conflicts
        .iter()
        .filter(|c| !before.conflicts.contains(c))
    {
        out.push(Event::new(
            pick(
                format!("Both versions are kept. Yours is in “{copy}”."),
                fr,
                format!("Les deux versions sont gardées. La vôtre est dans « {copy} »."),
            ),
            t("Edited on both sides", "Modifié des deux côtés"),
        ));
    }
    if let (None, Some(count)) = (before.deletions_paused, now.deletions_paused) {
        out.push(Event::new(
            t(
                "Run `lokaldrive resume --confirm` to send them to the Drive trash.",
                "Lancez `lokaldrive resume --confirm` pour les envoyer à la corbeille Drive.",
            ),
            pick(
                format!("{count} deletions on hold"),
                fr,
                format!("{count} suppressions en attente"),
            ),
        ));
    }
    if !before.login_expired && now.login_expired {
        out.push(Event {
            login: true,
            ..Event::new(t(
                    "Sign in again to resume syncing. Nothing is lost meanwhile.",
                    "Reconnectez-vous pour reprendre la synchronisation. Rien n'est perdu en attendant.",
                ), t("Google login expired", "Connexion Google expirée"))
        });
    }
    if before.upload_failures == 0 && now.upload_failures > 0 {
        out.push(Event::new(
            t(
                "They will be retried. Details: `lokaldrive status`.",
                "Elles seront renvoyées. Détails : `lokaldrive status`.",
            ),
            t(
                "Changes not on Drive yet",
                "Modifications pas encore sur Drive",
            ),
        ));
    }
    if before.pin_failures == 0 && now.pin_failures > 0 {
        out.push(Event::new(
            t(
                "They will be retried. Details: `lokaldrive status`.",
                "Nouvel essai bientôt. Détails : `lokaldrive status`.",
            ),
            t(
                "Pinned files not downloaded",
                "Fichiers épinglés non téléchargés",
            ),
        ));
    }
    out
}

pub(crate) fn french() -> bool {
    ["LC_ALL", "LC_MESSAGES", "LANG", "LANGUAGE"]
        .iter()
        .filter_map(|v| std::env::var(v).ok())
        .find(|v| !v.is_empty())
        .is_some_and(|v| v.starts_with("fr"))
}

/// The French value when `fr`, the English one otherwise.
pub(crate) fn pick<T>(en: T, fr: bool, fr_value: T) -> T {
    if fr {
        return fr_value;
    }
    en
}

/// The body as the server reads it. With `body-markup`, the `&`, `<` and `>` of a file name
/// would be markup: a link, or an image loaded from the web.
fn body_text(body: &str, markup: bool) -> String {
    if !markup {
        return body.to_owned();
    }
    body.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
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
        Err(e) => tracing::warn!("cannot start `lokaldrive login`: {e}"),
        Ok(child) => *running = Some(child),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_names_are_not_markup() {
        let body = "a <a href=\"https://example.com\">b</a> & c.txt";
        assert_eq!(
            body_text(body, true),
            "a &lt;a href=\"https://example.com\"&gt;b&lt;/a&gt; &amp; c.txt"
        );
        assert_eq!(body_text(body, false), body);
    }

    #[test]
    fn only_new_problems_are_notified() {
        let quiet = Snapshot::default();
        assert_eq!(events(&quiet, false, &quiet), []);

        let troubled = Snapshot {
            conflicts: vec!["a (conflict x).txt".into()],
            deletions_paused: Some(60),
            login_expired: true,
            pin_failures: 1,
            upload_failures: 2,
        };
        let first = events(&quiet, false, &troubled);
        assert_eq!(first.len(), 5);
        let login: Vec<_> = first.iter().filter(|e| e.login).collect();
        assert_eq!(login.len(), 1);
        assert_eq!(login[0].summary, "Google login expired");
        assert!(first[0].body.contains("a (conflict x).txt"));
        assert!(first[1].summary.contains("60"));
        // The same situation is not notified again.
        assert_eq!(events(&troubled, false, &troubled), []);

        let another = Snapshot {
            conflicts: vec!["b (conflict x).txt".into(), "a (conflict x).txt".into()],
            ..troubled.clone()
        };
        let next = events(&troubled, true, &another);
        assert_eq!(next.len(), 1);
        assert!(next[0].body.contains("b (conflict x).txt"));
        assert!(next[0].summary.contains("Modifié"));
        assert!(!next[0].login);
    }
}
