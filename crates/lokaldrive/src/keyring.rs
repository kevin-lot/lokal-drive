//! Finds the login for the daemon. It never starts a secret service, because D-Bus could start
//! the wrong one. It waits for the service of the session, however long it takes.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use futures_util::StreamExt as _;
use lokaldrive_exit::OrError as _;
use lokaldrive_gdrive::DriveError;
use lokaldrive_gdrive::credentials::CredentialStore;
use lokaldrive_gdrive::credentials::KEYRING_SERVICE;
use lokaldrive_gdrive::credentials::StoredLogin;
use lokaldrive_gdrive::files::CredentialSource;
use serde::Deserialize;
use tokio::runtime::Handle;
use zbus::OwnedObjectPath;
use zbus::Type;

/// Shown while the user has not unlocked the keyring.
const LOCKED: &str = "the keyring is locked: unlock it to use the Google login";
/// The desktop's secret service.
const SECRET_SERVICE: &str = "org.freedesktop.secrets";
/// Shown by `status` and the window while the session's keyring has not appeared yet.
const WAITING: &str = "waiting for the session's keyring";

/// The answer of `SearchItems`. The order of the fields is the one of D-Bus.
#[derive(Deserialize, Type)]
struct FoundLogins {
    #[serde(rename = "unlocked")]
    _unlocked: Vec<OwnedObjectPath>,
    locked: Vec<OwnedObjectPath>,
}

/// What the daemon knows of the keyring between two reads.
#[derive(Default)]
struct Keyring {
    /// The user did not unlock the keyring when it asked: do not ask again.
    refused: bool,
    store: Option<CredentialStore>,
}

impl Keyring {
    /// The login of the store that `open` gives. A failure is not kept: the next read opens the
    /// store again, but only when `locked` says that this does not ask the user again.
    fn read(
        &mut self,
        locked: impl FnOnce() -> bool,
        open: impl FnOnce() -> Result<CredentialStore, DriveError>,
    ) -> Result<Option<StoredLogin>, DriveError> {
        if self.refused && locked() {
            return Err(DriveError::NotYetAvailable(
                LOCKED.to_owned(),
            ));
        }
        let login = self.try_read(open);
        self.refused = matches!(
            login,
            Err(DriveError::NotYetAvailable(_))
        );
        if login.is_err() {
            self.store = None;
        }
        return login;
    }

    fn try_read(
        &mut self,
        open: impl FnOnce() -> Result<CredentialStore, DriveError>,
    ) -> Result<Option<StoredLogin>, DriveError> {
        let store = match self.store.take() {
            None => open().or_error()?,
            Some(store) => store,
        };
        return self.store.insert(store).load();
    }
}

/// The login for the Drive client: from `file` when it exists (no desktop), else from the
/// keyring once `present`; an error meanwhile, so the client simply tries again later.
pub(crate) fn source(
    file: PathBuf,
    present: Arc<AtomicBool>,
) -> CredentialSource {
    let keyring: Mutex<Keyring> = Mutex::default();
    return Arc::new(move || {
        if file.exists() {
            return CredentialStore::File(file.clone()).load();
        }
        if !present.load(Ordering::SeqCst) {
            return Err(DriveError::NotYetAvailable(
                WAITING.to_owned(),
            ));
        }
        return keyring
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .read(is_locked, CredentialStore::keyring);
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
    let bus = zbus::Connection::session().await.or_error()?;
    let dbus = zbus::fdo::DBusProxy::new(&bus).await.or_error()?;
    // Subscribed before the first check, so an appearance in between is not missed.
    let mut changes = dbus
        .receive_name_owner_changed_with_args(&[(0, SECRET_SERVICE)])
        .await
        .or_error()?;
    let name = zbus::names::BusName::try_from(SECRET_SERVICE).or_error()?;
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

/// Whether the login is in a locked keyring. This does not ask the user to unlock it.
/// The drive client reads the login on a blocking thread of the runtime.
fn is_locked() -> bool {
    match Handle::current().block_on(locked_logins()) {
        Err(error) => {
            tracing::debug!("cannot tell if the keyring is locked: {error}");
            return true;
        }
        Ok(locked) => return !locked.is_empty(),
    }
}

/// The logins that the secret service cannot show before the user unlocks the keyring.
async fn locked_logins() -> zbus::Result<Vec<OwnedObjectPath>> {
    let bus = zbus::Connection::session().await.or_error()?;
    let reply = bus
        .call_method(
            Some(SECRET_SERVICE),
            "/org/freedesktop/secrets",
            Some("org.freedesktop.Secret.Service"),
            "SearchItems",
            &HashMap::from([("service", KEYRING_SERVICE)]),
        )
        .await
        .or_error()?;
    let found: FoundLogins = reply.body().deserialize().or_error()?;
    return Ok(found.locked);
}

#[cfg(test)]
mod tests {
    use lokaldrive_gdrive::auth::ClientCredentials;
    use lokaldrive_login::ClientId;
    use lokaldrive_login::ClientSecret;
    use lokaldrive_login::RefreshToken;

    use super::*;

    #[test]
    fn a_locked_keyring_asks_the_user_one_time() {
        let refuse = || {
            return Err(DriveError::NotYetAvailable(
                "locked".to_owned(),
            ));
        };
        let never = || -> Result<CredentialStore, DriveError> { panic!("asks again") };
        let dir = tempfile::tempdir().unwrap();
        let empty = CredentialStore::File(dir.path().join("credentials.json"));
        let mut keyring = Keyring::default();

        keyring.read(|| return true, refuse).unwrap_err();
        keyring.read(|| return true, never).unwrap_err();
        // The user unlocks it: the daemon reads the login without a restart.
        let login = keyring.read(|| return false, || return Ok(empty));
        assert_eq!(login.unwrap(), None);
        assert_eq!(
            keyring.read(|| return false, never).unwrap(),
            None,
            "kept"
        );
    }

    #[test]
    fn a_search_gives_the_locked_logins() {
        let path = |name: &str| return OwnedObjectPath::try_from(format!("/{name}")).unwrap();
        // The two lists of the secret service: unlocked, then locked.
        let reply = zbus::Message::signal("/a", "a.b", "C")
            .build(&(vec![path("open")], vec![path("closed")]))
            .unwrap();
        let found: FoundLogins = reply.body().deserialize().unwrap();
        assert_eq!(found.locked, [path("closed")]);
    }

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
                client_id: ClientId::new("id.apps.googleusercontent.com").unwrap(),
                client_secret: ClientSecret::new("secret").unwrap(),
            },
            refresh_token: RefreshToken::new("rt").unwrap(),
        };
        CredentialStore::File(file).save(&stored).unwrap();
        assert_eq!(
            load().unwrap(),
            Some(stored),
            "machines without a desktop"
        );
    }
}
