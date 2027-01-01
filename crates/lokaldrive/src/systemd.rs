//! What the daemon tells systemd: its state, and that it still runs.

use std::sync::Arc;
use std::time::Duration;

use lokaldrive_api::Link;
use lokaldrive_api::Status;
use tokio::sync::watch;
use tokio::time;

use crate::tasks::Stop;
use crate::tasks::Task;

/// Keeps the text of `systemctl status` up to date.
pub(crate) struct ServiceText {
    pub status: watch::Receiver<Arc<Status>>,
}

impl Task for ServiceText {
    fn name(&self) -> &'static str {
        return "service text";
    }

    async fn run(mut self) -> Option<Stop> {
        let mut told = String::new();
        while self.status.changed().await.is_ok() {
            let text = service_text(&self.status.borrow_and_update());
            if text == told {
                continue;
            }
            tell(&[sd_notify::NotifyState::Status(&text)]);
            told = text;
        }
        return None;
    }
}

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

fn service_text(status: &Status) -> String {
    let link = match status.link() {
        Link::Expired => "Google login expired",
        Link::Offline => "offline",
        Link::Online => "online",
        Link::Waiting => "waiting for the keyring",
    };
    return format!(
        "{link}, {} local changes to send",
        status.pending()
    );
}

#[cfg(test)]
mod tests {
    use lokaldrive_api::Login;

    use super::*;

    #[test]
    fn the_text_tells_the_link_and_the_changes() {
        let waiting = Status {
            login: Login::Waiting,
            pending_uploads: 2,
            ..Status::default()
        };
        assert_eq!(
            service_text(&waiting),
            "waiting for the keyring, 2 local changes to send"
        );
    }
}
