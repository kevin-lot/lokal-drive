//! Local → remote synchronisation (`PLAN.md` §5.4–5.7).
//!
//! The filesystem records local changes in the store (local-only items, dirty content, dirty
//! names, tombstones); the uploader sends them to Drive. State-based rather than a log of
//! operations: ten saves of a file are one upload, and replaying after an outage is just
//! another pass.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime};

use tokio::sync::Notify;

use crate::cache::Downloads;
use crate::naming;
use crate::remote::{RemoteChange, RemoteDrive, RemoteError};
use crate::store::{ApplyOutcome, Node, Store, StoreError};

/// Failures and conflicts kept for `status`.
const MAX_REPORTED: usize = 20;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UploadReport {
    /// Items created, uploaded, renamed or trashed by the last pass.
    pub sent: usize,
    /// Conflict copies created (local names), most recent passes first.
    pub conflicts: Vec<String>,
    /// `(name, error)` of items the last pass could not send.
    pub failures: Vec<(String, String)>,
    /// Local deletions held back by the safety limit, awaiting confirmation.
    pub deletions_paused: Option<usize>,
    pub last_pass: Option<SystemTime>,
}

#[derive(Debug, Clone)]
pub struct UploaderConfig {
    /// A file is uploaded once it has not been written for this long.
    pub idle: Duration,
    /// More pending deletions than this pause them until confirmed.
    pub max_delete: usize,
    /// Name of this device, in conflict copies.
    pub device: String,
}

pub struct Uploader<R> {
    remote: Arc<R>,
    store: Arc<Mutex<Store>>,
    downloads: Arc<Downloads<R>>,
    config: UploaderConfig,
    deletions_confirmed: AtomicBool,
    wake: Notify,
    report: Mutex<UploadReport>,
}

#[derive(Debug, thiserror::Error)]
enum SendError {
    #[error(transparent)]
    Remote(#[from] RemoteError),
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error("waiting for its folder to be created on Drive")]
    ParentPending,
}

impl<R: RemoteDrive> Uploader<R> {
    pub fn new(
        remote: Arc<R>,
        store: Arc<Mutex<Store>>,
        downloads: Arc<Downloads<R>>,
        config: UploaderConfig,
    ) -> Self {
        Self {
            remote,
            store,
            downloads,
            config,
            deletions_confirmed: AtomicBool::new(false),
            wake: Notify::new(),
            report: Mutex::default(),
        }
    }

    fn store(&self) -> MutexGuard<'_, Store> {
        self.store.lock().expect("store mutex poisoned")
    }

    /// Requests a pass soon (after a local change).
    pub fn wake(&self) {
        self.wake.notify_one();
    }

    /// Lets the next pass send deletions beyond the safety limit (`lokaldrive resume --confirm`).
    pub fn confirm_deletions(&self) {
        self.deletions_confirmed.store(true, Ordering::SeqCst);
        self.wake();
    }

    #[must_use]
    pub fn report(&self) -> UploadReport {
        self.report.lock().expect("report mutex poisoned").clone()
    }

    /// Runs passes forever: on every wake-up (after the idle delay, so a burst of writes is one
    /// upload) and every `retry` to recover from failures. Kernel invalidations caused by
    /// conflicts are handed to `on_outcome`.
    pub async fn run(self: Arc<Self>, retry: Duration, on_outcome: impl Fn(ApplyOutcome)) {
        loop {
            let outcome = self.pass().await;
            if outcome != ApplyOutcome::default() {
                on_outcome(outcome);
            }
            tokio::select! {
                () = self.wake.notified() => tokio::time::sleep(self.config.idle).await,
                () = tokio::time::sleep(retry) => {}
            }
        }
    }

    /// Sends every pending local change once.
    pub async fn pass(&self) -> ApplyOutcome {
        let mut report = UploadReport {
            conflicts: self.report().conflicts,
            last_pass: Some(SystemTime::now()),
            ..UploadReport::default()
        };
        let mut outcome = ApplyOutcome::default();
        if let Err(e) = self.send_all(&mut report, &mut outcome).await {
            tracing::error!("upload pass failed: {e}");
            report
                .failures
                .push(("(local state)".to_owned(), e.to_string()));
        }
        report.conflicts.truncate(MAX_REPORTED);
        report.failures.truncate(MAX_REPORTED);
        if !report.failures.is_empty() {
            tracing::warn!(
                failed = report.failures.len(),
                "some local changes are not on Drive yet"
            );
        }
        *self.report.lock().expect("report mutex poisoned") = report;
        outcome
    }

    async fn send_all(
        &self,
        report: &mut UploadReport,
        outcome: &mut ApplyOutcome,
    ) -> Result<(), StoreError> {
        // Folders first, parents before children: repeat while some got created.
        loop {
            let folders = self.store().pending_folders()?;
            let mut progress = false;
            for folder in folders {
                match self.create_folder(&folder).await {
                    Ok(()) => {
                        progress = true;
                        report.sent += 1;
                    }
                    Err(SendError::ParentPending) => {}
                    Err(e) => record(report, &folder, &e),
                }
            }
            if !progress {
                break;
            }
        }

        let idle_since = SystemTime::now()
            .checked_sub(self.config.idle)
            .unwrap_or(SystemTime::UNIX_EPOCH);
        // Bound first: a guard in the `for` expression would stay locked for the whole loop.
        let uploads = self.store().pending_uploads(idle_since)?;
        for file in uploads {
            match self.upload(&file, report, outcome).await {
                Ok(()) => report.sent += 1,
                Err(e) => record(report, &file, &e),
            }
        }

        let renames = self.store().pending_renames()?;
        for node in renames {
            match self.rename(&node).await {
                Ok(()) => report.sent += 1,
                Err(e) => record(report, &node, &e),
            }
        }

        let tombstones = self.store().tombstones()?;
        let confirmed = self.deletions_confirmed.swap(false, Ordering::SeqCst);
        if tombstones.len() > self.config.max_delete && !confirmed {
            tracing::warn!(
                count = tombstones.len(),
                "deletions paused: run `lokaldrive resume --confirm` to send them"
            );
            report.deletions_paused = Some(tombstones.len());
        } else {
            for tombstone in tombstones {
                match self.remote.trash(&tombstone.file_id).await {
                    Ok(()) => {
                        self.store().clear_tombstone(&tombstone.file_id)?;
                        report.sent += 1;
                    }
                    Err(e) => report.failures.push((tombstone.name, e.to_string())),
                }
            }
        }
        Ok(())
    }

    async fn create_folder(&self, folder: &Node) -> Result<(), SendError> {
        let parent = self
            .store()
            .remote_parent(folder.inode)?
            .ok_or(SendError::ParentPending)?;
        let item = self.remote.create_folder(&parent, &folder.name).await?;
        self.store().finish_upload(folder.inode, &item, None)?;
        tracing::info!(folder = folder.name, "created on Drive");
        Ok(())
    }

    async fn upload(
        &self,
        file: &Node,
        report: &mut UploadReport,
        outcome: &mut ApplyOutcome,
    ) -> Result<(), SendError> {
        let parent = self
            .store()
            .remote_parent(file.inode)?
            .ok_or(SendError::ParentPending)?;
        let written_at = self.store().last_write(file.inode)?;
        let source = self.downloads.blob_path(file.inode);

        if file.local_only {
            let item = self.remote.upload_new(&parent, &file.name, &source).await?;
            self.store().finish_upload(file.inode, &item, written_at)?;
            tracing::info!(file = file.name, "created on Drive");
            return Ok(());
        }

        let remote = self
            .remote
            .get_item(&file.file_id)
            .await?
            .filter(|item| !item.trashed);
        let Some(remote) = remote else {
            // Gone from Drive meanwhile: the local version becomes a new file.
            let item = self.remote.upload_new(&parent, &file.name, &source).await?;
            self.store().finish_upload(file.inode, &item, written_at)?;
            tracing::warn!(
                file = file.name,
                "deleted on Drive: uploaded again as a new file"
            );
            return Ok(());
        };
        let remote_key = remote
            .md5
            .clone()
            .or_else(|| remote.version.map(|v| format!("v{v}")));
        if file.base_key.is_some() && remote_key != file.base_key {
            return self.split_conflict(file, remote, report, outcome).await;
        }
        let item = self.remote.upload_content(&file.file_id, &source).await?;
        self.store().finish_upload(file.inode, &item, written_at)?;
        tracing::info!(file = file.name, "uploaded");
        Ok(())
    }

    /// Both sides changed: the local version becomes a conflict copy next to the original,
    /// which keeps the remote content. Nothing is overwritten.
    async fn split_conflict(
        &self,
        file: &Node,
        remote: crate::remote::RemoteItem,
        report: &mut UploadReport,
        outcome: &mut ApplyOutcome,
    ) -> Result<(), SendError> {
        let date = jiff::Zoned::now().strftime("%Y-%m-%d %Hh%M").to_string();
        let local_name = file.local_name.as_deref().unwrap_or(&file.name);
        let conflict_name = naming::with_label(
            local_name,
            &format!("conflict {} {date}", self.config.device),
        );
        tracing::warn!(
            file = local_name,
            copy = conflict_name,
            "edited on both sides: conflict copy"
        );
        {
            let mut store = self.store();
            merge(outcome, store.split_conflict(file.inode, &conflict_name)?);
            merge(
                outcome,
                store.apply_remote(&[RemoteChange::Changed(remote)])?,
            );
        }
        let copy = self
            .store()
            .get(file.inode)?
            .ok_or(StoreError::UnknownNode(file.inode))?;
        report
            .conflicts
            .insert(0, copy.local_name.clone().unwrap_or(conflict_name));
        let parent = self
            .store()
            .remote_parent(copy.inode)?
            .ok_or(SendError::ParentPending)?;
        let written_at = self.store().last_write(copy.inode)?;
        let source = self.downloads.blob_path(copy.inode);
        let item = self.remote.upload_new(&parent, &copy.name, &source).await?;
        self.store().finish_upload(copy.inode, &item, written_at)?;
        Ok(())
    }

    async fn rename(&self, node: &Node) -> Result<(), SendError> {
        let parent = self
            .store()
            .remote_parent(node.inode)?
            .ok_or(SendError::ParentPending)?;
        let Some(remote) = self.remote.get_item(&node.file_id).await? else {
            // Deleted on Drive: the change log will report it.
            return Ok(());
        };
        let old_parent = remote.parents.first().cloned().unwrap_or_default();
        let moving = (old_parent != parent).then_some((old_parent.as_str(), parent.as_str()));
        let item = self
            .remote
            .update_metadata(&node.file_id, &node.name, moving)
            .await?;
        self.store().finish_rename(node.inode, &item)?;
        tracing::info!(name = node.name, "renamed or moved on Drive");
        Ok(())
    }
}

fn record(report: &mut UploadReport, node: &Node, error: &SendError) {
    let name = node.local_name.clone().unwrap_or_else(|| node.name.clone());
    tracing::debug!(name, "not sent: {error}");
    report.failures.push((name, error.to_string()));
}

fn merge(into: &mut ApplyOutcome, from: ApplyOutcome) {
    for invalidation in from.invalidations {
        if !into.invalidations.contains(&invalidation) {
            into.invalidations.push(invalidation);
        }
    }
    into.dropped_blobs.extend(from.dropped_blobs);
}

/// Name of this machine, for conflict copies.
#[must_use]
pub fn device_name() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .ok()
        .map(|h| h.trim().to_owned())
        .filter(|h| !h.is_empty())
        .unwrap_or_else(|| "this device".to_owned())
}

#[cfg(test)]
mod tests;
