//! What the daemon tells systemd: its state, and that it still runs.

use std::time::Duration;

use tokio::time;

use crate::tasks::Stop;
use crate::tasks::Task;

/// Pings the watchdog from the async runtime: a stuck runtime gets the daemon restarted.
pub(crate) struct Watchdog {
    period: Duration,
}

impl Watchdog {
    /// `None` when systemd does not watch this process.
    pub(crate) fn new() -> Option<Self> {
        return sd_notify::watchdog_enabled().map(|period| return Self { period });
    }

    async fn ping(self) -> ! {
        let mut ticker = time::interval(self.period.checked_div(2).unwrap_or(self.period));
        loop {
            ticker.tick().await;
            tell(&[sd_notify::NotifyState::Watchdog]);
        }
    }
}

impl Task for Watchdog {
    fn name(&self) -> &'static str {
        return "watchdog";
    }

    async fn run(self) -> Option<Stop> {
        self.ping().await;
    }
}

/// Tells systemd about the daemon's state; a no-op outside systemd.
pub(crate) fn tell(states: &[sd_notify::NotifyState<'_>]) {
    match sd_notify::notify(states) {
        Err(error) => {
            tracing::debug!("cannot notify systemd: {error}");
        }
        Ok(()) => {}
    }
}
