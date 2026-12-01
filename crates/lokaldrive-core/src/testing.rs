//! In-memory Drive for tests (enabled by the `testing` feature).

// The trait is async; the fake answers immediately.
#![allow(clippy::unused_async_trait_impl)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, UNIX_EPOCH};

use md5::{Digest, Md5};

use crate::remote::{
    ChangesPage, FOLDER_MIME, Quota, RemoteChange, RemoteDrive, RemoteError, RemoteItem, Sink,
};

pub const ROOT_ID: &str = "root-id";

/// Builds a remote item with deterministic timestamps derived from `seq`.
#[must_use]
pub fn item(id: &str, parent: &str, name: &str, mime_type: &str, seq: u64) -> RemoteItem {
    RemoteItem {
        id: id.to_owned(),
        name: name.to_owned(),
        mime_type: mime_type.to_owned(),
        parents: vec![parent.to_owned()],
        size: None,
        modified: UNIX_EPOCH + Duration::from_secs(seq),
        created: UNIX_EPOCH + Duration::from_secs(seq),
        md5: None,
        version: Some(1),
        trashed: false,
        shortcut_target: None,
    }
}

#[must_use]
pub fn md5_hex(data: &[u8]) -> String {
    crate::hex(&Md5::digest(data))
}

#[derive(Default)]
struct State {
    seq: u64,
    items: BTreeMap<String, RemoteItem>,
    contents: BTreeMap<String, Vec<u8>>,
    log: Vec<RemoteChange>,
    failing_downloads: bool,
    failing_uploads: bool,
    /// Write operations received, for assertions (`"create:name"`, `"update:id"`…).
    writes: Vec<String>,
}

impl State {
    fn record(&mut self, id: &str) {
        let change = RemoteChange::Changed(self.items[id].clone());
        self.log.push(change);
    }

    fn next_seq(&mut self) -> u64 {
        self.seq += 1;
        self.seq
    }
}

/// A scriptable Drive. Every mutation is appended to its change log.
pub struct FakeDrive {
    state: Mutex<State>,
    /// Changes returned per page, to exercise pagination.
    pub page_size: usize,
    /// Bytes per download chunk.
    pub chunk_size: usize,
    /// When set, each download chunk waits for one permit.
    pub chunk_gate: Option<Arc<tokio::sync::Semaphore>>,
}

impl Default for FakeDrive {
    fn default() -> Self {
        Self {
            state: Mutex::default(),
            page_size: 2,
            chunk_size: 4,
            chunk_gate: None,
        }
    }
}

impl FakeDrive {
    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().expect("fake drive poisoned")
    }

    pub fn create_folder(&self, parent: &str, name: &str) -> String {
        self.insert(parent, name, FOLDER_MIME, None)
    }

    pub fn create_file(&self, parent: &str, name: &str, content: &[u8]) -> String {
        self.insert(parent, name, "application/octet-stream", Some(content))
    }

    pub fn create_google_doc(&self, parent: &str, name: &str) -> String {
        self.insert(parent, name, "application/vnd.google-apps.document", None)
    }

    pub fn create_shortcut(&self, parent: &str, name: &str, target: &str) -> String {
        let id = self.insert(parent, name, crate::remote::SHORTCUT_MIME, None);
        self.modify(&id, |i| i.shortcut_target = Some(target.to_owned()));
        id
    }

    fn insert(&self, parent: &str, name: &str, mime: &str, content: Option<&[u8]>) -> String {
        let mut s = self.state();
        let seq = s.next_seq();
        let id = format!("id{seq}");
        let mut new = item(&id, parent, name, mime, seq);
        if let Some(data) = content {
            new.size = Some(data.len() as u64);
            new.md5 = Some(md5_hex(data));
            s.contents.insert(id.clone(), data.to_vec());
        }
        s.items.insert(id.clone(), new);
        s.record(&id);
        id
    }

    pub fn rename(&self, id: &str, name: &str) {
        self.modify(id, |i| name.clone_into(&mut i.name));
    }

    pub fn move_to(&self, id: &str, parent: &str) {
        self.modify(id, |i| i.parents = vec![parent.to_owned()]);
    }

    pub fn update_content(&self, id: &str, content: &[u8]) {
        self.state()
            .contents
            .insert(id.to_owned(), content.to_vec());
        self.modify(id, |i| {
            i.size = Some(content.len() as u64);
            i.md5 = Some(md5_hex(content));
        });
    }

    pub fn trash(&self, id: &str) {
        self.modify(id, |i| i.trashed = true);
    }

    pub fn untrash(&self, id: &str) {
        self.modify(id, |i| i.trashed = false);
    }

    pub fn delete(&self, id: &str) {
        let mut s = self.state();
        s.items.remove(id);
        s.contents.remove(id);
        s.log.push(RemoteChange::Removed {
            file_id: id.to_owned(),
        });
    }

    /// Makes uploads and metadata writes fail (simulates network errors).
    pub fn fail_uploads(&self, fail: bool) {
        self.state().failing_uploads = fail;
    }

    /// Current metadata of an item, trashed or not.
    pub fn item(&self, id: &str) -> Option<RemoteItem> {
        self.state().items.get(id).cloned()
    }

    pub fn content(&self, id: &str) -> Option<Vec<u8>> {
        self.state().contents.get(id).cloned()
    }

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

    /// Write operations received so far.
    pub fn writes(&self) -> Vec<String> {
        self.state().writes.clone()
    }

    fn check_writable(&self, op: String) -> Result<(), RemoteError> {
        let mut s = self.state();
        if s.failing_uploads {
            return Err(RemoteError::transient("network unreachable"));
        }
        s.writes.push(op);
        Ok(())
    }

    /// Makes downloads fail (simulates network errors).
    pub fn fail_downloads(&self, fail: bool) {
        self.state().failing_downloads = fail;
    }

    fn modify(&self, id: &str, f: impl FnOnce(&mut RemoteItem)) {
        let mut s = self.state();
        let seq = s.next_seq();
        let entry = s.items.get_mut(id).expect("unknown fake item");
        f(entry);
        entry.modified = UNIX_EPOCH + Duration::from_secs(seq);
        entry.version = Some(entry.version.unwrap_or(0) + 1);
        s.record(id);
    }
}

impl RemoteDrive for FakeDrive {
    async fn root_id(&self) -> Result<String, RemoteError> {
        Ok(ROOT_ID.to_owned())
    }

    async fn list_all(&self) -> Result<Vec<RemoteItem>, RemoteError> {
        Ok(self
            .state()
            .items
            .values()
            .filter(|i| !i.trashed)
            .cloned()
            .collect())
    }

    async fn start_page_token(&self) -> Result<String, RemoteError> {
        Ok(self.state().log.len().to_string())
    }

    async fn changes(&self, page_token: &str) -> Result<ChangesPage, RemoteError> {
        let start: usize = page_token
            .parse()
            .map_err(|_| RemoteError::permanent("bad page token"))?;
        let s = self.state();
        let end = (start + self.page_size).min(s.log.len());
        let changes = s.log[start.min(end)..end].to_vec();
        Ok(if end < s.log.len() {
            ChangesPage {
                changes,
                next_page_token: Some(end.to_string()),
                new_start_page_token: None,
            }
        } else {
            ChangesPage {
                changes,
                next_page_token: None,
                new_start_page_token: Some(end.to_string()),
            }
        })
    }

    async fn read_range(
        &self,
        file_id: &str,
        offset: u64,
        len: u64,
    ) -> Result<Vec<u8>, RemoteError> {
        let s = self.state();
        if s.failing_downloads {
            return Err(RemoteError::transient("network unreachable"));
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

    async fn get_item(&self, file_id: &str) -> Result<Option<RemoteItem>, RemoteError> {
        Ok(self.item(file_id))
    }

    async fn create_folder(&self, parent_id: &str, name: &str) -> Result<RemoteItem, RemoteError> {
        self.check_writable(format!("mkdir:{name}"))?;
        let id = self.create_folder(parent_id, name);
        Ok(self.item(&id).expect("just created"))
    }

    async fn upload_new(
        &self,
        parent_id: &str,
        name: &str,
        source: &std::path::Path,
    ) -> Result<RemoteItem, RemoteError> {
        self.check_writable(format!("create:{name}"))?;
        let data = std::fs::read(source).map_err(|e| RemoteError::permanent(e.to_string()))?;
        let id = self.create_file(parent_id, name, &data);
        Ok(self.item(&id).expect("just created"))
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
        self.update_content(file_id, &data);
        Ok(self.item(file_id).expect("exists"))
    }

    async fn update_metadata(
        &self,
        file_id: &str,
        name: &str,
        move_from_to: Option<(&str, &str)>,
    ) -> Result<RemoteItem, RemoteError> {
        self.check_writable(format!("meta:{file_id}:{name}"))?;
        if self.item(file_id).is_none() {
            return Err(RemoteError::permanent("File not found"));
        }
        self.modify(file_id, |i| {
            name.clone_into(&mut i.name);
            if let Some((_, to)) = move_from_to {
                i.parents = vec![to.to_owned()];
            }
        });
        Ok(self.item(file_id).expect("exists"))
    }

    async fn trash(&self, file_id: &str) -> Result<(), RemoteError> {
        self.check_writable(format!("trash:{file_id}"))?;
        if self.item(file_id).is_some() {
            self.trash(file_id);
        }
        Ok(())
    }

    async fn quota(&self) -> Result<Quota, RemoteError> {
        let used = self.state().contents.values().map(|c| c.len() as u64).sum();
        Ok(Quota {
            used,
            limit: Some(15 << 30),
        })
    }

    async fn download(&self, file_id: &str, sink: Sink<'_>) -> Result<(), RemoteError> {
        let data = {
            let s = self.state();
            if s.failing_downloads {
                return Err(RemoteError::transient("network unreachable"));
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
}
