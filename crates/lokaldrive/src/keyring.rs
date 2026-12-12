//! Finds the login for the daemon. It never starts a secret service, because D-Bus could start
//! the wrong one. It waits for the service of the session, however long it takes.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use futures_util::StreamExt as _;
use lokaldrive_gdrive::DriveError;
use lokaldrive_gdrive::credentials::CredentialStore;
use lokaldrive_gdrive::files::CredentialSource;

/// Shown by `status` and the window while the session's keyring has not appeared yet.
pub(crate) const WAITING: &str = "waiting for the session's keyring";
/// The desktop's secret service.
const SECRET_SERVICE: &str = "org.freedesktop.secrets";

/// The login for the Drive client: from `file` when it exists (no desktop), else from the
/// keyring once `present`; an error meanwhile, so the client simply tries again later.
pub(crate) fn source(file: PathBuf, present: Arc<AtomicBool>) -> CredentialSource {
    let keyring: Mutex<Option<CredentialStore>> = Mutex::default();
    return Arc::new(move || {
        if file.exists() {
            return CredentialStore::File(file.clone()).load();
        }
        if !present.load(Ordering::SeqCst) {
            return Err(DriveError::NotYetAvailable(WAITING.to_owned()));
        }
        let mut store = keyring.lock().unwrap_or_else(PoisonError::into_inner);
        return store
            .get_or_insert_with(|| return CredentialStore::detect(file.clone()))
            .load();
    });
}

/// Whether the secret service is on the bus, kept up to date by its D-Bus announcements
/// (`NameOwnerChanged`): no polling, no time limit.
pub(crate) async fn watch() -> Arc<AtomicBool> {
    let present = Arc::new(AtomicBool::new(false));
    // Without a session bus, only the file can hold the login: the flag stays false.
    match follow(&present).await {
        Err(error) => {
            tracing::debug!("cannot follow the session's keyring: {error}");
        }
        Ok(()) => {}
    }
    return present;
}

/// Sets `present` now, then follows the announcements of the secret service in a task.
async fn follow(present: &Arc<AtomicBool>) -> zbus::Result<()> {
    let bus = match zbus::Connection::session().await {
        Err(error) => return Err(error),
        Ok(bus) => bus,
    };
    let dbus = match zbus::fdo::DBusProxy::new(&bus).await {
        Err(error) => return Err(error),
        Ok(dbus) => dbus,
    };
    // Subscribed before the first check, so an appearance in between is not missed.
    let mut changes = match dbus
        .receive_name_owner_changed_with_args(&[(0, SECRET_SERVICE)])
        .await
    {
        Err(error) => return Err(error),
        Ok(changes) => changes,
    };
    let name = match zbus::names::BusName::try_from(SECRET_SERVICE) {
        Err(error) => return Err(error),
        Ok(name) => name,
    };
    present.store(
        dbus.name_has_owner(name).await.unwrap_or(false),
        Ordering::SeqCst,
    );
    let flag = Arc::clone(present);
    tokio::spawn(async move {
        let _bus = bus; // the subscription lives as long as the connection
        while let Some(change) = changes.next().await {
            match change.args() {
                Err(_) => {}
                Ok(args) => {
                    let owned = args.new_owner().is_some();
                    if owned {
                        tracing::info!("the session's keyring is available");
                    }
                    flag.store(owned, Ordering::SeqCst);
                }
            }
        }
    });
    return Ok(());
}

#[cfg(test)]
mod tests {
    use lokaldrive_gdrive::auth::ClientCredentials;
    use lokaldrive_gdrive::credentials::StoredLogin;

    use super::*;

    #[test]
    fn the_keyring_is_not_touched_before_it_appears_and_a_file_needs_no_wait() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("credentials.json");
        let absent = Arc::new(AtomicBool::new(false));
        let load = source(file.clone(), Arc::clone(&absent));
        let waiting = load().unwrap_err().to_string();
        assert!(waiting.contains(WAITING), "{waiting}");

        let stored = StoredLogin {
            client: ClientCredentials {
                client_id: "id".to_owned(),
                client_secret: "secret".to_owned(),
            },
            refresh_token: "rt".to_owned(),
        };
        CredentialStore::File(file).save(&stored).unwrap();
        assert_eq!(load().unwrap(), Some(stored), "machines without a desktop");
    }
}
