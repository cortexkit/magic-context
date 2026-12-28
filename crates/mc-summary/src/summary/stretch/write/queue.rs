use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use cortexkit_role_compaction::read::SessionRef;
use tokio::sync::oneshot;

const CONCURRENT_WRITES: usize = 2;

type Key = (String, String);

#[derive(Default)]
pub struct Queue(Mutex<State>);

#[derive(Default)]
struct State {
    held: HashMap<Key, Vec<oneshot::Sender<()>>>,
    permits: usize,
    waiters: VecDeque<oneshot::Sender<Permit>>,
}

pub enum Admission<T, W> {
    Ready(T),
    Wait(oneshot::Receiver<W>),
}

impl Queue {
    pub fn key(self: &Arc<Self>, owner: &SessionRef) -> Admission<Lease, ()> {
        use std::collections::hash_map::Entry;
        let mut state = self.0.lock().unwrap();
        let key = (owner.harness.clone(), owner.session.clone());
        match state.held.entry(key.clone()) {
            Entry::Vacant(slot) => {
                slot.insert(Vec::new());
                Admission::Ready(Lease {
                    queue: self.clone(),
                    key,
                })
            }
            Entry::Occupied(mut slot) => {
                let (wake, wait) = oneshot::channel();
                slot.get_mut().retain(|wake| !wake.is_closed());
                slot.get_mut().push(wake);
                Admission::Wait(wait)
            }
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn holds(&self, owner: &SessionRef) -> bool {
        self.0
            .lock()
            .unwrap()
            .held
            .contains_key(&(owner.harness.clone(), owner.session.clone()))
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn key_waiters(&self, owner: &SessionRef) -> usize {
        self.0
            .lock()
            .unwrap()
            .held
            .get(&(owner.harness.clone(), owner.session.clone()))
            .map_or(0, |waiters| {
                waiters.iter().filter(|wake| !wake.is_closed()).count()
            })
    }

    pub fn permit(self: &Arc<Self>) -> Admission<Permit, Permit> {
        let mut state = self.0.lock().unwrap();
        if state.permits < CONCURRENT_WRITES {
            state.permits += 1;
            return Admission::Ready(Permit(Some(self.clone())));
        }
        let (wake, wait) = oneshot::channel();
        state.waiters.retain(|wake| !wake.is_closed());
        state.waiters.push_back(wake);
        Admission::Wait(wait)
    }

    fn release_permit(self: Arc<Self>) {
        let mut state = self.0.lock().unwrap();
        while let Some(wake) = state.waiters.pop_front() {
            // Hand the reserved permit to the oldest waiter before anyone
            // else can take it. A dropped receiver relinquishes its place.
            match wake.send(Permit(Some(self.clone()))) {
                Ok(()) => return,
                Err(mut refused) => {
                    refused.0 = None;
                }
            }
        }
        state.permits -= 1;
    }
}

pub struct Lease {
    queue: Arc<Queue>,
    key: Key,
}

impl Drop for Lease {
    fn drop(&mut self) {
        let waiters = self
            .queue
            .0
            .lock()
            .unwrap()
            .held
            .remove(&self.key)
            .unwrap_or_default();
        for wake in waiters {
            let _ = wake.send(());
        }
    }
}

pub struct Permit(Option<Arc<Queue>>);

impl Drop for Permit {
    fn drop(&mut self) {
        if let Some(queue) = self.0.take() {
            queue.release_permit();
        }
    }
}
