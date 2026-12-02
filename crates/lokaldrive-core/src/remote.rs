//! What the sync engine needs from Google Drive, independent of HTTP.

use std::future::Future;
use std::path::Path;
use std::time::SystemTime;

pub const FOLDER_MIME: &str = "application/vnd.google-apps.folder";
pub const SHORTCUT_MIME: &str = "application/vnd.google-apps.shortcut";
const GOOGLE_APPS_PREFIX: &str = "application/vnd.google-apps.";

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
    #[must_use]
    pub fn from_mime(mime_type: &str) -> Self {
        match mime_type {
            FOLDER_MIME => Self::Directory,
            SHORTCUT_MIME => Self::Shortcut,
            m if m.starts_with(GOOGLE_APPS_PREFIX) => Self::GoogleDoc,
            _ => Self::File,
        }
    }

    pub(crate) fn to_db(self) -> i64 {
        match self {
            Self::Directory => 0,
            Self::File => 1,
            Self::GoogleDoc => 2,
            Self::Shortcut => 3,
        }
    }

    pub(crate) fn from_db(value: i64) -> Self {
        match value {
            0 => Self::Directory,
            2 => Self::GoogleDoc,
            3 => Self::Shortcut,
            _ => Self::File,
        }
    }
}

/// Metadata of a Drive item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteItem {
    pub id: String,
    pub name: String,
    pub mime_type: String,
    /// Only the first parent is used (multiple parents are a legacy Drive feature).
    pub parents: Vec<String>,
    pub size: Option<u64>,
    pub modified: SystemTime,
    pub created: SystemTime,
    pub md5: Option<String>,
    pub version: Option<i64>,
    pub trashed: bool,
    pub shortcut_target: Option<String>,
}

impl RemoteItem {
    #[must_use]
    pub fn kind(&self) -> NodeKind {
        NodeKind::from_mime(&self.mime_type)
    }
}

/// One entry of the Drive change log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteChange {
    /// Deleted, or no longer visible to the user.
    Removed { file_id: String },
    /// Created or modified (a trashed item is reported here with `trashed = true`).
    Changed(RemoteItem),
}

#[derive(Debug, Clone, Default)]
pub struct ChangesPage {
    pub changes: Vec<RemoteChange>,
    /// More changes are available with this token.
    pub next_page_token: Option<String>,
    /// Present on the last page: where to resume next time.
    pub new_start_page_token: Option<String>,
}

#[derive(Debug, Clone, thiserror::Error)]
#[error("{message}")]
pub struct RemoteError {
    pub message: String,
    /// Worth retrying later (network down, quota…).
    pub transient: bool,
}

impl RemoteError {
    pub fn permanent(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            transient: false,
        }
    }

    pub fn transient(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            transient: true,
        }
    }
}

/// Storage space of the account.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Quota {
    pub used: u64,
    /// `None` for unlimited plans.
    pub limit: Option<u64>,
}

/// Receives downloaded bytes in order.
pub type Sink<'a> = &'a mut (dyn FnMut(&[u8]) -> std::io::Result<()> + Send);

/// The subset of the Drive API the sync engine uses.
pub trait RemoteDrive: Send + Sync + 'static {
    /// ID of the "My Drive" root folder.
    fn root_id(&self) -> impl Future<Output = Result<String, RemoteError>> + Send;

    /// Every non-trashed item visible to the user, in no particular order.
    fn list_all(&self) -> impl Future<Output = Result<Vec<RemoteItem>, RemoteError>> + Send;

    /// Token marking "now" in the change log.
    fn start_page_token(&self) -> impl Future<Output = Result<String, RemoteError>> + Send;

    /// One page of changes since `page_token`, restricted to My Drive.
    fn changes(
        &self,
        page_token: &str,
    ) -> impl Future<Output = Result<ChangesPage, RemoteError>> + Send;

    /// Streams the content of a binary file into `sink`.
    fn download(
        &self,
        file_id: &str,
        sink: Sink<'_>,
    ) -> impl Future<Output = Result<(), RemoteError>> + Send;

    /// Reads `len` bytes of a file's content at `offset` (fewer at the end of the file).
    fn read_range(
        &self,
        file_id: &str,
        offset: u64,
        len: u64,
    ) -> impl Future<Output = Result<Vec<u8>, RemoteError>> + Send;

    /// Current metadata of an item; `None` if it no longer exists.
    fn get_item(
        &self,
        file_id: &str,
    ) -> impl Future<Output = Result<Option<RemoteItem>, RemoteError>> + Send;

    fn create_folder(
        &self,
        parent_id: &str,
        name: &str,
    ) -> impl Future<Output = Result<RemoteItem, RemoteError>> + Send;

    /// Creates a file with the content of `source`.
    fn upload_new(
        &self,
        parent_id: &str,
        name: &str,
        source: &Path,
    ) -> impl Future<Output = Result<RemoteItem, RemoteError>> + Send;

    /// Replaces the content of an existing file (a new revision of the same file).
    fn upload_content(
        &self,
        file_id: &str,
        source: &Path,
    ) -> impl Future<Output = Result<RemoteItem, RemoteError>> + Send;

    /// Renames an item and, with `move_from_to = Some((old_parent, new_parent))`, moves it.
    fn update_metadata(
        &self,
        file_id: &str,
        name: &str,
        move_from_to: Option<(&str, &str)>,
    ) -> impl Future<Output = Result<RemoteItem, RemoteError>> + Send;

    /// Moves an item to the Drive trash (recoverable for 30 days). Succeeds if it is gone.
    fn trash(&self, file_id: &str) -> impl Future<Output = Result<(), RemoteError>> + Send;

    fn quota(&self) -> impl Future<Output = Result<Quota, RemoteError>> + Send;
}

/// Extension of the link file exposing a Google Docs item.
#[must_use]
pub fn google_doc_extension(mime_type: &str) -> &'static str {
    match mime_type.strip_prefix(GOOGLE_APPS_PREFIX) {
        Some("document") => ".gdoc",
        Some("spreadsheet") => ".gsheet",
        Some("presentation") => ".gslides",
        Some("drawing") => ".gdraw",
        Some("form") => ".gform",
        Some("jam") => ".gjam",
        Some("map") => ".gmap",
        Some("site") => ".gsite",
        _ => ".glink",
    }
}

/// Content of the link file exposing a Google Docs item.
#[must_use]
pub fn google_doc_content(file_id: &str) -> Vec<u8> {
    format!(
        "{{\"url\": \"https://drive.google.com/open?id={file_id}\", \"doc_id\": \"{file_id}\"}}\n"
    )
    .into_bytes()
}
