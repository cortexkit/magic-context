use std::time::Duration;

use cortexkit_bus_naming::federation::HUB_MEMORY_BOX_STREAM;
use futures_util::FutureExt as _;
use mc_db::shared_store::change_over::{self as db_change, OldStream};
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};
use tokio::{sync::Notify, time::Instant};

use crate::context_db::ContextDb;

use super::{busy, DbRetry, FirstRun, Health, Management, GRACE, INTERVAL, RETENTION};
use crate::replica::{
    apply::UNREAD,
    format_floor,
    hub::StreamInfo,
    hub_gate::Admission,
    nats::{HubStream, RolloutInfo, STREAM},
    Replica,
};

const KEY: &str = "shared_memories_seal_seen";

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct Seen {
    hub: String,
    created: Option<String>,
    at: i64,
}

#[derive(Clone)]
enum Tail {
    Present(StreamInfo),
    Removed,
}

pub(in crate::replica) struct Legacy {
    first: FirstRun,
    seen: Option<Seen>,
    loaded: bool,
    dirty: bool,
    tail: Option<Tail>,
    final_reread: Option<(Seen, OldStream)>,
    look_at: Instant,
    db_at: Instant,
    db_retry: DbRetry,
    pub(super) management: Management,
}

impl Legacy {
    #[cfg(test)]
    pub(in crate::replica) fn fixture(first: i64, management: Management) -> Self {
        Self::new(
            FirstRun {
                local: first,
                hub: first,
            },
            management,
        )
    }

    pub(super) fn new(first: FirstRun, management: Management) -> Self {
        Self {
            first,
            seen: None,
            loaded: false,
            dirty: false,
            tail: None,
            final_reread: None,
            look_at: Instant::now(),
            db_at: Instant::now(),
            db_retry: DbRetry::default(),
            management,
        }
    }

    pub(in crate::replica) fn connected(&mut self) {
        self.look_at = Instant::now();
        self.tail = None;
        self.final_reread = None;
        self.management.wake();
    }

    pub(in crate::replica) fn next(&self) -> Instant {
        let next = self.look_at.min(self.management.next());
        if self.db_at > Instant::now() {
            next.min(self.db_at)
        } else {
            next
        }
    }

    pub(in crate::replica) fn management_next(&self) -> Instant {
        self.management.next()
    }

    pub(in crate::replica) fn draining(&self) -> bool {
        !self.loaded || self.seen.is_some()
    }

    pub(in crate::replica) async fn disconnected(&mut self, health: &Health) {
        self.management
            .poll(false, false, self.first.hub, health)
            .await;
    }

    pub(in crate::replica) async fn poll(
        &mut self,
        replica: &Replica,
        wire: &dyn HubStream,
        hub_id: Option<&str>,
        admission: &Admission<'_>,
        health: &Health,
    ) {
        if !self.loaded && Instant::now() >= self.db_at {
            let result = replica.db.with_connection(read_seen);
            match result {
                Ok(seen) => {
                    self.seen = seen;
                    self.loaded = true;
                    self.look_at = Instant::now();
                    self.db_retry.recovered(health);
                }
                Err(error) => self.retry(health, error),
            }
        }
        let mut new_and_empty = false;
        if Instant::now() >= self.look_at {
            self.look_at = Instant::now() + INTERVAL;
            if self.loaded && self.management.capability().await == Some(true) {
                if let Some(hub) = hub_id {
                    if admission.boundary().await.is_ok() {
                        let before = self.seen.clone();
                        match self.probe(&replica.db, wire, hub).await {
                            Ok(empty) => {
                                // The probe reports emptiness only for a newly created store.
                                new_and_empty = empty;
                                if self.seen.is_some() {
                                    replica.reset_rereads();
                                }
                                if before.is_none() && self.seen.is_some() {
                                    tracing::info!("ck-mc: shared memories: mailbox found; reading the legacy stream without sending");
                                }
                            }
                            Err(error) => {
                                self.retry(health, error);
                                self.look_at = self.db_at;
                            }
                        }
                    }
                }
            }
        }
        if !new_and_empty
            && self.first.local == 0
            && self.seen.is_none()
            && self.management.next() <= Instant::now()
            && self.management.capability().await == Some(true)
            && admission.boundary().await.is_ok()
        {
            new_and_empty = matches!(
                wire.rollout_info(STREAM).await,
                Ok(Some(RolloutInfo { messages: 0, .. }))
            );
        }
        health.set_draining(self.draining());
        if self
            .management
            .poll(false, new_and_empty, self.first.hub, health)
            .await
        {
            self.look_at = Instant::now();
        }
    }

    async fn probe(
        &mut self,
        db: &ContextDb,
        wire: &dyn HubStream,
        hub: &str,
    ) -> rusqlite::Result<bool> {
        self.tail = None;
        match wire.rollout_info(HUB_MEMORY_BOX_STREAM).await {
            Err(_) => Ok(false),
            Ok(None) => {
                if self.seen.is_some() {
                    db.with_connection(|conn| {
                        conn.execute("DELETE FROM context_store_meta WHERE key = ?1", [KEY])
                    })?;
                    self.seen = None;
                    self.dirty = false;
                    tracing::info!(
                        "ck-mc: shared memories: mailbox gone; resuming the legacy stream"
                    );
                }
                Ok(self.first.local == 0
                    && matches!(
                        wire.rollout_info(STREAM).await,
                        Ok(Some(RolloutInfo { messages: 0, .. }))
                    ))
            }
            Ok(Some(_)) => {
                // Remember the mailbox immediately, even when the sealed
                // stream has no usable reply and the cutoff is not known.
                let at = crate::memory_writes::now_ms();
                self.save_seen(db, remember(self.seen.as_ref(), hub, None, at))?;
                let old = wire.rollout_info(STREAM).await;
                let created = old
                    .as_ref()
                    .ok()
                    .and_then(Option::as_ref)
                    .map(|reply| reply.info.created.as_str());
                let seen = remember(self.seen.as_ref(), hub, created, at);
                self.save_seen(db, seen)?;
                self.tail = match old {
                    Ok(Some(reply)) if reply.sealed => Some(Tail::Present(reply.info)),
                    Ok(None) => Some(Tail::Removed),
                    _ => None,
                };
                Ok(false)
            }
        }
    }

    fn save_seen(&mut self, db: &ContextDb, seen: Seen) -> rusqlite::Result<()> {
        self.dirty |= self.seen.as_ref() != Some(&seen);
        self.seen = Some(seen);
        if self.dirty {
            let value = serde_json::to_string(&self.seen).expect("fixed rollout metadata");
            db.with_connection(|conn| {
                conn.execute(
                    "INSERT INTO context_store_meta (key, value) VALUES (?1, ?2)
                      ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                    params![KEY, value],
                )
            })?;
            self.dirty = false;
        }
        Ok(())
    }

    pub(in crate::replica) fn has_tail(&self) -> bool {
        self.tail.is_some()
    }

    pub(in crate::replica) fn missing_key_cutoff(&self) -> Option<u64> {
        self.cutoff_at(crate::memory_writes::now_ms())
    }

    fn cutoff_at(&self, now: i64) -> Option<u64> {
        let Tail::Present(info) = self.tail.as_ref()? else {
            return None;
        };
        let seen = self.seen.as_ref()?;
        (now.saturating_sub(seen.at) >= GRACE).then_some(info.last_seq)
    }

    pub(in crate::replica) async fn begin_if_ready(
        &mut self,
        replica: &Replica,
        wire: &dyn HubStream,
        hub: Option<&str>,
        admission: &Admission<'_>,
        health: &Health,
        epoch_wake: &Notify,
    ) -> bool {
        if !self.loaded || self.dirty || Instant::now() < self.db_at {
            return false;
        }
        let now = crate::memory_writes::now_ms();
        if !self.first.can_begin(now) {
            return false;
        }
        let (Some(tail), Some(seen), Some(hub)) = (&self.tail, &self.seen, hub) else {
            return false;
        };
        let expired = now.saturating_sub(seen.at) >= GRACE;
        let old = match ready(&replica.db, tail, expired) {
            Ok(Some(old)) => old,
            Ok(None) => return false,
            Err(error) => {
                self.retry(health, error);
                return false;
            }
        };
        if matches!(tail, Tail::Present(_)) && old.gap {
            let proof = (seen.clone(), old);
            if self.final_reread.as_ref() != Some(&proof) {
                // There may be more missing-key records now than there were
                // before the tail was reached. Sweep them all with today's keys.
                self.final_reread = Some(proof);
                replica.reset_rereads();
                return false;
            }
            if !replica.rereads_exhausted() {
                return false;
            }
        }
        // A move after the last scheduled look must not turn a new hub with
        // an open legacy stream into a conversion of the previous hub's tail.
        if self.management.capability().await != Some(true) || admission.boundary().await.is_err() {
            return false;
        }
        let last = self.seen.clone();
        if let Err(error) = self.probe(&replica.db, wire, hub).await {
            self.retry(health, error);
            return false;
        }
        health.set_draining(self.draining());
        if last != self.seen || self.tail.as_ref().is_none_or(|tail| !same_tail(tail, old)) {
            return false;
        }
        if let Some(Tail::Present(tail)) = &self.tail {
            // A backup can preserve the stream creation time and last number
            // while replacing the message at our position. Recheck that
            // witness before certifying a drain, even on a fresh connection.
            let Ok(checked) = replica.check_stream(admission).await else {
                return false;
            };
            if checked.created != tail.created || checked.last_seq != tail.last_seq {
                return false;
            }
        }
        let current = ready(
            &replica.db,
            self.tail.as_ref().expect("confirmed tail"),
            expired,
        );
        match current {
            Ok(Some(current)) if current == old => {}
            Ok(_) => return false,
            Err(error) => {
                self.retry(health, error);
                return false;
            }
        }
        if admission.checkpoint().await.is_err() {
            return false;
        }
        if old.gap
            && matches!(self.tail, Some(Tail::Present(_)))
            && epoch_wake.notified().now_or_never().is_some()
        {
            replica.reset_rereads();
            return false;
        }
        // The old stream is deleted this long after its seal at the earliest.
        // Without it, a younger edit is still newer than all it settled.
        let stamped_from = match self.tail {
            Some(Tail::Present(_)) => 0,
            _ => now.saturating_sub(RETENTION),
        };
        match begin(&replica.db, old, stamped_from) {
            Ok(()) => {
                self.db_retry.recovered(health);
                tracing::info!(last_seq = old.last_seq, gap = old.gap,
                    elapsed_ms = now.saturating_sub(last.as_ref().map_or(now, |seen| seen.at)),
                    "ck-mc: shared memories: sealed stream reading finished; legacy capture replaced");
                true
            }
            Err(BeginError::Database(error)) => {
                self.retry(health, error);
                false
            }
            Err(BeginError::Floor(error)) => {
                self.db_at = Instant::now() + self.db_retry.failed(health, &error);
                false
            }
        }
    }

    fn retry(&mut self, health: &Health, error: rusqlite::Error) {
        let pause = if busy(&error) {
            Duration::from_millis(10)
        } else {
            self.db_retry.failed(health, &error)
        };
        self.db_at = Instant::now() + pause;
        self.look_at = self.look_at.min(self.db_at);
    }
}

#[cfg(test)]
#[path = "missing_keys_tests.rs"]
mod missing_keys_tests;

#[cfg(test)]
#[path = "fences_tests.rs"]
mod fences_tests;

#[derive(Debug)]
enum BeginError {
    Floor(std::io::Error),
    Database(rusqlite::Error),
}

fn begin(db: &ContextDb, old: OldStream, stamped_from: i64) -> Result<(), BeginError> {
    format_floor::raise(&db.path).map_err(BeginError::Floor)?;
    db_change::begin_from(db, old, stamped_from).map_err(BeginError::Database)
}

fn read_seen(conn: &mut rusqlite::Connection) -> rusqlite::Result<Option<Seen>> {
    conn.query_row(
        "SELECT value FROM context_store_meta WHERE key = ?1",
        [KEY],
        |row| {
            serde_json::from_str(&row.get::<_, String>(0)?).map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(
                    0,
                    rusqlite::types::Type::Text,
                    Box::new(error),
                )
            })
        },
    )
    .optional()
}

fn remember(last: Option<&Seen>, hub: &str, created: Option<&str>, now: i64) -> Seen {
    let same = last.filter(|last| {
        last.hub == hub
            && (last.created.is_none() || created.is_none() || last.created.as_deref() == created)
    });
    Seen {
        hub: hub.into(),
        created: created
            .map(str::to_owned)
            .or_else(|| same.and_then(|seen| seen.created.clone())),
        at: same.map_or(now, |seen| seen.at),
    }
}

fn ready(db: &ContextDb, tail: &Tail, expired: bool) -> rusqlite::Result<Option<OldStream>> {
    db.with_connection(|conn| {
        let (position, created, reread): (u64, Option<String>, bool) = conn.query_row(&format!(
            "SELECT stream_seq, stream_created,
             EXISTS(SELECT 1 FROM replica_restore) OR EXISTS(SELECT 1 FROM replica_rejects WHERE {UNREAD})
             FROM replica_state WHERE id = 1"), [], |row| Ok((crate::store::read_unsigned(row, 0)?, row.get(1)?, row.get(2)?)))?;
        let Tail::Present(info) = tail else { return Ok(Some(OldStream { last_seq: position, gap: true })); };
        if created.as_deref() != Some(&info.created) { return Ok(None); }
        Ok((position >= info.last_seq && (!reread || expired)).then_some(OldStream { last_seq: info.last_seq, gap: reread }))
    })
}

fn same_tail(tail: &Tail, expected: OldStream) -> bool {
    match tail {
        Tail::Present(info) => info.last_seq == expected.last_seq,
        Tail::Removed => expected.gap,
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::VecDeque, sync::Mutex};

    use super::super::DAY;
    use super::*;
    use crate::replica::{
        hub::{Ack, HubMessage},
        nats::{Fault, Following},
    };

    type ProbeReply = Result<Option<RolloutInfo>, Fault>;

    struct Wire(Mutex<VecDeque<(&'static str, ProbeReply)>>);

    #[async_trait::async_trait]
    impl HubStream for Wire {
        async fn publish(&self, _: &str, _: &str, _: Vec<u8>) -> Result<Ack, Fault> {
            panic!("a mailbox probe published a message");
        }

        async fn info(&self) -> Result<StreamInfo, Fault> {
            panic!("stream absence must use a typed reply");
        }

        async fn get(&self, _: u64) -> Result<Option<HubMessage>, Fault> {
            panic!("a mailbox probe read a message");
        }

        async fn follow(&self, _: u64) -> Result<Following, Fault> {
            panic!("a mailbox probe opened a consumer");
        }

        async fn rollout_info(&self, name: &str) -> ProbeReply {
            let (expected, reply) = self
                .0
                .lock()
                .unwrap()
                .pop_front()
                .expect("extra stream request");
            assert_eq!(name, expected);
            reply
        }
    }

    #[tokio::test(start_paused = true)]
    async fn found_mailbox_survives_silence_and_a_restart_but_absence_allows_legacy_again() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mc.db");
        let db = ContextDb::create_for_tests(&path).unwrap();
        let rollout = || {
            Legacy::new(
                FirstRun { hub: 1, local: 1 },
                Management::new(crate::transport::SharedConsumer::to(
                    "unused-test-bus".into(),
                )),
            )
        };
        let found = |name, sealed| {
            Ok(Some(RolloutInfo {
                info: StreamInfo {
                    created: name,
                    last_seq: 7,
                    space: Default::default(),
                },
                messages: 7,
                sealed,
            }))
        };
        let wire = Wire(Mutex::new(VecDeque::from([
            (HUB_MEMORY_BOX_STREAM, found("box".into(), false)),
            (STREAM, found("old".into(), true)),
            (HUB_MEMORY_BOX_STREAM, found("box".into(), false)),
            (STREAM, found("old".into(), false)),
            (HUB_MEMORY_BOX_STREAM, found("box".into(), false)),
            (STREAM, Err(Fault::Failed("old stream was silent".into()))),
            (
                HUB_MEMORY_BOX_STREAM,
                Err(Fault::Failed("timed out".into())),
            ),
            (HUB_MEMORY_BOX_STREAM, Ok(None)),
        ])));
        let mut legacy = rollout();
        legacy.loaded = true;
        assert!(!legacy.draining());
        assert!(!legacy.probe(&db, &wire, "home").await.unwrap());
        assert!(legacy.draining());
        assert!(legacy.has_tail());
        legacy.probe(&db, &wire, "home").await.unwrap();
        assert!(legacy.draining());
        assert!(
            !legacy.has_tail(),
            "an open stream cannot supply a sealed cutoff"
        );
        legacy.probe(&db, &wire, "home").await.unwrap();
        assert!(legacy.draining());
        assert!(
            !legacy.has_tail(),
            "silence does not prove that the old stream was removed"
        );
        let seen = legacy.seen.clone();
        drop(legacy);
        drop(db);

        let db = ContextDb::open(&path).unwrap();
        let mut legacy = rollout();
        legacy.seen = db.with_connection(read_seen).unwrap();
        legacy.loaded = true;
        assert_eq!(legacy.seen, seen);
        legacy.probe(&db, &wire, "moved").await.unwrap();
        assert!(legacy.draining());
        assert!(!legacy.has_tail());
        assert_eq!(legacy.seen, seen);
        legacy.probe(&db, &wire, "moved").await.unwrap();
        assert!(!legacy.draining());
        assert_eq!(db.with_connection(read_seen).unwrap(), None);
        assert!(wire.0.into_inner().unwrap().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn an_older_neighbor_keeps_its_refused_sends_and_brings_them_to_the_mailbox() {
        use crate::replica::{
            hub::InMemoryHub,
            test_support::{box_of, memory, Computer},
        };
        use mc_db::shared_changes::test_support::TransitionHub;

        let hub = InMemoryHub::new();
        let newer = Computer::new(&hub, 1);
        let older = Computer::new(&hub, 2);
        memory(&newer, "pj-a", "Before the seal.");
        newer.sync().await;
        older.sync().await;
        let tail = hub.messages().last().unwrap().seq;
        hub.refuse_next(usize::MAX);

        let mut next = TransitionHub::new(1);
        let admission = Admission::ungated();
        let calls = hub.publish_calls();
        memory(&newer, "pj-a", "Written during the read-only drain.");
        newer.replica.drain_round(&admission, None).await.unwrap();
        assert_eq!(
            hub.publish_calls(),
            calls,
            "draining tried to send a pending change"
        );
        let convert = |computer: &Computer| {
            let old = OldStream {
                last_seq: tail,
                gap: false,
            };
            begin(&computer.db, old, 0).unwrap();
            let reopened = ContextDb::open(&computer.db.path).unwrap();
            while !db_change::convert_with_policy(&reopened, 10, Some(&|_, _| Ok(true)))
                .unwrap()
                .finished
            {}
            assert_eq!(db_change::finish(&reopened).unwrap(), Some(old));
        };
        convert(&newer);
        next.join(newer.db.clone(), box_of(1));
        next.rest();

        tokio::time::advance(Duration::from_secs(21 * 24 * 3600)).await;
        memory(&older, "pj-a", "Written on an older computer weeks later.");
        assert!(older.replica.publish().await.is_err());
        assert!(
            hub.publish_calls() > calls,
            "the older program still tries to send"
        );
        assert_eq!(hub.messages().last().unwrap().seq, tail);
        assert!(!newer
            .live()
            .contains(&"Written on an older computer weeks later.".to_owned()));
        let calls = hub.publish_calls();
        older.replica.drain_round(&admission, None).await.unwrap();
        assert_eq!(hub.publish_calls(), calls);
        convert(&older);
        next.join(older.db.clone(), box_of(2));
        next.rest();

        assert_eq!(newer.live(), older.live());
        assert_eq!(
            newer.live(),
            [
                "Before the seal.",
                "Written during the read-only drain.",
                "Written on an older computer weeks later."
            ]
        );
        assert!(older.replica.follow().await.is_err());
        assert!(older.replica.publish().await.is_err());
        assert_eq!(hub.publish_calls(), calls);
    }

    /// The words a person's own command writes on a computer.
    fn person_edits(computer: &crate::replica::test_support::Computer, content: &str) {
        use crate::memory_writes::person::{edit, Edit, OwnerRef, Target};
        computer.db.with_connection(|conn| {
            let (id, revision) = conn
                .query_row(
                    "SELECT id, revision FROM memories WHERE status = 'active'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            edit(
                conn,
                &OwnerRef {
                    level: "project".into(),
                    owner_id: "pj-a".into(),
                },
                Target { id, revision },
                &Edit {
                    content: Some(content.into()),
                    ..Edit::default()
                },
            )
            .unwrap();
        });
    }

    /// The old stream is closed, and a computer that isn't updated yet works
    /// alone: the person edits a memory there, and that computer's nightly run
    /// rates the new text. The same memory was edited earlier on a computer
    /// that had already moved.
    async fn later_edit_on_an_old_computer(night: bool) -> [Vec<String>; 2] {
        use crate::replica::{
            hub::InMemoryHub,
            test_support::{box_of, memory, Computer},
        };
        use mc_db::shared_changes::test_support::TransitionHub;

        let hub = InMemoryHub::new();
        let newer = Computer::new(&hub, 1);
        let older = Computer::new(&hub, 2);
        memory(&newer, "pj-a", "Deploy on Mondays.");
        newer.sync().await;
        older.sync().await;
        let tail = hub.messages().last().unwrap().seq;
        hub.refuse_next(usize::MAX);
        let convert = |computer: &Computer| {
            let old = OldStream {
                last_seq: tail,
                gap: false,
            };
            begin(&computer.db, old, 0).unwrap();
            while !db_change::convert_with_policy(&computer.db, 10, Some(&|_, _| Ok(true)))
                .unwrap()
                .finished
            {}
            assert_eq!(db_change::finish(&computer.db).unwrap(), Some(old));
        };
        let mut next = TransitionHub::new(1);
        convert(&newer);
        next.join(newer.db.clone(), box_of(1));
        next.rest();
        person_edits(&newer, "Deploy on Tuesdays.");
        next.rest();

        std::thread::sleep(Duration::from_millis(20));
        person_edits(&older, "Deploy on Wednesdays.");
        assert!(older.replica.publish().await.is_err());
        if night {
            older.db.with_connection(|conn| {
                let tx = conn.transaction().unwrap();
                mc_db::replica_writer::name_writer(
                    &tx,
                    "dreamer",
                    Some(1),
                    &[("dreamer.pj-a".into(), 5)],
                )
                .unwrap();
                tx.execute("UPDATE memories SET importance = 70", [])
                    .unwrap();
                mc_db::replica_writer::unname_writer(&tx).unwrap();
                tx.commit().unwrap();
            });
        }
        convert(&older);
        next.join(older.db.clone(), box_of(2));
        next.rest();
        [newer.live(), older.live()]
    }

    #[tokio::test(start_paused = true)]
    async fn an_old_computers_later_edit_wins_with_and_without_a_nightly_run_on_top() {
        for night in [false, true] {
            assert_eq!(
                later_edit_on_an_old_computer(night).await,
                [["Deploy on Wednesdays."], ["Deploy on Wednesdays."]],
                "nightly run on top: {night}"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn before_the_change_over_too_archiving_a_memory_archives_its_hidden_copies() {
        use crate::memory_writes::person::{set_status, OwnerRef, Status, Target};
        use crate::replica::{
            hub::InMemoryHub,
            test_support::{memory, Computer},
        };

        let hub = InMemoryHub::new();
        let a = Computer::new(&hub, 1);
        let b = Computer::new(&hub, 2);
        memory(&a, "pj-a", "The same fact on two computers.");
        memory(&b, "pj-a", "The same fact on two computers.");
        for _ in 0..3 {
            a.sync().await;
            b.sync().await;
        }
        assert_eq!((a.live().len(), b.live().len()), (1, 1));
        a.db.with_connection(|conn| {
            let target = conn
                .query_row(
                    "SELECT id, revision FROM memories WHERE status = 'active'",
                    [],
                    |r| {
                        Ok(Target {
                            id: r.get(0)?,
                            revision: r.get(1)?,
                        })
                    },
                )
                .unwrap();
            let owner = OwnerRef {
                level: "project".into(),
                owner_id: "pj-a".into(),
            };
            set_status(conn, &owner, &[target], Status::Archive).unwrap();
        });
        for _ in 0..3 {
            a.sync().await;
            b.sync().await;
        }
        assert_eq!((a.live().len(), b.live().len()), (0, 0));
    }

    #[tokio::test(start_paused = true)]
    async fn before_the_change_over_too_a_corrected_memory_replaces_its_hidden_copies() {
        use crate::memory_writes::{self, Change, Operation, Writer};
        use crate::replica::{
            hub::InMemoryHub,
            test_support::{memory, Computer},
        };

        for by_person in [true, false] {
            let hub = InMemoryHub::new();
            let a = Computer::new(&hub, 1);
            let b = Computer::new(&hub, 2);
            memory(&a, "pj-a", "Deploy on Mondays.");
            memory(&b, "pj-a", "Deploy on Mondays.");
            for _ in 0..3 {
                a.sync().await;
                b.sync().await;
            }
            assert_eq!((a.live().len(), b.live().len()), (1, 1));
            if by_person {
                person_edits(&a, "Deploy on Tuesdays.");
            } else {
                a.db.with_connection(|conn| {
                    let target = conn
                        .query_row(
                            "SELECT id, revision FROM memories WHERE status = 'active'",
                            [],
                            |r| Ok((r.get(0)?, r.get(1)?)),
                        )
                        .unwrap();
                    let writer = Writer {
                        harness: "oc2",
                        session: "session",
                        project: "pj-a",
                        authority: None,
                        line: None,
                    };
                    let change = Change {
                        operation: Operation::Update,
                        targets: &[target],
                        content: Some("Deploy on Tuesdays."),
                        category: None,
                        reason: None,
                    };
                    memory_writes::mutate(conn, &writer, &change).unwrap();
                });
            }
            for _ in 0..3 {
                a.sync().await;
                b.sync().await;
            }
            assert_eq!(
                [a.live(), b.live()],
                [["Deploy on Tuesdays."], ["Deploy on Tuesdays."]],
                "by the person: {by_person}"
            );
        }
    }

    #[test]
    fn silence_keeps_the_grace_and_a_new_stream_or_hub_restarts_it() {
        let first = remember(None, "home", None, DAY);
        let known = remember(Some(&first), "home", Some("sealed-a"), 2 * DAY);
        assert_eq!(known.at, DAY);
        assert_eq!(remember(Some(&known), "home", None, 3 * DAY), known);
        assert_eq!(
            remember(Some(&known), "home", Some("sealed-a"), 3 * DAY),
            known
        );
        assert_eq!(
            remember(Some(&known), "home", Some("sealed-b"), 3 * DAY).at,
            3 * DAY
        );
        assert_eq!(
            remember(Some(&known), "moved", Some("sealed-a"), 3 * DAY).at,
            3 * DAY
        );
    }

    #[test]
    fn tail_proof_rechecks_rereads_and_handles_late_keys_and_a_deleted_stream() {
        let dir = tempfile::tempdir().unwrap();
        let db = ContextDb::create_for_tests(&dir.path().join("mc.db")).unwrap();
        db.with_connection(|conn| {
            conn.execute_batch(
                "UPDATE replica_state SET stream_seq = 6, stream_created = 'sealed';",
            )
        })
        .unwrap();
        let tail = Tail::Present(StreamInfo {
            created: "sealed".into(),
            last_seq: 7,
            space: Default::default(),
        });
        assert_eq!(
            ready(&db, &tail, true).unwrap(),
            None,
            "silence isn't a missing key"
        );
        db.with_connection(|conn| {
            conn.execute_batch("UPDATE replica_state SET held_epoch = 2 WHERE id = 1;")
        })
        .unwrap();
        assert_eq!(ready(&db, &tail, false).unwrap(), None);
        assert_eq!(
            ready(&db, &tail, true).unwrap(),
            None,
            "the deadline does not waive reading the tail"
        );
        assert_eq!(
            ready(&db, &Tail::Removed, false).unwrap(),
            Some(OldStream {
                last_seq: 6,
                gap: true
            })
        );
        db.with_connection(|conn| {
            conn.execute_batch("UPDATE replica_state SET stream_seq = 7, held_epoch = NULL;")
        })
        .unwrap();
        assert_eq!(
            ready(&db, &tail, false).unwrap(),
            Some(OldStream {
                last_seq: 7,
                gap: false
            })
        );
        db.with_connection(|conn| conn.execute_batch("INSERT INTO replica_rejects(stream_seq, subject, reason, recorded_at) VALUES (6, 'memory', 'unread by ck-mc old: unknown body', 1);")).unwrap();
        assert_eq!(
            ready(&db, &tail, false).unwrap(),
            None,
            "reaching the tail is not enough"
        );
        assert_eq!(
            ready(&db, &tail, true).unwrap(),
            Some(OldStream {
                last_seq: 7,
                gap: true
            })
        );
        db.with_connection(|conn| {
            conn.execute_batch("UPDATE replica_state SET stream_created = 'replacement';")
        })
        .unwrap();
        assert_eq!(
            ready(&db, &tail, true).unwrap(),
            None,
            "a matching number from another stream is not a cutoff"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_key_on_day_thirteen_finishes_the_read_but_a_missing_key_expires() {
        use crate::replica::{
            epochs::UnknownEpochs,
            hub::{Hub, InMemoryHub},
            test_support::{memory, Computer, Vault},
        };
        use std::sync::Arc;

        let hub = InMemoryHub::new();
        let mut writer = Computer::new(&hub, 1);
        let mut late = Computer::new(&hub, 2);
        let mut missing = Computer::new(&hub, 3);
        let refusal = ("fleet_epoch_unavailable", "transient");
        let late_vault = Vault::new(&[1], refusal);
        writer.with_vault(&hub, 1, Vault::new(&[2], refusal), Arc::new(UnknownEpochs));
        late.with_vault(&hub, 2, late_vault.clone(), Arc::new(UnknownEpochs));
        missing.with_vault(&hub, 3, Vault::new(&[1], refusal), Arc::new(UnknownEpochs));
        memory(&writer, "pj-a", "Only the next key opens this.");
        writer.sync().await;
        let info = hub.info().await.unwrap();
        let tail = Tail::Present(info.clone());
        let admission = Admission::ungated();
        let observed = Instant::now();
        let expired = || observed.elapsed().as_millis() >= GRACE as u128;
        for node in [&late, &missing] {
            assert!(node.replica.drain_round(&admission, None).await.is_err());
            assert_eq!(ready(&node.db, &tail, expired()).unwrap(), None);
        }

        tokio::time::advance(Duration::from_secs(13 * 24 * 3600)).await;
        late_vault.receive(2);
        late.replica.reset_rereads();
        late.replica.drain_round(&admission, None).await.unwrap();
        assert_eq!(late.live(), ["Only the next key opens this."]);
        assert_eq!(
            ready(&late.db, &tail, expired()).unwrap(),
            Some(OldStream {
                last_seq: info.last_seq,
                gap: false
            })
        );
        assert_eq!(ready(&missing.db, &tail, expired()).unwrap(), None);
        tokio::time::advance(Duration::from_secs(24 * 3600)).await;
        assert_eq!(ready(&missing.db, &tail, expired()).unwrap(), None);
        missing
            .replica
            .drain_round(&admission, Some(info.last_seq))
            .await
            .unwrap();
        assert_eq!(
            ready(&missing.db, &tail, expired()).unwrap(),
            Some(OldStream {
                last_seq: info.last_seq,
                gap: true
            })
        );
    }

    #[test]
    fn malformed_floor_prevents_begin_and_a_restart_sees_the_durable_fence() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mc.db");
        let db = ContextDb::create_for_tests(&path).unwrap();
        let floor = dir.path().join("format-floor.json");
        let old = OldStream {
            last_seq: 13,
            gap: true,
        };
        std::fs::write(&floor, b"{}").unwrap();
        assert!(matches!(begin(&db, old, 0), Err(BeginError::Floor(_))));
        assert_eq!(
            db.with_connection(|conn| db_change::stage(conn)).unwrap(),
            db_change::Stage::Legacy
        );
        std::fs::remove_file(&floor).unwrap();
        begin(&db, old, 0).unwrap();
        drop(db);
        let db = ContextDb::open(&path).unwrap();
        assert_eq!(
            db.with_connection(|conn| db_change::stage(conn)).unwrap(),
            db_change::Stage::Converting
        );
        assert!(db
            .with_connection(|conn| db_change::require_legacy(conn))
            .is_err());
    }
}
