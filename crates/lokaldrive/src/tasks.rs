//! The tasks of the daemon, from the mount to the stop. A task that panics is a reason to restart:
//! without this, the daemon looks healthy and a part of its work is not done.

use std::collections::HashMap;
use std::future;
use std::time::Duration;

use lokaldrive_api::RestartCause;
use lokaldrive_core::store::failure::StateError;
use tokio::task;
use tokio::task::JoinError;
use tokio::task::JoinSet;
use tokio::time;

use crate::mount::MountError;

/// The end of the tasks gets this long: systemd kills a daemon that does not stop.
const STOP_LIMIT: Duration = Duration::from_secs(5);

/// A part of the daemon that runs until the stop.
pub(crate) trait Task: Send + 'static {
    /// For the log.
    fn name(&self) -> &'static str;

    /// Gives a reason to stop the daemon, or `None` when the work is done and the daemon goes on.
    fn run(self) -> impl Future<Output = Option<Stop>> + Send;
}

/// Why the daemon starts again. It waits for a folder that nothing uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Restart {
    /// The session bus closed: no client can reach the daemon.
    BusClosed,
    /// This task panicked.
    Crashed(&'static str),
    /// A new version is installed.
    Upgraded,
}

impl Restart {
    /// What the clients of the daemon know.
    pub(crate) const fn cause(self) -> RestartCause {
        match self {
            Self::BusClosed | Self::Crashed(_) => return RestartCause::Failure,
            Self::Upgraded => return RestartCause::Upgrade,
        }
    }
}

/// Why the daemon stops.
#[derive(Debug)]
pub(crate) enum Stop {
    /// Something else unmounted the folder.
    Ejected,
    /// The daemon cannot work.
    Failed(MountError),
    /// Not at once: the open files must not be cut.
    Restart(Restart),
    /// Ctrl+C, or the stop of systemd.
    Signal,
}

impl Stop {
    /// `task` panicked.
    pub(crate) fn crash(
        error: &JoinError,
        task: &'static str,
    ) -> Self {
        tracing::error!("the task {task} stopped: {error}");
        return Self::Restart(Restart::Crashed(task));
    }

    /// The local state cannot be read.
    pub(crate) const fn state(error: StateError) -> Self {
        return Self::Failed(MountError::Store(error));
    }
}

/// The tasks that run.
#[derive(Default)]
pub(crate) struct Tasks {
    names: HashMap<task::Id, &'static str>,
    running: JoinSet<Option<Stop>>,
}

impl Tasks {
    /// The next reason to stop. It waits for ever when no task gives one.
    pub(crate) async fn next_stop(&mut self) -> Stop {
        while let Some(ended) = self.running.join_next_with_id().await {
            let stop = match ended {
                Err(error) => {
                    let task = self.names.remove(&error.id()).unwrap_or("unknown");
                    Some(Stop::crash(&error, task))
                }
                Ok((id, stop)) => {
                    self.names.remove(&id);
                    stop
                }
            };
            match stop {
                None => {}
                Some(stop) => return stop,
            }
        }
        return future::pending().await;
    }

    pub(crate) fn start(
        &mut self,
        task: impl Task,
    ) {
        let name = task.name();
        let handle = self.running.spawn(task.run());
        self.names.insert(handle.id(), name);
    }

    /// Stops all the tasks, and waits for their end: none works on a folder that goes away.
    pub(crate) async fn stop(mut self) {
        if time::timeout(STOP_LIMIT, self.running.shutdown()).await.is_err() {
            tracing::warn!("a task does not stop: the daemon stops without it");
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
    use std::sync::atomic::Ordering;

    use super::*;

    /// A task that ends with `end`.
    struct Ending<F>(F);

    impl<F> Task for Ending<F>
    where
        F: FnOnce() -> Option<Stop> + Send + 'static,
    {
        fn name(&self) -> &'static str {
            return "ending";
        }

        async fn run(self) -> Option<Stop> {
            return (self.0)();
        }
    }

    /// A task that never ends, and tells when it is dropped.
    struct Endless(Arc<AtomicBool>);

    impl Drop for Endless {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
        }
    }

    impl Task for Endless {
        fn name(&self) -> &'static str {
            return "endless";
        }

        async fn run(self) -> Option<Stop> {
            return future::pending().await;
        }
    }

    #[tokio::test]
    async fn a_task_that_panics_restarts_the_daemon() {
        let mut tasks = Tasks::default();
        tasks.start(Endless(Arc::default()));
        tasks.start(Ending(|| panic!("a bug")));
        let stop = tasks.next_stop().await;
        assert!(
            matches!(
                stop,
                Stop::Restart(Restart::Crashed("ending"))
            ),
            "{stop:?}"
        );
    }

    #[tokio::test]
    async fn a_task_that_is_done_does_not_stop_the_daemon() {
        let mut tasks = Tasks::default();
        tasks.start(Ending(|| return None));
        let waited = time::timeout(
            Duration::from_millis(50),
            tasks.next_stop(),
        )
        .await;
        assert!(waited.is_err(), "no reason to stop");

        tasks.start(Ending(|| return Some(Stop::Signal)));
        let stop = tasks.next_stop().await;
        assert!(matches!(stop, Stop::Signal), "{stop:?}");
    }

    #[tokio::test]
    async fn the_stop_waits_for_the_end_of_the_tasks() {
        let ended = Arc::new(AtomicBool::new(false));
        let mut tasks = Tasks::default();
        tasks.start(Endless(Arc::clone(&ended)));
        tasks.stop().await;
        assert!(ended.load(Ordering::Acquire));
    }
}
