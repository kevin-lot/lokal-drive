//! Desktop notifications for what needs the user's attention: conflicts, held-back deletions,
//! changes or pinned files that cannot be synchronised. Quiet otherwise.

use std::collections::HashMap;

use zbus::Variant as Value;
use zbus::proxy;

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
}

/// What the notifier compares between two checks.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Snapshot {
    pub conflicts: Vec<String>,
    pub deletions_paused: Option<usize>,
    pub upload_failures: usize,
    pub pin_failures: usize,
    /// Google revoked the login (7 days in Testing mode, or access removed).
    pub login_expired: bool,
}

fn french() -> bool {
    ["LC_ALL", "LC_MESSAGES", "LANG", "LANGUAGE"]
        .iter()
        .filter_map(|v| std::env::var(v).ok())
        .find(|v| !v.is_empty())
        .is_some_and(|v| v.starts_with("fr"))
}

/// Notifications warranted by the change from `before` to `now`, as `(summary, body)`.
#[must_use]
pub fn events(before: &Snapshot, now: &Snapshot, fr: bool) -> Vec<(String, String)> {
    let t = |en: &str, fr_text: &str| {
        if fr {
            fr_text.to_owned()
        } else {
            en.to_owned()
        }
    };
    let mut out = Vec::new();
    for copy in now
        .conflicts
        .iter()
        .filter(|c| !before.conflicts.contains(c))
    {
        out.push((
            t("Edited on both sides", "Modifié des deux côtés"),
            if fr {
                format!("Les deux versions sont gardées. La vôtre est dans « {copy} ».")
            } else {
                format!("Both versions are kept. Yours is in “{copy}”.")
            },
        ));
    }
    if let (None, Some(count)) = (before.deletions_paused, now.deletions_paused) {
        out.push((
            if fr {
                format!("{count} suppressions en attente")
            } else {
                format!("{count} deletions on hold")
            },
            t(
                "Run `lokaldrive resume --confirm` to send them to the Drive trash.",
                "Lancez `lokaldrive resume --confirm` pour les envoyer à la corbeille Drive.",
            ),
        ));
    }
    if !before.login_expired && now.login_expired {
        out.push((
            t("Google login expired", "Connexion Google expirée"),
            t(
                "Run `lokaldrive login` to reconnect. Nothing is lost meanwhile.",
                "Lancez `lokaldrive login` pour vous reconnecter. Rien n'est perdu en attendant.",
            ),
        ));
    }
    if before.upload_failures == 0 && now.upload_failures > 0 {
        out.push((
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
        out.push((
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

/// Sends notifications; failures (no notification server) are only logged.
pub struct Notifier {
    proxy: Option<NotificationsProxy<'static>>,
    fr: bool,
}

impl Notifier {
    pub async fn new(connection: &zbus::Connection) -> Self {
        let proxy = NotificationsProxy::new(connection).await.ok();
        Self {
            proxy,
            fr: french(),
        }
    }

    pub async fn report(&self, before: &Snapshot, now: &Snapshot) {
        for (summary, body) in events(before, now, self.fr) {
            self.send(&summary, &body).await;
        }
    }

    /// The daemon stopped because its folder was ejected from the file manager.
    pub async fn ejected(&self) {
        if self.fr {
            self.send(
                "Lokal Drive arrêté",
                "Le dossier a été éjecté. Relancez Lokal Drive depuis le menu des applications.",
            )
            .await;
        } else {
            self.send(
                "Lokal Drive stopped",
                "The folder was ejected. Start Lokal Drive again from the applications menu.",
            )
            .await;
        }
    }

    async fn send(&self, summary: &str, body: &str) {
        tracing::info!("{summary}: {body}");
        if let Some(proxy) = &self.proxy
            && let Err(e) = proxy
                .notify(
                    "Lokal Drive",
                    0,
                    "folder-remote",
                    summary,
                    body,
                    &[],
                    &HashMap::new(),
                    -1,
                )
                .await
        {
            tracing::debug!("cannot show a notification: {e}");
        }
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
            upload_failures: 2,
            pin_failures: 1,
            login_expired: true,
        };
        let first = events(&quiet, &troubled, false);
        assert_eq!(first.len(), 5);
        assert!(first.iter().any(|(s, _)| s == "Google login expired"));
        assert!(first[0].1.contains("a (conflict x).txt"));
        assert!(first[1].0.contains("60"));
        // The same situation is not notified again.
        assert_eq!(events(&troubled, &troubled, false), []);

        let another = Snapshot {
            conflicts: vec!["b (conflict x).txt".into(), "a (conflict x).txt".into()],
            ..troubled.clone()
        };
        let next = events(&troubled, &another, true);
        assert_eq!(next.len(), 1);
        assert!(next[0].1.contains("b (conflict x).txt"));
        assert!(next[0].0.contains("Modifié"));
    }
}
