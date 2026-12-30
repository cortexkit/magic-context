//! Installer operations only inspect or checkpoint a move; copying runs separately.

use std::sync::Arc;

use cortexkit_role_compaction::wire::Refusal;
use rusqlite::{params, Connection, TransactionBehavior};
use serde_json::{json, Value};

use super::engine::Engine;
use super::source;
use super::state::{self, encode, now, require};
use super::wire::{Request, Start};

impl Engine {
    pub(crate) async fn handle(self: &Arc<Self>, body: &[u8]) -> Result<Vec<u8>, Refusal> {
        let request = Request::decode(body)?;
        let engine = self.clone();
        tokio::task::spawn_blocking(move || {
            let _admission = match request {
                Request::Status(_) | Request::Report(_) | Request::Settings(_) => None,
                _ => Some(engine.admission.try_lock().map_err(|_| super::busy())?),
            };
            let (reply, run) = engine.dispatch(request)?;
            if run {
                // This closure still runs if the route closes just as the
                // request commits. Schedule here, not in the route's future.
                engine.kick();
            }
            Ok(crate::app_read::result_bytes(reply))
        })
        .await
        .map_err(super::internal)?
    }

    fn dispatch(&self, request: Request) -> Result<(Value, bool), Refusal> {
        if let Request::Settings(settings) = request {
            return Ok((self.settings(settings)?, false));
        }
        let path = &self.db.path;
        let mut read = state::read(path).map_err(super::database)?;
        match request {
            Request::Settings(_) => unreachable!("settings opens the ledger only with a move ID"),
            Request::Start(request) => self.start(&read, request),
            Request::Status(request) => {
                let tx = read.transaction().map_err(super::database)?;
                reply(&tx, &request.move_id, false)
            }
            Request::Report(page) => {
                require(&read, &page.move_id)?;
                let report = super::units::report(&read, &page).map_err(|error| match error {
                    rusqlite::Error::InvalidQuery => {
                        Refusal::new("invalid_params", "The report page is not valid.", None)
                    }
                    other => super::database(other),
                })?;
                Ok((
                    serde_json::to_value(report).map_err(super::internal)?,
                    false,
                ))
            }
            Request::LookAgain(request) => {
                let id = request.move_id;
                let mut record = require(&read, &id)?;
                if record.state() == "running" {
                    return reply(&read, &id, false);
                }
                ready(record.state())?;
                let changed = source::fingerprint(&self.old)? != record.old.fingerprint;
                if changed {
                    source::probe(&self.old, &self.db, self.free_bytes)?;
                }
                // The apps can change without a write to context.db (an
                // undo, for example). Always check their listings again.
                record.totals.checked_at_ms = None;
                record.totals.clean_look = !changed;
                record.totals.left.clear();
                record.totals.accounted = record.totals.has_accounted();
                record.totals.account.clear();
                let conn = state::write(path).map_err(super::database)?;
                conn.execute(
                    "UPDATE app_moves SET state='running',
                        step=CASE WHEN ?2 THEN 'copying_store' ELSE 'listing' END,totals=?3,updated_at_ms=?4
                     WHERE move_id=?1 AND state='ready'",
                    params![id, changed, encode(&record.totals).map_err(super::database)?, now()],
                ).map_err(super::database)?;
                reply(&conn, &id, true)
            }
            Request::Switched(request) => {
                let id = request.move_id;
                let record = require(&read, &id)?;
                if record.state() == "switched" {
                    return reply(&read, &id, false);
                }
                ready(record.state())?;
                if record.totals.switch_checked_at().is_none() {
                    return Err(Refusal::new(
                        "not_ready",
                        "Check for changes before switching.",
                        None,
                    ));
                }
                let conn = state::write(path).map_err(super::database)?;
                let updated = conn.execute("UPDATE app_moves SET state='switched',updated_at_ms=?2 WHERE move_id=?1 AND state='ready'
                    AND json_extract(totals,'$.clean_look') AND json_extract(totals,'$.checked_at_ms') IS NOT NULL",
                    params![id, now()]).map_err(super::database)?;
                if updated == 0 {
                    let current = require(&conn, &id)?;
                    if current.state() != "switched" {
                        ready(current.state())?;
                        return Err(Refusal::new(
                            "not_ready",
                            "Check for changes before switching.",
                            None,
                        ));
                    }
                }
                reply(&conn, &id, false)
            }
            Request::WentBack(mut request) => {
                request.apps.sort_unstable();
                let apps: Vec<_> = request.apps.iter().map(|app| app.harness()).collect();
                let mut conn = state::write(path).map_err(super::database)?;
                let edit = self.background.edit();
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(super::database)?;
                let at = now();
                if let Some(id) = &request.move_id {
                    let mut record = require(&tx, id)?;
                    if record.apps != request.apps {
                        return Err(Refusal::new(
                            "request_conflict",
                            "This move was started for different apps.",
                            None,
                        ));
                    }
                    match record.state() {
                        "went_back" => return reply(&tx, id, false),
                        "switched" => (),
                        _ => {
                            return Err(Refusal::new(
                                "not_switched",
                                "The new plugin doesn't use this move's data yet.",
                                None,
                            ))
                        }
                    }
                    record.totals.went_back_at_ms = Some(at);
                    tx.execute(
                        "UPDATE app_moves SET totals=?2,updated_at_ms=?3 WHERE move_id=?1",
                        params![id, encode(&record.totals).map_err(super::database)?, at],
                    )
                    .map_err(super::database)?;
                }
                edit.checkpoint_pause(&tx, &apps, at)
                    .map_err(super::database)?;
                let answer = match &request.move_id {
                    Some(id) => reply(&tx, id, false)?,
                    None => (json!({"move": null}), false),
                };
                tx.commit().map_err(super::database)?;
                edit.publish_pause(&apps);
                Ok(answer)
            }
            Request::GiveUp(request) => {
                let id = request.move_id;
                let mut record = require(&read, &id)?;
                if matches!(record.state(), "switched" | "went_back") {
                    return Err(already_switched(record.state()));
                }
                if record.state() == "given_up"
                    || (record.state() == "running" && record.step == "removing")
                {
                    return reply(&read, &id, false);
                }
                let mut conn = state::write(path).map_err(super::database)?;
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(super::database)?;
                // Re-read under the reservation: the last copying batch may
                // have committed a project receipt after the initial read.
                record = require(&tx, &id)?;
                record.totals.checked_at_ms = None;
                record.totals.account.clear();
                if record.step != "removing" {
                    record.totals.left.clear();
                }
                tx.execute("UPDATE app_moves SET state='running',step='removing',totals=?2,problem=NULL,updated_at_ms=?3 WHERE move_id=?1",
                    params![id, encode(&record.totals).map_err(super::database)?, now()]).map_err(super::database)?;
                let answer = reply(&tx, &id, true)?;
                tx.commit().map_err(super::database)?;
                Ok(answer)
            }
        }
    }

    fn start(&self, read: &Connection, mut request: Start) -> Result<(Value, bool), Refusal> {
        let id = request.move_id;
        request.apps.sort_unstable();
        if let Some(record) = state::load(read, &id).map_err(super::database)? {
            if record.apps != request.apps || record.after_switch != request.after_switch {
                return Err(Refusal::new(
                    "request_conflict",
                    "This move was started with different options.",
                    None,
                ));
            }
            if record.state() != "failed" {
                return reply(read, &id, false);
            }
            let conn = state::write(&self.db.path).map_err(super::database)?;
            conn.execute("UPDATE app_moves SET state='running',problem=NULL,updated_at_ms=?2 WHERE move_id=?1 AND state='failed'",
                params![id, now()]).map_err(super::database)?;
            return reply(&conn, &id, true);
        }
        refuse_other(read)?;
        let observed = source::probe(&self.old, &self.db, self.free_bytes)?;
        let mut conn = state::write(&self.db.path).map_err(super::database)?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(super::database)?;
        refuse_other(&tx)?;
        tx.execute(
            "INSERT INTO app_moves (move_id,state,step,apps,after_switch,old_store,created_at_ms,updated_at_ms)
             VALUES (?1,'running','copying_store',?2,?3,?4,?5,?5)",
            params![id, encode(&request.apps).map_err(super::database)?, request.after_switch,
                encode(&observed).map_err(super::database)?, now()],
        ).map_err(super::database)?;
        // A program without this ledger must not serve the store any more.
        crate::context_db::need_app_move_ledger(&tx).map_err(super::database)?;
        let answer = reply(&tx, &id, true)?;
        tx.commit().map_err(super::database)?;
        Ok(answer)
    }
}

pub(super) fn ready(state: &str) -> Result<(), Refusal> {
    match state {
        "ready" => Ok(()),
        "switched" | "went_back" => Err(already_switched(state)),
        _ => Err(Refusal::new(
            "not_ready",
            "This move is not ready yet.",
            None,
        )),
    }
}

fn already_switched(state: &str) -> Refusal {
    Refusal::new(
        "already_switched",
        if state == "went_back" {
            "This move's data stays, even after going back to the old plugin."
        } else {
            "The new plugin already uses this data, so it stays."
        },
        None,
    )
}

fn refuse_other(conn: &Connection) -> Result<(), Refusal> {
    if let Some(id) = state::open_id(conn).map_err(super::database)? {
        Err(Refusal::new(
            "other_move",
            "Another move is not finished.",
            Some(json!({"move_id":id})),
        ))
    } else {
        Ok(())
    }
}

fn reply(conn: &Connection, id: &str, run: bool) -> Result<(Value, bool), Refusal> {
    Ok((json!({"move": state::status(conn, id)?}), run))
}
