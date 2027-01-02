//! What the sync engine needs from Google Drive, independent of HTTP.

use std::future::Future;
use std::io;
use std::path::Path;
use std::time::SystemTime;

use crate::connectivity::Connectivity;
use crate::values::ContentKey;
use crate::values::DriveName;
use crate::values::DriveVersion;
use crate::values::FileId;
use crate::values::InvalidValue;
use crate::values::Md5Sum;
use crate::values::MimeType;
use crate::values::PageToken;

/// Receives downloaded bytes in order.
pub type Sink<'sink> = &'sink mut (dyn FnMut(&[u8]) -> io::Result<()> + Send);

/// The subset of the Drive API the sync engine uses.
pub trait RemoteDrive: Send + Sync + 'static {
    /// ID of the "My Drive" root folder.
    fn root_id(&self) -> impl Future<Output = Result<FileId, RemoteError>> + Send;

    /// Every non-trashed item visible to the user, in no particular order.
    fn list_all(&self) -> impl Future<Output = Result<Vec<RemoteItem>, RemoteError>> + Send;

    /// Token marking "now" in the change log.
    fn start_page_token(&self) -> impl Future<Output = Result<PageToken, RemoteError>> + Send;

    /// One page of changes since `page_token`, restricted to My Drive.
    fn changes(
        &self,
        page_token: &PageToken,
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
        name: &DriveName,
        parent_id: &FileId,
    ) -> impl Future<Output = Result<RemoteItem, RemoteError>> + Send;

    /// Creates a file with the content of `source`. `file_id` comes from [`Self::new_id`].
    fn upload_new(
        &self,
        file_id: &FileId,
        name: &DriveName,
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
        name: &DriveName,
    ) -> impl Future<Output = Result<RemoteItem, RemoteError>> + Send;

    /// Moves an item to the Drive trash (recoverable for 30 days), and gives its new version.
    /// `None` if it no longer exists.
    fn trash(
        &self,
        file_id: &FileId,
    ) -> impl Future<Output = Result<Option<DriveVersion>, RemoteError>> + Send;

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

    #[must_use = "the kind tells how to show the item"]
    pub fn from_mime(mime_type: &MimeType) -> Self {
        match mime_type.google_kind() {
            None => return Self::File,
            Some(_) if *mime_type == MimeType::FOLDER => return Self::Directory,
            Some(_) if *mime_type == MimeType::SHORTCUT => return Self::Shortcut,
            Some(_) => return Self::GoogleDoc,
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
    /// The account has no right to do this.
    AccessDenied,
    /// Drive already has an item with the ID of the item to create.
    AlreadyExists,
    /// Nobody reads the download any more.
    Cancelled,
    /// The account has no space for a content.
    DriveFull,
    /// The folder has too many items, or is too deep.
    FolderLimit,
    /// Drive answered a value that is not correct: the item exists, and cannot be read.
    InvalidValue,
    /// The local file of the request cannot be read.
    LocalFile,
    /// The request went without a correct login.
    LoginFailed,
    /// The login cannot be read yet: the session's keyring is starting.
    LoginNotReady,
    /// Google refuses the login: the user must sign in again.
    LoginRefused,
    #[default]
    Other,
    /// Too many requests: Drive asks to wait.
    RateLimited,
}

/// One entry of the Drive change log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteChange {
    /// Created or modified (a trashed item is reported here with `trashed = true`).
    Changed(RemoteItem),
    /// Deleted, or no longer visible to the user.
    Removed { file_id: FileId },
}

impl RemoteChange {
    /// The ID of the item, and its state if Drive still has it.
    pub(crate) const fn state(&self) -> (&FileId, Option<&RemoteItem>) {
        match self {
            Self::Changed(item) => return (&item.id, Some(item)),
            Self::Removed { file_id } => return (file_id, None),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct ChangesPage {
    pub changes: Vec<RemoteChange>,
    /// Present on the last page: where to resume next time.
    pub new_start_page_token: Option<PageToken>,
    /// More changes are available with this token.
    pub next_page_token: Option<PageToken>,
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

    /// Drive refuses the request for this `cause`.
    pub fn refused<T>(
        cause: RemoteCause,
        message: T,
    ) -> Self
    where
        T: Into<String>,
    {
        return Self {
            cause,
            ..Self::permanent(message)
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
        return Self {
            cause: RemoteCause::InvalidValue,
            ..Self::permanent(format!("Drive answered an {error}"))
        };
    }
}

/// Metadata of a Drive item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteItem {
    pub created: SystemTime,
    pub id: FileId,
    pub md5: Option<Md5Sum>,
    pub mime_type: MimeType,
    pub modified: SystemTime,
    pub name: DriveName,
    /// Only the first parent is used (multiple parents are a legacy Drive feature).
    pub parents: Vec<FileId>,
    pub shortcut_target: Option<FileId>,
    pub size: Option<u64>,
    pub trashed: bool,
    pub version: Option<DriveVersion>,
}

impl RemoteItem {
    /// Identifies a content version, as [`crate::store::node::Node::content_key`] does.
    pub(crate) fn content_key(&self) -> Option<ContentKey> {
        return ContentKey::of(self.md5, self.version);
    }

    #[must_use = "the kind tells how to show the item"]
    pub fn kind(&self) -> NodeKind {
        return NodeKind::from_mime(&self.mime_type);
    }
}

/// Content of the link file exposing a Google Docs item.
#[must_use = "the caller writes this content in the link file"]
pub fn google_doc_content(file_id: &FileId) -> Vec<u8> {
    return format!("{{\"url\": \"https://drive.google.com/open?id={file_id}\", \"doc_id\": \"{file_id}\"}}\n")
        .into_bytes();
}

/// Extension of the link file exposing a Google Docs item.
#[must_use = "the caller adds this extension to the name"]
pub fn google_doc_extension(mime_type: &MimeType) -> &'static str {
    match mime_type.google_kind() {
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
