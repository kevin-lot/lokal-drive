//! What the sync engine needs from Google Drive, independent of HTTP.

use std::future::Future;
use std::io;
use std::path::Path;
use std::time::SystemTime;

use crate::connectivity::Connectivity;
use crate::values::{
    FileId,
    InvalidValue,
};

/// Receives downloaded bytes in order.
pub type Sink<'sink> = &'sink mut (dyn FnMut(&[u8]) -> io::Result<()> + Send);

pub const FOLDER_MIME: &str = "application/vnd.google-apps.folder";
pub const SHORTCUT_MIME: &str = "application/vnd.google-apps.shortcut";
const GOOGLE_APPS_PREFIX: &str = "application/vnd.google-apps.";

/// The subset of the Drive API the sync engine uses.
pub trait RemoteDrive: Send + Sync + 'static {
    /// ID of the "My Drive" root folder.
    fn root_id(&self) -> impl Future<Output = Result<FileId, RemoteError>> + Send;

    /// Every non-trashed item visible to the user, in no particular order.
    fn list_all(&self) -> impl Future<Output = Result<Vec<RemoteItem>, RemoteError>> + Send;

    /// Token marking "now" in the change log.
    fn start_page_token(&self) -> impl Future<Output = Result<String, RemoteError>> + Send;

    /// One page of changes since `page_token`, restricted to My Drive.
    fn changes(
        &self,
        page_token: &str,
    ) -> impl Future<Output = Result<ChangesPage, RemoteError>> + Send;

    /// Whether Drive can be reached, as the last requests found.
    fn connectivity(&self) -> &Connectivity;

    /// Streams the content of a binary file into `sink`.
    fn download(
        &self,
        file_id: &FileId,
        sink: Sink<'_>,
    ) -> impl Future<Output = Result<(), RemoteError>> + Send;

    /// Reads `len` bytes of a file's content at `offset` (fewer at the end of the file).
    fn read_range(
        &self,
        file_id: &FileId,
        len: u64,
        offset: u64,
    ) -> impl Future<Output = Result<Vec<u8>, RemoteError>> + Send;

    /// Current metadata of an item; `None` if it no longer exists.
    fn get_item(
        &self,
        file_id: &FileId,
    ) -> impl Future<Output = Result<Option<RemoteItem>, RemoteError>> + Send;

    /// A Drive ID for an item to create. With the same ID, a second try of a creation cannot make
    /// a duplicate: it fails with [`RemoteCause::AlreadyExists`].
    fn new_id(&self) -> impl Future<Output = Result<FileId, RemoteError>> + Send;

    /// `file_id` comes from [`Self::new_id`].
    fn create_folder(
        &self,
        file_id: &FileId,
        name: &str,
        parent_id: &FileId,
    ) -> impl Future<Output = Result<RemoteItem, RemoteError>> + Send;

    /// Creates a file with the content of `source`. `file_id` comes from [`Self::new_id`].
    fn upload_new(
        &self,
        file_id: &FileId,
        name: &str,
        parent_id: &FileId,
        source: &Path,
    ) -> impl Future<Output = Result<RemoteItem, RemoteError>> + Send;

    /// Replaces the content of an existing file (a new revision of the same file).
    fn upload_content(
        &self,
        file_id: &FileId,
        source: &Path,
    ) -> impl Future<Output = Result<RemoteItem, RemoteError>> + Send;

    /// Renames an item and, with `moving`, moves it.
    fn update_metadata(
        &self,
        file_id: &FileId,
        moving: Option<FolderMove<'_>>,
        name: &str,
    ) -> impl Future<Output = Result<RemoteItem, RemoteError>> + Send;

    /// Moves an item to the Drive trash (recoverable for 30 days). Succeeds if it is gone.
    fn trash(&self, file_id: &FileId) -> impl Future<Output = Result<(), RemoteError>> + Send;

    fn quota(&self) -> impl Future<Output = Result<Quota, RemoteError>> + Send;
}

/// How an item is exposed in the filesystem.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NodeKind {
    Directory,
    File,
    /// Google Docs, Sheets, Slides…: no binary content, exposed as a small link file.
    GoogleDoc,
    Shortcut,
}

impl NodeKind {
    pub(crate) const fn from_db(value: i64) -> Self {
        match value {
            0 => return Self::Directory,
            2 => return Self::GoogleDoc,
            3 => return Self::Shortcut,
            _ => return Self::File,
        }
    }

    #[must_use]
    pub fn from_mime(mime_type: &str) -> Self {
        match mime_type {
            FOLDER_MIME => return Self::Directory,
            SHORTCUT_MIME => return Self::Shortcut,
            mime if mime.starts_with(GOOGLE_APPS_PREFIX) => return Self::GoogleDoc,
            _ => return Self::File,
        }
    }

    pub(crate) const fn to_db(self) -> i64 {
        match self {
            Self::Directory => return 0,
            Self::File => return 1,
            Self::GoogleDoc => return 2,
            Self::Shortcut => return 3,
        }
    }
}

/// The failures that a caller handles apart. The text of an error is only for the user.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RemoteCause {
    /// Drive already has an item with the ID of the item to create.
    AlreadyExists,
    /// Nobody reads the download any more.
    Cancelled,
    /// The login cannot be read yet: the session's keyring is starting.
    LoginNotReady,
    /// Google refuses the login: the user must sign in again.
    LoginRefused,
    #[default]
    Other,
}

/// One entry of the Drive change log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteChange {
    /// Created or modified (a trashed item is reported here with `trashed = true`).
    Changed(RemoteItem),
    /// Deleted, or no longer visible to the user.
    Removed { file_id: FileId },
}

#[derive(Debug, Clone, Default)]
pub struct ChangesPage {
    pub changes: Vec<RemoteChange>,
    /// Present on the last page: where to resume next time.
    pub new_start_page_token: Option<String>,
    /// More changes are available with this token.
    pub next_page_token: Option<String>,
}

/// The move of an item to another Drive folder: the IDs of the two folders.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FolderMove<'id> {
    /// `None`: the item has no folder.
    pub from: Option<&'id FileId>,
    pub to: &'id FileId,
}

/// Storage space of the account.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Quota {
    /// `None` for unlimited plans.
    pub limit: Option<u64>,
    pub used: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct RemoteError {
    pub cause: RemoteCause,
    pub message: String,
    /// Drive did not answer: the network failed. Also transient.
    pub no_answer: bool,
    /// Worth retrying later (network down, quota…).
    pub transient: bool,
}

impl RemoteError {
    /// The request got no answer from Drive.
    pub fn no_answer<T>(message: T) -> Self
    where
        T: Into<String>,
    {
        return Self {
            cause: RemoteCause::Other,
            message: message.into(),
            no_answer: true,
            transient: true,
        };
    }

    pub fn permanent<T>(message: T) -> Self
    where
        T: Into<String>,
    {
        return Self {
            cause: RemoteCause::Other,
            message: message.into(),
            no_answer: false,
            transient: false,
        };
    }

    pub fn transient<T>(message: T) -> Self
    where
        T: Into<String>,
    {
        return Self {
            cause: RemoteCause::Other,
            message: message.into(),
            no_answer: false,
            transient: true,
        };
    }
}

impl From<InvalidValue> for RemoteError {
    fn from(error: InvalidValue) -> Self {
        return Self::permanent(format!("Drive answered an {error}"));
    }
}

/// Metadata of a Drive item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteItem {
    pub created: SystemTime,
    pub id: FileId,
    pub md5: Option<String>,
    pub mime_type: String,
    pub modified: SystemTime,
    pub name: String,
    /// Only the first parent is used (multiple parents are a legacy Drive feature).
    pub parents: Vec<FileId>,
    pub shortcut_target: Option<FileId>,
    pub size: Option<u64>,
    pub trashed: bool,
    pub version: Option<i64>,
}

impl RemoteItem {
    /// Identifies a content version, as [`crate::store::Node::content_key`] does.
    pub(crate) fn content_key(&self) -> Option<String> {
        return content_key(self.md5.as_deref(), self.version);
    }

    #[must_use]
    pub fn kind(&self) -> NodeKind {
        return NodeKind::from_mime(&self.mime_type);
    }
}

/// Identifies a content version: the md5 when Drive provides one, else the version.
pub(crate) fn content_key(md5: Option<&str>, version: Option<i64>) -> Option<String> {
    return md5
        .map(str::to_owned)
        .or_else(|| return version.map(|number| format!("v{number}")));
}

/// Content of the link file exposing a Google Docs item.
#[must_use]
pub fn google_doc_content(file_id: &FileId) -> Vec<u8> {
    return format!(
        "{{\"url\": \"https://drive.google.com/open?id={file_id}\", \"doc_id\": \"{file_id}\"}}\n"
    )
    .into_bytes();
}

/// Extension of the link file exposing a Google Docs item.
#[must_use]
pub fn google_doc_extension(mime_type: &str) -> &'static str {
    match mime_type.strip_prefix(GOOGLE_APPS_PREFIX) {
        Some("document") => return ".gdoc",
        Some("spreadsheet") => return ".gsheet",
        Some("presentation") => return ".gslides",
        Some("drawing") => return ".gdraw",
        Some("form") => return ".gform",
        Some("jam") => return ".gjam",
        Some("map") => return ".gmap",
        Some("site") => return ".gsite",
        _ => return ".glink",
    }
}

#[cfg(test)]
mod tests {
    use super::content_key;

    #[test]
    fn content_key_prefers_the_md5() {
        assert_eq!(content_key(Some("abc"), Some(7)).as_deref(), Some("abc"));
        assert_eq!(content_key(None, Some(7)).as_deref(), Some("v7"));
        assert_eq!(content_key(None, None), None);
    }
}
