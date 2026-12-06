//! Sends the local changes to Drive. The filesystem records them in the store.
//! The uploader sends a state, not a log of operations: ten saves of a file are one upload.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime};

use futures_util::stream::{self, StreamExt as _};
use tokio::sync::Notify;

use crate::cache::Downloads;
use crate::connectivity::{PassFailures, Resume, RetryDelay};
use crate::naming;
use crate::remote::{RemoteChange, RemoteDrive, RemoteError};
use crate::store::{ApplyOutcome, Node, Store, StoreError};

/// Failures and conflicts kept for `status`.
const MAX_REPORTED: usize = 20;
/// Longest wait for a burst of writes to settle before uploading what is already idle.
const MAX_SETTLE: Duration = Duration::from_secs(10);
/// Uploads and deletions in flight at once: each is mostly network latency.
const PARALLEL: usize = 8;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UploadReport {
    /// Conflict copies created (local names), most recent passes first.
    pub conflicts: Vec<String>,
    /// Local deletions held back by the safety limit, awaiting confirmation.
    pub deletions_paused: Option<usize>,
    /// The kind of the failures of the last pass: it sets the wait before the next pass.
    pub failed: PassFailures,
    /// `(name, error)` of items the last pass could not send.
    pub failures: Vec<(String, String)>,
    pub last_pass: Option<SystemTime>,
    /// Items created, uploaded, renamed or trashed by the last pass.
    pub sent: usize,
}

pub struct Uploader<R> {
    /// Woken when what the report shows changes: the daemon shows it.
    changed: Arc<Notify>,
    config: UploaderConfig,
    /// Number of pending deletions the user confirmed (0: none).
    deletions_confirmed: AtomicUsize,
    downloads: Arc<Downloads<R>>,
    /// Starts as `config.max_delete`; changed live by the preferences.
    max_delete: AtomicUsize,
    remote: Arc<R>,
    report: Mutex<UploadReport>,
    store: Arc<Mutex<Store>>,
    wake: Notify,
}

impl<R: RemoteDrive> Uploader<R> {
    /// Lets the next pass send up to `count` deletions over the safety limit. `count` is the number
    /// that the user saw: more deletions need a new confirmation (`lokaldrive resume --confirm`).
    pub fn confirm_deletions(&self, count: usize) {
        self.deletions_confirmed.store(count, Ordering::SeqCst);
        self.wake();
    }

    pub fn new(
        changed: Arc<Notify>,
        config: UploaderConfig,
        downloads: Arc<Downloads<R>>,
        remote: Arc<R>,
        store: Arc<Mutex<Store>>,
    ) -> Self {
        let max_delete = AtomicUsize::new(config.max_delete);
        Self {
            changed,
            config,
            deletions_confirmed: AtomicUsize::new(0),
            downloads,
            max_delete,
            remote,
            report: Mutex::default(),
            store,
            wake: Notify::new(),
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
        if let Err(e) = self.send_all(&mut outcome, &mut report).await {
            tracing::error!("upload pass failed: {e}");
            report.failed.add(false);
            report
                .failures
                .push(("(local state)".to_owned(), e.to_string()));
        }
        report.conflicts.truncate(MAX_REPORTED);
        // The uploads run in parallel: without a sort, the same failures differ at each pass.
        report.failures.sort();
        report.failures.truncate(MAX_REPORTED);
        if !report.failures.is_empty() {
            tracing::warn!(
                failed = report.failures.len(),
                "some local changes are not on Drive yet"
            );
        }
        let mut kept = self.report.lock().unwrap_or_else(PoisonError::into_inner);
        // A sent item changes the pending counts: a sent deletion writes no node.
        let shown = kept.conflicts != report.conflicts
            || kept.deletions_paused != report.deletions_paused
            || kept.failures != report.failures
            || report.sent > 0;
        *kept = report;
        drop(kept);
        if shown {
            self.changed.notify_one();
        }
        outcome
    }

    #[must_use]
    pub fn report(&self) -> UploadReport {
        self.report
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Runs the passes for ever: after each wake-up, and after failures when a new try can
    /// work. The kernel invalidations of the conflicts go to `on_outcome`.
    pub async fn run(self: Arc<Self>, on_outcome: impl Fn(ApplyOutcome)) {
        let mut delay = RetryDelay::default();
        loop {
            let outcome = self.pass().await;
            if outcome != ApplyOutcome::default() {
                on_outcome(outcome);
            }
            let failures = self.report().failed;
            // Files skipped for being written too recently: come back once the burst of
            // writes is over, so they all leave together.
            if failures == PassFailures::Clean
                && let Some(wait) = self.settle_delay()
            {
                tokio::time::sleep(wait).await;
                continue;
            }
            let resume = self
                .remote
                .connectivity()
                .wait_for_retry(&mut delay, failures, &self.wake)
                .await;
            // A wake-up comes with a write: wait for the end of the burst of writes.
            if resume == Resume::WakeUp {
                tokio::time::sleep(self.settle_delay().unwrap_or(self.config.idle)).await;
            }
        }
    }

    /// Changes the number of deletions sent without confirmation.
    pub fn set_max_delete(&self, max: usize) {
        self.max_delete.store(max, Ordering::Relaxed);
        self.wake();
    }

    /// Requests a pass soon (after a local change).
    pub fn wake(&self) {
        self.wake.notify_one();
    }

    async fn create_folder(&self, folder: &Node) -> Result<(), SendError> {
        let parent = self
            .store()
            .remote_parent(folder.inode)?
            .ok_or(SendError::ParentPending)?;
        let item = self.remote.create_folder(&folder.name, &parent).await?;
        self.store().finish_upload(folder.inode, &item, None)?;
        tracing::info!(folder = folder.name, "created on Drive");
        Ok(())
    }

    async fn rename(&self, node: &Node) -> Result<(), SendError> {
        let parent = self
            .store()
            .remote_parent(node.inode)?
            .ok_or(SendError::ParentPending)?;
        let remote = match self.remote.get_item(&node.file_id).await? {
            None => {
                // Deleted on Drive: the change log will report it.
                return Ok(());
            }
            Some(remote) => remote,
        };
        let old_parent = remote.parents.first().cloned().unwrap_or_default();
        let moving = (old_parent != parent).then_some((old_parent.as_str(), parent.as_str()));
        let item = self
            .remote
            .update_metadata(&node.file_id, moving, &node.name)
            .await?;
        self.store().finish_rename(node.inode, &item)?;
        tracing::info!(name = node.name, "renamed or moved on Drive");
        Ok(())
    }

    async fn send_all(
        &self,
        outcome: &mut ApplyOutcome,
        report: &mut UploadReport,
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
                    Err(e) => record(&e, &folder, report),
                }
            }
            if !progress {
                break;
            }
        }

        let idle_since = SystemTime::now()
            .checked_sub(self.config.idle)
            .unwrap_or(SystemTime::UNIX_EPOCH);
        let uploads = self.store().pending_uploads(idle_since)?;
        let results: Vec<_> = stream::iter(uploads)
            .map(|file| async move {
                let result = self.upload(&file).await;
                (file, result)
            })
            .buffer_unordered(PARALLEL)
            .collect()
            .await;
        for (file, result) in results {
            match result {
                Ok(Sent::Plain) => report.sent += 1,
                Ok(Sent::Conflict { copy, outcome: o }) => {
                    report.sent += 1;
                    report.conflicts.insert(0, copy);
                    merge(o, outcome);
                }
                Err(e) => record(&e, &file, report),
            }
        }

        let renames = self.store().pending_renames()?;
        for node in renames {
            match self.rename(&node).await {
                Err(e) => record(&e, &node, report),
                Ok(()) => report.sent += 1,
            }
        }

        let tombstones = self.store().tombstones()?;
        let confirmed = self.deletions_confirmed.swap(0, Ordering::SeqCst);
        if tombstones.len() > self.max_delete.load(Ordering::Relaxed)
            && tombstones.len() > confirmed
        {
            tracing::warn!(
                count = tombstones.len(),
                "deletions paused: run `lokaldrive resume --confirm` to send them"
            );
            report.deletions_paused = Some(tombstones.len());
            return Ok(());
        }
        let results: Vec<_> = stream::iter(tombstones)
            .map(|tombstone| async move {
                let result = self.remote.trash(&tombstone.file_id).await;
                (tombstone, result)
            })
            .buffer_unordered(PARALLEL)
            .collect()
            .await;
        for (tombstone, result) in results {
            if let Err(e) = result {
                report.failed.add(e.no_answer);
                report.failures.push((tombstone.name, e.to_string()));
                continue;
            }
            self.store().clear_tombstone(&tombstone.file_id)?;
            report.sent += 1;
        }
        Ok(())
    }

    /// Time until the last pending write is idle. A cap stops a busy file from delaying the others.
    /// `None` when nothing waits for an upload.
    fn settle_delay(&self) -> Option<Duration> {
        let last_ms = self.store().last_pending_write().ok()??;
        let last = SystemTime::UNIX_EPOCH + Duration::from_millis(u64::try_from(last_ms).ok()?);
        let quiet_at = last + self.config.idle;
        let wait = quiet_at
            .duration_since(SystemTime::now())
            .unwrap_or(Duration::ZERO);
        Some(wait.min(MAX_SETTLE))
    }

    /// Both sides changed: the local version becomes a conflict copy next to the original,
    /// which keeps the remote content. Nothing is overwritten.
    async fn split_conflict(
        &self,
        file: &Node,
        remote: crate::remote::RemoteItem,
    ) -> Result<Sent, SendError> {
        let date = jiff::ZonedDateTime::now()
            .strftime("%Y-%m-%d %Hh%M")
            .to_string();
        let local_name = file.local_name.as_deref().unwrap_or(&file.name);
        let label = format!("conflict {} {date}", self.config.device);
        let conflict_name = naming::with_label(&label, local_name);
        tracing::warn!(
            file = local_name,
            copy = conflict_name,
            "edited on both sides"
        );
        let mut outcome = ApplyOutcome::default();
        {
            let mut store = self.store();
            merge(
                store.split_conflict(&conflict_name, file.inode)?,
                &mut outcome,
            );
            merge(
                store.apply_remote(&[RemoteChange::Changed(remote)])?,
                &mut outcome,
            );
        }
        let copy = self
            .store()
            .get(file.inode)?
            .ok_or(StoreError::UnknownNode(file.inode))?;
        let copy_name = copy.local_name.clone().unwrap_or(conflict_name);
        let parent = self
            .store()
            .remote_parent(copy.inode)?
            .ok_or(SendError::ParentPending)?;
        let written_at = self.store().last_write(copy.inode)?;
        let source = self.downloads.blob_path(copy.inode);
        let item = self.remote.upload_new(&copy.name, &parent, &source).await?;
        self.store().finish_upload(copy.inode, &item, written_at)?;
        Ok(Sent::Conflict {
            copy: copy_name,
            outcome,
        })
    }

    fn store(&self) -> MutexGuard<'_, Store> {
        self.store.lock().unwrap_or_else(PoisonError::into_inner)
    }

    async fn upload(&self, file: &Node) -> Result<Sent, SendError> {
        let parent = self
            .store()
            .remote_parent(file.inode)?
            .ok_or(SendError::ParentPending)?;
        let written_at = self.store().last_write(file.inode)?;
        let source = self.downloads.blob_path(file.inode);

        if file.local_only {
            let item = self.remote.upload_new(&file.name, &parent, &source).await?;
            self.store().finish_upload(file.inode, &item, written_at)?;
            tracing::info!(file = file.name, "created on Drive");
            return Ok(Sent::Plain);
        }

        let remote = self
            .remote
            .get_item(&file.file_id)
            .await?
            .filter(|item| !item.trashed);
        let remote = match remote {
            None => {
                // Gone from Drive meanwhile: the local version becomes a new file.
                let item = self.remote.upload_new(&file.name, &parent, &source).await?;
                self.store().finish_upload(file.inode, &item, written_at)?;
                tracing::warn!(file = file.name, "deleted on Drive: uploaded again as new");
                return Ok(Sent::Plain);
            }
            Some(remote) => remote,
        };
        let remote_key = remote
            .md5
            .clone()
            .or_else(|| remote.version.map(|v| format!("v{v}")));
        if file.base_key.is_some() && remote_key != file.base_key {
            return self.split_conflict(file, remote).await;
        }
        let item = self.remote.upload_content(&file.file_id, &source).await?;
        self.store().finish_upload(file.inode, &item, written_at)?;
        tracing::info!(file = file.name, "uploaded");
        Ok(Sent::Plain)
    }
}

#[derive(Debug, Clone)]
pub struct UploaderConfig {
    /// Name of this device, in conflict copies.
    pub device: String,
    /// A file is uploaded once it has not been written for this long.
    pub idle: Duration,
    /// More pending deletions than this pause them until confirmed.
    pub max_delete: usize,
}

#[derive(Debug, thiserror::Error)]
enum SendError {
    #[error("waiting for its folder to be created on Drive")]
    ParentPending,
    #[error(transparent)]
    Remote(#[from] RemoteError),
    #[error(transparent)]
    Store(#[from] StoreError),
}

/// What sending one file did.
enum Sent {
    /// Both sides had changed: the local version went to a conflict copy.
    Conflict {
        copy: String,
        outcome: ApplyOutcome,
    },
    Plain,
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

fn merge(from: ApplyOutcome, into: &mut ApplyOutcome) {
    for invalidation in from.invalidations {
        if !into.invalidations.contains(&invalidation) {
            into.invalidations.push(invalidation);
        }
    }
    into.dropped_blobs.extend(from.dropped_blobs);
}

fn record(error: &SendError, node: &Node, report: &mut UploadReport) {
    let name = node.local_name.clone().unwrap_or_else(|| node.name.clone());
    tracing::debug!(name, "not sent: {error}");
    report
        .failed
        .add(matches!(error, SendError::Remote(e) if e.no_answer));
    report.failures.push((name, error.to_string()));
}

#[cfg(test)]
mod tests;
