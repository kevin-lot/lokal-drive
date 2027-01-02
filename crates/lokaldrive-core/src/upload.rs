//! Sends the local changes to Drive. The filesystem records them in the store.
//! The uploader sends a state, not a log of operations: ten saves of a file are one upload.

use std::collections::HashMap;
use std::collections::HashSet;
use std::fs;
use std::fs::File;
use std::io;
use std::io::Read as _;
use std::path::Path;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::PoisonError;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::SystemTime;

use futures_util::stream;
use futures_util::stream::StreamExt as _;
use lokaldrive_exit::OrError as _;
use md5::Digest as _;
use md5::Md5;
use tokio::sync::Notify;
use tokio::sync::Semaphore;
use tokio::sync::SemaphorePermit;
use tokio::task;
use tokio::time;

use crate::api::FolderMove;
use crate::api::RemoteCause;
use crate::api::RemoteChange;
use crate::api::RemoteDrive;
use crate::api::RemoteError;
use crate::api::RemoteItem;
use crate::cache::Downloads;
use crate::connectivity::ItemFailure;
use crate::connectivity::PassFailures;
use crate::connectivity::Resume;
use crate::connectivity::RetryDelay;
use crate::naming;
use crate::naming::LocalName;
use crate::store::Store;
use crate::store::effects::ApplyOutcome;
use crate::store::failure::StateError;
use crate::store::locked;
use crate::store::node::Node;
use crate::store::pending_change::HeldDeletions;
use crate::store::pending_change::PendingChange;
use crate::store::values::Inode;
use crate::store::values::WriteNumber;
use crate::values::FileId;
use crate::values::Md5Sum;

/// Failures and conflicts kept for `status`.
const MAX_REPORTED: usize = 20;
/// Longest wait for a burst of writes to settle before uploading what is already idle.
const MAX_SETTLE: Duration = Duration::from_secs(10);
/// The waits before the next tries, when the answer of Drive is older than the store. Drive can
/// give an older state for some time.
const OUTDATED_WAITS: [Duration; 3] = [
    Duration::ZERO,
    Duration::from_secs(1),
    Duration::from_secs(3),
];
/// Uploads and deletions in flight at once: each is mostly network latency.
const PARALLEL: usize = 8;
/// Bytes read at once for the md5 of a local content.
const READ_SIZE: usize = 1 << 16;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PassReport {
    /// Conflict copies created (local names), most recent passes first.
    pub conflicts: Vec<LocalName>,
    /// Local deletions held back by the safety limit, awaiting confirmation.
    pub deletions_paused: Option<HeldDeletions>,
    /// The kind of the failures of the last pass: it sets the wait before the next pass.
    pub failed: PassFailures,
    /// The items that the last pass could not send.
    pub failures: Vec<ItemFailure>,
    pub last_pass: Option<SystemTime>,
    /// Items created, uploaded, renamed or trashed by the last pass.
    pub sent: usize,
}

pub struct Uploader<R> {
    /// Woken when what the report shows changes: the daemon shows it.
    changed: Arc<Notify>,
    config: UploaderConfig,
    downloads: Arc<Downloads<R>>,
    /// Starts as `config.max_delete`; changed live by the preferences.
    max_delete: AtomicUsize,
    /// One permit: the pass that runs has it, or `pause` took it.
    passing: Semaphore,
    remote: Arc<R>,
    report: Mutex<PassReport>,
    /// The md5 of the contents not on Drive yet: a retry does not read a large file again.
    sending: Mutex<HashMap<Inode, LocalSum>>,
    store: Arc<Mutex<Store>>,
    wake: Notify,
}

impl<R: RemoteDrive> Uploader<R> {
    /// Sends the deletions of the list `shown` over the safety limit: the one that the user saw.
    /// Gives `false` when another deletion came since: the next pass shows the new list.
    ///
    /// # Errors
    /// Fails when the store gives an error.
    pub fn confirm_deletions(
        &self,
        shown: Md5Sum,
    ) -> Result<bool, StateError> {
        let confirmed = locked(&self.store, |store| {
            return store.confirm_deletions(shown);
        })
        .or_error()?;
        self.wake();
        return Ok(confirmed);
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
            downloads,
            max_delete,
            passing: Semaphore::new(1),
            remote,
            report: Mutex::default(),
            sending: Mutex::default(),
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
                report.failures.push(ItemFailure::of_local_state(&error));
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
    #[must_use = "`false` means that the uploads are not stopped"]
    pub fn pause(&self) -> bool {
        return self.passing.try_acquire().map(SemaphorePermit::forget).is_ok();
    }

    #[must_use = "it only reads the last report"]
    pub fn report(&self) -> PassReport {
        return self.report.lock().unwrap_or_else(PoisonError::into_inner).clone();
    }

    /// Ends a `pause` that gave `true`.
    pub fn resume(&self) {
        self.passing.add_permits(1);
    }

    /// Runs the passes for ever: after each wake-up, and after failures when a new try can
    /// work. The kernel invalidations of the conflicts go to `on_outcome`.
    pub async fn run<F>(
        self: Arc<Self>,
        on_outcome: F,
    ) -> !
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
    pub fn set_max_delete(
        &self,
        max: usize,
    ) {
        self.max_delete.store(max, Ordering::Relaxed);
        self.wake();
    }

    /// Requests a pass soon (after a local change).
    pub fn wake(&self) {
        self.wake.notify_one();
    }

    /// The item of a creation whose answer was lost.
    async fn already_there(
        &self,
        file_id: &FileId,
    ) -> Result<RemoteItem, SendError> {
        let found = self.remote.get_item(file_id).await.or_error()?;
        match found.filter(|item| return !item.trashed) {
            None => {
                locked(&self.store, |store| {
                    return store.forget_drive_id(file_id);
                })
                .or_error()?;
                return Err(SendError::GoneFromDrive);
            }
            Some(item) => return Ok(item),
        }
    }

    async fn create_folder(
        &self,
        change: &PendingChange,
    ) -> Result<ApplyOutcome, SendError> {
        let folder = &change.node;
        let parent_id = locked(&self.store, |store| {
            return store.remote_parent(folder.inode);
        })
        .or_error()?;
        let parent = parent_id.ok_or(SendError::ParentPending).or_error()?;
        let id = self.drive_id(change).await.or_error()?;
        let created = self.remote.create_folder(&id, &folder.name, &parent).await;
        let item = match created {
            Err(error) if error.cause == RemoteCause::AlreadyExists => self.already_there(&id).await.or_error()?,
            Err(error) => return Err(error.into()),
            Ok(item) => item,
        };
        let outcome = self.record_sent(&item, folder, None).await.or_error()?;
        tracing::info!(
            folder = folder.name.as_str(),
            "created on Drive"
        );
        return Ok(outcome);
    }

    /// The Drive ID of a creation, in the store before the request that creates the item.
    async fn drive_id(
        &self,
        change: &PendingChange,
    ) -> Result<FileId, SendError> {
        match change.drive_id() {
            None => {}
            Some(reserved) => return Ok(reserved.clone()),
        }
        let id = self.remote.new_id().await.or_error()?;
        locked(&self.store, |store| {
            return store.reserve_drive_id(&id, change.node.inode);
        })
        .or_error()?;
        return Ok(id);
    }

    /// The md5 of the local content of `file`, of the write `write_number`.
    async fn local_md5(
        &self,
        file: &Node,
        write_number: Option<WriteNumber>,
    ) -> Result<Md5Sum, SendError> {
        let known = self.sending().get(&file.inode).cloned();
        match known.filter(|sum| return sum.write_number == write_number) {
            None => {}
            Some(sum) => return Ok(sum.md5),
        }
        let source = self.downloads.blob_path(file.inode);
        let md5 = task::spawn_blocking(move || return md5_of(&source))
            .await
            .map_err(|error| return SendError::ReadContent(error.into()))
            .or_error()?
            .map_err(SendError::ReadContent)
            .or_error()?;
        let sum = LocalSum { md5, write_number };
        self.sending().insert(file.inode, sum);
        return Ok(md5);
    }

    /// Notes the content of `file` in the store, before its upload to the item `file_id`.
    /// `replaced`: the item on Drive, if it exists.
    async fn note_upload(
        &self,
        file: &Node,
        file_id: &FileId,
        replaced: Option<&RemoteItem>,
        write_number: Option<WriteNumber>,
    ) -> Result<(), SendError> {
        let local_md5 = self.local_md5(file, write_number).await.or_error()?;
        let base_key = replaced.and_then(RemoteItem::content_key);
        locked(&self.store, |store| {
            return store.note_upload(base_key.as_ref(), file_id, local_md5);
        })
        .or_error()?;
        return Ok(());
    }

    /// The item `file_id` on Drive, not in the trash.
    async fn on_drive(
        &self,
        file_id: Option<&FileId>,
    ) -> Result<Option<RemoteItem>, SendError> {
        match file_id {
            None => return Ok(None),
            Some(known) => {
                let found = self.remote.get_item(known).await.or_error()?;
                return Ok(found.filter(|item| return !item.trashed));
            }
        }
    }

    /// Records in the store that Drive has `node`. When another device changed it since, its state
    /// of now comes on top.
    async fn record_sent(
        &self,
        item: &RemoteItem,
        node: &Node,
        write_number: Option<WriteNumber>,
    ) -> Result<ApplyOutcome, SendError> {
        let mut now = None;
        let mut waits = OUTDATED_WAITS.into_iter();
        let outcome = loop {
            let recorded = locked(&self.store, |store| {
                return store.finish_upload(
                    node.inode,
                    item,
                    now.as_ref(),
                    write_number,
                );
            })
            .or_error()?;
            match recorded {
                None => {}
                Some(outcome) => break outcome,
            }
            time::sleep(waits.next().ok_or(SendError::Outdated).or_error()?).await;
            let found = self.remote.get_item(&item.id).await.or_error()?;
            now = Some(found.map_or_else(
                || {
                    return RemoteChange::Removed {
                        file_id: item.id.clone(),
                    };
                },
                RemoteChange::Changed,
            ));
        };
        self.sending().remove(&node.inode);
        return Ok(outcome);
    }

    async fn rename(
        &self,
        node: &Node,
    ) -> Result<ApplyOutcome, SendError> {
        let file_id = node.file_id.as_ref().ok_or(StateError::UnknownItem).or_error()?;
        let parent_id = locked(&self.store, |store| {
            return store.remote_parent(node.inode);
        })
        .or_error()?;
        let parent = parent_id.ok_or(SendError::ParentPending).or_error()?;
        let mut waits = OUTDATED_WAITS.into_iter();
        let outcome = loop {
            let on_drive = self.remote.get_item(file_id).await.or_error()?;
            let remote = match on_drive {
                None => {
                    // Deleted on Drive: the change log will report it.
                    return Ok(ApplyOutcome::default());
                }
                Some(remote) => remote,
            };
            let old_parent = remote.parents.first();
            let moving = (old_parent != Some(&parent)).then_some(FolderMove {
                from: old_parent,
                to: &parent,
            });
            let item = self
                .remote
                .update_metadata(file_id, moving, &node.name)
                .await
                .or_error()?;
            let recorded = locked(&self.store, |store| {
                return store.finish_rename(node.inode, &item);
            })
            .or_error()?;
            match recorded {
                // Another device changed the item after this rename.
                None => {}
                Some(outcome) => break outcome,
            }
            time::sleep(waits.next().ok_or(SendError::Outdated).or_error()?).await;
        };
        tracing::info!(
            name = node.name.as_str(),
            "renamed or moved on Drive"
        );
        return Ok(outcome);
    }

    /// Sends the folders, the contents, the renames, then the deletions.
    async fn send_all(
        &self,
        outcome: &mut ApplyOutcome,
        report: &mut PassReport,
    ) -> Result<(), StateError> {
        self.send_folders(outcome, report).await.or_error()?;
        self.send_uploads(outcome, report).await.or_error()?;
        self.send_renames(outcome, report).await.or_error()?;
        return self.send_deletions(report).await;
    }

    /// Moves the items deleted locally to the Drive trash. Too many of them wait for the user.
    async fn send_deletions(
        &self,
        report: &mut PassReport,
    ) -> Result<(), StateError> {
        let deletions = locked(&self.store, |store| {
            return store.deletions();
        })
        .or_error()?;
        let held = HeldDeletions::of(&deletions);
        let is_held = held.count > self.max_delete.load(Ordering::Relaxed);
        if is_held {
            tracing::warn!(
                count = held.count,
                "deletions paused: run `lokaldrive resume --confirm` to send them"
            );
            report.deletions_paused = Some(held);
        }
        let sent = deletions
            .into_iter()
            .filter(|deletion| return deletion.is_ready && (deletion.is_confirmed || !is_held));
        let results: Vec<_> = stream::iter(sent)
            .map(|deletion| {
                return async move {
                    let result = self.remote.trash(&deletion.file_id).await;
                    return (deletion, result);
                };
            })
            .buffer_unordered(PARALLEL)
            .collect()
            .await;
        for (deletion, result) in results {
            let version = match result {
                Err(error) => {
                    report.failed.add(error.no_answer);
                    report.failures.push(ItemFailure {
                        name: deletion.name.to_string(),
                        message: error.to_string(),
                    });
                    continue;
                }
                Ok(version) => version,
            };
            locked(&self.store, |store| {
                return store.finish_deletion(&deletion.file_id, version);
            })
            .or_error()?;
            report.sent = report.sent.saturating_add(1);
        }
        return Ok(());
    }

    /// Creates the folders, parents before children. Each creation can make other ones ready.
    async fn send_folders(
        &self,
        outcome: &mut ApplyOutcome,
        report: &mut PassReport,
    ) -> Result<(), StateError> {
        let mut tried = HashSet::new();
        loop {
            let mut folders = locked(&self.store, |store| {
                return store.pending_folders();
            })
            .or_error()?;
            folders.retain(|change| return tried.insert(change.node.inode));
            if folders.is_empty() {
                return Ok(());
            }
            for change in folders {
                match self.create_folder(&change).await {
                    Err(error) => record(&error, &change.node, report),
                    Ok(created) => {
                        outcome.merge(created);
                        report.sent = report.sent.saturating_add(1);
                    }
                }
            }
        }
    }

    /// Renames and moves the items. A move can make the moves below it ready.
    async fn send_renames(
        &self,
        outcome: &mut ApplyOutcome,
        report: &mut PassReport,
    ) -> Result<(), StateError> {
        let mut tried = HashSet::new();
        loop {
            let mut renames = locked(&self.store, |store| {
                return store.pending_renames();
            })
            .or_error()?;
            renames.retain(|change| return tried.insert(change.node.inode));
            if renames.is_empty() {
                return Ok(());
            }
            for change in renames {
                match self.rename(&change.node).await {
                    Err(error) => record(&error, &change.node, report),
                    Ok(applied) => {
                        outcome.merge(applied);
                        report.sent = report.sent.saturating_add(1);
                    }
                }
            }
        }
    }

    async fn send_uploads(
        &self,
        outcome: &mut ApplyOutcome,
        report: &mut PassReport,
    ) -> Result<(), StateError> {
        let idle_since = SystemTime::now()
            .checked_sub(self.config.idle)
            .unwrap_or(SystemTime::UNIX_EPOCH);
        let uploads = locked(&self.store, |store| {
            return store.pending_uploads(idle_since);
        })
        .or_error()?;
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
                Ok(sent) => {
                    report.sent = report.sent.saturating_add(1);
                    report.conflicts.splice(0..0, sent.conflict);
                    outcome.merge(sent.outcome);
                }
                Err(error) => record(&error, &file.node, report),
            }
        }
        return Ok(());
    }

    fn sending(&self) -> MutexGuard<'_, HashMap<Inode, LocalSum>> {
        return self.sending.lock().unwrap_or_else(PoisonError::into_inner);
    }

    /// Time until the last pending write is idle. A cap stops a busy file from delaying the others.
    /// `None` when nothing waits for an upload.
    fn settle_delay(&self) -> Option<Duration> {
        let last_write = match locked(&self.store, |store| {
            return store.last_pending_write();
        }) {
            Err(error) => {
                tracing::warn!("cannot read the time of the last write: {error}");
                return None;
            }
            Ok(None) => return None,
            Ok(Some(last_write)) => last_write,
        };
        let written_at = match last_write.time() {
            // Before 1970: the file is idle.
            None => return None,
            Some(time) => time,
        };
        let quiet_at = match written_at.checked_add(self.config.idle) {
            None => return Some(MAX_SETTLE),
            Some(quiet_at) => quiet_at,
        };
        let wait = quiet_at.duration_since(SystemTime::now()).unwrap_or(Duration::ZERO);
        return Some(wait.min(MAX_SETTLE));
    }

    /// Both sides changed: the local version becomes a conflict copy next to the original,
    /// which keeps the remote content. Nothing is overwritten.
    async fn split_conflict(
        &self,
        file: &Node,
        mut remote: RemoteItem,
    ) -> Result<Sent, SendError> {
        let date = jiff::ZonedDateTime::now().strftime("%Y-%m-%d %Hh%M").to_string();
        let local_name = file
            .local_name
            .clone()
            .unwrap_or_else(|| return file.plain_name.clone());
        let label = format!("conflict {} {date}", self.config.device);
        let conflict_name = naming::with_label(&label, &local_name);
        tracing::warn!(
            file = local_name.as_str(),
            copy = conflict_name.as_str(),
            "edited on both sides"
        );
        let mut waits = OUTDATED_WAITS.into_iter();
        let mut outcome = loop {
            let split = locked(&self.store, |store| {
                return store.split_conflict(&conflict_name, file.inode, &remote);
            })
            .or_error()?;
            match split {
                // A poll recorded a newer state of the original.
                None => {}
                Some(outcome) => break outcome,
            }
            time::sleep(waits.next().ok_or(SendError::Outdated).or_error()?).await;
            let found = self.on_drive(Some(&remote.id)).await.or_error()?;
            remote = found.ok_or(SendError::Outdated).or_error()?;
        };
        let node = locked(&self.store, |store| {
            return store.get(file.inode);
        })
        .or_error()?;
        let copy = node.ok_or(StateError::UnknownNode(file.inode)).or_error()?;
        let change = PendingChange::creation(copy);
        let write_number = locked(&self.store, |store| {
            return store.write_number(file.inode);
        })
        .or_error()?;
        let created = self.upload_new(&change, write_number).await.or_error()?;
        outcome.merge(created);
        return Ok(Sent {
            conflict: Some(change.node.local_name.unwrap_or(conflict_name)),
            outcome,
        });
    }

    async fn upload(
        &self,
        change: &PendingChange,
    ) -> Result<Sent, SendError> {
        let file = &change.node;
        let write_number = locked(&self.store, |store| {
            return store.write_number(file.inode);
        })
        .or_error()?;
        let on_drive = self.on_drive(change.drive_id()).await.or_error()?;
        let remote = match on_drive {
            None if file.edits.is_new => {
                let outcome = self.upload_new(change, write_number).await.or_error()?;
                tracing::info!(
                    file = file.name.as_str(),
                    "created on Drive"
                );
                return Ok(Sent::plain(outcome));
            }
            None => {
                // Gone from Drive meanwhile: the local version becomes a new file.
                let file_id = file.file_id.as_ref().ok_or(StateError::UnknownItem).or_error()?;
                let new = locked(&self.store, |store| {
                    return store.forget_drive_id(file_id);
                })
                .or_error()?;
                let outcome = self
                    .upload_new(
                        &PendingChange::creation(new),
                        write_number,
                    )
                    .await
                    .or_error()?;
                tracing::warn!(
                    file = file.name.as_str(),
                    "deleted on Drive: uploaded again as new"
                );
                return Ok(Sent::plain(outcome));
            }
            Some(remote) => remote,
        };
        // Without a base, any item is new for a creation, and is accepted for the other files.
        let is_known = match &file.drive_key {
            None => !file.edits.is_new,
            Some(_) => remote.content_key() == file.drive_key,
        };
        if !is_known {
            let local_md5 = self.local_md5(file, write_number).await.or_error()?;
            if remote.md5 == Some(local_md5) {
                let outcome = self.record_sent(&remote, file, write_number).await.or_error()?;
                tracing::info!(
                    file = file.name.as_str(),
                    "already on Drive"
                );
                return Ok(Sent::plain(outcome));
            }
            // The content of an upload without an answer is not a change of another device.
            if remote.md5.is_none() || remote.md5 != change.sent_md5 {
                return self.split_conflict(file, remote).await;
            }
        }
        self.note_upload(
            file,
            &remote.id,
            Some(&remote),
            write_number,
        )
        .await
        .or_error()?;
        let source = self.downloads.blob_path(file.inode);
        let item = self.remote.upload_content(&remote.id, &source).await.or_error()?;
        let outcome = self.record_sent(&item, file, write_number).await.or_error()?;
        tracing::info!(file = file.name.as_str(), "uploaded");
        return Ok(Sent::plain(outcome));
    }

    /// The file of a creation that Drive got during this pass, with the content of now.
    async fn upload_again(
        &self,
        file: &Node,
        file_id: &FileId,
        source: &Path,
        write_number: Option<WriteNumber>,
    ) -> Result<RemoteItem, SendError> {
        let item = self.already_there(file_id).await.or_error()?;
        let local_md5 = self.local_md5(file, write_number).await.or_error()?;
        if item.md5 == Some(local_md5) {
            return Ok(item);
        }
        return self.remote.upload_content(file_id, source).await.map_err(Into::into);
    }

    /// Creates a file on Drive with its local content, and records it.
    async fn upload_new(
        &self,
        change: &PendingChange,
        write_number: Option<WriteNumber>,
    ) -> Result<ApplyOutcome, SendError> {
        let file = &change.node;
        let parent_id = locked(&self.store, |store| {
            return store.remote_parent(file.inode);
        })
        .or_error()?;
        let parent = parent_id.ok_or(SendError::ParentPending).or_error()?;
        let id = self.drive_id(change).await.or_error()?;
        self.note_upload(file, &id, None, write_number).await.or_error()?;
        let source = self.downloads.blob_path(file.inode);
        let created = self.remote.upload_new(&id, &file.name, &parent, &source).await;
        let item = match created {
            Err(error) if error.cause == RemoteCause::AlreadyExists => {
                self.upload_again(file, &id, &source, write_number).await.or_error()?
            }
            Err(error) => return Err(error.into()),
            Ok(item) => item,
        };
        return self.record_sent(&item, file, write_number).await;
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
    #[error("deleted on Drive before its first upload ended: sent again as new")]
    GoneFromDrive,
    #[error("another device changes it at the same time: the next try comes soon")]
    Outdated,
    #[error("waiting for its folder to be created on Drive")]
    ParentPending,
    #[error("cannot read the local content: {0}")]
    ReadContent(io::Error),
    #[error(transparent)]
    Remote(#[from] RemoteError),
    #[error(transparent)]
    Store(#[from] StateError),
}

/// What sending one file did.
struct Sent {
    /// Both sides had changed: the conflict copy that has the local version.
    conflict: Option<LocalName>,
    outcome: ApplyOutcome,
}

impl Sent {
    const fn plain(outcome: ApplyOutcome) -> Self {
        return Self {
            conflict: None,
            outcome,
        };
    }
}

/// The md5 of a local content, of the write `write_number`.
#[derive(Clone)]
struct LocalSum {
    md5: Md5Sum,
    write_number: Option<WriteNumber>,
}

/// Name of this machine, for conflict copies.
#[must_use = "it only reads the name of the machine"]
pub fn device_name() -> String {
    return fs::read_to_string("/proc/sys/kernel/hostname")
        .ok()
        .map(|name| return name.trim().to_owned())
        .filter(|name| return !name.is_empty())
        .unwrap_or_else(|| return "this device".to_owned());
}

fn md5_of(source: &Path) -> io::Result<Md5Sum> {
    let mut file = File::open(source).or_error()?;
    let mut hasher = Md5::new();
    let mut buffer = vec![0; READ_SIZE];
    loop {
        let read = file.read(&mut buffer).or_error()?;
        if read == 0 {
            return Ok(Md5Sum::from_bytes(
                hasher.finalize().into(),
            ));
        }
        hasher.update(buffer.get(..read).unwrap_or_default());
    }
}

fn record(
    error: &SendError,
    node: &Node,
    report: &mut PassReport,
) {
    let name = node.shown_name();
    tracing::debug!(name, "not sent: {error}");
    report
        .failed
        .add(matches!(error, SendError::Remote(error) if error.no_answer));
    report.failures.push(ItemFailure {
        name,
        message: error.to_string(),
    });
}

#[cfg(test)]
mod tests;
