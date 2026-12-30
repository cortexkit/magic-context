use std::{
    cell::RefCell,
    collections::VecDeque,
    future::Future,
    pin::Pin,
    rc::Rc,
    task::{Context, Poll, Waker},
};

use super::{memory_hub::ScheduledHub, model::ModelStore, Keys, SimTime};
#[cfg(test)]
use crate::store::MemoryStore;
use crate::{
    store::{
        CarriedTotals, MailboxLog, RememberedMessage, Snapshot, SnapshotReader, Store, Unavailable,
        Update,
    },
    wire::Part,
    Activity, Engine, Rank, Version,
};

pub(super) struct Disk<S>(pub(super) Rc<RefCell<S>>);

impl<S> Clone for Disk<S> {
    fn clone(&self) -> Self {
        Self(Rc::clone(&self.0))
    }
}

pub(super) struct ReadCut {
    metadata: Snapshot,
    parts: VecDeque<Part>,
}

impl SnapshotReader for ReadCut {
    fn metadata(&self) -> Snapshot {
        self.metadata.clone()
    }

    fn next_part(&mut self) -> Result<Option<Part>, Unavailable> {
        Ok(self.parts.pop_front())
    }
}

macro_rules! transaction {
    ($name:ident($($arg:ident: $ty:ty),*) -> $value:ty) => {
        fn $name(&mut self, $($arg: $ty),*) -> Result<$value, Unavailable> {
            self.0.borrow_mut().$name($($arg),*)
        }
    };
}

impl<S: Store + 'static> Store for Disk<S> {
    type ReadSnapshot<'a> = ReadCut;

    transaction!(commit_local(expected: Option<Rank>, version: Version, may_leave: bool) -> bool);
    transaction!(state() -> crate::store::State);
    transaction!(pending(limit: usize) -> Vec<Version>);
    transaction!(has_pending() -> bool);
    transaction!(next_carried() -> Option<RememberedMessage>);
    transaction!(opened(digest: &str) -> bool);
    transaction!(file_has_opened(file: &str) -> bool);
    transaction!(unopened(after: Option<&str>, limit: usize) -> Vec<(String, RememberedMessage)>);
    transaction!(carried_ids(after: Option<&str>, limit: usize) -> Vec<String>);
    transaction!(carried_totals() -> CarriedTotals);
    transaction!(mailbox_log(first: u64, at: u64, retain: usize) -> MailboxLog);
    transaction!(private_count() -> usize);
    transaction!(row_ids(after: Option<&str>, limit: usize) -> Vec<String>);
    transaction!(apply(update: Update) -> ());

    fn snapshot(&mut self) -> Result<ReadCut, Unavailable> {
        // The small model takes an owned read cut so the scheduler can edit
        // the live store while an upload is waiting. The underlying store's
        // ordinary snapshot iterator is still exercised by the fixed cases.
        let mut disk = self.0.borrow_mut();
        let mut read = disk.snapshot()?;
        let mut parts = VecDeque::new();
        let metadata = read.metadata();
        while let Some(part) = read.next_part()? {
            parts.push_back(part);
        }
        Ok(ReadCut { metadata, parts })
    }
}

type Turn = Pin<Box<dyn Future<Output = (Engine, Activity)>>>;

pub(super) struct Replica<S> {
    pub(super) name: String,
    pub(super) keys: Keys,
    pub(super) store: Disk<S>,
    engine: Option<Engine>,
    active: Option<Turn>,
    check: bool,
}

#[cfg(test)]
impl Replica<MemoryStore> {
    pub(super) fn new(name: &str, keys: Keys) -> Self {
        Self::with_store(name, keys, MemoryStore::default())
    }
}

impl<S: ModelStore> Replica<S> {
    pub(super) fn with_store(name: &str, keys: Keys, store: S) -> Self {
        Self {
            name: name.into(),
            keys,
            store: Disk(Rc::new(RefCell::new(store))),
            engine: Some(Engine::new(name.into())),
            active: None,
            check: false,
        }
    }

    pub(super) fn stop(&mut self) {
        self.active = None;
        self.engine = Some(Engine::new(self.name.clone()));
    }

    pub(super) fn check_now(&mut self) {
        self.check = true;
    }

    pub(super) fn put(&mut self, version: Version, export: bool) {
        let expected = self.store.0.borrow().winner_rank(version.id());
        assert!(self.store.commit_local(expected, version, export).unwrap());
    }

    pub(super) fn in_flight(&self) -> bool {
        self.active.is_some()
    }

    pub(super) fn poll(&mut self, hub: &ScheduledHub, time: &mut SimTime) -> Poll<Activity> {
        let active = self.active.get_or_insert_with(|| {
            let mut engine = self.engine.take().unwrap();
            if std::mem::take(&mut self.check) {
                engine.check_now();
            }
            let mut hub = hub.clone();
            let mut store = self.store.clone();
            let keys = self.keys.clone();
            let mut time = SimTime {
                clock: time.clock,
                ..SimTime::seed(time.draw(u64::MAX))
            };
            Box::pin(async move {
                let result = engine.step(&mut hub, &mut store, &keys, &mut time).await;
                (engine, result)
            })
        });
        match active
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
        {
            Poll::Pending => Poll::Pending,
            Poll::Ready((engine, result)) => {
                self.engine = Some(engine);
                self.active = None;
                Poll::Ready(result)
            }
        }
    }
}
