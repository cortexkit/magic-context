//! Full sync replaces the owner's set. Give one task the set and send it work
//! in order, rather than holding a mutex while the daemon answers.

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, OnceLock};

use tokio::sync::{mpsc, oneshot, Mutex};

use super::{ScopeError, State};

type Finish = Box<dyn FnOnce() + Send>;
type Work = Box<dyn FnOnce(State) -> Pin<Box<dyn Future<Output = (State, Finish)> + Send>> + Send>;

#[derive(Clone, Default)]
pub(super) struct Serial {
    queue: Arc<OnceLock<mpsc::UnboundedSender<Work>>>,
    pub(super) state: Arc<Mutex<State>>,
}

impl Serial {
    pub(super) async fn run<T: Send + 'static, F>(
        &self,
        work: impl FnOnce(State) -> F + Send + 'static,
    ) -> Result<T, ScopeError>
    where
        F: Future<Output = (State, T)> + Send + 'static,
    {
        let queue = self.queue.get_or_init(|| {
            let (send, mut receive) = mpsc::unbounded_channel::<Work>();
            let slot = self.state.clone();
            tokio::spawn(async move {
                while let Some(work) = receive.recv().await {
                    let state = std::mem::take(&mut *slot.lock().await);
                    let (state, finish) = work(state).await;
                    *slot.lock().await = state;
                    finish();
                }
            });
            send
        });
        let (send, receive) = oneshot::channel();
        queue
            .send(Box::new(move |state| {
                Box::pin(async move {
                    if send.is_closed() {
                        return (state, Box::new(|| {}) as Finish);
                    }
                    let (state, result) = work(state).await;
                    let finish: Finish = Box::new(move || {
                        let _ = send.send(result);
                    });
                    (state, finish)
                })
            }))
            .map_err(|_| stopped())?;
        receive.await.map_err(|_| stopped())
    }
}

fn stopped() -> ScopeError {
    ScopeError {
        code: "child_scope_owner_unavailable".into(),
        message: "the child scope task stopped".into(),
    }
}

pub(super) async fn disk<T: Send + 'static>(
    state: &mut State,
    work: impl FnOnce(&mut State) -> T + Send + 'static,
) -> T {
    let mut owned = std::mem::take(state);
    let (owned, result) = tokio::task::spawn_blocking(move || {
        let result = work(&mut owned);
        (owned, result)
    })
    .await
    .expect("child scope store operation panicked");
    *state = owned;
    result
}
