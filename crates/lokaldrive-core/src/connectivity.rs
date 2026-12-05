//! Whether Drive can be reached, in one place for the whole daemon.
//! The remote sets it after each request. The uploader, the keeper and the poll wait on it.

use std::time::Duration;

use tokio::sync::{Notify, watch};

/// The first wait after a pass with failures, while Drive can be reached.
const FIRST_RETRY: Duration = Duration::from_secs(30);
/// The longest wait: a failure that stays (Drive full, access refused) is tried again this often.
const MAX_RETRY: Duration = Duration::from_mins(15);

/// Online or offline. A request with an answer from Drive sets online. A request without an
/// answer (no network, no DNS, a cut connection) sets offline.
#[derive(Debug)]
pub struct Connectivity {
    online: watch::Sender<bool>,
}

impl Connectivity {
    #[must_use]
    pub fn is_online(&self) -> bool {
        *self.online.borrow()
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
            .send_if_modified(|online| std::mem::replace(online, false))
        {
            tracing::warn!("Drive cannot be reached: offline");
        }
    }

    pub fn set_online(&self) {
        if self
            .online
            .send_if_modified(|online| !std::mem::replace(online, true))
        {
            tracing::info!("back online");
        }
    }

    /// Waits before the next pass of a loop. After a pass without failures: a wake-up. After
    /// failures while offline: the return of the network. Else: `delay`, or a wake-up.
    pub async fn wait_for_retry(&self, delay: &mut RetryDelay, failed: bool, wake: &Notify) {
        if !failed {
            delay.reset();
            wake.notified().await;
            return;
        }
        if !self.is_online() {
            tokio::select! {
                () = self.online() => {}
                () = wake.notified() => {}
            }
            return;
        }
        let wait = delay.next_wait();
        tokio::select! {
            () = tokio::time::sleep(wait) => {}
            () = wake.notified() => {}
        }
    }

    async fn wait_for(&self, online: bool) {
        let mut receiver = self.online.subscribe();
        // `Err`: the sender is gone, so the state does not change any more.
        let _ = receiver.wait_for(|state| *state == online).await;
    }
}

impl Default for Connectivity {
    /// Online until a request says otherwise.
    fn default() -> Self {
        Self {
            online: watch::Sender::new(true),
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_failed_pass_while_offline_waits_for_the_network() {
        let connectivity = std::sync::Arc::new(Connectivity::default());
        connectivity.set_offline();
        let wake = std::sync::Arc::new(Notify::new());
        let waiting = {
            let connectivity = std::sync::Arc::clone(&connectivity);
            let wake = std::sync::Arc::clone(&wake);
            tokio::spawn(async move {
                let mut delay = RetryDelay::default();
                connectivity.wait_for_retry(&mut delay, true, &wake).await;
            })
        };
        tokio::task::yield_now().await;
        assert!(!waiting.is_finished());
        connectivity.set_online();
        tokio::time::timeout(Duration::from_secs(5), waiting)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn a_failed_pass_while_online_doubles_the_delay() {
        let connectivity = Connectivity::default();
        let wake = Notify::new();
        wake.notify_one();
        let mut delay = RetryDelay::default();
        connectivity.wait_for_retry(&mut delay, true, &wake).await;
        assert_eq!(delay.next_wait(), FIRST_RETRY * 2);
    }

    #[tokio::test]
    async fn a_wake_up_ends_the_wait_of_a_pass_without_failures() {
        let connectivity = Connectivity::default();
        let wake = Notify::new();
        wake.notify_one();
        let mut delay = RetryDelay::default();
        delay.next_wait();
        connectivity.wait_for_retry(&mut delay, false, &wake).await;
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
