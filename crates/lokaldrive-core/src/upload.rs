//! Sends the local changes to Drive.
//!
//! The filesystem records them in the store, and a worker takes each one when nothing must go before
//! it. A change is a state, not a log: ten saves of a file are one upload.

mod change;
mod requests;
mod sender;

use std::collections::HashMap;
use std::collections::HashSet;
use std::fs;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::PoisonError;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::SystemTime;

use lokaldrive_exit::OrError as _;
use lokaldrive_exit::OrNone as _;
use tokio::sync::Notify;
use tokio::time::Instant;

use self::change::Change;
use self::change::ContentUpload;
use self::change::Creation;
use self::change::Deletion;
use self::change::Move;
use self::requests::RunningItem;
use self::sender::SendError;
use self::sender::Sender;
use crate::api::RemoteDrive;
use crate::cache::Downloads;
use crate::connectivity::Connectivity;
use crate::diagnosis::Failure;
use crate::diagnosis::FailureReason;
use crate::diagnosis::ItemFailure;
use crate::naming::LocalName;
use crate::store::Store;
use crate::store::effects::ApplyOutcome;
use crate::store::failure::StateError;
use crate::store::locked;
use crate::store::pending_change;
use crate::store::pending_change::Action;
use crate::store::pending_change::ChangeId;
use crate::store::pending_change::ChangeTarget;
use crate::store::pending_change::HeldDeletions;
use crate::store::pending_change::QueuedChange;
use crate::store::values::Inode;
use crate::store::values::WriteTime;
use crate::values::FileId;
use crate::values::Md5Sum;
use crate::worker::Ready;
use crate::worker::Work;
use crate::worker::Worker;

/// Failures and conflicts kept for `status`.
const MAX_REPORTED: usize = 20;
/// The changes in flight at once: each is mostly network latency.
const PARALLEL: usize = 8;

/// What the user must know about the uploads.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SendReport {
    /// Conflict copies created (local names), the last one first.
    pub conflicts: Vec<LocalName>,
    /// Local deletions held back by the safety limit, awaiting confirmation.
    pub deletions_paused: Option<HeldDeletions>,
    pub failures: Vec<ItemFailure>,
}

pub struct Uploader<R: RemoteDrive> {
    worker: Worker<UploadWork<R>>,
}

impl<R: RemoteDrive> Uploader<R> {
    /// Sends the deletions of the list `shown` over the safety limit: the one that the user saw.
    /// Gives `false` when another deletion came since: the status then shows the new list.
    ///
    /// # Errors
    /// Fails when the store gives an error.
    pub fn confirm_deletions(
        &self,
        shown: Md5Sum,
    ) -> Result<bool, StateError> {
        let confirmed = locked(
            &self.worker.work().sender.store,
            |store| {
                return store.confirm_deletions(shown);
            },
        )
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
        let work = UploadWork {
            changed: Arc::clone(&changed),
            idle: config.idle,
            max_delete: AtomicUsize::new(config.max_delete),
            notes: Mutex::default(),
            sender: Sender {
                device: config.device,
                downloads,
                in_use: Mutex::default(),
                remote,
                sending: Mutex::new(HashMap::new()),
                store,
            },
        };
        return Self {
            worker: Worker::new(changed, config.idle, PARALLEL, work),
        };
    }

    /// Sends the changes until none can go. Each one is tried once.
    #[cfg(any(test, feature = "testing"))]
    pub async fn pass(&self) -> ApplyOutcome {
        let mut outcome = ApplyOutcome::default();
        for sent in self.worker.pass().await {
            outcome.merge(sent);
        }
        return outcome;
    }

    /// Stops the uploads until `resume`. Does nothing and gives `false` when one runs.
    #[must_use = "`false` means that the uploads are not stopped"]
    pub fn pause(&self) -> bool {
        return self.worker.pause();
    }

    /// # Errors
    /// Fails when the store gives an error.
    pub fn report(&self) -> Result<SendReport, StateError> {
        let mut failures = self.worker.failures().or_error()?;
        failures.truncate(MAX_REPORTED);
        let notes = self.worker.work().notes();
        return Ok(SendReport {
            conflicts: notes.conflicts.clone(),
            deletions_paused: notes.held,
            failures,
        });
    }

    /// Ends a `pause` that gave `true`.
    pub fn resume(&self) {
        self.worker.resume();
    }

    /// Sends again all that failed, also the changes given up.
    ///
    /// # Errors
    /// Fails when the store gives an error.
    pub fn retry(&self) -> Result<(), StateError> {
        return self.worker.retry();
    }

    /// Sends the changes for ever. The kernel invalidations of the conflicts go to `on_outcome`.
    pub async fn run<F>(
        self: Arc<Self>,
        on_outcome: F,
    ) -> !
    where
        F: Fn(ApplyOutcome) + Sync,
    {
        self.worker
            .run(|outcome| {
                if outcome != ApplyOutcome::default() {
                    on_outcome(outcome);
                }
            })
            .await;
    }

    /// Changes the number of deletions sent without confirmation.
    pub fn set_max_delete(
        &self,
        max: usize,
    ) {
        self.worker.work().max_delete.store(max, Ordering::Relaxed);
        self.wake();
    }

    /// Tells that the queue changed.
    pub fn wake(&self) {
        self.worker.wake();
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

/// The last deletion of the user, and when the uploader saw it.
#[derive(Clone, Copy)]
struct LastDeletion {
    id: ChangeId,
    seen_at: Instant,
}

/// What the uploader keeps in memory between two readings of the queue.
#[derive(Default)]
struct Notes {
    conflicts: Vec<LocalName>,
    held: Option<HeldDeletions>,
    last_deletion: Option<LastDeletion>,
}

/// The queue of the local changes.
struct UploadWork<R> {
    /// Woken when the deletions held back change: the daemon shows them.
    changed: Arc<Notify>,
    idle: Duration,
    /// Changed live by the preferences.
    max_delete: AtomicUsize,
    notes: Mutex<Notes>,
    sender: Sender<R>,
}

impl<R: RemoteDrive> UploadWork<R> {
    /// The deletions that can go: no item leaves the folder first, no request at work uses what it has.
    fn free_deletions(
        &self,
        deletions: Vec<pending_change::Deletion>,
        is_held: bool,
        store: &Store,
    ) -> Result<Vec<pending_change::Deletion>, StateError> {
        let in_use = self.in_use(store).or_error()?;
        return Ok(deletions
            .into_iter()
            .filter(|deletion| return deletion.is_ready && (deletion.is_confirmed || !is_held))
            .filter(|deletion| return !in_use.contains(&deletion.file_id))
            .collect());
    }

    /// The deletions held back by the safety limit.
    fn held(
        &self,
        deletions: &[pending_change::Deletion],
    ) -> Option<HeldDeletions> {
        return Some(HeldDeletions::of(deletions)).filter(|held| {
            return held.count > self.max_delete.load(Ordering::Relaxed);
        });
    }

    fn idle_since(&self) -> SystemTime {
        return SystemTime::now()
            .checked_sub(self.idle)
            .unwrap_or(SystemTime::UNIX_EPOCH);
    }

    /// The items of Drive that the requests at work use, and all the folders above them.
    fn in_use(
        &self,
        store: &Store,
    ) -> Result<HashSet<FileId>, StateError> {
        let mut requests = self.sender.in_use();
        for inode in requests.unanswered() {
            let is_waiting = store.has_change(inode).or_error()?;
            // The change went away: nothing sends its request again.
            if !is_waiting {
                requests.remove(inode);
            }
        }
        let items = requests.items();
        drop(requests);
        let mut found = HashSet::new();
        for item in items {
            found.extend(store.drive_lineage(&item).or_error()?);
        }
        return Ok(found);
    }

    fn note_held(
        &self,
        held: Option<HeldDeletions>,
    ) {
        let mut notes = self.notes();
        if notes.held == held {
            return;
        }
        notes.held = held;
        drop(notes);
        if held.is_some() {
            tracing::warn!("deletions paused: run `lokaldrive resume --confirm` to send them");
        }
        self.changed.notify_one();
    }

    fn notes(&self) -> MutexGuard<'_, Notes> {
        return self.notes.lock().unwrap_or_else(PoisonError::into_inner);
    }

    /// The time until the last deletion is idle. Before it, the safety limit does not see them all.
    fn settle_deletions(
        &self,
        deletions: &[pending_change::Deletion],
    ) -> Option<Duration> {
        let newest = deletions.last().map(|deletion| return deletion.id).or_none()?;
        let mut notes = self.notes();
        let last = notes
            .last_deletion
            .filter(|last| return last.id >= newest)
            .unwrap_or_else(|| {
                return LastDeletion {
                    id: newest,
                    seen_at: Instant::now(),
                };
            });
        notes.last_deletion = Some(last);
        drop(notes);
        return self
            .idle
            .checked_sub(last.seen_at.elapsed())
            .filter(|wait| return !wait.is_zero());
    }

    /// The full form of `job`, if it can still go: the user can have changed the item since the reading.
    fn start(
        &self,
        job: &QueuedChange,
    ) -> Result<Option<Box<dyn Change<R>>>, StateError> {
        return locked(&self.sender.store, |store| {
            match &job.target {
                ChangeTarget::Drive(file_id) => return self.start_deletion(file_id, job.id, store),
                ChangeTarget::Local(inode) => return self.start_local(*inode, job, store),
            }
        });
    }

    fn start_deletion(
        &self,
        file_id: &FileId,
        id: ChangeId,
        store: &Store,
    ) -> Result<Option<Box<dyn Change<R>>>, StateError> {
        let found = store.deletion(id).or_error()?;
        let is_held = store.unconfirmed_deletions().or_error()? > self.max_delete.load(Ordering::Relaxed);
        let free = self
            .free_deletions(
                found.into_iter().collect(),
                is_held,
                store,
            )
            .or_error()?;
        return Ok(
            free.first().map(|_| -> Box<dyn Change<R>> {
                return Box::new(Deletion {
                    file_id: file_id.clone(),
                });
            }),
        );
    }

    fn start_local(
        &self,
        inode: Inode,
        job: &QueuedChange,
        store: &Store,
    ) -> Result<Option<Box<dyn Change<R>>>, StateError> {
        let taken = self.taken(store).or_error()?;
        // An atomic save can give the change to another entry.
        let ready = store
            .ready_change(job.id, self.idle_since())
            .or_error()?
            .filter(|change| return change.node.inode == inode && !taken.contains(&inode));
        match &ready {
            None => {}
            Some(change) => self.sender.in_use().start(inode, change.drive_id()),
        }
        return Ok(
            ready.map(|change| -> Box<dyn Change<R>> {
                match job.action {
                    Action::Move => return Box::new(Move { node: change.node }),
                    Action::Upload => return Box::new(ContentUpload { change }),
                    Action::Create | Action::Delete => return Box::new(Creation { change }),
                }
            }),
        );
    }

    /// The entries whose item of Drive has a request at work for another entry, after an atomic save. Two
    /// requests at the same time could leave the older content on Drive.
    fn taken(
        &self,
        store: &Store,
    ) -> Result<HashSet<Inode>, StateError> {
        let running = self.sender.in_use().running();
        let mut found = HashSet::new();
        for RunningItem { file_id, inode } in running {
            let owner = store.owner_of(&file_id).or_error()?;
            found.extend(owner.filter(|other| return *other != inode));
        }
        return Ok(found);
    }
}

impl<R: RemoteDrive> Work for UploadWork<R> {
    type Job = QueuedChange;
    type Output = ApplyOutcome;

    fn connectivity(&self) -> &Connectivity {
        return self.sender.remote.connectivity();
    }

    fn fail(
        &self,
        is_refused: bool,
        job: &QueuedChange,
        reason: FailureReason,
    ) -> Result<bool, StateError> {
        return locked(&self.sender.store, |store| {
            return store.note_failure(job, is_refused, reason);
        });
    }

    fn forget_failures(&self) -> Result<(), StateError> {
        return locked(
            &self.sender.store,
            Store::forget_failures,
        );
    }

    fn given_up(&self) -> Result<Vec<ItemFailure>, StateError> {
        return locked(&self.sender.store, |store| {
            return store.given_up();
        });
    }

    fn ready(&self) -> Result<Ready<QueuedChange>, StateError> {
        return locked(&self.sender.store, |store| {
            let idle_since = self.idle_since();
            let deletions = store.deletions().or_error()?;
            let held = self.held(&deletions);
            let settling = self.settle_deletions(&deletions);
            let next_write = store.next_write(idle_since).or_error()?;
            let writing = next_write.and_then(WriteTime::time).map(|written_at| {
                // At most `idle`: the clock of the computer can go back.
                return written_at.duration_since(idle_since).unwrap_or_default().min(self.idle);
            });
            let taken = self.taken(store).or_error()?;
            let mut jobs = store.ready_changes(idle_since).or_error()?;
            jobs.retain(|job| return !matches!(job.target, ChangeTarget::Local(inode) if taken.contains(&inode)));
            // While the user deletes, the count can still grow: nothing goes, and nothing is asked.
            if settling.is_none() {
                self.note_held(held);
                let free = self.free_deletions(deletions, held.is_some(), store).or_error()?;
                jobs.extend(free.into_iter().map(QueuedChange::from));
                jobs.sort_by_key(|job| return job.id);
            }
            return Ok(Ready {
                jobs,
                next: settling.into_iter().chain(writing).min(),
            });
        });
    }

    async fn run(
        &self,
        job: &QueuedChange,
    ) -> Result<Option<ApplyOutcome>, Failure> {
        let started = self
            .start(job)
            .map_err(|error| return Failure::new(&error, FailureReason::LocalState))
            .or_error()?;
        let change = match started {
            None => return Ok(None),
            Some(change) => change,
        };
        let result = change.send(&self.sender).await;
        match &job.target {
            ChangeTarget::Drive(_) => {}
            ChangeTarget::Local(inode) => {
                let is_answered = !matches!(&result, Err(SendError::Remote(error)) if error.no_answer);
                self.sender.in_use().end(*inode, is_answered);
            }
        }
        match result {
            Err(error) => {
                tracing::debug!(name = job.name, "not sent: {error}");
                return error.failure().map_or(Ok(None), Err);
            }
            Ok(sent) => {
                let mut notes = self.notes();
                notes.conflicts.splice(0..0, sent.conflict);
                notes.conflicts.truncate(MAX_REPORTED);
                drop(notes);
                return Ok(Some(sent.outcome));
            }
        }
    }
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

#[cfg(test)]
mod tests;
