use std::{
    sync::{
        atomic::{AtomicU64, Ordering},
        Condvar, Mutex, PoisonError,
    },
    time::{Duration, Instant},
};

use mc_share::store::Unavailable;

use super::schedule::MAX_DB_PAUSE;

/// A SQLite write can be inside an engine step that has not reached another
/// await yet. Its post-commit pause must still let this thread stop promptly.
#[derive(Default)]
pub(super) struct Checkpoint {
    stopped: Mutex<bool>,
    changed: Condvar,
    waited_ns: AtomicU64,
}

impl Checkpoint {
    pub(super) fn stop(&self) {
        *self.stopped.lock().unwrap_or_else(PoisonError::into_inner) = true;
        self.changed.notify_one();
    }

    pub(super) fn after_write(&self, elapsed: Duration) -> Result<(), Unavailable> {
        let mut stop = self.stopped.lock().unwrap_or_else(PoisonError::into_inner);
        if !*stop && elapsed >= Duration::from_millis(1) {
            let started = Instant::now();
            stop = self
                .changed
                .wait_timeout_while(stop, elapsed.min(MAX_DB_PAUSE), |stop| !*stop)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
            self.waited_ns
                .fetch_add(started.elapsed().as_nanos() as u64, Ordering::Relaxed);
        }
        if *stop {
            Err(Unavailable)
        } else {
            Ok(())
        }
    }

    pub(super) fn waited(&self) -> Duration {
        Duration::from_nanos(self.waited_ns.load(Ordering::Relaxed))
    }
}
