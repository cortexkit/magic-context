//! Following a first turn across a module restart.
//!
//! A first turn is sent to the summarizer in a child session at the runner,
//! and its send record names the run as soon as the runner does
//! ([`turn_one::Dispatch`]). When the module process stops while that run is
//! in flight, the run still finishes at the runner. A later module process
//! finds the record when the session is set up again ([`inherited`]) and
//! starts one run for the session that sends nothing: it reads the run by its
//! id in the recorded child ([`run`]), checks the answer against the same
//! messages, rebuilt from the session's transcript, and hands it to the
//! session's ordinary publication, under the publication and attempt the
//! record names, with the same second turn after it.
//!
//! Whenever the answer cannot be read or used, the record is superseded and
//! the session's next pass sends the chunk again, as it did before runs were
//! followed. A record still in `sending` (the process stopped before the
//! runner named the run) is never followed.

use std::sync::Arc;

use cortexkit_role_compaction::read::{SessionRef, StepUsage};
use cortexkit_role_compaction::setup::ModelRef;
use cortexkit_role_llm_runner::run::{RunResultRequest, RunStatusRequest};
use cortexkit_role_routing::report::Outcome;
use serde_json::Value;

use super::account_wait::SendKind;
use super::prompts::SummaryPrompts;
use super::run::{
    self, Asked, CallError, Failure, ObservedSend, Request, RunWait, Summarized, SummaryError,
};
use super::two_pass::turn_one::{self, Dispatched, Shape};
use super::two_pass::turn_two::{self, Working};
use super::{chunk, fit};
use crate::client::{Child, ClientError, RunnerClient};
use crate::context_db::ContextDb;
use crate::routing::Router;

/// A first turn an earlier module process sent for this session, which this
/// process's run follows.
#[derive(Clone, Debug)]
pub(crate) struct Follow {
    record: Dispatched,
    shape: Shape,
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
}

/// The session's first turn that an earlier module process sent and never
/// read, when this process may follow it: the runner named its run, its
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
    let carrier = format!("ck-mc:{}", session.runner);
    let record = db
        .with_connection(|conn| {
            turn_one::inherited(conn, &session.session, &session.harness, &carrier)
        })
        .inspect_err(|error| {
            tracing::warn!(
                session = %session.session,
                %error,
                "ck-mc: historian: reading first turns sent before a restart failed"
            );
        })
        .ok()??;
    if record.memory_pack.as_deref() != pack {
        return None;
    }
    let claim = Working::claim(db, &record.send.stage_key)?;
    let give_up = |reason: &'static str| {
        supersede(db, session, &record.send.stage_key, reason);
        None
    };
    if record.visits >= turn_two::UNKNOWN_MAX_VISITS {
        return give_up("too_many_visits");
    }
    if run::now_ms() - record.started_at >= turn_two::UNREACHABLE_MAX_AGE_MS {
        return give_up("too_old");
    }
    let Some(shape) = record.shape.clone() else {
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
        _claim: Arc::new(claim),
    })
}

/// Give the record up, so the next pass sends its chunk again.
fn supersede(db: &ContextDb, session: &SessionRef, stage: &str, reason: &'static str) {
    if let Err(error) = db.with_connection(|conn| turn_one::supersede(conn, stage)) {
        tracing::warn!(
            session = %session.session,
            %stage,
            %error,
            "ck-mc: historian: giving up a first turn's send record failed"
        );
    }
    ended(session, stage, "given_up", reason);
}

/// One log line for how following a first turn ended: `published` (the
/// answer went to the session's publication), `given_up` (superseded; the
/// next pass sends again) or `kept` (the outcome is still unknown; a later
/// visit may read it). `reason` is a closed word.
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
/// sent it would have used for the child that answered.
fn usage_id(child: &str) -> String {
    let root = run::summary_run_id(child);
    match child
        .strip_prefix(root)
        .and_then(|rest| rest.strip_prefix(":retry"))
    {
        Some(retry) => format!("{root}:turn1:retry{retry}"),
        None => format!("{root}:turn1"),
    }
}

/// Follow the run `follow` names and use its answer as an ordinary run
/// would. Sends nothing. `Ok(None)` when there is nothing to publish; the
/// session then runs its next pass as usual. A run that ended failed is the
/// failure it was, once; its usage is reported once, under the routing
/// decision the record names.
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
    let Follow { record, shape, .. } = follow;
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
    let child = Child {
        session: SessionRef::new(
            session.runner.clone(),
            shape.child_harness.clone(),
            record.child.clone(),
        ),
        project_root: job.project_root.clone(),
    };
    let run_id = record.run_id.clone();
    // The run's state first: a child or run the runner no longer knows is
    // given up at once instead of polled until the deadline.
    let status = tokio::time::timeout_at(
        deadline,
        client.child_status(&child, RunStatusRequest::new().with_run_id(&run_id)),
    )
    .await;
    let state = match status {
        Ok(Ok(status)) if status.state == "unknown" => return give_up("run_unknown"),
        Ok(Ok(status)) => status.state.to_string(),
        Ok(Err(error)) if unknown(&error).is_some() => {
            return give_up(unknown(&error).expect("checked"))
        }
        // A runner that serves no status still answers the result read.
        Ok(Err(_)) => match tokio::time::timeout_at(
            deadline,
            client.child_result(&child, RunResultRequest::new(&run_id)),
        )
        .await
        {
            Ok(Ok(result)) => result.state.to_string(),
            Ok(Err(error)) if unknown(&error).is_some() => {
                return give_up(unknown(&error).expect("checked"))
            }
            _ => return kept("unread"),
        },
        Err(_) => return kept("unread"),
    };
    tracing::info!(
        session = %session.session,
        %stage,
        age_ms = %(run::now_ms() - record.started_at).max(0),
        run_state = %state,
        "ck-mc: historian: following a first turn sent before a restart"
    );
    // The messages the record names, read again in full: the same lines,
    // cut the same way, are what the reply is checked against.
    let entries = match tokio::time::timeout_at(deadline, run::read_range(client, job)).await {
        Ok(Ok(entries)) => entries,
        _ => return kept("unread"),
    };
    let counter = crate::count::Counter::for_model(Some(&shape.route_key));
    let (start, end) = record.send.chunk;
    let rebuilt = chunk::build_with(&entries, u64::MAX, chunk::Lines::PerMessage, counter);
    let Some(mut rebuilt) = rebuilt.filter(|rebuilt| {
        rebuilt.validation.start_index == start
            && rebuilt.validation.end_index == end
            && turn_one::source_digest(&entries, start, end) == shape.source_digest
    }) else {
        return give_up("chunk_changed");
    };
    rebuilt.has_more = shape.has_more;
    let input = run::truncate_to(&rebuilt.input, shape.chunk_tokens, counter);
    let Ok(prompts) = SummaryPrompts::for_context(job.memory_context.as_ref()) else {
        return give_up("prompts_unavailable");
    };
    if let Some(telemetry) = telemetry {
        telemetry.chunk(start, end, rebuilt.messages, &input);
    }
    let reading =
        crate::stop_session::Reading::start().map_err(|()| SummaryError::StoppedBeforeSend)?;
    if let Some(reading) = &reading {
        reading.named(&run_id);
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
    if let Some(telemetry) = telemetry {
        telemetry.observed(
            super::telemetry::Pass::One,
            &model,
            observed,
            !usage.is_empty(),
            result.as_ref().err().map(CallError::telemetry_class),
        );
    }
    let report = |outcome| run::settle_route(client, &decision_id, deadline, outcome, &usage);
    let reply = match result.map_err(|error| match error {
        CallError::Summary(error) | CallError::HostRefused(error) => error,
        CallError::RetryAt { error, .. } => SummaryError::Failed(error),
    }) {
        Ok(ended) => ended.completed(),
        Err(error) => Err(error),
    };
    let reply = match reply {
        Ok(reply) => reply,
        Err(error) => {
            let (cause, by_stop) = error.split_stop();
            let error = match cause {
                // The runner may still finish the run: a later visit reads
                // it, unless the session's next pass sends first.
                SummaryError::Uncertain(_) if !by_stop => return kept("outcome_unknown"),
                SummaryError::Uncertain(_) => {
                    ended(session, stage, "kept", "stopped");
                    cause
                }
                cause => {
                    report(Failure::from(cause.clone()).routing_outcome(!usage.is_empty())).await;
                    supersede(
                        db,
                        session,
                        stage,
                        match &cause {
                            _ if by_stop => "stopped",
                            SummaryError::AccountWait(_) | SummaryError::NeverRan(_) => {
                                "account_wait"
                            }
                            _ => "run_failed",
                        },
                    );
                    match cause {
                        SummaryError::RunFailed(failure) => SummaryError::Failed(format!(
                            "the first turn sent before a restart ended without completing: {failure} (child {})",
                            record.child
                        )),
                        error => error,
                    }
                }
            };
            return Err(if by_stop {
                error.interrupted_by_stop()
            } else {
                error
            });
        }
    };
    if reply.length_capped {
        report(Outcome::Failed).await;
        return give_up("reply_cut_off");
    }
    let mut asked_job = job.clone();
    asked_job.emergency = shape.emergency;
    asked_job.force_keep_last_compartment = shape.force_keep_last_compartment;
    asked_job.auto_promote = shape.auto_promote;
    let asked = Asked {
        child,
        model,
        decision_id: decision_id.clone(),
        output_tokens: shape.output_tokens,
        window: fit::Window {
            counter,
            context_window: shape.context_window,
        },
        system_tokens: shape.system_tokens,
        prompt_tokens: shape.prompt_tokens,
        prompts: &prompts,
        keep_child: job.keep_subagents,
    };
    match run::use_reply(
        &asked_job,
        &entries,
        &rebuilt,
        &input,
        &reply.text,
        asked,
        Some(record.send.clone()),
        job.project.as_deref(),
        telemetry,
    ) {
        Ok(summarized) => {
            report(Outcome::Completed).await;
            ended(session, stage, "published", "answered");
            Ok(Some(summarized))
        }
        Err(_) => {
            report(Outcome::Failed).await;
            give_up("reply_invalid")
        }
    }
}

#[cfg(test)]
#[path = "follow_tests.rs"]
mod tests;
