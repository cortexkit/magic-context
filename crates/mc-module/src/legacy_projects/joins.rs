//! A confirmed join supplies direct mappings to the same bounded mover.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rusqlite::{params, Connection, TransactionBehavior};

use super::{pool, ContextDb, BETWEEN_BATCHES};
use crate::replica::join_outbox;
use crate::replica::join_status::{FinishedJoin, IdChange, JoinStatus, JoinStatusReader, Kind};

fn key(join: &FinishedJoin) -> String {
    format!("hub_join_applied:{}/{}", join.hub_id, join.done_at_ms)
}

pub(crate) fn applied(conn: &Connection, join: &FinishedJoin) -> rusqlite::Result<bool> {
    conn.prepare_cached("SELECT 1 FROM context_store_meta WHERE key = ?1")?
        .exists([key(join)])
}

pub(crate) fn recorded(conn: &Connection) -> rusqlite::Result<Vec<FinishedJoin>> {
    conn.prepare_cached(
        "SELECT value FROM context_store_meta WHERE key >= 'hub_join_applied:' AND key < 'hub_join_applied;' ORDER BY key",
    )?
    .query_map([], |row| {
        let value: String = row.get(0)?;
        serde_json::from_str(&value).map_err(|error| rusqlite::Error::FromSqlConversionFailure(
            0, rusqlite::types::Type::Text, Box::new(error)))
    })?
    .collect()
}

fn plan(old: &[FinishedJoin], current: &FinishedJoin) -> rusqlite::Result<Vec<IdChange>> {
    let mut links = BTreeMap::new();
    for pair in old
        .iter()
        .chain([current])
        .flat_map(|join| &join.id_changes)
    {
        if pair.old_id.is_empty()
            || pair.new_id.is_empty()
            || pair.old_id == pair.new_id
            || links
                .insert((pair.kind, pair.old_id.as_str()), pair.new_id.as_str())
                .is_some_and(|earlier| earlier != pair.new_id)
        {
            return Err(rusqlite::Error::InvalidQuery);
        }
    }
    links
        .iter()
        .map(|(&(kind, from), &next)| {
            // A later fleet can rename an earlier destination. Rearriving rows
            // should skip the intermediate id, regardless of iteration order.
            let mut to = next;
            let mut seen = BTreeSet::from([from]);
            while let Some(&next) = links.get(&(kind, to)) {
                if !seen.insert(to) {
                    return Err(rusqlite::Error::InvalidQuery);
                }
                to = next;
            }
            Ok(IdChange {
                kind,
                old_id: from.into(),
                new_id: to.into(),
            })
        })
        .collect()
}

pub(super) enum Step {
    Moved { project: Option<String> },
    Settled { newly_applied: bool },
}

pub(super) struct Move<'a> {
    join: &'a FinishedJoin,
    pairs: Vec<(IdChange, pool::Progress)>,
}

impl<'a> Move<'a> {
    pub(super) fn new(db: &ContextDb, join: &'a FinishedJoin) -> rusqlite::Result<Self> {
        let old = db.with_connection(|conn| recorded(conn))?;
        Ok(Self {
            join,
            pairs: plan(&old, join)?
                .into_iter()
                .map(|pair| (pair, pool::Progress::default()))
                .collect(),
        })
    }

    pub(super) fn step(&mut self, conn: &mut Connection, limit: usize) -> rusqlite::Result<Step> {
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        for (pair, progress) in &mut self.pairs {
            // Legacy membership guards a local guess. A confirmed join has
            // an authoritative target, including the target's workspace.
            let batch = pool::move_batch(
                &tx,
                progress,
                pool::Pair {
                    from: &pair.old_id,
                    to: &pair.new_id,
                    join_kind: Some(pair.kind),
                },
                super::now_ms(),
                limit,
            )?;
            if batch.count != 0 {
                tx.commit()?;
                let project = (pair.kind == Kind::Project).then(|| pair.new_id.clone());
                return Ok(Step::Moved { project });
            }
            if pair.kind == Kind::Project
                && join_outbox::clean_step(&tx, &pair.old_id, &pair.new_id, limit)?
            {
                tx.commit()?;
                return Ok(Step::Moved {
                    project: Some(pair.new_id.clone()),
                });
            }
        }
        // The last check and the marker must be indivisible: the replica
        // opens on the marker and must never observe it ahead of the edits.
        let newly_applied = !applied(&tx, self.join)?;
        if newly_applied {
            tx.execute(
                "INSERT INTO context_store_meta(key, value) VALUES (?1, ?2)",
                params![
                    key(self.join),
                    serde_json::to_string(self.join).expect("a join serializes"),
                ],
            )?;
        }
        tx.commit()?;
        Ok(Step::Settled { newly_applied })
    }
}

#[derive(Debug, Default)]
pub(crate) struct Timing {
    pub total: Duration,
    pub longest: Duration,
}

pub(crate) fn apply(db: &ContextDb, join: &FinishedJoin) -> rusqlite::Result<Timing> {
    let started = Instant::now();
    let mut movement = Move::new(db, join)?;
    let mut longest = Duration::ZERO;
    loop {
        let step = db.with_connection(|conn| {
            let before = Instant::now();
            let step = movement.step(conn, pool::BATCH);
            longest = longest.max(before.elapsed());
            step
        })?;
        match step {
            Step::Moved { project } => {
                if let Some(project) = project {
                    db.changed(crate::app_read::Change::project_memories(&project));
                }
                std::thread::sleep(BETWEEN_BATCHES);
            }
            Step::Settled { newly_applied } => {
                if newly_applied {
                    db.wake_replica();
                }
                return Ok(Timing {
                    total: started.elapsed(),
                    longest,
                });
            }
        }
    }
}

#[cfg(test)]
pub(crate) fn apply_one_batch(
    db: &ContextDb,
    join: &FinishedJoin,
    limit: usize,
) -> rusqlite::Result<bool> {
    let mut movement = Move::new(db, join)?;
    db.with_connection(|conn| movement.step(conn, limit))
        .map(|step| matches!(step, Step::Moved { .. }))
}

pub(super) async fn round(reader: &dyn JoinStatusReader, db: &Arc<ContextDb>) -> bool {
    match reader.read().await {
        None => false,
        Some(JoinStatus::Inactive) => true,
        Some(JoinStatus::Done(join)) => {
            let db = Arc::clone(db);
            let result = tokio::task::spawn_blocking(move || apply(&db, &join)).await;
            match result {
                Ok(Ok(timing)) => {
                    tracing::debug!(
                        elapsed_ms = timing.total.as_millis(),
                        longest_batch_ms = timing.longest.as_millis(),
                        "ck-mc: checked fleet join rows"
                    );
                    true
                }
                error => {
                    tracing::warn!(
                        ?error,
                        "ck-mc: moving fleet join rows failed; retrying later"
                    );
                    false
                }
            }
        }
    }
}

/// A store with no 0.49 rows can still join a fleet. Keep watching after
/// the legacy source has finished, including for writes by pre-join sessions.
pub(crate) async fn run(reader: &dyn JoinStatusReader, db: Arc<ContextDb>, wake: Arc<super::Wake>) {
    let mut retry = super::RETRY_FIRST;
    loop {
        let pause = if round(reader, &db).await {
            retry = super::RETRY_FIRST;
            super::BACKSTOP
        } else {
            super::backoff(&mut retry)
        };
        tokio::select! {
            () = tokio::time::sleep(pause) => {}
            () = wake.join_notify.notified() => {}
        }
    }
}
