//! Does the jobs of a queue, some at the same time. A free place takes the oldest job that can start:
//! a job never waits for a list to end. The uploader and the keeper of the kept files have one each.

use std::collections::HashMap;
use std::future;
use std::hash::Hash;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::PoisonError;
use std::time::Duration;

use futures_util::stream::FuturesUnordered;
use futures_util::stream::StreamExt as _;
use lokaldrive_exit::OrError as _;
use lokaldrive_exit::OrNone as _;
use tokio::sync::Notify;
use tokio::sync::watch;
use tokio::time;
use tokio::time::Instant;

use crate::connectivity::Connectivity;
use crate::connectivity::LOST_RETRY;
use crate::connectivity::MAX_RETRY;
use crate::connectivity::RetryDelay;
use crate::diagnosis::Failure;
use crate::diagnosis::FailureReason;
use crate::diagnosis::ItemFailure;
use crate::diagnosis::Scope;
use crate::store::failure::StateError;

/// A content above this size is large: it can take minutes.
const LARGE: u64 = 16 << 20;

/// One thing to do. Two values of the same job are equal until the user changes the item.
pub trait Job: Clone + PartialEq + Send {
    type Id: Clone + Eq + Hash + Send;
    /// The item that the job changes: two jobs never change it at the same time.
    type Target: Clone + Eq + Hash + Send;

    fn id(&self) -> Self::Id;

    /// The name for the user.
    fn name(&self) -> String;

    /// The bytes of the content that it sends or receives. `None` without a content.
    fn size(&self) -> Option<u64>;

    fn target(&self) -> Self::Target;
}

/// A queue, and how to do its jobs.
pub trait Work: Send + Sync {
    type Job: Job;
    /// What a job gives to the daemon.
    type Output: Send;

    fn connectivity(&self) -> &Connectivity;

    /// Notes a failure of `job`. Gives whether it is given up: at once when it `is_refused`, else
    /// after the last attempt. `ready` then leaves it out, until the item changes or a new try.
    ///
    /// # Errors
    /// Fails when the store gives an error.
    fn fail(
        &self,
        is_refused: bool,
        job: &Self::Job,
        reason: FailureReason,
    ) -> Result<bool, StateError>;

    /// Forgets the failures: the jobs given up start again.
    ///
    /// # Errors
    /// Fails when the store gives an error.
    fn forget_failures(&self) -> Result<(), StateError>;

    /// The jobs given up.
    ///
    /// # Errors
    /// Fails when the store gives an error.
    fn given_up(&self) -> Result<Vec<ItemFailure>, StateError>;

    /// The jobs that can start now, oldest first.
    ///
    /// # Errors
    /// Fails when the store gives an error.
    fn ready(&self) -> Result<Ready<Self::Job>, StateError>;

    /// Does `job`, if it can still start. `None`: there was nothing to do.
    fn run(
        &self,
        job: &Self::Job,
    ) -> impl Future<Output = Result<Option<Self::Output>, Failure>> + Send;
}

/// The jobs that can start, and when to look again for those that must wait for a time.
pub struct Ready<J> {
    pub jobs: Vec<J>,
    pub next: Option<Duration>,
}

pub struct Worker<W: Work> {
    /// Woken when the failures change, or when a job ends: the daemon shows it.
    changed: Arc<Notify>,
    /// The time between a wake-up and the reading of the queue: many actions make one reading.
    idle: Duration,
    /// The number of jobs at the same time.
    places: usize,
    shift: Mutex<Shift<W::Job>>,
    wake: Notify,
    work: W,
}

impl<W: Work> Worker<W> {
    /// The items that wait after a failure, in the order of their names.
    ///
    /// # Errors
    /// Fails when the store gives an error.
    pub fn failures(&self) -> Result<Vec<ItemFailure>, StateError> {
        let mut failures = self.work.given_up().or_error()?;
        failures.extend(self.shift().failures());
        failures.sort();
        return Ok(failures);
    }

    pub fn new(
        changed: Arc<Notify>,
        idle: Duration,
        places: usize,
        work: W,
    ) -> Self {
        return Self {
            changed,
            idle,
            places: places.max(1),
            shift: Mutex::new(Shift::new()),
            wake: Notify::new(),
            work,
        };
    }

    /// Does the jobs until none can start, and gives what they gave. The waits after the failures do
    /// not count: each call tries each job once, except those given up.
    #[cfg(any(test, feature = "testing"))]
    pub async fn pass(&self) -> Vec<W::Output> {
        self.shift().restart();
        let mut network = self.work.connectivity().subscribe();
        let mut outputs = Vec::new();
        let mut running = FuturesUnordered::new();
        loop {
            while let Some(job) = self.next_job(Instant::now()) {
                running.push(self.attempt(job));
            }
            match running.next().await {
                None => return outputs,
                Some(ended) => outputs.extend(self.end(ended, &mut network)),
            }
        }
    }

    /// Starts no more job until `resume`. Does nothing and gives `false` when a job runs.
    #[must_use = "`false` means that the worker is not stopped"]
    pub fn pause(&self) -> bool {
        let mut shift = self.shift();
        if shift.is_paused || !shift.running.is_empty() {
            return false;
        }
        shift.is_paused = true;
        drop(shift);
        return true;
    }

    /// Ends a `pause` that gave `true`.
    pub fn resume(&self) {
        self.shift().is_paused = false;
        self.wake.notify_one();
    }

    /// Starts again all that waits after a failure, also the jobs given up.
    ///
    /// # Errors
    /// Fails when the store gives an error.
    pub fn retry(&self) -> Result<(), StateError> {
        let forgotten = self.work.forget_failures();
        self.shift().restart();
        self.changed.notify_one();
        self.wake.notify_one();
        return forgotten;
    }

    /// Does the jobs for ever. What they give goes to `on_output`.
    pub async fn run<F>(
        &self,
        on_output: F,
    ) -> !
    where
        F: Fn(W::Output),
    {
        let mut network = self.work.connectivity().subscribe();
        let mut running = FuturesUnordered::new();
        loop {
            // One clock for the step: a wait that ends during it is still seen by the timer.
            let now = Instant::now();
            self.shift().end_waits(now);
            while let Some(job) = self.next_job(now) {
                running.push(self.attempt(job));
            }
            let next_at = self.shift().next_at(now);
            tokio::select! {
                Some(ended) = running.next() => {
                    match self.end(ended, &mut network) {
                        None => {}
                        Some(output) => on_output(output),
                    }
                }
                () = sleep_until(next_at) => {}
                () = self.wake.notified() => self.shift().wake(self.idle, Instant::now()),
                Ok(()) = network.changed() => {
                    if *network.borrow_and_update() {
                        self.shift().reconnect();
                    }
                }
            }
        }
    }

    /// Asks to read the queue again soon, after a change.
    pub fn wake(&self) {
        self.wake.notify_one();
    }

    pub const fn work(&self) -> &W {
        return &self.work;
    }

    async fn attempt(
        &self,
        job: W::Job,
    ) -> Ended<W> {
        let result = self.work.run(&job).await;
        return Ended { job, result };
    }

    /// Notes the end of a job, and what it tells about the others.
    fn end(
        &self,
        ended: Ended<W>,
        network: &mut watch::Receiver<bool>,
    ) -> Option<W::Output> {
        let Ended { job, result } = ended;
        // Read here: a return of the network before this failure must not end its wait.
        let is_changed = network.has_changed().unwrap_or(false);
        let is_online = *network.borrow_and_update();
        let now = Instant::now();
        let (before, after, tried) = {
            let mut shift = self.shift();
            let before = shift.failures();
            // `run` does not see this change any more.
            if is_changed && is_online {
                shift.reconnect();
            }
            shift.leave(&job);
            let tried = match &result {
                Err(failure) => shift.fail(failure.reason, is_online, &job, now),
                Ok(output) => shift.succeed(output.is_some(), &job, now),
            };
            (before, shift.failures(), tried)
        };
        let mut is_shown = before != after || matches!(&result, Ok(Some(_)));
        for tried_job in tried {
            is_shown |= self.note_failure(&tried_job, now);
        }
        if is_shown {
            self.changed.notify_one();
        }
        match result {
            Err(failure) => {
                tracing::warn!(
                    name = job.name(),
                    "not synchronized: {failure}"
                );
                return None;
            }
            Ok(output) => return output,
        }
    }

    /// The oldest job that can start now. When none can, the queue is read again once.
    fn next_job(
        &self,
        now: Instant,
    ) -> Option<W::Job> {
        let known = self.shift().take(now, self.places);
        if known.is_some() || !self.shift().must_read(self.places) {
            return known;
        }
        // Without the lock of the shift: the store has its own.
        match self.work.ready() {
            Err(error) => {
                tracing::error!("cannot read the queue: {error}");
                self.shift().stop(FailureReason::LocalState, now);
                self.changed.notify_one();
                return None;
            }
            Ok(ready) => {
                let is_shown = self.shift().fill(now, ready);
                if is_shown {
                    self.changed.notify_one();
                }
            }
        }
        return self.shift().take(now, self.places);
    }

    /// Counts one failure of `tried`. Gives whether the worker gives it up.
    fn note_failure(
        &self,
        tried: &Tried<W::Job>,
        now: Instant,
    ) -> bool {
        match self.work.fail(
            tried.is_refused,
            &tried.job,
            tried.reason,
        ) {
            Err(error) => {
                tracing::error!("cannot note a failure: {error}");
                self.shift().stop(FailureReason::LocalState, now);
                return true;
            }
            Ok(is_given_up) => {
                if is_given_up {
                    self.shift().troubles.remove(&tried.job.id());
                }
                return is_given_up;
            }
        }
    }

    fn shift(&self) -> MutexGuard<'_, Shift<W::Job>> {
        return self.shift.lock().unwrap_or_else(PoisonError::into_inner);
    }
}

/// A job that ended.
struct Ended<W: Work> {
    job: W::Job,
    result: Result<Option<W::Output>, Failure>,
}

/// Drive has no space: the contents wait, and the other jobs go. A content that Drive accepts ends it.
struct Full<J> {
    /// The content that Drive refused.
    job: J,
    /// When one content tries again.
    until: Instant,
}

/// How much the last reading of the queue can be used.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Reading {
    Current,
    /// The user changed something: the next job comes from a new reading.
    Outdated,
    /// A job ended since: its jobs can still go, and a new reading comes after them.
    Usable,
}

/// What the worker knows in memory. A restart of the daemon tries everything again.
struct Shift<J: Job> {
    delay: RetryDelay,
    full: Option<Full<J>>,
    is_paused: bool,
    /// The last reading of the queue, or the last note in it, gave an error.
    is_state_failing: bool,
    /// The jobs of the last reading, oldest first, also those that wait.
    jobs: Vec<J>,
    /// When to read the queue again for a job that waits for a time.
    read_at: Option<Instant>,
    reading: Reading,
    /// The items at work, and the size of their content.
    running: HashMap<J::Target, Option<u64>>,
    stop: Option<Stop>,
    troubles: HashMap<J::Id, Trouble<J>>,
    /// When to read the queue again after a wake-up.
    wake_at: Option<Instant>,
}

impl<J: Job> Shift<J> {
    fn can_start(
        &self,
        job: &J,
        large_places: usize,
        now: Instant,
    ) -> bool {
        let is_waiting = self
            .troubles
            .get(&job.id())
            .is_some_and(|trouble| return now < trouble.next_at);
        let is_content = job.size().is_some();
        let large = self.running.values().filter(|size| return is_large(**size)).count();
        let has_place = !is_large(job.size()) || large < large_places;
        let has_space = match &self.full {
            None => true,
            // One content at a time tells if Drive has space again.
            Some(full) => !is_content || (full.until <= now && !self.running.values().any(Option::is_some)),
        };
        return has_place && has_space && !is_waiting && !self.running.contains_key(&job.target());
    }

    /// Ends the waits that are over at `now`.
    fn end_waits(
        &mut self,
        now: Instant,
    ) {
        if self.read_at.is_some_and(|at| return at <= now) {
            self.read_at = None;
            self.reading = Reading::Outdated;
        }
        let is_over = |stop: &Stop| return stop.until.is_some_and(|until| return until <= now);
        if self.stop.as_ref().is_some_and(is_over) {
            self.stop = None;
        }
        if self.wake_at.is_some_and(|at| return at <= now) {
            self.wake_at = None;
            self.reading = Reading::Outdated;
            // A new action can work where the others failed.
            if self.stop.as_ref().is_some_and(Stop::ends_on_wake) {
                self.stop = None;
            }
        }
    }

    /// Notes the failure of `job`. Gives the jobs whose failure counts.
    fn fail(
        &mut self,
        reason: FailureReason,
        is_online: bool,
        job: &J,
        now: Instant,
    ) -> Vec<Tried<J>> {
        let tried = |is_refused: bool| {
            return vec![Tried {
                is_refused,
                job: job.clone(),
                reason,
            }];
        };
        match reason.scope() {
            Scope::Contents => {
                // The first one stays: the status does not change at each try.
                let refused = self.full.take().map_or_else(
                    || return job.clone(),
                    |full| return full.job,
                );
                self.full = Some(Full {
                    job: refused,
                    until: later(now, MAX_RETRY),
                });
                return Vec::new();
            }
            Scope::Everything if reason == FailureReason::Network => {
                // Offline, only the return of the network ends the stop.
                self.stop = Some(Stop {
                    reason,
                    until: is_online.then(|| return later(now, LOST_RETRY)),
                });
                return Vec::new();
            }
            Scope::Everything => {
                self.stop(reason, now);
                return Vec::new();
            }
            Scope::Item => {
                self.trouble(Some(reason), false, job, now);
                return tried(false);
            }
            Scope::Refused => return tried(true),
            Scope::Unclear => {
                self.trouble(Some(reason), true, job, now);
                // Two items in a row: Drive has the problem. A failure alone stays the one of its item.
                if self
                    .troubles
                    .values()
                    .filter(|trouble| return trouble.is_suspect)
                    .count()
                    > 1
                {
                    self.stop(reason, now);
                }
                return Vec::new();
            }
        }
    }

    fn failures(&self) -> Vec<ItemFailure> {
        let mut failures: Vec<ItemFailure> = self
            .troubles
            .values()
            .filter_map(|trouble| {
                return trouble.reason.map(|reason| {
                    return ItemFailure {
                        name: trouble.job.name(),
                        needs_user: false,
                        reason,
                        waiting: 0,
                    };
                });
            })
            .collect();
        failures.extend(self.full.iter().map(|full| {
            return ItemFailure {
                name: full.job.name(),
                needs_user: false,
                reason: FailureReason::DriveFull,
                waiting: self
                    .jobs
                    .iter()
                    .filter(|job| return job.size().is_some() && job.id() != full.job.id())
                    .count(),
            };
        }));
        failures.extend(self.is_state_failing.then(|| {
            return ItemFailure {
                name: "(local state)".to_owned(),
                needs_user: false,
                reason: FailureReason::LocalState,
                waiting: 0,
            };
        }));
        // The jobs end in any order: without a sort, the same failures would differ.
        failures.sort();
        return failures;
    }

    /// Takes the jobs of a new reading. A job that is not the same any more starts without its failures.
    /// Gives whether the failures are not the same any more.
    fn fill(
        &mut self,
        now: Instant,
        ready: Ready<J>,
    ) -> bool {
        let before = self.failures();
        self.reading = Reading::Current;
        self.jobs = ready.jobs;
        self.read_at = ready.next.map(|wait| return later(now, wait));
        let known: HashMap<J::Id, &J> = self.jobs.iter().map(|job| return (job.id(), job)).collect();
        self.troubles
            .retain(|id, trouble| return known.get(id).is_some_and(|job| return **job == trouble.job));
        self.is_state_failing = false;
        // Without the refused content, another one takes its place. Without any content, nothing waits.
        self.full = self.full.take().and_then(|full| {
            let is_content = |job: &&J| return job.size().is_some();
            let job = known
                .get(&full.job.id())
                .copied()
                .filter(is_content)
                .or_else(|| return self.jobs.iter().find(is_content));
            return job.map(|found| {
                return Full {
                    job: found.clone(),
                    until: full.until,
                };
            });
        });
        return self.failures() != before;
    }

    /// The end of a job: its place is free, and the queue is not the same any more.
    fn leave(
        &mut self,
        job: &J,
    ) {
        self.running.remove(&job.target());
        if self.reading == Reading::Current {
            self.reading = Reading::Usable;
        }
    }

    fn must_read(
        &self,
        places: usize,
    ) -> bool {
        return self.reading != Reading::Current && self.takes_jobs(places);
    }

    fn new() -> Self {
        return Self {
            delay: RetryDelay::default(),
            full: None,
            is_paused: false,
            is_state_failing: false,
            jobs: Vec::new(),
            read_at: None,
            reading: Reading::Outdated,
            running: HashMap::new(),
            stop: None,
            troubles: HashMap::new(),
            wake_at: None,
        };
    }

    /// When the next wait ends. The waits that are over at `now` have no timer.
    fn next_at(
        &self,
        now: Instant,
    ) -> Option<Instant> {
        if self.is_paused {
            return None;
        }
        return [
            self.full.as_ref().map(|full| return full.until),
            self.read_at,
            self.stop.as_ref().and_then(|stop| return stop.until),
            self.wake_at,
        ]
        .into_iter()
        .flatten()
        .chain(self.troubles.values().map(|trouble| return trouble.next_at))
        .filter(|at| return now < *at)
        .min();
    }

    /// The network is back: the jobs go now.
    const fn reconnect(&mut self) {
        self.stop = None;
        self.reading = Reading::Outdated;
    }

    /// Forgets the failures and the waits.
    fn restart(&mut self) {
        self.delay.reset();
        self.full = None;
        self.read_at = None;
        self.reading = Reading::Outdated;
        self.stop = None;
        self.troubles.clear();
        self.wake_at = None;
    }

    /// Stops all the jobs for some time, longer each time until a job succeeds.
    fn stop(
        &mut self,
        reason: FailureReason,
        now: Instant,
    ) {
        if reason == FailureReason::LocalState {
            self.is_state_failing = true;
        }
        // The jobs at work can fail for the same reason: one stop for them all.
        if self.stop.is_none() {
            self.stop = Some(Stop {
                reason,
                until: Some(later(now, self.delay.next_wait())),
            });
        }
    }

    /// The end of `job` without a failure. If it is still in the queue, it waits before it goes again.
    /// When it `is_done`, gives the jobs that failed before it: the problem was theirs.
    fn succeed(
        &mut self,
        is_done: bool,
        job: &J,
        now: Instant,
    ) -> Vec<Tried<J>> {
        self.trouble(None, false, job, now);
        if !is_done {
            return Vec::new();
        }
        self.delay.reset();
        if job.size().is_some() {
            self.full = None;
        }
        return self
            .troubles
            .values_mut()
            .filter(|trouble| return trouble.is_suspect)
            .filter_map(Trouble::blame)
            .collect();
    }

    /// Takes the oldest job that can start.
    fn take(
        &mut self,
        now: Instant,
        places: usize,
    ) -> Option<J> {
        if self.reading == Reading::Outdated || !self.takes_jobs(places) {
            return None;
        }
        let large_places = places.div_euclid(2).max(1);
        let found = self
            .jobs
            .iter()
            .position(|job| return self.can_start(job, large_places, now));
        let job = self.jobs.remove(found.or_none()?);
        self.running.insert(job.target(), job.size());
        return Some(job);
    }

    fn takes_jobs(
        &self,
        places: usize,
    ) -> bool {
        return !self.is_paused && self.stop.is_none() && self.running.len() < places;
    }

    /// `job` waits before its next try, longer after each failure.
    fn trouble(
        &mut self,
        reason: Option<FailureReason>,
        is_suspect: bool,
        job: &J,
        now: Instant,
    ) {
        let mut delay = self
            .troubles
            .get(&job.id())
            .map_or_default(|trouble| return trouble.delay);
        let next_at = later(now, delay.next_wait());
        self.troubles.insert(
            job.id(),
            Trouble {
                delay,
                is_suspect,
                job: job.clone(),
                next_at,
                reason,
            },
        );
    }

    /// Something changed: reads the queue again after `idle`. More changes do not make it later.
    fn wake(
        &mut self,
        idle: Duration,
        now: Instant,
    ) {
        self.wake_at.get_or_insert_with(|| return later(now, idle));
    }
}

/// A failure that stops all the jobs.
struct Stop {
    reason: FailureReason,
    /// `None`: until the network returns.
    until: Option<Instant>,
}

impl Stop {
    /// Without the network, or when Drive asks to slow down, a new action must wait too.
    fn ends_on_wake(&self) -> bool {
        return self.until.is_some() && self.reason != FailureReason::RateLimited;
    }
}

/// A failure that counts for its job.
struct Tried<J> {
    is_refused: bool,
    job: J,
    reason: FailureReason,
}

/// A job that waits before its next try.
struct Trouble<J> {
    delay: RetryDelay,
    /// Nothing tells yet if the problem is this item or Drive: no other job succeeded since.
    is_suspect: bool,
    job: J,
    next_at: Instant,
    /// `None`: it ended without a failure, and it is still in the queue.
    reason: Option<FailureReason>,
}

impl<J: Clone> Trouble<J> {
    /// Another job passed: the problem is this item.
    fn blame(&mut self) -> Option<Tried<J>> {
        self.is_suspect = false;
        let job = self.job.clone();
        return self.reason.map(|reason| {
            return Tried {
                is_refused: false,
                job,
                reason,
            };
        });
    }
}

fn is_large(size: Option<u64>) -> bool {
    return size.is_some_and(|bytes| return bytes > LARGE);
}

/// The moment `wait` after `now`.
fn later(
    now: Instant,
    wait: Duration,
) -> Instant {
    return now.checked_add(wait).unwrap_or(now);
}

async fn sleep_until(at: Option<Instant>) {
    match at {
        None => return future::pending().await,
        Some(at) => return time::sleep_until(at).await,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use tokio::task::JoinHandle;

    use super::*;
    use crate::connectivity::FIRST_RETRY;
    use crate::diagnosis::MAX_ATTEMPTS;

    /// The time of a job with a large content. The other ones take a second.
    const LONG: Duration = Duration::from_mins(10);

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    struct FakeJob {
        id: u32,
        size: Option<u64>,
    }

    impl Job for FakeJob {
        type Id = u32;
        type Target = u32;

        fn id(&self) -> u32 {
            return self.id;
        }

        fn name(&self) -> String {
            return self.id.to_string();
        }

        fn size(&self) -> Option<u64> {
            return self.size;
        }

        fn target(&self) -> u32 {
            return self.id;
        }
    }

    #[derive(Default)]
    struct FakeWork {
        connectivity: Connectivity,
        state: Mutex<FakeState>,
    }

    impl FakeWork {
        fn state(&self) -> MutexGuard<'_, FakeState> {
            return self.state.lock().unwrap();
        }
    }

    impl Work for FakeWork {
        type Job = FakeJob;
        type Output = u32;

        fn connectivity(&self) -> &Connectivity {
            return &self.connectivity;
        }

        fn fail(
            &self,
            is_refused: bool,
            job: &FakeJob,
            _reason: FailureReason,
        ) -> Result<bool, StateError> {
            let mut state = self.state();
            let count = state.attempts.entry(job.id).or_default();
            *count = count.saturating_add(1);
            let is_given_up = is_refused || *count >= MAX_ATTEMPTS;
            if is_given_up {
                state.given_up.insert(job.id);
            }
            drop(state);
            return Ok(is_given_up);
        }

        fn forget_failures(&self) -> Result<(), StateError> {
            let mut state = self.state();
            state.attempts.clear();
            state.given_up.clear();
            drop(state);
            return Ok(());
        }

        fn given_up(&self) -> Result<Vec<ItemFailure>, StateError> {
            return Ok(Vec::new());
        }

        fn ready(&self) -> Result<Ready<FakeJob>, StateError> {
            let state = self.state();
            let jobs = state
                .queue
                .iter()
                .filter(|job| return !state.given_up.contains(&job.id))
                .copied()
                .collect();
            drop(state);
            return Ok(Ready { jobs, next: None });
        }

        async fn run(
            &self,
            job: &FakeJob,
        ) -> Result<Option<u32>, Failure> {
            self.state().started.push(job.id);
            let large = is_large(job.size).then_some(LONG);
            let length = large.unwrap_or(Duration::from_secs(1));
            time::sleep(length).await;
            let mut state = self.state();
            match state.failing.get(&job.id) {
                None => {}
                Some(reason) => {
                    if *reason == FailureReason::Network {
                        self.connectivity.set_offline();
                    }
                    return Err(Failure::new(&"scripted", *reason));
                }
            }
            self.connectivity.set_online();
            state.queue.retain(|other| return other.id != job.id);
            state.done.push(job.id);
            drop(state);
            return Ok(Some(job.id));
        }
    }

    #[derive(Default)]
    struct FakeState {
        attempts: HashMap<u32, u32>,
        done: Vec<u32>,
        failing: HashMap<u32, FailureReason>,
        given_up: HashSet<u32>,
        queue: Vec<FakeJob>,
        started: Vec<u32>,
    }

    struct Running {
        task: JoinHandle<()>,
        worker: Arc<Worker<FakeWork>>,
    }

    impl Running {
        fn add(
            &self,
            id: u32,
            size: Option<u64>,
        ) {
            self.state().queue.push(FakeJob { id, size });
            self.worker.wake();
        }

        fn fail(
            &self,
            id: u32,
            reason: FailureReason,
        ) {
            self.state().failing.insert(id, reason);
        }

        fn reasons(&self) -> Vec<FailureReason> {
            return self
                .worker
                .failures()
                .unwrap()
                .iter()
                .map(|failure| return failure.reason)
                .collect();
        }

        fn start() -> Self {
            let worker = Arc::new(Worker::new(
                Arc::new(Notify::new()),
                Duration::from_secs(2),
                4,
                FakeWork::default(),
            ));
            let running = Arc::clone(&worker);
            let task = tokio::spawn(async move {
                running.run(|_| {}).await;
            });
            return Self { task, worker };
        }

        fn starts_of(
            &self,
            id: u32,
        ) -> usize {
            return self
                .state()
                .started
                .iter()
                .filter(|started| return **started == id)
                .count();
        }

        fn state(&self) -> MutexGuard<'_, FakeState> {
            return self.worker.work().state();
        }
    }

    impl Drop for Running {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_bad_item_is_given_up_while_the_others_pass() {
        let running = Running::start();
        running.fail(1, FailureReason::DriveError);
        running.add(1, Some(1));
        for id in 2..40 {
            running.add(id, Some(1));
            time::sleep(MAX_RETRY).await;
        }
        assert_eq!(
            running.state().attempts.get(&1),
            Some(&MAX_ATTEMPTS)
        );
        assert!(running.state().given_up.contains(&1));
        assert_eq!(running.state().done.len(), 38);

        running.state().failing.clear();
        running.worker.retry().unwrap();
        time::sleep(FIRST_RETRY).await;
        assert!(running.state().done.contains(&1));
    }

    #[tokio::test(start_paused = true)]
    async fn a_failure_of_drive_counts_for_no_item() {
        let running = Running::start();
        for id in 1..=10 {
            running.fail(id, FailureReason::DriveError);
            running.add(id, Some(1));
        }
        time::sleep(Duration::from_hours(5)).await;
        assert_eq!(running.state().attempts, HashMap::new());
        // The waits grow: 5 hours have few tries.
        assert!(running.state().started.len() < 300);

        running.state().failing.clear();
        time::sleep(MAX_RETRY * 2).await;
        assert_eq!(running.state().done.len(), 10);
        assert_eq!(running.reasons(), []);
    }

    #[tokio::test(start_paused = true)]
    async fn a_full_drive_stops_only_the_contents() {
        let running = Running::start();
        running.fail(1, FailureReason::DriveFull);
        running.fail(2, FailureReason::DriveFull);
        running.add(1, Some(1));
        time::sleep(Duration::from_secs(5)).await;
        running.add(2, Some(1));
        running.add(3, None);
        time::sleep(FIRST_RETRY).await;
        assert_eq!(running.state().done, [3]);
        assert_eq!(running.starts_of(1), 1);
        let failures = running.worker.failures().unwrap();
        assert_eq!(failures.len(), 1);
        assert_eq!(
            failures[0].reason,
            FailureReason::DriveFull
        );
        assert_eq!(failures[0].waiting, 1);
        // The user deletes the refused content: the status shows the next one.
        running.state().queue.retain(|job| return job.id != 1);
        running.worker.wake();
        time::sleep(FIRST_RETRY).await;
        let left = running.worker.failures().unwrap();
        assert_eq!(left[0].name, "2");
        assert_eq!(left[0].waiting, 0);
        running.add(1, Some(1));

        time::sleep(MAX_RETRY).await;
        assert_eq!(running.starts_of(2), 1);
        assert_eq!(
            running.starts_of(1),
            1,
            "one content is enough to know"
        );
        assert_eq!(
            running.reasons(),
            [FailureReason::DriveFull]
        );
        running.state().failing.clear();
        time::sleep(MAX_RETRY).await;
        assert_eq!(running.state().done.len(), 3);
        assert_eq!(running.reasons(), []);
    }

    #[tokio::test(start_paused = true)]
    async fn a_lost_network_stops_all_until_it_returns() {
        let running = Running::start();
        running.worker.work().connectivity.set_offline();
        running.fail(1, FailureReason::Network);
        running.add(1, Some(1));
        time::sleep(Duration::from_secs(5)).await;
        running.add(2, None);
        time::sleep(MAX_RETRY).await;
        assert_eq!(running.state().started, [1]);
        assert_eq!(
            running.reasons(),
            [],
            "no item is to blame"
        );

        running.state().failing.clear();
        running.worker.work().connectivity.set_online();
        time::sleep(Duration::from_secs(5)).await;
        assert_eq!(running.state().done.len(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn a_pause_starts_no_job() {
        let running = Running::start();
        running.add(1, None);
        // During the job: it takes a second.
        time::sleep(Duration::from_millis(500)).await;
        assert!(!running.worker.pause(), "a job runs");
        time::sleep(Duration::from_secs(5)).await;
        assert!(running.worker.pause());
        running.add(2, None);
        time::sleep(MAX_RETRY).await;
        assert_eq!(running.state().done, [1]);

        running.worker.resume();
        time::sleep(Duration::from_secs(5)).await;
        assert_eq!(running.state().done, [1, 2]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_return_of_the_network_with_the_end_of_a_job_is_seen() {
        let running = Running::start();
        // The end of the job and the return come together: the worker sees them in any order.
        for round in 0..20 {
            let lost = round * 2;
            running.fail(lost, FailureReason::Network);
            running.add(lost, Some(1));
            running.add(lost + 1, Some(LARGE + 1));
            time::sleep(Duration::from_secs(5)).await;
            running.state().failing.clear();
            time::sleep(LONG + FIRST_RETRY).await;
            assert!(running.state().done.contains(&lost));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_refused_item_is_given_up_at_once() {
        let running = Running::start();
        running.fail(1, FailureReason::AccessDenied);
        running.add(1, None);
        running.add(2, None);
        time::sleep(MAX_RETRY).await;
        assert_eq!(running.starts_of(1), 1);
        assert_eq!(running.state().done, [2]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_small_job_does_not_wait_for_the_large_ones() {
        let running = Running::start();
        for id in 1..=4 {
            running.add(id, Some(LARGE + 1));
        }
        time::sleep(Duration::from_secs(5)).await;
        assert_eq!(
            running.state().started,
            [1, 2],
            "the large ones take half of the places"
        );
        running.add(5, Some(1));
        running.add(6, None);
        time::sleep(Duration::from_secs(5)).await;
        assert_eq!(running.state().done, [5, 6]);
        time::sleep(LONG * 2).await;
        assert_eq!(running.state().done.len(), 6);
    }

    #[tokio::test(start_paused = true)]
    async fn an_item_that_changes_starts_again_without_its_wait() {
        let running = Running::start();
        running.fail(1, FailureReason::LocalFile);
        running.add(1, Some(1));
        time::sleep(Duration::from_secs(5)).await;
        assert_eq!(
            running.reasons(),
            [FailureReason::LocalFile]
        );

        {
            let mut state = running.state();
            state.failing.clear();
            state.queue.clear();
        }
        running.add(1, Some(2));
        time::sleep(Duration::from_secs(5)).await;
        assert_eq!(running.state().done, [1]);
        assert_eq!(running.reasons(), []);
    }
}
