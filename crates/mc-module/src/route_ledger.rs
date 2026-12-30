//! Idle ownership of the managed routes that ck-mc opens for chats.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use sha2::{Digest, Sha256};
use subc_client_rs::{CallOptions, CloseRouteOptions, RouteTargetPin, SubcConsumer};
use subc_protocol::{scope::ScopeSelector, BindIdentity, RouteTarget};
use tokio::sync::Notify;
use tokio::time::Instant;

const IDLE: Duration = Duration::from_secs(10 * 60);
const SWEEP_INTERVAL: Duration = Duration::from_secs(60);
const CLOSE_LIMIT: Duration = Duration::from_secs(1);

/// A key in the SDK's managed cache. Only options that change route admission
/// belong here; deadlines and request priority can vary on the same route.
#[derive(PartialEq, Eq, Hash)]
struct Key {
    target: String,
    harness: String,
    session: String,
    scope: Option<ScopeKey>,
    consumer_identity: Option<(String, String)>,
    role_versions: Option<BTreeMap<String, String>>,
    capabilities: Vec<String>,
    pin: Option<RouteTargetPin>,
}

#[derive(PartialEq, Eq, Hash)]
struct ScopeKey {
    owner: String,
    scope_ref: String,
    epoch: Option<u64>,
    proof: Option<[u8; 32]>,
}

impl From<&ScopeSelector> for ScopeKey {
    fn from(scope: &ScopeSelector) -> Self {
        // The SDK treats hold_presence as an open-time hint, not part of
        // the cached route's identity. Both values must share one gate.
        Self {
            owner: serde_json::to_string(&scope.owner).expect("scope owner serializes"),
            scope_ref: scope.scope_ref.clone(),
            epoch: scope.scope_epoch,
            proof: scope
                .bind_proof
                .as_ref()
                .map(|proof| Sha256::digest(proof.as_bytes()).into()),
        }
    }
}

#[derive(Clone)]
pub(super) struct ChatRoute {
    key: Arc<Key>,
    target: RouteTarget,
    identity: BindIdentity,
    close: CloseRouteOptions,
}

impl ChatRoute {
    /// Chat calls can declare capability names but cannot register reverse
    /// request handlers. With handlers, the SDK keys the route by the specific
    /// registry instance; callers cannot read that part of its key.
    pub(super) fn new(
        target: RouteTarget,
        identity: BindIdentity,
        scope: Option<ScopeSelector>,
        options: &CallOptions,
        pin: Option<RouteTargetPin>,
    ) -> Self {
        let mut capabilities = options.consumer_capabilities();
        capabilities.sort_unstable();
        capabilities.dedup();
        let role_versions = options.role_versions.clone().filter(|map| !map.is_empty());
        let key = Key {
            target: serde_json::to_string(&target).expect("route target serializes"),
            harness: identity.harness.clone(),
            session: identity.session.clone(),
            scope: scope.as_ref().map(ScopeKey::from),
            consumer_identity: options
                .consumer_identity
                .as_ref()
                .map(|identity| (identity.module_id.clone(), identity.launch_nonce.clone())),
            role_versions: role_versions.clone(),
            capabilities,
            pin,
        };
        Self {
            key: Arc::new(key),
            target,
            identity,
            close: CloseRouteOptions {
                scope,
                consumer_identity: options.consumer_identity.clone(),
                reverse_requests: options.reverse_requests.clone(),
                role_versions,
                ..CloseRouteOptions::default()
            },
        }
    }

    async fn close(self, consumer: &SubcConsumer) {
        match self.key.pin.clone() {
            Some(pin) => {
                consumer
                    .close_route_with_target_pin(self.target, self.identity, pin, self.close)
                    .await
            }
            None => {
                consumer
                    .close_route(self.target, self.identity, self.close)
                    .await
            }
        }
    }
}

enum Use {
    Active { in_flight: usize, last_end: Instant },
    Closing(Arc<Notify>),
}

struct Entry {
    route: ChatRoute,
    usage: Use,
    epoch: u64,
}

#[derive(Default)]
struct State {
    routes: HashMap<Arc<Key>, Entry>,
    epoch: u64,
    closed_idle: u64,
    sweeping: bool,
}

impl State {
    fn sync_epoch(&mut self, consumer: &SubcConsumer) {
        let epoch = consumer.current_epoch();
        if self.epoch != epoch {
            self.epoch = epoch;
            // None of the idle cache survives reconnect. Keep admitted calls
            // because the SDK may reopen for them, and keep callers waiting
            // for a close until it settles.
            self.routes
                .retain(|_, entry| !matches!(entry.usage, Use::Active { in_flight: 0, .. }));
        }
    }
}

#[derive(Default)]
pub(super) struct Ledger(Mutex<State>);

impl Ledger {
    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(|error| error.into_inner())
    }

    pub(super) fn counts(&self, consumer: &SubcConsumer) -> (usize, u64) {
        let mut state = self.state();
        state.sync_epoch(consumer);
        let open = state
            .routes
            .values()
            .filter(|entry| entry.epoch == state.epoch)
            .count();
        (open, state.closed_idle)
    }

    /// Call on the wire runtime so the lazily started sweep lives there too.
    pub(super) async fn take(
        self: &Arc<Self>,
        consumer: Arc<SubcConsumer>,
        route: ChatRoute,
    ) -> CallLease {
        loop {
            let wait = {
                let mut state = self.state();
                state.sync_epoch(&consumer);
                let epoch = state.epoch;
                let entry = state
                    .routes
                    .entry(route.key.clone())
                    .or_insert_with(|| Entry {
                        route: route.clone(),
                        epoch,
                        usage: Use::Active {
                            in_flight: 0,
                            last_end: Instant::now(),
                        },
                    });
                match &mut entry.usage {
                    Use::Closing(done) => done.clone().notified_owned(),
                    Use::Active { in_flight, .. } => {
                        *in_flight += 1;
                        entry.epoch = epoch;
                        if !state.sweeping {
                            state.sweeping = true;
                            self.start_sweep(&consumer);
                        }
                        return CallLease {
                            ledger: self.clone(),
                            consumer,
                            key: route.key,
                        };
                    }
                }
            };
            wait.await;
        }
    }

    fn start_sweep(self: &Arc<Self>, consumer: &Arc<SubcConsumer>) {
        let ledger = Arc::downgrade(self);
        let consumer = Arc::downgrade(consumer);
        let mut ticks = tokio::time::interval_at(Instant::now() + SWEEP_INTERVAL, SWEEP_INTERVAL);
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        tokio::spawn(async move {
            loop {
                ticks.tick().await;
                let (Some(ledger), Some(consumer)) = (ledger.upgrade(), consumer.upgrade()) else {
                    break;
                };
                ledger.sweep(&consumer).await;
                let mut state = ledger.state();
                if state.routes.is_empty() {
                    state.sweeping = false;
                    break;
                }
            }
        });
    }

    async fn sweep(&self, consumer: &SubcConsumer) {
        let (epoch, due) = {
            let mut state = self.state();
            if state.routes.is_empty() {
                return;
            }
            state.sync_epoch(consumer);
            let now = Instant::now();
            let due = state
                .routes
                .iter()
                .filter(|(_, entry)| entry.usage.is_due(now))
                .map(|(key, _)| key.clone())
                .collect::<Vec<_>>();
            (state.epoch, due)
        };
        for key in due {
            let Some(route) = self.begin_close(consumer, &key, epoch) else {
                continue;
            };
            let close = async {
                if consumer.current_epoch() == epoch {
                    route.close(consumer).await;
                }
            };
            self.finish_close(consumer, &key, epoch, close).await;
        }
    }

    fn begin_close(&self, consumer: &SubcConsumer, key: &Key, epoch: u64) -> Option<ChatRoute> {
        let mut state = self.state();
        state.sync_epoch(consumer);
        if state.epoch != epoch {
            return None;
        }
        let entry = state.routes.get_mut(key)?;
        if !entry.usage.is_due(Instant::now()) {
            return None;
        }
        // Decide under the same lock as take(): either the caller retains
        // the route, or no caller of this key enters until this close is done.
        entry.usage = Use::Closing(Arc::new(Notify::new()));
        Some(entry.route.clone())
    }

    async fn finish_close(
        &self,
        consumer: &SubcConsumer,
        key: &Key,
        epoch: u64,
        close: impl std::future::Future<Output = ()>,
    ) {
        // The SDK removes the cache entry before waiting to queue GOODBYE.
        // On timeout it retires only that old handle in the background; it
        // cannot close a new route opened under this key.
        tokio::select! {
            biased;
            () = close => {},
            () = tokio::time::sleep(CLOSE_LIMIT) => {},
        }
        let mut state = self.state();
        state.sync_epoch(consumer);
        if let Some(Entry {
            usage: Use::Closing(done),
            ..
        }) = state.routes.remove(key)
        {
            if state.epoch == epoch {
                state.closed_idle += 1;
            }
            done.notify_waiters();
        }
    }
}

impl Use {
    fn is_due(&self, now: Instant) -> bool {
        matches!(self, Self::Active { in_flight: 0, last_end } if now.duration_since(*last_end) >= IDLE)
    }
}

pub(super) struct CallLease {
    ledger: Arc<Ledger>,
    consumer: Arc<SubcConsumer>,
    key: Arc<Key>,
}

impl Drop for CallLease {
    fn drop(&mut self) {
        let mut state = self.ledger.state();
        state.sync_epoch(&self.consumer);
        let epoch = state.epoch;
        if let Some(Entry {
            usage: Use::Active {
                in_flight,
                last_end,
            },
            epoch: entry_epoch,
            ..
        }) = state.routes.get_mut(&self.key)
        {
            *in_flight -= 1;
            *last_end = Instant::now();
            // The managed call may have opened a route after reconnecting.
            *entry_epoch = epoch;
        }
    }
}

#[cfg(test)]
#[path = "transport_routes_tests.rs"]
mod tests;
