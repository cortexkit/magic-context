use cortexkit_role_compaction::read::{SessionRef, StepUsage};
use cortexkit_role_llm_runner::cache::Ttl;
use cortexkit_role_routing::report::Outcome;
use tokio::time::{timeout_at, Instant};

use crate::attribution::{Attribution, Purpose};
use crate::client::{Child, RunnerClient};
use crate::context_db::ContextDb;
use crate::routing::{self, Router};
use crate::search::background::HistorianWriter;
use crate::summary::account_wait::{Reselect, SendKind, WorkKey};
use crate::summary::fit::{routed_window, ContinuationWindow};
use crate::summary::placement;
use crate::summary::prompts::StretchPrompts;
use crate::summary::run::{
    attempt_first_turn, send_reply, settle_route, CallError, Failure, FirstTurn, Model,
    ObservedSend, MAX_FALLBACKS, MAX_OUTPUT_TOKENS, RUN_TIMEOUT,
};
use crate::summary::telemetry::{Pass, Record};

use super::super::HistoryStretch;
use super::reply::{self, Forms};

pub struct Request<'a> {
    pub owner: &'a SessionRef,
    pub child_harness: Option<&'a str>,
    pub project_root: Option<&'a str>,
    pub project: Option<&'a str>,
    pub payer: &'a crate::client::Payer,
    pub agent_id: Option<&'a str>,
    pub keep_subagents: bool,
    pub stretch: &'a HistoryStretch,
    /// Exact writer input for this row's fingerprint.
    pub input: &'a str,
    pub deletion_fence: Option<&'a mc_db::side_chats::Fence>,
}

#[derive(Debug)]
pub struct Text {
    pub forms: Forms,
    pub form_tokens: [Option<u64>; 4],
    pub model: String,
    pub child: Option<Box<SessionRef>>,
}

#[derive(Debug)]
pub enum WriteOutcome {
    Written(Text),
    /// Charge one attempt for the full fallback sequence, not one per model.
    /// A prompt over the window of every route offered is charged too.
    FailedAttempt,
    /// No first send was confirmed delivered or showed model usage.
    NotAnAttempt,
    PayerSetup,
    PayerAbandoned,
    /// Pace the next write as after a deadline, without recording a failure.
    Stopped {
        attempted: bool,
    },
    /// The earlier spending approval no longer covered the request. Charge
    /// no attempt and start the next write no sooner than `until_ms`.
    PlacementHold {
        until_ms: i64,
    },
    SpendHold {
        until_ms: i64,
    },
}

impl WriteOutcome {
    pub(super) fn charge_attempt(&self) -> bool {
        matches!(
            self,
            Self::FailedAttempt | Self::Stopped { attempted: true }
        )
    }

    pub fn undelivered(&self) -> bool {
        matches!(
            self,
            Self::NotAnAttempt | Self::Stopped { attempted: false }
        )
    }
}

pub struct FinishedWrite {
    pub outcome: WriteOutcome,
    pub record: Option<Record>,
}

const INVALID_REPLY: &str = "invalid_stretch_reply";
const UNUSABLE_FORMS: &str = "unusable_stretch_forms";

enum Ending {
    Preparing,
    Failed(&'static str),
    Stopped,
}

impl Ending {
    fn reason(&self) -> &'static str {
        match self {
            Self::Preparing => "no_route",
            Self::Failed(reason) => reason,
            Self::Stopped => "stopped",
        }
    }
}

/// Ask the historian for one text. The caller picks the stretch and its
/// input, checks that the write is not stale and stores the result; this
/// function picks the model and, for managed chats, falls back to others.
/// No send record is kept, so a write interrupted by a restart is not resumed.
pub async fn run<C: RunnerClient + Router>(
    client: &C,
    db: &ContextDb,
    job: &Request<'_>,
    writer: Option<HistorianWriter>,
) -> FinishedWrite {
    let record = writer
        .map(|writer| Record::start_stretch(writer, job.owner.clone(), job.stretch.stretch_index));
    let outcome = write(client, db, job, record.as_ref()).await;
    if let Some(record) = &record {
        record.seal_stretch_timing();
    }
    FinishedWrite { outcome, record }
}

async fn write<C: RunnerClient + Router>(
    client: &C,
    db: &ContextDb,
    job: &Request<'_>,
    telemetry: Option<&Record>,
) -> WriteOutcome {
    let deadline = Instant::now() + RUN_TIMEOUT;
    let captured;
    let deletion_fence = match job.deletion_fence {
        Some(fence) => fence,
        None => {
            let Ok(fence) = crate::summary::run::summary_deletion_fence(db, job.owner, job.project)
            else {
                return WriteOutcome::NotAnAttempt;
            };
            captured = fence;
            &captured
        }
    };
    if let Some(record) = telemetry {
        record.chunk(
            job.stretch.first_message as u64,
            job.stretch.last_message as u64,
            job.stretch.members,
            job.input,
        );
    }
    let prompts = StretchPrompts::bundled();
    let prompt = prompts.first(job.input);
    let purpose = Purpose::summary(job.owner, job.agent_id, job.project);
    let app = client.own_app_harness();
    let child_harness = app.or(job.child_harness).unwrap_or(&job.owner.harness);
    let child_runner = SessionRef::new(&job.owner.runner, child_harness, &job.owner.session);
    let work = WorkKey::stretch(
        &job.owner.harness,
        &job.owner.session,
        job.stretch.stretch_index,
    );
    let mut reselect = match Reselect::start(
        client,
        Some((db, work)),
        SendKind::Stretch,
        Some(&child_runner),
        false,
        deadline,
    )
    .await
    {
        Ok(reselect) => reselect,
        Err(wait) => return spend_hold(telemetry, wait.until_ms),
    };
    let mut send_errors = Vec::new();
    let mut next = None;
    // One publication pays for one app question, not a series of fresh
    // attempts. Shortening an overlong answer still uses the same conversation.
    let mut selections_left = if app.is_some() { 1 } else { 1 + MAX_FALLBACKS };
    let mut accepted_send = false;
    // A prompt over the window on every route it was offered is not a
    // passing condition: count it as a failed attempt so that it takes the
    // stored backoff instead of retrying soon as an undelivered write.
    let mut over_window = false;
    let mut fits_a_route = false;
    let mut ending = Ending::Preparing;
    while Instant::now() < deadline && (next.is_some() || selections_left > 0) {
        if crate::stop_session::stopping() {
            if matches!(ending, Ending::Preparing) {
                ending = Ending::Stopped;
            }
            break;
        }
        let select = reselect.exclusions(routing::summary_select(
            &job.owner.runner,
            child_harness,
            &[],
        ));
        let answer = if let Some(answer) = next.take() {
            answer
        } else if let Some(wait) = reselect.covered_wait() {
            selections_left -= 1;
            match reselect
                .select_covered(client, select.clone(), wait, deadline)
                .await
            {
                Ok(answer) => answer,
                Err(wait) if !accepted_send => return spend_hold(telemetry, wait.until_ms),
                Err(_) => break,
            }
        } else {
            selections_left -= 1;
            match timeout_at(deadline, client.select(select.clone())).await {
                Ok(Ok(answer)) => answer,
                Ok(Err(_)) | Err(_) => {
                    if matches!(ending, Ending::Preparing) && crate::stop_session::stopping() {
                        ending = Ending::Stopped;
                    }
                    break;
                }
            }
        };
        let route = answer.route.route_key();
        let model = routing::model_of(&answer);
        let sized = routed_window(&answer, MAX_OUTPUT_TOKENS);
        let window = sized.window;
        let label = format!(
            "stretch:{}:{}",
            job.stretch.stretch_index, answer.decision_id
        );
        let first = FirstTurn {
            payer_replacement: false,
            payer: job.payer,
            owner: job.owner,
            child_harness,
            project_root: job.project_root,
            label: &label,
            how: Model {
                model: &model,
                decision_id: &answer.decision_id,
                output_tokens: sized.output_tokens,
                system: prompts.system,
                deadline,
                continuation: false,
                creates_child: true,
                keep_child: job.keep_subagents,
                send: SendKind::Stretch,
                cache_ttl: Ttl::Short,
                plan: None,
                attribution: Some(Attribution {
                    db,
                    purpose: &purpose,
                    deletion_fence: Some(deletion_fence),
                }),
            },
        };
        let mut usage = Vec::new();
        let initial = if window.admits(first.how.output_tokens, prompts.system, &prompt) {
            fits_a_route = true;
            attempt_first_turn(
                client,
                &first,
                &prompt,
                &mut usage,
                telemetry.map(|record| (record, Pass::Stretch)),
                Some(&mut accepted_send),
                None,
            )
            .await
        } else {
            over_window = true;
            Err(Failure::NotSent("prompt_over_window".into()))
        };
        let (raw, child) = match initial {
            Ok(reply) => reply,
            Err(Failure::Stopped(error))
                if matches!(*error, crate::summary::run::SummaryError::InputDeleted) =>
            {
                settle_route(
                    client,
                    &answer.decision_id,
                    deadline,
                    Outcome::Cancelled,
                    &usage,
                )
                .await;
                return WriteOutcome::NotAnAttempt;
            }
            Err(Failure::Payer(exit)) => return payer_outcome(job, &exit, false),
            Err(failure) => {
                let placement_hold = if app.is_none() {
                    placement::failure_wait(&failure).map(|wait| wait.until_ms)
                } else {
                    None
                };
                let route_outcome = if placement_hold.is_some() {
                    Outcome::Cancelled
                } else {
                    failure.routing_outcome(!usage.is_empty())
                };
                settle_route(client, &answer.decision_id, deadline, route_outcome, &usage).await;
                if let Some(until_ms) = placement_hold {
                    if let Some(record) = telemetry {
                        record.stretch_ended(false, placement::CODE);
                    }
                    log_failure(job, &route, placement::CODE, [None; 4]);
                    return WriteOutcome::PlacementHold { until_ms };
                }
                if let Failure::Stopped(error) = &failure {
                    if !matches!(
                        error.as_ref(),
                        crate::summary::run::SummaryError::StoppedBeforeSend
                    ) || matches!(ending, Ending::Preparing)
                    {
                        ending = Ending::Stopped;
                    }
                    break;
                }
                // Preserve a previous model failure if a subsequent decision
                // did not reach a model at all.
                let class = failure_class(&failure);
                log_failure(job, &route, class, [None; 4]);
                let reason = if !accepted_send
                    || matches!(&failure, Failure::Failed(_) | Failure::PaidThenWait { .. })
                {
                    class
                } else {
                    ending.reason()
                };
                ending = Ending::Failed(reason);
                if crate::stop_session::stopping() {
                    break;
                }
                match failure {
                    Failure::NotSent(_) => reselect.exclude(route),
                    Failure::Failed(_) => {
                        send_errors.push(route.clone());
                        reselect.exclude(route);
                    }
                    Failure::AccountWait(wait) if wait.spend_limit().is_some() => {
                        let Some(added) = reselect
                            .after_spend_refusal(
                                client,
                                route,
                                &wait,
                                usage.is_empty().then_some(&child_runner),
                                deadline,
                            )
                            .await
                        else {
                            return spend_hold(telemetry, wait.until_ms);
                        };
                        selections_left += usize::from(added);
                    }
                    Failure::PaidThenWait { wait, .. } if wait.spend_limit().is_some() => {
                        reselect.exclude(route);
                    }
                    Failure::AccountWait(wait) | Failure::PaidThenWait { wait, .. } => {
                        send_errors.push(route);
                        match reselect
                            .after_refusal(client, select, &answer, wait, deadline)
                            .await
                        {
                            Ok(answer) => next = Some(answer),
                            Err(wait)
                                if !accepted_send
                                    && reselect.covered_wait().is_some()
                                    && wait.spend_limit().is_some() =>
                            {
                                return spend_hold(telemetry, wait.until_ms);
                            }
                            Err(_) => break,
                        }
                    }
                    Failure::NeverRan(_)
                    | Failure::HostRefused(_)
                    | Failure::Uncertain(_)
                    | Failure::OutcomeUnknown(_) => break,
                    Failure::Payer(_) => unreachable!("handled above"),
                    Failure::Stopped(_) => unreachable!("handled above"),
                }
                continue;
            }
        };
        let mut held = false;
        let mut placement_hold = None;
        let (forms, over) = match reply::parse(
            &raw,
            job.stretch.first_message,
            job.stretch.last_message,
        ) {
            Err(_) => (Err(Ending::Failed(INVALID_REPLY)), [None; 4]),
            Ok(initial) => {
                let over = initial.over_lengths();
                let rewritten = if let Some(over) = initial.over_instruction() {
                    let instruction = prompts.shorten(&over);
                    let continuation = ContinuationWindow {
                        window,
                        system_tokens: window.counter.count(prompts.system),
                        history_tokens: window
                            .counter
                            .count(&prompt)
                            .saturating_add(window.counter.count(&raw)),
                    };
                    if continuation.admits(first.how.output_tokens, &instruction) {
                        Some(
                            shorten(
                                client,
                                &child,
                                &first.how,
                                &instruction,
                                &mut usage,
                                telemetry,
                            )
                            .await,
                        )
                    } else {
                        None
                    }
                } else {
                    None
                };
                let text = rewritten
                    .as_ref()
                    .and_then(|result| result.as_ref().ok())
                    .map(String::as_str);
                if matches!(
                    &rewritten,
                    Some(Err(CallError::Summary(
                        crate::summary::run::SummaryError::InputDeleted
                    )))
                ) {
                    settle_route(
                        client,
                        &answer.decision_id,
                        deadline,
                        Outcome::Cancelled,
                        &usage,
                    )
                    .await;
                    return WriteOutcome::NotAnAttempt;
                }
                let forms = initial.finish(text).map_err(|_| {
                    if matches!(rewritten, Some(Err(ref error)) if error.is_stopped()) {
                        Ending::Stopped
                    } else {
                        Ending::Failed(UNUSABLE_FORMS)
                    }
                });
                if let Some(Err(CallError::Summary(crate::summary::run::SummaryError::Payer(
                    exit,
                )))) = &rewritten
                {
                    // The initial turn already ran, so never start a fresh first
                    // turn because the shortening answer could not be read.
                    if forms.is_err() {
                        return payer_outcome(job, exit, true);
                    }
                    // The first reply can still be written without shortening.
                }
                if app.is_none() {
                    placement_hold = rewritten
                        .as_ref()
                        .and_then(|result| result.as_ref().err())
                        .and_then(|error| match error {
                            CallError::Summary(error) => placement::error_wait(error),
                            _ => None,
                        })
                        .map(|wait| wait.until_ms);
                }
                held = matches!(&rewritten, Some(Err(CallError::Summary(error))) if error.hold().is_some());
                (forms, over)
            }
        };
        let reported = if placement_hold.is_some() {
            Outcome::Cancelled
        } else if forms.is_ok() {
            Outcome::Completed
        } else if matches!(&forms, Err(Ending::Stopped)) {
            Outcome::Cancelled
        } else {
            Outcome::Failed
        };
        settle_route(client, &answer.decision_id, deadline, reported, &usage).await;
        if let Some(until_ms) = placement_hold {
            if let Some(record) = telemetry {
                record.stretch_ended(false, placement::CODE);
            }
            log_failure(job, &route, placement::CODE, [None; 4]);
            return WriteOutcome::PlacementHold { until_ms };
        }
        match forms {
            Ok(forms) => {
                if let Some(record) = telemetry {
                    record.stretch_succeeded(
                        &forms,
                        send_errors.iter().any(|failed| *failed != route),
                    );
                }
                let form_tokens = forms.each_ref().map(|form| {
                    form.as_deref()
                        .map(|body| mc_tokenizer::estimate_tokens(body) as u64)
                });
                return WriteOutcome::Written(Text {
                    forms,
                    form_tokens,
                    model: route,
                    child: Some(Box::new(child.session.clone())),
                });
            }
            Err(end) => {
                if let Ending::Failed(class) = end {
                    if let Some(record) = telemetry {
                        record.stretch_reply_failed(&route, class, over);
                    }
                    log_failure(job, &route, class, over);
                }
                ending = end;
                // If shortening was required, wait rather than send the
                // day again to another route that is held for the same reason.
                if held {
                    break;
                }
                reselect.exclude(route);
            }
        }
    }
    let attempted = accepted_send || (over_window && !fits_a_route);
    if matches!(ending, Ending::Stopped) {
        if let Some(record) = telemetry {
            record.stretch_stopped();
        }
        return WriteOutcome::Stopped { attempted };
    }
    if let Some(wait) = reselect.covered_wait().filter(|_| !attempted) {
        return spend_hold(telemetry, wait.until_ms);
    }
    if let Some(record) = telemetry {
        record.stretch_ended(attempted, ending.reason());
    }
    if attempted {
        WriteOutcome::FailedAttempt
    } else {
        WriteOutcome::NotAnAttempt
    }
}

fn spend_hold(telemetry: Option<&Record>, until_ms: i64) -> WriteOutcome {
    if let Some(record) = telemetry {
        record.stretch_ended(
            false,
            cortexkit_role_llm_runner::live::run_reasons::SPEND_LIMIT,
        );
    }
    WriteOutcome::SpendHold { until_ms }
}

async fn shorten<C: RunnerClient>(
    client: &C,
    child: &Child,
    first: &Model<'_>,
    prompt: &str,
    usage: &mut Vec<(String, StepUsage)>,
    telemetry: Option<&Record>,
) -> Result<String, CallError> {
    let send_id = format!("{}:shorten", child.session.session);
    let how = Model {
        continuation: true,
        creates_child: false,
        send: SendKind::StretchShorten,
        ..*first
    };
    let mut spent = None;
    let mut observed = ObservedSend::default();
    let result = send_reply(
        client,
        child,
        &send_id,
        prompt,
        &how,
        &mut spent,
        Some(&mut observed),
        None,
    )
    .await;
    if let Some(record) = telemetry {
        record.observed(
            Pass::StretchShorten,
            how.model,
            observed,
            spent.is_some(),
            result.as_ref().err().map(CallError::telemetry_class),
        );
    }
    if let Some(spent) = spent {
        usage.push((send_id, spent));
    }
    result
}

fn failure_class(failure: &Failure) -> &'static str {
    match failure {
        Failure::Payer(_) => "payer_wait",
        Failure::NotSent(_) => "prompt_over_window",
        Failure::Failed(_) | Failure::PaidThenWait { .. } => "send_failed",
        Failure::AccountWait(_) => "account_wait",
        Failure::NeverRan(_) => "never_ran",
        Failure::HostRefused(_) => "host_refused",
        Failure::Uncertain(_) | Failure::OutcomeUnknown(_) => "unconfirmed",
        Failure::Stopped(_) => "stopped",
    }
}

fn payer_outcome(
    job: &Request<'_>,
    exit: &crate::summary::payer::Exit,
    had_first_turn: bool,
) -> WriteOutcome {
    let ids = exit.ids();
    let abandoned =
        had_first_turn || matches!(exit, crate::summary::payer::Exit::Unreachable { .. });
    tracing::info!(target: "mc_module::summary::stretch::write::child", session = %job.owner.session,
        run_id = ids.run.as_deref().unwrap_or(""), state = if abandoned { "lost" } else { "held" },
        "ck-mc: history stretch: summary payer state changed");
    if abandoned {
        WriteOutcome::PayerAbandoned
    } else if exit.waits_for_setup() {
        WriteOutcome::PayerSetup
    } else {
        WriteOutcome::NotAnAttempt
    }
}

fn log_failure(
    job: &Request<'_>,
    model: &str,
    cause: &'static str,
    over_form_chars: [Option<usize>; 4],
) {
    tracing::info!(target: "mc_module::summary::stretch::write::child",
        session = %job.owner.session,
        stretch_index = job.stretch.stretch_index,
        model,
        cause,
        ?over_form_chars,
        rewrite = job.stretch.rewrite_pending().then_some(true),
        "ck-mc: stretch model did not produce usable text"
    );
}
