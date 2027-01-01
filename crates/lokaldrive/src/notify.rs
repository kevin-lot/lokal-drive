//! Desktop notifications for what needs the user's attention: conflicts, held-back deletions,
//! changes or pinned files that cannot be synchronised. Quiet otherwise.

use std::collections::HashMap;
use std::env;
use std::future;
use std::process::Child;
use std::process::Command;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;

use futures_util::StreamExt as _;
use lokaldrive_api::Login;
use lokaldrive_core::naming::LocalName;
use lokaldrive_core::pins::PinKeeper;
use lokaldrive_core::upload::Uploader;
use lokaldrive_exit::OrNone as _;
use lokaldrive_gdrive::files::DriveClient;
use serde::Deserialize;
use tokio::sync::watch;
use tokio::task;
use tokio::time;
use zbus::Proxy;
use zbus::Type;
use zbus::Variant;
use zbus::proxy::SignalStream;

use crate::dbus::SyncState;
use crate::upgrade;

/// The start and the stop of the daemon give the desktop this long to answer.
const ANSWER_LIMIT: Duration = Duration::from_secs(2);
/// The bus name and the interface of the notification server.
const NOTIFICATIONS: &str = "org.freedesktop.Notifications";
const NOTIFICATIONS_PATH: &str = "/org/freedesktop/Notifications";

/// What the button of a notification does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Action {
    /// Starts `lokaldrive login`.
    Login,
    /// Restarts the service, also when files are open.
    Restart,
}

impl Action {
    /// The keys and the labels of the specification. The key `default` is a click on the
    /// notification itself: it must not stop the open files, so a restart does not have it.
    const fn buttons(
        self,
        fr: bool,
    ) -> &'static [&'static str] {
        match (self, fr) {
            (Self::Login, false) => {
                return &[
                    "default",
                    "Sign in again",
                    "login",
                    "Sign in again",
                ];
            }
            (Self::Login, true) => {
                return &[
                    "default",
                    "Se reconnecter",
                    "login",
                    "Se reconnecter",
                ];
            }
            (Self::Restart, false) => return &["restart", "Restart"],
            (Self::Restart, true) => return &["restart", "Redémarrer"],
        }
    }

    /// Whether `key` is a click on this action.
    fn has(
        self,
        key: &str,
    ) -> bool {
        return self
            .buttons(false)
            .chunks(2)
            .any(|button| return button.first() == Some(&key));
    }
}

/// A notification to show.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Event {
    pub action: Option<Action>,
    pub body: String,
    pub summary: String,
}

impl Event {
    const fn new(
        body: String,
        summary: String,
    ) -> Self {
        return Self {
            action: None,
            body,
            summary,
        };
    }
}

/// The notifications of the daemon, and the clicks on their buttons. Failures are only logged.
pub(crate) struct Notifications {
    /// The shown notifications with a button.
    actions: HashMap<NotificationId, Action>,
    /// The signal of a click. Without a notification server, it never comes.
    clicks: Option<SignalStream<'static>>,
    fr: bool,
    /// The last `lokaldrive login` that a click started.
    login: Option<Child>,
    /// The server reads markup in the body (`body-markup`), or did not tell.
    markup: bool,
    /// The notification server of the desktop. The `proxy` macro of zbus does not pass the lints.
    proxy: Option<Proxy<'static>>,
}

impl Notifications {
    /// The daemon stopped because its folder was ejected from the file manager.
    pub(crate) async fn ejected(&self) {
        let shown = self.show(
            &[],
            pick(
                "The folder was ejected. Start Lokal Drive again from the applications menu.",
                self.fr,
                "Le dossier a été éjecté. Relancez Lokal Drive depuis le menu des applications.",
            ),
            pick(
                "Lokal Drive stopped",
                self.fr,
                "Lokal Drive arrêté",
            ),
        );
        // The stop does not wait for the desktop.
        match time::timeout(ANSWER_LIMIT, shown).await {
            Err(_) => tracing::debug!("the desktop does not answer"),
            Ok(_) => {}
        }
    }

    /// It asks the desktop nothing: the start and the stop of the daemon cannot wait for an answer.
    pub(crate) async fn new(connection: &zbus::Connection) -> Self {
        let created = Proxy::new(
            connection,
            NOTIFICATIONS,
            NOTIFICATIONS_PATH,
            NOTIFICATIONS,
        )
        .await;
        let proxy = match created {
            Err(error) => {
                tracing::debug!("no notifications: {error}");
                None
            }
            Ok(proxy) => Some(proxy),
        };
        return Self {
            actions: HashMap::new(),
            clicks: None,
            fr: french(),
            login: None,
            markup: true,
            proxy,
        };
    }

    /// Shows the new problems and does the actions of the clicks, until the daemon stops.
    pub(crate) async fn run(
        mut self,
        mut sources: Sources,
    ) {
        self.meet_desktop().await;
        let mut before = Snapshot::default();
        loop {
            tokio::select! {
                changed = sources.updated.changed() => {
                    if changed.is_err() {
                        return;
                    }
                    let now = sources.snapshot();
                    self.report(&before, &now).await;
                    before = now;
                }
                click = next_click(&mut self.clicks) => self.act(&click).await,
            }
        }
    }

    /// Does the action of the button that the user clicked.
    async fn act(
        &mut self,
        click: &InvokedAction,
    ) {
        let action = self
            .actions
            .get(&click.id)
            .copied()
            .filter(|action| return action.has(&click.key));
        match action {
            None => {}
            Some(Action::Login) => {
                start_login(&mut self.login);
            }
            Some(Action::Restart) => {
                restart_service().await;
            }
        }
    }

    /// Follows the clicks, and asks what the desktop can do.
    async fn meet_desktop(&mut self) {
        let proxy = match &self.proxy {
            None => return,
            Some(proxy) => proxy,
        };
        match proxy.receive_signal("ActionInvoked").await {
            Err(error) => {
                tracing::debug!("cannot follow notification actions: {error}");
            }
            Ok(clicks) => self.clicks = Some(clicks),
        }
        self.markup = reads_markup(proxy).await;
    }

    async fn report(
        &mut self,
        before: &Snapshot,
        now: &Snapshot,
    ) {
        for event in events(before, self.fr, now) {
            let buttons = event.action.map_or_default(|action| return action.buttons(self.fr));
            let shown = self.show(buttons, &event.body, &event.summary).await;
            match (shown, event.action) {
                (Some(id), Some(action)) => {
                    self.actions.insert(id, action);
                }
                (None, _) | (_, None) => {}
            }
        }
        return;
    }

    /// Shows a notification; its id, when shown.
    async fn show(
        &self,
        actions: &[&str],
        body: &str,
        summary: &str,
    ) -> Option<NotificationId> {
        tracing::info!("{summary}: {body}");
        let proxy = self.proxy.as_ref().or_none()?;
        let shown_body = body_text(body, self.markup);
        // The arguments of the freedesktop specification.
        let arguments = (
            "Lokal Drive",
            0_u32,
            "folder-remote",
            summary,
            shown_body.as_str(),
            actions,
            HashMap::<&str, Variant<'_>>::new(),
            -1_i32,
        );
        match proxy.call("Notify", &arguments).await {
            Err(error) => {
                tracing::debug!("cannot show a notification: {error}");
                return None;
            }
            Ok(id) => return Some(NotificationId(id)),
        }
    }
}

/// What the notifications compare between two checks.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct Snapshot {
    pub conflicts: Vec<LocalName>,
    pub deletions_paused: Option<usize>,
    /// Google revoked the login (7 days in Testing mode, or access removed).
    pub login_expired: bool,
    pub pin_failures: usize,
    /// A new version is installed, and its start waits for the end of the use of the folder.
    pub upgrade_waits: bool,
    pub upload_failures: usize,
}

/// Where the notifications read the problems of the daemon.
pub(crate) struct Sources {
    pub keeper: Arc<PinKeeper<DriveClient>>,
    pub sync: Arc<Mutex<SyncState>>,
    /// Something changed in the status.
    pub updated: watch::Receiver<()>,
    pub upgrade_waits: Arc<AtomicBool>,
    pub uploader: Option<Arc<Uploader<DriveClient>>>,
}

impl Sources {
    fn snapshot(&self) -> Snapshot {
        let uploads = self
            .uploader
            .as_ref()
            .map_or_default(|uploader| return uploader.report());
        let login = self.sync.lock().unwrap_or_else(PoisonError::into_inner).login();
        return Snapshot {
            conflicts: uploads.conflicts,
            deletions_paused: uploads.deletions_paused.map(|held| return held.count),
            login_expired: login == Login::Expired,
            pin_failures: self.keeper.report().failures.len(),
            upgrade_waits: self.upgrade_waits.load(Ordering::Acquire),
            upload_failures: uploads.failures.len(),
        };
    }
}

/// A click on the button of a notification. The order of the fields is the one of D-Bus.
#[derive(Deserialize, Type)]
struct InvokedAction {
    id: NotificationId,
    key: String,
}

/// The number that the server gives to a shown notification.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Deserialize, Type)]
struct NotificationId(u32);

/// Notifications warranted by the change from `before` to `now`.
#[must_use = "it shows nothing: the caller must send the notifications"]
pub(crate) fn events(
    before: &Snapshot,
    fr: bool,
    now: &Snapshot,
) -> Vec<Event> {
    let text = |en: &str, fr_text: &str| return pick(en, fr, fr_text).to_owned();
    let mut out = Vec::new();
    for copy in now
        .conflicts
        .iter()
        .filter(|copy| return !before.conflicts.contains(copy))
    {
        out.push(Event::new(
            pick(
                format!("Both versions are kept. Yours is in “{copy}”."),
                fr,
                format!("Les deux versions sont gardées. La vôtre est dans « {copy} »."),
            ),
            text(
                "Edited on both sides",
                "Modifié des deux côtés",
            ),
        ));
    }
    match (
        before.deletions_paused,
        now.deletions_paused,
    ) {
        (None, Some(count)) => {
            out.push(Event::new(
                text(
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
        (Some(_), _) | (_, None) => {}
    }
    if !before.login_expired && now.login_expired {
        out.push(Event {
            action: Some(Action::Login),
            ..Event::new(
                text(
                    "Sign in again to resume syncing. Nothing is lost meanwhile.",
                    "Reconnectez-vous pour reprendre la synchronisation. Rien n'est perdu en attendant.",
                ),
                text(
                    "Google login expired",
                    "Connexion Google expirée",
                ),
            )
        });
    }
    if !before.upgrade_waits && now.upgrade_waits {
        out.push(Event {
            action: Some(Action::Restart),
            ..Event::new(
                text(
                    "Lokal Drive restarts when nothing uses its folder and no upload runs. Close its files and its terminals, or restart now: the open files stop working.",
                    "Lokal Drive redémarre dès que rien n'utilise son dossier et qu'aucun envoi n'est en cours. Fermez ses fichiers et ses terminaux, ou redémarrez maintenant : les fichiers ouverts cessent de fonctionner.",
                ),
                text("New version installed", "Nouvelle version installée"),
            )
        });
    }
    if before.upload_failures == 0 && now.upload_failures > 0 {
        out.push(Event::new(
            text(
                "They will be retried. Details: `lokaldrive status`.",
                "Elles seront renvoyées. Détails : `lokaldrive status`.",
            ),
            text(
                "Changes not on Drive yet",
                "Modifications pas encore sur Drive",
            ),
        ));
    }
    if before.pin_failures == 0 && now.pin_failures > 0 {
        out.push(Event::new(
            text(
                "They will be retried. Details: `lokaldrive status`.",
                "Nouvel essai bientôt. Détails : `lokaldrive status`.",
            ),
            text(
                "Pinned files not downloaded",
                "Fichiers épinglés non téléchargés",
            ),
        ));
    }
    return out;
}

pub(crate) fn french() -> bool {
    return [
        "LC_ALL",
        "LC_MESSAGES",
        "LANG",
        "LANGUAGE",
    ]
    .iter()
    .filter_map(|name| return env::var(name).ok())
    .find(|value| return !value.is_empty())
    .is_some_and(|value| return value.starts_with("fr"));
}

/// The French value when `fr`, the English one otherwise.
pub(crate) fn pick<T>(
    en: T,
    fr: bool,
    fr_value: T,
) -> T {
    if fr {
        return fr_value;
    }
    return en;
}

/// The body as the server reads it. With `body-markup`, the `&`, `<` and `>` of a file name
/// would be markup: a link, or an image loaded from the web.
fn body_text(
    body: &str,
    markup: bool,
) -> String {
    if !markup {
        return body.to_owned();
    }
    return body.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
}

/// The next click on a button. A click that comes during another one waits in the stream.
async fn next_click(clicks: &mut Option<SignalStream<'static>>) -> InvokedAction {
    let stream = match clicks {
        None => return future::pending().await,
        Some(stream) => stream,
    };
    while let Some(signal) = stream.next().await {
        match signal.body().deserialize() {
            Err(error) => {
                tracing::debug!("cannot read a notification action: {error}");
            }
            Ok(click) => return click,
        }
    }
    // The bus closed: no click can come.
    return future::pending().await;
}

/// Whether the server reads markup. Without an answer, yes: a file name then never becomes a link.
async fn reads_markup(server: &Proxy<'static>) -> bool {
    let capabilities = server.call("GetCapabilities", &());
    match time::timeout(ANSWER_LIMIT, capabilities).await {
        Err(_) => {
            tracing::debug!("the desktop does not tell what it can do");
            return true;
        }
        Ok(answer) => {
            return answer.is_ok_and(|names: Vec<String>| {
                return names.iter().any(|name| return name == "body-markup");
            });
        }
    }
}

/// The same restart as the one of the *Preferences* tab.
async fn restart_service() {
    match task::spawn_blocking(upgrade::restart).await {
        Err(error) => tracing::warn!("cannot restart the service: {error}"),
        Ok(Err(error)) => tracing::warn!("cannot restart the service: {error}"),
        Ok(Ok(())) => {}
    }
}

/// Runs `lokaldrive login`, which opens the browser; at most one at a time. The daemon picks
/// up the new login by itself.
fn start_login(running: &mut Option<Child>) {
    let waiting = running
        .as_mut()
        .is_some_and(|child| return matches!(child.try_wait(), Ok(None)));
    if waiting {
        tracing::info!("a login is already waiting for the browser");
        return;
    }
    let program = env::current_exe()
        .ok()
        .filter(|path| return path.exists())
        .unwrap_or_else(|| return "lokaldrive".into());
    match Command::new(program).arg("login").stdin(Stdio::null()).spawn() {
        Err(error) => tracing::warn!("cannot start `lokaldrive login`: {error}"),
        Ok(child) => *running = Some(child),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_click_gives_the_notification_and_the_button() {
        let signal = zbus::Message::signal(
            NOTIFICATIONS_PATH,
            NOTIFICATIONS,
            "ActionInvoked",
        )
        .build(&(7_u32, "login"))
        .unwrap();
        let click: InvokedAction = signal.body().deserialize().unwrap();
        assert_eq!(click.id, NotificationId(7));
        assert_eq!(click.key, "login");
    }

    #[test]
    fn a_click_on_a_notification_never_restarts_the_service() {
        assert!(Action::Login.has("default") && Action::Login.has("login"));
        assert!(
            !Action::Login.has("Sign in again"),
            "a label is not a key"
        );
        assert!(Action::Restart.has("restart"));
        assert!(!Action::Restart.has("default"));
    }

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
            conflicts: vec![LocalName::new("a (conflict x).txt")],
            deletions_paused: Some(60),
            login_expired: true,
            pin_failures: 1,
            upgrade_waits: true,
            upload_failures: 2,
        };
        let first = events(&quiet, false, &troubled);
        assert_eq!(first.len(), 6);
        let actions: Vec<_> = first
            .iter()
            .filter_map(|event| return event.action.map(|it| return (it, &*event.summary)))
            .collect();
        assert_eq!(
            actions,
            [
                (Action::Login, "Google login expired"),
                (Action::Restart, "New version installed"),
            ]
        );
        assert!(first[0].body.contains("a (conflict x).txt"));
        assert!(first[1].summary.contains("60"));
        // The same situation is not notified again.
        assert_eq!(events(&troubled, false, &troubled), []);

        let another = Snapshot {
            conflicts: vec![
                LocalName::new("b (conflict x).txt"),
                LocalName::new("a (conflict x).txt"),
            ],
            ..troubled
        };
        let next = events(&troubled, true, &another);
        assert_eq!(next.len(), 1);
        assert!(next[0].body.contains("b (conflict x).txt"));
        assert!(next[0].summary.contains("Modifié"));
        assert_eq!(next[0].action, None);
    }
}
