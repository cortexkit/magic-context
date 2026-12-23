//! When the search behind an automatic memory hint has to stop reading.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use tokio::time::Instant;

/// Says that a hint's search has to stop: its deadline has passed, or
/// nobody waits for the hint any more. Once true it stays true. The search
/// runs on a blocking thread, where ending the wait for it doesn't end it,
/// so that thread asks for itself.
#[derive(Clone, Debug)]
pub(crate) struct Stop {
    deadline: Instant,
    unwanted: Arc<AtomicBool>,
}

impl Stop {
    pub(crate) fn at(deadline: Instant) -> Self {
        Self {
            deadline,
            unwanted: Arc::default(),
        }
    }

    pub(crate) fn is_due(&self) -> bool {
        self.unwanted.load(Ordering::Relaxed) || Instant::now() >= self.deadline
    }

    /// What the one waiting holds for as long as it waits. Dropping it
    /// stops the search.
    pub(crate) fn waiting(&self) -> Waiting {
        Waiting(Arc::clone(&self.unwanted))
    }
}

pub(crate) struct Waiting(Arc<AtomicBool>);

impl Drop for Waiting {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}
