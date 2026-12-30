use std::{
    future::Future,
    pin::pin,
    sync::Arc,
    task::{Context, Poll, Waker},
};

use mc_share::{
    store::Store,
    test_support::{FakeHub, Keys, SimTime},
    Activity, Engine, Runtime, Version,
};

use crate::{
    context_db::ContextDb,
    shared_store::{records, SqliteStore, TableProjection},
};

pub struct TransitionHub {
    stores: Vec<(Engine, SqliteStore)>,
    hub: FakeHub,
    keys: Keys,
    time: Clock,
}

struct Clock {
    random: SimTime,
    at: i64,
}

impl Runtime for Clock {
    fn now_ms(&self) -> i64 {
        self.at
    }

    fn random(&mut self) -> u128 {
        self.random.random()
    }
}

impl TransitionHub {
    pub fn new(seed: u64) -> Self {
        Self {
            stores: Vec::new(),
            hub: FakeHub::new(1, 80_000, 512 * 1024),
            keys: Keys::new([1]),
            time: Clock {
                random: SimTime::seed(seed),
                at: 1_798_000_000_000,
            },
        }
    }

    pub fn join(&mut self, db: Arc<ContextDb>, computer: String) {
        let engine = Engine::new(computer.clone());
        let store = SqliteStore::new(db)
            .with_winner_hook(TableProjection::new(computer))
            .with_project_eligibility(|_, _| Ok(true));
        self.stores.push((engine, store));
    }

    pub fn rest(&mut self) {
        let mut idle = false;
        for _ in 0..400 {
            let mut quiet = true;
            for (engine, store) in &mut self.stores {
                let future = engine.step(&mut self.hub, store, &self.keys, &mut self.time);
                let activity = match pin!(future).poll(&mut Context::from_waker(Waker::noop())) {
                    Poll::Ready(activity) => activity,
                    Poll::Pending => panic!("the in-memory hub unexpectedly suspended"),
                };
                match activity {
                    Activity::Idle => {}
                    Activity::WaitUntil(wake) => {
                        self.time.at = self.time.at.max(wake);
                        quiet = false;
                    }
                    Activity::Retry | Activity::Progress => quiet = false,
                    Activity::Blocked => panic!("the transition hub has every key and free space"),
                }
            }
            if quiet && idle {
                assert!(self
                    .stores
                    .iter_mut()
                    .all(|(_, store)| !store.has_pending().unwrap()));
                return;
            }
            if quiet {
                idle = true;
                for (engine, _) in &mut self.stores {
                    engine.check_now();
                }
            }
        }
        panic!("converted stores did not come to rest");
    }
}

pub fn shared_versions(db: &ContextDb) -> Vec<Version> {
    db.with_connection(|conn| {
        let ids = conn
            .prepare("SELECT id FROM shared_rows WHERE shared_rank IS NOT NULL ORDER BY id")
            .unwrap()
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        ids.into_iter()
            .map(|id| records::get_row(conn, &id).unwrap().shared.unwrap())
            .collect()
    })
}
