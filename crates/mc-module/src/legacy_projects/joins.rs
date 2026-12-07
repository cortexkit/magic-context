//! Moving rows after a confirmed fleet join. The join names each old id and
//! its new id directly, and `Move` applies those pairs with the same batched
//! writes the folder-key move in this module uses.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rusqlite::{params, Connection};

use super::{pace, pool, pre_read, ContextDb, BETWEEN_BATCHES};
use crate::app_read::Change;
use crate::replica::join_history::{self, FinishedJoin, JoinHistoryReader};
use crate::replica::join_ids;
use crate::replica::join_outbox;
use crate::replica::join_status::{IdChange, Kind};

#[cfg(test)]
#[path = "r2_joins_perf.rs"]
mod perf_tests;

fn key(join: &FinishedJoin) -> String {
    format!(
        "hub_join_applied_seq:{:019}/{}/{}",
        join.seq, join.hub_id, join.done_at_ms
    )
}

pub(crate) fn applied(conn: &Connection, join: &FinishedJoin) -> rusqlite::Result<bool> {
    conn.prepare_cached("SELECT 1 FROM context_store_meta WHERE key = ?1")?
        .exists([key(join)])
}

pub(crate) fn recorded(conn: &Connection) -> rusqlite::Result<Vec<FinishedJoin>> {
    conn.prepare_cached(
        "SELECT value FROM context_store_meta WHERE key >= 'hub_join_applied_seq:' AND key < 'hub_join_applied_seq;' ORDER BY key",
    )?
    .query_map([], |row| {
        let value: String = row.get(0)?;
        serde_json::from_str(&value).map_err(|error| rusqlite::Error::FromSqlConversionFailure(
            0, rusqlite::types::Type::Text, Box::new(error)))
    })?
    .collect()
}

/// Every old id after `joins`, with where its rows belong now: the joins
/// composed in sequence order ([`crate::replica::join_ids`]).
fn plan<'a>(joins: impl IntoIterator<Item = &'a FinishedJoin>) -> rusqlite::Result<Vec<IdChange>> {
    join_ids::changes(joins).map_err(|_| rusqlite::Error::InvalidQuery)
}

pub(crate) fn is_project_alias(conn: &Connection, from: &str, to: &str) -> rusqlite::Result<bool> {
    Ok(plan(&recorded(conn)?)?
        .iter()
        .any(|pair| pair.kind == Kind::Project && pair.old_id == from && pair.new_id == to))
}

pub(crate) fn project_aliases(
    conn: &Connection,
) -> Result<std::collections::HashMap<String, String>, String> {
    let pairs = recorded(conn)
        .and_then(|history| plan(&history))
        .map_err(|_| "this computer's record of fleet joins cannot be read".to_owned())?;
    Ok(pairs
        .into_iter()
        .filter(|pair| pair.kind == Kind::Project)
        .map(|pair| (pair.old_id, pair.new_id))
        .collect())
}

pub(super) enum Step {
    Moved {
        project: Option<String>,
        restored: Vec<crate::app_read::Change>,
    },
    Settled {
        newly_applied: bool,
    },
}

pub(super) struct Move<'a> {
    /// The joins this move applies, each marked applied when it settles.
    joins: &'a [FinishedJoin],
    pairs: Vec<(IdChange, pool::Progress)>,
    cleanup_at: usize,
    settling: bool,
    pace: pace::Pace,
    pre_read: pre_read::PreRead,
    /// Whether each write's pages are read before it takes the lock. Only
    /// tests that compare against the write on its own turn this off.
    reading: bool,
}

impl<'a> Move<'a> {
    /// A move of the rows the history known now places elsewhere: the
    /// recorded joins and `joins` composed together, so joins that arrive
    /// together never move a row there and back.
    pub(super) fn new(db: &ContextDb, joins: &'a [FinishedJoin]) -> rusqlite::Result<Self> {
        let old = db.with_connection(|conn| recorded(conn))?;
        let arrivals_only = joins.iter().all(|join| {
            join.id_changes.is_empty() && !old.iter().any(|entry| entry.same_stamp(join))
        });
        let pairs = if arrivals_only {
            // A first arrival at an empty fleet has only a stamp to record.
            Vec::new()
        } else {
            plan(old.iter().chain(joins))?
        };
        Ok(Self {
            joins,
            pairs: pairs
                .into_iter()
                .map(|pair| (pair, pool::Progress::default()))
                .collect(),
            cleanup_at: 0,
            settling: false,
            pace: pace::Pace::default(),
            pre_read: pre_read::PreRead::default(),
            reading: true,
        })
    }

    fn step_with(
        &mut self,
        conn: &mut Connection,
        fixed_limit: Option<usize>,
        before_marker: impl FnOnce(),
    ) -> rusqlite::Result<Step> {
        loop {
            let limit = fixed_limit.unwrap_or_else(|| self.pace.limit());
            for (pair, progress) in &mut self.pairs {
                let selected = progress.find(conn, &pair.old_id, Some(pair.kind), false, limit)?;
                if selected.is_empty() {
                    continue;
                }
                self.cleanup_at = 0;
                self.settling = false;
                let batch = pool::Pair {
                    from: &pair.old_id,
                    to: &pair.new_id,
                    join_kind: Some(pair.kind),
                };
                if self.reading {
                    let started = Instant::now();
                    self.pre_read
                        .batch(conn, progress, batch, &selected, super::now_ms())?;
                    self.pace.pre_read += started.elapsed();
                }
                // The folder-key move refuses to combine projects of two
                // workspaces, because it infers its pairs from local folders.
                // A join's pairs come from Entorhinal's registry, which has
                // already assigned the target project and its workspace, so
                // that refusal does not apply here.
                let (count, time) = pace::join_write(conn, |tx| {
                    let before = tx.total_changes();
                    let batch = pool::move_batch(tx, progress, batch, super::now_ms(), &selected)?;
                    let work = batch.work(tx.total_changes() - before);
                    Ok((batch.count, work))
                })?;
                self.pace.observe(time);
                let project =
                    (count != 0 && pair.kind == Kind::Project).then(|| pair.new_id.clone());
                return Ok(Step::Moved {
                    project,
                    restored: Vec::new(),
                });
            }
            if self.settling {
                break;
            }
            while let Some((pair, _)) = self.pairs.get(self.cleanup_at) {
                if pair.kind != Kind::Project {
                    self.cleanup_at += 1;
                    continue;
                }
                let limit = fixed_limit.unwrap_or_else(|| self.pace.limit());
                if self.reading {
                    let started = Instant::now();
                    self.pre_read.cleanup(conn, &pair.old_id, limit)?;
                    self.pace.pre_read += started.elapsed();
                }
                let (cleaned, time) = pace::join_write(conn, |tx| {
                    let before = tx.total_changes();
                    crate::upkeep::move_chunk_cursor(tx, &pair.old_id, &pair.new_id)?;
                    let cleaned = join_outbox::clean_step(tx, &pair.old_id, &pair.new_id, limit)?;
                    let changes = tx.total_changes() - before;
                    let work = match &cleaned {
                        Some(cleaned) => {
                            pace::Work::new(vec![cleaned.table.into()], cleaned.count, changes)
                        }
                        None if changes != 0 => {
                            pace::Work::new(vec!["schema_migrations_meta".into()], 0, changes)
                        }
                        None => pace::Work::new(
                            vec!["replica_ids".into(), "replica_outbox".into()],
                            0,
                            changes,
                        ),
                    };
                    Ok((cleaned, work))
                })?;
                self.pace.observe(time);
                if let Some(cleaned) = cleaned {
                    return Ok(Step::Moved {
                        project: Some(pair.new_id.clone()),
                        restored: cleaned.restored,
                    });
                }
                self.cleanup_at += 1;
            }
            // A writer may have put a row behind a cursor while we walked.
            // Scan from the beginning once the row and outbox work is done.
            for (_, progress) in &mut self.pairs {
                progress.restart_scan();
            }
            self.settling = true;
        }
        // The marker says the first move and outbox cleanup finished. A row
        // written after the scan waits until the next round. Memory sharing
        // starts again once the marker exists, but it still sends nothing
        // under an old id: `replica::publish::claim` and the stream reset in
        // `replica::start_over` both skip rows whose owner is in
        // `join_outbox::OldProjects`.
        let mut unmarked = Vec::new();
        for join in self.joins {
            if !applied(conn, join)? {
                unmarked.push(join);
            }
        }
        if unmarked.is_empty() {
            return Ok(Step::Settled {
                newly_applied: false,
            });
        }
        before_marker();
        let (newly_applied, time) = pace::join_write(conn, |tx| {
            let mut written = 0;
            for join in &unmarked {
                written += tx.execute(
                    "INSERT INTO context_store_meta(key, value) VALUES (?1, ?2) ON CONFLICT(key) DO NOTHING",
                    params![key(join), serde_json::to_string(join).expect("a join serializes")],
                )?;
            }
            Ok((
                written != 0,
                pace::Work::new(vec!["context_store_meta".into()], 0, written as u64),
            ))
        })?;
        self.pace.observe(time);
        Ok(Step::Settled { newly_applied })
    }

    #[cfg(test)]
    pub(super) fn step(&mut self, conn: &mut Connection, limit: usize) -> rusqlite::Result<Step> {
        self.step_with(conn, Some(limit), || {})
    }

    #[cfg(all(test, target_os = "linux"))]
    pub(super) fn set_reading(&mut self, reading: bool) {
        self.reading = reading;
    }

    /// Page reads inside this move's write transactions so far.
    #[cfg(all(test, target_os = "linux"))]
    pub(super) fn write_reads(&self) -> Option<u64> {
        self.pace.reads
    }
}

#[derive(Default)]
pub(crate) struct Timing {
    pub total: Duration,
    pub longest_write_lock: Duration,
    pub longest_commit: Duration,
    pub(super) longest_work: pace::Work,
    pub(super) over_100_ms: usize,
    /// Time spent reading each write's pages before it took the lock.
    pub pre_read: Duration,
    /// Pages read from the file inside all write transactions, and inside
    /// the one that held the lock longest; `None` where they can't be
    /// counted.
    pub write_reads: Option<u64>,
    pub slowest_write_reads: Option<u64>,
}

impl std::fmt::Debug for Timing {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        struct Count(Option<u64>);
        impl std::fmt::Debug for Count {
            fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                match self.0 {
                    Some(count) => write!(out, "{count}"),
                    None => out.write_str("unavailable"),
                }
            }
        }
        out.debug_struct("JoinTiming")
            .field("total", &self.total)
            .field("longest_write_lock", &self.longest_write_lock)
            .field("longest_commit_including_checkpoint", &self.longest_commit)
            .field("slowest_tables", &self.longest_work.tables)
            .field("slowest_source_rows", &self.longest_work.source_rows)
            .field(
                "slowest_dependent_and_auxiliary_row_changes",
                &self.longest_work.dependent_and_auxiliary_row_changes,
            )
            .field("transactions_over_100_ms", &self.over_100_ms)
            .field("pre_read", &self.pre_read)
            .field("page_reads_inside_writes", &Count(self.write_reads))
            .field(
                "page_reads_inside_slowest_write",
                &Count(self.slowest_write_reads),
            )
            .finish()
    }
}

/// One join applied on its own; the module's round applies every join it
/// has not recorded together ([`apply_joins`]).
#[cfg(test)]
pub(crate) fn apply(db: &ContextDb, join: &FinishedJoin) -> rusqlite::Result<Timing> {
    apply_with(db, join, || {})
}

/// Apply `joins` together: their old ids composed with the recorded ones,
/// and each marked applied when nothing is left to move.
pub(crate) fn apply_joins(db: &ContextDb, joins: &[FinishedJoin]) -> rusqlite::Result<Timing> {
    apply_reading(db, joins, || {}, true)
}

#[derive(Default)]
pub(super) struct Notices(BTreeMap<String, Instant>);

impl Notices {
    pub fn changed(&mut self, change: Change, now: Instant, emit: impl FnOnce(Change)) {
        if let Change::Memories { level, owner } = &change {
            if level == "project" {
                // Apps can reread project memories while rows are arriving.
                // Sending every batch would repeatedly wake the same views.
                if self
                    .0
                    .get(owner)
                    .is_some_and(|last| now.duration_since(*last) < Duration::from_secs(5))
                {
                    return;
                }
                self.0.insert(owner.clone(), now);
            }
        }
        emit(change);
    }

    pub fn finish(self, mut emit: impl FnMut(Change)) {
        for project in self.0.into_keys() {
            emit(Change::project_memories(&project));
        }
    }
}

#[cfg(test)]
pub(crate) fn apply_with(
    db: &ContextDb,
    join: &FinishedJoin,
    before_marker: impl FnOnce(),
) -> rusqlite::Result<Timing> {
    apply_reading(db, std::slice::from_ref(join), before_marker, true)
}

/// The joins applied with each write's pages read before it or, for a test
/// comparing the two, without.
fn apply_reading(
    db: &ContextDb,
    joins: &[FinishedJoin],
    before_marker: impl FnOnce(),
    reading: bool,
) -> rusqlite::Result<Timing> {
    let started = Instant::now();
    let mut movement = Move::new(db, joins)?;
    movement.reading = reading;
    let mut before_marker = Some(before_marker);
    let mut notices = Notices::default();
    loop {
        let step = db.with_connection(|conn| {
            movement.step_with(conn, None, || before_marker.take().expect("mark once")())
        })?;
        match step {
            Step::Moved { project, restored } => {
                let mut changed =
                    |change| notices.changed(change, Instant::now(), |event| db.changed(event));
                if let Some(project) = project {
                    changed(Change::project_memories(&project));
                }
                for change in restored {
                    changed(change);
                }
                std::thread::sleep(BETWEEN_BATCHES);
            }
            Step::Settled { newly_applied } => {
                notices.finish(|event| db.changed(event));
                if newly_applied {
                    db.wake_replica();
                }
                return Ok(Timing {
                    total: started.elapsed(),
                    longest_write_lock: movement.pace.longest.elapsed,
                    longest_commit: movement.pace.longest_commit,
                    longest_work: movement.pace.longest.work,
                    over_100_ms: movement.pace.over_100_ms,
                    pre_read: movement.pace.pre_read,
                    write_reads: movement.pace.reads,
                    slowest_write_reads: movement.pace.longest.reads,
                });
            }
        }
    }
}

#[cfg(test)]
pub(crate) fn apply_without_pre_read(
    db: &ContextDb,
    join: &FinishedJoin,
) -> rusqlite::Result<Timing> {
    apply_reading(db, std::slice::from_ref(join), || {}, false)
}

#[cfg(test)]
pub(crate) fn apply_project_join_for_test(db: &ContextDb, from: &str, to: &str) {
    apply(
        db,
        &FinishedJoin {
            seq: 1,
            hub_id: "cd".repeat(32),
            done_at_ms: 700,
            id_changes: vec![IdChange {
                kind: Kind::Project,
                old_id: from.into(),
                new_id: to.into(),
            }],
        },
    )
    .unwrap();
}

#[cfg(test)]
pub(crate) fn apply_one_batch(
    db: &ContextDb,
    join: &FinishedJoin,
    limit: usize,
) -> rusqlite::Result<bool> {
    let mut movement = Move::new(db, std::slice::from_ref(join))?;
    db.with_connection(|conn| movement.step(conn, limit))
        .map(|step| matches!(step, Step::Moved { .. }))
}

pub(crate) async fn round(reader: &dyn JoinHistoryReader, db: &Arc<ContextDb>) -> bool {
    let Some(checked) = join_history::checked(reader, db).await else {
        return false;
    };
    if checked.conflict.is_some() {
        return false;
    }
    if checked.history.is_empty() {
        return true;
    }
    let db = Arc::clone(db);
    let result = tokio::task::spawn_blocking(move || {
        let missing: Vec<FinishedJoin> = checked
            .history
            .iter()
            .filter(|join| {
                !checked
                    .recorded
                    .iter()
                    .any(|applied| applied.same_stamp(join))
            })
            .cloned()
            .collect();
        if missing.is_empty() {
            // Check old aliases for writes from sessions that predate the join.
            if let Some(latest) = checked.history.last() {
                apply_round_entry(&db, std::slice::from_ref(latest))?;
            }
        } else {
            // Together, so that an id a later join brings back is not moved
            // away by an earlier one first.
            apply_round_entry(&db, &missing)?;
        }
        Ok::<(), rusqlite::Error>(())
    })
    .await;
    match result {
        Ok(Ok(())) => true,
        error => {
            tracing::warn!(
                ?error,
                "ck-mc: moving fleet join rows failed; retrying later"
            );
            false
        }
    }
}

fn apply_round_entry(db: &ContextDb, joins: &[FinishedJoin]) -> rusqlite::Result<()> {
    let timing = apply_joins(db, joins)?;
    tracing::debug!(
        elapsed_ms = timing.total.as_millis(),
        longest_write_lock_ms = timing.longest_write_lock.as_millis(),
        longest_commit_ms = timing.longest_commit.as_millis(),
        "ck-mc: checked fleet join rows"
    );
    Ok(())
}

/// A store with no 0.49 rows can still join a fleet. Keep watching after
/// the legacy source has finished, including for writes by pre-join sessions.
pub(crate) async fn run(
    reader: &dyn JoinHistoryReader,
    db: Arc<ContextDb>,
    wake: Arc<super::Wake>,
) {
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
