//! Client of the daemon's D-Bus interface (`org.lokaldrive.Daemon1`).

use gtk::prelude::*;
use gtk::{gio, glib};
use serde::{Deserialize, Serialize};

const BUS_NAME: &str = "org.lokaldrive.Daemon";
const INTERFACE: &str = "org.lokaldrive.Daemon1";
const OBJECT_PATH: &str = "/org/lokaldrive/Daemon";

/// What needs the user: shown on top of the status page, and counted on its tab.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Attention {
    pub conflicts: Vec<String>,
    pub deletions_paused: Option<usize>,
    pub pin_failures: Vec<(String, String)>,
    pub upload_failures: Vec<(String, String)>,
}

impl Attention {
    /// Number of things to look at.
    #[must_use]
    pub fn count(&self) -> usize {
        self.conflicts.len()
            + usize::from(self.deletions_paused.is_some())
            + self.pin_failures.len()
            + self.upload_failures.len()
    }
}

#[derive(Clone)]
pub struct Daemon {
    bus: gio::DBusConnection,
}

impl Daemon {
    /// Sends the deletions held back by the safety limit to the Drive trash: `count`, the
    /// number shown. More deletions that came since stay paused.
    pub async fn confirm_deletions(&self, count: usize) -> Result<(), String> {
        let count = u64::try_from(count).unwrap_or(u64::MAX);
        self.call(
            "ConfirmDeletions",
            Some(&(count,).to_variant()),
            None,
            10_000,
        )
        .await
        .map(drop)
    }

    pub async fn connect() -> Result<Self, glib::Error> {
        Ok(Self {
            bus: gio::bus_get_future(gio::BusType::Session).await?,
        })
    }

    /// Irreversible: confirmed by the user first.
    pub async fn delete_forever(&self, ids: Vec<String>) -> Result<(), String> {
        self.call("DeleteForever", Some(&(ids,).to_variant()), None, 60_000)
            .await
            .map(drop)
    }

    /// Irreversible: confirmed by the user first.
    pub async fn empty_trash(&self) -> Result<(), String> {
        self.call("EmptyTrash", None, None, 120_000).await.map(drop)
    }

    pub async fn restore(&self, ids: Vec<String>) -> Result<(), String> {
        self.call("Restore", Some(&(ids,).to_variant()), None, 60_000)
            .await
            .map(drop)
    }

    /// Checks or unchecks "Always keep on this device".
    pub async fn set_kept(&self, kept: bool, paths: Vec<String>) -> Result<(), String> {
        let parameters = (paths, kept).to_variant();
        self.call("SetKept", Some(&parameters), None, 60_000)
            .await
            .map(drop)
    }

    /// Saves and applies `prefs`; tells whether a restart is needed for the rest.
    pub async fn set_settings(&self, prefs: &Prefs) -> Result<bool, String> {
        let json = serde_json::to_string(prefs).map_err(|e| e.to_string())?;
        let reply = self
            .call(
                "SetSettings",
                Some(&(json,).to_variant()),
                Some(&<(bool,)>::static_variant_type()),
                60_000,
            )
            .await?;
        let (restart,) = reply
            .get::<(bool,)>()
            .ok_or_else(|| "unexpected reply from the daemon".to_owned())?;
        Ok(restart)
    }

    pub async fn settings(&self) -> Result<Prefs, String> {
        let reply = self
            .call(
                "Settings",
                None,
                Some(&<(String,)>::static_variant_type()),
                10_000,
            )
            .await?;
        let (json,) = reply
            .get::<(String,)>()
            .ok_or_else(|| "unexpected reply from the daemon".to_owned())?;
        serde_json::from_str(&json).map_err(|e| e.to_string())
    }

    /// Fails when the daemon is not running, or does not answer within 10 s.
    pub async fn status(&self) -> Result<Status, StatusError> {
        let reply = self
            .call_raw(
                "Status",
                None,
                Some(&<(String,)>::static_variant_type()),
                10_000,
            )
            .await
            .map_err(|e| StatusError::from_call(&e))?;
        let (json,) = reply
            .get::<(String,)>()
            .ok_or_else(|| StatusError::Stopped("unexpected reply from the daemon".to_owned()))?;
        serde_json::from_str(&json).map_err(|e| StatusError::Stopped(e.to_string()))
    }

    pub async fn trash(&self) -> Result<Vec<TrashItem>, String> {
        let reply = self
            .call(
                "Trash",
                None,
                Some(&<(String,)>::static_variant_type()),
                60_000,
            )
            .await?;
        let (json,) = reply
            .get::<(String,)>()
            .ok_or_else(|| "unexpected reply from the daemon".to_owned())?;
        serde_json::from_str(&json).map_err(|e| e.to_string())
    }

    async fn call(
        &self,
        method: &str,
        parameters: Option<&glib::Variant>,
        reply_type: Option<&glib::VariantTy>,
        timeout_ms: i32,
    ) -> Result<glib::Variant, String> {
        self.call_raw(method, parameters, reply_type, timeout_ms)
            .await
            .map_err(|e| readable(e.message()).to_owned())
    }

    async fn call_raw(
        &self,
        method: &str,
        parameters: Option<&glib::Variant>,
        reply_type: Option<&glib::VariantTy>,
        timeout_ms: i32,
    ) -> Result<glib::Variant, glib::Error> {
        self.bus
            .call_future(
                Some(BUS_NAME),
                OBJECT_PATH,
                INTERFACE,
                method,
                parameters,
                reply_type,
                gio::DBusCallFlags::NONE,
                timeout_ms,
            )
            .await
    }
}

/// The preferences, as the daemon's `Settings` gives them. Sizes in bytes (decimal units in
/// `config.toml`), the interval in seconds.
#[derive(Debug, Default, Clone, Deserialize, PartialEq, Eq, Serialize)]
pub struct Prefs {
    pub cache_max_bytes: u64,
    pub max_delete: u64,
    pub mount_point: String,
    pub poll_interval_secs: u64,
    pub read_only: bool,
    /// The saved folder or writing setting waits for a restart (answer only).
    #[serde(default, skip_serializing)]
    pub restart_needed: bool,
    pub thumbnail_max_bytes: u64,
}

/// The part of the daemon's `Status` the window shows. Unknown fields are ignored.
#[derive(Debug, Default, Clone, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct Status {
    pub cache_max_bytes: u64,
    /// Conflict copies created recently (names).
    pub conflicts: Vec<String>,
    /// Deletions held back by the safety limit.
    pub deletions_paused: Option<usize>,
    /// Temporary copies (not kept), which the cache budget applies to.
    pub evictable_bytes: u64,
    pub last_error: Option<String>,
    /// Seconds since the Unix epoch.
    pub last_sync: Option<u64>,
    pub mount_point: String,
    pub online: bool,
    pub pending_deletions: u64,
    pub pending_folders: u64,
    pub pending_renames: u64,
    pub pending_upload_bytes: u64,
    pub pending_uploads: u64,
    /// `(name, error)` of kept files that could not be downloaded.
    pub pin_failures: Vec<(String, String)>,
    pub pinned_bytes: u64,
    pub pinned_files: u64,
    pub pinned_missing_bytes: u64,
    pub pinned_missing_files: u64,
    pub quota_limit: Option<u64>,
    pub quota_used: Option<u64>,
    pub read_only: bool,
    /// `(name, error)` of local changes that could not be sent.
    pub upload_failures: Vec<(String, String)>,
}

impl Status {
    #[must_use]
    pub fn attention(&self) -> Attention {
        Attention {
            conflicts: self.conflicts.clone(),
            deletions_paused: self.deletions_paused,
            pin_failures: self.pin_failures.clone(),
            upload_failures: self.upload_failures.clone(),
        }
    }

    /// Google revoked the login (7 days in Testing mode).
    #[must_use]
    pub fn login_expired(&self) -> bool {
        self.last_error
            .as_deref()
            .is_some_and(|e| e.contains("invalid_grant"))
    }

    #[must_use]
    pub fn pending(&self) -> u64 {
        self.pending_uploads + self.pending_renames + self.pending_deletions + self.pending_folders
    }

    /// The daemon is mounted but waits for the session's keyring to read the login.
    #[must_use]
    pub fn waiting_for_keyring(&self) -> bool {
        self.last_error
            .as_deref()
            .is_some_and(|e| e.contains("waiting for the session's keyring"))
    }
}

/// Why the daemon's status is missing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StatusError {
    /// Running but silent: suspended, or too busy to answer.
    NotResponding,
    /// Not on the bus, or the reply made no sense.
    Stopped(String),
}

impl StatusError {
    fn from_call(error: &glib::Error) -> Self {
        if error.matches(gio::IOErrorEnum::TimedOut) {
            return Self::NotResponding;
        }
        Self::Stopped(readable(error.message()).to_owned())
    }
}

/// An item of the Drive trash, as the daemon's `Trash` gives it.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct TrashItem {
    pub folder: bool,
    pub id: String,
    /// RFC 3339.
    #[serde(default)]
    pub modified_time: Option<String>,
    pub name: String,
    /// Only the owner can delete an item for good.
    pub owned: bool,
    pub size: Option<u64>,
    /// RFC 3339; only known in shared drives.
    pub trashed_time: Option<String>,
}

/// Drops the `GDBus.Error:org.freedesktop.DBus.Error.Failed: ` prefix of remote errors.
fn readable(message: &str) -> &str {
    message
        .strip_prefix("GDBus.Error:")
        .and_then(|rest| rest.split_once(": "))
        .map_or(message, |(_, text)| text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_timeout_means_not_responding_anything_else_stopped() {
        let timeout = glib::Error::new(gio::IOErrorEnum::TimedOut, "Timeout was reached");
        assert_eq!(StatusError::from_call(&timeout), StatusError::NotResponding);
        let gone = glib::Error::new(
            gio::DBusError::ServiceUnknown,
            "GDBus.Error:org.freedesktop.DBus.Error.ServiceUnknown: The name is not activatable",
        );
        assert_eq!(
            StatusError::from_call(&gone),
            StatusError::Stopped("The name is not activatable".to_owned())
        );
    }

    #[test]
    fn an_invalid_grant_means_the_login_expired() {
        let status = Status {
            last_error: Some("OAuth error: invalid_grant: Token has been expired".into()),
            ..Status::default()
        };
        assert!(status.login_expired());
        assert!(!status.waiting_for_keyring());
    }

    #[test]
    fn remote_errors_lose_their_d_bus_prefix() {
        assert_eq!(
            readable("GDBus.Error:org.freedesktop.DBus.Error.InvalidArgs: /x: no such item"),
            "/x: no such item"
        );
        assert_eq!(readable("Timeout was reached"), "Timeout was reached");
    }

    #[test]
    fn status_reads_the_daemon_json_and_ignores_new_fields() {
        let status: Status = serde_json::from_str(
            r#"{"mount_point": "/home/u/GoogleDrive", "online": true, "pinned_bytes": 5,
                "pending_uploads": 2, "pending_deletions": 1, "future_field": [1, 2]}"#,
        )
        .unwrap();
        assert_eq!(status.mount_point, "/home/u/GoogleDrive");
        assert_eq!(status.pending(), 3);
        assert!(!status.login_expired());
    }

    #[test]
    fn the_daemon_says_when_it_waits_for_the_keyring() {
        // The daemon's message (`lokaldrive_gdrive::Error::NotYetAvailable`).
        let status = Status {
            last_error: Some("waiting for the session's keyring".into()),
            ..Status::default()
        };
        assert!(status.waiting_for_keyring() && !status.login_expired());
    }
}
