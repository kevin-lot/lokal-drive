//! Sends the local changes to Drive. The filesystem records them in the store.
//! The uploader sends a state, not a log of operations: ten saves of a file are one upload.

use std::fs;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime};

use futures_util::stream::{self, StreamExt as _};
use tokio::sync::{Notify, Semaphore, SemaphorePermit};
use tokio::time;

use crate::api::{RemoteChange, RemoteDrive, RemoteError, RemoteItem};
use crate::cache::Downloads;
use crate::connectivity::{PassFailures, Resume, RetryDelay};
use crate::naming;
use crate::store::{ApplyOutcome, Node, StateError, Store, locked};

/// Failures and conflicts kept for `status`.
const MAX_REPORTED: usize = 20;
/// Longest wait for a burst of writes to settle before uploading what is already idle.
const MAX_SETTLE: Duration = Duration::from_secs(10);
/// Uploads and deletions in flight at once: each is mostly network latency.
const PARALLEL: usize = 8;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PassReport {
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
    /// One permit: the pass that runs has it, or `pause` took it.
    passing: Semaphore,
    remote: Arc<R>,
    report: Mutex<PassReport>,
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
        return Self {
            changed,
            config,
            deletions_confirmed: AtomicUsize::new(0),
            downloads,
            max_delete,
            passing: Semaphore::new(1),
            remote,
            report: Mutex::default(),
            store,
            wake: Notify::new(),
        };
    }

    /// Sends every pending local change once.
    pub async fn pass(&self) -> ApplyOutcome {
        // Nothing closes the semaphore, so there is always a permit.
        let _permit = self.passing.acquire().await;
        let mut report = PassReport {
            conflicts: self.report().conflicts,
            last_pass: Some(SystemTime::now()),
            ..PassReport::default()
        };
        let mut outcome = ApplyOutcome::default();
        match self.send_all(&mut outcome, &mut report).await {
            Err(error) => {
                tracing::error!("upload pass failed: {error}");
                report.failed.add(false);
                report
                    .failures
                    .push(("(local state)".to_owned(), error.to_string()));
            }
            Ok(()) => {}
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
        return outcome;
    }

    /// Stops the uploads until `resume`. Does nothing and gives `false` when a pass runs.
    #[must_use]
    pub fn pause(&self) -> bool {
        return self
            .passing
            .try_acquire()
            .map(SemaphorePermit::forget)
            .is_ok();
    }

    #[must_use]
    pub fn report(&self) -> PassReport {
        return self
            .report
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
    }

    /// Ends a `pause` that gave `true`.
    pub fn resume(&self) {
        self.passing.add_permits(1);
    }

    /// Runs the passes for ever: after each wake-up, and after failures when a new try can
    /// work. The kernel invalidations of the conflicts go to `on_outcome`.
    pub async fn run<F>(self: Arc<Self>, on_outcome: F) -> !
    where
        F: Fn(ApplyOutcome),
    {
        let mut delay = RetryDelay::default();
        loop {
            let outcome = self.pass().await;
            if outcome != ApplyOutcome::default() {
                on_outcome(outcome);
            }
            let failures = self.report().failed;
            // Files skipped for being written too recently: come back once the burst of
            // writes is over, so they all leave together.
            if failures == PassFailures::Clean {
                match self.settle_delay() {
                    None => {}
                    Some(wait) => {
                        time::sleep(wait).await;
                        continue;
                    }
                }
            }
            let resume = self
                .remote
                .connectivity()
                .wait_for_retry(&mut delay, failures, &self.wake)
                .await;
            // A wake-up comes with a write: wait for the end of the burst of writes.
            if resume == Resume::WakeUp {
                time::sleep(self.settle_delay().unwrap_or(self.config.idle)).await;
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
        let parent_id = match locked(&self.store, |store| {
            return store.remote_parent(folder.inode);
        }) {
            Err(error) => return Err(error.into()),
            Ok(parent_id) => parent_id,
        };
        let parent = match parent_id.ok_or(SendError::ParentPending) {
            Err(error) => return Err(error),
            Ok(parent) => parent,
        };
        let item = match self.remote.create_folder(&folder.name, &parent).await {
            Err(error) => return Err(error.into()),
            Ok(item) => item,
        };
        match locked(&self.store, |store| {
            return store.finish_upload(folder.inode, &item, None);
        }) {
            Err(error) => return Err(error.into()),
            Ok(()) => {}
        }
        tracing::info!(folder = folder.name, "created on Drive");
        return Ok(());
    }

    async fn rename(&self, node: &Node) -> Result<(), SendError> {
        let parent_id = match locked(&self.store, |store| return store.remote_parent(node.inode)) {
            Err(error) => return Err(error.into()),
            Ok(parent_id) => parent_id,
        };
        let parent = match parent_id.ok_or(SendError::ParentPending) {
            Err(error) => return Err(error),
            Ok(parent) => parent,
        };
        let on_drive = match self.remote.get_item(&node.file_id).await {
            Err(error) => return Err(error.into()),
            Ok(on_drive) => on_drive,
        };
        let remote = match on_drive {
            None => {
                // Deleted on Drive: the change log will report it.
                return Ok(());
            }
            Some(remote) => remote,
        };
        let old_parent = remote.parents.first().cloned().unwrap_or_default();
        let moving = (old_parent != parent).then_some((old_parent.as_str(), parent.as_str()));
        let item = match self
            .remote
            .update_metadata(&node.file_id, moving, &node.name)
            .await
        {
            Err(error) => return Err(error.into()),
            Ok(item) => item,
        };
        match locked(&self.store, |store| {
            return store.finish_rename(node.inode, &item);
        }) {
            Err(error) => return Err(error.into()),
            Ok(()) => {}
        }
        tracing::info!(name = node.name, "renamed or moved on Drive");
        return Ok(());
    }

    /// Sends the folders, the contents, the renames, then the deletions.
    async fn send_all(
        &self,
        outcome: &mut ApplyOutcome,
        report: &mut PassReport,
    ) -> Result<(), StateError> {
        match self.send_folders(report).await {
            Err(error) => return Err(error),
            Ok(()) => {}
        }
        match self.send_uploads(outcome, report).await {
            Err(error) => return Err(error),
            Ok(()) => {}
        }
        match self.send_renames(report).await {
            Err(error) => return Err(error),
            Ok(()) => {}
        }
        return self.send_deletions(report).await;
    }

    /// Moves the items deleted locally to the Drive trash. Too many of them wait for the user.
    async fn send_deletions(&self, report: &mut PassReport) -> Result<(), StateError> {
        let tombstones = match locked(&self.store, |store| return store.tombstones()) {
            Err(error) => return Err(error),
            Ok(tombstones) => tombstones,
        };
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
            .map(|tombstone| {
                return async move {
                    let result = self.remote.trash(&tombstone.file_id).await;
                    return (tombstone, result);
                };
            })
            .buffer_unordered(PARALLEL)
            .collect()
            .await;
        for (tombstone, result) in results {
            match result {
                Err(error) => {
                    report.failed.add(error.no_answer);
                    report.failures.push((tombstone.name, error.to_string()));
                    continue;
                }
                Ok(()) => {}
            }
            match locked(&self.store, |store| {
                return store.clear_tombstone(&tombstone.file_id);
            }) {
                Err(error) => return Err(error),
                Ok(()) => {}
            }
            report.sent = report.sent.saturating_add(1);
        }
        return Ok(());
    }

    /// Creates the folders, parents before children: repeats while some got created.
    async fn send_folders(&self, report: &mut PassReport) -> Result<(), StateError> {
        loop {
            let folders = match locked(&self.store, |store| return store.pending_folders()) {
                Err(error) => return Err(error),
                Ok(folders) => folders,
            };
            let mut progress = false;
            for folder in folders {
                match self.create_folder(&folder).await {
                    Ok(()) => {
                        progress = true;
                        report.sent = report.sent.saturating_add(1);
                    }
                    Err(SendError::ParentPending) => {}
                    Err(error) => record(&error, &folder, report),
                }
            }
            if !progress {
                break;
            }
        }
        return Ok(());
    }

    async fn send_renames(&self, report: &mut PassReport) -> Result<(), StateError> {
        let renames = match locked(&self.store, |store| return store.pending_renames()) {
            Err(error) => return Err(error),
            Ok(renames) => renames,
        };
        for node in renames {
            match self.rename(&node).await {
                Err(error) => record(&error, &node, report),
                Ok(()) => report.sent = report.sent.saturating_add(1),
            }
        }
        return Ok(());
    }

    async fn send_uploads(
        &self,
        outcome: &mut ApplyOutcome,
        report: &mut PassReport,
    ) -> Result<(), StateError> {
        let idle_since = SystemTime::now()
            .checked_sub(self.config.idle)
            .unwrap_or(SystemTime::UNIX_EPOCH);
        let uploads = match locked(&self.store, |store| {
            return store.pending_uploads(idle_since);
        }) {
            Err(error) => return Err(error),
            Ok(uploads) => uploads,
        };
        let results: Vec<_> = stream::iter(uploads)
            .map(|file| {
                return async move {
                    let result = self.upload(&file).await;
                    return (file, result);
                };
            })
            .buffer_unordered(PARALLEL)
            .collect()
            .await;
        for (file, result) in results {
            match result {
                Ok(Sent::Plain) => report.sent = report.sent.saturating_add(1),
                Ok(Sent::Conflict {
                    copy,
                    outcome: conflict,
                }) => {
                    report.sent = report.sent.saturating_add(1);
                    report.conflicts.insert(0, copy);
                    outcome.merge(conflict);
                }
                Err(error) => record(&error, &file, report),
            }
        }
        return Ok(());
    }

    /// Time until the last pending write is idle. A cap stops a busy file from delaying the others.
    /// `None` when nothing waits for an upload.
    fn settle_delay(&self) -> Option<Duration> {
        let last_ms = match locked(&self.store, |store| return store.last_pending_write()) {
            Err(error) => {
                tracing::warn!("cannot read the time of the last write: {error}");
                return None;
            }
            Ok(None) => return None,
            Ok(Some(last_ms)) => last_ms,
        };
        let since_epoch = match u64::try_from(last_ms) {
            // Before 1970: the file is idle.
            Err(_) => return None,
            Ok(millis) => Duration::from_millis(millis),
        };
        let quiet_at = match SystemTime::UNIX_EPOCH
            .checked_add(since_epoch)
            .and_then(|last| return last.checked_add(self.config.idle))
        {
            None => return Some(MAX_SETTLE),
            Some(quiet_at) => quiet_at,
        };
        let wait = quiet_at
            .duration_since(SystemTime::now())
            .unwrap_or(Duration::ZERO);
        return Some(wait.min(MAX_SETTLE));
    }

    /// Both sides changed: the local version becomes a conflict copy next to the original,
    /// which keeps the remote content. Nothing is overwritten.
    async fn split_conflict(&self, file: &Node, remote: RemoteItem) -> Result<Sent, SendError> {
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
        let outcome = {
            let mut store = self.store();
            let mut split = match store.split_conflict(&conflict_name, file.inode) {
                Err(error) => return Err(error.into()),
                Ok(split) => split,
            };
            let restored = match store.apply_remote(&[RemoteChange::Changed(remote)]) {
                Err(error) => return Err(error.into()),
                Ok(restored) => restored,
            };
            drop(store);
            split.merge(restored);
            split
        };
        let node = match locked(&self.store, |store| return store.get(file.inode)) {
            Err(error) => return Err(error.into()),
            Ok(node) => node,
        };
        let copy = match node.ok_or(StateError::UnknownNode(file.inode)) {
            Err(error) => return Err(error.into()),
            Ok(copy) => copy,
        };
        let parent_id = match locked(&self.store, |store| return store.remote_parent(copy.inode)) {
            Err(error) => return Err(error.into()),
            Ok(parent_id) => parent_id,
        };
        let parent = match parent_id.ok_or(SendError::ParentPending) {
            Err(error) => return Err(error),
            Ok(parent) => parent,
        };
        let written_at = match locked(&self.store, |store| return store.last_write(copy.inode)) {
            Err(error) => return Err(error.into()),
            Ok(written_at) => written_at,
        };
        match self.upload_new(&copy, &parent, written_at).await {
            Err(error) => return Err(error),
            Ok(()) => {}
        }
        return Ok(Sent::Conflict {
            copy: copy.local_name.unwrap_or(conflict_name),
            outcome,
        });
    }

    fn store(&self) -> MutexGuard<'_, Store> {
        return self.store.lock().unwrap_or_else(PoisonError::into_inner);
    }

    async fn upload(&self, file: &Node) -> Result<Sent, SendError> {
        let parent_id = match locked(&self.store, |store| return store.remote_parent(file.inode)) {
            Err(error) => return Err(error.into()),
            Ok(parent_id) => parent_id,
        };
        let parent = match parent_id.ok_or(SendError::ParentPending) {
            Err(error) => return Err(error),
            Ok(parent) => parent,
        };
        let written_at = match locked(&self.store, |store| return store.last_write(file.inode)) {
            Err(error) => return Err(error.into()),
            Ok(written_at) => written_at,
        };
        if file.edits.local_only {
            match self.upload_new(file, &parent, written_at).await {
                Err(error) => return Err(error),
                Ok(()) => {}
            }
            tracing::info!(file = file.name, "created on Drive");
            return Ok(Sent::Plain);
        }

        let on_drive = match self.remote.get_item(&file.file_id).await {
            Err(error) => return Err(error.into()),
            Ok(on_drive) => on_drive,
        };
        let remote = on_drive.filter(|item| return !item.trashed);
        let remote = match remote {
            None => {
                // Gone from Drive meanwhile: the local version becomes a new file.
                match self.upload_new(file, &parent, written_at).await {
                    Err(error) => return Err(error),
                    Ok(()) => {}
                }
                tracing::warn!(file = file.name, "deleted on Drive: uploaded again as new");
                return Ok(Sent::Plain);
            }
            Some(remote) => remote,
        };
        if file.base_key.is_some() && remote.content_key() != file.base_key {
            return self.split_conflict(file, remote).await;
        }
        let source = self.downloads.blob_path(file.inode);
        let item = match self.remote.upload_content(&file.file_id, &source).await {
            Err(error) => return Err(error.into()),
            Ok(item) => item,
        };
        match locked(&self.store, |store| {
            return store.finish_upload(file.inode, &item, written_at);
        }) {
            Err(error) => return Err(error.into()),
            Ok(()) => {}
        }
        tracing::info!(file = file.name, "uploaded");
        return Ok(Sent::Plain);
    }

    /// Creates `file` on Drive with its local content, and records it.
    async fn upload_new(
        &self,
        file: &Node,
        parent: &str,
        written_at: Option<i64>,
    ) -> Result<(), SendError> {
        let source = self.downloads.blob_path(file.inode);
        let item = match self.remote.upload_new(&file.name, parent, &source).await {
            Err(error) => return Err(error.into()),
            Ok(item) => item,
        };
        match locked(&self.store, |store| {
            return store.finish_upload(file.inode, &item, written_at);
        }) {
            Err(error) => return Err(error.into()),
            Ok(()) => {}
        }
        return Ok(());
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
    Store(#[from] StateError),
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
    return fs::read_to_string("/proc/sys/kernel/hostname")
        .ok()
        .map(|name| return name.trim().to_owned())
        .filter(|name| return !name.is_empty())
        .unwrap_or_else(|| return "this device".to_owned());
}

fn record(error: &SendError, node: &Node, report: &mut PassReport) {
    let name = node.local_name.as_ref().unwrap_or(&node.name).clone();
    tracing::debug!(name, "not sent: {error}");
    report
        .failed
        .add(matches!(error, SendError::Remote(error) if error.no_answer));
    report.failures.push((name, error.to_string()));
}

#[cfg(test)]
mod tests;
