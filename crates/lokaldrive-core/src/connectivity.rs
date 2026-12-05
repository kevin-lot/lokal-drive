//! Whether Drive can be reached, in one place for the whole daemon.
//! The remote sets it after each request. The uploader, the keeper and the poll wait on it.

use std::time::Duration;

use tokio::sync::{Notify, watch};
use tokio::time::Instant;

use crate::remote::RemoteError;

/// The first wait after a pass with failures, while Drive can be reached.
const FIRST_RETRY: Duration = Duration::from_secs(30);
/// The wait after a pass that lost the network and found it again: its failures came from the
/// network, so the delay does not grow. Not 0: a server that stays out of reach while the others
/// answer must not make a loop without a wait.
const LOST_RETRY: Duration = Duration::from_secs(10);
/// The longest wait: a failure that stays (Drive full, access refused) is tried again this often.
const MAX_RETRY: Duration = Duration::from_mins(15);
/// While offline, a request that a user waits for is tried again this often. Each try is also
/// a probe of the network.
const PROBE_STEP: Duration = Duration::from_secs(2);

/// Online or offline. A request with an answer from Drive sets online. A request without an
/// answer (no network, no DNS, a cut connection) sets offline.
#[derive(Debug)]
pub struct Connectivity {
    state: watch::Sender<State>,
}

impl Connectivity {
    #[must_use]
    pub fn is_online(&self) -> bool {
        self.state.borrow().online
    }

    /// The count of the losses of the network now. Taken before a pass: after the pass,
    /// [`Self::wait_for_retry`] sees whether the pass lost the network.
    #[must_use]
    pub fn mark(&self) -> Mark {
        Mark {
            losses: self.state.borrow().losses,
        }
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
        let lost = self.state.send_if_modified(|state| {
            if !state.online {
                return false;
            }
            state.losses += 1;
            state.online = false;
            true
        });
        if lost {
            tracing::warn!("Drive cannot be reached: offline");
        }
    }

    pub fn set_online(&self) {
        if self
            .state
            .send_if_modified(|state| !std::mem::replace(&mut state.online, true))
        {
            tracing::info!("back online");
        }
    }

    /// After `error` on a request that a user waits for: waits for the return of the network,
    /// or for `PROBE_STEP`, but not after `deadline`. Returns whether a new try is worth it:
    /// only when Drive did not answer.
    pub async fn wait_before_retry(&self, deadline: Instant, error: &RemoteError) -> bool {
        if !error.no_answer || Instant::now() >= deadline {
            return false;
        }
        let step = (Instant::now() + PROBE_STEP).min(deadline);
        tokio::select! {
            () = self.online() => {}
            () = tokio::time::sleep_until(step) => {}
        }
        true
    }

    /// Waits before the next pass of a loop, and tells what ended the wait. `mark`: taken
    /// before the pass. After a pass without failures: a wake-up. After failures:
    /// - offline: the return of the network, or a wake-up;
    /// - the pass lost the network and found it again: `LOST_RETRY`, or a wake-up;
    /// - else: `delay`, a loss and a return of the network, or a wake-up.
    pub async fn wait_for_retry(
        &self,
        delay: &mut RetryDelay,
        failed: bool,
        mark: Mark,
        wake: &Notify,
    ) -> Resume {
        if !failed {
            delay.reset();
            wake.notified().await;
            return Resume::WakeUp;
        }
        // Subscribed before the check: a change after the check is not lost.
        let changes = self.state.subscribe();
        let state = *changes.borrow();
        let wait = match (state.online, state.losses == mark.losses) {
            // Only the return of the network or a wake-up ends the wait.
            (false, _) => None,
            (true, false) => Some(LOST_RETRY),
            (true, true) => Some(delay.next_wait()),
        };
        let timer = async {
            match wait {
                None => std::future::pending().await,
                Some(wait) => tokio::time::sleep(wait).await,
            }
        };
        tokio::select! {
            () = back_online(changes) => Resume::Network,
            () = timer => Resume::Delay,
            () = wake.notified() => Resume::WakeUp,
        }
    }

    async fn wait_for(&self, online: bool) {
        let mut receiver = self.state.subscribe();
        // `Err`: the sender is gone, so the state does not change any more.
        let _ = receiver.wait_for(|state| state.online == online).await;
    }
}

impl Default for Connectivity {
    /// Online until a request says otherwise.
    fn default() -> Self {
        Self {
            state: watch::Sender::new(State {
                losses: 0,
                online: true,
            }),
        }
    }
}

/// The count of the losses of the network at a moment: see [`Connectivity::mark`].
#[derive(Clone, Copy, Debug)]
pub struct Mark {
    losses: u64,
}

/// What ended a wait of [`Connectivity::wait_for_retry`].
#[derive(Debug, PartialEq, Eq)]
pub enum Resume {
    Delay,
    Network,
    WakeUp,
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
        wait
    }

    pub fn reset(&mut self) {
        self.next = FIRST_RETRY;
    }
}

impl Default for RetryDelay {
    fn default() -> Self {
        Self { next: FIRST_RETRY }
    }
}

#[derive(Clone, Copy, Debug)]
struct State {
    /// The count of the changes from online to offline.
    losses: u64,
    online: bool,
}

/// Waits until Drive is out of reach, then back. Out of reach now: only the return.
async fn back_online(mut changes: watch::Receiver<State>) {
    // `Err`: the sender is gone, so the state does not change any more.
    let lost = changes.wait_for(|state| !state.online).await.is_ok();
    if lost && changes.wait_for(|state| state.online).await.is_ok() {
        return;
    }
    std::future::pending::<()>().await;
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    #[tokio::test]
    async fn a_failed_pass_while_offline_waits_for_the_network() {
        let connectivity = Arc::new(Connectivity::default());
        let mark = connectivity.mark();
        connectivity.set_offline();
        let wake = Arc::new(Notify::new());
        let waiting = {
            let connectivity = Arc::clone(&connectivity);
            let wake = Arc::clone(&wake);
            tokio::spawn(async move {
                let mut delay = RetryDelay::default();
                connectivity
                    .wait_for_retry(&mut delay, true, mark, &wake)
                    .await
            })
        };
        tokio::task::yield_now().await;
        assert!(!waiting.is_finished());
        connectivity.set_online();
        let resume = tokio::time::timeout(Duration::from_secs(5), waiting)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(resume, Resume::Network);
    }

    #[tokio::test]
    async fn a_failed_pass_while_online_doubles_the_delay() {
        let connectivity = Connectivity::default();
        let wake = Notify::new();
        wake.notify_one();
        let mut delay = RetryDelay::default();
        let resume = connectivity
            .wait_for_retry(&mut delay, true, connectivity.mark(), &wake)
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
            .wait_for_retry(&mut delay, true, connectivity.mark(), &Notify::new())
            .await;
        assert_eq!(resume, Resume::Delay);
        assert_eq!(started.elapsed(), FIRST_RETRY);
    }

    #[tokio::test(start_paused = true)]
    async fn a_loss_and_a_return_of_the_network_end_the_delay() {
        let connectivity = Arc::new(Connectivity::default());
        let waiting = {
            let connectivity = Arc::clone(&connectivity);
            tokio::spawn(async move {
                let mut delay = RetryDelay::default();
                connectivity
                    .wait_for_retry(&mut delay, true, connectivity.mark(), &Notify::new())
                    .await
            })
        };
        tokio::time::sleep(Duration::from_secs(1)).await;
        connectivity.set_offline();
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(!waiting.is_finished());
        let returned = Instant::now();
        connectivity.set_online();
        assert_eq!(waiting.await.unwrap(), Resume::Network);
        // The paused clock moves only when every task waits for a timer: the delay did not end.
        assert_eq!(returned.elapsed(), Duration::ZERO);
    }

    #[tokio::test(start_paused = true)]
    async fn a_pass_that_lost_the_network_waits_without_a_longer_delay() {
        let connectivity = Connectivity::default();
        let mark = connectivity.mark();
        connectivity.set_offline();
        connectivity.set_online();
        let mut delay = RetryDelay::default();
        delay.next_wait();
        let started = Instant::now();
        let resume = connectivity
            .wait_for_retry(&mut delay, true, mark, &Notify::new())
            .await;
        assert_eq!(resume, Resume::Delay);
        assert_eq!(started.elapsed(), LOST_RETRY);
        assert_eq!(delay.next_wait(), FIRST_RETRY * 2);
    }

    #[tokio::test]
    async fn a_user_request_is_tried_again_only_without_an_answer() {
        let connectivity = Connectivity::default();
        let deadline = Instant::now() + Duration::from_secs(15);
        let answer = RemoteError::transient("server error");
        assert!(!connectivity.wait_before_retry(deadline, &answer).await);
        let no_answer = RemoteError::no_answer("network unreachable");
        assert!(
            !connectivity
                .wait_before_retry(Instant::now(), &no_answer)
                .await
        );
        // Back online after the failure: a new try at once.
        assert!(connectivity.wait_before_retry(deadline, &no_answer).await);
    }

    #[tokio::test(start_paused = true)]
    async fn a_user_request_while_offline_is_tried_again_after_a_probe_step() {
        let connectivity = Connectivity::default();
        connectivity.set_offline();
        let started = Instant::now();
        let deadline = started + Duration::from_secs(15);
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
            .wait_for_retry(&mut delay, false, connectivity.mark(), &wake)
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
        let waits: Vec<u64> = (0..7).map(|_| delay.next_wait().as_secs()).collect();
        assert_eq!(waits, [30, 60, 120, 240, 480, 900, 900]);
        delay.reset();
        assert_eq!(delay.next_wait(), FIRST_RETRY);
    }
}
