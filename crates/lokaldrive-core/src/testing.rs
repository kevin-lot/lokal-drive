//! In-memory Drive for tests (enabled by the `testing` feature).

// The trait is async; the fake answers immediately.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fs;
use std::future;
use std::num::ParseIntError;
use std::path::Path;
use std::process;
use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::PoisonError;
use std::time::Duration;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use lokaldrive_exit::OrError as _;
use md5::Digest as _;
use md5::Md5;
use tokio::sync::Semaphore;

use crate::api::ChangesPage;
use crate::api::FolderMove;
use crate::api::Quota;
use crate::api::RemoteCause;
use crate::api::RemoteChange;
use crate::api::RemoteDrive;
use crate::api::RemoteError;
use crate::api::RemoteItem;
use crate::api::Sink;
use crate::connectivity::Connectivity;
use crate::naming::LocalName;
use crate::values::DriveName;
use crate::values::DriveVersion;
use crate::values::FileId;
use crate::values::InvalidValue;
use crate::values::Md5Sum;
use crate::values::MimeType;
use crate::values::PageToken;

/// The text of [`ROOT_ID`].
pub const ROOT: &str = "root-id";
pub static ROOT_ID: LazyLock<FileId> = LazyLock::new(|| return file_id(ROOT));

/// What a test does at a precise moment.
type Action = Box<dyn FnOnce() + Send>;

/// A scriptable Drive. Every mutation is appended to its change log.
pub struct FakeDrive {
    /// Runs between the next upload and its answer.
    before_answer: Mutex<Option<Action>>,
    /// When set, each download chunk waits for one permit.
    chunk_gate: Option<Arc<Semaphore>>,
    /// Bytes per download chunk.
    chunk_size: usize,
    /// Offline after a simulated network error, online again when the errors stop.
    connectivity: Connectivity,
    /// Changes returned per page, to exercise pagination.
    page_size: usize,
    state: Mutex<State>,
}

impl FakeDrive {
    pub fn add_folder(
        &self,
        name: &str,
        parent: &FileId,
    ) -> FileId {
        return self.insert(None, &MimeType::FOLDER, name, parent);
    }

    /// Runs `action` between the next upload and its answer: Drive has the content, and the
    /// uploader does not know it yet.
    pub fn before_next_answer<F>(
        &self,
        action: F,
    ) where
        F: FnOnce() + Send + 'static,
    {
        *self.before_answer.lock().unwrap_or_else(PoisonError::into_inner) = Some(Box::new(action));
    }

    /// Non-trashed children of a folder, by name.
    pub fn children(
        &self,
        parent: &FileId,
    ) -> Vec<RemoteItem> {
        let mut children: Vec<_> = self
            .state()
            .items
            .values()
            .filter(|i| return !i.trashed && i.parents.first() == Some(parent))
            .cloned()
            .collect();
        children.sort_by(|left, right| {
            return left.name.cmp(&right.name).then_with(|| return left.id.cmp(&right.id));
        });
        return children;
    }

    pub fn content(
        &self,
        id: &FileId,
    ) -> Option<Vec<u8>> {
        return self.state().contents.get(id).cloned();
    }

    pub fn create_file(
        &self,
        content: &[u8],
        name: &str,
        parent: &FileId,
    ) -> FileId {
        return self.insert(
            Some(content),
            &MimeType::BINARY,
            name,
            parent,
        );
    }

    pub fn create_google_doc(
        &self,
        name: &str,
        parent: &FileId,
    ) -> FileId {
        let mime = MimeType::new("application/vnd.google-apps.document");
        return self.insert(None, &mime, name, parent);
    }

    pub fn create_shortcut(
        &self,
        name: &str,
        parent: &FileId,
        target: &FileId,
    ) -> FileId {
        let id = self.insert(None, &MimeType::SHORTCUT, name, parent);
        self.modify(
            |i| i.shortcut_target = Some(target.to_owned()),
            &id,
        );
        return id;
    }

    pub fn delete(
        &self,
        id: &FileId,
    ) {
        let mut state = self.state();
        state.items.remove(id);
        state.contents.remove(id);
        state.log.push(RemoteChange::Removed { file_id: id.to_owned() });
    }

    /// Makes downloads fail (simulates network errors).
    pub fn fail_downloads(
        &self,
        fail: bool,
    ) {
        self.state().failing_downloads = fail;
        if !fail {
            self.connectivity.set_online();
        }
    }

    /// Makes uploads and metadata writes fail (simulates network errors).
    pub fn fail_uploads(
        &self,
        fail: bool,
    ) {
        self.state().failing_uploads = fail;
        if !fail {
            self.connectivity.set_online();
        }
    }

    /// From now on, `list_all` returns the items of this moment.
    /// It acts as a listing that is still running while the drive changes.
    pub fn freeze_listing(&self) {
        let mut state = self.state();
        let listing = state.items.values().filter(|i| return !i.trashed).cloned().collect();
        state.frozen_listing = Some(listing);
    }

    /// Current metadata of an item, in the trash or not.
    pub fn item(
        &self,
        id: &FileId,
    ) -> Option<RemoteItem> {
        return self.state().items.get(id).cloned();
    }

    /// Makes the answers to the creations and the uploads fail: Drive does the work, and the
    /// network fails after it.
    pub fn lose_answers(
        &self,
        lose: bool,
    ) {
        self.state().losing_answers = lose;
        if !lose {
            self.connectivity.set_online();
        }
    }

    /// Ends [`Self::make_unmovable`].
    pub fn make_movable(
        &self,
        id: &FileId,
    ) {
        self.state().unmovable.remove(id);
    }

    /// From now on, Drive refuses a new name or a new folder for `id`.
    pub fn make_unmovable(
        &self,
        id: &FileId,
    ) {
        self.state().unmovable.insert(id.clone());
    }

    /// From now on, Drive answers `id` with a value that is not correct.
    pub fn make_unreadable(
        &self,
        id: &FileId,
    ) {
        self.state().unreadable.insert(id.clone());
    }

    pub fn move_to(
        &self,
        id: &FileId,
        parent: &FileId,
    ) {
        self.modify(
            |i| i.parents = vec![parent.to_owned()],
            id,
        );
    }

    pub fn put_in_trash(
        &self,
        id: &FileId,
    ) {
        self.modify(|i| i.trashed = true, id);
    }

    /// From now on, Drive answers `error` to the write operations that start with `write` (see
    /// [`Self::writes`]). `None` ends it.
    pub fn refuse(
        &self,
        error: Option<RemoteError>,
        write: &str,
    ) {
        let mut state = self.state();
        state.refusals.remove(write);
        state
            .refusals
            .extend(error.map(|answer| return (write.to_owned(), answer)));
    }

    pub fn rename(
        &self,
        id: &FileId,
        name: &str,
    ) {
        self.modify(|i| i.name = DriveName::new(name), id);
    }

    pub fn untrash(
        &self,
        id: &FileId,
    ) {
        self.modify(|i| i.trashed = false, id);
    }

    pub fn update_content(
        &self,
        content: &[u8],
        id: &FileId,
    ) {
        self.state().contents.insert(id.to_owned(), content.to_vec());
        self.modify(
            |i| {
                i.size = byte_count(content);
                i.md5 = Some(md5_sum(content));
            },
            id,
        );
    }

    /// A drive whose downloads come in chunks of `chunk_size` bytes, each after a permit of `gate`.
    #[must_use = "the test needs the drive that it builds"]
    pub fn with_gate(
        gate: Arc<Semaphore>,
        chunk_size: usize,
    ) -> Self {
        return Self {
            chunk_gate: Some(gate),
            chunk_size,
            ..Self::default()
        };
    }

    /// Write operations received so far.
    pub fn writes(&self) -> Vec<String> {
        return self.state().writes.clone();
    }

    fn answer_create_folder(
        &self,
        file_id: &FileId,
        name: &DriveName,
        parent_id: &FileId,
    ) -> Result<RemoteItem, RemoteError> {
        self.check_writable(format!("mkdir:{name}")).or_error()?;
        self.check_free(file_id).or_error()?;
        self.insert_as(
            None,
            file_id,
            &MimeType::FOLDER,
            name.as_str(),
            parent_id,
        );
        return self.written(file_id);
    }

    fn answer_trash(
        &self,
        file_id: &FileId,
    ) -> Result<Option<DriveVersion>, RemoteError> {
        self.check_writable(format!("trash:{file_id}")).or_error()?;
        if self.item(file_id).is_some() {
            self.put_in_trash(file_id);
        }
        return Ok(self.item(file_id).and_then(|item| return item.version));
    }

    fn answer_update_metadata(
        &self,
        file_id: &FileId,
        moving: Option<FolderMove<'_>>,
        name: &DriveName,
    ) -> Result<RemoteItem, RemoteError> {
        if self.state().unmovable.contains(file_id) {
            return Err(RemoteError::refused(
                RemoteCause::AccessDenied,
                "insufficient permissions",
            ));
        }
        self.check_writable(format!("meta:{file_id}:{name}")).or_error()?;
        if self.item(file_id).is_none() {
            return Err(RemoteError::permanent("File not found"));
        }
        self.modify(
            |i| {
                i.name = name.clone();
                match moving {
                    None => {}
                    Some(folders) => {
                        i.parents = vec![folders.to.to_owned()];
                    }
                }
            },
            file_id,
        );
        return self.known(file_id);
    }

    fn answer_upload_content(
        &self,
        file_id: &FileId,
        source: &Path,
    ) -> Result<RemoteItem, RemoteError> {
        self.check_writable(format!("update:{file_id}")).or_error()?;
        let data = fs::read(source)
            .map_err(|error| return RemoteError::permanent(error.to_string()))
            .or_error()?;
        if self.item(file_id).is_none() {
            return Err(RemoteError::permanent("File not found"));
        }
        self.update_content(&data, file_id);
        return self.answered(file_id);
    }

    fn answer_upload_new(
        &self,
        file_id: &FileId,
        name: &DriveName,
        parent_id: &FileId,
        source: &Path,
    ) -> Result<RemoteItem, RemoteError> {
        self.check_writable(format!("create:{name}")).or_error()?;
        let data = fs::read(source)
            .map_err(|error| return RemoteError::permanent(error.to_string()))
            .or_error()?;
        self.check_free(file_id).or_error()?;
        let mime = MimeType::BINARY;
        self.insert_as(
            Some(&data),
            file_id,
            &mime,
            name.as_str(),
            parent_id,
        );
        return self.answered(file_id);
    }

    /// [`Self::written`], after the action of the test: the answer is older than it.
    fn answered(
        &self,
        file_id: &FileId,
    ) -> Result<RemoteItem, RemoteError> {
        let answer = self.written(file_id);
        let action = self.before_answer.lock().unwrap_or_else(PoisonError::into_inner).take();
        match action {
            None => {}
            Some(act) => act(),
        }
        return answer;
    }

    fn changes_since(
        &self,
        page_token: &PageToken,
    ) -> Result<ChangesPage, RemoteError> {
        let start: usize = page_token
            .as_str()
            .parse()
            .map_err(|error: ParseIntError| {
                return RemoteError::permanent(format!("bad page token: {error}"));
            })
            .or_error()?;
        let state = self.state();
        let end = start.saturating_add(self.page_size).min(state.log.len());
        let changes = state.log.get(start.min(end)..end).unwrap_or_default().to_vec();
        let last = end == state.log.len();
        drop(state);
        if last {
            return Ok(ChangesPage {
                changes,
                new_start_page_token: Some(PageToken::at(end)),
                next_page_token: None,
            });
        }
        return Ok(ChangesPage {
            changes,
            new_start_page_token: None,
            next_page_token: Some(PageToken::at(end)),
        });
    }

    fn check_free(
        &self,
        file_id: &FileId,
    ) -> Result<(), RemoteError> {
        if self.item(file_id).is_none() {
            return Ok(());
        }
        return Err(RemoteError {
            cause: RemoteCause::AlreadyExists,
            ..RemoteError::permanent("A file already exists with the provided ID.")
        });
    }

    fn check_writable(
        &self,
        op: String,
    ) -> Result<(), RemoteError> {
        let mut state = self.state();
        if state.failing_uploads {
            return Err(self.network_error());
        }
        let refusal = state
            .refusals
            .iter()
            .find(|(write, _)| return op.starts_with(*write))
            .map(|(_, error)| return error.clone());
        state.writes.push(op);
        drop(state);
        return refusal.map_or(Ok(()), Err);
    }

    fn insert(
        &self,
        content: Option<&[u8]>,
        mime: &MimeType,
        name: &str,
        parent: &FileId,
    ) -> FileId {
        let id = self.next_id();
        self.insert_as(content, &id, mime, name, parent);
        return id;
    }

    fn insert_as(
        &self,
        content: Option<&[u8]>,
        id: &FileId,
        mime: &MimeType,
        name: &str,
        parent: &FileId,
    ) {
        let mut state = self.state();
        let seq = state.next_seq();
        let mut new = item(
            id.as_str(),
            mime.as_str(),
            name,
            parent.as_str(),
            seq,
        );
        match content {
            None => {}
            Some(data) => {
                new.size = byte_count(data);
                new.md5 = Some(md5_sum(data));
                state.contents.insert(id.to_owned(), data.to_vec());
            }
        }
        state.items.insert(id.to_owned(), new);
        state.record(id);
        drop(state);
    }

    /// The item `id`, for the answer to a request.
    fn known(
        &self,
        id: &FileId,
    ) -> Result<RemoteItem, RemoteError> {
        return self
            .item(id)
            .ok_or_else(|| return RemoteError::permanent("File not found"));
    }

    fn listing(&self) -> Vec<RemoteItem> {
        let state = self.state();
        let listing = state.frozen_listing.clone().unwrap_or_else(|| {
            return state
                .items
                .values()
                .filter(|i| return !i.trashed && !state.unreadable.contains(&i.id))
                .cloned()
                .collect();
        });
        drop(state);
        return listing;
    }

    fn modify<F>(
        &self,
        change: F,
        id: &FileId,
    ) where
        F: FnOnce(&mut RemoteItem),
    {
        let mut state = self.state();
        // A missing item is a bug of the test.
        assert!(
            state.items.contains_key(id),
            "unknown fake item {id}"
        );
        let seq = state.next_seq();
        match state.items.get_mut(id) {
            None => {}
            Some(entry) => {
                change(entry);
                entry.modified = time_of(seq);
                entry.version = entry
                    .version
                    .map(|old| return DriveVersion::new(old.get().saturating_add(1)));
            }
        }
        state.record(id);
        drop(state);
    }

    /// A simulated network error: Drive cannot be reached.
    fn network_error(&self) -> RemoteError {
        self.connectivity.set_offline();
        return RemoteError::no_answer("network unreachable");
    }

    fn next_id(&self) -> FileId {
        let seq = self.state().next_seq();
        return file_id(&format!("id{seq}"));
    }

    fn range(
        &self,
        file_id: &FileId,
        len: u64,
        offset: u64,
    ) -> Result<Vec<u8>, RemoteError> {
        if self.state().failing_downloads {
            return Err(self.network_error());
        }
        let data = self
            .content(file_id)
            .ok_or_else(|| return RemoteError::permanent("no such file"))
            .or_error()?;
        let start = usize::try_from(offset).unwrap_or(usize::MAX).min(data.len());
        let end = start
            .saturating_add(usize::try_from(len).unwrap_or(usize::MAX))
            .min(data.len());
        return Ok(data.get(start..end).unwrap_or_default().to_vec());
    }

    fn state(&self) -> MutexGuard<'_, State> {
        return self.state.lock().unwrap_or_else(PoisonError::into_inner);
    }

    fn used_quota(&self) -> Quota {
        let used = self
            .state()
            .contents
            .values()
            .filter_map(|content| return byte_count(content))
            .sum();
        return Quota {
            limit: Some(15 << 30),
            used,
        };
    }

    /// The answer to a request that changed `file_id`.
    fn written(
        &self,
        file_id: &FileId,
    ) -> Result<RemoteItem, RemoteError> {
        if self.state().losing_answers {
            return Err(self.network_error());
        }
        return self.known(file_id);
    }
}

impl Default for FakeDrive {
    fn default() -> Self {
        return Self {
            before_answer: Mutex::default(),
            chunk_gate: None,
            chunk_size: 4,
            connectivity: Connectivity::default(),
            page_size: 2,
            state: Mutex::default(),
        };
    }
}

impl RemoteDrive for FakeDrive {
    fn changes(
        &self,
        page_token: &PageToken,
    ) -> impl Future<Output = Result<ChangesPage, RemoteError>> + Send {
        return future::ready(self.changes_since(page_token));
    }

    fn connectivity(&self) -> &Connectivity {
        return &self.connectivity;
    }

    fn create_folder(
        &self,
        file_id: &FileId,
        name: &DriveName,
        parent_id: &FileId,
    ) -> impl Future<Output = Result<RemoteItem, RemoteError>> + Send {
        return future::ready(self.answer_create_folder(file_id, name, parent_id));
    }

    async fn download(
        &self,
        file_id: &FileId,
        sink: Sink<'_>,
    ) -> Result<(), RemoteError> {
        let data = {
            let state = self.state();
            if state.failing_downloads {
                return Err(self.network_error());
            }
            state
                .contents
                .get(file_id)
                .cloned()
                .ok_or_else(|| return RemoteError::permanent("no such file"))
                .or_error()?
        };
        for chunk in data.chunks(self.chunk_size.max(1)) {
            match &self.chunk_gate {
                None => {}
                Some(gate) => {
                    let permit = gate
                        .acquire()
                        .await
                        .map_err(|error| return RemoteError::transient(error.to_string()))
                        .or_error()?;
                    permit.forget();
                }
            }
            sink(chunk)
                .map_err(|error| return RemoteError::permanent(error.to_string()))
                .or_error()?;
        }
        return Ok(());
    }

    fn get_item(
        &self,
        file_id: &FileId,
    ) -> impl Future<Output = Result<Option<RemoteItem>, RemoteError>> + Send {
        if self.state().unreadable.contains(file_id) {
            return future::ready(Err(InvalidValue {
                kind: "md5",
                text: "abc".to_owned(),
            }
            .into()));
        }
        return future::ready(Ok(self.item(file_id)));
    }

    fn list_all(&self) -> impl Future<Output = Result<Vec<RemoteItem>, RemoteError>> + Send {
        return future::ready(Ok(self.listing()));
    }

    fn new_id(&self) -> impl Future<Output = Result<FileId, RemoteError>> + Send {
        return future::ready(Ok(self.next_id()));
    }

    fn quota(&self) -> impl Future<Output = Result<Quota, RemoteError>> + Send {
        return future::ready(Ok(self.used_quota()));
    }

    fn read_range(
        &self,
        file_id: &FileId,
        len: u64,
        offset: u64,
    ) -> impl Future<Output = Result<Vec<u8>, RemoteError>> + Send {
        return future::ready(self.range(file_id, len, offset));
    }

    fn root_id(&self) -> impl Future<Output = Result<FileId, RemoteError>> + Send {
        return future::ready(Ok(ROOT_ID.clone()));
    }

    fn start_page_token(&self) -> impl Future<Output = Result<PageToken, RemoteError>> + Send {
        return future::ready(Ok(PageToken::at(
            self.state().log.len(),
        )));
    }

    fn trash(
        &self,
        file_id: &FileId,
    ) -> impl Future<Output = Result<Option<DriveVersion>, RemoteError>> + Send {
        return future::ready(self.answer_trash(file_id));
    }

    fn update_metadata(
        &self,
        file_id: &FileId,
        moving: Option<FolderMove<'_>>,
        name: &DriveName,
    ) -> impl Future<Output = Result<RemoteItem, RemoteError>> + Send {
        return future::ready(self.answer_update_metadata(file_id, moving, name));
    }

    fn upload_content(
        &self,
        file_id: &FileId,
        source: &Path,
    ) -> impl Future<Output = Result<RemoteItem, RemoteError>> + Send {
        return future::ready(self.answer_upload_content(file_id, source));
    }

    fn upload_new(
        &self,
        file_id: &FileId,
        name: &DriveName,
        parent_id: &FileId,
        source: &Path,
    ) -> impl Future<Output = Result<RemoteItem, RemoteError>> + Send {
        return future::ready(self.answer_upload_new(file_id, name, parent_id, source));
    }
}

#[derive(Default)]
struct State {
    contents: BTreeMap<FileId, Vec<u8>>,
    failing_downloads: bool,
    failing_uploads: bool,
    /// The listing that `list_all` returns, when frozen.
    frozen_listing: Option<Vec<RemoteItem>>,
    items: BTreeMap<FileId, RemoteItem>,
    log: Vec<RemoteChange>,
    losing_answers: bool,
    /// The answers to the write operations that start with a text.
    refusals: BTreeMap<String, RemoteError>,
    seq: u64,
    /// The items whose name and folder Drive does not change.
    unmovable: BTreeSet<FileId>,
    unreadable: BTreeSet<FileId>,
    /// Write operations received, for assertions (`"create:name"`, `"update:id"`…).
    writes: Vec<String>,
}

impl State {
    const fn next_seq(&mut self) -> u64 {
        self.seq = self.seq.saturating_add(1);
        return self.seq;
    }

    fn record(
        &mut self,
        id: &FileId,
    ) {
        self.log.extend(self.items.get(id).cloned().map(RemoteChange::Changed));
    }
}

/// The ID `text`.
///
/// # Panics
/// When `text` is not an ID: it is a bug of the test.
#[must_use = "the test needs the ID that it builds"]
pub fn file_id(text: &str) -> FileId {
    let id = FileId::new(text);
    assert_eq!(
        id.as_ref().err(),
        None,
        "bad ID in a test"
    );
    // Never reached: the assertion stops the test.
    return id.unwrap_or_else(|_| process::abort());
}

/// Builds a remote item with deterministic timestamps derived from `seq`.
#[must_use = "the test needs the item that it builds"]
pub fn item(
    id_text: &str,
    mime_type: &str,
    name: &str,
    parent: &str,
    seq: u64,
) -> RemoteItem {
    return RemoteItem {
        created: time_of(seq),
        id: file_id(id_text),
        md5: None,
        mime_type: MimeType::new(mime_type),
        modified: time_of(seq),
        name: DriveName::new(name),
        parents: vec![file_id(parent)],
        shortcut_target: None,
        size: None,
        trashed: false,
        version: Some(DriveVersion::new(1)),
    };
}

/// The components of a path, for `Store::resolve`.
#[must_use = "the test needs the names that it builds"]
pub fn local_names(texts: &[&str]) -> Vec<LocalName> {
    return texts.iter().map(|text| return LocalName::new(*text)).collect();
}

#[must_use = "the test needs the sum that it calculates"]
pub fn md5_sum(data: &[u8]) -> Md5Sum {
    return Md5Sum::from_bytes(Md5::digest(data).into());
}

fn byte_count(data: &[u8]) -> Option<u64> {
    return u64::try_from(data.len()).ok();
}

/// The time of the change number `seq`.
fn time_of(seq: u64) -> SystemTime {
    return UNIX_EPOCH.checked_add(Duration::from_secs(seq)).unwrap_or(UNIX_EPOCH);
}
