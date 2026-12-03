use std::sync::{Arc, Mutex};
use std::time::Duration;

use cortexkit_bus_nats::{NatsConnection, NatsConnectionState};
use tokio::{sync::watch, task::JoinHandle, time::Instant};

const DEGRADE_AFTER: Duration = Duration::from_secs(60);

/// The health hook can sample the installed connection without taking the
/// session lock, which publishers and renewal may hold across network I/O.
#[derive(Clone)]
pub(super) struct Reachability(Arc<Mutex<State>>);

struct State {
    installed: Option<Installed>,
    since: Option<Instant>,
}

struct Installed {
    nats: Option<(async_nats::Client, watch::Receiver<NatsConnectionState>)>,
    observer: Option<JoinHandle<()>>,
}

impl Drop for Installed {
    fn drop(&mut self) {
        if let Some(observer) = &self.observer {
            observer.abort();
        }
    }
}

impl State {
    fn sample(&mut self) {
        let reachable = self.installed.as_ref().is_some_and(|installed| {
            // A test session can use an in-memory publisher instead of NATS.
            installed.nats.as_ref().is_none_or(|(client, state)| {
                // The raw getter does not wait for the event callback. The
                // wrapper also recognizes a socket closed by a clean drain.
                client.connection_state() == async_nats::connection::State::Connected
                    && *state.borrow() != NatsConnectionState::Closed
            })
        });
        if reachable {
            self.since = None;
        } else {
            self.since.get_or_insert_with(Instant::now);
        }
    }
}

impl Reachability {
    pub(super) fn new(started: Instant) -> Self {
        Self(Arc::new(Mutex::new(State {
            installed: None,
            since: Some(started),
        })))
    }

    pub(super) fn install(&self, connection: Option<&NatsConnection>) {
        let mut state = self.0.lock().unwrap();
        state.sample();
        let nats =
            connection.map(|connection| (connection.client(), connection.connection_state()));
        let observer = nats.as_ref().map(|(_, events)| {
            let mut events = events.clone();
            let current = Arc::downgrade(&self.0);
            tokio::spawn(async move {
                while events.changed().await.is_ok() {
                    let Some(current) = current.upgrade() else {
                        break;
                    };
                    // A late event from the old socket can only trigger a
                    // fresh observation of the installed one.
                    current.lock().unwrap().sample();
                }
            })
        });
        state.installed = Some(Installed { nats, observer });
        state.sample();
    }

    pub(super) fn discard(&self) {
        let mut state = self.0.lock().unwrap();
        state.sample();
        state.installed = None;
        state.sample();
    }

    /// `(session installed, continuously unreachable for at least a minute)`.
    pub(super) fn health(&self) -> (bool, bool) {
        let mut state = self.0.lock().unwrap();
        state.sample();
        (
            state.installed.is_some(),
            state
                .since
                .is_some_and(|since| since.elapsed() >= DEGRADE_AFTER),
        )
    }

    pub(super) fn outage_since(&self) -> Option<Instant> {
        let mut state = self.0.lock().unwrap();
        state.sample();
        state.since
    }

    #[cfg(test)]
    pub(super) fn recorded_outage_start(&self) -> Option<Instant> {
        self.0.lock().unwrap().since
    }
}
