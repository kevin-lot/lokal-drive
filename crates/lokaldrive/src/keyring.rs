//! Where the daemon finds the login, without ever starting a secret service itself.
//!
//! At login, the session starts its own secret service (oo7, GNOME Keyring, `KWallet`…) a
//! moment after this daemon. Asking for it earlier makes D-Bus start whichever one installed an
//! activation file, possibly not the session's: GNOME Keyring instead of oo7, with another
//! keyring where the login is missing. So the daemon mounts at once with the local state, and
//! reads the keyring only once the session's service has appeared, however long it takes.
//! Machines without a desktop keep the login in a file, read at once.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use futures_util::StreamExt as _;
use lokaldrive_gdrive::{CredentialSource, CredentialStore, Error};

/// Shown by `status` and the window while the session's keyring has not appeared yet.
pub const WAITING: &str = "waiting for the session's keyring";
/// The desktop's secret service.
const SECRET_SERVICE: &str = "org.freedesktop.secrets";

/// The login for the Drive client: from `file` when it exists (no desktop), else from the
/// keyring once `present`; an error meanwhile, so the client simply tries again later.
pub fn source(file: PathBuf, present: Arc<AtomicBool>) -> CredentialSource {
    let keyring: Mutex<Option<CredentialStore>> = Mutex::default();
    Arc::new(move || {
        if file.exists() {
            return CredentialStore::File(file.clone()).load();
        }
        if !present.load(Ordering::SeqCst) {
            return Err(Error::NotYetAvailable(WAITING.to_owned()));
        }
        let mut store = keyring.lock().unwrap_or_else(PoisonError::into_inner);
        store
            .get_or_insert_with(|| CredentialStore::detect(file.clone()))
            .load()
    })
}

/// Whether the secret service is on the bus, kept up to date by its D-Bus announcements
/// (`NameOwnerChanged`): no polling, no time limit.
pub async fn watch() -> Arc<AtomicBool> {
    let present = Arc::new(AtomicBool::new(false));
    let bus = match zbus::Connection::session().await {
        Err(_) => {
            return present; // no session bus: only the file can hold the login
        }
        Ok(bus) => bus,
    };
    let dbus = match zbus::fdo::DBusProxy::new(&bus).await {
        Err(_) => return present,
        Ok(dbus) => dbus,
    };
    // Subscribed before the first check, so an appearance in between is not missed.
    let mut changes = match dbus
        .receive_name_owner_changed_with_args(&[(0, SECRET_SERVICE)])
        .await
    {
        Err(_) => return present,
        Ok(changes) => changes,
    };
    let name = match zbus::names::BusName::try_from(SECRET_SERVICE) {
        Err(_) => return present,
        Ok(name) => name,
    };
    present.store(
        dbus.name_has_owner(name).await.unwrap_or(false),
        Ordering::SeqCst,
    );
    let flag = Arc::clone(&present);
    tokio::spawn(async move {
        let _bus = bus; // the subscription lives as long as the connection
        while let Some(change) = changes.next().await {
            if let Ok(args) = change.args() {
                let owned = args.new_owner().is_some();
                if owned {
                    tracing::info!("the session's keyring is available");
                }
                flag.store(owned, Ordering::SeqCst);
            }
        }
    });
    present
}

#[cfg(test)]
mod tests {
    use super::*;
    use lokaldrive_gdrive::{ClientCredentials, StoredCredentials};

    #[test]
    fn the_keyring_is_not_touched_before_it_appears_and_a_file_needs_no_wait() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("credentials.json");
        let absent = Arc::new(AtomicBool::new(false));
        let load = source(file.clone(), Arc::clone(&absent));
        let waiting = load().unwrap_err().to_string();
        assert!(waiting.contains(WAITING), "{waiting}");

        let stored = StoredCredentials {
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
