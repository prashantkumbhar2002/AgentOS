//! The clock of one run: compute time, total time, and cancel.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::engine::{CancelToken, Limits, Outcome};

/// Shared by the thread that runs the script and the thread that serves its tool calls.
#[derive(Debug)]
pub(crate) struct Watch {
    started: Instant,
    compute_limit: Duration,
    timeout: Duration,
    cancel: CancelToken,
    /// Time spent inside tool calls, in nanoseconds. It is not compute time.
    waited: AtomicU64,
    /// Why the host stopped the run. The first reason wins.
    stopped: Mutex<Option<Outcome>>,
}

impl Watch {
    pub(crate) fn new(limits: &Limits, cancel: CancelToken) -> Arc<Watch> {
        Arc::new(Watch {
            started: Instant::now(),
            compute_limit: Duration::from_millis(limits.compute_ms),
            timeout: Duration::from_millis(limits.timeout_ms),
            cancel,
            waited: AtomicU64::new(0),
            stopped: Mutex::new(None),
        })
    }

    pub(crate) fn elapsed(&self) -> Duration {
        self.started.elapsed()
    }

    /// The time the script itself ran: the total time minus the waits for tools.
    pub(crate) fn compute_used(&self) -> Duration {
        let waited = Duration::from_nanos(self.waited.load(Ordering::Relaxed));
        self.elapsed().saturating_sub(waited)
    }

    pub(crate) fn add_wait(&self, wait: Duration) {
        let nanos = u64::try_from(wait.as_nanos()).unwrap_or(u64::MAX);
        self.waited.fetch_add(nanos, Ordering::Relaxed);
    }

    pub(crate) fn remaining(&self) -> Duration {
        self.timeout.saturating_sub(self.elapsed())
    }

    pub(crate) fn cancel(&self) -> &CancelToken {
        &self.cancel
    }

    /// The limit that the run is past, if any. Called on every tick while the script runs.
    pub(crate) fn due(&self) -> Option<Outcome> {
        if self.cancel.is_cancelled() {
            Some(Outcome::Cancelled)
        } else if self.elapsed() >= self.timeout {
            Some(Outcome::LimitTime)
        } else if self.compute_used() >= self.compute_limit {
            Some(Outcome::LimitCompute)
        } else {
            None
        }
    }

    /// Records why the host stops the run. Returns the reason that stands.
    pub(crate) fn stop(&self, outcome: Outcome) -> Outcome {
        let mut stopped = self
            .stopped
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        *stopped.get_or_insert(outcome)
    }

    pub(crate) fn stopped(&self) -> Option<Outcome> {
        *self
            .stopped
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }
}

/// The time state of one run, as a tool host sees it.
#[derive(Debug)]
pub struct RunClock(pub(crate) Arc<Watch>);

impl RunClock {
    /// The total time the run has left. A tool host must answer within it.
    pub fn remaining(&self) -> Duration {
        self.0.remaining()
    }

    /// Set when the run is cancelled. A tool host that waits must watch it.
    pub fn cancel(&self) -> &CancelToken {
        self.0.cancel()
    }

    /// The time the script itself has run so far.
    pub fn compute_used(&self) -> Duration {
        self.0.compute_used()
    }
}
