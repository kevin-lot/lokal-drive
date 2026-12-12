//! Stores the OAuth client and the refresh token.
//! The Secret Service comes first. Without it, a `0600` JSON file in the config directory is used.

use std::fmt::{Debug, Formatter};
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write as _};
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::{fmt, thread};

use keyring_core::{CredentialStore as KeyringBackend, Entry};
use serde::{Deserialize, Serialize};

use crate::auth::ClientCredentials;
use crate::{DriveError, Result};

const KEYRING_SERVICE: &str = "lokaldrive";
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
    pub fn delete(&self) -> Result<()> {
        match self {
            Self::File(path) => match fs::remove_file(path) {
                Err(error) if error.kind() != ErrorKind::NotFound => return Err(error.into()),
                _ => return Ok(()),
            },
            Self::Keyring(entry) => {
                let found = match entry.get() {
                    Err(error) => return Err(error),
                    Ok(found) => found,
                };
                match found.delete_credential() {
                    Ok(()) | Err(keyring_core::Error::NoEntry) => return Ok(()),
                    Err(error) => return Err(DriveError::Credentials(error.to_string())),
                }
            }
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

    /// Uses the Secret Service when it is available, else the given file.
    /// It blocks on D-Bus calls: call it from a blocking context.
    #[must_use]
    pub fn detect(fallback_file: PathBuf) -> Self {
        match Self::keyring() {
            Err(error) => {
                tracing::warn!(
                    "Secret Service unavailable ({error}); storing credentials in {}",
                    fallback_file.display()
                );
                return Self::File(fallback_file);
            }
            Ok(store) => return store,
        }
    }

    /// The stored login, or `None` before the first login.
    ///
    /// # Errors
    /// Fails when the file or the keyring cannot be read, or when its content is not correct.
    pub fn load(&self) -> Result<Option<StoredLogin>> {
        let json = match self {
            Self::File(path) => match fs::read_to_string(path) {
                Ok(json) => {
                    warn_if_readable_by_others(path);
                    json
                }
                Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
                Err(error) => return Err(error.into()),
            },
            Self::Keyring(entry) => {
                let found = match entry.get() {
                    Err(error) => return Err(error),
                    Ok(found) => found,
                };
                match found.get_password() {
                    Err(keyring_core::Error::NoEntry) => return Ok(None),
                    Err(error) => return Err(DriveError::Credentials(error.to_string())),
                    Ok(json) => json,
                }
            }
        };
        return serde_json::from_str(&json).map(Some).map_err(|error| {
            return DriveError::Credentials(format!("corrupted credentials: {error}"));
        });
    }

    /// Stores the login, in place of the one before.
    ///
    /// # Errors
    /// Fails when the file or the keyring refuses the new login.
    pub fn save(&self, credentials: &StoredLogin) -> Result<()> {
        let json = match serde_json::to_string(credentials)
            .map_err(|error| return DriveError::Credentials(error.to_string()))
        {
            Err(error) => return Err(error),
            Ok(json) => json,
        };
        match self {
            Self::File(path) => return write_private(json.as_bytes(), path),
            Self::Keyring(entry) => {
                let found = match entry.get() {
                    Err(error) => return Err(error),
                    Ok(found) => found,
                };
                return found
                    .set_password(&json)
                    .map_err(|error| return DriveError::Credentials(error.to_string()));
            }
        }
    }

    fn keyring() -> Result<Self> {
        let backend: Arc<KeyringBackend> = match zbus_secret_service_keyring_store::Store::new()
            .map_err(|error| return DriveError::Credentials(error.to_string()))
        {
            Err(error) => return Err(error),
            Ok(backend) => backend,
        };
        let entry = match Entry::new_in_store(&backend, KEYRING_SERVICE, KEYRING_USER)
            .map_err(|error| return DriveError::Credentials(error.to_string()))
        {
            Err(error) => return Err(error),
            Ok(entry) => entry,
        };
        // Probe access now, so an unreachable or locked-out service selects the fallback.
        match entry.get_password() {
            Ok(_) | Err(keyring_core::Error::NoEntry) => {
                return Ok(Self::Keyring(KeyringEntry(Some(entry))));
            }
            Err(error) => return Err(DriveError::Credentials(error.to_string())),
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
    /// The entry: only gone once dropped.
    fn get(&self) -> Result<&Entry> {
        return self
            .0
            .as_ref()
            .ok_or_else(|| return DriveError::Credentials("keyring entry closed".to_owned()));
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
fn write_private(data: &[u8], path: &Path) -> Result<()> {
    let dir = path.parent().unwrap_or_else(|| return Path::new("."));
    match fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
    {
        Err(error) => return Err(error.into()),
        Ok(()) => {}
    }
    let tmp = path.with_extension("tmp");
    // A fresh file, never a leftover or a symbolic link placed there: created with its mode.
    match fs::remove_file(&tmp) {
        Err(error) if error.kind() != ErrorKind::NotFound => return Err(error.into()),
        Err(_) | Ok(()) => {}
    }
    let mut file = match OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
    {
        Err(error) => return Err(error.into()),
        Ok(file) => file,
    };
    match file.write_all(data) {
        Err(error) => return Err(error.into()),
        Ok(()) => {}
    }
    match file.sync_all() {
        Err(error) => return Err(error.into()),
        Ok(()) => {}
    }
    match fs::rename(&tmp, path) {
        Err(error) => return Err(error.into()),
        Ok(()) => {}
    }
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

    /// `lokaldrive account` and `ls` panicked when releasing the store in async code.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs the session's keyring"]
    async fn the_keyring_store_can_be_released_inside_async_code() {
        let dir = tempfile::tempdir().unwrap();
        let fallback = dir.path().join("credentials.json");
        let store = task::spawn_blocking(move || return CredentialStore::detect(fallback))
            .await
            .unwrap();
        assert!(matches!(store, CredentialStore::Keyring(_)), "{store:?}");
        drop(store);
    }
}
