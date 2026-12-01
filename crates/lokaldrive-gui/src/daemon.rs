//! Client of the daemon's D-Bus interface (`org.lokaldrive.Daemon1`).

use gtk::prelude::*;
use gtk::{gio, glib};
use serde::Deserialize;

const BUS_NAME: &str = "org.lokaldrive.Daemon";
const OBJECT_PATH: &str = "/org/lokaldrive/Daemon";
const INTERFACE: &str = "org.lokaldrive.Daemon1";

/// The part of the daemon's `Status` the window shows. Unknown fields are ignored.
#[derive(Debug, Default, Clone, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct Status {
    pub mount_point: String,
    pub online: bool,
    pub last_error: Option<String>,
    pub cache_bytes: u64,
    pub cache_max_bytes: u64,
    pub pinned_bytes: u64,
    pub pinned_missing_bytes: u64,
    pub pending_uploads: u64,
    pub pending_renames: u64,
    pub pending_deletions: u64,
    pub pending_folders: u64,
    pub quota_used: Option<u64>,
    pub quota_limit: Option<u64>,
}

impl Status {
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
}

#[derive(Clone)]
pub struct Daemon {
    bus: gio::DBusConnection,
}

impl Daemon {
    pub async fn connect() -> Result<Self, glib::Error> {
        Ok(Self {
            bus: gio::bus_get_future(gio::BusType::Session).await?,
        })
    }

    /// Fails when the daemon is not running.
    pub async fn status(&self) -> Result<Status, String> {
        let reply = self
            .call(
                "Status",
                None,
                Some(glib::VariantTy::new("(s)").expect("valid")),
                10_000,
            )
            .await?;
        let (json,) = reply
            .get::<(String,)>()
            .ok_or_else(|| "unexpected reply from the daemon".to_owned())?;
        serde_json::from_str(&json).map_err(|e| e.to_string())
    }

    /// `state`: `pinned`, `inherit` or `online-only`.
    pub async fn set_pin(&self, paths: Vec<String>, state: &str) -> Result<(), String> {
        let parameters = (paths, state).to_variant();
        self.call("SetPin", Some(&parameters), None, 60_000)
            .await
            .map(drop)
    }

    async fn call(
        &self,
        method: &str,
        parameters: Option<&glib::Variant>,
        reply_type: Option<&glib::VariantTy>,
        timeout_ms: i32,
    ) -> Result<glib::Variant, String> {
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
            .map_err(|e| readable(e.message()).to_owned())
    }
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
    fn remote_errors_lose_their_d_bus_prefix() {
        assert_eq!(
            readable("GDBus.Error:org.freedesktop.DBus.Error.InvalidArgs: /x: no such item"),
            "/x: no such item"
        );
        assert_eq!(readable("Timeout was reached"), "Timeout was reached");
    }

    #[test]
    fn an_invalid_grant_means_the_login_expired() {
        let status = Status {
            last_error: Some("OAuth error: invalid_grant: Token has been expired".into()),
            ..Status::default()
        };
        assert!(status.login_expired());
    }
}
