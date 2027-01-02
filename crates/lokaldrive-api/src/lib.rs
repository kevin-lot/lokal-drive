//! What the daemon and its clients say to each other on D-Bus: the names, and the types in JSON.
//! After an upgrade, the two sides can have different versions until the daemon restarts.

use lokaldrive_paths::MountPoint;
use serde::Deserialize;
use serde::Serialize;

/// The name that the daemon takes on the session bus.
pub const BUS_NAME: &str = "me.kevinlot.LokalDrive.Daemon";
pub const INTERFACE: &str = "me.kevinlot.LokalDrive.Daemon1";
pub const OBJECT_PATH: &str = "/me/kevinlot/LokalDrive/Daemon";

/// Why an item could not be sent or downloaded.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureReason {
    AccessDenied,
    ChangedMeanwhile,
    DriveFull,
    FolderLimit,
    LocalFile,
    LocalState,
    Login,
    Network,
    RateLimited,
    /// An error of Drive, or a reason that only the other version knows.
    #[serde(other)]
    DriveError,
}

impl FailureReason {
    #[must_use = "it only gives the text"]
    pub const fn text(
        self,
        fr: bool,
    ) -> &'static str {
        match (self, fr) {
            (Self::AccessDenied, false) => return "Your Google account has no right to do this",
            (Self::AccessDenied, true) => return "Votre compte Google n'a pas le droit de faire ça",
            (Self::ChangedMeanwhile, false) => return "Another device changes it at the same time",
            (Self::ChangedMeanwhile, true) => return "Un autre appareil le modifie en même temps",
            (Self::DriveError, false) => return "Google Drive answers with an error",
            (Self::DriveError, true) => return "Google Drive répond par une erreur",
            (Self::DriveFull, false) => return "Your Google Drive is full: free some space",
            (Self::DriveFull, true) => return "Votre Google Drive est plein : libérez de la place",
            (Self::FolderLimit, false) => return "Its folder on Google Drive has too many items, or is too deep",
            (Self::FolderLimit, true) => return "Son dossier sur Google Drive a trop d'éléments, ou est trop profond",
            (Self::LocalFile, false) => return "Its content on this computer cannot be read or written",
            (Self::LocalFile, true) => return "Son contenu sur cet ordinateur ne peut pas être lu ou écrit",
            (Self::LocalState, false) => return "The local database gives an error",
            (Self::LocalState, true) => return "La base de données locale donne une erreur",
            (Self::Login, false) => return "The Google login does not work",
            (Self::Login, true) => return "La connexion Google ne marche pas",
            (Self::Network, false) => return "Google Drive cannot be reached",
            (Self::Network, true) => return "Google Drive est injoignable",
            (Self::RateLimited, false) => return "Google Drive asks to slow down",
            (Self::RateLimited, true) => return "Google Drive demande de ralentir",
        }
    }
}

/// The link to Google, as the clients show it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Link {
    Expired,
    Offline,
    Online,
    Waiting,
}

/// The state of the Google login.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Login {
    /// Google refuses it (7 days in Testing mode, or removed): the user must sign in again.
    Expired,
    #[default]
    Ready,
    /// It cannot be read yet: the session's keyring is starting.
    Waiting,
}

/// Why the daemon must start again.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RestartCause {
    /// A part of it stopped.
    Failure,
    /// A new version is installed.
    Upgrade,
}

/// What needs the user.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Attention {
    pub conflicts: Vec<String>,
    pub deletions_paused: Option<usize>,
    pub deletions_paused_list: Option<DeletionList>,
    pub download_failures: Vec<FailedItem>,
    pub send_failures: Vec<FailedItem>,
}

impl Attention {
    /// Number of things to look at.
    #[must_use = "it only counts the items"]
    pub fn count(&self) -> usize {
        return self
            .conflicts
            .len()
            .saturating_add(usize::from(
                self.deletions_paused.is_some(),
            ))
            .saturating_add(self.download_failures.len())
            .saturating_add(self.send_failures.len());
    }
}

/// What names the exact deletions held back. A client only sends it back: the daemon checks it.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct DeletionList(String);

impl DeletionList {
    #[must_use = "it only gives the text"]
    pub fn as_str(&self) -> &str {
        return &self.0;
    }

    pub fn new<T>(text: T) -> Self
    where
        T: Into<String>,
    {
        return Self(text.into());
    }
}

/// An item that could not be sent or downloaded.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct FailedItem {
    pub name: String,
    /// Nothing tries again before an action of the user.
    pub needs_user: bool,
    pub reason: FailureReason,
    /// The number of the other changes that wait for this one.
    pub waiting: u64,
}

impl FailedItem {
    /// The reason, and what occurs next.
    #[must_use = "it only gives the text"]
    pub fn detail(
        &self,
        fr: bool,
    ) -> String {
        let waiting = match (self.waiting, fr) {
            (0, _) => String::new(),
            (1, false) => " · 1 other change waits for it".to_owned(),
            (1, true) => " · 1 autre modification attend derrière".to_owned(),
            (count, false) => format!(" · {count} other changes wait for it"),
            (count, true) => format!(" · {count} autres modifications attendent derrière"),
        };
        let next = match (self.needs_user, fr) {
            (false, false) => " · a new try comes later",
            (false, true) => " · nouvel essai plus tard",
            (true, _) => "",
        };
        return format!(
            "{}{waiting}{next}",
            self.reason.text(fr)
        );
    }
}

/// What the window shows and edits. Sizes in bytes, the interval in seconds.
/// A missing field is an error: its default value would replace the setting of the user.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
pub struct Prefs {
    pub cache_max_bytes: u64,
    pub max_delete: u64,
    /// Absolute path.
    pub mount_point: MountPoint,
    pub poll_interval_secs: u64,
    pub read_only: bool,
    /// The saved folder or writing setting differs from the running one. The daemon ignores it
    /// in the preferences that it receives.
    #[serde(default)]
    pub restart_needed: bool,
    pub thumbnail_max_bytes: u64,
}

/// The state of the daemon. A field that the other version does not send has its default value.
/// Times in seconds since the Unix epoch.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(default)]
pub struct Status {
    pub cache_bytes: u64,
    pub cache_max_bytes: u64,
    /// Conflict copies created recently (names).
    pub conflicts: Vec<String>,
    /// Deletions held back by the safety limit.
    pub deletions_paused: Option<usize>,
    /// What names these deletions, to confirm them.
    pub deletions_paused_list: Option<DeletionList>,
    /// Temporary copies (not kept), which the cache budget applies to.
    pub evictable_bytes: u64,
    pub items: u64,
    pub last_error: Option<String>,
    pub last_full_sync: Option<u64>,
    pub last_sync: Option<u64>,
    pub login: Login,
    pub mount_point: MountPoint,
    pub online: bool,
    pub pending_deletions: u64,
    pub pending_folders: u64,
    pub pending_renames: u64,
    pub pending_upload_bytes: u64,
    pub pending_uploads: u64,
    /// The pinned files that could not be downloaded.
    pub download_failures: Vec<FailedItem>,
    pub pinned_bytes: u64,
    pub pinned_files: u64,
    pub pinned_missing_bytes: u64,
    pub pinned_missing_files: u64,
    pub quota_limit: Option<u64>,
    pub quota_used: Option<u64>,
    pub read_only: bool,
    /// A restart waits for the end of the use of the folder, for too long.
    pub restart_waits: Option<RestartCause>,
    /// The local changes that could not be sent.
    pub send_failures: Vec<FailedItem>,
}

impl Status {
    #[must_use = "it only reads the problems"]
    pub fn attention(&self) -> Attention {
        return Attention {
            conflicts: self.conflicts.clone(),
            deletions_paused: self.deletions_paused,
            deletions_paused_list: self.deletions_paused_list.clone(),
            download_failures: self.download_failures.clone(),
            send_failures: self.send_failures.clone(),
        };
    }

    /// The login comes before the network: without it, the network changes nothing.
    #[must_use = "it only reads the link"]
    pub const fn link(&self) -> Link {
        match self.login {
            Login::Expired => return Link::Expired,
            Login::Ready => {}
            Login::Waiting => return Link::Waiting,
        }
        if self.online {
            return Link::Online;
        }
        return Link::Offline;
    }

    /// The local changes that wait to be sent to Drive.
    #[must_use = "it only adds the numbers"]
    pub const fn pending(&self) -> u64 {
        return self
            .pending_uploads
            .saturating_add(self.pending_renames)
            .saturating_add(self.pending_deletions)
            .saturating_add(self.pending_folders);
    }
}

/// The ID of an item of the Drive trash. A client only sends it back: the daemon checks it.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct TrashId(String);

impl TrashId {
    #[must_use = "it only gives the text of the ID"]
    pub fn as_str(&self) -> &str {
        return &self.0;
    }

    pub fn new<T>(text: T) -> Self
    where
        T: Into<String>,
    {
        return Self(text.into());
    }
}

/// An item of the Drive trash.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct TrashItem {
    pub folder: bool,
    pub id: TrashId,
    /// RFC 3339.
    pub modified_time: Option<String>,
    pub name: String,
    /// Only the owner can delete an item for good.
    pub owned: bool,
    pub size: Option<u64>,
    /// RFC 3339; `None` in My Drive (Drive gives it for shared drives only).
    pub trashed_time: Option<String>,
}

#[cfg(test)]
mod tests {
    use serde_json::Value;

    use super::*;

    #[test]
    fn a_status_of_another_version_is_read() {
        let status: Status = serde_json::from_value(parsed(
            r#"{
            "future_field": [1, 2],
            "mount_point": "/home/u/Drive",
            "online": true,
            "pending_deletions": 1,
            "pending_uploads": 2
        }"#,
        ))
        .unwrap();
        let expected = Status {
            mount_point: MountPoint::new("/home/u/Drive"),
            online: true,
            pending_deletions: 1,
            pending_uploads: 2,
            ..Status::default()
        };
        assert_eq!(status, expected);
        assert_eq!(status.pending(), 3);
    }

    #[test]
    fn a_failure_tells_its_reason_and_what_occurs_next() {
        let failure = FailedItem {
            name: "a".to_owned(),
            needs_user: true,
            reason: FailureReason::AccessDenied,
            waiting: 2,
        };
        assert_eq!(
            failure.detail(false),
            "Your Google account has no right to do this · 2 other changes wait for it"
        );
        let retried = FailedItem {
            needs_user: false,
            waiting: 0,
            ..failure
        };
        assert_eq!(
            retried.detail(true),
            "Votre compte Google n'a pas le droit de faire ça · nouvel essai plus tard"
        );
    }

    #[test]
    fn a_reason_of_another_version_is_read() {
        let reason: FailureReason = serde_json::from_value(Value::from("of_a_newer_version")).unwrap();
        assert_eq!(reason, FailureReason::DriveError);
    }

    #[test]
    fn an_item_of_the_trash_keeps_its_json() {
        let item = TrashItem {
            folder: false,
            id: TrashId::new("abc"),
            modified_time: Some("2026-11-10T10:00:00.000Z".to_owned()),
            name: "a.txt".to_owned(),
            owned: true,
            size: Some(3),
            trashed_time: None,
        };
        let json = parsed(
            r#"{
            "folder": false,
            "id": "abc",
            "modified_time": "2026-11-10T10:00:00.000Z",
            "name": "a.txt",
            "owned": true,
            "size": 3,
            "trashed_time": null
        }"#,
        );
        assert_eq!(
            serde_json::to_value(&item).unwrap(),
            json
        );
        assert_eq!(
            serde_json::from_value::<TrashItem>(json).unwrap(),
            item
        );
    }

    #[test]
    fn attention_counts_every_problem() {
        let failed = || {
            return vec![FailedItem {
                name: "b".to_owned(),
                needs_user: false,
                reason: FailureReason::DriveFull,
                waiting: 0,
            }];
        };
        let status = Status {
            conflicts: vec!["a (conflict).txt".to_owned()],
            deletions_paused: Some(60),
            download_failures: failed(),
            send_failures: failed(),
            ..Status::default()
        };
        assert_eq!(status.attention().count(), 4);
        assert_eq!(Status::default().attention().count(), 0);
    }

    #[test]
    fn every_kind_of_local_change_counts_as_pending() {
        let status = Status {
            pending_deletions: 1,
            pending_folders: 2,
            pending_renames: 3,
            pending_upload_bytes: 100,
            pending_uploads: 4,
            ..Status::default()
        };
        assert_eq!(
            status.pending(),
            10,
            "bytes are not changes"
        );
    }

    fn parsed(text: &str) -> Value {
        return serde_json::from_str(text).unwrap();
    }

    #[test]
    fn the_login_comes_before_the_network() {
        let link = |login: Login, online: bool| {
            return Status {
                login,
                online,
                ..Status::default()
            }
            .link();
        };
        assert_eq!(
            link(Login::Expired, true),
            Link::Expired
        );
        assert_eq!(
            link(Login::Waiting, false),
            Link::Waiting
        );
        assert_eq!(link(Login::Ready, false), Link::Offline);
        assert_eq!(link(Login::Ready, true), Link::Online);
    }

    #[test]
    fn the_preferences_keep_their_json_and_need_each_setting() {
        let prefs = Prefs {
            cache_max_bytes: 5,
            max_delete: 50,
            mount_point: MountPoint::new("/home/u/Drive"),
            poll_interval_secs: 60,
            read_only: true,
            restart_needed: false,
            thumbnail_max_bytes: 7,
        };
        let mut json = parsed(
            r#"{
            "cache_max_bytes": 5,
            "max_delete": 50,
            "mount_point": "/home/u/Drive",
            "poll_interval_secs": 60,
            "read_only": true,
            "restart_needed": false,
            "thumbnail_max_bytes": 7
        }"#,
        );
        assert_eq!(
            serde_json::to_value(&prefs).unwrap(),
            json
        );
        let fields = json.as_object_mut().unwrap();
        fields.remove("restart_needed").unwrap();
        assert_eq!(
            serde_json::from_value::<Prefs>(json.clone()).unwrap(),
            prefs
        );
        json.as_object_mut().unwrap().remove("max_delete").unwrap();
        serde_json::from_value::<Prefs>(json).unwrap_err();
    }

    #[test]
    fn the_status_keeps_its_json() {
        let status = Status {
            cache_bytes: 1,
            cache_max_bytes: 2,
            conflicts: vec!["a (conflict).txt".to_owned()],
            deletions_paused: Some(60),
            deletions_paused_list: Some(DeletionList::new("abc")),
            evictable_bytes: 3,
            items: 4,
            last_error: Some("timeout".to_owned()),
            last_full_sync: Some(5),
            last_sync: Some(6),
            login: Login::Expired,
            mount_point: MountPoint::new("/home/u/Drive"),
            online: true,
            pending_deletions: 7,
            pending_folders: 8,
            pending_renames: 9,
            pending_upload_bytes: 10,
            pending_uploads: 11,
            download_failures: vec![FailedItem {
                name: "a.txt".to_owned(),
                needs_user: true,
                reason: FailureReason::AccessDenied,
                waiting: 3,
            }],
            pinned_bytes: 12,
            pinned_files: 13,
            pinned_missing_bytes: 14,
            pinned_missing_files: 15,
            quota_limit: None,
            quota_used: Some(16),
            read_only: false,
            restart_waits: Some(RestartCause::Upgrade),
            send_failures: Vec::new(),
        };
        let json = parsed(
            r#"{
            "cache_bytes": 1,
            "cache_max_bytes": 2,
            "conflicts": ["a (conflict).txt"],
            "deletions_paused": 60,
            "deletions_paused_list": "abc",
            "evictable_bytes": 3,
            "items": 4,
            "last_error": "timeout",
            "last_full_sync": 5,
            "last_sync": 6,
            "login": "expired",
            "mount_point": "/home/u/Drive",
            "online": true,
            "pending_deletions": 7,
            "pending_folders": 8,
            "pending_renames": 9,
            "pending_upload_bytes": 10,
            "pending_uploads": 11,
            "download_failures": [
                { "name": "a.txt", "needs_user": true, "reason": "access_denied", "waiting": 3 }
            ],
            "pinned_bytes": 12,
            "pinned_files": 13,
            "pinned_missing_bytes": 14,
            "pinned_missing_files": 15,
            "quota_limit": null,
            "quota_used": 16,
            "read_only": false,
            "restart_waits": "upgrade",
            "send_failures": []
        }"#,
        );
        assert_eq!(
            serde_json::to_value(&status).unwrap(),
            json
        );
        assert_eq!(
            serde_json::from_value::<Status>(json).unwrap(),
            status
        );
    }
}
