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
//! Whenever the answer cannot be read or used, the record is superseded and
//! the session's next pass sends the chunk again, as it did before runs were
//! followed. A record still in `sending` (the process stopped before the
//! runner named the run) is never followed.
//!
//! The answer is used only for the question this build would ask now. The
//! send record keeps the identity of what was sent ([`run::send_identity`]:
//! the system prompt, the complete fitted prompt, the parameters that shape
//! the answer and the validation options). The follow builds the same send
//! from the store as it is now, with the code a send uses, and gives the
//! record up when the identities differ: a new build's texts, a changed
//! setting, or an earlier summary changed since all do that.
//!
//! The follow builds that send from the store and the record alone; it asks
//! the runner nothing to build it, so a stop never waits on the rebuild.
//! What the send took from the runner or from the send path, and the store
//! cannot give back, is recorded with the run's id ([`turn_one::Sent`]): the
//! temperature it was sent with, or that it carried none, and whether it
//! was the resend after a proven non-delivery, which leaves the tool list
//! out. The follow uses the recorded values. So a runner that declares a
//! temperature capability differently in the later process, or whose
//! capability cannot be read then, does not give the record up: the answer
//! was produced by the recorded send, and the temperature it was sampled
//! with does not make it the answer to another question.
//!
//! A retry's run (a child named `…:retryN`) is never followed. The sending
//! process reports all runs of a routing decision together when it ends,
//! and the record names only the newest, so a follower could not report
//! the earlier ones as the sender would have. After a restart during a
//! retry, that decision's usage is not reported to routing, as for any run
//! a restart interrupted before runs were followed.
//!
//! A followed run's outcome is reported to routing exactly as the process
//! that sent it reports it: the same decision, the same usage run id, the
//! same outcome and the same token counts. Routing counts a report once per
//! decision and run id, so a run the earlier process already reported is
//! answered as a duplicate and counted once.
//!
//! One serving module process per store is assumed: the claim that keeps two
//! follows of one record apart ([`Working`]) and the list read at start are
//! held in the process. The daemon starts one module process, and the
//! command-line tools never set a session up. Were two serving processes to
//! share a store, the publication guard ([`turn_one::commit`]) would still
//! let one of them publish, and routing would still count each run once.

use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

use cortexkit_role_compaction::read::{Entry, SessionRef, StepUsage};
use cortexkit_role_compaction::setup::ModelRef;
use cortexkit_role_llm_runner::run::{RunResultRequest, RunStatusRequest};
use cortexkit_role_routing::report::Outcome;
use serde_json::Value;

use super::account_wait::{AccountWait, SendKind};
use super::prompts::SummaryPrompts;
use super::run::{
    self, Asked, CallError, Failure, ObservedSend, Request, RunWait, Summarized, SummaryError,
};
use super::two_pass::turn_one::{self, Dispatched, Sent, Shape};
use super::two_pass::turn_two::{self, Working};
use super::{chunk, fit};
use crate::client::{Child, ClientError, RunnerClient};
use crate::context_db::ContextDb;
use crate::routing::Router;
use crate::stop_session::Reading;

/// A chat whose first turn a process may follow: its session, harness and
/// carrier, as its send records name them.
type Chat = (String, String, String);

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
/// process starts and before it sets any session up. A record written later
/// is this process's own and is never followed by it, so the list only
/// shrinks: a chat leaves it the first time its Setup looks it up, and this
/// process follows its record at most once. A record whose outcome stays
/// unknown is left for the next process.
pub(crate) fn read_at_start(db: &ContextDb) {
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
        Err(error) => tracing::warn!(
            %error,
            "ck-mc: historian: reading first turns sent before a restart failed"
        ),
    }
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

/// Send records whose followed answer went to the session's publication,
/// so the commit can say it published a followed run ([`committed`]).
fn validated() -> &'static Mutex<BTreeSet<(PathBuf, String)>> {
    static VALIDATED: OnceLock<Mutex<BTreeSet<(PathBuf, String)>>> = OnceLock::new();
    VALIDATED.get_or_init(Mutex::default)
}

/// The publication of `stage` committed in `db`: when its answer was
/// followed after a restart, say so here, where it is stored.
pub(crate) fn committed(db: &ContextDb, session: &str, stage: &str) {
    if validated()
        .lock()
        .expect("validated follows")
        .remove(&(db.path.clone(), stage.to_owned()))
    {
        tracing::info!(
            %session,
            %stage,
            "ck-mc: historian: published a first turn followed after a restart"
        );
    }
}

/// A first turn an earlier module process sent for this session, which this
/// process's run follows.
#[derive(Clone, Debug)]
pub(crate) struct Follow {
    record: Dispatched,
    shape: Shape,
    sent: Sent,
    /// Held while a run of this process follows the record, so no other run
    /// of it follows the same one.
    _claim: Arc<Working>,
}

impl Follow {
    /// The first and last ordinal of the chunk the record names.
    pub(crate) fn chunk(&self) -> (u64, u64) {
        self.record.send.chunk
    }

    /// The validation options the reply was asked under.
    pub(crate) fn emergency(&self) -> bool {
        self.shape.emergency
    }

    pub(crate) fn force_keep_last_compartment(&self) -> bool {
        self.shape.force_keep_last_compartment
    }

    /// The run was a "Summarize history" attempt, and whether its retry
    /// timer firing charged a try.
    pub(crate) fn wrapup(&self) -> bool {
        self.shape.wrapup
    }

    pub(crate) fn charged_retry(&self) -> bool {
        self.shape.charged_retry
    }
}

/// The session's first turn that an earlier module process sent and never
/// read, when this process may follow it: the chat had one when this
/// process started ([`read_at_start`]), the record is still open, its
/// memory pack is the session's (`pack`), and its chunk starts where the
/// session's summaries end (`from`) and after the session's cut. A record of
/// another pack is left as it is; the session's next ordinary pass
/// supersedes it. A record past the bounds second turns are recovered within
/// (three visits, a day), or one this process can no longer use, is given up
/// here. A visit is counted for the record that is followed.
pub(crate) fn inherited(
    db: &ContextDb,
    session: &SessionRef,
    from: u64,
    cut: Option<u64>,
    pack: Option<&str>,
) -> Option<Follow> {
    let chat = chat_of(session);
    let stage = take_listed(db, &chat)?;
    let record = match db.with_connection(|conn| turn_one::inherited(conn, &stage)) {
        Ok(Some(record)) => record,
        // Published, superseded or sent again since: nothing to follow.
        Ok(None) => return None,
        Err(error) => {
            tracing::warn!(
                session = %session.session,
                %error,
                "ck-mc: historian: reading first turns sent before a restart failed"
            );
            relist(db, chat, stage);
            return None;
        }
    };
    if record.memory_pack.as_deref() != pack {
        return None;
    }
    let claim = Working::claim(db, &record.send.stage_key)?;
    let give_up = |reason: &'static str| {
        supersede(db, session, &record.send.stage_key, reason);
        None
    };
    // The sending process reports every run of a routing decision together
    // at its end, and the record names only the newest one. A retry's
    // earlier runs cannot be reported as the sender would have, so a retry
    // is never followed: its usage goes unreported, as for any run a
    // restart interrupts, and the next pass sends again.
    if retry_of(&record.child) > 0 {
        return give_up("retry_run");
    }
    if record.visits >= turn_two::UNKNOWN_MAX_VISITS {
        return give_up("too_many_visits");
    }
    if run::now_ms() - record.started_at >= turn_two::UNREACHABLE_MAX_AGE_MS {
        return give_up("too_old");
    }
    // A record that does not say what was sent, or what the send carried
    // that the store cannot give back, cannot be compared with this build's
    // send.
    let (Some(shape), Some(sent), Some(_)) = (
        record.shape.clone(),
        record.sent.clone(),
        record.send_digest.as_ref(),
    ) else {
        return give_up("record_incomplete");
    };
    if record.send.chunk.0 != from || cut.is_some_and(|cut| cut >= from) {
        return give_up("chunk_moved");
    }
    db.with_connection(|conn| turn_two::count_visit(conn, &record.send.stage_key))
        .inspect_err(|error| {
            tracing::warn!(
                session = %session.session,
                %error,
                "ck-mc: historian: counting a visit of a first turn failed"
            );
        })
        .ok()?;
    Some(Follow {
        record,
        shape,
        sent,
        _claim: Arc::new(claim),
    })
}

/// Give the record up, so the next pass sends its chunk again. A record
/// whose update failed stays open: the next pass supersedes it when it
/// sends, and a later process may follow it again.
fn supersede(db: &ContextDb, session: &SessionRef, stage: &str, reason: &'static str) {
    match db.with_connection(|conn| turn_one::supersede(conn, stage)) {
        Ok(_) => ended(session, stage, "given_up", reason),
        Err(error) => tracing::warn!(
            session = %session.session,
            %stage,
            %reason,
            error_class = %store_error_class(&error),
            "ck-mc: historian: a followed first turn's send record could not be updated"
        ),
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
/// stored), `given_up` (superseded; the next pass sends again) or `kept`
/// (the outcome is still unknown; a later module process may read it).
/// `reason` is one of the fixed labels the callers pass.
fn ended(session: &SessionRef, stage: &str, outcome: &'static str, reason: &'static str) {
    tracing::info!(
        session = %session.session,
        %stage,
        %outcome,
        %reason,
        "ck-mc: historian: followed a first turn sent before a restart"
    );
}

/// What a refusal says about a child or run the runner no longer knows.
fn unknown(error: &ClientError) -> Option<&'static str> {
    match error.code.as_deref()? {
        "unknown_session" => Some("child_unknown"),
        "unknown_run" => Some("run_unknown"),
        _ => None,
    }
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

/// How a followed run ended, for routing: the outcome the process that sent
/// it reports for the same end ([`Failure::routing_outcome`]).
fn routing_end(failure: &Failure, has_usage: bool) -> Outcome {
    failure.routing_outcome(has_usage)
}

/// Why a follow ends before it reads the run's answer.
enum Before {
    GiveUp(&'static str),
    Kept(&'static str),
}

/// The run's state, read first: a child or run the runner no longer knows is
/// given up at once instead of polled until the deadline.
async fn run_state<C: RunnerClient>(
    client: &C,
    child: &Child,
    run_id: &str,
    deadline: tokio::time::Instant,
) -> Result<String, Before> {
    let status = tokio::time::timeout_at(
        deadline,
        client.child_status(child, RunStatusRequest::new().with_run_id(run_id)),
    )
    .await;
    match status {
        Ok(Ok(status)) if status.state == "unknown" => Err(Before::GiveUp("run_unknown")),
        Ok(Ok(status)) => Ok(status.state.to_string()),
        Ok(Err(error)) => match unknown(&error) {
            Some(reason) => Err(Before::GiveUp(reason)),
            // A runner that serves no status still answers the result read.
            None => match tokio::time::timeout_at(
                deadline,
                client.child_result(child, RunResultRequest::new(run_id)),
            )
            .await
            {
                Ok(Ok(result)) => Ok(result.state.to_string()),
                Ok(Err(error)) => {
                    Err(unknown(&error).map_or(Before::Kept("unread"), Before::GiveUp))
                }
                Err(_) => Err(Before::Kept("unread")),
            },
        },
        Err(_) => Err(Before::Kept("unread")),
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
) -> Result<Rebuilt, &'static str> {
    let Follow { record, shape, .. } = follow;
    let (start, end) = record.send.chunk;
    let built = match run::rebuild_turn_one(db, job, &entries, recorded, prompts) {
        Ok(Some(built)) => built,
        Ok(None) => return Err("chunk_changed"),
        Err(_) => return Err("prompts_unavailable"),
    };
    if built.chunk.validation.start_index != start
        || built.chunk.validation.end_index != end
        || turn_one::source_digest(&entries, start, end) != shape.source_digest
    {
        return Err("chunk_changed");
    }
    // A new build, a changed setting or a changed store would send another
    // question; the answer to the old one is not used.
    if record.send_digest.as_deref() != Some(built.identity.as_str()) {
        return Err("prompts_changed");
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
        tracing::info!(
            session = %session.session,
            %stage,
            %refusal,
            "ck-mc: historian: routing refused a followed first turn's report"
        );
    }
}

/// Follow the run `follow` names and use its answer as an ordinary run
/// would. Sends nothing. `Ok(None)` when there is nothing to publish; the
/// session then runs its next pass as usual. A run that ended failed is the
/// failure it was, and a stop is a stop, as for an ordinary run.
pub(super) async fn run<C: RunnerClient + Router>(
    client: &C,
    db: Option<&ContextDb>,
    job: &Request,
    follow: &Follow,
    telemetry: Option<&super::telemetry::Record>,
    accounting: &mut run::RunAccounting,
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
    let give_up = |reason| {
        supersede(db, session, stage, reason);
        Ok(None)
    };
    let kept = |reason| {
        ended(session, stage, "kept", reason);
        Ok(None)
    };
    let Some((model, decision_id)) = recorded_model(&record.model, shape) else {
        return give_up("record_incomplete");
    };
    if job.memory_enabled != shape.memory_enabled {
        // The reply was asked for facts, or for none, under the other
        // setting; the next pass asks again under this one.
        return give_up("memory_changed");
    }
    let Ok(prompts) = SummaryPrompts::for_context(job.memory_context.as_ref()) else {
        return give_up("prompts_unavailable");
    };
    // The reply is checked with the options it was asked under, and the
    // send is rebuilt from the same messages it was built from.
    let mut asked_job = job.clone();
    asked_job.emergency = shape.emergency;
    asked_job.force_keep_last_compartment = shape.force_keep_last_compartment;
    asked_job.auto_promote = shape.auto_promote;
    asked_job.until = shape.until;
    let child = Child {
        session: SessionRef::new(
            session.runner.clone(),
            shape.child_harness.clone(),
            record.child.clone(),
        ),
        project_root: job.project_root.clone(),
    };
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
    let Ok(reading) = Reading::start() else {
        ended(session, stage, "kept", "stopped");
        return Err(run::stopped_before_summary_send(None, None));
    };
    if let Some(reading) = &reading {
        reading.named(&run_id);
    }
    if let Some(telemetry) = telemetry {
        telemetry.followed();
    }
    let state = tokio::select! {
        biased;
        () = Reading::requested(reading.as_ref()) => None,
        state = run_state(client, &child, &run_id, deadline) => Some(state),
    };
    let state = match state {
        Some(Ok(state)) => Some(state),
        Some(Err(Before::GiveUp(reason))) => return give_up(reason),
        Some(Err(Before::Kept(reason))) => return kept(reason),
        None => None,
    };
    tracing::info!(
        session = %session.session,
        %stage,
        age_ms = %(run::now_ms() - record.started_at).max(0),
        run_state = %state.as_deref().unwrap_or("unread"),
        "ck-mc: historian: following a first turn sent before a restart"
    );
    // The messages the send was built from, read again in full, and the
    // send built from them again: the same lines, cut the same way, are what
    // the reply is checked against. After a stop they are read once the
    // run's end is known.
    let mut rebuilt = None;
    if state.is_some() {
        let read = tokio::select! {
            biased;
            () = Reading::requested(reading.as_ref()) => None,
            read = tokio::time::timeout_at(deadline, run::read_range(client, &asked_job)) => Some(read),
        };
        match read {
            Some(Ok(Ok(entries))) => {
                match rebuild(db, entries, follow, &asked_job, recorded, &prompts) {
                    Ok(chunk) => rebuilt = Some(chunk),
                    Err(reason) => return give_up(reason),
                }
            }
            Some(_) => return kept("unread"),
            None => {}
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
    let result = run::follow_named_run(
        client,
        &child,
        run_id,
        RunWait {
            deadline,
            send: SendKind::TurnOne,
            reading: reading.as_ref(),
        },
        &mut spent,
        Some(&mut observed),
    )
    .await;
    let usage: Vec<(String, StepUsage)> = spent
        .map(|spent| vec![(usage_id(&record.child), spent)])
        .unwrap_or_default();
    // The run's end is classified as a sent run's is, once, at the end of
    // this pass: a wait the followed run met after using the model is a paid
    // wait.
    accounting.record(&usage);
    if let Some(telemetry) = telemetry {
        telemetry.observed(
            super::telemetry::Pass::One,
            &model,
            observed,
            !usage.is_empty(),
            result.as_ref().err().map(CallError::telemetry_class),
        );
    }
    let settle = |outcome| {
        report(
            client,
            session,
            stage,
            &decision_id,
            deadline,
            outcome,
            &usage,
        )
    };
    let reply = match result.and_then(|ended| ended.completed().map_err(CallError::from)) {
        Ok(reply) => reply,
        Err(error) => {
            return ended_without_reply(
                error,
                !usage.is_empty(),
                &record.child,
                settle,
                |reason| supersede(db, session, stage, reason),
                |reason| ended(session, stage, "kept", reason),
            )
            .await
        }
    };
    // A reply that cannot be used is the failure of the run, as it is for
    // the process that sent it; the end of the run classifies it.
    if reply.length_capped {
        settle(Outcome::Failed).await;
        supersede(db, session, stage, "reply_cut_off");
        return Err(SummaryError::Failed(format!(
            "the first turn sent before a restart hit its output limit (child {})",
            record.child
        )));
    }
    let rebuilt = match rebuilt {
        Some(rebuilt) => rebuilt,
        // Stopped before the messages were read, and the run had ended.
        None => {
            match tokio::time::timeout_at(deadline, run::read_range(client, &asked_job)).await {
                Ok(Ok(entries)) => {
                    match rebuild(db, entries, follow, &asked_job, recorded, &prompts) {
                        Ok(rebuilt) => rebuilt,
                        Err(reason) => return give_up(reason),
                    }
                }
                _ => return kept("unread"),
            }
        }
    };
    let asked = Asked {
        child: child.clone(),
        model: model.clone(),
        decision_id: decision_id.clone(),
        output_tokens: shape.output_tokens,
        window,
        system_tokens: shape.system_tokens,
        prompt_tokens: shape.prompt_tokens,
        prompts: &prompts,
        keep_child: job.keep_subagents,
    };
    match run::use_reply(
        &asked_job,
        &rebuilt.entries,
        &rebuilt.chunk,
        &rebuilt.input,
        &reply.text,
        asked,
        Some(record.send.clone()),
        job.project.as_deref(),
        telemetry,
    ) {
        Ok(summarized) => {
            settle(Outcome::Completed).await;
            validated()
                .lock()
                .expect("validated follows")
                .insert((db.path.clone(), stage.to_owned()));
            ended(session, stage, "validated", "answered");
            Ok(Some(summarized))
        }
        Err(error) => {
            settle(Outcome::Failed).await;
            supersede(db, session, stage, "reply_invalid");
            Err(SummaryError::Failed(format!(
                "invalid turn-one reply to the first turn sent before a restart: {error}"
            )))
        }
    }
}

/// A followed run that gave no reply, ended as the process that sent it
/// ends the same run: the same routing outcome, the same error for the
/// session. A run whose outcome is still unknown is kept for a later visit;
/// so is one a stop ended, which the session handles as a stop.
async fn ended_without_reply<R, G, K>(
    error: CallError,
    has_usage: bool,
    child: &str,
    report: impl FnOnce(Outcome) -> R,
    give_up: G,
    kept: K,
) -> Result<Option<Summarized>, SummaryError>
where
    R: std::future::Future<Output = ()>,
    G: FnOnce(&'static str),
    K: FnOnce(&'static str),
{
    let error = match error {
        CallError::Summary(error) => error,
        CallError::HostRefused(error) => {
            report(routing_end(&Failure::HostRefused(String::new()), has_usage)).await;
            give_up("run_failed");
            return Err(SummaryError::Failed(error.to_string()));
        }
        CallError::RetryAt { next_ms, error } => {
            let wait = AccountWait::retry_at(next_ms, SendKind::TurnOne, run::now_ms());
            let error = if has_usage {
                SummaryError::PaidThenWait { error, wait }
            } else {
                SummaryError::AccountWait(wait)
            };
            report(routing_end(&Failure::from(error.clone()), has_usage)).await;
            give_up("account_wait");
            return Err(error);
        }
    };
    let (cause, by_stop) = error.split_stop();
    if by_stop {
        report(routing_end(
            &Failure::Stopped(Box::new(SummaryError::StoppedBeforeSend)),
            has_usage,
        ))
        .await;
        kept("stopped");
        return Err(match cause {
            SummaryError::Uncertain(error) => SummaryError::Failed(error),
            cause => cause,
        }
        .interrupted_by_stop());
    }
    match cause {
        // The runner may still finish the run: a later visit reads it,
        // unless the session's next pass sends first.
        SummaryError::Uncertain(_) => {
            kept("outcome_unknown");
            Ok(None)
        }
        cause @ (SummaryError::AccountWait(_) | SummaryError::NeverRan(_)) => {
            report(routing_end(&Failure::from(cause.clone()), has_usage)).await;
            give_up("account_wait");
            Err(cause)
        }
        cause => {
            report(routing_end(&Failure::from(cause.clone()), has_usage)).await;
            give_up("run_failed");
            Err(match cause {
                SummaryError::RunFailed(failure) => SummaryError::Failed(format!(
                    "the first turn sent before a restart ended without completing: {failure} (child {child})"
                )),
                error => error,
            })
        }
    }
}

#[cfg(test)]
#[path = "follow_tests.rs"]
mod tests;
