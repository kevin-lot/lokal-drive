//! Follows Drive: the changes made elsewhere, and the quota.
//! Each one is a task, so that a slow answer about the quota does not delay the changes.

use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;
use std::time::SystemTime;

use lokaldrive_core::api;
use lokaldrive_core::api::RemoteDrive as _;
use lokaldrive_core::connectivity::PassFailures;
use lokaldrive_core::connectivity::RetryDelay;
use lokaldrive_core::pins::PinKeeper;
use lokaldrive_core::store::ApplyOutcome;
use lokaldrive_core::store::Store;
use lokaldrive_core::store::locked;
use lokaldrive_core::sync::PullError;
use lokaldrive_core::sync::full_resync;
use lokaldrive_core::sync::poll_changes;
use lokaldrive_core::upload::Uploader;
use lokaldrive_exit::OrError as _;
use lokaldrive_fs::filesystem::Invalidator;
use lokaldrive_gdrive::files::DriveClient;
use tokio::sync::Notify;
use tokio::task;
use tokio::time;

use crate::dbus;
use crate::dbus::SyncFailure;
use crate::dbus::SyncState;
use crate::systemd;
use crate::tasks::Stop;
use crate::tasks::Task;

/// After a full resync that failed, the changes are polled, and the next full resync waits
/// this long: a resync that fails at each cycle would stop the polling of the changes.
const FULL_RESYNC_RETRY: Duration = Duration::from_hours(1);
/// While Drive cannot be reached, the poll comes this often: when the network comes back, the
/// uploads and the downloads start again soon, whatever the poll interval.
const OFFLINE_PROBE: Duration = Duration::from_secs(10);
/// The quota is read again after this many intervals of the poll.
const QUOTA_EVERY: u32 = 20;

/// Reads the changes of Drive, with a complete listing when one is due.
pub(crate) struct Poll {
    pub changed: Arc<Notify>,
    pub full_resync_interval: Duration,
    /// Read before every wait: the preferences may change it.
    pub interval_secs: Arc<AtomicU64>,
    pub invalidator: Invalidator<DriveClient>,
    pub keeper: Arc<PinKeeper<DriveClient>>,
    pub notifier: fuser::Notifier,
    pub remote: Arc<DriveClient>,
    pub state: Arc<Mutex<SyncState>>,
    pub store: Arc<Mutex<Store>>,
    pub uploader: Option<Arc<Uploader<DriveClient>>>,
}

impl Poll {
    async fn apply(
        &self,
        outcome: ApplyOutcome,
    ) -> Result<(), Stop> {
        if outcome == ApplyOutcome::default() {
            return Ok(());
        }
        tracing::info!(
            count = outcome.invalidations.len(),
            "remote changes applied"
        );
        let invalidator = self.invalidator.clone();
        let notifier = self.notifier.clone();
        // Kernel notifications are blocking writes to /dev/fuse.
        task::spawn_blocking(move || invalidator.apply(&notifier, &outcome))
            .await
            .map_err(|error| return Stop::crash(&error, self.name()))
            .or_error()?;
        // New or edited files may be in pinned folders.
        self.keeper.wake();
        // A change of Drive can give local work back to send: a restored item, a file removed there.
        match &self.uploader {
            None => {}
            Some(uploader) => uploader.wake(),
        }
        return Ok(());
    }

    /// A full resync when it is due, else a poll of the changes. A failed resync is followed
    /// by a poll in the same cycle, and is not tried again before `FULL_RESYNC_RETRY`.
    async fn fetch_changes(
        &self,
        due: bool,
        resync_failed_at: &mut Option<Instant>,
    ) -> Result<ApplyOutcome, PullError> {
        if !due {
            return poll_changes(&*self.remote, &self.store).await;
        }
        tracing::info!("full resync");
        match full_resync(&*self.remote, &self.store).await {
            Err(error) => {
                tracing::warn!("full resync failed, the changes are polled; next try in an hour: {error}");
                *resync_failed_at = Some(Instant::now());
                return poll_changes(&*self.remote, &self.store).await;
            }
            Ok(outcome) => {
                *resync_failed_at = None;
                return Ok(outcome);
            }
        }
    }

    /// One poll. It fails only when the local state or the daemon fails: Drive can fail at each poll.
    async fn pass(
        &self,
        resync_failed_at: &mut Option<Instant>,
    ) -> Result<(), Stop> {
        let last = locked(&self.store, |store| {
            return store.last_full_sync();
        })
        .map_err(Stop::state)
        .or_error()?;
        let due = full_resync_due(
            resync_failed_at.map(|at| return at.elapsed()),
            self.full_resync_interval,
            last,
            SystemTime::now(),
        );
        let result = self.fetch_changes(due, resync_failed_at).await;
        let online = self.remote.connectivity().is_online();
        record(&result, &self.state);
        self.changed.notify_one();
        let pending = locked(&self.store, |store| {
            return store.pending_stats();
        })
        .map_err(Stop::state)
        .or_error()?;
        let waiting = dbus::pending_count(&pending);
        let link = link_status(online);
        systemd::tell(&[sd_notify::NotifyState::Status(
            &format!("{link}, {waiting} local changes to send"),
        )]);
        match result {
            Err(_) => return Ok(()),
            Ok(outcome) => return self.apply(outcome).await,
        }
    }

    /// Waits for the interval of the preferences while Drive answers. Offline: `OFFLINE_PROBE`.
    async fn wait_for_next(&self) {
        let connectivity = self.remote.connectivity();
        if !connectivity.is_online() {
            time::sleep(OFFLINE_PROBE).await;
            return;
        }
        let interval = Duration::from_secs(self.interval_secs.load(Ordering::Relaxed));
        tokio::select! {
            () = time::sleep(interval) => {}
            // A request elsewhere found Drive out of reach: probe from now on.
            () = connectivity.offline() => {}
        }
    }
}

impl Task for Poll {
    fn name(&self) -> &'static str {
        return "poll";
    }

    async fn run(self) -> Option<Stop> {
        let mut resync_failed_at: Option<Instant> = None;
        loop {
            match self.pass(&mut resync_failed_at).await {
                Err(stop) => return Some(stop),
                Ok(()) => self.wait_for_next().await,
            }
        }
    }
}

/// Reads the space of the Drive, for the status and for the free space of the folder.
pub(crate) struct Quota {
    pub changed: Arc<Notify>,
    pub invalidator: Invalidator<DriveClient>,
    pub poll_interval_secs: Arc<AtomicU64>,
    pub remote: Arc<DriveClient>,
    pub value: Arc<Mutex<Option<api::Quota>>>,
}

impl Quota {
    async fn follow(self) -> ! {
        let mut delay = RetryDelay::default();
        // Only the network and the delay end the wait after a failure.
        let never = Notify::new();
        loop {
            match self.remote.quota().await {
                Err(error) => {
                    tracing::debug!("cannot read the quota: {error}");
                    let mut failures = PassFailures::default();
                    failures.add(error.no_answer);
                    self.remote
                        .connectivity()
                        .wait_for_retry(&mut delay, failures, &never)
                        .await;
                    continue;
                }
                Ok(quota) => {
                    *self.value.lock().unwrap_or_else(PoisonError::into_inner) = Some(quota);
                    self.invalidator.set_quota(quota);
                    self.changed.notify_one();
                }
            }
            delay.reset();
            let interval = Duration::from_secs(self.poll_interval_secs.load(Ordering::Relaxed));
            time::sleep(interval.saturating_mul(QUOTA_EVERY)).await;
        }
    }
}

impl Task for Quota {
    fn name(&self) -> &'static str {
        return "quota";
    }

    async fn run(self) -> Option<Stop> {
        self.follow().await;
    }
}

/// Whether a full resync is due: the last one is older than `interval`, or there is none.
/// A failed resync waits `FULL_RESYNC_RETRY`. A clock that went back does not start a resync.
fn full_resync_due(
    failed_ago: Option<Duration>,
    interval: Duration,
    last: Option<SystemTime>,
    now: SystemTime,
) -> bool {
    if failed_ago.is_some_and(|ago| return ago < FULL_RESYNC_RETRY) {
        return false;
    }
    return last.is_none_or(|last| {
        return now.duration_since(last).is_ok_and(|age| return age >= interval);
    });
}

/// The state of the network in the systemd status. An error answer of Drive is not offline.
const fn link_status(online: bool) -> &'static str {
    if online {
        return "online";
    }
    return "offline";
}

/// Keeps the result of a poll for the status. `Connectivity` logs the changes of the network.
fn record(
    result: &Result<ApplyOutcome, PullError>,
    state: &Mutex<SyncState>,
) {
    let mut state = state.lock().unwrap_or_else(PoisonError::into_inner);
    match result {
        Err(error) => {
            record_failure(error, &mut state);
            return;
        }
        Ok(_) => {}
    }
    state.last_sync = Some(SystemTime::now());
    state.last_error = None;
}

/// Each failure is logged once until it changes: an offline laptop or a revoked login fails at
/// every poll, and must not flood the log.
fn record_failure(
    error: &PullError,
    state: &mut SyncState,
) {
    let failure = SyncFailure {
        cause: error.remote_cause(),
        message: error.to_string(),
    };
    if state.last_error.as_ref() == Some(&failure) {
        return;
    }
    if error.is_transient() {
        tracing::warn!(
            "sync failed, will retry: {}",
            failure.message
        );
    }
    if !error.is_transient() {
        tracing::error!("sync failed: {}", failure.message);
    }
    state.last_error = Some(failure);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_full_resync_waits_before_the_next_try() {
        let day = Duration::from_hours(24);
        let now = SystemTime::now();
        let old = now - 2 * day;
        assert!(
            full_resync_due(None, day, None, now),
            "never done"
        );
        assert!(
            !full_resync_due(None, day, Some(now), now),
            "just done"
        );
        assert!(
            full_resync_due(None, day, Some(old), now),
            "older than the interval"
        );
        let ten_minutes = Duration::from_secs(600);
        assert!(
            !full_resync_due(Some(ten_minutes), day, Some(old), now),
            "failed just now"
        );
        assert!(full_resync_due(
            Some(2 * FULL_RESYNC_RETRY),
            day,
            Some(old),
            now
        ));
        assert!(
            !full_resync_due(None, day, Some(now + day), now),
            "clock went back"
        );
    }

    #[test]
    fn an_error_answer_of_drive_is_not_offline_in_the_status() {
        assert_eq!(link_status(true), "online");
        assert_eq!(link_status(false), "offline");
    }
}
