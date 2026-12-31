use std::{
    sync::{
        atomic::{AtomicU64, Ordering},
        Condvar, Mutex, PoisonError,
    },
    time::{Duration, Instant},
};

use mc_share::store::Unavailable;
use tokio::sync::watch;

use super::schedule::MAX_DB_PAUSE;

/// A SQLite write can be inside an engine step that has not reached another
/// await yet. Its post-commit pause must still let this thread stop promptly.
#[derive(Default)]
pub(super) struct Checkpoint {
    stopped: Mutex<bool>,
    changed: Condvar,
    waited_ns: AtomicU64,
    controls: Mutex<Option<Controls>>,
}

pub(super) struct Controls {
    pub(super) stop: watch::Receiver<bool>,
    pub(super) login: Option<watch::Receiver<u64>>,
    pub(super) registry: watch::Receiver<u64>,
    pub(super) key: watch::Receiver<u64>,
}

impl Controls {
    fn interrupted(&self) -> bool {
        *self.stop.borrow()
            || self.stop.has_changed().is_err()
            || self
                .login
                .as_ref()
                .is_some_and(|login| login.has_changed().unwrap_or(true))
            || self.registry.has_changed().unwrap_or(true)
            || self.key.has_changed().unwrap_or(true)
    }
}

impl Checkpoint {
    pub(super) fn controls(&self, controls: Option<Controls>) {
        *self.controls.lock().unwrap_or_else(PoisonError::into_inner) = controls;
    }

    fn interrupted(&self) -> bool {
        self.controls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .is_some_and(Controls::interrupted)
    }

    pub(super) fn stop(&self) {
        *self.stopped.lock().unwrap_or_else(PoisonError::into_inner) = true;
        self.changed.notify_one();
    }

    pub(super) fn after_write(&self, elapsed: Duration) -> Result<(), Unavailable> {
        self.pause(elapsed.min(MAX_DB_PAUSE))
    }

    pub(super) fn pause(&self, delay: Duration) -> Result<(), Unavailable> {
        let mut stop = self.stopped.lock().unwrap_or_else(PoisonError::into_inner);
        if self.interrupted() {
            return Err(Unavailable);
        }
        if !*stop && delay >= Duration::from_millis(1) {
            let started = Instant::now();
            stop = self
                .changed
                .wait_timeout_while(stop, delay, |stop| !*stop)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
            self.waited_ns
                .fetch_add(started.elapsed().as_nanos() as u64, Ordering::Relaxed);
        }
        if *stop || self.interrupted() {
            Err(Unavailable)
        } else {
            Ok(())
        }
    }

    pub(super) fn waited(&self) -> Duration {
        Duration::from_nanos(self.waited_ns.load(Ordering::Relaxed))
    }
}
