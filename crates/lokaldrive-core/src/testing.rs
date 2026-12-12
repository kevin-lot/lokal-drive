//! In-memory Drive for tests (enabled by the `testing` feature).

// The trait is async; the fake answers immediately.

use std::collections::BTreeMap;
use std::fs;
use std::future;
use std::num::ParseIntError;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use md5::{Digest as _, Md5};
use tokio::sync::Semaphore;

use crate::api::{
    self, ChangesPage, FOLDER_MIME, Quota, RemoteChange, RemoteDrive, RemoteError, RemoteItem, Sink,
};
use crate::connectivity::Connectivity;

pub const ROOT_ID: &str = "root-id";

/// A scriptable Drive. Every mutation is appended to its change log.
pub struct FakeDrive {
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
    pub fn add_folder(&self, name: &str, parent: &str) -> String {
        return self.insert(None, FOLDER_MIME, name, parent);
    }

    /// Non-trashed children of a folder, by name.
    pub fn children(&self, parent: &str) -> Vec<RemoteItem> {
        let mut children: Vec<_> = self
            .state()
            .items
            .values()
            .filter(|i| return !i.trashed && i.parents.first().map(String::as_str) == Some(parent))
            .cloned()
            .collect();
        children.sort_by(|left, right| {
            return left
                .name
                .cmp(&right.name)
                .then_with(|| return left.id.cmp(&right.id));
        });
        return children;
    }

    pub fn content(&self, id: &str) -> Option<Vec<u8>> {
        return self.state().contents.get(id).cloned();
    }

    pub fn create_file(&self, content: &[u8], name: &str, parent: &str) -> String {
        return self.insert(Some(content), "application/octet-stream", name, parent);
    }

    pub fn create_google_doc(&self, name: &str, parent: &str) -> String {
        return self.insert(None, "application/vnd.google-apps.document", name, parent);
    }

    pub fn create_shortcut(&self, name: &str, parent: &str, target: &str) -> String {
        let id = self.insert(None, api::SHORTCUT_MIME, name, parent);
        self.modify(|i| i.shortcut_target = Some(target.to_owned()), &id);
        return id;
    }

    pub fn delete(&self, id: &str) {
        let mut state = self.state();
        state.items.remove(id);
        state.contents.remove(id);
        state.log.push(RemoteChange::Removed {
            file_id: id.to_owned(),
        });
    }

    /// Makes downloads fail (simulates network errors).
    pub fn fail_downloads(&self, fail: bool) {
        self.state().failing_downloads = fail;
        if !fail {
            self.connectivity.set_online();
        }
    }

    /// Makes uploads and metadata writes fail (simulates network errors).
    pub fn fail_uploads(&self, fail: bool) {
        self.state().failing_uploads = fail;
        if !fail {
            self.connectivity.set_online();
        }
    }

    /// From now on, `list_all` returns the items of this moment.
    /// It acts as a listing that is still running while the drive changes.
    pub fn freeze_listing(&self) {
        let mut state = self.state();
        let listing = state
            .items
            .values()
            .filter(|i| return !i.trashed)
            .cloned()
            .collect();
        state.frozen_listing = Some(listing);
    }

    /// Current metadata of an item, in the trash or not.
    pub fn item(&self, id: &str) -> Option<RemoteItem> {
        return self.state().items.get(id).cloned();
    }

    pub fn move_to(&self, id: &str, parent: &str) {
        self.modify(|i| i.parents = vec![parent.to_owned()], id);
    }

    pub fn put_in_trash(&self, id: &str) {
        self.modify(|i| i.trashed = true, id);
    }

    pub fn rename(&self, id: &str, name: &str) {
        self.modify(|i| name.clone_into(&mut i.name), id);
    }

    pub fn untrash(&self, id: &str) {
        self.modify(|i| i.trashed = false, id);
    }

    pub fn update_content(&self, content: &[u8], id: &str) {
        self.state()
            .contents
            .insert(id.to_owned(), content.to_vec());
        self.modify(
            |i| {
                i.size = byte_count(content);
                i.md5 = Some(md5_hex(content));
            },
            id,
        );
    }

    /// A drive whose downloads come in chunks of `chunk_size` bytes, each after a permit of `gate`.
    #[must_use]
    pub fn with_gate(gate: Arc<Semaphore>, chunk_size: usize) -> Self {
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

    fn answer_create_folder(&self, name: &str, parent_id: &str) -> Result<RemoteItem, RemoteError> {
        match self.check_writable(format!("mkdir:{name}")) {
            Err(error) => return Err(error),
            Ok(()) => {}
        }
        let id = self.add_folder(name, parent_id);
        return self.known(&id);
    }

    fn answer_trash(&self, file_id: &str) -> Result<(), RemoteError> {
        match self.check_writable(format!("trash:{file_id}")) {
            Err(error) => return Err(error),
            Ok(()) => {}
        }
        if self.item(file_id).is_some() {
            self.put_in_trash(file_id);
        }
        return Ok(());
    }

    fn answer_update_metadata(
        &self,
        file_id: &str,
        move_from_to: Option<(&str, &str)>,
        name: &str,
    ) -> Result<RemoteItem, RemoteError> {
        match self.check_writable(format!("meta:{file_id}:{name}")) {
            Err(error) => return Err(error),
            Ok(()) => {}
        }
        if self.item(file_id).is_none() {
            return Err(RemoteError::permanent("File not found"));
        }
        self.modify(
            |i| {
                name.clone_into(&mut i.name);
                match move_from_to {
                    None => {}
                    Some((_, to)) => {
                        i.parents = vec![to.to_owned()];
                    }
                }
            },
            file_id,
        );
        return self.known(file_id);
    }

    fn answer_upload_content(
        &self,
        file_id: &str,
        source: &Path,
    ) -> Result<RemoteItem, RemoteError> {
        match self.check_writable(format!("update:{file_id}")) {
            Err(error) => return Err(error),
            Ok(()) => {}
        }
        let data = match fs::read(source)
            .map_err(|error| return RemoteError::permanent(error.to_string()))
        {
            Err(error) => return Err(error),
            Ok(data) => data,
        };
        if self.item(file_id).is_none() {
            return Err(RemoteError::permanent("File not found"));
        }
        self.update_content(&data, file_id);
        return self.known(file_id);
    }

    fn answer_upload_new(
        &self,
        name: &str,
        parent_id: &str,
        source: &Path,
    ) -> Result<RemoteItem, RemoteError> {
        match self.check_writable(format!("create:{name}")) {
            Err(error) => return Err(error),
            Ok(()) => {}
        }
        let data = match fs::read(source)
            .map_err(|error| return RemoteError::permanent(error.to_string()))
        {
            Err(error) => return Err(error),
            Ok(data) => data,
        };
        let id = self.create_file(&data, name, parent_id);
        return self.known(&id);
    }

    fn changes_since(&self, page_token: &str) -> Result<ChangesPage, RemoteError> {
        let start: usize = match page_token.parse().map_err(|error: ParseIntError| {
            return RemoteError::permanent(format!("bad page token: {error}"));
        }) {
            Err(error) => return Err(error),
            Ok(start) => start,
        };
        let state = self.state();
        let end = start.saturating_add(self.page_size).min(state.log.len());
        let changes = state
            .log
            .get(start.min(end)..end)
            .unwrap_or_default()
            .to_vec();
        let last = end == state.log.len();
        drop(state);
        if !last {
            return Ok(ChangesPage {
                changes,
                new_start_page_token: None,
                next_page_token: Some(end.to_string()),
            });
        }
        return Ok(ChangesPage {
            changes,
            new_start_page_token: Some(end.to_string()),
            next_page_token: None,
        });
    }

    fn check_writable(&self, op: String) -> Result<(), RemoteError> {
        let mut state = self.state();
        if state.failing_uploads {
            return Err(self.network_error());
        }
        state.writes.push(op);
        drop(state);
        return Ok(());
    }

    fn insert(&self, content: Option<&[u8]>, mime: &str, name: &str, parent: &str) -> String {
        let mut state = self.state();
        let seq = state.next_seq();
        let id = format!("id{seq}");
        let mut new = item(&id, mime, name, parent, seq);
        match content {
            None => {}
            Some(data) => {
                new.size = byte_count(data);
                new.md5 = Some(md5_hex(data));
                state.contents.insert(id.clone(), data.to_vec());
            }
        }
        state.items.insert(id.clone(), new);
        state.record(&id);
        drop(state);
        return id;
    }

    /// The item `id`, for the answer to a request.
    fn known(&self, id: &str) -> Result<RemoteItem, RemoteError> {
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
                .filter(|i| return !i.trashed)
                .cloned()
                .collect();
        });
        drop(state);
        return listing;
    }

    fn modify<F>(&self, change: F, id: &str)
    where
        F: FnOnce(&mut RemoteItem),
    {
        let mut state = self.state();
        // A missing item is a bug of the test.
        assert!(state.items.contains_key(id), "unknown fake item {id}");
        let seq = state.next_seq();
        match state.items.get_mut(id) {
            None => {}
            Some(entry) => {
                change(entry);
                entry.modified = time_of(seq);
                entry.version = Some(entry.version.unwrap_or(0).saturating_add(1));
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

    fn range(&self, file_id: &str, len: u64, offset: u64) -> Result<Vec<u8>, RemoteError> {
        if self.state().failing_downloads {
            return Err(self.network_error());
        }
        let data = match self
            .content(file_id)
            .ok_or_else(|| return RemoteError::permanent("no such file"))
        {
            Err(error) => return Err(error),
            Ok(data) => data,
        };
        let start = usize::try_from(offset)
            .unwrap_or(usize::MAX)
            .min(data.len());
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
}

impl Default for FakeDrive {
    fn default() -> Self {
        return Self {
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
        page_token: &str,
    ) -> impl Future<Output = Result<ChangesPage, RemoteError>> + Send {
        return future::ready(self.changes_since(page_token));
    }

    fn connectivity(&self) -> &Connectivity {
        return &self.connectivity;
    }

    fn create_folder(
        &self,
        name: &str,
        parent_id: &str,
    ) -> impl Future<Output = Result<RemoteItem, RemoteError>> + Send {
        return future::ready(self.answer_create_folder(name, parent_id));
    }

    async fn download(&self, file_id: &str, sink: Sink<'_>) -> Result<(), RemoteError> {
        let data = {
            let state = self.state();
            if state.failing_downloads {
                return Err(self.network_error());
            }
            match state
                .contents
                .get(file_id)
                .cloned()
                .ok_or_else(|| return RemoteError::permanent("no such file"))
            {
                Err(error) => return Err(error),
                Ok(value) => value,
            }
        };
        for chunk in data.chunks(self.chunk_size.max(1)) {
            match &self.chunk_gate {
                None => {}
                Some(gate) => {
                    let permit = match gate
                        .acquire()
                        .await
                        .map_err(|error| return RemoteError::transient(error.to_string()))
                    {
                        Err(error) => return Err(error),
                        Ok(permit) => permit,
                    };
                    permit.forget();
                }
            }
            match sink(chunk).map_err(|error| return RemoteError::permanent(error.to_string())) {
                Err(error) => return Err(error),
                Ok(()) => {}
            }
        }
        return Ok(());
    }

    fn get_item(
        &self,
        file_id: &str,
    ) -> impl Future<Output = Result<Option<RemoteItem>, RemoteError>> + Send {
        return future::ready(Ok(self.item(file_id)));
    }

    fn list_all(&self) -> impl Future<Output = Result<Vec<RemoteItem>, RemoteError>> + Send {
        return future::ready(Ok(self.listing()));
    }

    fn quota(&self) -> impl Future<Output = Result<Quota, RemoteError>> + Send {
        return future::ready(Ok(self.used_quota()));
    }

    fn read_range(
        &self,
        file_id: &str,
        len: u64,
        offset: u64,
    ) -> impl Future<Output = Result<Vec<u8>, RemoteError>> + Send {
        return future::ready(self.range(file_id, len, offset));
    }

    fn root_id(&self) -> impl Future<Output = Result<String, RemoteError>> + Send {
        return future::ready(Ok(ROOT_ID.to_owned()));
    }

    fn start_page_token(&self) -> impl Future<Output = Result<String, RemoteError>> + Send {
        return future::ready(Ok(self.state().log.len().to_string()));
    }

    fn trash(&self, file_id: &str) -> impl Future<Output = Result<(), RemoteError>> + Send {
        return future::ready(self.answer_trash(file_id));
    }

    fn update_metadata(
        &self,
        file_id: &str,
        move_from_to: Option<(&str, &str)>,
        name: &str,
    ) -> impl Future<Output = Result<RemoteItem, RemoteError>> + Send {
        return future::ready(self.answer_update_metadata(file_id, move_from_to, name));
    }

    fn upload_content(
        &self,
        file_id: &str,
        source: &Path,
    ) -> impl Future<Output = Result<RemoteItem, RemoteError>> + Send {
        return future::ready(self.answer_upload_content(file_id, source));
    }

    fn upload_new(
        &self,
        name: &str,
        parent_id: &str,
        source: &Path,
    ) -> impl Future<Output = Result<RemoteItem, RemoteError>> + Send {
        return future::ready(self.answer_upload_new(name, parent_id, source));
    }
}

#[derive(Default)]
struct State {
    contents: BTreeMap<String, Vec<u8>>,
    failing_downloads: bool,
    failing_uploads: bool,
    /// The listing that `list_all` returns, when frozen.
    frozen_listing: Option<Vec<RemoteItem>>,
    items: BTreeMap<String, RemoteItem>,
    log: Vec<RemoteChange>,
    seq: u64,
    /// Write operations received, for assertions (`"create:name"`, `"update:id"`…).
    writes: Vec<String>,
}

impl State {
    const fn next_seq(&mut self) -> u64 {
        self.seq = self.seq.saturating_add(1);
        return self.seq;
    }

    fn record(&mut self, id: &str) {
        self.log
            .extend(self.items.get(id).cloned().map(RemoteChange::Changed));
    }
}

/// Builds a remote item with deterministic timestamps derived from `seq`.
#[must_use]
pub fn item(id: &str, mime_type: &str, name: &str, parent: &str, seq: u64) -> RemoteItem {
    return RemoteItem {
        created: time_of(seq),
        id: id.to_owned(),
        md5: None,
        mime_type: mime_type.to_owned(),
        modified: time_of(seq),
        name: name.to_owned(),
        parents: vec![parent.to_owned()],
        shortcut_target: None,
        size: None,
        trashed: false,
        version: Some(1),
    };
}

#[must_use]
pub fn md5_hex(data: &[u8]) -> String {
    return crate::hex(&Md5::digest(data));
}

fn byte_count(data: &[u8]) -> Option<u64> {
    return u64::try_from(data.len()).ok();
}

/// The time of the change number `seq`.
fn time_of(seq: u64) -> SystemTime {
    return UNIX_EPOCH
        .checked_add(Duration::from_secs(seq))
        .unwrap_or(UNIX_EPOCH);
}
