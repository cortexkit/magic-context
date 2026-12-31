use std::{future::pending, sync::Arc, time::Duration};

use futures_util::FutureExt;
use tokio::{
    sync::{watch, Notify},
    time::{sleep_until, Instant},
};

use super::{checkpoint::Controls, schedule::LOCAL_DELAY};
use crate::replica::live::stopped;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Wake {
    Stop,
    Login,
    Registry,
    Key,
    Arrival,
    Local,
    Timer,
}

pub(super) struct Wakes {
    pub(super) stop: watch::Receiver<bool>,
    pub(super) login: Option<watch::Receiver<u64>>,
    pub(super) registry: Marker,
    pub(super) key: Marker,
    pub(super) local: Arc<Notify>,
    pub(super) local_due: Option<Instant>,
}

/// A durable wake permit whose unread state can also be inspected from a
/// synchronous SQLite checkpoint without consuming the runner's wake.
#[derive(Clone)]
pub(super) struct Marker(watch::Sender<u64>, watch::Receiver<u64>);

impl Marker {
    pub(super) fn new() -> Self {
        let (send, receive) = watch::channel(0);
        Self(send, receive)
    }

    pub(super) fn notify_one(&self) {
        self.0.send_modify(|turn| *turn = turn.wrapping_add(1));
    }

    pub(super) async fn notified(&mut self) {
        let _ = self.1.changed().await;
    }
}

/// A closed watch has one last wake: the owner may no longer be able to
/// serve. Thereafter it acts like no watch, not a notification on every poll.
async fn changed(watch: &mut Option<watch::Receiver<u64>>) {
    let Some(receiver) = watch else {
        return pending().await;
    };
    if receiver.changed().await.is_err() {
        *watch = None;
    }
}

impl Wakes {
    pub(super) fn checkpoint_controls(&self) -> Controls {
        Controls {
            stop: self.stop.clone(),
            login: self.login.clone(),
            registry: self.registry.1.clone(),
            key: self.key.1.clone(),
        }
    }

    pub(super) async fn control(&mut self) -> Wake {
        tokio::select! {
            biased;
            () = stopped(&mut self.stop) => Wake::Stop,
            () = changed(&mut self.login) => Wake::Login,
            () = self.registry.notified() => Wake::Registry,
        }
    }

    /// Keep a local edit's deadline across unrelated wakes without allowing
    /// later edits to keep moving the deadline forward.
    pub(super) async fn wait(
        &mut self,
        until: Instant,
        arrivals: &mut Option<watch::Receiver<u64>>,
        allow_local: bool,
        allow_key: bool,
    ) -> Wake {
        loop {
            let local_due = self.local_due.filter(|_| allow_local);
            tokio::select! {
                biased;
                () = stopped(&mut self.stop) => return Wake::Stop,
                () = changed(&mut self.login) => return Wake::Login,
                () = self.registry.notified() => return Wake::Registry,
                () = self.key.notified(), if allow_key => return Wake::Key,
                () = changed(arrivals) => return Wake::Arrival,
                () = sleep_until(local_due.unwrap_or(until)), if local_due.is_some() => {
                    // The permit accrued since the first edit is already
                    // covered by this wake; a later writer will add another.
                    let _ = self.local.notified().now_or_never();
                    self.local_due = None;
                    return Wake::Local;
                },
                () = sleep_until(until) => return Wake::Timer,
                () = self.local.notified(), if allow_local && local_due.is_none() => {
                    self.local_due = Some(Instant::now() + LOCAL_DELAY);
                },
            }
        }
    }

    pub(super) async fn pause(&mut self, duration: Duration) -> Option<Wake> {
        tokio::select! {
            biased;
            cause = self.control() => Some(cause),
            () = tokio::time::sleep(duration) => None,
        }
    }
}
