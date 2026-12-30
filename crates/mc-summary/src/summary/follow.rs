//! Following a first turn across a module restart.
//!
//! A first turn is sent to the summarizer in a child session at the runner,
//! and its send record names the run as soon as the runner does
//! ([`turn_one::Dispatch`]). When the module process stops while that run is
//! in flight, the run still finishes at the runner. A new module process
//! reads which chats have such a record once, when it starts
//! ([`read_at_start`]). When one of those chats is set up, the process looks
//! its record up by its key ([`inherited`]) and starts one run for the
//! session that sends nothing: it reads the run by its id in the recorded
//! child ([`run`]), checks the answer against the same messages, rebuilt
//! from the session's transcript, and hands it to the session's ordinary
//! publication, under the publication and attempt the record names, with the
//! same second turn after it.
//!
//! Only a finished, usable answer is taken. A run that completed with a
//! reply that validates, to the question this build would ask, is published
//! and reported to routing as the process that sent it would have reported
//! it. Billing-scope refusals keep the original dispatch until its result
//! can be read, non-delivery is proved, or the dispatch is closed as lost.
//! An end without a usable answer gives the record up. A known failure,
//! an invalid reply or a changed question leaves the next pass free to try
//! again. If the answer is lost, the record holds a gate until the chat has
//! a new message or a person requests a wrap-up.
//! Giving up supersedes the record without a routing report, and
//! the session's wrap-up, failure, wait and budget state stay as the restart
//! left them, and the one-time permission to summarize past the newest user
//! message (the floor lift), if the run spent it, is given back. A run that failed is not
//! reported to routing, and its share of the summary budget stays spent. A
//! record still in `sending` (the process stopped before the runner named
//! the run) is closed as lost at startup. A stop of the chat during a follow is a
//! stop, as for a sent run.
//!
//! The answer is used only for the question this build would ask now. The
//! send record keeps the identity of what was sent ([`run::send_identity`]:
//! the system prompt, the complete fitted prompt, the parameters that shape
//! the answer and the validation options). The follow builds the same send
//! from the store as it is now, with the code a send uses, and gives the
//! record up when the identities differ: a new build's texts, a changed
//! setting, or an earlier summary changed since all do that.
//!
//! The record keeps no chat text, so the follow reads the chunk's messages
//! from the runner's transcript to rebuild the send. Its other runner calls
//! are the recorded run's status and result, and on a stop that run's
//! status, cancel and final result. It reads no capability or setting,
//! asks routing for no decision and sends nothing. What the send took from
//! the runner or from the send path, and the store cannot give back, is
//! recorded with the run's id ([`turn_one::Sent`]): the temperature it was
//! sent with, or that it carried none, and whether it was the resend after
//! a proven non-delivery, which leaves the tool list out.
//!
//! A retry's run (a child named `…:retryN`) is never followed. The sending
//! process reports all runs of a routing decision together when it ends,
//! and the record names only the newest, so a follower could not report
//! the earlier ones as the sender would have. After a restart during a
//! retry, that decision's usage is not reported to routing, as for any run
//! a restart interrupted before runs were followed.
//!
//! Routing counts a report once per decision and run id, so a success the
//! earlier process already reported is answered as a duplicate and counted
//! once.
//!
//! One serving module process per store is assumed: the claim that keeps two
//! follows of one record apart ([`Working`]) and the list read at start are
//! held in the process. The daemon starts one module process, and the
//! command-line tools never set a session up. Were two serving processes to
//! share a store, the publication guard ([`turn_one::commit`]) would still
//! let one of them publish, and routing would still count each run once.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use cortexkit_role_compaction::read::{Entry, SessionRef, StepUsage};
use cortexkit_role_compaction::setup::ModelRef;
use cortexkit_role_llm_runner::run::{RunResultRequest, RunStatusRequest};
use cortexkit_role_routing::report::Outcome;
use serde_json::Value;

use super::account_wait::SendKind;
use super::hold::Hold;
use super::payer::Gate;
use super::placement;
use super::prompts::SummaryPrompts;
use super::run::{
    self, Asked, CallError, Failure, ObservedSend, Request, RunWait, Summarized, SummaryError,
};
use super::two_pass::turn_one::{self, Dispatched, FloorLift, Sent, Shape};
use super::two_pass::turn_two::{self, Working};
use super::{chunk, fit};
use crate::client::{Child, ClientError, RunnerClient};
use crate::context_db::ContextDb;
use crate::routing::Router;
use crate::stop_session::{Reading, Sessions};

/// A chat whose first turn a process may follow: its session, harness and
/// carrier, as its send records name them.
type Chat = (String, String, String);

type Gates = HashMap<PathBuf, HashMap<Chat, (String, super::payer::Gate)>>;

fn gates() -> &'static Mutex<Gates> {
    static GATES: OnceLock<Mutex<Gates>> = OnceLock::new();
    GATES.get_or_init(Mutex::default)
}

/// Summary admission from the saved dispatch, without a store read on a chat's worker.
pub fn payer_gate(db: &ContextDb, session: &SessionRef) -> Option<super::payer::Gate> {
    payer_gate_for_path(&db.path, session)
}

/// A cold Context-pane read can use the gates loaded at module start.
pub fn payer_gate_for_path(
    path: &std::path::Path,
    session: &SessionRef,
) -> Option<super::payer::Gate> {
    let gates = gates().lock().expect("summary payer gates");
    let chats = gates.get(path)?;
    if chats.is_empty() {
        return None;
    }
    Some(chats.get(&chat_of(session))?.1.clone())
}

pub fn clear_payer_gate(db: &ContextDb, session: &SessionRef) {
    if let Some(chats) = gates()
        .lock()
        .expect("summary payer gates")
        .get_mut(&db.path)
    {
        chats.remove(&chat_of(session));
    }
}

fn remember_gate(db: &ContextDb, session: &SessionRef, stage: String, gate: Gate) {
    gates()
        .lock()
        .expect("summary payer gates")
        .entry(db.path.clone())
        .or_default()
        .insert(chat_of(session), (stage, gate));
}

pub(super) async fn save_lost_send(
    db: &ContextDb,
    stage: &str,
    session: &SessionRef,
    newest: u64,
    by_person: bool,
) {
    let gate = Gate::Lost { newest, by_person };
    let stage = stage.to_owned();
    remember_gate(db, session, stage.clone(), gate.clone());
    let path = db.path.clone();
    let saved =
        tokio::task::spawn_blocking(move || turn_one::lose(&gate_writer(&path)?, &stage, &gate))
            .await;
    if !matches!(saved, Ok(Ok(true))) {
        log_gate_save_failed(session);
    }
}

fn gate_writer(path: &Path) -> rusqlite::Result<rusqlite::Connection> {
    use rusqlite::OpenFlags;
    let conn = crate::context_db::open_connection(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(crate::context_db::CONTEXT_BUSY_TIMEOUT)?;
    Ok(conn)
}

/// A replacement suffix is new work. Keep the unchanged prefix held, even
/// if the write to preserve that boundary for a restart fails.
pub fn lower_lost_gate(
    db: &ContextDb,
    session: &SessionRef,
    from_ordinal: u64,
) -> Option<tokio::task::JoinHandle<()>> {
    let newest = from_ordinal.saturating_sub(1);
    let (stage, gate) = {
        let mut gates = gates().lock().expect("summary payer gates");
        let (stage, gate) = gates.get_mut(&db.path)?.get_mut(&chat_of(session))?;
        let Gate::Lost { newest: old, .. } = gate else {
            return None;
        };
        if *old <= newest {
            return None;
        }
        *old = newest;
        (stage.clone(), gate.clone())
    };
    let path = db.path.clone();
    let session = session.clone();
    Some(tokio::task::spawn_blocking(move || {
        if gate_writer(&path)
            .and_then(|mut conn| turn_one::lower_lost(&mut conn, &stage, &gate, newest))
            .is_err()
        {
            log_gate_save_failed(&session);
        }
    }))
}

/// A Setup ends only holds that proved the old request was not sent.
pub async fn release_payer_setup(db: &Arc<ContextDb>, session: &SessionRef) {
    let chat = chat_of(session);
    let stage = gates()
        .lock()
        .expect("summary payer gates")
        .get(&db.path)
        .and_then(|chats| chats.get(&chat))
        .and_then(|(stage, gate)| (*gate == super::payer::Gate::Setup).then(|| stage.clone()));
    let Some(stage) = stage else { return };
    let db_for_write = Arc::clone(db);
    let updating = stage.clone();
    let result = tokio::task::spawn_blocking(move || {
        db_for_write.with_connection(|conn| {
            conn.execute(
        "UPDATE memory_stage_attempts SET request_json = json_remove(request_json, '$.payerGate')
         WHERE stage_key = ?1 AND json_extract(request_json, '$.payerGate.state') = 'setup'",
        [updating],
    )
        })
    })
    .await;
    if matches!(result, Ok(Ok(_))) {
        if let Some(chats) = gates()
            .lock()
            .expect("summary payer gates")
            .get_mut(&db.path)
        {
            if matches!(chats.get(&chat), Some((current, super::payer::Gate::Setup)) if *current == stage)
            {
                chats.remove(&chat);
            }
        }
    }
}

pub(super) async fn save_payer_exit(
    db: Option<&ContextDb>,
    stage: Option<&str>,
    session: &SessionRef,
    exit: &super::payer::Exit,
    newest: u64,
) {
    use super::payer::Gate;
    let gate = Gate::from_exit(exit, newest);
    let ids = exit.ids();
    let previous = db.and_then(|db| payer_gate(db, session));
    if previous != Some(gate.clone()) || gate != Gate::Resting {
        tracing::info!(target: "mc_module::summary::follow",
            session = %session.session, run_id = ids.run.as_deref().unwrap_or(""), state = gate.event(),
            "ck-mc: historian: summary payer state changed"
        );
    }
    let Some(db) = db else { return };
    let stage = stage.unwrap_or_default().to_owned();
    remember_gate(db, session, stage.clone(), gate.clone());
    if stage.is_empty() {
        return;
    }
    if gate == Gate::Resting {
        relist(db, chat_of(session), stage.clone());
    }
    let path = db.path.clone();
    let ids = ids.clone();
    let result = tokio::task::spawn_blocking(move || {
        use rusqlite::OpenFlags;
        let conn = crate::context_db::open_connection(
            &path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        conn.busy_timeout(crate::context_db::CONTEXT_BUSY_TIMEOUT)?;
        let state = if gate == Gate::Resting { "dispatched" } else { "superseded" };
        let json = serde_json::to_string(&gate).expect("summary payer gate serializes");
        conn.execute(
            "UPDATE memory_stage_attempts SET state = ?2, child_session_id = ?3,
                request_json = json_set(request_json, '$.payerGate', json(?4), '$.sendId', ?5, '$.runId', ?6)
             WHERE stage_key = ?1 AND state IN ('sending', 'dispatched')",
            rusqlite::params![stage, state, ids.child, json, ids.send, ids.run.unwrap_or_default()],
        )
    }).await;
    if !matches!(result, Ok(Ok(1))) {
        log_gate_save_failed(session);
    }
}

fn log_gate_save_failed(session: &SessionRef) {
    tracing::warn!(target: "mc_module::summary::follow", session = %session.session,
        "ck-mc: historian: saving the summary payer state failed");
}

fn chat_of(session: &SessionRef) -> Chat {
    (
        session.session.clone(),
        session.harness.clone(),
        format!("ck-mc:{}", session.runner),
    )
}

/// For each store, the chats that had an open first turn of an earlier
/// module process when this process started, with that record's key.
fn at_start() -> &'static Mutex<HashMap<PathBuf, HashMap<Chat, String>>> {
    static AT_START: OnceLock<Mutex<HashMap<PathBuf, HashMap<Chat, String>>>> = OnceLock::new();
    AT_START.get_or_init(Mutex::default)
}

/// Read which chats of `db` have an open first turn, once, when the module
/// process starts and before it sets any session up. Ordinary inherited
/// records are followed at most once. A payer rest can be visited again on
/// Setup, even in the same process, without arming a timer.
pub fn read_at_start(db: &ContextDb) {
    if let Err(error) = super::stretch::write::store::read_setup_holds(db) {
        tracing::warn!(target: "mc_module::summary::follow", %error,
            "ck-mc: history stretch: reading payer holds after restart failed");
    }
    let stored = db.with_connection(|conn| -> rusqlite::Result<_> {
        let mut query = conn.prepare(
            "SELECT a.session_id, a.harness, a.carrier, a.stage_key, a.state, a.request_json,
                    NOT EXISTS (SELECT 1 FROM memory_stage_attempts newer
                        WHERE newer.stage = a.stage AND newer.session_id = a.session_id
                          AND newer.carrier = a.carrier AND newer.harness = a.harness
                          AND (newer.started_at, newer.rowid) > (a.started_at, a.rowid))
             FROM memory_stage_attempts a WHERE a.stage = 'turn_one' AND a.carrier LIKE 'ck-mc:%'
               AND (a.state = 'sending' OR CASE WHEN json_valid(a.request_json)
                      THEN json_type(a.request_json, '$.payerGate') END IS NOT NULL)",
        )?;
        let rows = query.query_map([], |row| {
            Ok((
                (
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ),
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, bool>(6)?,
            ))
        })?;
        let mut latest = HashMap::new();
        let mut cut_off = Vec::new();
        for row in rows {
            let (chat, stage, state, request, is_latest) = row?;
            if !is_latest && state != "sending" {
                continue;
            }
            let request: Value = request
                .as_deref()
                .and_then(|json| serde_json::from_str(json).ok())
                .unwrap_or(Value::Null);
            if state == "sending" {
                let gate = turn_one::lost_gate(&request);
                cut_off.push((stage.clone(), gate.clone()));
                if is_latest {
                    latest.insert(chat, (stage, gate));
                }
            } else {
                if let Ok(gate) = serde_json::from_value::<Gate>(request["payerGate"].clone()) {
                    if gate != Gate::Resting || state == "dispatched" {
                        latest.insert(chat, (stage, gate));
                    }
                }
            }
        }
        Ok((latest, cut_off))
    });
    match stored {
        Ok((stored, cut_off)) => {
            gates()
                .lock()
                .expect("summary payer gates")
                .insert(db.path.clone(), stored);
            // Keep the gates even if a close fails. Each chat's write is
            // independent so a bad row cannot roll back the other closes.
            for (stage, gate) in cut_off {
                if let Err(error) = db.with_connection(|conn| turn_one::lose(conn, &stage, &gate)) {
                    tracing::warn!(target: "mc_module::summary::follow", %error, %stage,
                        "ck-mc: historian: could not close a cut-off send; its chat stays held");
                }
            }
        }
        Err(error) => log_start_read_failed(&error),
    }
    match db.with_connection(|conn| turn_one::open_at_start(conn)) {
        Ok(rows) => {
            // Oldest first: a chat's newest record is the one kept.
            let chats = rows
                .into_iter()
                .map(|(session, harness, carrier, stage)| ((session, harness, carrier), stage))
                .collect();
            at_start()
                .lock()
                .expect("first turns at start")
                .insert(db.path.clone(), chats);
        }
        Err(error) => log_start_read_failed(&error),
    }
}

fn log_start_read_failed(error: &rusqlite::Error) {
    tracing::warn!(target: "mc_module::summary::follow",
        %error,
        "ck-mc: historian: reading first turns sent before a restart failed"
    );
}

/// Take `chat` off the list [`read_at_start`] keeps for `db`: the key of
/// its record, if it had one.
fn take_listed(db: &ContextDb, chat: &Chat) -> Option<String> {
    at_start()
        .lock()
        .expect("first turns at start")
        .get_mut(&db.path)?
        .remove(chat)
}

/// Put `chat` back on the list, when its record could not be read.
fn relist(db: &ContextDb, chat: Chat, stage: String) {
    at_start()
        .lock()
        .expect("first turns at start")
        .entry(db.path.clone())
        .or_default()
        .insert(chat, stage);
}

fn relist_resting(db: &ContextDb, chat: Chat, stage: String) {
    // A failed write must not put an old send back in front of a new one.
    let gates = gates().lock().expect("summary payer gates");
    if matches!(
        gates.get(&db.path).and_then(|chats| chats.get(&chat)),
        Some((current, super::payer::Gate::Resting)) if *current == stage
    ) {
        at_start()
            .lock()
            .expect("first turns at start")
            .entry(db.path.clone())
            .or_default()
            .entry(chat)
            .or_insert(stage);
    }
}

use crate::context_db::first_turn::validated;

/// A first turn an earlier module process sent for this session, which this
/// process's run follows.
#[derive(Clone, Debug)]
pub struct Follow {
    record: Dispatched,
    shape: Shape,
    sent: Sent,
    resting: bool,
    person: bool,
    publication_admitted: bool,
    /// Held while a run of this process follows the record, so no other run
    /// of it follows the same one.
    _claim: Arc<Working>,
}

impl Follow {
    pub fn from_person(mut self) -> Self {
        self.person = true;
        self
    }
    /// The first and last ordinal of the chunk the record names.
    pub fn chunk(&self) -> (u64, u64) {
        self.record.send.chunk
    }

    pub fn matches_memory_scope(&self, scope: &str, agent: Option<&str>) -> bool {
        let stage: Value = serde_json::from_str(&self.record.send.stage_key).unwrap_or_default();
        let stored = stage[0].as_str();
        if crate::memory_levels::is_agent_staging_key(scope)
            || stored.is_some_and(crate::memory_levels::is_agent_staging_key)
        {
            return stored == Some(scope)
                && agent.is_some()
                && self.record.agent_memory_owner.as_deref() == agent;
        }
        true
    }

    fn summary_only(&self) -> bool {
        is_summary_only(&self.record)
    }

    /// A resting run still gets its read when its old memory scope can no
    /// longer publish here. A person's wrap-up can then close that dispatch.
    pub fn admit_memory_scope(mut self, scope: &str, agent: Option<&str>) -> Option<Self> {
        // A summary-only reply never takes on the chat's current owner. It
        // settles its original record and contributes only session history.
        if self.summary_only() || self.matches_memory_scope(scope, agent) {
            Some(self)
        } else if self.resting {
            self.publication_admitted = false;
            Some(self)
        } else {
            None
        }
    }

    /// The validation options the reply was asked under.
    pub fn emergency(&self) -> bool {
        self.shape.emergency
    }

    pub fn force_keep_last_compartment(&self) -> bool {
        self.shape.force_keep_last_compartment
    }

    /// The run was a "Summarize history" attempt.
    pub fn wrapup(&self) -> bool {
        self.shape.wrapup
    }

    /// The floor lift the earlier process spent to start the run.
    pub fn floor_lift(&self) -> Option<&FloorLift> {
        self.shape.floor_lift.as_ref()
    }
}

fn is_summary_only(record: &Dispatched) -> bool {
    let stage: Value = serde_json::from_str(&record.send.stage_key).unwrap_or_default();
    stage[0].as_str() == Some(crate::memory_levels::SUMMARY_ONLY_STAGE_KEY)
}

/// What Setup finds for a session that had an open first turn of an
/// earlier module process when this process started.
pub enum Inherited {
    /// A run this process follows.
    Follow(Box<Follow>),
    /// The record was given up without a run: the floor lift the earlier
    /// process spent for it, if it spent one, goes back to the session for
    /// its next eligible pass.
    GivenUp(Option<FloorLift>),
}

/// The session's first turn that an earlier module process sent and never
/// read, when this process may follow it: the chat had one when this
/// process started ([`read_at_start`]), the record is still open, its
/// memory pack is the session's (`pack`), and its chunk starts where the
/// session's summaries end (`from`) and after the session's cut. A record of
/// another pack is left as it is; the session's next ordinary pass
/// supersedes it. A record past the bounds second turns are recovered within
/// (three visits, a day), or one this process can no longer use, is given up
/// here. A visit is counted for the record that is followed. A stop of the
/// chat admitted in `stops` and not yet run by its worker leaves the record
/// as it is, for the chat's next Setup.
pub fn inherited(
    db: &ContextDb,
    session: &SessionRef,
    from: u64,
    cut: Option<u64>,
    pack: Option<&str>,
    live: Option<&crate::summary::two_pass::pack_authority::Live>,
    stops: &Sessions,
) -> Option<Inherited> {
    inherited_matching(db, session, from, cut, (pack, live), stops, false)
}

/// A chat without a writable level can follow its summary-only send, not a
/// send from a project it left. Leave that project's record untouched.
pub fn inherited_without_memory_level(
    db: &ContextDb,
    session: &SessionRef,
    from: u64,
    cut: Option<u64>,
    stops: &Sessions,
) -> Option<Inherited> {
    inherited_matching(db, session, from, cut, (None, None), stops, true)
}

fn inherited_matching(
    db: &ContextDb,
    session: &SessionRef,
    from: u64,
    cut: Option<u64>,
    (pack, live): (
        Option<&str>,
        Option<&crate::summary::two_pass::pack_authority::Live>,
    ),
    stops: &Sessions,
    summary_only: bool,
) -> Option<Inherited> {
    let chat = chat_of(session);
    let stage = take_listed(db, &chat)?;
    let gate = payer_gate(db, session);
    if matches!(gate, Some(Gate::Lost { .. })) {
        return None;
    }
    let resting = gate == Some(Gate::Resting);
    let record = match db.with_connection(|conn| turn_one::open_record(conn, &stage)) {
        Ok(Some(turn_one::Open::Dispatched(record))) => *record,
        Ok(Some(turn_one::Open::Incomplete(gate))) => {
            if !supersede(
                db,
                session,
                &stage,
                Why::RecordIncomplete,
                Some(gate),
                Ending::Setup(stops),
            ) {
                relist(db, chat, stage);
            }
            return None;
        }
        // Published, superseded or sent again since: nothing to follow.
        Ok(None) => return None,
        Err(error) => {
            tracing::warn!(target: "mc_module::summary::follow",
                session = %session.session,
                %error,
                "ck-mc: historian: reading first turns sent before a restart failed"
            );
            relist(db, chat, stage);
            return None;
        }
    };
    let recorded_summary_only = is_summary_only(&record);
    if summary_only && !recorded_summary_only {
        relist(db, chat, stage);
        return None;
    }
    let matches = recorded_summary_only
        || live.map_or(record.memory_pack.as_deref() == pack, |live| {
            live.matches_record(
                record.memory_pack.as_deref(),
                record
                    .shape
                    .as_ref()
                    .and_then(|shape| shape.memory_pack_digest.as_deref()),
            )
        });
    if !matches && !resting {
        // The chat's pack can still be on its way after a start.
        relist(db, chat, stage);
        return None;
    }
    let Some(claim) = Working::claim(db, &record.send.stage_key) else {
        if resting {
            relist(db, chat, stage);
        }
        return None;
    };
    let floor_lift = record
        .shape
        .as_ref()
        .and_then(|shape| shape.floor_lift.clone());
    // A stop of the chat can be admitted before this Setup ran, its job
    // queued behind it. Setup then neither follows nor gives up: the record
    // stays exactly as it is, the chat goes back on the list, and the chat's
    // next Setup decides by these rules. Until then the chat's next ordinary
    // send supersedes the record, as it did before runs were followed.
    let stop_pending = || {
        ended(session, &record.send.stage_key, "kept", "stop_pending");
        relist(db, chat.clone(), stage.clone());
        None
    };
    let give_up = |reason: Why| {
        if resting {
            relist(db, chat.clone(), stage.clone());
            return None;
        }
        if supersede(
            db,
            session,
            &record.send.stage_key,
            reason,
            reason.gate(record.newest_at_send, record.wrapup),
            Ending::Setup(stops),
        ) {
            Some(Inherited::GivenUp(floor_lift.clone()))
        } else {
            stop_pending()
        }
    };
    // The sending process reports every run of a routing decision together
    // at its end, and the record names only the newest one. A retry's
    // earlier runs cannot be reported as the sender would have, so a retry
    // is never followed: its usage goes unreported, and without its answer
    // a fresh send must wait for new work.
    // A replacement for a proved unsent request has no earlier usage to report.
    if !resting && !payer_retry(&record.child) && retry_of(&record.child) > 0 {
        return give_up(Why::RetryRun);
    }
    if !resting && record.visits >= turn_two::UNKNOWN_MAX_VISITS {
        return give_up(Why::TooManyVisits);
    }
    if !resting && run::now_ms() - record.started_at >= turn_two::UNREACHABLE_MAX_AGE_MS {
        return give_up(Why::TooOld);
    }
    // A record that does not say what was sent, or what the send carried
    // that the store cannot give back, cannot be compared with this build's
    // send.
    let (Some(shape), Some(sent), Some(_)) = (
        record.shape.clone(),
        record.sent.clone(),
        record.send_digest.as_ref(),
    ) else {
        return give_up(Why::RecordIncomplete);
    };
    if !resting && record.run_id.is_empty() {
        return give_up(Why::RecordIncomplete);
    }
    let chunk_moved = record.send.chunk.0 != from || cut.is_some_and(|cut| cut >= from);
    if chunk_moved && !resting {
        return give_up(Why::ChunkMoved);
    }
    // The visit is counted under the lock that admits stops too, so a stop
    // is either seen here or admitted after Setup chose to follow.
    let counted = db.with_connection(|conn| {
        stops.unless_stop_pending(session, || {
            turn_two::count_visit(conn, &record.send.stage_key)
        })
    });
    let Some(counted) = counted else {
        return stop_pending();
    };
    if let Err(error) = counted {
        tracing::warn!(target: "mc_module::summary::follow",
            session = %session.session,
            %error,
            "ck-mc: historian: counting a visit of a first turn failed"
        );
        relist_resting(db, chat, stage);
        return None;
    }
    Some(Inherited::Follow(Box::new(Follow {
        record,
        shape,
        sent,
        resting,
        person: false,
        publication_admitted: matches && !chunk_moved,
        _claim: Arc::new(claim),
    })))
}

/// Who may stop the chat while a give-up is written ([`supersede`]).
enum Ending<'a> {
    /// Setup: a stop of the chat admitted in these stops whose job the
    /// chat's worker has not run yet.
    Setup(&'a Sessions),
    /// A running follow of the run with this id: a stop of the follow's own
    /// tracked work.
    Follow(&'a str),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Why {
    ChildUnknown,
    RunUnknown,
    Unread,
    RetryRun,
    TooManyVisits,
    TooOld,
    RecordIncomplete,
    ChunkMoved,
    ChunkChanged,
    PromptsChanged,
    PromptsUnavailable,
    PublicationAuthorityChanged,
    MemoryChanged,
    RunNotCompleted,
    ReplyCutOff,
    ReplyEmpty,
    ReplyInvalid,
    PlacementChanged,
    Hold(&'static str),
}

impl Why {
    fn label(self) -> &'static str {
        match self {
            Self::ChildUnknown => "child_unknown",
            Self::RunUnknown => "run_unknown",
            Self::Unread => "unread",
            Self::RetryRun => "retry_run",
            Self::TooManyVisits => "too_many_visits",
            Self::TooOld => "too_old",
            Self::RecordIncomplete => "record_incomplete",
            Self::ChunkMoved => "chunk_moved",
            Self::ChunkChanged => "chunk_changed",
            Self::PromptsChanged => "prompts_changed",
            Self::PromptsUnavailable => "prompts_unavailable",
            Self::PublicationAuthorityChanged => "publication_authority_changed",
            Self::MemoryChanged => "memory_changed",
            Self::RunNotCompleted => "run_not_completed",
            Self::ReplyCutOff => "reply_cut_off",
            Self::ReplyEmpty => "reply_empty",
            Self::ReplyInvalid => "reply_invalid",
            Self::PlacementChanged => placement::CODE,
            Self::Hold(code) => code,
        }
    }

    fn gate(self, newest: u64, by_person: bool) -> Option<Gate> {
        match self {
            Self::ChildUnknown
            | Self::RunUnknown
            | Self::Unread
            | Self::RetryRun
            | Self::TooManyVisits
            | Self::TooOld
            | Self::RecordIncomplete
            | Self::PromptsUnavailable => Some(Gate::Lost { newest, by_person }),
            Self::ChunkMoved
            | Self::ChunkChanged
            | Self::PromptsChanged
            | Self::PublicationAuthorityChanged
            | Self::MemoryChanged
            | Self::RunNotCompleted
            | Self::ReplyCutOff
            | Self::ReplyEmpty
            | Self::ReplyInvalid
            | Self::PlacementChanged
            | Self::Hold(_) => None,
        }
    }
}

/// Give the record up and retain any lost-answer gate, unless a stop
/// of the chat has been admitted (`ending` says which): then nothing is
/// written and `false` is returned, and the caller ends as that stop ends it.
/// The stop question and the store write are one step under the lock that
/// admits stops, so a stop is either admitted before the step and seen by
/// it, or admitted after the record was written; one admitted after finds a
/// follow that ended and is answered that its run had already finished
/// ([`crate::stop_session::end_unless_stopped`]). The store's connection is
/// taken before that lock, so stop admission waits only for the write. A
/// record whose update failed stays open for a later process; any gate is
/// still enforced in this process.
fn supersede(
    db: &ContextDb,
    session: &SessionRef,
    stage: &str,
    reason: Why,
    lost: Option<Gate>,
    ending: Ending<'_>,
) -> bool {
    #[cfg(test)]
    tests::gate::pause(tests::gate::At::BeforeStopCheck);
    let written = db.with_connection(|conn| {
        #[cfg(test)]
        tests::gate::pause(tests::gate::At::BeforeStopLock);
        let write = || {
            let written = if let Some(gate) = lost {
                let written = turn_one::lose(conn, stage, &gate);
                if !matches!(written, Ok(false)) {
                    remember_gate(db, session, stage.to_owned(), gate);
                }
                written
            } else {
                turn_one::supersede(conn, stage)
            };
            #[cfg(test)]
            tests::gate::pause(tests::gate::At::InsideTheEnding);
            written
        };
        match ending {
            Ending::Setup(stops) => stops.unless_stop_pending(session, write),
            Ending::Follow(run_id) => crate::stop_session::end_unless_stopped(run_id, write),
        }
    });
    let Some(written) = written else {
        return false;
    };
    #[cfg(test)]
    tests::gate::pause(tests::gate::At::AfterTheEnding);
    let reason = reason.label();
    match written {
        Ok(_) => ended(session, stage, "given_up", reason),
        Err(error) => tracing::warn!(target: "mc_module::summary::follow",
            session = %session.session,
            %stage,
            %reason,
            error_class = %store_error_class(&error),
            "ck-mc: historian: a followed first turn's send record could not be updated"
        ),
    }
    true
}

/// A stop of the chat admitted before the follow read the run ends it as a
/// stop before an ordinary run's send ends: nothing was read, so nothing is
/// reported, and the record stays for a later process.
fn stopped_before_read(session: &SessionRef, stage: &str) -> SummaryError {
    ended(session, stage, "kept", "stopped");
    run::stopped_before_summary_send(None, None)
}

/// What a follow that has read its run's result needs to end, given up or
/// stopped.
struct AfterResult<'a> {
    db: &'a ContextDb,
    session: &'a SessionRef,
    stage: &'a str,
    decision_id: &'a str,
    deadline: tokio::time::Instant,
    usage: &'a [(String, StepUsage)],
    run_id: &'a str,
    newest: u64,
    by_person: bool,
}

impl AfterResult<'_> {
    /// The chat's stop ended the follow: reported to routing as cancelled,
    /// with the usage read, as an ordinary run's stop is, and the record
    /// kept for a later process.
    async fn stopped<C: Router>(&self, client: &C) {
        report(
            client,
            self.session,
            self.stage,
            self.decision_id,
            self.deadline,
            Failure::Stopped(Box::new(SummaryError::StoppedBeforeSend))
                .routing_outcome(!self.usage.is_empty()),
            self.usage,
        )
        .await;
        ended(self.session, self.stage, "kept", "stopped");
    }

    /// Give the record up, unless a stop of the chat was admitted before the
    /// write: then the follow ends as a stop in the result wait ends it.
    async fn give_up<C: Router>(
        &self,
        client: &C,
        reason: Why,
    ) -> Result<Option<Summarized>, SummaryError> {
        if supersede(
            self.db,
            self.session,
            self.stage,
            reason,
            reason.gate(self.newest, self.by_person),
            Ending::Follow(self.run_id),
        ) {
            return Ok(None);
        }
        self.stopped(client).await;
        Err(run::stopped_before_summary_send(None, None))
    }
}

/// One of a fixed set of labels for why a store write failed.
fn store_error_class(error: &rusqlite::Error) -> &'static str {
    use rusqlite::ErrorCode;
    match error.sqlite_error_code() {
        Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked) => "busy",
        Some(ErrorCode::ConstraintViolation) => "constraint",
        Some(ErrorCode::DiskFull) => "disk_full",
        Some(ErrorCode::ReadOnly) => "read_only",
        Some(_) => "sqlite",
        None => "other",
    }
}

/// One log line for how following a first turn ended: `validated` (the
/// answer went to the session's publication, which logs when it is
/// stored), `given_up` (superseded, possibly with a gate) or `kept`
/// (the outcome is still unknown; a later module process may read it).
/// `reason` is one of the fixed labels the callers pass.
fn ended(session: &SessionRef, stage: &str, outcome: &'static str, reason: &'static str) {
    tracing::info!(target: "mc_module::summary::follow",
        session = %session.session,
        %stage,
        %outcome,
        %reason,
        "ck-mc: historian: followed a first turn sent before a restart"
    );
}

/// What a refusal says about a child or run the runner no longer knows.
fn unknown(error: &ClientError) -> Option<Why> {
    match error.code.as_deref()? {
        "unknown_session" => Some(Why::ChildUnknown),
        "unknown_run" => Some(Why::RunUnknown),
        crate::client::OUTCOME_UNKNOWN => Some(Why::Unread),
        _ => None,
    }
}

enum StateRead {
    GiveUp(Why),
    PlacementChanged,
    Payer(&'static str),
}

/// The model and routing decision the record names, as the second turn
/// reuses them.
fn recorded_model(model: &Value, shape: &Shape) -> Option<(ModelRef, String)> {
    let mut chosen = ModelRef::new(model["provider"].as_str()?, model["model"].as_str()?);
    chosen.variant = model["variant"].as_str().map(str::to_owned);
    chosen.service_tier.clone_from(&shape.service_tier);
    Some((chosen, model["decision"].as_str()?.to_owned()))
}

/// The id a summary run's usage is reported under: the one the process that
/// sent it would have used for the child that answered, the first of its
/// routing decision.
fn usage_id(child: &str) -> String {
    format!("{}:turn1", run::summary_run_id(child))
}

/// Which attempt of its routing decision `child` was: 0 for the first, `n`
/// for the child of the `n`th retry.
fn retry_of(child: &str) -> usize {
    child
        .strip_prefix(run::summary_run_id(child))
        .and_then(|rest| rest.strip_prefix(":retry"))
        .and_then(|retry| retry.parse().ok())
        .unwrap_or(0)
}

fn payer_retry(child: &str) -> bool {
    run::summary_run_id(child).ends_with(":payer")
}

/// The run's state, read first: a child or run the runner no longer knows,
/// or a state that cannot be read, gives the run up at once instead of
/// polling it until the deadline.
async fn run_state<C: RunnerClient>(
    client: &C,
    child: &Child,
    run_id: &str,
    deadline: tokio::time::Instant,
) -> Result<String, StateRead> {
    let status = tokio::time::timeout_at(
        deadline,
        client.child_status(child, RunStatusRequest::new().with_run_id(run_id)),
    )
    .await;
    match status {
        Ok(Ok(status)) if placement::in_status(&status) => Err(StateRead::PlacementChanged),
        Ok(Ok(status)) if status.state == "unknown" => Err(StateRead::GiveUp(Why::RunUnknown)),
        Ok(Ok(status)) => Ok(status.state.to_string()),
        Ok(Err(error)) if super::payer::refusal(error.code.as_deref()).is_some() => {
            Ok(error.code.expect("payer refusal"))
        }
        Ok(Err(error)) => match unknown(&error) {
            Some(reason) => Err(StateRead::GiveUp(reason)),
            // A runner that serves no status still answers the result read.
            None => match tokio::time::timeout_at(
                deadline,
                client.child_result(child, RunResultRequest::new(run_id)),
            )
            .await
            {
                Ok(Ok(result)) if placement::in_result(&result) => Err(StateRead::PlacementChanged),
                Ok(Ok(result)) if result.state == "unknown" => {
                    Err(StateRead::GiveUp(Why::RunUnknown))
                }
                Ok(Ok(result)) => Ok(result.state.to_string()),
                Ok(Err(error)) => match super::payer::refusal(error.code.as_deref()) {
                    Some(code) => Err(StateRead::Payer(code)),
                    None => Err(StateRead::GiveUp(unknown(&error).unwrap_or(Why::Unread))),
                },
                Err(_) => Err(StateRead::GiveUp(Why::Unread)),
            },
        },
        Err(_) => Err(StateRead::GiveUp(Why::Unread)),
    }
}

/// The chunk the record names, rebuilt from `entries` by the code a send
/// uses, when it is the same chunk asked the same question.
struct Rebuilt {
    entries: Vec<Entry>,
    chunk: chunk::Chunk,
    input: String,
}

/// The rebuild is synchronous: it reads the store and nothing else, so a
/// stop never waits on it.
fn rebuild(
    db: &ContextDb,
    entries: Vec<Entry>,
    follow: &Follow,
    job: &Request,
    recorded: run::Recorded<'_>,
    prompts: &Arc<SummaryPrompts>,
) -> Result<Rebuilt, Why> {
    let Follow { record, shape, .. } = follow;
    let (start, end) = record.send.chunk;
    let built = match run::rebuild_turn_one(db, job, &entries, recorded, prompts) {
        Ok(Some(built)) => built,
        Ok(None) => return Err(Why::ChunkChanged),
        Err(_) => return Err(Why::PromptsUnavailable),
    };
    if built.chunk.validation.start_index != start
        || built.chunk.validation.end_index != end
        || turn_one::source_digest(&entries, start, end) != shape.source_digest
    {
        return Err(Why::ChunkChanged);
    }
    // A new build, a changed setting or a changed store would send another
    // question; the answer to the old one is not used.
    if record.send_digest.as_deref() != Some(built.identity.as_str()) {
        return Err(Why::PromptsChanged);
    }
    Ok(Rebuilt {
        entries,
        chunk: built.chunk,
        input: built.input,
    })
}

/// Report the run's outcome to routing as the process that sent it does. A
/// refusal is logged once and changes nothing else; a duplicate is no
/// refusal.
async fn report<C: Router>(
    client: &C,
    session: &SessionRef,
    stage: &str,
    decision_id: &str,
    deadline: tokio::time::Instant,
    outcome: Outcome,
    usage: &[(String, StepUsage)],
) {
    for refusal in run::settle_route_answered(client, decision_id, deadline, outcome, usage).await {
        let refusal = match refusal.code.as_str() {
            "report_conflict" => "report_conflict",
            "unknown_decision" => "unknown_decision",
            _ => "other",
        };
        tracing::info!(target: "mc_module::summary::follow",
            session = %session.session,
            %stage,
            %refusal,
            "ck-mc: historian: routing refused a followed first turn's report"
        );
    }
}

/// Follow the run `follow` names and publish its answer as an ordinary run
/// would, when it has one this build can use. Sends nothing. Every other
/// end gives the run up: the record is superseded, nothing is reported to
/// routing, and `Ok(None)` leaves the session as the restart left it, so its
/// next ordinary pass decides what to send. A stop is a stop, as for an
/// ordinary run. Every give-up asks for one in the same step as its write,
/// under the lock that admits stops ([`supersede`]), and a stop admitted
/// after that step finds the follow ended. One admitted before the run is
/// read ends the follow as a stop before a send; one admitted while the
/// run's state and messages are read is met by the result wait, as those
/// reads meet it; one admitted after the result is read ends it as a stop in
/// the result wait.
pub(super) async fn run<C: RunnerClient + Router>(
    client: &C,
    db: Option<&ContextDb>,
    job: &Request,
    follow: &Follow,
    telemetry: Option<&super::telemetry::Record>,
) -> Result<Option<Summarized>, SummaryError> {
    let Some(db) = db else {
        return Ok(None);
    };
    let Follow {
        record,
        shape,
        sent,
        ..
    } = follow;
    let session = &job.session;
    let stage = record.send.stage_key.as_str();
    let deadline = tokio::time::Instant::now() + run::RUN_TIMEOUT;
    let child = Child {
        session: SessionRef::new(session.runner.clone(), &shape.child_harness, &record.child),
        project_root: job.project_root.clone(),
        payer: shape.payer.clone(),
    };
    let current = db
        .with_connection(|conn| -> rusqlite::Result<_> {
            if crate::attribution::child_may_publish(conn, &child.session, false)? {
                return Ok(true);
            }
            let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            mc_db::side_chats::requeue(&tx, &child.session, crate::memory_writes::now_ms())?;
            turn_one::supersede(&tx, stage)?;
            tx.commit()?;
            Ok(false)
        })
        .map_err(|error| {
            SummaryError::Failed(format!("checking the saved summary's input: {error}"))
        })?;
    if !current {
        return Err(SummaryError::InputDeleted);
    }
    let send_id = record.send_id.clone().unwrap_or_else(|| {
        if sent.tools_removed {
            format!("{}:not-delivered:1", record.child)
        } else {
            record.child.clone()
        }
    });
    let ids = super::payer::SendIds::new(
        &child,
        &send_id,
        (!record.run_id.is_empty()).then_some(record.run_id.as_str()),
    );
    let save_payer = |mut exit| async move {
        match &mut exit {
            super::payer::Exit::Unreachable { by_person, .. } => *by_person = follow.person,
            super::payer::Exit::Held {
                code: super::payer::OWNER_CHANGED,
                retry_now,
                ..
            } => {
                *retry_now = !payer_retry(&record.child);
            }
            _ => {}
        }
        save_payer_exit(Some(db), Some(stage), session, &exit, record.newest_at_send).await;
        Err(SummaryError::Payer(exit))
    };
    let mut recovered = None;
    let mut reading = None;
    let by_person = record.wrapup || follow.person;
    if follow.resting {
        let Ok(started) = Reading::start() else {
            relist(db, chat_of(session), stage.to_owned());
            return Err(stopped_before_read(session, stage));
        };
        reading = started;
        tracing::info!(target: "mc_module::summary::follow", session = %session.session,
            run_id = %record.run_id, "ck-mc: historian: waking a summary waiting for its payer");
        let answer = tokio::select! {
            biased;
            () = Reading::requested(reading.as_ref()) => {
                relist(db, chat_of(session), stage.to_owned());
                return Err(stopped_before_read(session, stage));
            }
            result = async {
                if let Some((reading, run_id)) = reading.as_ref().zip(ids.run.as_deref()) {
                    reading.named(run_id);
                }
                super::payer::wake(client, &child, ids.clone(), None).await
            } => result,
        };
        match answer {
            result @ super::payer::Read::Finished(_) => recovered = Some(result),
            super::payer::Read::Exit(exit) => return save_payer(exit).await,
        }
    }
    // Before the run is read, a stop the give-up sees ends the follow as a
    // stop before an ordinary run's send.
    let give_up = |reason: Why| {
        if follow.resting {
            relist(db, chat_of(session), stage.to_owned());
            return Ok(None);
        }
        if supersede(
            db,
            session,
            stage,
            reason,
            reason.gate(record.newest_at_send, by_person),
            Ending::Follow(&record.run_id),
        ) {
            Ok(None)
        } else {
            Err(stopped_before_read(session, stage))
        }
    };
    let ids_ref = &ids;
    let early_unusable = |reason| async move {
        if follow.resting {
            save_payer(super::payer::Exit::Unreachable {
                changed: false,
                by_person: false,
                ids: ids_ref.clone(),
            })
            .await
        } else {
            give_up(reason)
        }
    };
    if !follow.publication_admitted {
        return early_unusable(Why::PublicationAuthorityChanged).await;
    }
    let Some((model, decision_id)) = recorded_model(&record.model, shape) else {
        return early_unusable(Why::RecordIncomplete).await;
    };
    let summary_only = follow.summary_only();
    if !summary_only && job.memory_enabled != shape.memory_enabled {
        // The reply was asked for facts, or for none, under the other
        // setting; the next pass asks again under this one.
        return early_unusable(Why::MemoryChanged).await;
    }
    let prompts = if summary_only {
        SummaryPrompts::for_recorded_summary(
            job.memory_context.as_ref(),
            record.memory_pack.as_deref(),
            shape.memory_pack_digest.as_deref().unwrap_or_default(),
        )
    } else {
        SummaryPrompts::for_context(job.memory_context.as_ref())
    };
    let Ok(prompts) = prompts else {
        return early_unusable(Why::PromptsUnavailable).await;
    };
    // The reply is checked with the options it was asked under, and the
    // send is rebuilt from the same messages it was built from.
    let mut asked_job = job.clone();
    if summary_only {
        // A newly available memory owner does not inherit the old send's
        // facts or attribution. It only gets the chat's original summaries.
        asked_job.memory_enabled = false;
    }
    asked_job.emergency = shape.emergency;
    asked_job.force_keep_last_compartment = shape.force_keep_last_compartment;
    asked_job.auto_promote = shape.auto_promote;
    asked_job.until = shape.until;
    let window = fit::Window {
        counter: crate::count::Counter::for_model(Some(&shape.route_key)),
        context_window: shape.context_window,
    };
    let recorded = run::Recorded {
        child: &child,
        model: &model,
        decision_id: &decision_id,
        route_key: &shape.route_key,
        output_tokens: shape.output_tokens,
        window,
        sent,
    };
    let run_id = record.run_id.clone();
    // A stop is watched from before the first read of the runner, and ends
    // the follow as it ends an ordinary run: a stop before the run is read
    // is a stop before its send, and a stop while it is read is handled by
    // the same wait.
    if !follow.resting {
        let Ok(started) = Reading::start() else {
            return Err(stopped_before_read(session, stage));
        };
        reading = started;
        if let Some(reading) = &reading {
            reading.named(&run_id);
        }
    }
    if let Some(telemetry) = telemetry {
        telemetry.followed();
    }
    // While the run's state and messages are read, a stop admitted before a
    // give-up is written is met as these reads meet a stop: the give-up is
    // not written, and the result wait below ends the run as a stop.
    let given_up = |reason: Why| {
        if follow.resting {
            relist(db, chat_of(session), stage.to_owned());
            true
        } else {
            supersede(
                db,
                session,
                stage,
                reason,
                reason.gate(record.newest_at_send, by_person),
                Ending::Follow(&run_id),
            )
        }
    };
    let state = if recovered.is_some() {
        Some(Ok("completed".into()))
    } else {
        tokio::select! {
            biased;
            () = Reading::requested(reading.as_ref()) => None,
            state = run_state(client, &child, &run_id, deadline) => Some(state),
        }
    };
    let state = match state {
        Some(Ok(state)) => Some(state),
        Some(Err(StateRead::PlacementChanged)) => {
            // The followed run ended on a changed spending approval: leave the
            // session the hold it would get had it seen the refusal itself,
            // instead of giving up to an immediate new run on the same pass.
            if supersede(
                db,
                session,
                stage,
                Why::PlacementChanged,
                None,
                Ending::Follow(&record.run_id),
            ) {
                return Err(placement::summary_error(SendKind::TurnOne));
            }
            return Err(stopped_before_read(session, stage));
        }
        Some(Err(StateRead::Payer(reason))) => {
            if reason == super::payer::PENDING {
                Some("pending".into())
            } else {
                match super::payer::unscoped(client, &child, ids.clone(), reason).await {
                    result @ super::payer::Read::Finished(_) => recovered = Some(result),
                    super::payer::Read::Exit(exit) => return save_payer(exit).await,
                }
                Some("completed".into())
            }
        }
        Some(Err(StateRead::GiveUp(reason))) => {
            if given_up(reason) {
                client.child_done(&child).await;
                return Ok(None);
            }
            None
        }
        None => None,
    };
    if recovered.is_none() {
        if let Some(code) =
            super::payer::refusal(state.as_deref()).filter(|code| *code != super::payer::PENDING)
        {
            match super::payer::wake(client, &child, ids.clone(), Some(code)).await {
                result @ super::payer::Read::Finished(_) => recovered = Some(result),
                super::payer::Read::Exit(exit) => return save_payer(exit).await,
            }
        }
    }
    tracing::info!(target: "mc_module::summary::follow",
        session = %session.session,
        %stage,
        age_ms = %(run::now_ms() - record.started_at).max(0),
        run_state = %state.as_deref().unwrap_or("unread"),
        "ck-mc: historian: following a first turn sent before a restart"
    );
    // The messages the send was built from, read again in full from the
    // runner's transcript (the record keeps no chat text), and the send
    // built from them again: the same lines, cut the same way, are what the
    // reply is checked against. After a stop they are read once the run's
    // end is known.
    let mut rebuilt = None;
    if state.is_some() {
        let read = tokio::select! {
            biased;
            () = Reading::requested(reading.as_ref()) => None,
            read = tokio::time::timeout_at(deadline, run::read_range(client, &asked_job)) => Some(read),
        };
        let unusable = match read {
            Some(Ok(Ok(entries))) => {
                match rebuild(db, entries, follow, &asked_job, recorded, &prompts) {
                    Ok(chunk) => {
                        rebuilt = Some(chunk);
                        None
                    }
                    Err(reason) => Some(reason),
                }
            }
            Some(_) => Some(Why::Unread),
            None => None,
        };
        if let Some(reason) = unusable {
            if recovered.is_some() {
                return save_payer(super::payer::Exit::Unreachable {
                    changed: false,
                    by_person: false,
                    ids,
                })
                .await;
            }
            if given_up(reason) {
                client.child_done(&child).await;
                return Ok(None);
            }
        }
    }
    if let (Some(telemetry), Some(rebuilt)) = (telemetry, &rebuilt) {
        telemetry.chunk(
            rebuilt.chunk.validation.start_index,
            rebuilt.chunk.validation.end_index,
            rebuilt.chunk.messages,
            &rebuilt.input,
        );
    }
    let mut spent = None;
    let mut observed = ObservedSend::default();
    observed.accepted = true;
    observed.run_id = Some(run_id.clone());
    observed.sent_at = Some(record.started_at);
    let payer_recovered = recovered.is_some();
    let result = if let Some(recovered) = recovered {
        run::payer_reply(recovered, &mut spent)
    } else {
        run::follow_named_run(
            client,
            &child,
            run_id,
            RunWait {
                deadline,
                send: SendKind::TurnOne,
                send_id: &send_id,
                reading: reading.as_ref(),
                recorded_state: state.as_deref(),
            },
            &mut spent,
            Some(&mut observed),
        )
        .await
    };
    let usage: Vec<(String, StepUsage)> = spent
        .map(|spent| vec![(usage_id(&record.child), spent)])
        .unwrap_or_default();
    if let Some(telemetry) = telemetry {
        telemetry.observed(
            super::telemetry::Pass::One,
            &model,
            observed,
            !usage.is_empty(),
            result.as_ref().err().map(CallError::telemetry_class),
        );
    }
    // Once the result is read, a stop admitted before a give-up is written
    // ends the follow as a stop in the result wait does.
    let after = AfterResult {
        db,
        session,
        stage,
        decision_id: &decision_id,
        deadline,
        usage: &usage,
        run_id: &record.run_id,
        newest: record.newest_at_send,
        by_person,
    };
    let reply = match result.and_then(|ended| ended.completed().map_err(CallError::from)) {
        Ok(reply) => reply,
        Err(CallError::Summary(SummaryError::Payer(exit))) => return save_payer(exit).await,
        Err(CallError::Summary(error)) if error.hold().is_some() => {
            if supersede(
                db,
                session,
                stage,
                Why::Hold(error.hold().map_or("hold", Hold::code)),
                None,
                Ending::Follow(&record.run_id),
            ) {
                let outcome = if matches!(error.bookkeeping(), SummaryError::NeverRan(_)) {
                    Outcome::Cancelled
                } else {
                    Outcome::Failed
                };
                report(
                    client,
                    session,
                    stage,
                    &decision_id,
                    deadline,
                    outcome,
                    &usage,
                )
                .await;
                return Err(error);
            }
            after.stopped(client).await;
            return Err(error.interrupted_by_stop());
        }
        Err(CallError::Summary(error)) if placement::is_summary_error(&error) => {
            if supersede(
                db,
                session,
                stage,
                Why::PlacementChanged,
                None,
                Ending::Follow(&record.run_id),
            ) {
                // Nothing is reported to routing: the placement refusal says
                // nothing against this route, and no retry starts here.
                return Err(error);
            }
            after.stopped(client).await;
            return Err(error.interrupted_by_stop());
        }
        Err(CallError::Summary(SummaryError::OutcomeUnknown(_))) => {
            client.child_done(&child).await;
            return after.give_up(client, Why::Unread).await;
        }
        Err(CallError::Summary(error)) if error.own_app_cancelled() => {
            after.stopped(client).await;
            client.child_done(&child).await;
            return Err(error.interrupted_by_stop());
        }
        Err(CallError::Summary(
            error @ (SummaryError::NeverRan(_)
            | SummaryError::AccountWait(_)
            | SummaryError::PaidThenWait { .. }),
        )) if client.own_app_harness().is_some() => {
            let result = after.give_up(client, Why::RunNotCompleted).await;
            client.child_done(&child).await;
            return result.and(Err(error));
        }
        Err(error) => {
            client.child_done(&child).await;
            return match stopped(error) {
                Some(error) => {
                    after.stopped(client).await;
                    Err(error)
                }
                // Errors, refusals, waits and runs still going at the
                // deadline are the ordinary path's to meet again.
                None => after.give_up(client, Why::RunNotCompleted).await,
            };
        }
    };
    let child_ref = &child;
    let send_ref = &send_id;
    let give_up_reply = |reason| async move {
        if follow.resting || payer_recovered {
            save_payer(super::payer::Exit::Unreachable {
                changed: false,
                by_person: false,
                ids: super::payer::SendIds::new(child_ref, send_ref, Some(&record.run_id)),
            })
            .await
        } else {
            client.child_done(child_ref).await;
            after.give_up(client, reason).await
        }
    };
    if reply.length_capped {
        return give_up_reply(Why::ReplyCutOff).await;
    }
    if reply.text.trim().is_empty() {
        return give_up_reply(Why::ReplyEmpty).await;
    }
    let rebuilt = match rebuilt {
        Some(rebuilt) => rebuilt,
        // Stopped before the messages were read, and the run had ended.
        None => {
            match tokio::time::timeout_at(deadline, run::read_range(client, &asked_job)).await {
                Ok(Ok(entries)) => {
                    match rebuild(db, entries, follow, &asked_job, recorded, &prompts) {
                        Ok(rebuilt) => rebuilt,
                        Err(reason) => return give_up_reply(reason).await,
                    }
                }
                _ => return give_up_reply(Why::Unread).await,
            }
        }
    };
    let asked = Asked {
        // The continuation may create fresh check children. It remembers the
        // first turn's payer, not the current Setup's.
        child: Child {
            payer: shape.payer.clone(),
            ..child.clone()
        },
        model: model.clone(),
        decision_id: decision_id.clone(),
        output_tokens: shape.output_tokens,
        window,
        system_tokens: shape.system_tokens,
        prompt_tokens: shape.prompt_tokens,
        prompts: &prompts,
        keep_child: job.keep_subagents,
    };
    let current_scope = job.first_turn_scope();
    let publication_scope = if summary_only {
        Some(crate::memory_levels::SUMMARY_ONLY_STAGE_KEY)
    } else if current_scope != crate::memory_levels::SUMMARY_ONLY_STAGE_KEY {
        Some(current_scope.as_ref())
    } else {
        None
    };
    let Ok(summarized) = run::use_reply(
        &asked_job,
        &rebuilt.entries,
        &rebuilt.chunk,
        &rebuilt.input,
        &reply.text,
        asked,
        Some(record.send.clone()),
        publication_scope,
        telemetry,
    ) else {
        return give_up_reply(Why::ReplyInvalid).await;
    };
    // The report the process that sent the run would have sent for it.
    report(
        client,
        session,
        stage,
        &decision_id,
        deadline,
        Outcome::Completed,
        &usage,
    )
    .await;
    validated()
        .lock()
        .expect("validated follows")
        .insert((db.path.clone(), stage.to_owned()));
    ended(session, stage, "validated", "answered");
    if follow.resting {
        clear_payer_gate(db, session);
    }
    Ok(Some(summarized))
}

#[cfg(test)]
#[path = "follow_own_app_tests.rs"]
mod own_app_tests;

/// The error a followed run that a stop of its chat ended returns, as an
/// ordinary run's: `None` when the stop did not end it.
fn stopped(error: CallError) -> Option<SummaryError> {
    let CallError::Summary(error) = error else {
        return None;
    };
    let (cause, by_stop) = error.split_stop();
    by_stop.then(|| {
        match cause {
            SummaryError::Uncertain(error) => SummaryError::Failed(error),
            cause => cause,
        }
        .interrupted_by_stop()
    })
}

#[cfg(any(test, feature = "test-support"))]
#[path = "follow_tests.rs"]
pub mod tests;
