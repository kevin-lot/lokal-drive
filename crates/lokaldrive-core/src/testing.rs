//! In-memory Drive for tests (enabled by the `testing` feature).

// The trait is async; the fake answers immediately. Test code: a missing item is a test bug.
#![allow(clippy::expect_used, clippy::unused_async_trait_impl)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, UNIX_EPOCH};

use md5::{Digest, Md5};

use crate::connectivity::Connectivity;
use crate::remote::{
    ChangesPage, FOLDER_MIME, Quota, RemoteChange, RemoteDrive, RemoteError, RemoteItem, Sink,
};

pub const ROOT_ID: &str = "root-id";

/// A scriptable Drive. Every mutation is appended to its change log.
pub struct FakeDrive {
    /// When set, each download chunk waits for one permit.
    pub chunk_gate: Option<Arc<tokio::sync::Semaphore>>,
    /// Bytes per download chunk.
    pub chunk_size: usize,
    /// Offline after a simulated network error, online again when the errors stop.
    connectivity: Connectivity,
    /// Changes returned per page, to exercise pagination.
    pub page_size: usize,
    state: Mutex<State>,
}

impl FakeDrive {
    /// Non-trashed children of a folder, by name.
    pub fn children(&self, parent: &str) -> Vec<RemoteItem> {
        let mut children: Vec<_> = self
            .state()
            .items
            .values()
            .filter(|i| !i.trashed && i.parents.first().map(String::as_str) == Some(parent))
            .cloned()
            .collect();
        children.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.id.cmp(&b.id)));
        children
    }

    pub fn content(&self, id: &str) -> Option<Vec<u8>> {
        self.state().contents.get(id).cloned()
    }

    pub fn create_file(&self, content: &[u8], name: &str, parent: &str) -> String {
        self.insert(Some(content), "application/octet-stream", name, parent)
    }

    pub fn create_folder(&self, name: &str, parent: &str) -> String {
        self.insert(None, FOLDER_MIME, name, parent)
    }

    pub fn create_google_doc(&self, name: &str, parent: &str) -> String {
        self.insert(None, "application/vnd.google-apps.document", name, parent)
    }

    pub fn create_shortcut(&self, name: &str, parent: &str, target: &str) -> String {
        let id = self.insert(None, crate::remote::SHORTCUT_MIME, name, parent);
        self.modify(|i| i.shortcut_target = Some(target.to_owned()), &id);
        id
    }

    pub fn delete(&self, id: &str) {
        let mut s = self.state();
        s.items.remove(id);
        s.contents.remove(id);
        s.log.push(RemoteChange::Removed {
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
            .filter(|i| !i.trashed)
            .cloned()
            .collect();
        state.frozen_listing = Some(listing);
    }

    /// Current metadata of an item, in the trash or not.
    pub fn item(&self, id: &str) -> Option<RemoteItem> {
        self.state().items.get(id).cloned()
    }

    pub fn move_to(&self, id: &str, parent: &str) {
        self.modify(|i| i.parents = vec![parent.to_owned()], id);
    }

    pub fn rename(&self, id: &str, name: &str) {
        self.modify(|i| name.clone_into(&mut i.name), id);
    }

    pub fn trash(&self, id: &str) {
        self.modify(|i| i.trashed = true, id);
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
                i.size = Some(content.len() as u64);
                i.md5 = Some(md5_hex(content));
            },
            id,
        );
    }

    /// Write operations received so far.
    pub fn writes(&self) -> Vec<String> {
        self.state().writes.clone()
    }

    fn check_writable(&self, op: String) -> Result<(), RemoteError> {
        let mut s = self.state();
        if s.failing_uploads {
            return Err(self.network_error());
        }
        s.writes.push(op);
        Ok(())
    }

    fn insert(&self, content: Option<&[u8]>, mime: &str, name: &str, parent: &str) -> String {
        let mut s = self.state();
        let seq = s.next_seq();
        let id = format!("id{seq}");
        let mut new = item(&id, mime, name, parent, seq);
        if let Some(data) = content {
            new.size = Some(data.len() as u64);
            new.md5 = Some(md5_hex(data));
            s.contents.insert(id.clone(), data.to_vec());
        }
        s.items.insert(id.clone(), new);
        s.record(&id);
        id
    }

    fn modify(&self, f: impl FnOnce(&mut RemoteItem), id: &str) {
        let mut s = self.state();
        let seq = s.next_seq();
        let entry = s.items.get_mut(id).expect("unknown fake item");
        f(entry);
        entry.modified = UNIX_EPOCH + Duration::from_secs(seq);
        entry.version = Some(entry.version.unwrap_or(0) + 1);
        s.record(id);
    }

    /// A simulated network error: Drive cannot be reached.
    fn network_error(&self) -> RemoteError {
        self.connectivity.set_offline();
        RemoteError::transient("network unreachable")
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Default for FakeDrive {
    fn default() -> Self {
        Self {
            chunk_gate: None,
            chunk_size: 4,
            connectivity: Connectivity::default(),
            page_size: 2,
            state: Mutex::default(),
        }
    }
}

impl RemoteDrive for FakeDrive {
    async fn changes(&self, page_token: &str) -> Result<ChangesPage, RemoteError> {
        let start: usize = page_token
            .parse()
            .map_err(|_| RemoteError::permanent("bad page token"))?;
        let s = self.state();
        let end = (start + self.page_size).min(s.log.len());
        let changes = s.log[start.min(end)..end].to_vec();
        if end < s.log.len() {
            return Ok(ChangesPage {
                changes,
                new_start_page_token: None,
                next_page_token: Some(end.to_string()),
            });
        }
        Ok(ChangesPage {
            changes,
            new_start_page_token: Some(end.to_string()),
            next_page_token: None,
        })
    }

    fn connectivity(&self) -> &Connectivity {
        &self.connectivity
    }

    async fn create_folder(&self, name: &str, parent_id: &str) -> Result<RemoteItem, RemoteError> {
        self.check_writable(format!("mkdir:{name}"))?;
        let id = self.create_folder(name, parent_id);
        Ok(self.item(&id).expect("just created"))
    }

    async fn download(&self, file_id: &str, sink: Sink<'_>) -> Result<(), RemoteError> {
        let data = {
            let s = self.state();
            if s.failing_downloads {
                return Err(self.network_error());
            }
            s.contents
                .get(file_id)
                .cloned()
                .ok_or_else(|| RemoteError::permanent("no such file"))?
        };
        for chunk in data.chunks(self.chunk_size.max(1)) {
            if let Some(gate) = &self.chunk_gate {
                gate.acquire()
                    .await
                    .map_err(|_| RemoteError::transient("gate closed"))?
                    .forget();
            }
            sink(chunk).map_err(|e| RemoteError::permanent(e.to_string()))?;
        }
        Ok(())
    }

    async fn get_item(&self, file_id: &str) -> Result<Option<RemoteItem>, RemoteError> {
        Ok(self.item(file_id))
    }

    async fn list_all(&self) -> Result<Vec<RemoteItem>, RemoteError> {
        let state = self.state();
        if let Some(listing) = &state.frozen_listing {
            return Ok(listing.clone());
        }
        Ok(state
            .items
            .values()
            .filter(|i| !i.trashed)
            .cloned()
            .collect())
    }

    async fn quota(&self) -> Result<Quota, RemoteError> {
        let used = self.state().contents.values().map(|c| c.len() as u64).sum();
        Ok(Quota {
            limit: Some(15 << 30),
            used,
        })
    }

    async fn read_range(
        &self,
        file_id: &str,
        len: u64,
        offset: u64,
    ) -> Result<Vec<u8>, RemoteError> {
        let s = self.state();
        if s.failing_downloads {
            return Err(self.network_error());
        }
        let data = s
            .contents
            .get(file_id)
            .ok_or_else(|| RemoteError::permanent("no such file"))?;
        let start = usize::try_from(offset)
            .unwrap_or(usize::MAX)
            .min(data.len());
        let end = start
            .saturating_add(usize::try_from(len).unwrap_or(usize::MAX))
            .min(data.len());
        Ok(data[start..end].to_vec())
    }

    async fn root_id(&self) -> Result<String, RemoteError> {
        Ok(ROOT_ID.to_owned())
    }

    async fn start_page_token(&self) -> Result<String, RemoteError> {
        Ok(self.state().log.len().to_string())
    }

    async fn trash(&self, file_id: &str) -> Result<(), RemoteError> {
        self.check_writable(format!("trash:{file_id}"))?;
        if self.item(file_id).is_some() {
            self.trash(file_id);
        }
        Ok(())
    }

    async fn update_metadata(
        &self,
        file_id: &str,
        move_from_to: Option<(&str, &str)>,
        name: &str,
    ) -> Result<RemoteItem, RemoteError> {
        self.check_writable(format!("meta:{file_id}:{name}"))?;
        if self.item(file_id).is_none() {
            return Err(RemoteError::permanent("File not found"));
        }
        self.modify(
            |i| {
                name.clone_into(&mut i.name);
                if let Some((_, to)) = move_from_to {
                    i.parents = vec![to.to_owned()];
                }
            },
            file_id,
        );
        Ok(self.item(file_id).expect("exists"))
    }

    async fn upload_content(
        &self,
        file_id: &str,
        source: &std::path::Path,
    ) -> Result<RemoteItem, RemoteError> {
        self.check_writable(format!("update:{file_id}"))?;
        let data = std::fs::read(source).map_err(|e| RemoteError::permanent(e.to_string()))?;
        if self.item(file_id).is_none() {
            return Err(RemoteError::permanent("File not found"));
        }
        self.update_content(&data, file_id);
        Ok(self.item(file_id).expect("exists"))
    }

    async fn upload_new(
        &self,
        name: &str,
        parent_id: &str,
        source: &std::path::Path,
    ) -> Result<RemoteItem, RemoteError> {
        self.check_writable(format!("create:{name}"))?;
        let data = std::fs::read(source).map_err(|e| RemoteError::permanent(e.to_string()))?;
        let id = self.create_file(&data, name, parent_id);
        Ok(self.item(&id).expect("just created"))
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
    fn next_seq(&mut self) -> u64 {
        self.seq += 1;
        self.seq
    }

    fn record(&mut self, id: &str) {
        let change = RemoteChange::Changed(self.items[id].clone());
        self.log.push(change);
    }
}

/// Builds a remote item with deterministic timestamps derived from `seq`.
#[must_use]
pub fn item(id: &str, mime_type: &str, name: &str, parent: &str, seq: u64) -> RemoteItem {
    RemoteItem {
        created: UNIX_EPOCH + Duration::from_secs(seq),
        id: id.to_owned(),
        md5: None,
        mime_type: mime_type.to_owned(),
        modified: UNIX_EPOCH + Duration::from_secs(seq),
        name: name.to_owned(),
        parents: vec![parent.to_owned()],
        shortcut_target: None,
        size: None,
        trashed: false,
        version: Some(1),
    }
}

#[must_use]
pub fn md5_hex(data: &[u8]) -> String {
    crate::hex(&Md5::digest(data))
}
