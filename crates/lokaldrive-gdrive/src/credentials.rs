//! Stores the OAuth client and the refresh token.
//! A `0600` JSON file in the config directory comes first, when it exists. Then the Secret Service.

use std::fmt::{
    Debug,
    Formatter,
};
use std::fs::{
    self,
    OpenOptions,
};
use std::io::{
    ErrorKind,
    Write as _,
};
use std::os::unix::fs::{
    DirBuilderExt as _,
    OpenOptionsExt as _,
    PermissionsExt as _,
};
use std::path::{
    Path,
    PathBuf,
};
use std::sync::Arc;
use std::{
    fmt,
    thread,
};

use keyring_core::{
    CredentialStore as KeyringBackend,
    Entry,
};
use lokaldrive_exit::OrError as _;
use serde::{
    Deserialize,
    Serialize,
};

use crate::DriveError;
use crate::auth::ClientCredentials;

/// The `service` attribute of the login in the Secret Service.
pub const KEYRING_SERVICE: &str = "lokaldrive";
const KEYRING_USER: &str = "google-drive";

/// Where credentials are kept.
pub enum CredentialStore {
    File(PathBuf),
    Keyring(KeyringEntry),
}

impl CredentialStore {
    /// Forgets the login. No stored login is not an error.
    ///
    /// # Errors
    /// Fails when the file or the keyring refuses the deletion.
    pub fn delete(&self) -> Result<(), DriveError> {
        match self {
            Self::File(path) => return delete_file(path),
            Self::Keyring(entry) => return entry.delete(),
        }
    }

    /// Human-readable location, for status output.
    #[must_use]
    pub fn describe(&self) -> String {
        match self {
            Self::File(path) => return path.display().to_string(),
            Self::Keyring(_) => return "system keyring (Secret Service)".to_owned(),
        }
    }

    /// The given file when it exists, or when the computer has no Secret Service. Else the Secret
    /// Service. It blocks on D-Bus calls: call it from a blocking context.
    ///
    /// # Errors
    /// Fails when the keyring is locked: a login in the file would hide the one of the keyring.
    pub fn detect(file: PathBuf) -> Result<Self, DriveError> {
        if file.exists() {
            return Ok(Self::File(file));
        }
        match Self::keyring() {
            Err(locked @ DriveError::NotYetAvailable(_)) => return Err(locked),
            Err(error) => {
                tracing::warn!(
                    "Secret Service unavailable ({error}); storing credentials in {}",
                    file.display()
                );
                return Ok(Self::File(file));
            }
            Ok(store) => return Ok(store),
        }
    }

    /// The Secret Service. It asks the user to unlock the keyring when it is locked.
    ///
    /// # Errors
    /// Fails with [`DriveError::NotYetAvailable`] when the keyring stays locked, and with another
    /// error when there is no Secret Service.
    pub fn keyring() -> Result<Self, DriveError> {
        let backend: Arc<KeyringBackend> = zbus_secret_service_keyring_store::Store::new()
            .map_err(|error| return keyring_error(&error))
            .or_error()?;
        let entry = Entry::new_in_store(&backend, KEYRING_SERVICE, KEYRING_USER)
            .map_err(|error| return keyring_error(&error))
            .or_error()?;
        // Probe access now, so an unreachable service selects the file.
        match entry.get_password() {
            Ok(_) | Err(keyring_core::Error::NoEntry) => {
                return Ok(Self::Keyring(KeyringEntry(Some(entry))));
            }
            Err(error) => return Err(keyring_error(&error)),
        }
    }

    /// The stored login, or `None` before the first login.
    ///
    /// # Errors
    /// Fails when the file or the keyring cannot be read, or when its content is not correct.
    pub fn load(&self) -> Result<Option<StoredLogin>, DriveError> {
        let stored = match self {
            Self::File(path) => read_file(path).or_error()?,
            Self::Keyring(entry) => entry.password().or_error()?,
        };
        let json = match stored {
            None => return Ok(None),
            Some(json) => json,
        };
        return serde_json::from_str(&json).map(Some).map_err(|error| {
            return DriveError::Credentials(format!("corrupted credentials: {error}"));
        });
    }

    /// Stores the login, in place of the one before.
    ///
    /// # Errors
    /// Fails when the file or the keyring refuses the new login.
    pub fn save(&self, credentials: &StoredLogin) -> Result<(), DriveError> {
        let json = serde_json::to_string(credentials)
            .map_err(|error| return DriveError::Credentials(error.to_string()))
            .or_error()?;
        match self {
            Self::File(path) => return write_private(json.as_bytes(), path),
            Self::Keyring(entry) => {
                let found = entry.get().or_error()?;
                return found
                    .set_password(&json)
                    .map_err(|error| return keyring_error(&error));
            }
        }
    }
}

impl Debug for CredentialStore {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::File(path) => return f.debug_tuple("File").field(path).finish(),
            Self::Keyring(_) => return f.write_str("Keyring"),
        }
    }
}

/// The keyring entry, released on its own thread. Its D-Bus connection blocks when it is dropped.
/// In an async task, that block panics: "Cannot start a runtime from within a runtime".
pub struct KeyringEntry(Option<Entry>);

impl KeyringEntry {
    /// Forgets the login. No stored login is not an error.
    fn delete(&self) -> Result<(), DriveError> {
        let entry = self.get().or_error()?;
        match entry.delete_credential() {
            Ok(()) | Err(keyring_core::Error::NoEntry) => return Ok(()),
            Err(error) => return Err(keyring_error(&error)),
        }
    }

    /// The entry: only gone once dropped.
    fn get(&self) -> Result<&Entry, DriveError> {
        return self
            .0
            .as_ref()
            .ok_or_else(|| return DriveError::Credentials("keyring entry closed".to_owned()));
    }

    /// The stored text, or `None` before the first login.
    fn password(&self) -> Result<Option<String>, DriveError> {
        let entry = self.get().or_error()?;
        match entry.get_password() {
            Err(keyring_core::Error::NoEntry) => return Ok(None),
            Err(error) => return Err(keyring_error(&error)),
            Ok(json) => return Ok(Some(json)),
        }
    }
}

impl Drop for KeyringEntry {
    fn drop(&mut self) {
        match self.0.take() {
            None => {}
            Some(entry) => {
                // Joined, so the connection is closed when the store is gone.
                if thread::spawn(move || drop(entry)).join().is_err() {
                    tracing::warn!("the connection to the keyring did not close correctly");
                }
            }
        }
    }
}

/// Everything needed to obtain access tokens without user interaction.
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StoredLogin {
    pub client: ClientCredentials,
    pub refresh_token: String,
}

impl Debug for StoredLogin {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        return f
            .debug_struct("StoredLogin")
            .field("client", &self.client)
            .field("refresh_token", &"<redacted>")
            .finish();
    }
}

/// Deletes the file of the login. A missing file is not an error.
fn delete_file(path: &Path) -> Result<(), DriveError> {
    match fs::remove_file(path) {
        Err(error) if error.kind() != ErrorKind::NotFound => return Err(error.into()),
        _ => return Ok(()),
    }
}

/// A locked keyring is only a wait: the user can unlock it later.
fn keyring_error(error: &keyring_core::Error) -> DriveError {
    if matches!(error, keyring_core::Error::NoStorageAccess(_)) {
        return DriveError::NotYetAvailable(format!("the keyring is locked: {error}"));
    }
    return DriveError::Credentials(error.to_string());
}

/// The text of the file of the login, or `None` before the first login.
fn read_file(path: &Path) -> Result<Option<String>, DriveError> {
    match fs::read_to_string(path) {
        Ok(json) => {
            warn_if_readable_by_others(path);
            return Ok(Some(json));
        }
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    }
}

fn warn_if_readable_by_others(path: &Path) {
    match fs::metadata(path) {
        Ok(meta) if meta.permissions().mode() & 0o077 != 0 => {
            tracing::warn!(
                "{} is accessible by other users; run `chmod 600` on it",
                path.display()
            );
        }
        Err(_) | Ok(_) => {}
    }
}

/// Writes `data` atomically to a file that only the owner can read.
/// A folder that this creates is open to the owner only.
fn write_private(data: &[u8], path: &Path) -> Result<(), DriveError> {
    let dir = path.parent().unwrap_or_else(|| return Path::new("."));
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .or_error()?;
    let tmp = path.with_extension("tmp");
    // A fresh file, never a leftover or a symbolic link placed there: created with its mode.
    match fs::remove_file(&tmp) {
        Err(error) if error.kind() != ErrorKind::NotFound => return Err(error.into()),
        Err(_) | Ok(()) => {}
    }
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
        .or_error()?;
    file.write_all(data).or_error()?;
    file.sync_all().or_error()?;
    fs::rename(&tmp, path).or_error()?;
    return Ok(());
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use tokio::task;

    use super::*;

    #[test]
    fn a_link_left_in_place_of_the_temporary_file_is_not_followed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("credentials.json");
        let elsewhere = dir.path().join("elsewhere");
        fs::write(&elsewhere, "untouched").unwrap();
        symlink(&elsewhere, path.with_extension("tmp")).unwrap();

        CredentialStore::File(path.clone()).save(&sample()).unwrap();

        assert_eq!(fs::read_to_string(&elsewhere).unwrap(), "untouched");
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[test]
    fn a_locked_keyring_is_a_wait_and_not_a_failure() {
        let locked = keyring_core::Error::NoStorageAccess("locked".into());
        assert!(matches!(
            keyring_error(&locked),
            DriveError::NotYetAvailable(_)
        ));
        let broken = keyring_core::Error::PlatformFailure("no service".into());
        assert!(matches!(keyring_error(&broken), DriveError::Credentials(_)));
    }

    #[test]
    fn corrupted_file_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("credentials.json");
        fs::write(&path, "{not json").unwrap();
        let err = CredentialStore::File(path).load().unwrap_err();
        assert!(err.to_string().contains("corrupted"));
    }

    #[test]
    fn debug_output_redacts_secrets() {
        let debug = format!("{:?}", sample());
        assert!(!debug.contains("\"rt\"") && !debug.contains("\"cs\""));
    }

    #[test]
    fn file_store_round_trips_with_private_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested/credentials.json");
        let store = CredentialStore::File(path.clone());

        assert_eq!(store.load().unwrap(), None);
        store.save(&sample()).unwrap();
        assert_eq!(store.load().unwrap(), Some(sample()));
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let folder = fs::metadata(dir.path().join("nested")).unwrap();
        assert_eq!(folder.permissions().mode() & 0o777, 0o700);

        store.delete().unwrap();
        assert_eq!(store.load().unwrap(), None);
        store.delete().unwrap();
    }

    fn sample() -> StoredLogin {
        return StoredLogin {
            client: ClientCredentials {
                client_id: "id".to_owned(),
                client_secret: "cs".to_owned(),
            },
            refresh_token: "rt".to_owned(),
        };
    }

    #[test]
    fn the_file_comes_before_the_keyring() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("credentials.json");
        CredentialStore::File(path.clone()).save(&sample()).unwrap();
        let store = CredentialStore::detect(path).unwrap();
        assert!(matches!(store, CredentialStore::File(_)), "{store:?}");
    }

    /// `lokaldrive account` and `ls` panicked when releasing the store in async code.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs the session's keyring"]
    async fn the_keyring_store_can_be_released_inside_async_code() {
        let dir = tempfile::tempdir().unwrap();
        let fallback = dir.path().join("credentials.json");
        let store = task::spawn_blocking(move || return CredentialStore::detect(fallback))
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(store, CredentialStore::Keyring(_)), "{store:?}");
        drop(store);
    }
}
