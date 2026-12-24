use std::sync::{Arc, Mutex};
use std::time::Duration;

use cortexkit_bus_nats::{NatsConnection, NatsConnectionState};
use tokio::{sync::watch, task::JoinHandle, time::Instant};

use super::LocalLease;

const DEGRADE_AFTER: Duration = Duration::from_secs(60);

/// The health hook can sample the installed connection without taking the
/// session lock, which publishers and renewal may hold across network I/O.
#[derive(Clone)]
pub(super) struct Reachability {
    state: Arc<Mutex<State>>,
    #[cfg(test)]
    observer_gate: Arc<Mutex<Option<Arc<tokio::sync::Notify>>>>,
}

struct State {
    observed: Option<Observed>,
    published: bool,
    since: Option<Instant>,
    /// Set by a test, so real socket work can't lengthen the outage it measures.
    #[cfg(test)]
    clock: Option<Instant>,
}

struct Observed {
    nats: Option<(async_nats::Client, watch::Receiver<NatsConnectionState>)>,
    lease: Option<Arc<LocalLease>>,
    observer: Option<JoinHandle<()>>,
}

impl Drop for Observed {
    fn drop(&mut self) {
        if let Some(observer) = &self.observer {
            observer.abort();
        }
    }
}

impl State {
    fn now(&self) -> Instant {
        #[cfg(test)]
        if let Some(now) = self.clock {
            return now;
        }
        Instant::now()
    }

    fn sample(&mut self) -> bool {
        let reachable = self.observed.as_ref().is_some_and(|installed| {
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
        } else if let Some(disconnected) = self
            .observed
            .as_ref()
            .and_then(|socket| socket.lease.as_ref())
            .and_then(|lease| lease.disconnected_at())
        {
            // The connection's own callbacks retain the latest outage start,
            // even if the state receiver missed a brief reconnect.
            self.since = Some(disconnected);
        } else {
            let now = self.now();
            self.since.get_or_insert(now);
        }
        reachable
    }
}

impl Reachability {
    pub(super) fn new(started: Instant) -> Self {
        Self {
            state: Arc::new(Mutex::new(State {
                observed: None,
                published: false,
                since: Some(started),
                #[cfg(test)]
                clock: None,
            })),
            #[cfg(test)]
            observer_gate: Arc::default(),
        }
    }

    #[cfg(test)]
    pub(super) fn hold_observer(&self) -> Arc<tokio::sync::Notify> {
        // Let connection callbacks run while this observer waits. Tokio's
        // state watch can then coalesce a complete reconnect between samples.
        let gate = Arc::new(tokio::sync::Notify::new());
        *self.observer_gate.lock().unwrap() = Some(gate.clone());
        gate
    }

    pub(super) fn install(
        &self,
        connection: Option<&NatsConnection>,
        lease: Option<&Arc<LocalLease>>,
    ) {
        let mut state = self.state.lock().unwrap();
        state.sample();
        let nats =
            connection.map(|connection| (connection.client(), connection.connection_state()));
        let observer = nats.as_ref().map(|(_, events)| {
            let mut events = events.clone();
            let current = Arc::downgrade(&self.state);
            #[cfg(test)]
            let observer_gate = self.observer_gate.lock().unwrap().clone();
            tokio::spawn(async move {
                #[cfg(test)]
                if let Some(gate) = observer_gate {
                    gate.notified().await;
                }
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
        state.observed = Some(Observed {
            nats,
            lease: lease.cloned(),
            observer,
        });
        state.published = true;
        state.sample();
    }

    /// Stop reporting a session as available to callers without losing the
    /// observation of the socket it still holds.
    pub(super) fn unpublish(&self) {
        let mut state = self.state.lock().unwrap();
        state.sample();
        state.published = false;
    }

    #[cfg(test)]
    pub(super) fn discard(&self) {
        let mut state = self.state.lock().unwrap();
        state.sample();
        state.observed = None;
        state.published = false;
        state.sample();
    }

    /// `(session installed or its kept socket reachable, continuously unreachable for at least a minute)`.
    pub(super) fn health(&self) -> (bool, bool) {
        let mut state = self.state.lock().unwrap();
        let reachable = state.sample();
        let now = state.now();
        (
            state.published || reachable,
            state
                .since
                .is_some_and(|since| now.saturating_duration_since(since) >= DEGRADE_AFTER),
        )
    }

    pub(super) fn outage_since(&self) -> Option<Instant> {
        let mut state = self.state.lock().unwrap();
        state.sample();
        state.since
    }

    /// Stop this clock `elapsed` after the outage's recorded start.
    #[cfg(test)]
    pub(super) fn set_clock(&self, start: Instant, elapsed: Duration) {
        self.state.lock().unwrap().clock = Some(start + elapsed);
    }

    #[cfg(test)]
    pub(super) fn recorded_outage_start(&self) -> Option<Instant> {
        self.state.lock().unwrap().since
    }
}
