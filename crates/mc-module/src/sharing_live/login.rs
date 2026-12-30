use std::{future::Future, sync::Arc};

use cortexkit_bus_naming::federation::BoxId;
use mc_share::hub::{Hub, Unavailable};
use mc_share_nats::{Dial, NatsHub};
use tokio::{runtime::Handle, sync::watch};

use crate::replica::live::Refusal;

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
/// only the join handle, not the credential work on the module's runtime.
pub(super) fn auth_on_module<F, Request>(
    runtime: Handle,
    authenticate: F,
) -> async_nats::ConnectOptions
where
    F: Fn(Vec<u8>) -> Request + Send + Sync + 'static,
    Request: Future<Output = Result<async_nats::Auth, async_nats::AuthError>> + Send + 'static,
{
    let authenticate = Arc::new(authenticate);
    async_nats::ConnectOptions::with_auth_callback(move |nonce| {
        let authenticate = authenticate.clone();
        on_module(&runtime, async move { authenticate(nonce).await })
    })
}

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

/// Replace with `cortexkit-bus-client`'s `HubLogin` when it can supply
/// credentials and hub identity without opening a connection of its own.
#[derive(Default)]
pub(super) struct UnavailableLogin {
    changes: watch::Sender<u64>,
}

impl HubLogin for UnavailableLogin {
    fn box_id(&self) -> Result<BoxId, Refusal> {
        Err(Refusal::NoBox("hub login is unavailable".into()))
    }

    fn check(&self) -> Result<(), Refusal> {
        Err(Refusal::Failed("hub login is unavailable".into()))
    }

    fn changes(&self) -> watch::Receiver<u64> {
        self.changes.subscribe()
    }

    fn dial(&self, _: &Handle) -> Result<(Dial, String), Refusal> {
        Err(Refusal::Failed("hub login is unavailable".into()))
    }
}

pub(super) trait SessionHub: Hub + Send {
    fn arrivals(&self) -> watch::Receiver<u64>;
    async fn close(&mut self);
}

impl SessionHub for NatsHub {
    fn arrivals(&self) -> watch::Receiver<u64> {
        NatsHub::arrivals(self)
    }

    async fn close(&mut self) {
        NatsHub::close(self).await;
    }
}

pub(super) struct Candidate<H> {
    pub(super) transport: H,
    pub(super) box_id: String,
    pub(super) hub_id: String,
}

pub(super) trait LoginSource: Send + 'static {
    type Transport: SessionHub;

    fn changes(&self) -> watch::Receiver<u64>;
    fn candidate(&mut self) -> Result<Candidate<Self::Transport>, Refusal>;
}

pub(super) struct NatsLogin {
    pub(super) login: std::sync::Arc<dyn HubLogin>,
    pub(super) runtime: Handle,
}

impl LoginSource for NatsLogin {
    type Transport = NatsHub;

    fn changes(&self) -> watch::Receiver<u64> {
        self.login.changes()
    }

    fn candidate(&mut self) -> Result<Candidate<NatsHub>, Refusal> {
        self.login.check()?;
        let box_id = self.login.box_id()?;
        let (dial, hub_id) = self.login.dial(&self.runtime)?;
        let id = box_id.to_string();
        let mut dial = Some(dial);
        Ok(Candidate {
            // Only the task may dial again: a new login must pass the gate
            // with the hub identity it names before opening a socket.
            transport: NatsHub::new(box_id, move || dial.take().ok_or(Unavailable::SessionOver)),
            box_id: id,
            hub_id,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::thread;

    use tokio::{runtime::Builder, sync::oneshot};

    use super::*;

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
