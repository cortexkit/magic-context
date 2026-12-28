//! A routing change can shorten a wait that this process saw start. The
//! stored timer remains authoritative when there is no usable hint.

use super::*;
use rusqlite::{params_from_iter, Connection, ToSql};

type Key = (OwnerKey, String);

#[derive(Default)]
pub(super) struct RouteRetries(HashMap<Key, Wait>);

#[derive(Clone)]
pub(super) struct Wait {
    pub(super) slot: store::Due,
    run: i64,
    settled_at: i64,
    observed_at: Option<i64>,
}

struct CheckedWait {
    wait: Wait,
    current: bool,
    locked_task: Option<String>,
}

// Match the schedule and its latest run by owner and task, not by error text
// alone: a newer run can leave the same status, code, and retry time.
const CURRENT_WAIT: &str = "level = ?1 AND owner_id = ?2 AND task = ?3
    AND schedule = ?4 AND next_due_at = ?5 AND next_due_at > ?7
    AND last_status = 'waiting' AND last_error = ?8
    AND EXISTS (SELECT 1 FROM dream_task_runs r
                 WHERE r.id = ?6 AND r.level = ?1 AND r.owner_id = ?2 AND r.task = ?3
                   AND r.ended_at IS NOT NULL AND r.outcome = 'waiting' AND r.error = ?8)
    AND NOT EXISTS (SELECT 1 FROM dream_task_runs r
                     WHERE r.level = ?1 AND r.owner_id = ?2 AND r.task = ?3 AND r.id > ?6)";

impl Wait {
    fn params<'a>(&'a self, now: &'a i64) -> [&'a dyn ToSql; 8] {
        [
            &self.slot.owner.level,
            &self.slot.owner.owner_id,
            &self.slot.task,
            &self.slot.schedule,
            &self.slot.next_due_at,
            &self.run,
            now,
            &run::NO_AVAILABLE_MODEL,
        ]
    }

    fn key(&self) -> Key {
        (self.slot.owner.clone(), self.slot.task.clone())
    }

    fn shorten(
        &self,
        conn: &Connection,
        now: i64,
        holder: &str,
        kind: &str,
    ) -> rusqlite::Result<bool> {
        let changed = conn.execute(
            &format!(
                "UPDATE dream_schedules SET next_due_at = ?7 WHERE {CURRENT_WAIT}
                AND EXISTS (SELECT 1 FROM dream_task_runs WHERE id = ?6 AND kind = ?10)
                AND EXISTS (SELECT 1 FROM dream_locks l WHERE l.level = ?1 AND l.owner_id = ?2
                             AND l.task = ?3 AND l.holder = ?9 AND l.expires_at > ?7)"
            ),
            params_from_iter(
                self.params(&now)
                    .into_iter()
                    .chain([&holder as &dyn ToSql, &kind]),
            ),
        )?;
        Ok(changed == 1)
    }
}

impl RouteRetries {
    pub(super) fn forget(&mut self, slot: &store::Due) {
        self.0.remove(&(slot.owner.clone(), slot.task.clone()));
    }

    pub(super) fn settled(&mut self, slot: &store::Due, run: i64, fallback_at: i64, at: i64) {
        if fallback_at > at {
            let wait = Wait {
                slot: store::Due {
                    next_due_at: fallback_at,
                    ..slot.clone()
                },
                run,
                settled_at: at,
                observed_at: None,
            };
            self.0.insert(wait.key(), wait);
        }
    }

    fn prune(&mut self, now: i64) {
        self.0.retain(|_, wait| wait.slot.next_due_at > now);
    }

    fn remove_exact(&mut self, wait: &Wait) -> bool {
        let key = wait.key();
        if self
            .0
            .get(&key)
            .is_some_and(|current| current.run == wait.run)
        {
            self.0.remove(&key);
            return true;
        }
        false
    }
}

impl Engine {
    pub(super) fn begin_route_retry(
        &self,
        db: &ContextDb,
        due: &mut store::Due,
        wait: &Wait,
        kind: &str,
        profile: &Profile,
    ) -> rusqlite::Result<Option<i64>> {
        let started = db.with_connection(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let now = now_ms();
            if !wait.shorten(&tx, now, &self.holder, kind)? {
                return Ok(None);
            }
            let slot = store::Due {
                next_due_at: now,
                ..due.clone()
            };
            let run = restart::start_run_in(
                &tx,
                &slot,
                kind,
                &profile.name,
                now,
                (&self.holder, self.pid),
            )?;
            mc_db::closed_chats::mark_run(&tx, run)?;
            tx.commit()?;
            Ok::<_, rusqlite::Error>(Some((slot, run)))
        })?;
        Ok(started.map(|(slot, run)| {
            *due = slot;
            tell(db, &due.owner);
            run
        }))
    }

    /// Let the next normal round reconsider waits already in place at receipt.
    pub fn retry_routes(&self, db: &ContextDb, observed_at_ms: i64) {
        let running = self.running.lock().expect("dreamer runs").clone();
        let candidates = {
            let mut retries = self.route_retries.lock().expect("dreamer route waits");
            retries.prune(observed_at_ms);
            // On a clock tie, receipt may have preceded settlement.
            retries
                .0
                .values()
                .filter(|wait| {
                    wait.settled_at < observed_at_ms
                        && running.get(&wait.slot.owner) != Some(&wait.slot.task)
                })
                .cloned()
                .collect::<Vec<_>>()
        };
        let checked = match check_waits(db, candidates, observed_at_ms) {
            Ok(checked) => checked,
            Err(error) => {
                tracing::warn!(target: "mc_module::dreamer::engine::route_retry", %error, "ck-mc: dreamer: checking route waits failed");
                return;
            }
        };
        let mut retries = self.route_retries.lock().expect("dreamer route waits");
        for CheckedWait {
            wait: candidate,
            current,
            locked_task,
        } in checked
        {
            if !current {
                retries.remove_exact(&candidate);
                continue;
            }
            if locked_task.as_ref() == Some(&candidate.slot.task) {
                continue;
            }
            let Some(wait) = retries
                .0
                .get_mut(&candidate.key())
                .filter(|wait| wait.run == candidate.run)
            else {
                continue;
            };
            wait.observed_at = Some(
                wait.observed_at
                    .map_or(observed_at_ms, |at| at.min(observed_at_ms)),
            );
        }
    }

    pub(super) fn route_retry_candidates(&self, db: &ContextDb, now: i64) -> Vec<Wait> {
        let cutoff = now_ms().max(now);
        let candidates = {
            let mut retries = self.route_retries.lock().expect("dreamer route waits");
            retries.prune(cutoff);
            retries
                .0
                .values()
                .filter(|wait| wait.observed_at.is_some_and(|at| at <= now))
                .cloned()
                .collect()
        };
        match check_waits(db, candidates, cutoff) {
            Ok(checked) => {
                let mut retries = self.route_retries.lock().expect("dreamer route waits");
                checked
                    .into_iter()
                    .filter_map(
                        |CheckedWait {
                             wait,
                             current,
                             locked_task,
                         }| {
                            if !current {
                                retries.remove_exact(&wait);
                                return None;
                            }
                            // Another task's lock delays this wait; it does not replace it.
                            locked_task.is_none().then_some(wait)
                        },
                    )
                    .collect()
            }
            Err(error) => {
                tracing::warn!(target: "mc_module::dreamer::engine::route_retry", %error, "ck-mc: dreamer: checking route waits failed");
                Vec::new()
            }
        }
    }

    pub(super) fn consume_route_retry(&self, wait: &Wait) -> bool {
        self.route_retries
            .lock()
            .expect("dreamer route waits")
            .remove_exact(wait)
    }
}

fn check_waits(
    db: &ContextDb,
    candidates: Vec<Wait>,
    cutoff: i64,
) -> rusqlite::Result<Vec<CheckedWait>> {
    if candidates.is_empty() {
        return Ok(Vec::new());
    }
    db.with_connection(|conn| {
        let mut current = conn.prepare(&format!("SELECT EXISTS(SELECT 1 FROM dream_schedules WHERE {CURRENT_WAIT}),
            (SELECT l.task FROM dream_locks l WHERE l.level = ?1 AND l.owner_id = ?2 AND l.expires_at > ?7)"))?;
        candidates.into_iter().map(|wait| {
            let (current, locked_task) = current.query_row(wait.params(&cutoff), |row| Ok((row.get(0)?, row.get(1)?)))?;
            Ok(CheckedWait { wait, current, locked_task })
        }).collect()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn route_retry_keeps_missed_or_superseded_timers() {
        for control in [
            "stale hint",
            "expired",
            "pending",
            "same task locked at receipt",
            "lock",
            "new wait",
            "disabled",
            "rescheduled",
            "completed",
            "rollback",
        ] {
            let dir = tempfile::tempdir().unwrap();
            let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
            let engine = Engine::new("route retry", Vec::new());
            let at = now_ms();
            let fallback = at + 10 * 60_000;
            let owner = OwnerKey::project("test");
            let task = "test:classify-memories";
            let end = RunEnd {
                outcome: "waiting".into(),
                error: Some(run::NO_AVAILABLE_MODEL.into()),
                ..RunEnd::default()
            };
            let (mut slot, run) = db
                .with_connection(|conn| {
                    store::ensure_schedule(conn, &owner, task, "0 0 1 * *", at)?;
                    store::due_at(conn, &owner, task, fallback)?;
                    let run =
                        store::start_run(conn, &owner, task, "classify-memories", "test", at - 1)?;
                    store::finish_run(conn, run, &end, at)?;
                    conn.execute(
                        "UPDATE dream_schedules SET last_status='waiting', last_error=?1",
                        [run::NO_AVAILABLE_MODEL],
                    )?;
                    Ok::<_, rusqlite::Error>((
                        store::schedule_of(conn, &owner, task)?.unwrap(),
                        run,
                    ))
                })
                .unwrap();
            engine
                .route_retries
                .lock()
                .unwrap()
                .settled(&slot, run, fallback, at);

            if control == "pending" {
                assert!(engine.claim(std::slice::from_ref(&owner), task));
            }
            if control == "same task locked at receipt" {
                assert!(db
                    .with_connection(|conn| store::lock(conn, &owner, "other", task, at, fallback))
                    .unwrap());
            }
            engine.retry_routes(
                &db,
                if control == "stale hint" {
                    at - 1
                } else {
                    at + 1
                },
            );
            engine.release(std::slice::from_ref(&owner));
            if control == "same task locked at receipt" {
                db.with_connection(|conn| store::unlock(conn, &owner, "other"))
                    .unwrap();
            }

            let mut candidates = engine.route_retry_candidates(
                &db,
                if control == "expired" {
                    fallback
                } else {
                    at + 60_000
                },
            );
            let mut expected = Some(fallback);
            db.with_connection(|conn| {
                if control != "lock" {
                    store::lock(conn, &owner, &engine.holder, task, at, fallback)?;
                }
                match control {
                    "lock" => {
                        store::lock(conn, &owner, "other", task, at + 2, fallback)?;
                    }
                    "new wait" => {
                        let run = store::start_run(
                            conn,
                            &owner,
                            task,
                            "classify-memories",
                            "test",
                            at + 2,
                        )?;
                        store::finish_run(conn, run, &end, at + 3)?;
                    }
                    "disabled" => {
                        store::ensure_schedule(conn, &owner, task, "", at + 2)?;
                        expected = None;
                    }
                    "rescheduled" => {
                        store::ensure_schedule(conn, &owner, task, "0 12 1 * *", at)?;
                        expected =
                            store::schedule_of(conn, &owner, task)?.map(|slot| slot.next_due_at);
                    }
                    "completed" => {
                        conn.execute("UPDATE dream_schedules SET last_status='applied'", [])?;
                    }
                    "rollback" => conn.execute_batch(
                        "CREATE TRIGGER reject_run BEFORE INSERT ON dream_task_runs
                         BEGIN SELECT RAISE(ABORT, 'cannot record the run'); END;",
                    )?,
                    _ => {}
                }
                Ok::<_, rusqlite::Error>(())
            })
            .unwrap();

            if matches!(
                control,
                "expired" | "pending" | "stale hint" | "same task locked at receipt"
            ) {
                assert!(candidates.is_empty(), "{control}");
            } else {
                let wait = candidates.pop().expect(control);
                let profile = crate::memory_profile::bundled_swe().unwrap();
                let result =
                    engine.begin_route_retry(&db, &mut slot, &wait, "classify-memories", &profile);
                if control == "rollback" {
                    assert!(result
                        .unwrap_err()
                        .to_string()
                        .contains("cannot record the run"));
                } else {
                    assert!(result.unwrap().is_none(), "{control}");
                }
            }
            let due: Option<i64> = db
                .with_connection(|conn| {
                    conn.query_row("SELECT next_due_at FROM dream_schedules", [], |row| {
                        row.get(0)
                    })
                })
                .unwrap();
            assert_eq!(due, expected, "{control}");
            assert!(engine.route_retry_candidates(&db, fallback).is_empty());
            assert!(
                engine.route_retries.lock().unwrap().0.is_empty(),
                "{control}"
            );
        }
    }
}
