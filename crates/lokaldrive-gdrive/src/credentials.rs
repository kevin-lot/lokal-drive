//! Persistent storage of the OAuth client and refresh token.
//!
//! The Secret Service (GNOME Keyring, `KWallet`, `KeePassXC`) is preferred. When none is reachable,
//! a `0600` JSON file under the user's config directory is used instead.

use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use keyring_core::{CredentialStore as KeyringBackend, Entry};
use serde::{Deserialize, Serialize};

use crate::auth::ClientCredentials;
use crate::{Error, Result};

const KEYRING_SERVICE: &str = "lokaldrive";
const KEYRING_USER: &str = "google-drive";

/// Where credentials are kept.
pub enum CredentialStore {
    File(PathBuf),
    Keyring(KeyringEntry),
}

impl CredentialStore {
    pub fn delete(&self) -> Result<()> {
        match self {
            Self::File(path) => match fs::remove_file(path) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
                _ => Ok(()),
            },
            Self::Keyring(entry) => match entry.get()?.delete_credential() {
                Ok(()) | Err(keyring_core::Error::NoEntry) => Ok(()),
                Err(e) => Err(Error::Credentials(e.to_string())),
            },
        }
    }

    /// Human-readable location, for status output.
    #[must_use]
    pub fn describe(&self) -> String {
        match self {
            Self::File(path) => path.display().to_string(),
            Self::Keyring(_) => "system keyring (Secret Service)".to_owned(),
        }
    }

    /// Uses the Secret Service when reachable, otherwise the given file.
    ///
    /// Blocking (D-Bus round trips): call from a blocking context.
    #[must_use]
    pub fn detect(fallback_file: PathBuf) -> Self {
        match Self::keyring() {
            Err(e) => {
                tracing::warn!(
                    "Secret Service unavailable ({e}); storing credentials in {}",
                    fallback_file.display()
                );
                Self::File(fallback_file)
            }
            Ok(store) => store,
        }
    }

    pub fn load(&self) -> Result<Option<StoredCredentials>> {
        let json = match self {
            Self::File(path) => match fs::read_to_string(path) {
                Ok(json) => {
                    warn_if_readable_by_others(path);
                    json
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                Err(e) => return Err(e.into()),
            },
            Self::Keyring(entry) => match entry.get()?.get_password() {
                Ok(json) => json,
                Err(keyring_core::Error::NoEntry) => return Ok(None),
                Err(e) => return Err(Error::Credentials(e.to_string())),
            },
        };
        serde_json::from_str(&json)
            .map(Some)
            .map_err(|e| Error::Credentials(format!("corrupted credentials: {e}")))
    }

    pub fn save(&self, credentials: &StoredCredentials) -> Result<()> {
        let json =
            serde_json::to_string(credentials).map_err(|e| Error::Credentials(e.to_string()))?;
        match self {
            Self::File(path) => write_private(json.as_bytes(), path),
            Self::Keyring(entry) => entry
                .get()?
                .set_password(&json)
                .map_err(|e| Error::Credentials(e.to_string())),
        }
    }

    fn keyring() -> Result<Self> {
        let backend: Arc<KeyringBackend> = zbus_secret_service_keyring_store::Store::new()
            .map_err(|e| Error::Credentials(e.to_string()))?;
        let entry = Entry::new_in_store(&backend, KEYRING_SERVICE, KEYRING_USER)
            .map_err(|e| Error::Credentials(e.to_string()))?;
        // Probe access now, so an unreachable or locked-out service selects the fallback.
        match entry.get_password() {
            Ok(_) | Err(keyring_core::Error::NoEntry) => {
                Ok(Self::Keyring(KeyringEntry(Some(entry))))
            }
            Err(e) => Err(Error::Credentials(e.to_string())),
        }
    }
}

impl std::fmt::Debug for CredentialStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::File(path) => f.debug_tuple("File").field(path).finish(),
            Self::Keyring(_) => f.write_str("Keyring"),
        }
    }
}

/// The keyring entry, released on a thread of its own: its D-Bus connection blocks when
/// dropped, which panics when the last owner is an async task ("Cannot start a runtime from
/// within a runtime").
pub struct KeyringEntry(Option<Entry>);

impl KeyringEntry {
    /// The entry: only gone once dropped.
    fn get(&self) -> Result<&Entry> {
        self.0
            .as_ref()
            .ok_or_else(|| Error::Credentials("keyring entry closed".to_owned()))
    }
}

impl Drop for KeyringEntry {
    fn drop(&mut self) {
        if let Some(entry) = self.0.take() {
            // Joined, so the connection is closed when the store is gone.
            let _ = std::thread::spawn(move || drop(entry)).join();
        }
    }
}

/// Everything needed to obtain access tokens without user interaction.
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StoredCredentials {
    pub client: ClientCredentials,
    pub refresh_token: String,
}

impl std::fmt::Debug for StoredCredentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StoredCredentials")
            .field("client", &self.client)
            .field("refresh_token", &"<redacted>")
            .finish()
    }
}

fn warn_if_readable_by_others(path: &Path) {
    if let Ok(meta) = fs::metadata(path)
        && meta.permissions().mode() & 0o077 != 0
    {
        tracing::warn!(
            "{} is accessible by other users; run `chmod 600` on it",
            path.display()
        );
    }
}

/// Writes `data` atomically to a file only the owner can read, in a folder only the owner can
/// enter when this creates it.
fn write_private(data: &[u8], path: &Path) -> Result<()> {
    let dir = path.parent().unwrap_or(Path::new("."));
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    let tmp = path.with_extension("tmp");
    // A fresh file, never a leftover or a symbolic link placed there: created with its mode.
    match fs::remove_file(&tmp) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
        _ => {}
    }
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)?;
    file.write_all(data)?;
    file.sync_all()?;
    fs::rename(&tmp, path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_link_left_in_place_of_the_temporary_file_is_not_followed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("credentials.json");
        let elsewhere = dir.path().join("elsewhere");
        fs::write(&elsewhere, "untouched").unwrap();
        std::os::unix::fs::symlink(&elsewhere, path.with_extension("tmp")).unwrap();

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

    fn sample() -> StoredCredentials {
        StoredCredentials {
            client: ClientCredentials {
                client_id: "id".to_owned(),
                client_secret: "cs".to_owned(),
            },
            refresh_token: "rt".to_owned(),
        }
    }

    /// `lokaldrive account` and `ls` panicked when releasing the store in async code.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs the session's keyring"]
    async fn the_keyring_store_can_be_released_inside_async_code() {
        let dir = tempfile::tempdir().unwrap();
        let fallback = dir.path().join("credentials.json");
        let store = tokio::task::spawn_blocking(move || CredentialStore::detect(fallback))
            .await
            .unwrap();
        assert!(matches!(store, CredentialStore::Keyring(_)), "{store:?}");
        drop(store);
    }
}
