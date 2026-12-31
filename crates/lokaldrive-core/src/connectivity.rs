//! Whether Drive can be reached, in one place for the whole daemon.
//! The remote sets it after each request. The uploader, the keeper and the poll wait on it.

use std::future;
use std::mem;
use std::time::Duration;

use tokio::sync::Notify;
use tokio::sync::watch;
use tokio::time;
use tokio::time::Instant;

use crate::api::RemoteError;

/// The first wait after a pass with failures, while Drive can be reached.
const FIRST_RETRY: Duration = Duration::from_secs(30);
/// The wait after a pass with a failure without answer, when Drive answers again. Not 0: a
/// server out of reach while the others answer must not make a loop without a wait.
const LOST_RETRY: Duration = Duration::from_secs(10);
/// The longest wait: a failure that stays (Drive full, access refused) is tried again this often.
const MAX_RETRY: Duration = Duration::from_mins(15);
/// While offline, a request that a user waits for is tried again this often. Each try is also
/// a probe of the network.
const PROBE_STEP: Duration = Duration::from_secs(2);

/// The failures of a pass, for [`Connectivity::wait_for_retry`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PassFailures {
    /// Each failure had an answer from Drive, or came from this device.
    Answered,
    #[default]
    Clean,
    /// At least one request got no answer from Drive.
    NoAnswer,
}

impl PassFailures {
    /// Adds a failure. `no_answer`: Drive did not answer its request.
    pub fn add(
        &mut self,
        no_answer: bool,
    ) {
        if no_answer {
            *self = Self::NoAnswer;
            return;
        }
        if *self == Self::Clean {
            *self = Self::Answered;
        }
    }
}

/// What ended a wait of [`Connectivity::wait_for_retry`].
#[derive(Debug, PartialEq, Eq)]
pub enum Resume {
    Delay,
    Network,
    WakeUp,
}

/// Online or offline. A request with an answer from Drive sets online. A request without an
/// answer (no network, no DNS, a cut connection) sets offline.
#[derive(Debug)]
pub struct Connectivity {
    online: watch::Sender<bool>,
}

impl Connectivity {
    #[must_use = "it only reads the state of the connection"]
    pub fn is_online(&self) -> bool {
        return *self.online.borrow();
    }

    /// Waits until a request finds Drive out of reach. Returns at once when it is.
    pub async fn offline(&self) {
        self.wait_for(false).await;
    }

    /// Waits until Drive can be reached. Returns at once when it can.
    pub async fn online(&self) {
        self.wait_for(true).await;
    }

    pub fn set_offline(&self) {
        if self
            .online
            .send_if_modified(|online| return mem::replace(online, false))
        {
            tracing::warn!("Drive cannot be reached: offline");
        }
    }

    pub fn set_online(&self) {
        if self
            .online
            .send_if_modified(|online| return !mem::replace(online, true))
        {
            tracing::info!("back online");
        }
    }

    /// Follows the changes of the state, for the status that the daemon shows.
    #[must_use = "the changes come only through this receiver"]
    pub fn subscribe(&self) -> watch::Receiver<bool> {
        return self.online.subscribe();
    }

    /// After `error` on a request that a user waits for: waits for the network, at most
    /// `PROBE_STEP` and until `deadline`. Returns whether a new try is worth it.
    pub async fn wait_before_retry(
        &self,
        deadline: Instant,
        error: &RemoteError,
    ) -> bool {
        if !error.no_answer || Instant::now() >= deadline {
            return false;
        }
        let step = after(PROBE_STEP).min(deadline);
        tokio::select! {
            () = self.online() => {}
            () = time::sleep_until(step) => {}
        }
        return true;
    }

    /// Waits before the next pass of a loop, as `failures` and the network tell. A wake-up and
    /// a return of the network also end the wait. Returns what ended it.
    pub async fn wait_for_retry(
        &self,
        delay: &mut RetryDelay,
        failures: PassFailures,
        wake: &Notify,
    ) -> Resume {
        // Subscribed before the check: a change after the check is not lost.
        let changes = self.online.subscribe();
        let online = *changes.borrow();
        let wait = match (failures, online) {
            (PassFailures::Answered, true) => Some(delay.next_wait()),
            (PassFailures::Clean, _) => {
                delay.reset();
                wake.notified().await;
                return Resume::WakeUp;
            }
            // The network failed, and Drive answers again: the delay does not grow.
            (PassFailures::NoAnswer, true) => Some(LOST_RETRY),
            // Only the return of the network or a wake-up ends the wait.
            (_, false) => None,
        };
        let timer = async {
            match wait {
                None => future::pending().await,
                Some(wait) => time::sleep(wait).await,
            }
        };
        return tokio::select! {
            () = back_online(changes, online) => Resume::Network,
            () = timer => Resume::Delay,
            () = wake.notified() => Resume::WakeUp,
        };
    }

    async fn wait_for(
        &self,
        online: bool,
    ) {
        let mut receiver = self.online.subscribe();
        if receiver.wait_for(|state| return *state == online).await.is_err() {
            // The sender is gone, so the state does not change any more.
            tracing::debug!("the state of the network has no sender");
        }
    }
}

impl Default for Connectivity {
    /// Online until a request says otherwise.
    fn default() -> Self {
        return Self {
            online: watch::Sender::new(true),
        };
    }
}

/// An item that a pass could not send or download. The order of the fields sorts the reports: by
/// name, then by message.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct ItemFailure {
    pub name: String,
    pub message: String,
}

impl ItemFailure {
    /// The failure of a pass that cannot read or write the local state: it has no item.
    pub(crate) fn of_local_state<E>(error: &E) -> Self
    where
        E: ToString,
    {
        return Self {
            name: "(local state)".to_owned(),
            message: error.to_string(),
        };
    }
}

/// The wait after a pass with failures while Drive can be reached. It doubles after each pass
/// with failures, up to `MAX_RETRY`, and starts again at `FIRST_RETRY` after a pass without.
#[derive(Debug)]
pub struct RetryDelay {
    next: Duration,
}

impl RetryDelay {
    /// The wait to use now. The next one is twice as long.
    pub fn next_wait(&mut self) -> Duration {
        let wait = self.next;
        self.next = self.next.saturating_mul(2).min(MAX_RETRY);
        return wait;
    }

    pub const fn reset(&mut self) {
        self.next = FIRST_RETRY;
    }
}

impl Default for RetryDelay {
    fn default() -> Self {
        return Self { next: FIRST_RETRY };
    }
}

/// The moment `wait` after now.
pub(crate) fn after(wait: Duration) -> Instant {
    let now = Instant::now();
    return now.checked_add(wait).unwrap_or(now);
}

/// Waits until Drive is out of reach, then back. `was_online`: the state that the caller read. Out
/// of reach then: only the return, also when it came before this call.
async fn back_online(
    mut changes: watch::Receiver<bool>,
    was_online: bool,
) {
    // `Err`: the sender is gone, so the state does not change any more.
    let lost = !was_online || changes.wait_for(|online| return !*online).await.is_ok();
    if lost && changes.wait_for(|online| return *online).await.is_ok() {
        return;
    }
    future::pending::<()>().await;
}

#[cfg(test)]
mod tests {
    use std::iter;
    use std::sync::Arc;

    use tokio::task;

    use super::*;

    #[tokio::test]
    async fn a_failed_pass_while_offline_waits_for_the_network() {
        let connectivity = Arc::new(Connectivity::default());
        connectivity.set_offline();
        let wake = Arc::new(Notify::new());
        let waiting = {
            let connectivity = Arc::clone(&connectivity);
            let wake = Arc::clone(&wake);
            tokio::spawn(async move {
                let mut delay = RetryDelay::default();
                return connectivity
                    .wait_for_retry(
                        &mut delay,
                        PassFailures::NoAnswer,
                        &wake,
                    )
                    .await;
            })
        };
        task::yield_now().await;
        assert!(!waiting.is_finished());
        connectivity.set_online();
        let resume = time::timeout(Duration::from_secs(5), waiting).await.unwrap().unwrap();
        assert_eq!(resume, Resume::Network);
    }

    #[tokio::test]
    async fn a_failed_pass_while_online_doubles_the_delay() {
        let connectivity = Connectivity::default();
        let wake = Notify::new();
        wake.notify_one();
        let mut delay = RetryDelay::default();
        let resume = connectivity
            .wait_for_retry(
                &mut delay,
                PassFailures::Answered,
                &wake,
            )
            .await;
        assert_eq!(resume, Resume::WakeUp);
        assert_eq!(delay.next_wait(), FIRST_RETRY * 2);
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_pass_while_online_waits_for_its_delay() {
        let connectivity = Connectivity::default();
        let mut delay = RetryDelay::default();
        let started = Instant::now();
        let resume = connectivity
            .wait_for_retry(
                &mut delay,
                PassFailures::Answered,
                &Notify::new(),
            )
            .await;
        assert_eq!(resume, Resume::Delay);
        assert_eq!(started.elapsed(), FIRST_RETRY);
    }

    #[test]
    fn a_failure_without_answer_marks_the_whole_pass() {
        let mut failures = PassFailures::default();
        failures.add(false);
        assert_eq!(failures, PassFailures::Answered);
        failures.add(true);
        failures.add(false);
        assert_eq!(failures, PassFailures::NoAnswer);
    }

    #[tokio::test(start_paused = true)]
    async fn a_failure_without_answer_when_drive_answers_again_keeps_the_delay() {
        let connectivity = Connectivity::default();
        let mut delay = RetryDelay::default();
        delay.next_wait();
        let started = Instant::now();
        let resume = connectivity
            .wait_for_retry(
                &mut delay,
                PassFailures::NoAnswer,
                &Notify::new(),
            )
            .await;
        assert_eq!(resume, Resume::Delay);
        assert_eq!(started.elapsed(), LOST_RETRY);
        assert_eq!(delay.next_wait(), FIRST_RETRY * 2);
    }

    #[tokio::test(start_paused = true)]
    async fn a_loss_and_a_return_of_the_network_end_the_delay() {
        let connectivity = Arc::new(Connectivity::default());
        let waiting = {
            let connectivity = Arc::clone(&connectivity);
            tokio::spawn(async move {
                let mut delay = RetryDelay::default();
                return connectivity
                    .wait_for_retry(
                        &mut delay,
                        PassFailures::Answered,
                        &Notify::new(),
                    )
                    .await;
            })
        };
        time::sleep(Duration::from_secs(1)).await;
        connectivity.set_offline();
        time::sleep(Duration::from_secs(1)).await;
        assert!(!waiting.is_finished());
        let returned = Instant::now();
        connectivity.set_online();
        assert_eq!(waiting.await.unwrap(), Resume::Network);
        // The paused clock moves only when every task waits for a timer: the delay did not end.
        assert_eq!(returned.elapsed(), Duration::ZERO);
    }

    #[tokio::test]
    async fn a_return_of_the_network_before_the_wait_is_not_lost() {
        let connectivity = Connectivity::default();
        connectivity.set_offline();
        let changes = connectivity.subscribe();
        let online = connectivity.is_online();
        connectivity.set_online();
        time::timeout(
            Duration::from_secs(5),
            back_online(changes, online),
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn a_user_request_is_tried_again_only_without_an_answer() {
        let connectivity = Connectivity::default();
        let deadline = after(Duration::from_secs(15));
        let answer = RemoteError::transient("server error");
        assert!(!connectivity.wait_before_retry(deadline, &answer).await);
        let no_answer = RemoteError::no_answer("network unreachable");
        assert!(!connectivity.wait_before_retry(Instant::now(), &no_answer).await);
        // Back online after the failure: a new try at once.
        assert!(connectivity.wait_before_retry(deadline, &no_answer).await);
    }

    #[tokio::test(start_paused = true)]
    async fn a_user_request_while_offline_is_tried_again_after_a_probe_step() {
        let connectivity = Connectivity::default();
        connectivity.set_offline();
        let started = Instant::now();
        let deadline = after(Duration::from_secs(15));
        let error = RemoteError::no_answer("network unreachable");
        assert!(connectivity.wait_before_retry(deadline, &error).await);
        assert_eq!(started.elapsed(), PROBE_STEP);
    }

    #[tokio::test]
    async fn a_wake_up_ends_the_wait_of_a_pass_without_failures() {
        let connectivity = Connectivity::default();
        let wake = Notify::new();
        wake.notify_one();
        let mut delay = RetryDelay::default();
        delay.next_wait();
        let resume = connectivity
            .wait_for_retry(&mut delay, PassFailures::Clean, &wake)
            .await;
        assert_eq!(resume, Resume::WakeUp);
        assert_eq!(delay.next_wait(), FIRST_RETRY);
    }

    #[tokio::test]
    async fn online_and_offline_return_at_once_in_their_state() {
        let connectivity = Connectivity::default();
        connectivity.online().await;
        connectivity.set_offline();
        assert!(!connectivity.is_online());
        connectivity.offline().await;
        connectivity.set_online();
        assert!(connectivity.is_online());
    }

    #[test]
    fn the_retry_delay_doubles_up_to_its_limit_and_starts_again() {
        let mut delay = RetryDelay::default();
        let waits: Vec<u64> = iter::repeat_with(|| return delay.next_wait().as_secs())
            .take(7)
            .collect();
        assert_eq!(waits, [30, 60, 120, 240, 480, 900, 900]);
        delay.reset();
        assert_eq!(delay.next_wait(), FIRST_RETRY);
    }
}
