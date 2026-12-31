use std::{sync::Arc, time::Duration};

#[cfg(test)]
use std::future::Future;

use cortexkit_bus_naming::federation::BoxId;
use mc_share::hub::{Hub, Unavailable};
use mc_share_nats::{Dial, NatsHub};
#[cfg(test)]
use tokio::runtime::Handle;
use tokio::{sync::watch, time::Instant};

use crate::replica::live::{refusal, Refusal, RETRY_FIRST, RETRY_MAX};

#[cfg(test)]
pub(super) trait HubLogin: Send + Sync + 'static {
    fn box_id(&self) -> Result<BoxId, Refusal>;

    /// A snapshot of the current credential state. No vault or bus calls.
    fn check(&self) -> Result<(), Refusal>;

    fn changes(&self) -> watch::Receiver<u64>;

    /// Return a fresh single-connection login, including the hub it names.
    /// Any work started by its authentication callback that can outlive the
    /// socket must be spawned on `runtime`, not the NATS session runtime.
    fn dial(&self, runtime: &Handle) -> Result<(Dial, String), Refusal>;
}

/// A session may disappear during authentication. Dropping its await drops
/// only the join handle, not the work on the module's runtime.
#[cfg(test)]
fn on_module(
    runtime: &Handle,
    request: impl Future<Output = Result<async_nats::Auth, async_nats::AuthError>> + Send + 'static,
) -> impl Future<Output = Result<async_nats::Auth, async_nats::AuthError>> + Send + 'static {
    let task = runtime.spawn(request);
    async move {
        task.await
            .map_err(|_| async_nats::AuthError::new("module_auth_interrupted"))?
    }
}

pub(super) trait SessionHub: Hub + Send {
    fn arrivals(&self) -> watch::Receiver<u64>;
    async fn close(&mut self);
    fn mailbox_missing(&self) -> bool {
        false
    }
}

impl SessionHub for NatsHub {
    fn arrivals(&self) -> watch::Receiver<u64> {
        NatsHub::arrivals(self)
    }

    async fn close(&mut self) {
        NatsHub::close(self).await;
    }

    fn mailbox_missing(&self) -> bool {
        NatsHub::mailbox_missing(self)
    }
}

pub(super) struct Candidate<H> {
    pub(super) transport: H,
    pub(super) box_id: String,
    pub(super) hub_id: String,
}

pub(super) trait LoginSource: Send + 'static {
    type Transport: SessionHub;

    fn changes(&self) -> Option<watch::Receiver<u64>>;
    async fn candidate(&mut self) -> Result<Candidate<Self::Transport>, Refusal>;

    fn retry_at(&self) -> Option<Instant> {
        None
    }
}

#[cfg(test)]
pub(super) struct NatsLogin {
    pub(super) login: std::sync::Arc<dyn HubLogin>,
    pub(super) runtime: Handle,
}

#[cfg(test)]
impl LoginSource for NatsLogin {
    type Transport = NatsHub;

    fn changes(&self) -> Option<watch::Receiver<u64>> {
        Some(self.login.changes())
    }

    async fn candidate(&mut self) -> Result<Candidate<NatsHub>, Refusal> {
        self.login.check()?;
        let box_id = self.login.box_id()?;
        let (dial, hub_id) = self.login.dial(&self.runtime)?;
        Ok(candidate(box_id, dial, hub_id))
    }
}

fn candidate(box_id: BoxId, dial: Dial, hub_id: String) -> Candidate<NatsHub> {
    let id = box_id.to_string();
    let mut dial = Some(dial);
    Candidate {
        // A new connection must pass the gate with the hub identity it names.
        transport: NatsHub::new(box_id, move || dial.take().ok_or(Unavailable::SessionOver)),
        box_id: id,
        hub_id,
    }
}

pub(super) struct LocalLogin {
    pub(super) consumer: crate::transport::SharedConsumer,
    pub(super) login: Option<cortexkit_bus_client::HubLogin>,
    pub(super) changes: Option<watch::Receiver<u64>>,
    pub(super) retry: Option<(Instant, Refusal)>,
    pub(super) pause: Duration,
}

impl LocalLogin {
    pub(super) fn new(consumer: crate::transport::SharedConsumer) -> Self {
        Self {
            consumer,
            login: None,
            changes: None,
            retry: None,
            pause: RETRY_FIRST,
        }
    }

    fn refused(&mut self, reason: Refusal) -> Refusal {
        self.login = None;
        self.changes = None;
        self.retry = Some((Instant::now() + self.pause, reason.clone()));
        self.pause = (self.pause * 2).min(RETRY_MAX);
        reason
    }
}

#[cfg(test)]
mod retry_tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn consecutive_login_refusals_delay_the_next_real_open_up_to_five_minutes() {
        let mut login = LocalLogin::new(crate::transport::SharedConsumer::to(
            "unused-test-bus".into(),
        ));
        for seconds in [5, 10, 20, 40, 80, 160, 300, 300] {
            let refusal = Refusal::NotGranted;
            assert_eq!(login.refused(refusal.clone()), refusal);
            let pause = Duration::from_secs(seconds);
            assert_eq!(login.retry_at(), Some(Instant::now() + pause));
            tokio::time::advance(pause - Duration::from_millis(1)).await;
            assert!(matches!(login.candidate().await, Err(Refusal::NotGranted)));
            tokio::time::advance(Duration::from_millis(1)).await;
        }
    }
}

impl LoginSource for LocalLogin {
    type Transport = NatsHub;

    fn changes(&self) -> Option<watch::Receiver<u64>> {
        self.changes.clone()
    }

    fn retry_at(&self) -> Option<Instant> {
        self.retry.as_ref().map(|(at, _)| *at)
    }

    async fn candidate(&mut self) -> Result<Candidate<NatsHub>, Refusal> {
        use cortexkit_bus_client::{BusClientOptions, HubLogin};

        if let Some((at, reason)) = &self.retry {
            if Instant::now() < *at {
                return Err(reason.clone());
            }
        }
        self.retry = None;
        if self
            .changes
            .as_ref()
            .is_some_and(|watch| watch.has_changed().is_err())
        {
            let reason = self
                .login
                .as_ref()
                .and_then(|login| login.check().err())
                .map(refusal)
                .unwrap_or_else(|| Refusal::Failed("hub login upkeep stopped".into()));
            return Err(self.refused(reason));
        }
        if self.login.is_none() {
            let consumer = Arc::clone(self.consumer.get().await.map_err(Refusal::NoBox)?);
            crate::tls::ensure_provider();
            let options = BusClientOptions::new(crate::MODULE_ID).map_err(refusal)?;
            // The owner drives this future with the module runtime's Handle.
            // Upkeep and signing do not depend on the NATS session runtime.
            match HubLogin::open(consumer, options).await {
                Ok(login) => {
                    self.changes = Some(login.changes());
                    self.login = Some(login);
                }
                Err(error) => return Err(self.refused(refusal(error))),
            }
        }
        if let Some(changes) = self.changes.as_mut() {
            changes.borrow_and_update();
        }
        let login = self.login.as_ref().expect("login was opened");
        if let Err(error) = login.check() {
            let reason = refusal(error);
            return Err(if reason == Refusal::NotGranted {
                self.refused(reason)
            } else {
                reason
            });
        }
        let box_id = login
            .box_id()
            .ok_or_else(|| Refusal::NoBox("hub login has no box id".into()))?;
        let dial = match login.dial().await.map_err(refusal) {
            Ok(dial) => dial,
            Err(Refusal::NotGranted) => return Err(self.refused(Refusal::NotGranted)),
            Err(reason) => return Err(reason),
        };
        let hub = dial
            .hub
            .ok_or_else(|| Refusal::Failed("hub login has no hub id".into()))?;
        let mut candidate = candidate(
            box_id,
            Dial {
                address: dial.address,
                options: dial.options,
            },
            hub.id().to_owned(),
        );
        candidate.transport = candidate.transport.with_inbox_prefix(dial.inbox_prefix);
        self.pause = RETRY_FIRST;
        Ok(candidate)
    }
}

#[cfg(test)]
mod tests {
    use std::thread;

    use tokio::{runtime::Builder, sync::oneshot};

    use super::*;

    #[tokio::test(start_paused = true)]
    async fn a_closed_credential_watch_requests_one_reopen_not_a_spin() {
        let mut login = LocalLogin::new(crate::transport::SharedConsumer::to(
            "unused-test-bus".into(),
        ));
        let (sender, receiver) = watch::channel(0);
        login.changes = Some(receiver);
        drop(sender);

        let at = Instant::now();
        for _ in 0..3 {
            assert!(matches!(login.candidate().await, Err(Refusal::Failed(_))));
            assert_eq!(login.retry_at(), Some(at + RETRY_FIRST));
            assert!(login.changes().is_none());
        }
        assert_eq!(Instant::now(), at);
    }

    #[tokio::test]
    async fn auth_work_outlives_the_session_runtime_that_started_it() {
        let module = Handle::current();
        let module_thread = thread::current().id();
        let (gone, session_gone) = oneshot::channel();
        let (completed, complete) = oneshot::channel();
        thread::spawn(move || {
            let session = Builder::new_current_thread().enable_all().build().unwrap();
            session.block_on(async {
                let callback = on_module(&module, async move {
                    session_gone.await.unwrap();
                    assert_eq!(thread::current().id(), module_thread);
                    completed.send(()).unwrap();
                    Ok(async_nats::Auth::new())
                });
                drop(callback);
            });
            drop(session);
            gone.send(()).unwrap();
        })
        .join()
        .unwrap();
        complete.await.unwrap();
    }
}
