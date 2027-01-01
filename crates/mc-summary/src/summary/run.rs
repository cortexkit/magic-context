//! One summarizer run, off the session's worker: read the messages it covers
//! in full, send them to the summarizer in a child session, check its
//! reply, and return the summaries to store.
//!
//! The run never touches the session's state: its worker keeps answering
//! notices and rides while the model writes, and takes the result as a job
//! of its own when the run ends.

use std::sync::Arc;
use std::time::Duration;

use cortexkit_role_compaction::read::SessionRef;
use cortexkit_role_compaction::setup::ModelRef;
use cortexkit_role_llm_runner::awaits::AwaitParty;
use cortexkit_role_llm_runner::errors::SPEND_LIMIT_REACHED;
use cortexkit_role_llm_runner::finish::Finish;
use cortexkit_role_llm_runner::run::{
    states, RunError, RunResult, RunResultRequest, RunStatusRequest,
};
use cortexkit_role_llm_runner::send::states as send_states;
use cortexkit_role_llm_runner::send::{
    OnSpendLimit, SendReply, SendRequest, REASON_SPEND_LIMIT_REACHED,
};
use cortexkit_role_llm_runner::send_status::SendStatusRequest;
use serde_json::{json, Map, Value};
use tokio::time::{timeout_at, Instant};

use super::account_wait::{
    caller_next_ms, refusal_retry_after_secs, AccountWait, Reselect, SendKind, WorkKey,
    MAX_RETRY_HINT,
};
use super::hold::Hold;
use super::no_model::NoModel;
use super::placement;
use super::two_pass::turn_one;
use super::{chunk, fit};

use super::prompt::{
    build_compartment_agent_prompt, with_content_language_directive, CompartmentPromptInputs,
    ContentLanguageDirectiveOptions, ReferenceCompartment,
};
use super::prompts::SummaryPrompts;
use super::runner_tags;
use super::validate::{
    validate_historian_output_for_run, StoredCompartmentRange, ValidateOptions, ValidatedChunk,
};
use crate::client::{Child, ChildRetract, ClientError, RunnerClient};
use crate::context_db::ContextDb;
use crate::routing::{self, Router};
use cortexkit_role_compaction::read::StepUsage;
use cortexkit_role_routing::report::Outcome;

/// Flash-class summarizers echo their examples back above this.
const TEMPERATURE: f64 = 0.1;
/// The most output a summary run asks for, before the model's own limit and
/// a quarter of its window cut it further. A reasoning summarizer spends much
/// of it thinking: Gemini 3.8 Flash on high used 36,111 tokens reasoning and
/// 5,797 writing for a 180-message chunk, so a 32,000 cap cut the summary off
/// before it began.
pub const MAX_OUTPUT_TOKENS: u64 = 65_536;
/// How long a run may take before it counts as failed.
pub const RUN_TIMEOUT: Duration = Duration::from_secs(20 * 60);
pub const CLEANUP_GRACE: Duration = Duration::from_secs(5);
pub const TIMED_OUT: &str = "the run did not finish in time";
const LIMITED_RUN_LEFT: &str =
    "a spending limit paused the run, and its cancellation was not confirmed";
/// The model list is no longer trusted: the runner sent nothing, or routing
/// chose nothing.
pub const CATALOG_WITHDRAWN: &str = "catalog_withdrawn";
/// In the runner contract since 0.10.56.
const CREDENTIAL_VAULT_UNAVAILABLE: &str = "credential_vault_unavailable";
/// What a child session's id adds to its parent's: each summarizer attempt
/// runs in a child of its own, `<parent session>:mc-summary:<attempt>`, so
/// the summarizer sees exactly its system prompt and one user message, and a
/// child never continues another attempt's conversation. The second turn is
/// the one exception: it continues the child its first turn answered in.
pub const CHILD: &str = "mc-summary";
/// How many days a runner that keeps sessions by policy keeps a child that
/// is meant to be kept ([`Model::keep_child`]), counted from its last
/// activity: long enough to read its transcript when tuning a prompt.
pub const KEPT_CHILD_DAYS: u32 = 7;

/// What a run reads and writes.
#[derive(Clone, Debug)]
pub struct Request {
    /// The newest transcript message when this run was admitted.
    pub newest_at_send: u64,
    /// This job uses the one immediate replacement for a proved unsent request.
    pub payer_replacement: bool,
    pub limits: crate::reads::Limits,
    pub read_wait: crate::reads::ReadWaitHandle,
    pub session: SessionRef,
    pub trigger: Option<&'static str>,
    /// A newly requested wrap-up can check a saved spending limit right away.
    pub ask_spend_limit_now: bool,
    /// Snapshot the child's route when the run starts. Later Setup updates
    /// affect the next run, never a child or continuation already in flight.
    pub child_harness: Option<String>,
    /// The first ordinal no summary covers yet.
    pub from: u64,
    /// The first ordinal of the protected tail, which the run leaves alone.
    pub until: u64,
    /// The session's summaries so far, oldest first: every one's index
    /// entry, and the rows the session holds. The run reads the bodies of
    /// the references it chooses from `mc.db` when they aren't held.
    pub summaries: crate::summary::index::Summaries,
    /// The session's project folder, where the runner creates the
    /// summarizer's child sessions.
    pub project_root: Option<String>,
    /// The actual project id, if any, for child attribution.
    pub project: Option<String>,
    pub payer: crate::client::Payer,
    /// The user's `language`: the summarizer writes its prose in it.
    pub language: Option<String>,
    /// Memory is on: the summarizer may report facts.
    pub memory_enabled: bool,
    /// `memory.auto_promote`: the facts it reports are kept.
    pub auto_promote: bool,
    /// The nightly review of what is known about the person can run, so the
    /// summarizer may report observations about them.
    pub observes_person: bool,
    /// The run started in the force band. Its reply keeps every summary,
    /// the last one included, as the plugin's emergency recovery does: the
    /// session needs the relief now.
    pub emergency: bool,
    /// Keep the final compartment only when this chunk reaches the manual target.
    pub force_keep_last_compartment: bool,
    /// The session's memory context: the summarizer's texts render from the
    /// profile it chose (see `prompts.rs`).
    pub memory_context: Option<crate::memory_profile::MemoryContext>,
    /// The user's `keep_subagents`: the run's child sessions are kept for
    /// inspection (see [`Model::keep_child`]).
    pub keep_subagents: bool,
    /// The agent the session works for, as its route's scope names it: the
    /// run's attribution facts name it ([`crate::attribution`]).
    pub agent_id: Option<String>,
    /// Set for a run that sends nothing: it follows the first turn an
    /// earlier module process sent for this session, by its run's id, and
    /// uses the answer as an ordinary run would ([`super::follow`]).
    pub follow: Option<super::follow::Follow>,
    /// The floor lift the session spent to start this run, if it spent one:
    /// kept with the run's send record, so a later process that gives the
    /// run up gives the lift back.
    pub floor_lift: Option<super::two_pass::turn_one::FloorLift>,
}

impl Request {
    fn own_agent(&self) -> Option<&str> {
        let head = self.memory_context.as_ref()?.workspace_head.as_ref()?;
        (self.project.is_none()
            && self.memory_enabled
            && self.agent_id.as_deref() == Some(head.agent.as_str()))
        .then_some(head.agent.as_str())
    }

    /// Where this turn's send record goes, even when it cannot extract facts.
    pub fn first_turn_scope(&self) -> std::borrow::Cow<'_, str> {
        use crate::memory_levels::{
            agent_staging_key, is_reserved_project_key, SUMMARY_ONLY_STAGE_KEY,
        };
        if let Some(project) = &self.project {
            if !project.is_empty() && !is_reserved_project_key(project) {
                return project.as_str().into();
            }
        }
        self.own_agent().map_or_else(
            || SUMMARY_ONLY_STAGE_KEY.into(),
            |agent| agent_staging_key(agent).into(),
        )
    }

    fn extracts_facts(&self) -> bool {
        self.memory_enabled
            && self.first_turn_scope() != crate::memory_levels::SUMMARY_ONLY_STAGE_KEY
    }

    /// Observations need a chat that may store memories, as facts do, and a
    /// review that will read them.
    fn extracts_observations(&self) -> bool {
        self.extracts_facts() && self.observes_person
    }
}

/// What a run produced.
#[derive(Clone, Debug)]
pub struct Summarized {
    pub validated: ValidatedChunk,
    pub telemetry: Option<super::telemetry::Record>,
    /// The raw messages this publication covers, before any change to a view.
    pub source: PublicationSource,
    /// The first turn's send and publication record, stored with the
    /// summaries. `None` without a store.
    pub publication: Option<turn_one::Publication>,
    /// With memory on and a publication: the conversation the second turn
    /// continues.
    pub continuation: Option<Continuation>,
}

#[derive(Clone, Debug, Default)]
pub struct PublicationSource {
    pub from: u64,
    pub until: u64,
    entries: Vec<cortexkit_role_compaction::read::Cursor>,
    child: Option<SessionRef>,
}

impl PublicationSource {
    pub fn new(from: u64, until: u64, entries: &[cortexkit_role_compaction::read::Entry]) -> Self {
        Self {
            from,
            until,
            child: None,
            entries: entries
                .iter()
                .filter(|entry| (from..until).contains(&entry.ordinal))
                .map(|entry| {
                    cortexkit_role_compaction::read::Cursor::new(
                        entry.ordinal,
                        entry.mid.clone(),
                        entry.digest.clone(),
                    )
                })
                .collect(),
        }
    }

    pub fn child(&self) -> Option<&SessionRef> {
        self.child.as_ref()
    }

    pub fn matches(&self, entries: &[cortexkit_role_compaction::read::Entry]) -> bool {
        self.entries
            .iter()
            .map(|cursor| (cursor.ordinal, &cursor.mid, &cursor.digest))
            .eq(entries
                .iter()
                .map(|entry| (entry.ordinal, &entry.mid, &entry.digest)))
    }
}

/// The child conversation a first turn answered in, and the model it ran on,
/// which the second turn and its checks reuse.
#[derive(Clone, Debug)]
pub struct Continuation {
    pub child: Child,
    pub telemetry: Option<super::telemetry::Record>,
    pub model: ModelRef,
    pub decision_id: String,
    pub output_tokens: u64,
    pub history: Option<fit::ContinuationWindow>,
    /// The user's `language`, which the system prompt both turns run under
    /// carries.
    pub language: Option<String>,
    /// The publication whose candidates the second turn sends first.
    pub publication_id: String,
    /// The texts the first turn ran with; the second turn uses the same.
    pub prompts: Arc<SummaryPrompts>,
    /// Whether the first turn's children were kept (`keep_subagents`); the
    /// second turn's check children are kept the same way.
    pub keep_child: bool,
}

/// The summarizer's system prompt with `language`'s directive, which keeps
/// the session's fact category tags (`categories`) in English.
pub fn two_pass_system(
    system: &str,
    language: Option<&str>,
    categories: &crate::memory_categories::Categories,
) -> String {
    with_content_language_directive(
        system,
        language,
        ContentLanguageDirectiveOptions::default(),
        categories,
    )
    .into_owned()
}

/// Transient provider errors retry this many times on the same model.
pub const MAX_RETRIES: usize = 2;
/// A run reads at most this share of the summarizer's window of messages,
/// within these bounds (`HISTORIAN_CHUNK_PERCENTAGE` in the plugin's
/// `derive-budgets.ts`), before the prompt is fitted to the window.
const CHUNK_SHARE: f64 = 0.25;
const CHUNK_MIN_TOKENS: u64 = 8_000;
const CHUNK_MAX_TOKENS: u64 = 50_000;
/// After the first model routing picks fails, this many others are tried,
/// each excluding the ones before it (the plugin's fallback models).
pub const MAX_FALLBACKS: usize = 2;

/// The model a summary runs on, as routing picked it.
pub struct Target {
    pub model: ModelRef,
    pub decision_id: String,
    pub output_tokens: u64,
    /// The route routing picked, which names the token counter.
    pub route_key: String,
}

impl Target {
    pub fn model_json(&self) -> Value {
        json!({
            "provider": self.model.provider,
            "model": self.model.model,
            "variant": self.model.variant,
            "decision": self.decision_id,
        })
    }
}

/// Run the summarizer: the two-pass historian's first turn ([`turn_one`]).
/// `Ok(None)` when there was nothing to summarize.
///
/// Routing picks the model, on the session's own runner. A transient provider error retries twice on the same model, after
/// 2 to 3 s and then 6 to 8 s. When a model still fails, or gives no valid
/// turn-one reply, the next one routing picks without it is tried. Every
/// attempt runs in a child of its own, so the summarizer always sees exactly
/// its system prompt and one user message. Each decision's outcome is
/// reported back to routing.
///
/// With a store, the run records its send before it goes out. When the
/// chat can write facts, the reply's anchored facts become candidates for
/// the second turn.
pub async fn run<C: RunnerClient + Router>(
    client: &C,
    db: Option<&ContextDb>,
    job: &Request,
) -> Result<Option<Summarized>, SummaryError> {
    run_tracked(client, db, job, None).await
}

pub async fn run_tracked<C: RunnerClient + Router>(
    client: &C,
    db: Option<&ContextDb>,
    job: &Request,
    telemetry: Option<super::telemetry::Record>,
) -> Result<Option<Summarized>, SummaryError> {
    let mut accounting = RunAccounting::default();
    let mut result = run_inner(client, db, job, telemetry.as_ref(), &mut accounting)
        .await
        .map_err(|error| accounting.classify(error));
    if let (Ok(Some(_)), Some(db)) = (&result, db) {
        let _ = WorkKey::summary(&job.session.harness, &job.session.session).remove(db);
    }
    if let Some(telemetry) = telemetry {
        match &mut result {
            Ok(Some(summary)) => {
                telemetry.reply(&summary.validated);
                summary.telemetry = Some(telemetry);
            }
            Ok(None) | Err(SummaryError::NothingToShow { .. }) => telemetry.ended_early(None),
            Err(error) => telemetry.ended_early(Some(error)),
        }
    }
    result
}

pub(super) fn summary_deletion_fence(
    db: &ContextDb,
    chat: &SessionRef,
    project: Option<&str>,
) -> Result<mc_db::side_chats::Fence, SummaryError> {
    use mc_db::side_chats::{Fence, Scope};
    let mut scopes = vec![Scope::Chat {
        harness: &chat.harness,
        session: &chat.session,
    }];
    scopes.extend(project.map(Scope::Project));
    db.with_connection(|conn| Fence::capture(conn, &scopes))
        .map_err(|error| {
            SummaryError::Failed(format!("reading summary deletion generations: {error}"))
        })
}

#[derive(Default)]
struct RunAccounting {
    recorded_usage: Vec<StepUsage>,
}

impl RunAccounting {
    fn reported_model_usage(&self) -> bool {
        // Routing also keeps records of unreported steps. An entry without
        // any token counts does not prove that the send used the model.
        self.recorded_usage.iter().any(|usage| {
            [
                usage.prompt_tokens,
                usage.cache_read_tokens,
                usage.cache_write_tokens,
                usage.output_tokens,
                usage.reasoning_tokens,
            ]
            .into_iter()
            .any(|count| count.is_some())
        })
    }

    fn classify(self, error: SummaryError) -> SummaryError {
        if !self.reported_model_usage() {
            return error;
        }
        // Routing may return a real failure instead of a fallback's wait.
        // Do not install that wait on the chat when routing didn't return it.
        match error {
            SummaryError::AccountWait(wait) | SummaryError::NeverRan(wait)
                if !wait.is_placement_changed() =>
            {
                SummaryError::PaidThenWait {
                    error: "the summarizer reached a wait after using the model".into(),
                    wait,
                }
            }
            error => error,
        }
    }
}

async fn run_inner<C: RunnerClient + Router>(
    client: &C,
    db: Option<&ContextDb>,
    job: &Request,
    telemetry: Option<&super::telemetry::Record>,
    accounting: &mut RunAccounting,
) -> Result<Option<Summarized>, SummaryError> {
    if let Some(follow) = &job.follow {
        return super::follow::run(client, db, job, follow, telemetry).await;
    }
    // The same deadline covers preparation, retries and route fallbacks.
    let deadline = tokio::time::Instant::now() + RUN_TIMEOUT;
    let reader = job.read_wait.reader(client);
    let deletion_fence = db
        .map(|db| summary_deletion_fence(db, &job.session, job.project.as_deref()))
        .transpose()?;
    let entries = tokio::time::timeout_at(deadline, read_range(&reader, job))
        .await
        .map_err(|_| TIMED_OUT)?
        .map_err(|error| {
            if reader.wait_logged() {
                SummaryError::TranscriptReadWait(error)
            } else {
                SummaryError::Failed(error)
            }
        })?;
    if entries.is_empty() {
        return Ok(None);
    }
    if super::chunk::prints_nothing(&entries) {
        return Err(SummaryError::NothingToShow { until: job.until });
    }
    let prompts = SummaryPrompts::for_context(job.memory_context.as_ref())?;
    // The references the prompt shows are chosen on the summaries' index
    // entries, so only the chosen ones' bodies are read.
    let references = fit::references(
        &job.summaries,
        &prompts,
        &job.session.session,
        job.from,
        db.map(|db| {
            (
                db,
                job.session.harness.as_str(),
                job.session.session.as_str(),
            )
        }),
    )
    .map_err(|error| format!("reading the summaries shown as references: {error}"))?;
    let system = two_pass_system(
        &prompts.system,
        job.language.as_deref(),
        &prompts.categories,
    );
    let carrier = format!("ck-mc:{}", job.session.runner);
    // A runner may host several harnesses with different model support. Route
    // against the same harness that will receive every attempt's child send.
    let child_harness = job.child_harness.as_deref().unwrap_or(&job.session.harness);
    let child_runner = SessionRef::new(&job.session.runner, child_harness, &job.session.session);
    let mut failure: Option<String> = None;
    let mut paid_failure: Option<String> = None;
    let mut person_ending: Option<AccountWait> = None;
    let app = client.own_app_harness();
    let mut app_account_wait = None;
    let mut fresh_app_selections = 0;
    // Every child the run creates is attributed to this session, its agent
    // and its project, before the child's first send.
    let purpose = crate::attribution::Purpose::summary(
        &job.session,
        job.agent_id.as_deref(),
        job.project.as_deref(),
    );
    let attribution = db.map(|db| crate::attribution::Attribution {
        db,
        purpose: &purpose,
        deletion_fence: deletion_fence.as_ref(),
    });
    let mut reselect = Reselect::start(
        client,
        db.map(|db| {
            (
                db,
                WorkKey::summary(&job.session.harness, &job.session.session),
            )
        }),
        SendKind::TurnOne,
        Some(&child_runner),
        job.ask_spend_limit_now,
        deadline,
    )
    .await
    .map_err(SummaryError::AccountWait)?;
    // Keep the spending limit as the reason to show if no other route works.
    let mut spend_limit = reselect.covered_wait().cloned();
    let mut next = None;
    let mut selections_left = 1 + MAX_FALLBACKS;
    while next.is_some() || selections_left > 0 {
        if crate::stop_session::stopping() {
            return Err(stopped_before_next_route(
                paid_failure,
                failure,
                person_ending,
                spend_limit,
            ));
        }
        if tokio::time::Instant::now() >= deadline {
            break;
        }
        let select = reselect.exclusions(routing::summary_select(
            &job.session.runner,
            child_harness,
            &[],
        ));
        let answer = if let Some(answer) = next.take() {
            answer
        } else if let Some(wait) = reselect.covered_wait() {
            selections_left -= 1;
            reselect
                .select_covered(client, select.clone(), wait, deadline)
                .await
                .map_err(SummaryError::AccountWait)?
        } else {
            selections_left -= 1;
            match tokio::time::timeout_at(deadline, client.select(select.clone())).await {
                Ok(Ok(answer)) if tokio::time::Instant::now() < deadline => answer,
                Ok(Ok(_)) | Err(_) => break,
                Ok(Err(error)) if error.code == "tried_out" && app.is_some() => {
                    let wait = AccountWait::own_app_selection(
                        app.expect("a refusal from the app"),
                        &error,
                        SendKind::TurnOne,
                    )
                    .expect("an exhausted app holds the work")
                    .after_app_exhaustion(app_account_wait);
                    return Err(match paid_failure {
                        Some(error) => SummaryError::PaidThenWait { error, wait },
                        None if wait.app_tried_out() => SummaryError::NeverRan(wait),
                        None => SummaryError::AccountWait(wait),
                    });
                }
                Ok(Err(_)) if app_account_wait.is_some() => break,
                Ok(Err(error)) if spend_limit.is_some() && paid_failure.is_none() => {
                    // Routing's own time for the other routes only moves the
                    // next try forward.
                    let now = now_ms();
                    let other = AccountWait::of_routing_unready(&error, SendKind::TurnOne, now)
                        .or_else(|| AccountWait::of_routing(&error, SendKind::TurnOne, now));
                    spend_limit = spend_limit.map(|wait| wait.or_sooner(other));
                    break;
                }
                Ok(Err(error)) => {
                    // Waiting charges no failure, so a fallback refusal must not
                    // erase the route failure that made the fallback necessary.
                    if paid_failure.is_none() && failure.is_none() && person_ending.is_none() {
                        if let Some(wait) = app.and_then(|app| {
                            AccountWait::own_app_selection(app, &error, SendKind::TurnOne)
                        }) {
                            return Err(SummaryError::NeverRan(wait));
                        }
                        if let Some(wait) =
                            AccountWait::of_routing_unready(&error, SendKind::TurnOne, now_ms())
                        {
                            return Err(SummaryError::NeverRan(wait));
                        }
                        if let Some(wait) =
                            AccountWait::of_routing(&error, SendKind::TurnOne, now_ms())
                        {
                            let wait = if selections_left == MAX_FALLBACKS
                                && !crate::stop_session::stopping()
                            {
                                wait.with_initial_select()
                            } else {
                                wait
                            };
                            return Err(SummaryError::AccountWait(AccountWait {
                                no_model: NoModel::of_refusal(&error).map(Box::new),
                                ..wait
                            }));
                        }
                        if let Some(refusal) = NoModel::of_refusal(&error) {
                            return Err(SummaryError::NoModel {
                                error: error.to_string(),
                                refusal,
                            });
                        }
                    }
                    // No route left after a failure: the failure is what to report.
                    return Err(exhausted_routes(
                        paid_failure.or(failure),
                        person_ending,
                        || error.to_string(),
                    ));
                }
            }
        };
        // Include the decision here so the runner's own route log can be matched.
        tracing::info!(target: "mc_module::summary::run",
            session = %job.session.session,
            model = %answer.route.route_key(),
            runner = %job.session.runner,
            %child_harness,
            decision_id = %answer.decision_id,
            "ck-mc: session: summary model was routed"
        );
        let sized = fit::routed_window(&answer, MAX_OUTPUT_TOKENS);
        let target = Target {
            model: routing::model_of(&answer),
            decision_id: answer.decision_id.clone(),
            output_tokens: sized.output_tokens,
            route_key: answer.route.route_key(),
        };
        let scope = job.first_turn_scope();
        let records = db.map(|db| Records {
            db,
            project: &scope,
            carrier: &carrier,
        });
        let mut usage = Vec::new();
        let call = Call {
            target: &target,
            child_harness,
            window: sized.window,
            deadline,
            system: &system,
            prompts: &prompts,
            references: &references,
            keep_child: job.keep_subagents,
            attribution,
        };
        let outcome = Box::pin(summarize_on(
            client,
            job,
            &entries,
            &call,
            records.as_ref(),
            &mut usage,
            telemetry,
        ))
        .await;
        let reported = outcome
            .as_ref()
            .err()
            .map_or(Outcome::Completed, |failure| {
                failure.routing_outcome(!usage.is_empty())
            });
        if !matches!(&outcome, Err(Failure::Payer(_))) {
            settle_route(client, &answer.decision_id, deadline, reported, &usage).await;
        }
        let ran = !usage.is_empty();
        accounting
            .recorded_usage
            .extend(usage.into_iter().map(|(_, counts)| counts));
        let (wait, failed_on_route) = match outcome {
            Ok(None)
                if failure.is_none()
                    && paid_failure.is_none()
                    && (person_ending.is_some()
                        || spend_limit.is_some()
                        || app_account_wait.is_some()) =>
            {
                break;
            }
            Ok(result) => return Ok(result),
            Err(Failure::Payer(exit)) => return Err(SummaryError::Payer(exit)),
            Err(Failure::OutcomeUnknown(error)) => {
                return Err(SummaryError::OutcomeUnknown(with_person_ending(
                    error,
                    person_ending.as_ref(),
                )));
            }
            Err(Failure::NeverRan(wait))
                if app.is_some() && wait.code == "model_unavailable_now" =>
            {
                if fresh_app_selections >= 3 {
                    return Err(SummaryError::NeverRan(wait));
                }
                fresh_app_selections += 1;
                selections_left += 1;
                continue;
            }
            Err(Failure::AccountWait(wait))
                if app.is_some() && matches!(wait.code.as_str(), "limit" | "sign_in") =>
            {
                reselect.exclude(mc_ports::own_app::exclusion_key(&answer));
                app_account_wait = Some(wait.earliest_app_retry(app_account_wait));
                continue;
            }
            Err(Failure::PaidThenWait { error, wait })
                if app.is_some() && matches!(wait.code.as_str(), "limit" | "sign_in") =>
            {
                reselect.exclude(mc_ports::own_app::exclusion_key(&answer));
                app_account_wait = Some(wait.earliest_app_retry(app_account_wait));
                paid_failure = Some(error);
                continue;
            }
            // Sign-in on one provider does not prevent another route from
            // serving the summary. Walk the ordinary fallback ladder first.
            Err(Failure::AccountWait(wait)) if wait.person_ending.is_some() => {
                reselect.exclude(mc_ports::own_app::exclusion_key(&answer));
                person_ending = Some(wait);
                continue;
            }
            Err(Failure::PaidThenWait { error, wait }) if wait.person_ending.is_some() => {
                reselect.exclude(mc_ports::own_app::exclusion_key(&answer));
                paid_failure = Some(error);
                person_ending = Some(wait);
                continue;
            }
            Err(Failure::AccountWait(wait)) if wait.spend_limit().is_some() => {
                selections_left += usize::from(
                    reselect
                        .after_spend_refusal(
                            client,
                            mc_ports::own_app::exclusion_key(&answer),
                            &wait,
                            (!ran).then_some(&child_runner),
                            deadline,
                        )
                        .await
                        .ok_or_else(|| SummaryError::AccountWait(wait.clone()))?,
                );
                spend_limit = Some(wait.or_sooner(spend_limit));
                continue;
            }
            Err(Failure::PaidThenWait { error, wait }) if wait.spend_limit().is_some() => {
                reselect.exclude(mc_ports::own_app::exclusion_key(&answer));
                paid_failure = Some(error);
                spend_limit = Some(wait.or_sooner(spend_limit));
                continue;
            }
            Err(Failure::AccountWait(wait)) if Hold::of(&wait.code).is_some() => {
                return Err(match paid_failure {
                    Some(error) => SummaryError::PaidThenWait { error, wait },
                    None => SummaryError::AccountWait(wait),
                });
            }
            Err(Failure::NeverRan(wait) | Failure::AccountWait(wait)) if wait.app_tried_out() => {
                let wait = wait.after_app_exhaustion(app_account_wait);
                return Err(match paid_failure {
                    Some(error) => SummaryError::PaidThenWait { error, wait },
                    None if wait.app_tried_out() => SummaryError::NeverRan(wait),
                    None => SummaryError::AccountWait(wait),
                });
            }
            Err(Failure::PaidThenWait { error, wait }) if wait.app_tried_out() => {
                let wait = wait.after_app_exhaustion(app_account_wait);
                return Err(SummaryError::PaidThenWait { error, wait });
            }
            Err(Failure::AccountWait(wait)) => (wait, None),
            Err(Failure::NeverRan(wait)) if wait.is_placement_changed() => {
                return Err(SummaryError::NeverRan(wait));
            }
            Err(Failure::NeverRan(wait)) if Hold::of(&wait.code).is_some() => {
                return Err(match paid_failure {
                    Some(error) => SummaryError::PaidThenWait { error, wait },
                    None => SummaryError::NeverRan(wait),
                });
            }
            Err(Failure::NeverRan(wait)) => {
                return Err(paid_failure.map_or(SummaryError::NeverRan(wait), |error| {
                    SummaryError::Failed(with_person_ending(error, person_ending.as_ref()))
                }));
            }
            Err(Failure::PaidThenWait { error, wait }) => (wait, Some(error)),
            Err(Failure::HostRefused(error) | Failure::Uncertain(error)) => {
                return Err(SummaryError::Failed(with_person_ending(
                    error,
                    person_ending.as_ref(),
                )))
            }
            Err(Failure::Stopped(error)) => {
                let error = match *error {
                    SummaryError::StoppedBeforeSend => {
                        return Err(stopped_before_next_route(
                            paid_failure,
                            failure,
                            person_ending,
                            spend_limit,
                        ));
                    }
                    SummaryError::Uncertain(error) => SummaryError::Failed(error),
                    SummaryError::NeverRan(wait) => {
                        paid_failure.map_or(SummaryError::NeverRan(wait), |error| {
                            SummaryError::Failed(with_person_ending(error, person_ending.as_ref()))
                        })
                    }
                    SummaryError::AccountWait(wait) => match paid_failure {
                        Some(error) if wait.refusal.is_some() => SummaryError::PaidThenWait {
                            error: with_person_ending(error, person_ending.as_ref()),
                            wait,
                        },
                        Some(error) => {
                            SummaryError::Failed(with_person_ending(error, person_ending.as_ref()))
                        }
                        None => SummaryError::AccountWait(wait),
                    },
                    error => error,
                };
                return Err(error.interrupted_by_stop());
            }
            Err(Failure::NotSent(error)) => {
                log_model_left(job, &answer, &error);
                reselect.exclude(mc_ports::own_app::exclusion_key(&answer));
                failure = Some(error);
                continue;
            }
            Err(Failure::Failed(error)) => {
                log_model_left(job, &answer, &error);
                reselect.exclude(mc_ports::own_app::exclusion_key(&answer));
                paid_failure = Some(error);
                continue;
            }
        };
        let rerouting = wait.refusal.is_some();
        // A stop cannot ask for another route, but it still leaves the
        // retry/usage bookkeeping from the decisions already taken.
        let selection = if crate::stop_session::stopping() {
            Err(wait)
        } else {
            reselect
                .after_refusal(client, select, &answer, wait, deadline)
                .await
        };
        match selection {
            Ok(answer) => {
                next = Some(answer);
                paid_failure = failed_on_route.or(paid_failure);
            }
            Err(wait) => {
                if reselect.covered_wait().is_some() && wait.spend_limit().is_some() {
                    return Err(SummaryError::AccountWait(wait));
                }
                let wait = match spend_limit {
                    Some(limit) => limit.or_sooner(Some(wait)),
                    None => wait,
                };
                let with_sign_in = |error| with_person_ending(error, person_ending.as_ref());
                return Err(match failed_on_route {
                    Some(error) => SummaryError::PaidThenWait {
                        error: with_sign_in(error),
                        wait,
                    },
                    None => match paid_failure {
                        Some(error) if rerouting => SummaryError::PaidThenWait {
                            error: with_sign_in(error),
                            wait,
                        },
                        Some(error) => SummaryError::Failed(with_sign_in(error)),
                        None => SummaryError::AccountWait(wait),
                    },
                });
            }
        }
    }
    if let Some(wait) = app_account_wait {
        return Err(match paid_failure {
            Some(error) => SummaryError::PaidThenWait { error, wait },
            None => SummaryError::AccountWait(wait),
        });
    }
    match spend_limit {
        // A failure of another model is what the person has to know, and it
        // backs off by itself.
        Some(wait) if paid_failure.is_none() || reselect.covered_wait().is_some() => {
            Err(SummaryError::AccountWait(wait))
        }
        _ => Err(exhausted_routes(
            paid_failure.or(failure),
            person_ending,
            || TIMED_OUT.into(),
        )),
    }
}

/// The next model can cost many times as much, and once it has written the
/// summary nothing else says why it was asked.
fn log_model_left(
    job: &Request,
    answer: &cortexkit_role_routing::select::SelectAnswer,
    error: &str,
) {
    tracing::info!(target: "mc_module::summary::run",
        session = %job.session.session,
        model = %answer.route.route_key(),
        decision_id = %answer.decision_id,
        %error,
        "ck-mc: session: a summary model gave no summary; the next one is asked"
    );
}

fn with_person_ending(mut error: String, wait: Option<&AccountWait>) -> String {
    if let Some(wait) = wait {
        use std::fmt::Write as _;
        let _ = write!(
            error,
            "; another attempt waited for a person ({})",
            wait.code
        );
        if let Some(message) = wait
            .person_ending
            .as_deref()
            .filter(|text| !text.is_empty())
        {
            let _ = write!(error, ": {message}");
        }
    }
    error
}

fn exhausted_routes(
    failure: Option<String>,
    person_ending: Option<AccountWait>,
    fallback_error: impl FnOnce() -> String,
) -> SummaryError {
    match (failure, person_ending) {
        (Some(error), wait) => SummaryError::Failed(with_person_ending(error, wait.as_ref())),
        (None, Some(wait)) => SummaryError::AccountWait(wait),
        (None, None) => SummaryError::Failed(fallback_error()),
    }
}

/// A stop between two routes. A route that a spending limit held back is no
/// failure for the stop to be charged with.
fn stopped_before_next_route(
    paid_failure: Option<String>,
    failure: Option<String>,
    person_ending: Option<AccountWait>,
    spend_limit: Option<AccountWait>,
) -> SummaryError {
    match spend_limit {
        Some(wait) if paid_failure.is_none() => {
            SummaryError::AccountWait(wait).interrupted_by_stop()
        }
        _ => stopped_before_summary_send(paid_failure.or(failure), person_ending),
    }
}

pub(super) fn stopped_before_summary_send(
    earlier_failure: Option<String>,
    person_ending: Option<AccountWait>,
) -> SummaryError {
    let failed = earlier_failure.is_some();
    let error = exhausted_routes(earlier_failure, person_ending, || TIMED_OUT.into());
    if failed {
        error
    } else {
        error.interrupted_by_stop()
    }
}

/// Why a summarizer send, or a whole run, produced no reply.
#[derive(Clone, Debug, PartialEq)]
pub enum SummaryError {
    Payer(super::payer::Exit),
    /// An account is unavailable or the run needs a person. Neither wait
    /// spends a summary attempt or counts against the route.
    AccountWait(AccountWait),
    /// The runner proved the words never ran. Retry after a transient wait,
    /// without spending a summary attempt or blaming the model.
    NeverRan(AccountWait),
    /// Delivery may have happened: reattach to the same send ID instead of
    /// starting another request.
    Uncertain(String),
    /// The runner no longer knows the outcome, so waiting cannot recover it.
    OutcomeUnknown(String),
    /// A session stop reached the stage before it issued this send.
    StoppedBeforeSend,
    /// The input was built for a memory pack the recipient no longer runs.
    PackChanged,
    /// A person permanently deleted material the side chat was working from.
    InputDeleted,
    /// The stop ended this wait. The inner error carries deadline bookkeeping,
    /// not a failure read from the runner.
    SessionStopped(Box<SummaryError>),
    /// The run reached a wait after a send used the model.
    PaidThenWait {
        error: String,
        wait: AccountWait,
    },
    /// Routing had no model for the summary before any was asked, and named
    /// no time to wait for. It counts as any other failure.
    NoModel {
        error: String,
        refusal: NoModel,
    },
    /// Any other failure, as text.
    Failed(String),
    /// The transcript read failed with a retry time. The wait is already logged.
    TranscriptReadWait(String),
    /// The runner refused the send but said a short retry could succeed.
    /// `unsent` is the refusal's code when it proves that nothing was sent.
    RetryableSend {
        error: String,
        floor: Duration,
        unsent: Option<String>,
    },
    /// An ended run with the runner's structured failure and reason.
    RunFailed(RunFailure),
    /// The messages before `until` were read, but none has a line that a
    /// summarizer sees, such as an answer that only says "sent". No model was
    /// asked, and asking again changes nothing until there are new messages.
    NothingToShow {
        until: u64,
    },
}

impl std::fmt::Display for SummaryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Payer(exit) => exit.fmt(f),
            Self::NeverRan(wait) => write!(f, "{}: the {} never ran", wait.code, wait.send.name()),
            Self::AccountWait(wait) if wait.person_ending.is_some() => write!(
                f,
                "{}: the {} waits for a person until {} ms since the epoch: {}",
                wait.code,
                wait.send.name(),
                wait.until_ms,
                wait.person_ending.as_deref().unwrap_or_default()
            ),
            Self::AccountWait(wait) if wait.spend_limit().is_some() => write!(
                f,
                "{}: a spending limit holds the {} back; it is tried again at {} ms since the epoch",
                wait.code,
                wait.send.name(),
                wait.until_ms
            ),
            Self::AccountWait(wait) => write!(
                f,
                "{}: the {} waits for an account until {} ms since the epoch",
                wait.code,
                wait.send.name(),
                wait.until_ms
            ),
            Self::Failed(error)
            | Self::TranscriptReadWait(error)
            | Self::Uncertain(error)
            | Self::OutcomeUnknown(error)
            | Self::PaidThenWait { error, .. }
            | Self::NoModel { error, .. }
            | Self::RetryableSend { error, .. } => f.write_str(error),
            Self::RunFailed(error) => error.fmt(f),
            Self::StoppedBeforeSend => f.write_str("the session stopped before the send"),
            Self::PackChanged => f.write_str("pack changed"),
            Self::InputDeleted => f.write_str("summary input was deleted"),
            Self::SessionStopped(_) => f.write_str("the session stopped the summary"),
            Self::NothingToShow { .. } => {
                f.write_str("the messages hold nothing for a summarizer to read")
            }
        }
    }
}

impl SummaryError {
    pub(super) fn interrupted_by_stop(self) -> Self {
        Self::SessionStopped(Box::new(self))
    }

    pub fn is_stopped(&self) -> bool {
        matches!(self, Self::StoppedBeforeSend | Self::SessionStopped(_))
    }

    /// A stopped wait can carry the real reason the summary ended. A
    /// permanent deletion is not a request from the person to stop the chat.
    pub fn input_deleted(&self) -> bool {
        match self {
            Self::InputDeleted => true,
            Self::SessionStopped(error) => error.input_deleted(),
            _ => false,
        }
    }

    pub(crate) fn split_stop(self) -> (Self, bool) {
        match self {
            Self::SessionStopped(error) => (*error, true),
            error => (error, false),
        }
    }

    pub(super) fn bookkeeping(&self) -> &Self {
        match self {
            Self::SessionStopped(error) => error,
            error => error,
        }
    }

    /// Set when the run ended because routing had no model for it. A run that
    /// asked a model and then found no other ended because of that model. A
    /// person's own app is different: it says `tried_out` only after every
    /// model of the round was asked, so that is why the chat waits.
    pub fn no_model(&self) -> Option<&NoModel> {
        match self.bookkeeping() {
            Self::AccountWait(wait) | Self::NeverRan(wait) => wait.no_model.as_deref(),
            Self::PaidThenWait { wait, .. } if wait.app_tried_out() => wait.no_model.as_deref(),
            Self::NoModel { refusal, .. } => Some(refusal),
            _ => None,
        }
    }

    pub(super) fn hold(&self) -> Option<Hold> {
        match self.bookkeeping() {
            Self::NeverRan(wait) | Self::AccountWait(wait) | Self::PaidThenWait { wait, .. } => {
                Hold::of(&wait.code)
            }
            _ => None,
        }
    }

    pub fn retry_delay(&self, retry: usize) -> Option<Duration> {
        if retry >= MAX_RETRIES {
            return None;
        }
        let floor = match self {
            Self::RetryableSend { floor, .. } => *floor,
            Self::RunFailed(failure) => {
                let error = failure.policy_error()?;
                if app_failure(error) && error.provider_code == "overloaded" {
                    return Some(backoff(retry));
                }
                if error.class != "transient" {
                    return None;
                }
                retry_floor(error.retry_after_secs)?
            }
            _ => return None,
        };
        Some(backoff(retry).max(floor))
    }

    pub fn run_policy_error(&self) -> Option<&RunError> {
        match self {
            Self::RunFailed(failure) => failure.policy_error(),
            _ => None,
        }
    }

    /// These endings are not permission to ask the same question elsewhere.
    pub fn own_app_terminal(&self) -> bool {
        self.own_app_cancelled()
            || self
                .run_policy_error()
                .is_some_and(|error| app_failure(error) && error.provider_code == "task_id_reuse")
    }

    pub fn own_app_cancelled(&self) -> bool {
        matches!(self, Self::RunFailed(failure) if failure.state == states::CANCELLED
            && failure.reason.as_deref() == Some("own_app_ended"))
    }
}

fn app_failure(error: &RunError) -> bool {
    matches!(
        error.class.as_str(),
        mc_ports::own_app::FAILED_CLASS | mc_ports::own_app::NEVER_STARTED
    )
}

#[derive(Clone, Debug, PartialEq)]
pub struct RunFailure {
    pub state: String,
    error: Option<Box<RunError>>,
    reason: Option<String>,
}

impl RunFailure {
    fn policy_error(&self) -> Option<&RunError> {
        if self.state != states::ERROR {
            return None;
        }
        self.error.as_deref()
    }

    fn message(&self) -> &str {
        self.error.as_deref().map_or("", |error| &error.message)
    }

    fn detail(&self) -> std::borrow::Cow<'_, str> {
        let message = self.message();
        match (message.is_empty(), self.reason.as_deref()) {
            (true, reason) => reason.unwrap_or("no reason given").into(),
            (false, Some(reason)) => format!("{message} (reason: {reason})").into(),
            (false, None) => message.into(),
        }
    }
}

impl std::fmt::Display for RunFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the run ended {}: {}", self.state, self.detail())
    }
}

impl From<String> for SummaryError {
    fn from(error: String) -> Self {
        Self::Failed(error)
    }
}

impl From<&str> for SummaryError {
    fn from(error: &str) -> Self {
        Self::Failed(error.to_owned())
    }
}

/// Why one model did not produce a summary.
pub enum Failure {
    Payer(super::payer::Exit),
    /// Nothing was sent to the model.
    NotSent(String),
    /// The model was asked and did not give a valid summary.
    Failed(String),
    /// The runner holds summarizer sends back until an account has room.
    AccountWait(AccountWait),
    /// The runner retired the send or could not hand its words to the host.
    NeverRan(AccountWait),
    HostRefused(String),
    Uncertain(String),
    OutcomeUnknown(String),
    Stopped(Box<SummaryError>),
    PaidThenWait {
        error: String,
        wait: AccountWait,
    },
}

impl Failure {
    pub fn routing_outcome(&self, has_usage: bool) -> Outcome {
        match self {
            // An unavailable account, a person-owned wait or a prompt that
            // never reached its host says nothing against the route.
            Self::Payer(_)
            | Self::NotSent(_)
            | Self::AccountWait(_)
            | Self::NeverRan(_)
            | Self::HostRefused(_)
            | Self::Stopped(_) => Outcome::Cancelled,
            Self::Uncertain(_) | Self::OutcomeUnknown(_) if !has_usage => Outcome::Cancelled,
            Self::Failed(_)
            | Self::Uncertain(_)
            | Self::OutcomeUnknown(_)
            | Self::PaidThenWait { .. } => Outcome::Failed,
        }
    }
}

pub async fn settle_route<C: Router>(
    client: &C,
    decision_id: &str,
    deadline: tokio::time::Instant,
    outcome: Outcome,
    usage: &[(String, StepUsage)],
) {
    // Give the active route one bounded settlement even at expiry.
    let report_deadline =
        (deadline + 3 * CLEANUP_GRACE).min(tokio::time::Instant::now() + CLEANUP_GRACE);
    let _ = tokio::time::timeout_at(
        report_deadline,
        routing::report_runs(client, decision_id, outcome, usage),
    )
    .await;
}

/// [`settle_route`] for a run that another module process may already have
/// reported with the same reports: the refusals routing answered, if any.
/// A report that is already counted comes back as a duplicate, not refused.
pub(super) async fn settle_route_answered<C: Router>(
    client: &C,
    decision_id: &str,
    deadline: tokio::time::Instant,
    outcome: Outcome,
    usage: &[(String, StepUsage)],
) -> Vec<routing::RouteError> {
    let report_deadline =
        (deadline + 3 * CLEANUP_GRACE).min(tokio::time::Instant::now() + CLEANUP_GRACE);
    let mut refusals = Vec::new();
    let _ = tokio::time::timeout_at(report_deadline, async {
        for request in routing::run_reports(decision_id, outcome, usage) {
            if let Err(refusal) = client.report_answer(request).await {
                refusals.push(refusal);
            }
        }
    })
    .await;
    refusals
}

impl From<SummaryError> for Failure {
    fn from(error: SummaryError) -> Self {
        match error {
            SummaryError::Payer(exit) => Self::Payer(exit),
            SummaryError::AccountWait(wait) => Self::AccountWait(wait),
            SummaryError::NeverRan(wait) => Self::NeverRan(wait),
            SummaryError::Failed(error)
            | SummaryError::TranscriptReadWait(error)
            | SummaryError::NoModel { error, .. }
            | SummaryError::RetryableSend { error, .. } => Self::Failed(error),
            SummaryError::RunFailed(error) => Self::Failed(error.to_string()),
            // Known before any send, so no send ends with it.
            SummaryError::NothingToShow { .. } => Self::Failed(error.to_string()),
            SummaryError::Uncertain(error) => Self::Uncertain(error),
            SummaryError::OutcomeUnknown(error) => Self::OutcomeUnknown(error),
            SummaryError::StoppedBeforeSend
            | SummaryError::PackChanged
            | SummaryError::InputDeleted => Self::Stopped(Box::new(error)),
            SummaryError::SessionStopped(error) => Self::Stopped(error),
            SummaryError::PaidThenWait { error, wait } => Self::PaidThenWait { error, wait },
        }
    }
}

/// How one model is asked.
pub struct Call<'a> {
    pub target: &'a Target,
    pub child_harness: &'a str,
    pub window: fit::Window,
    pub deadline: tokio::time::Instant,
    /// The system prompt, language directive included.
    pub system: &'a str,
    /// The profile texts the system prompt came from.
    pub prompts: &'a Arc<SummaryPrompts>,
    /// The earlier summaries the prompt shows as references.
    pub references: &'a [ReferenceCompartment],
    /// Keep the children this model is asked in ([`Model::keep_child`]).
    pub keep_child: bool,
    /// Where the children this model is asked in are attributed.
    pub attribution: Option<crate::attribution::Attribution<'a>>,
}

impl Call<'_> {
    pub fn first_model(&self) -> Model<'_> {
        Model {
            model: &self.target.model,
            decision_id: &self.target.decision_id,
            output_tokens: self.target.output_tokens,
            system: self.system,
            deadline: self.deadline,
            continuation: false,
            creates_child: true,
            keep_child: self.keep_child,
            send: SendKind::TurnOne,
            // The second turn follows within seconds and reuses the cache this
            // send writes.
            cache_ttl: cortexkit_role_llm_runner::cache::Ttl::Short,
            plan: None,
            attribution: self.attribution,
        }
    }
}

/// Where a run keeps the plugin's send and publication records.
struct Records<'a> {
    db: &'a ContextDb,
    project: &'a str,
    carrier: &'a str,
}

/// The marker an oversized chunk ends with, as in the plugin.
const TRUNCATION_MARKER: &str =
    "\n[… tokens truncated by Magic Context to fit the historian window …]";

/// `text` cut to fit `budget` tokens with [`TRUNCATION_MARKER`] after it, as
/// the plugin's `truncateHistorianInputIfNeeded`: a single message larger
/// than the whole budget is summarized from its start.
pub(super) fn truncate_to(text: &str, budget: u64, counter: crate::count::Counter) -> String {
    let tokens = |text: &str| counter.count(text);
    if tokens(text) <= budget {
        return text.to_owned();
    }
    let boundaries: Vec<usize> = text
        .char_indices()
        .map(|(at, _)| at)
        .chain([text.len()])
        .collect();
    let (mut lo, mut hi, mut best) = (0usize, boundaries.len() - 1, 0usize);
    while lo <= hi {
        let mid = (lo + hi) / 2;
        if tokens(&format!("{}{TRUNCATION_MARKER}", &text[..boundaries[mid]])) <= budget {
            best = mid;
            lo = mid + 1;
        } else if mid == 0 {
            break;
        } else {
            hi = mid - 1;
        }
    }
    format!("{}{TRUNCATION_MARKER}", &text[..boundaries[best]])
}

pub struct BuiltTurnOne {
    pub chunk: chunk::Chunk,
    pub input: String,
    pub prompt: String,
    /// The token budget the chunk's text was cut to.
    chunk_tokens: u64,
}

/// Appended to a first turn's prompt when its chunk marks words spoken
/// during an ongoing turn.
const MID_TURN_NOTE: &str = "\n\n`U (mid-turn):` marks words the person spoke during an ongoing turn. Include them in the preceding compartment: do not start a compartment or set `<unprocessed_from>` at that message unless it is the first message in this chunk.";

/// The identity of a first turn's question: a sha256 over exactly what the
/// runner is sent that shapes the answer, and the options the answer is
/// validated with. `prompt` is the complete fitted first-turn prompt and
/// `params` the summarizer parameters sent beside it ([`run_params`]: the
/// model, the system prompt, the output limit, the temperature, the steps
/// and the tools). The send's id, the routing decision, the session class,
/// the cache and retention policies only say how the runner keeps and bills
/// the run, so they are left out. The sending process records it with the
/// run's id; a later process that follows the run rebuilds the same send
/// ([`rebuild_turn_one`]) and uses the answer only when the identities agree
/// ([`super::follow`]).
pub(super) fn send_identity(
    prompt: &str,
    params: &Map<String, Value>,
    mut options: ValidateOptions,
) -> String {
    use sha2::{Digest, Sha256};
    // The offset numbers the session's summaries; it is not part of the
    // question.
    options.sequence_offset = 0;
    let mut digest = Sha256::new();
    for part in [
        prompt.as_bytes().to_vec(),
        serde_json::to_vec(params).expect("parameters serialize"),
        serde_json::to_vec(&options).expect("options serialize"),
    ] {
        // Each part is preceded by its length, so no two different sends
        // hash the same bytes.
        digest.update((part.len() as u64).to_be_bytes());
        digest.update(&part);
    }
    format!("{:x}", digest.finalize())
}

/// What a first turn's send record says about how it was asked, which a
/// later process needs to build the same send again.
#[derive(Clone, Copy)]
pub(super) struct Recorded<'a> {
    /// The child the turn ran in.
    pub child: &'a Child,
    pub model: &'a ModelRef,
    pub decision_id: &'a str,
    pub route_key: &'a str,
    pub output_tokens: u64,
    pub window: fit::Window,
    /// What the send carried that the store cannot give back.
    pub sent: &'a turn_one::Sent,
}

/// A first turn built again by a later process.
pub(super) struct RebuiltTurnOne {
    pub chunk: chunk::Chunk,
    /// The chunk's text as the prompt carries it.
    pub input: String,
    /// [`send_identity`] of the send this build makes from the same store.
    pub identity: String,
}

/// The first turn this build would send for `job` over `entries` with the
/// model, limits and send details `recorded` names, built by the same code a
/// send uses ([`build_turn_one`], [`run_params`]) and nothing sent. It asks
/// the runner nothing: what the send learned from the runner is recorded.
/// The references are read from `db` as they are now. `Ok(None)` when the
/// entries make no chunk; `Err` names why no prompt could be built.
pub(super) fn rebuild_turn_one(
    db: &ContextDb,
    job: &Request,
    entries: &[cortexkit_role_compaction::read::Entry],
    recorded: Recorded<'_>,
    prompts: &Arc<SummaryPrompts>,
) -> Result<Option<RebuiltTurnOne>, String> {
    let references = fit::references(
        &job.summaries,
        prompts,
        &job.session.session,
        job.from,
        Some((
            db,
            job.session.harness.as_str(),
            job.session.session.as_str(),
        )),
    )?;
    let system = two_pass_system(
        &prompts.system,
        job.language.as_deref(),
        &prompts.categories,
    );
    let target = Target {
        model: recorded.model.clone(),
        decision_id: recorded.decision_id.to_owned(),
        output_tokens: recorded.output_tokens,
        route_key: recorded.route_key.to_owned(),
    };
    let call = Call {
        target: &target,
        child_harness: &recorded.child.session.harness,
        window: recorded.window,
        deadline: tokio::time::Instant::now() + RUN_TIMEOUT,
        system: &system,
        prompts,
        references: &references,
        keep_child: job.keep_subagents,
        attribution: None,
    };
    let built = match build_turn_one(job, entries, &call) {
        Ok(Some(built)) => built,
        Ok(None) => return Ok(None),
        Err(Failure::NotSent(error)) => return Err(error),
        Err(_) => return Err("the prompt could not be built".into()),
    };
    let mut params = run_params_with(
        &call.first_model(),
        recorded.sent.temperature.clone().map(Value::Number),
    );
    if recorded.sent.tools_removed {
        // A resend after a proven non-delivery leaves the tool list out, as
        // the send path does.
        params.remove("tools");
    }
    let (_, options) = validation_inputs(job, &built.chunk);
    Ok(Some(RebuiltTurnOne {
        identity: send_identity(&built.prompt, &params, options),
        chunk: built.chunk,
        input: built.input,
    }))
}

/// Build the first turn before any send or publication can take place.
pub fn build_turn_one(
    job: &Request,
    entries: &[cortexkit_role_compaction::read::Entry],
    call: &Call<'_>,
) -> Result<Option<BuiltTurnOne>, Failure> {
    // A quarter of the routed model's window. Exact vocabularies use that
    // budget directly; estimates convert it with the prose/tool calibration.
    let window = call.window;
    let requested = ((window.context_window as f64 * CHUNK_SHARE).round() as u64)
        .clamp(CHUNK_MIN_TOKENS, CHUNK_MAX_TOKENS);
    let requested = window.counter.local_budget(requested as f64) as u64;
    build_turn_one_with_budget(job, entries, call, requested)
}

pub fn build_turn_one_with_budget(
    job: &Request,
    entries: &[cortexkit_role_compaction::read::Entry],
    call: &Call<'_>,
    requested: u64,
) -> Result<Option<BuiltTurnOne>, Failure> {
    let (target, window, system) = (call.target, call.window, call.system);
    // Facts carry anchors only when memory is on: with memory off the
    // prompt asks for none.
    let anchored = job.extracts_facts();
    let fitted = fit::fit(&fit::Input {
        session_id: &job.session.session,
        chunk_start: job.from,
        last_ordinal: job.until.saturating_sub(1).max(job.from),
        references: call.references,
        // The first turn shows no memories: the second turn compares the
        // facts with them.
        memories: &[],
        memory_enabled: anchored,
        user_observations_requested: job.extracts_observations(),
        anchored_facts: anchored,
        system_prompt: system,
        prompts: call.prompts,
        windows: &[window],
        output_cap: target.output_tokens,
        requested_chunk_tokens: requested,
    })
    .map_err(Failure::NotSent)?;
    // Each message is printed on a line of its own, so a fact's anchor can
    // cite exactly the lines that state it.
    let Some(chunk) = chunk::build_with(
        entries,
        fitted.chunk_tokens,
        chunk::Lines::PerMessage,
        window.counter,
    ) else {
        return Ok(None);
    };
    // The first message is always taken, even past the budget.
    let input = truncate_to(&chunk.input, fitted.chunk_tokens, window.counter);
    let prompt = build_compartment_agent_prompt(&CompartmentPromptInputs {
        seed_examples: &fitted.seed_examples,
        session_references: &fitted.session_references,
        project_memory: &fitted.project_memory,
        input_source: &input,
        memory_enabled: anchored,
        user_observations_requested: job.extracts_observations(),
        extraction_free: false,
        anchored_facts: anchored,
        turn_one_instruction: &call.prompts.turn_one,
    });
    let mut prompt = format!("{prompt}\n\n{}", turn_one::FORMAT_INSTRUCTION);
    if chunk.marks_mid_turn {
        prompt.push_str(MID_TURN_NOTE);
    }
    Ok(Some(BuiltTurnOne {
        chunk,
        input,
        prompt,
        chunk_tokens: fitted.chunk_tokens,
    }))
}

/// Summarize on one model: fit the prompt to its window and ask. The prompt
/// is checked against the model's window right before it is sent. `usage`
/// adds up what every call reported. With `records`, the send is recorded
/// before it goes out and the result carries its publication.
async fn summarize_on<C: RunnerClient>(
    client: &C,
    job: &Request,
    entries: &[cortexkit_role_compaction::read::Entry],
    call: &Call<'_>,
    records: Option<&Records<'_>>,
    usage: &mut Vec<(String, StepUsage)>,
    telemetry: Option<&super::telemetry::Record>,
) -> Result<Option<Summarized>, Failure> {
    let (target, window, system) = (call.target, call.window, call.system);
    let Some(BuiltTurnOne {
        chunk,
        input,
        prompt,
        chunk_tokens,
    }) = build_turn_one(job, entries, call)?
    else {
        return Ok(None);
    };
    if let Some(telemetry) = telemetry {
        telemetry.chunk(
            chunk.validation.start_index,
            chunk.validation.end_index,
            chunk.messages,
            &input,
        );
    }
    // The model is part of the child's name, so a fallback model never
    // continues another model's conversation. Routing mints a new decision
    // id on every select, so a later pass over the same messages names a new
    // child; a repeated id would reuse this send id and is not handled here.
    let range = format!(
        "{}-{}:{}",
        chunk.validation.start_index, chunk.validation.end_index, target.decision_id
    );
    if !window.admits(target.output_tokens, system, &prompt) {
        return Err(Failure::NotSent(
            "prompt_over_window: the summarizer prompt does not fit the model".into(),
        ));
    }
    if tokio::time::Instant::now() >= call.deadline {
        return Err(Failure::NotSent(TIMED_OUT.into()));
    }
    let label = format!("{range}:turn-one");
    let chunk_range = (chunk.validation.start_index, chunk.validation.end_index);
    // The second turn fits its prompt beside these, and a later module
    // process that follows this run needs them without the prompt.
    let (system_tokens, prompt_tokens) = match records {
        Some(_) => (window.counter.count(system), window.counter.count(&prompt)),
        None => (0, 0),
    };
    let send = match records {
        Some(records) => {
            let shape = turn_one::Shape {
                payer: job.payer.clone(),
                chunk_tokens,
                has_more: chunk.has_more,
                emergency: job.emergency,
                force_keep_last_compartment: job.force_keep_last_compartment,
                memory_enabled: job.extracts_facts(),
                auto_promote: job.auto_promote,
                route_key: target.route_key.clone(),
                child_harness: call.child_harness.to_owned(),
                context_window: window.context_window,
                output_tokens: target.output_tokens,
                service_tier: target.model.service_tier.clone(),
                system_tokens,
                prompt_tokens,
                memory_pack: call.prompts.categories.pack().map(str::to_owned),
                memory_pack_digest: Some(call.prompts.digest.clone()),
                source_digest: turn_one::source_digest(entries, chunk_range.0, chunk_range.1),
                until: job.until,
                wrapup: job.trigger == Some("wrapup"),
                floor_lift: job.floor_lift.clone(),
            };
            Some(
                records
                    .db
                    .with_connection(|conn| {
                        turn_one::allocate_for_owner(
                            conn,
                            &turn_one::SendInput {
                                project: records.project,
                                session: &job.session.session,
                                harness: &job.session.harness,
                                carrier: records.carrier,
                                chunk: chunk_range,
                                model: target.model_json(),
                                child: &child_name(&job.session.session, &label, 0),
                                shape: &shape,
                            },
                            now_ms(),
                            job.own_agent(),
                            Some(job.newest_at_send),
                        )
                    })
                    .map_err(|error| Failure::NotSent(format!("recording the send: {error}")))?,
            )
        }
        None => None,
    };
    let dispatch = send
        .as_ref()
        .zip(records)
        .map(|(send, records)| turn_one::Dispatch {
            db: records.db,
            stage_key: &send.stage_key,
            options: validation_inputs(job, &chunk).1,
            newest_at_send: job.newest_at_send,
        });
    // A run this process waited for and could not use is given up here, so
    // no later module process follows it again.
    let release = || {
        if let Some(dispatch) = &dispatch {
            if let Err(error) = dispatch
                .db
                .with_connection(|conn| turn_one::supersede(conn, dispatch.stage_key))
            {
                tracing::warn!(target: "mc_module::summary::run",
                    stage = %dispatch.stage_key,
                    %error,
                    "ck-mc: historian: giving up a first turn's send record failed"
                );
            }
        }
    };
    let (reply, answered_in) = match attempt(
        client,
        job,
        &label,
        &prompt,
        call,
        usage,
        telemetry,
        dispatch.as_ref(),
    )
    .await
    {
        Ok(answered) => answered,
        Err(Failure::Payer(exit)) => {
            super::follow::save_payer_exit(
                records.map(|records| records.db),
                dispatch.as_ref().map(|dispatch| dispatch.stage_key),
                &job.session,
                &exit,
                job.newest_at_send,
            )
            .await;
            return Err(Failure::Payer(exit));
        }
        Err(failure)
            if matches!(&failure, Failure::OutcomeUnknown(_))
                || matches!(&failure, Failure::Stopped(error) if matches!(**error, SummaryError::OutcomeUnknown(_))) =>
        {
            if let Some(dispatch) = &dispatch {
                super::follow::save_lost_send(
                    dispatch.db,
                    dispatch.stage_key,
                    &job.session,
                    job.newest_at_send,
                    job.trigger == Some("wrapup"),
                )
                .await;
            }
            return Err(failure);
        }
        Err(failure) => {
            release();
            return Err(failure);
        }
    };
    let asked = Asked {
        child: answered_in,
        model: target.model.clone(),
        decision_id: target.decision_id.clone(),
        output_tokens: target.output_tokens,
        window,
        system_tokens,
        prompt_tokens,
        prompts: call.prompts,
        keep_child: call.keep_child,
    };
    let child = asked.child.clone();
    let project = records.map(|records| records.project);
    // An invalid reply fails this model; the run moves on to the next one.
    match use_reply(
        job,
        entries,
        &chunk,
        &input,
        &reply,
        asked,
        send.clone(),
        project,
        telemetry,
    ) {
        Ok(summarized) => Ok(Some(summarized)),
        Err(error) => {
            release();
            client.child_done(&child).await;
            Err(Failure::Failed(format!("invalid turn-one reply: {error}")))
        }
    }
}

/// How a first turn was asked: what its publication and its second turn
/// need besides the reply.
pub(super) struct Asked<'a> {
    /// The child that answered.
    pub child: Child,
    pub model: ModelRef,
    pub decision_id: String,
    pub output_tokens: u64,
    pub window: fit::Window,
    /// The system prompt and the first-turn prompt, counted; zero without a
    /// send record, when no second turn follows.
    pub system_tokens: u64,
    pub prompt_tokens: u64,
    pub prompts: &'a Arc<SummaryPrompts>,
    pub keep_child: bool,
}

/// Check a first turn's reply against its chunk and build what is
/// published: its summaries, the publication its send record names, and the
/// conversation its second turn continues. The same for a reply this
/// process waited for and for one it follows after a restart
/// ([`super::follow`]). `Err` names why the reply is invalid.
#[allow(clippy::too_many_arguments)]
pub(super) fn use_reply(
    job: &Request,
    entries: &[cortexkit_role_compaction::read::Entry],
    chunk: &chunk::Chunk,
    input: &str,
    reply: &str,
    asked: Asked<'_>,
    send: Option<turn_one::Send>,
    project: Option<&str>,
    telemetry: Option<&super::telemetry::Record>,
) -> Result<Summarized, String> {
    let anchored =
        job.extracts_facts() && project != Some(crate::memory_levels::SUMMARY_ONLY_STAGE_KEY);
    let (prior, options) = validation_inputs(job, chunk);
    let hashes = super::hashes::by_ordinal(entries);
    let mut validated = turn_one::parse_reply_for_model(reply, Some(&asked.model.model))
        .ok_or_else(|| "the reply is not a turn-one JSON envelope".to_owned())
        .and_then(|xml| {
            validate_historian_output_for_run(
                &xml,
                &chunk.validation,
                &prior,
                options,
                send.as_ref(),
                &asked.prompts.categories,
            )
            .map_err(|error| error.message)
        })
        .inspect_err(|_| {
            if let Some(telemetry) = telemetry {
                telemetry.invalid_reply();
            }
        })?;
    super::hashes::sanitize(&mut validated.compartments, &hashes);
    if !anchored || !job.extracts_observations() {
        // The request asked for no observations, but a reply can carry them
        // anyway. With memory admissions off (memory switched off, or the
        // session's memory pack refused), or with the review of what is
        // known about the person switched off, the session stores nothing
        // about the person, so they go before anything is published.
        validated.user_observations.clear();
    }
    if !anchored {
        // A session whose memory pack was refused keeps no primer candidate
        // either: a stored candidate is input the nightly primer tasks recall
        // and promote later, and nothing of the session's memory is kept
        // under a pack it may not write with. A session whose memory the
        // person switched off keeps them, as it always did: that setting
        // stops memories and observations, not the project's primers. The
        // reply's events stay with its summaries in both: they are part of
        // the session's own history, and a project whose pack is refused runs
        // no nightly task that reads them.
        if job
            .memory_context
            .as_ref()
            .and_then(crate::memory_categories::refusal)
            .is_some()
        {
            validated.primer_candidates.clear();
        }
    }
    if project == Some(crate::memory_levels::SUMMARY_ONLY_STAGE_KEY) {
        validated.facts.clear();
        validated.primer_candidates.clear();
    }
    let publication = send
        .clone()
        .zip(project)
        .map(|(send, project)| turn_one::Publication {
            send,
            project: project.to_owned(),
            session: job.session.session.clone(),
            blocks: if anchored {
                chunk::blocks_sent(chunk, input)
                    .into_iter()
                    .cloned()
                    .collect()
            } else {
                Vec::new()
            },
            candidates: if anchored {
                validated.facts.clone()
            } else {
                Vec::new()
            },
        });
    let child = asked.child.session.clone();
    let window = asked.window;
    let continuation = send.as_ref().filter(|_| anchored).map(|send| Continuation {
        telemetry: None,
        child: asked.child,
        model: asked.model,
        decision_id: asked.decision_id,
        output_tokens: asked.output_tokens,
        history: Some(fit::ContinuationWindow {
            window,
            system_tokens: asked.system_tokens,
            history_tokens: asked
                .prompt_tokens
                .saturating_add(window.counter.count(reply)),
        }),
        language: job.language.clone(),
        publication_id: send.publication_id.clone(),
        prompts: asked.prompts.clone(),
        keep_child: asked.keep_child,
    });
    let mut source = PublicationSource::new(job.from, validated.unprocessed_from, entries);
    source.child = Some(child);
    Ok(Summarized {
        telemetry: None,
        validated,
        source,
        publication,
        continuation,
    })
}

pub fn validation_inputs(
    job: &Request,
    chunk: &chunk::Chunk,
) -> (Vec<StoredCompartmentRange>, ValidateOptions) {
    let prior = job
        .summaries
        .iter()
        .map(|summary| StoredCompartmentRange {
            start_message: summary.start_message as u64,
            end_message: summary.end_message as u64,
        })
        .collect();
    let options = ValidateOptions {
        sequence_offset: job
            .summaries
            .last()
            .map_or(0, |summary| summary.sequence as u64 + 1),
        memory_enabled: job.extracts_facts(),
        auto_promote: job.auto_promote,
        in_emergency: job.emergency,
        force_keep_last_compartment: job.force_keep_last_compartment && !chunk.has_more,
    };
    (prior, options)
}

/// The child session of attempt `retry` of the call `label` names.
fn child_name(parent: &str, label: &str, retry: usize) -> String {
    if retry == 0 {
        format!("{parent}:{CHILD}:{label}")
    } else {
        format!("{parent}:{CHILD}:{label}:retry{retry}")
    }
}

pub(super) fn summary_run_id(child: &str) -> &str {
    child
        .rsplit_once(":retry")
        .filter(|(_, n)| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        .map_or(child, |(root, _)| root)
}

pub fn now_ms() -> i64 {
    super::account_wait::now_ms()
}

pub(super) struct FirstTurn<'a> {
    pub owner: &'a SessionRef,
    pub child_harness: &'a str,
    pub project_root: Option<&'a str>,
    pub payer: &'a crate::client::Payer,
    pub payer_replacement: bool,
    pub label: &'a str,
    pub how: Model<'a>,
}

#[allow(clippy::too_many_arguments)]
async fn attempt<C: RunnerClient>(
    client: &C,
    job: &Request,
    label: &str,
    prompt: &str,
    call: &Call<'_>,
    usage: &mut Vec<(String, StepUsage)>,
    telemetry: Option<&super::telemetry::Record>,
    dispatch: Option<&turn_one::Dispatch<'_>>,
) -> Result<(String, Child), Failure> {
    let first = FirstTurn {
        owner: &job.session,
        child_harness: call.child_harness,
        project_root: job.project_root.as_deref(),
        payer: &job.payer,
        payer_replacement: job.payer_replacement,
        label,
        how: call.first_model(),
    };
    Box::pin(attempt_first_turn(
        client,
        &first,
        prompt,
        usage,
        telemetry.map(|record| (record, super::telemetry::Pass::One)),
        None,
        dispatch,
    ))
    .await
}

/// One summarizer call in the child `label` names, with retries for
/// transient provider errors. Returns the reply's text and the child that
/// answered.
pub(super) async fn attempt_first_turn<C: RunnerClient>(
    client: &C,
    first: &FirstTurn<'_>,
    prompt: &str,
    usage: &mut Vec<(String, StepUsage)>,
    telemetry: Option<(&super::telemetry::Record, super::telemetry::Pass)>,
    mut accepted_send: Option<&mut bool>,
    dispatch: Option<&turn_one::Dispatch<'_>>,
) -> Result<(String, Child), Failure> {
    let how = &first.how;
    let app_stretch = how.send == SendKind::Stretch && client.own_app_harness().is_some();
    let mut retry = 0;
    let mut paid_failure = None;
    let mut retry_error = None;
    let mut ended_failure = None;
    let mut payer_retry = first.payer_replacement;
    let wait_after_retry = |paid: Option<String>, wait, never_ran| match paid {
        Some(error) => Failure::PaidThenWait { error, wait },
        None if never_ran => Failure::NeverRan(wait),
        None => Failure::AccountWait(wait),
    };
    loop {
        if crate::stop_session::stopping() {
            return Err(retry_error.or(paid_failure).map_or_else(
                || Failure::from(SummaryError::StoppedBeforeSend),
                Failure::Failed,
            ));
        }
        if tokio::time::Instant::now() >= how.deadline {
            return Err(Failure::Failed(
                paid_failure.unwrap_or_else(|| TIMED_OUT.into()),
            ));
        }
        let payer_label;
        let label = if payer_retry {
            payer_label = format!("{}:payer", first.label);
            payer_label.as_str()
        } else {
            first.label
        };
        let child = Child {
            session: SessionRef::new(
                first.owner.runner.clone(),
                first.child_harness,
                child_name(&first.owner.session, label, retry),
            ),
            project_root: first.project_root.map(str::to_owned),
            payer: first.payer.clone(),
        };
        // The first send to a child is identified by the child itself, so a
        // retry after a lost answer finds the run already started.
        let send_id = child.session.session.clone();
        let mut spent = None;
        let mut observed =
            (telemetry.is_some() || accepted_send.is_some()).then(ObservedSend::default);
        let result = send_reply(
            client,
            &child,
            &send_id,
            prompt,
            how,
            &mut spent,
            observed.as_mut(),
            dispatch,
        )
        .await;
        // A personal stretch owns its app conversation until the outcome
        // is stored or given up; it never replaces a failed first question.
        if result.is_err() && !app_stretch {
            client.child_done(&child).await;
        }
        let paid = spent.is_some();
        if let Some((accepted, observed)) = accepted_send.as_deref_mut().zip(observed.as_ref()) {
            // A receipt for a send that never reached the host is not an
            // attempt. Uncertain sends count only with evidence of usage.
            let delivered = match &result {
                Err(CallError::HostRefused(_)) => false,
                Err(CallError::Summary(error)) => !matches!(
                    error.bookkeeping(),
                    SummaryError::AccountWait(_)
                        | SummaryError::NeverRan(_)
                        | SummaryError::Uncertain(_)
                        | SummaryError::OutcomeUnknown(_)
                        | SummaryError::Payer(_)
                ),
                _ => true,
            };
            *accepted |= paid || (observed.accepted && !observed.never_delivered && delivered);
        }
        if let Some(((telemetry, pass), observed)) = telemetry.zip(observed) {
            telemetry.observed(
                pass,
                how.model,
                observed,
                paid,
                result.as_ref().err().map(CallError::telemetry_class),
            );
        }
        if let Some(spent) = spent {
            let root = summary_run_id(&send_id);
            let id = if retry == 0 {
                format!("{root}:turn1")
            } else {
                format!("{root}:turn1:retry{retry}")
            };
            usage.push((id, spent));
        }
        if let Err(CallError::Summary(error)) = &result {
            if let Some(delay) = (!app_stretch).then(|| error.retry_delay(retry)).flatten() {
                let remaining = how
                    .deadline
                    .saturating_duration_since(tokio::time::Instant::now());
                let error = format!("{error} (child {})", child.session.session);
                if paid {
                    paid_failure = Some(error.clone());
                }
                if matches!(result, Err(CallError::Summary(SummaryError::RunFailed(_)))) {
                    ended_failure = Some(error.clone());
                }
                if delay >= remaining {
                    return Err(Failure::Failed(error));
                }
                retry_error = Some(error);
                tokio::time::sleep(delay).await;
                retry += 1;
                continue;
            }
        }
        match result {
            Ok(text) => return Ok((text, child)),
            Err(CallError::Summary(SummaryError::Payer(super::payer::Exit::Held {
                code: super::payer::OWNER_CHANGED,
                ..
            }))) if !app_stretch && !payer_retry && !paid && paid_failure.is_none() => {
                // A receipt proved non-delivery. Never reuse this child's scope,
                // even if the scope later names the first payer again.
                payer_retry = true;
                retry += 1;
            }
            Err(CallError::RetryAt { next_ms, error }) => {
                if app_stretch {
                    return Err(Failure::Failed(error));
                }
                let remaining = how
                    .deadline
                    .saturating_duration_since(tokio::time::Instant::now());
                let floor = Duration::from_millis(next_ms.saturating_sub(now_ms().max(0) as u64));
                let error = format!("{error} (child {})", child.session.session);
                if paid {
                    paid_failure = Some(error.clone());
                }
                ended_failure = Some(error.clone());
                if floor >= remaining {
                    return Err(wait_after_retry(
                        paid_failure,
                        AccountWait::retry_at(next_ms, how.send, now_ms()),
                        false,
                    ));
                }
                if retry == MAX_RETRIES {
                    return Err(Failure::Failed(error));
                }
                retry_error = Some(error);
                tokio::time::sleep(backoff(retry).max(floor).min(remaining)).await;
                retry += 1;
            }
            Err(CallError::Summary(SummaryError::NeverRan(wait)))
                if !app_stretch && retry < MAX_RETRIES && wait.code == "handover_failed" =>
            {
                let remaining = how
                    .deadline
                    .saturating_duration_since(tokio::time::Instant::now());
                let delay = backoff(retry);
                if delay >= remaining {
                    return Err(wait_after_retry(paid_failure, wait, true));
                }
                tokio::time::sleep(delay).await;
                retry += 1;
            }
            Err(CallError::Summary(SummaryError::NeverRan(wait)))
                if wait.is_placement_changed() =>
            {
                return Err(Failure::NeverRan(wait));
            }
            // The child names the run to the runner's owner, who can match it
            // against the runner's own records.
            Err(CallError::Summary(error)) if error.own_app_cancelled() => {
                return Err(Failure::Stopped(Box::new(error)));
            }
            Err(CallError::Summary(error)) if error.own_app_terminal() => {
                return Err(Failure::HostRefused(error.to_string()));
            }
            Err(CallError::Summary(
                error @ (SummaryError::Failed(_)
                | SummaryError::RetryableSend { .. }
                | SummaryError::RunFailed(_)),
            )) => {
                return Err(Failure::Failed(format!(
                    "{error} (child {})",
                    child.session.session
                )))
            }
            // The outer loop may re-select, but this decision never retries a
            // runner account refusal.
            Err(CallError::Summary(SummaryError::AccountWait(wait))) => {
                let earlier = if wait.person_ending.is_some() {
                    ended_failure.or(paid_failure)
                } else {
                    paid_failure
                };
                return Err(wait_after_retry(earlier, wait, false));
            }
            Err(CallError::Summary(SummaryError::NeverRan(wait))) => {
                return Err(wait_after_retry(paid_failure, wait, true))
            }
            Err(CallError::Summary(SummaryError::SessionStopped(error))) => {
                let error = match (*error, paid_failure) {
                    (SummaryError::Failed(error), _) => {
                        SummaryError::Failed(format!("{error} (child {})", child.session.session))
                    }
                    (
                        SummaryError::AccountWait(wait) | SummaryError::NeverRan(wait),
                        Some(error),
                    ) => SummaryError::PaidThenWait { error, wait },
                    (error, _) => error,
                };
                return Err(Failure::Stopped(Box::new(error)));
            }
            Err(CallError::Summary(SummaryError::StoppedBeforeSend)) => {
                return Err(retry_error.or(paid_failure).map_or_else(
                    || Failure::from(SummaryError::StoppedBeforeSend),
                    Failure::Failed,
                ));
            }
            Err(CallError::HostRefused(error)) => {
                return Err(Failure::HostRefused(error.to_string()));
            }
            Err(CallError::Summary(error)) => return Err(error.into()),
        }
    }
}

/// Send one summarizer call in `child` and wait for its reply. A reply cut
/// off at its output limit is incomplete even when it parses.
#[allow(clippy::too_many_arguments)]
pub(super) async fn send_reply<C: RunnerClient>(
    client: &C,
    child: &Child,
    send_id: &str,
    prompt: &str,
    how: &Model<'_>,
    usage: &mut Option<StepUsage>,
    observed: Option<&mut ObservedSend>,
    dispatch: Option<&turn_one::Dispatch<'_>>,
) -> Result<String, CallError> {
    let reply = Box::pin(send_and_wait_inner(
        client, child, send_id, prompt, how, usage, observed, dispatch, None,
    ))
    .await?
    .completed()?;
    if reply.length_capped {
        return Err(CallError::Summary("the reply hit its output limit".into()));
    }
    Ok(reply.text)
}

#[cfg(test)]
async fn call<C: RunnerClient>(
    client: &C,
    child: &Child,
    send_id: &str,
    prompt: &str,
    call_on: &Call<'_>,
    usage: &mut Option<StepUsage>,
    observed: Option<&mut ObservedSend>,
) -> Result<String, CallError> {
    send_reply(
        client,
        child,
        send_id,
        prompt,
        &call_on.first_model(),
        usage,
        observed,
        None,
    )
    .await
}

/// How a call in a summarizer child is made: the model routing picked and
/// its decision, the output cap, the system prompt and the run's deadline.
pub struct Model<'a> {
    pub model: &'a ModelRef,
    pub decision_id: &'a str,
    pub output_tokens: u64,
    pub system: &'a str,
    pub deadline: tokio::time::Instant,
    /// Preserve the existing tools/cache parameter shape. Turn two and its
    /// memory fact checks omit those members; the first summary turn sends them. Runners
    /// freeze tools on creation and refuse them on later sends, even an
    /// unchanged empty list (llm-runner §9.3.1).
    pub continuation: bool,
    /// This logical send creates its child (including an idempotent retry).
    /// Storage labels are never repeated on a later send in that conversation.
    pub creates_child: bool,
    /// On a runner that keeps sessions by policy (`session_retention`), the
    /// child is kept [`KEPT_CHILD_DAYS`] after its last activity so its
    /// transcript can be read; otherwise it asks to be kept not at all, and
    /// the runner deletes it once its hold ends. Dreamer children are always
    /// kept; summary children only with the user's `keep_subagents`.
    pub keep_child: bool,
    /// A single call cannot reuse a cache write; the second turn follows
    /// within seconds and can reuse the shortest explicit lifetime.
    pub cache_ttl: cortexkit_role_llm_runner::cache::Ttl,
    /// Which summarizer send this is, named by an account wait it meets.
    pub send: SendKind,
    /// A child that gets tools: created with this fetch plan instead of an
    /// inline system prompt and an empty tool list, since a runner takes no
    /// inline system text next to a plan. `None` for every summarizer call.
    pub plan: Option<&'a PlanRun>,
    /// What a child this send creates is for. The send that creates a child
    /// (`creates_child`) records the child's attribution fact right before
    /// it goes out; a later send to the same child records nothing. `None`
    /// records nothing, as without a store.
    pub attribution: Option<crate::attribution::Attribution<'a>>,
}

/// A fetch plan a child is created with, and how many model steps its run
/// may take: each tool call needs a step after it.
pub struct PlanRun {
    pub plan: Map<String, Value>,
    pub max_steps: u64,
}

/// A completed call's reply.
pub struct Reply {
    pub text: String,
    /// The reply stopped at its output limit.
    pub length_capped: bool,
    /// The model steps the run took, when the runner reported its usage.
    /// Each tool call needs a step after it, so a run of more than one step
    /// made at least one tool call.
    pub steps: Option<u64>,
}

/// The run a send started, as it ended: completed with its reply, or
/// stopped at its step limit.
pub struct Ended {
    /// The runner's id for the send, usable for another read on this child.
    run_id: String,
    /// The completed run's reply. For a run stopped at its step limit, the
    /// final message it left, which answers nothing, and the steps it took.
    pub reply: Reply,
    /// The run ended at its step limit (`stop_when.max_steps`): its last
    /// step asked for a tool call the limit cut off. Only a child with tools
    /// can end this way.
    pub step_capped: bool,
    /// For a run stopped at its step limit, the failure [`Ended::completed`]
    /// reports; absent for a completed run.
    failure: Option<RunFailure>,
}

impl Ended {
    /// The reply of a run that completed. A run stopped at its step limit
    /// is the failure every caller saw before such runs were told apart.
    pub fn completed(self) -> Result<Reply, SummaryError> {
        self.completed_with_id().map(|(reply, _)| reply)
    }

    pub fn completed_with_id(self) -> Result<(Reply, String), SummaryError> {
        self.failure.map_or(Ok((self.reply, self.run_id)), |error| {
            Err(SummaryError::RunFailed(error))
        })
    }
}

/// Retry timing stays typed until the first-turn retry loop consumes it.
/// Direct sends (turn two and fact checks) have no transient retry loop.
#[derive(Debug)]
pub enum CallError {
    Summary(SummaryError),
    HostRefused(SummaryError),
    RetryAt { next_ms: u64, error: String },
}

impl CallError {
    pub(super) fn into_summary(self, send: SendKind) -> SummaryError {
        match self {
            Self::Summary(error) | Self::HostRefused(error) => error,
            Self::RetryAt { next_ms, .. } => {
                SummaryError::AccountWait(AccountWait::retry_at(next_ms, send, now_ms()))
            }
        }
    }

    pub fn is_stopped(&self) -> bool {
        matches!(self, Self::Summary(error) if error.is_stopped())
    }

    pub(super) fn telemetry_class(&self) -> &'static str {
        match self {
            Self::Summary(error) => super::telemetry::summary_error_class(error),
            Self::HostRefused(_) => "host_refused",
            Self::RetryAt { .. } => "transient",
        }
    }
}

impl From<SummaryError> for CallError {
    fn from(error: SummaryError) -> Self {
        Self::Summary(error)
    }
}

impl From<String> for CallError {
    fn from(error: String) -> Self {
        Self::Summary(error.into())
    }
}

/// Send `prompt` in `child` under `send_id` and wait for the run to end. A
/// run that ends other than `completed` is an error naming its state. A
/// wait for an account or a person is [`SummaryError::AccountWait`], as is
/// a caller-owned retry floor when this direct send cannot retry itself.
#[cfg(any(test, feature = "test-support"))]
pub async fn send_and_wait<C: RunnerClient>(
    client: &C,
    child: &Child,
    send_id: &str,
    prompt: &str,
    how: &Model<'_>,
    usage: &mut Option<StepUsage>,
) -> Result<Reply, SummaryError> {
    send_and_wait_stepped(client, child, send_id, prompt, how, usage)
        .await
        .and_then(Ended::completed)
        .map_err(|error| match error {
            SummaryError::RunFailed(error) => SummaryError::Failed(error.to_string()),
            SummaryError::RetryableSend { error, .. } => SummaryError::Failed(error),
            error => error,
        })
}

/// [`send_and_wait`], with a run stopped at its step limit returned as
/// such ([`Ended::step_capped`]) instead of as a failure, for a dreamer
/// child with tools that is asked to answer once more when stopped.
#[cfg(any(test, feature = "test-support"))]
pub async fn send_and_wait_stepped<C: RunnerClient>(
    client: &C,
    child: &Child,
    send_id: &str,
    prompt: &str,
    how: &Model<'_>,
    usage: &mut Option<StepUsage>,
) -> Result<Ended, SummaryError> {
    send_and_wait_guarded(client, child, send_id, prompt, how, usage, None, None).await
}

/// What an experiment can prove about its send, independently of whether it
/// received a terminal result. Aggregate usage may have come from an earlier poll.
#[derive(Default)]
pub struct ObservedSend {
    pub bench_request: Option<Value>,
    pub bench_terminal: Option<Value>,
    pub accepted: bool,
    pub run_id: Option<String>,
    pub submission_id: Option<String>,
    queued_request: Option<SendRequest>,
    replayed_after_retract: bool,
    pub finished: bool,
    pub terminal_usage: bool,
    pub usage: Option<cortexkit_role_llm_runner::usage::RunUsage>,
    pub sent_at: Option<i64>,
    pub never_delivered: bool,
    pub(super) person_ending: bool,
    pub not_sent: usize,
    pub error_class: Option<&'static str>,
    lab: Option<LabSend>,
    stop_on_restart: bool,
}

#[derive(Default)]
struct LabSend {
    requested: Option<cortexkit_role_llm_runner::service_tier::ServiceTier>,
    applied: Option<String>,
    refusal: Option<Value>,
}

impl ObservedSend {
    pub fn for_keeper(tier: Option<cortexkit_role_llm_runner::service_tier::ServiceTier>) -> Self {
        let mut send = if tier.is_some() {
            Self::for_dreamer_lab(tier)
        } else {
            Self::default()
        };
        send.stop_on_restart = true;
        send
    }

    pub fn for_dreamer_lab(
        requested: Option<cortexkit_role_llm_runner::service_tier::ServiceTier>,
    ) -> Self {
        Self {
            lab: Some(LabSend {
                requested,
                ..LabSend::default()
            }),
            ..Self::default()
        }
    }

    pub fn lab_service_tier_applied(&self) -> Option<&str> {
        self.lab.as_ref()?.applied.as_deref()
    }

    pub fn lab_refusal(&self) -> Option<&Value> {
        self.lab.as_ref()?.refusal.as_ref()
    }

    /// Dreamer cleanup may outlive the wait that built the original request.
    /// Only a still-queued request is eligible for withdrawal or lookup here.
    pub async fn withdraw_queued<C: RunnerClient>(
        &mut self,
        client: &C,
        child: &Child,
        deadline: Instant,
        usage: &mut Option<StepUsage>,
    ) -> Option<Result<Ended, SummaryError>> {
        self.withdraw_queued_guarded(client, child, deadline, usage, None, None)
            .await
    }

    pub async fn withdraw_queued_guarded<C: RunnerClient>(
        &mut self,
        client: &C,
        child: &Child,
        deadline: Instant,
        usage: &mut Option<StepUsage>,
        fence: Option<&SendFence<'_>>,
        attribution: Option<&crate::attribution::Attribution<'_>>,
    ) -> Option<Result<Ended, SummaryError>> {
        let request = self.queued_request.take()?;
        let submission = self.submission_id.as_deref()?;
        match retract_queued(
            client,
            child,
            submission,
            &request,
            deadline,
            deadline,
            &mut self.replayed_after_retract,
            fence,
            attribution,
        )
        .await
        {
            Retraction::Retracted => {
                self.never_delivered = true;
                None
            }
            Retraction::NotDelivered(why, run_id) => {
                self.never_delivered = true;
                let error = why
                    .error(client, child, run_id.as_deref(), SendKind::Dream, deadline)
                    .await;
                Some(Err(error))
            }
            Retraction::Started(run_id) => Some(
                follow_after_withdrawal(
                    client,
                    child,
                    run_id,
                    RunWait {
                        deadline,
                        send: SendKind::Dream,
                        send_id: &request.send_id,
                        reading: None,
                        recorded_state: None,
                    },
                    usage,
                    Some(self),
                )
                .await
                .map_err(|error| error.into_summary(SendKind::Dream)),
            ),
            Retraction::OutcomeUnknown(error) => Some(Err(SummaryError::OutcomeUnknown(error))),
            Retraction::InputDeleted => Some(Err(SummaryError::InputDeleted)),
            Retraction::StartedWithoutId | Retraction::Refused | Retraction::Unconfirmed => None,
        }
    }
}

/// The same send, retaining the runner's receipt and exact aggregate usage.
pub async fn send_and_wait_recorded<C: RunnerClient>(
    client: &C,
    child: &Child,
    send_id: &str,
    prompt: &str,
    how: &Model<'_>,
    usage: &mut Option<StepUsage>,
    reported: &mut ObservedSend,
) -> Result<Ended, SummaryError> {
    send_and_wait_guarded(
        client,
        child,
        send_id,
        prompt,
        how,
        usage,
        Some(reported),
        None,
    )
    .await
}

#[derive(Clone)]
pub struct SendFence<'a> {
    /// The caller is reattaching a dispatch already sent in an earlier job.
    pub reattach: bool,
    authorize: crate::client::DispatchCheck,
    pub(crate) record: Option<SendRecord<'a>>,
}
type SendRecord<'a> = &'a (dyn Fn(&str, Option<&str>) -> bool + Sync);

impl<'a> SendFence<'a> {
    pub fn new(authorize: crate::client::DispatchCheck) -> Self {
        Self {
            reattach: false,
            authorize,
            record: None,
        }
    }
}

enum QueuedExit {
    TimedOutOrStopped,
    PackChanged,
    /// The runner permanently refused a retry, for the reason held here, and
    /// its send status didn't say what became of the first send.
    Refused(String),
    /// A retry met `spending_placement_changed`: withdraw a queued earlier
    /// send and stop rather than repeating under the old approval.
    PlacementRefused(String),
}

/// The wait for a whole run is a large future, so it goes to the heap here,
/// as do the others of this file that are boxed: a summary passes through ten
/// functions on its way to the send, and each would take the size of all that
/// follows on its thread's stack.
///
/// A checked input's authority can change while the runner's capabilities
/// are being read. Admit the input only after those reads finish.
#[allow(clippy::too_many_arguments)]
pub async fn send_and_wait_guarded<C: RunnerClient>(
    client: &C,
    child: &Child,
    send_id: &str,
    prompt: &str,
    how: &Model<'_>,
    usage: &mut Option<StepUsage>,
    observed: Option<&mut ObservedSend>,
    fence: Option<SendFence<'_>>,
) -> Result<Ended, SummaryError> {
    Box::pin(send_and_wait_inner(
        client, child, send_id, prompt, how, usage, observed, None, fence,
    ))
    .await
    .map_err(|error| error.into_summary(how.send))
}

#[allow(clippy::too_many_arguments)]
pub async fn send_and_wait_inner<C: RunnerClient>(
    client: &C,
    child: &Child,
    send_id: &str,
    prompt: &str,
    how: &Model<'_>,
    usage: &mut Option<StepUsage>,
    mut reported: Option<&mut ObservedSend>,
    dispatch: Option<&turn_one::Dispatch<'_>>,
    fence: Option<SendFence<'_>>,
) -> Result<Ended, CallError> {
    if tokio::time::Instant::now() >= how.deadline {
        return Err(TIMED_OUT.to_owned().into());
    }
    let (with_temperature, at_spend_limit, session_class, retention_policy, cache) =
        tokio::time::timeout_at(how.deadline, async {
            let with_temperature = client.child_temperature(child).await;
            let at_spend_limit = client
                .child_on_spend_limit(child)
                .await
                .then_some(OnSpendLimit::Refuse);
            let session_class = if how.creates_child && client.child_session_class(child).await {
                Some(how.send.session_class().to_owned())
            } else {
                None
            };
            // The runner freezes a child's storage policy (how long it keeps the
            // child's transcript) on the send that creates it, so only that send
            // carries one. A runner that doesn't declare the retention capability
            // would refuse the field, so it is never sent one.
            let retention_policy = if how.creates_child {
                client.child_session_retention(child).await.map(|limits| {
                    if how.keep_child {
                        limits.keep_for(KEPT_CHILD_DAYS)
                    } else {
                        limits.keep_none()
                    }
                })
            } else {
                None
            };
            // A cache policy is set only for a planless session; a planned one
            // takes the runner's.
            let cache = if !how.continuation
                && how.plan.is_none()
                && client.child_cache_policy(child).await
            {
                let mut cache = cortexkit_role_llm_runner::cache::Cache::new();
                cache.ttl = Some(how.cache_ttl);
                cache.keep_warm = Some(cortexkit_role_llm_runner::cache::KeepWarm::Off);
                Some(cache)
            } else {
                None
            };
            (
                with_temperature,
                at_spend_limit,
                session_class,
                retention_policy,
                cache,
            )
        })
        .await
        .map_err(|_| TIMED_OUT.to_owned())?;
    if tokio::time::Instant::now() >= how.deadline {
        return Err(TIMED_OUT.to_owned().into());
    }
    let mut request = SendRequest::new(prompt, send_id.to_owned());
    let service_tier = reported
        .as_ref()
        .and_then(|observed| observed.lab.as_ref())
        .and_then(|lab| lab.requested);
    if let Some(tier) = service_tier {
        request.service_tier = Some(tier);
    }
    // Nobody waits in front of this run to answer a card, and another route
    // or a later try does its work.
    request.on_spend_limit = at_spend_limit;
    request.session_class = session_class;
    request.cache = cache;
    request.retention_policy = retention_policy;
    request.runner_params = run_params(how, with_temperature);
    if how.send == SendKind::Dream && !reported.as_ref().is_some_and(|send| send.stop_on_restart) {
        // Nightly tasks and lab runs can resume in the runner. Leave the key
        // absent on summaries (recovery resends under their original send IDs)
        // and the keeper (recovery finalizes its saved verdicts, not its child).
        request
            .runner_params
            .insert("on_restart".into(), serde_json::json!("resume"));
    }
    if how.send == SendKind::Bench && how.creates_child {
        request
            .runner_params
            .insert("context_management".into(), json!("none"));
    }
    if !how.continuation {
        request.plan = how.plan.map(|plan| plan.plan.clone());
    }
    // The routing decision is a typed send field: the runner fixes it
    // for the run and forwards it when it gets an account from routing.
    request.route_decision_id = Some(how.decision_id.to_owned());
    if let Some(observed) = reported
        .as_deref_mut()
        .filter(|_| how.send == SendKind::Bench)
    {
        observed.bench_request = Some(serde_json::to_value(&request).expect("send serializes"));
    }
    // Registered before the first send, so a run-end event that arrives
    // while a send is being answered ends the next pause at once.
    let watch = client.run_ends().map(|ends| ends.watch(&child.session));
    // The child's attribution fact is stored before its first model call
    // can start, so no spend of the child is ever unattributed. Only the
    // send that creates the child records it; the fact keeps the child's
    // first purpose whatever later sends to it say.
    if how.creates_child {
        if let Some(attribution) = &how.attribution {
            if !attribution.record(&child.session) {
                return Err(SummaryError::Failed("could not record the side chat".into()).into());
            }
        }
    }
    let mut resent = false;
    let mut retagged = false;
    let mut reattachments = 0;
    let mut pending = false;
    let mut submission = None;
    let reading =
        crate::stop_session::Reading::start().map_err(|()| SummaryError::StoppedBeforeSend)?;
    let named = loop {
        let stopping = reading
            .as_ref()
            .is_some_and(|read| read.deadline().is_some());
        if tokio::time::Instant::now() >= how.deadline || (pending && stopping) {
            if pending {
                break Err(QueuedExit::TimedOutOrStopped);
            }
            return Err(SummaryError::Failed(TIMED_OUT.into()).into());
        }
        if let Some(record) = fence.as_ref().and_then(|fence| fence.record) {
            if !record(&request.send_id, None) {
                return Err(
                    SummaryError::Uncertain("recording the guarded send failed".into()).into(),
                );
            }
        }
        if let Some(attribution) = &how.attribution {
            if !attribution.permits_send(&child.session) {
                attribution.release_after_deletion(&child.session);
                return Err(SummaryError::InputDeleted.into());
            }
        }
        if fence.as_ref().is_some_and(|fence| !(fence.authorize)()) {
            if pending {
                break Err(QueuedExit::PackChanged);
            }
            return Err(SummaryError::PackChanged.into());
        }
        if let Some(observed) = reported.as_deref_mut() {
            observed.sent_at.get_or_insert_with(now_ms);
        }
        let sent = tokio::select! {
            biased;
            sent = tokio::time::timeout_at(how.deadline, async {
                if client.own_app_harness().is_some() && fence.as_ref().is_some_and(|fence| fence.reattach) {
                    // A persisted second turn may already have run. Ask only
                    // for the original ID; its conversation is not rebuilt.
                    client.child_send_status(child, SendStatusRequest::new(&request.send_id)).await
                        .unwrap_or_else(|| Err(ClientError::refused(crate::client::OUTCOME_UNKNOWN, "no receipt for the app task")))
                } else {
                    client.send_child_task(child, request.clone(), how.creates_child,
                        fence.as_ref().map(|fence| fence.authorize.clone())).await
                }
            }) => sent,
            _ = crate::stop_session::Reading::requested(reading.as_ref()), if pending => continue,
        };
        if let Some(attribution) = &how.attribution {
            if !attribution.permits_send(&child.session) {
                attribution.release_after_deletion(&child.session);
                if how.send != SendKind::Dream {
                    return Err(SummaryError::InputDeleted.into());
                }
            }
        }
        // The runner writes nothing for a plan it refuses, so the same send may
        // come again, once, with the tool tags that the runner got.
        if let (Ok(Err(error)), Some(plan), false) = (&sent, &request.plan, pending || retagged) {
            if let Some(plan) = runner_tags::adopted(plan, error) {
                tracing::warn!(target: "mc_module::summary::run",
                    session = %child.session.session,
                    "ck-mc: dreamer: a tool provider told the runner other tags than Magic Context; sending the plan again with the runner's"
                );
                request.plan = Some(plan);
                retagged = true;
                continue;
            }
        }
        let reply = match sent {
            Ok(Ok(reply)) => reply,
            Ok(Err(error)) if super::payer::refusal(error.code.as_deref()).is_some() => {
                let code = super::payer::refusal(error.code.as_deref()).expect("payer refusal");
                let ids = super::payer::SendIds::new(child, &request.send_id, None);
                let recovery = if pending
                    || error.outcome_unknown
                    || fence.as_ref().is_some_and(|fence| fence.reattach)
                {
                    super::payer::unscoped(client, child, ids, code).await
                } else {
                    super::payer::Read::Exit(super::payer::Exit::held(code, ids))
                };
                if let Some(dispatch) = dispatch {
                    let run = match &recovery {
                        super::payer::Read::Finished(result) => Some(result.run_id.as_str()),
                        super::payer::Read::Exit(exit) => exit.ids().run.as_deref(),
                    };
                    record_named_send(dispatch, child, &request, prompt, run, resent);
                }
                return payer_reply(recovery, usage);
            }
            Ok(Err(error)) if error.code.as_deref() == Some(crate::client::INPUT_NOT_ADMITTED) => {
                if pending {
                    break Err(QueuedExit::PackChanged);
                }
                return Err(SummaryError::PackChanged.into());
            }
            Ok(Err(error)) if error.code.as_deref() == Some(crate::client::OUTCOME_UNKNOWN) => {
                if let Some(observed) = reported.as_deref_mut() {
                    observed.queued_request = None;
                }
                return Err(SummaryError::OutcomeUnknown(send_error(&error)).into());
            }
            Ok(Err(error)) if pending && permanent_send_refusal(&error) => {
                // The retry was refused, but that says nothing about the
                // earlier send, which the runner may hold or have started. Do
                // not retry its body or change IDs.
                if let Some(observed) = reported.as_deref_mut() {
                    if service_tier.is_some() {
                        record_lab_refusal(observed, &error);
                    }
                }
                let placement_refused = placement::is_send_refusal(&error);
                let error =
                    match resolve_permanent_refusal(client, child, &request.send_id, error, how)
                        .await
                    {
                        Ok(run_id) => break Ok(run_id),
                        // A submission left queued could still run after another
                        // child was asked for the same work, so withdraw it.
                        Err(SummaryError::Uncertain(reason)) if submission.is_some() => {
                            break Err(if placement_refused {
                                QueuedExit::PlacementRefused(reason)
                            } else {
                                QueuedExit::Refused(reason)
                            });
                        }
                        Err(error) => error,
                    };
                if let Some(observed) = reported.as_deref_mut() {
                    observed.queued_request = None;
                    observed.never_delivered |= placement::is_summary_error(&error)
                        || matches!(
                            error,
                            SummaryError::Failed(_) | SummaryError::AccountWait(_)
                        );
                }
                return Err(error.into());
            }
            // A tiered experiment must report the refusal, not reselect a
            // route or repeat a send the runner has explicitly rejected.
            Ok(Err(error))
                if service_tier.is_some() && error.code.is_some() && !error.outcome_unknown =>
            {
                let observed = reported.as_deref_mut().expect("observed lab send");
                record_lab_refusal(observed, &error);
                return Err(SummaryError::Failed(send_error(&error)).into());
            }
            Ok(Err(_)) if submission.is_some() => {
                before_resend(
                    reading.as_ref(),
                    crate::run_ends::pause(watch.as_ref(), how.deadline),
                )
                .await;
                continue;
            }
            Ok(Err(error)) if error.outcome_unknown || pending => {
                // Only replay the identical send. Another route or child
                // cannot tell whether the runner already accepted these words.
                let delay = backoff(reattachments);
                if (how.send == SendKind::TurnOne
                    || (how.send == SendKind::Stretch && client.own_app_harness().is_none()))
                    && reattachments < MAX_RETRIES
                    && tokio::time::Instant::now() + delay < how.deadline
                {
                    reattachments += 1;
                    pending = true;
                    before_resend(reading.as_ref(), tokio::time::sleep(delay)).await;
                    continue;
                }
                return Err(SummaryError::Uncertain(send_error(&error)).into());
            }
            Ok(Err(error)) => {
                if let Some(observed) = reported.as_deref_mut() {
                    observed.never_delivered = true;
                }
                if let Some(app) = client.own_app_harness() {
                    let code = error.code.as_deref().unwrap_or("failed");
                    let hint = error
                        .detail
                        .as_ref()
                        .and_then(|detail| detail["retry_after_ms"].as_u64());
                    if let Some(wait) = AccountWait::own_app_wait(
                        app,
                        code,
                        &error.message,
                        hint.map(|ms| ms as f64 / 1_000.0),
                        how.send,
                        now_ms(),
                    ) {
                        return Err(SummaryError::NeverRan(wait).into());
                    }
                    return Err(SummaryError::RunFailed(RunFailure {
                        state: states::ERROR.into(),
                        error: Some(Box::new(RunError::new(
                            mc_ports::own_app::NEVER_STARTED,
                            error.message,
                            code,
                        ))),
                        reason: None,
                    })
                    .into());
                }
                return Err(send_refused(&error, how.send).into());
            }
            Err(_) => break Err(QueuedExit::TimedOutOrStopped),
        };
        let accepts_submission = matches!(
            reply.state.as_str(),
            states::ACTIVE | send_states::PENDING | send_states::FINISHED
        );
        if let Some((id, record)) = reply
            .submission_id
            .as_deref()
            .zip(fence.as_ref().and_then(|fence| fence.record))
        {
            record(&request.send_id, Some(id));
        }
        // A re-send can find a run the runner paused on restart. That run
        // continues later, so follow its ID instead of starting another run.
        // The run reads, not the send reply, decide what the pause means.
        let run_id = named_send_run(&reply);
        if let Some(observed) = reported.as_deref_mut() {
            if run_id.is_some()
                || reply.state == send_states::PENDING
                || (accepts_submission && reply.submission_id.is_some())
            {
                observed.accepted = true;
                observed.run_id.clone_from(&reply.run_id);
                if reply.submission_id.is_some() {
                    observed.submission_id.clone_from(&reply.submission_id);
                }
            }
        }
        if reply.state == send_states::NOT_DELIVERED && run_id.is_none() {
            if let Some(observed) = reported.as_deref_mut() {
                observed.not_sent += 1;
                observed.sent_at = None;
            }
            if let Some(code) = super::payer::refusal(reply.reason.as_deref()) {
                return Err(SummaryError::Payer(super::payer::unsent(
                    child,
                    &request.send_id,
                    reply.run_id.as_deref(),
                    code,
                ))
                .into());
            }
            if let Some(why) = NotDelivered::of(&reply) {
                if let Some(observed) = reported.as_deref_mut() {
                    // A pending answer may have come first. The words never
                    // ran, so nothing of this send stays charged.
                    observed.accepted = false;
                    observed.never_delivered = true;
                    observed.queued_request = None;
                }
                let run_id = reply.run_id.as_deref();
                let error = why
                    .error(client, child, run_id, how.send, how.deadline)
                    .await;
                return Err(error.into());
            }
            // A host that refused the words themselves (an unreadable
            // attachment, invalid host configuration, an unsupported host
            // version, a managed policy) refuses the same send again on every
            // try, so it is never resent. It is an ordinary failure, counted
            // and backed off like a failed run, not a wait that would probe the
            // same refusal forever. The same holds for a refused start when
            // the reply names no run ID by which to look up the cause.
            let host_refused = reply.reason.as_deref()
                == Some(cortexkit_role_llm_runner::send::REASON_HOST_REFUSED);
            if host_refused || start_refused(&reply) {
                if let Some(observed) = reported.as_deref_mut() {
                    observed.never_delivered = true;
                }
                return Err(CallError::HostRefused(
                    format!(
                        "the host refused the {} send; it is not resent ({})",
                        how.send.name(),
                        reply.reason.as_deref().unwrap_or_default()
                    )
                    .into(),
                ));
            }
            // Every other reason, including a future one, proves final
            // non-delivery. Only that proof permits a new id; an unknown
            // outcome must not duplicate a prompt that may already have run.
            let delay = backoff(0);
            if how.send == SendKind::Bench
                || resent
                || tokio::time::Instant::now() + delay >= how.deadline
            {
                return Err(never_ran(send_states::NOT_DELIVERED, how.send).into());
            }
            tokio::select! {
                biased;
                _ = crate::stop_session::Reading::requested(reading.as_ref()) => {
                    if let Some(reading) = &reading {
                        reading.completed(crate::stop_session::Outcome::Stopped);
                    }
                    return Err(never_ran(send_states::NOT_DELIVERED, how.send).interrupted_by_stop().into());
                }
                () = tokio::time::sleep(delay) => {}
            }
            request.send_id = format!("{send_id}:not-delivered:1");
            // The retired send already admitted the child, which keeps its
            // storage policy and fetch plan. A new send in that conversation
            // drops the creation-only session class, cache policy, retention
            // policy, plan and inline tool list instead of setting them again.
            request.session_class = None;
            request.cache = None;
            request.retention_policy = None;
            request.plan = None;
            request.runner_params.remove("tools");
            resent = true;
            pending = false;
            submission = None;
            if let Some(observed) = reported.as_deref_mut() {
                observed.queued_request = None;
                observed.replayed_after_retract = false;
            }
        } else if reply.state == send_states::PENDING && reply.run_id.is_none() {
            // Interrupting another turn does not retire this queued send.
            // Replay its identical id until the runner names its own run.
            pending = true;
            if reply.submission_id.is_some() {
                submission = reply.submission_id;
            }
            if let (Some(reading), Some(id)) = (&reading, &submission) {
                reading.queued(id);
            }
            if let Some(observed) = reported.as_deref_mut().filter(|_| submission.is_some()) {
                observed
                    .queued_request
                    .get_or_insert_with(|| request.clone());
            }
            before_resend(
                reading.as_ref(),
                crate::run_ends::pause(watch.as_ref(), how.deadline),
            )
            .await;
        } else if let Some(run_id) = run_id {
            break Ok(run_id.to_owned());
        } else if reply.state == send_states::FINISHED {
            // After a backup was brought back, the runner can't tell whether
            // a message that still waited in it has run since. It may have,
            // so the same work isn't asked for and paid for again.
            if let Some(observed) = reported.as_deref_mut() {
                observed.queued_request = None;
            }
            return Err(
                SummaryError::Uncertain("the send ended without naming a run".into()).into(),
            );
        } else {
            if let Some(observed) = reported.as_deref_mut() {
                observed.never_delivered = true;
                observed.queued_request = None;
            }
            return Err(format!("the runner did not start a run: {}", reply.state).into());
        }
    };
    drop(watch);
    let mut wait = RunWait {
        deadline: how.deadline,
        send: how.send,
        send_id: &request.send_id,
        reading: reading.as_ref(),
        recorded_state: None,
    };
    let (run_id, after_withdrawal) = match named {
        Ok(run_id) => (run_id, false),
        Err(exit) => {
            let mut replayed = false;
            let replayed = reported
                .as_deref_mut()
                .map_or(&mut replayed, |send| &mut send.replayed_after_retract);
            let result = queued_timeout(
                client,
                child,
                submission.as_deref(),
                &request,
                &mut wait,
                replayed,
                matches!(
                    exit,
                    QueuedExit::Refused(_) | QueuedExit::PlacementRefused(_)
                ),
                fence.as_ref(),
                how.attribution.as_ref(),
            )
            .await;
            if let Some(observed) = reported.as_deref_mut() {
                observed.queued_request = None;
            }
            match result {
                Ok(run_id) => (run_id, true),
                Err(error) => {
                    observe_withdrawal(reported.as_deref_mut(), &error);
                    return Err(match (exit, error) {
                        (QueuedExit::PlacementRefused(_), error)
                            if matches!(error.bookkeeping(), SummaryError::NeverRan(_)) =>
                        {
                            let hold = placement::summary_error(how.send);
                            if error.is_stopped() {
                                hold.interrupted_by_stop()
                            } else {
                                hold
                            }
                        }
                        (QueuedExit::PackChanged, error)
                            if matches!(error.bookkeeping(), SummaryError::NeverRan(_)) =>
                        {
                            SummaryError::PackChanged
                        }
                        // The same send would be refused again, so this is a
                        // counted failure, not a wait that asks again within
                        // seconds and never backs off.
                        (QueuedExit::Refused(reason), SummaryError::NeverRan(wait))
                            if wait.code == send_states::NOT_DELIVERED =>
                        {
                            SummaryError::Failed(format!("{reason}; the queued send was withdrawn"))
                        }
                        (
                            QueuedExit::Refused(reason) | QueuedExit::PlacementRefused(reason),
                            SummaryError::Uncertain(_),
                        ) => SummaryError::Uncertain(format!(
                            "{reason}; the queued send's withdrawal was not confirmed"
                        )),
                        (_, error) => error,
                    }
                    .into());
                }
            }
        }
    };
    if let Some(observed) = reported.as_deref_mut() {
        observed.accepted = true;
        observed.run_id = Some(run_id.clone());
        observed.queued_request = None;
    }
    if let Some(reading) = &reading {
        reading.named(&run_id);
    }
    // Kept before the wait starts, so a module process that starts after
    // this one stops can follow the run instead of sending again, with the
    // identity of what this send asked.
    if let Some(dispatch) = dispatch {
        record_named_send(dispatch, child, &request, prompt, Some(&run_id), resent);
    }
    if after_withdrawal {
        follow_after_withdrawal(client, child, run_id, wait, usage, reported).await
    } else {
        follow_named_run(client, child, run_id, wait, usage, reported).await
    }
}

fn record_named_send(
    dispatch: &turn_one::Dispatch<'_>,
    child: &Child,
    request: &SendRequest,
    prompt: &str,
    run_id: Option<&str>,
    tools_removed: bool,
) {
    let identity = send_identity(prompt, &request.runner_params, dispatch.options);
    let sent = turn_one::Sent {
        temperature: request
            .runner_params
            .get("generation")
            .and_then(|g| g["temperature"].as_number())
            .cloned(),
        tools_removed,
    };
    dispatch.record(
        &child.session.session,
        &request.send_id,
        run_id,
        &identity,
        &sent,
    );
}

/// Wait for the run the runner named and read how it ended: the same for a
/// send this process made and for a run it follows by its id after a
/// restart ([`super::follow`]). A run stopped at its step limit is
/// [`Ended::step_capped`]; any other run that did not complete is an error.
pub(super) async fn follow_named_run<C: RunnerClient>(
    client: &C,
    child: &Child,
    run_id: String,
    wait: RunWait<'_>,
    usage: &mut Option<StepUsage>,
    mut reported: Option<&mut ObservedSend>,
) -> Result<Ended, CallError> {
    let (deadline, send, send_id) = (wait.deadline, wait.send, wait.send_id);
    let mut run_usage = None;
    let result = wait_for(
        client,
        child,
        &run_id,
        wait,
        &mut run_usage,
        reported.as_deref_mut(),
    )
    .await;
    if let Some(spent) = run_usage.as_ref() {
        *usage = Some(add_usage(usage.take(), spent));
    }
    if let Err(error) = &result {
        observe_withdrawal(reported.as_deref_mut(), error);
    }
    let result = result?;
    if let Some(lab) = reported
        .as_deref_mut()
        .and_then(|observed| observed.lab.as_mut())
    {
        // The applied tier is the runner's report, not the requested level
        // or a provider's statement about the tier it served.
        let status_deadline = deadline.min(tokio::time::Instant::now() + CLEANUP_GRACE);
        if let Ok(Ok(status)) = tokio::time::timeout_at(
            status_deadline,
            client.child_status(child, RunStatusRequest::new().with_run_id(&run_id)),
        )
        .await
        {
            lab.applied = status.usage.and_then(|usage| usage.service_tier_applied);
        }
    }
    if let Some(observed) = reported.as_deref_mut().filter(|_| send == SendKind::Bench) {
        observed.bench_terminal =
            Some(serde_json::to_value(&result).expect("run status serializes"));
    }
    if result.state != states::COMPLETED {
        if let Some(app) = client.own_app_harness() {
            if let Some(error) = result.error.as_ref().filter(|error| app_failure(error)) {
                if let Some(wait) = AccountWait::own_app_wait(
                    app,
                    &error.provider_code,
                    &error.message,
                    error.retry_after_secs,
                    send,
                    now_ms(),
                ) {
                    // A deleted chat is permanently unavailable whichever side
                    // of dispatch the owner first noticed its deletion on.
                    if wait.code == "chat_deleted" {
                        return Err(SummaryError::NeverRan(wait).into());
                    }
                    if error.class == mc_ports::own_app::NEVER_STARTED {
                        if let Some(observed) = reported.as_deref_mut() {
                            observed.never_delivered = true;
                        }
                        let error = if matches!(wait.code.as_str(), "limit" | "sign_in") {
                            SummaryError::AccountWait(wait)
                        } else {
                            SummaryError::NeverRan(wait)
                        };
                        return Err(error.into());
                    }
                    return Err(SummaryError::PaidThenWait {
                        error: error.message.clone(),
                        wait,
                    }
                    .into());
                }
            }
        }
        if let Some(code) = super::payer::terminal(client, child, &result).await {
            let ids = super::payer::SendIds::new(child, send_id, Some(&run_id));
            let receipt = timeout_at(
                deadline.min(Instant::now() + CLEANUP_GRACE),
                client.child_send_status(child, SendStatusRequest::new(send_id)),
            )
            .await;
            if matches!(&receipt, Ok(Some(Ok(reply))) if super::payer::not_delivered(reply, Some(&run_id)))
            {
                return Err(SummaryError::Payer(super::payer::Exit::held(code, ids)).into());
            }
            if code == super::payer::PENDING
                && !result.usage.as_ref().is_some_and(|usage| usage.steps != 0)
                && run_usage.is_none()
            {
                return Err(SummaryError::Payer(super::payer::Exit::held(code, ids)).into());
            }
            let code = match receipt {
                Ok(Some(Err(error)))
                    if error.code.as_deref() == Some(super::payer::IDENTITY_CHANGED) =>
                {
                    super::payer::IDENTITY_CHANGED
                }
                _ => code,
            };
            return payer_reply(
                super::payer::unscoped(client, child, ids, code).await,
                usage,
            );
        }
        if placement::in_result(&result) {
            // A finished send may have been delivered without a model step.
            // Refund the attempt without rewriting its delivery observation.
            return Err(placement::summary_error(send).into());
        }
        if let Some(observed) = reported.as_deref_mut() {
            // Runner and provider error messages/codes can quote the prompt.
            // Persist only recognized classes, never fields from the response.
            observed.error_class = match result.error.as_ref().map(|error| error.class.as_str()) {
                Some("transient") => Some("transient"),
                Some("permanent") => Some("permanent"),
                Some("provider") => Some("provider_error"),
                _ => None,
            };
        }
        if let Some(class) = never_started(&result) {
            if let Some(observed) = reported.as_deref_mut() {
                observed.never_delivered = true;
            }
            let cause = result
                .error
                .as_ref()
                .and_then(|error| error.cause.as_deref())
                .unwrap_or("unknown");
            tracing::info!(target: "mc_module::summary::run",
                session = %child.session.session,
                operation = %send.name(),
                class,
                %cause,
                "ck-mc: session: the request never ran"
            );
            return Err(never_ran(class, send).into());
        }
        if let Some((hold, error)) = Hold::ended(&result) {
            let wait = hold.wait(error.cause.as_deref(), send);
            // An error alone does not prove that the queued words never ran.
            // Only the matching send receipt can establish non-delivery.
            if run_usage.is_none()
                && matches!(
                    timeout_at(
                        deadline.min(Instant::now() + CLEANUP_GRACE),
                        client.child_send_status(child, SendStatusRequest::new(send_id)),
                    ).await,
                    Ok(Some(Ok(reply))) if reply.state == send_states::NOT_DELIVERED
                        && reply.reason.as_deref() == Some(hold.code())
                        && reply.run_id.as_deref() == Some(run_id.as_str())
                )
            {
                if let Some(observed) = reported.as_deref_mut() {
                    observed.never_delivered = true;
                }
                return Err(SummaryError::NeverRan(wait).into());
            }
            // A runner that asks only after the words are in the chat gives them
            // the ordinary receipt. Without a model step nothing failed or was
            // paid, but the same words must not go into that chat again.
            if hold != Hold::Catalog && run_usage.is_none() {
                return Err(SummaryError::AccountWait(wait).into());
            }
            return Err(SummaryError::PaidThenWait {
                error: hold.cut_short().into(),
                wait,
            }
            .into());
        }
        // The stretch writer can reselect refused accounts, but has no
        // person-wait path. Keep its failure ladder for terminal errors.
        if let Some(mut wait) = AccountWait::of_ended_run(&result, send, now_ms()).filter(|wait| {
            wait.person_ending.is_none()
                || !matches!(send, SendKind::Stretch | SendKind::StretchShorten)
        }) {
            // After accepting a summary's send, only a non-delivery receipt or
            // a complete count of zero model steps proves it can start over.
            if matches!(send, SendKind::TurnOne | SendKind::Stretch)
                && !result
                    .usage
                    .as_ref()
                    .is_some_and(|usage| usage.steps == 0 && usage.unreported_steps == 0)
            {
                wait.disallow_covered_fallback();
            }
            if let Some(observed) = reported.as_deref_mut() {
                observed.never_delivered = true;
                observed.person_ending = wait.person_ending.is_some();
                if observed.person_ending {
                    observed.error_class = None;
                }
            }
            // A run that reached a spending limit is over, whoever it names.
            if wait.person_ending.is_none()
                && wait.spend_limit().is_none()
                && AccountWait::of_person(&result, send, now_ms()).is_some()
            {
                cancel_waiting(client, child, &run_id, None).await;
            }
            return Err(SummaryError::AccountWait(wait).into());
        }
        let retry_at = caller_next_ms(&result).filter(|_| {
            result
                .error
                .as_ref()
                .is_some_and(|error| error.provider_code == "transient")
        });
        let failure = RunFailure {
            state: result.state,
            error: result.error.map(Box::new),
            reason: result.reason.filter(|reason| !reason.is_empty()),
        };
        if let Some(reason) = failure
            .reason
            .as_deref()
            .or_else(|| failure.message().is_empty().then_some("no reason given"))
        {
            tracing::info!(target: "mc_module::summary::run",
                session = %child.session.session,
                %run_id,
                state = %failure.state,
                %reason,
                "ck-mc: a child run ended without completing"
            );
        }
        if let Some(next_ms) = retry_at {
            let error = if failure.message().is_empty() {
                failure.to_string()
            } else {
                failure.detail().into_owned()
            };
            return Err(CallError::RetryAt { next_ms, error });
        }
        if failure
            .policy_error()
            .is_some_and(|error| error.class == "host_refused")
        {
            if let Some(observed) = reported {
                observed.never_delivered = true;
            }
            return Err(CallError::HostRefused(SummaryError::RunFailed(failure)));
        }
        if failure.state == states::MAX_STEPS {
            return Ok(Ended {
                run_id,
                reply: Reply {
                    length_capped: false,
                    steps: result.usage.as_ref().map(|usage| usage.steps),
                    text: result
                        .final_message
                        .map(|message| message.text)
                        .unwrap_or_default(),
                },
                step_capped: true,
                failure: Some(failure),
            });
        }
        return Err(SummaryError::RunFailed(failure).into());
    }
    completed_result(result).map_err(CallError::from)
}

fn completed_result(result: RunResult) -> Result<Ended, SummaryError> {
    // A reply without text still has an empty final message. Only a missing
    // reply, not an unusable one, can leave the outcome unknown.
    if result.final_message.is_none() && result.structured_output.is_none() {
        return Err(SummaryError::OutcomeUnknown(
            "the completed run has no final message".into(),
        ));
    }
    Ok(Ended {
        run_id: result.run_id,
        reply: Reply {
            length_capped: result.finish == Some(Finish::Length),
            steps: result.usage.as_ref().map(|usage| usage.steps),
            text: result
                .final_message
                .map(|message| message.text)
                .unwrap_or_default(),
        },
        step_capped: false,
        failure: None,
    })
}

pub(super) fn payer_reply(
    recovery: super::payer::Read,
    usage: &mut Option<StepUsage>,
) -> Result<Ended, CallError> {
    match recovery {
        super::payer::Read::Finished(result) => {
            let mut reported = None;
            remember_usage(&result, None, &mut reported);
            if let Some(reported) = reported {
                *usage = Some(reported);
            }
            completed_result(*result).map_err(CallError::from)
        }
        super::payer::Read::Exit(exit) => Err(SummaryError::Payer(exit).into()),
    }
}

async fn before_resend(
    reading: Option<&crate::stop_session::Reading>,
    pause: impl std::future::Future<Output = ()>,
) {
    tokio::select! {
        _ = crate::stop_session::Reading::requested(reading) => {},
        () = pause => {},
    }
}

fn observe_withdrawal(observed: Option<&mut ObservedSend>, error: &SummaryError) {
    if let Some(observed) = observed {
        observed.never_delivered = matches!(
            error.bookkeeping(),
            SummaryError::NeverRan(_) | SummaryError::AccountWait(_)
        );
    }
}

/// Withdraw a queued send whose wait ended before the runner named its run.
/// The wait ends at the time limit, on a stop, on a changed pack, or on a
/// permanent refusal of a retry (`refused`), which is logged where it arrives.
/// `Ok` is the run that started before the withdrawal.
#[allow(clippy::too_many_arguments)]
async fn queued_timeout<C: RunnerClient>(
    client: &C,
    child: &Child,
    submission: Option<&str>,
    request: &SendRequest,
    wait: &mut RunWait<'_>,
    replayed: &mut bool,
    refused: bool,
    fence: Option<&SendFence<'_>>,
    attribution: Option<&crate::attribution::Attribution<'_>>,
) -> Result<String, SummaryError> {
    use crate::stop_session::{Outcome, Reading};

    let stop = wait.reading.and_then(Reading::deadline);
    let mut outcome = Outcome::Unconfirmed;
    if let Some(submission) = submission {
        let now = Instant::now();
        let cleanup = now + CLEANUP_GRACE;
        let follow = stop.unwrap_or(if now < wait.deadline {
            wait.deadline
        } else {
            cleanup
        });
        match retract_queued(
            client,
            child,
            submission,
            request,
            stop.unwrap_or(cleanup),
            follow,
            replayed,
            fence,
            attribution,
        )
        .await
        {
            Retraction::Retracted => {
                let error = never_ran(send_states::NOT_DELIVERED, wait.send);
                if let Some(reading) = wait.reading.filter(|_| stop.is_some()) {
                    reading.completed(Outcome::Stopped);
                    return Err(error.interrupted_by_stop());
                }
                return Err(error);
            }
            Retraction::NotDelivered(why, run_id) => {
                let deadline = stop.unwrap_or(cleanup);
                let error = why
                    .error(client, child, run_id.as_deref(), wait.send, deadline)
                    .await;
                if let Some(reading) = wait.reading.filter(|_| stop.is_some()) {
                    reading.completed(Outcome::Finished);
                    return Err(error.interrupted_by_stop());
                }
                return Err(error);
            }
            Retraction::Started(run_id) => {
                wait.deadline = follow;
                return Ok(run_id);
            }
            Retraction::StartedWithoutId => return Err(withdrawal_uncertain(wait.reading)),
            Retraction::OutcomeUnknown(error) => {
                let error = SummaryError::OutcomeUnknown(error);
                if let Some(reading) = wait.reading.filter(|_| stop.is_some()) {
                    reading.completed(Outcome::Unconfirmed);
                    return Err(error.interrupted_by_stop());
                }
                return Err(error);
            }
            Retraction::Refused => outcome = Outcome::Refused,
            Retraction::Unconfirmed => {}
            Retraction::InputDeleted => return Err(SummaryError::InputDeleted),
        }
        if stop.is_none() && !refused {
            tracing::warn!(target: "mc_module::summary::run",
                %submission,
                session = %child.session.session,
                "ck-mc: queued summarizer submission timed out without confirmed withdrawal"
            );
        }
    }
    if let Some(reading) = wait.reading.filter(|_| stop.is_some()) {
        reading.completed(outcome);
        return Err(SummaryError::Uncertain(TIMED_OUT.into()).interrupted_by_stop());
    }
    Err(SummaryError::Uncertain(TIMED_OUT.into()))
}

enum Retraction {
    Retracted,
    NotDelivered(NotDelivered, Option<String>),
    Started(String),
    StartedWithoutId,
    OutcomeUnknown(String),
    Refused,
    Unconfirmed,
    InputDeleted,
}

#[allow(clippy::too_many_arguments)]
async fn retract_queued<C: RunnerClient>(
    client: &C,
    child: &Child,
    submission: &str,
    request: &SendRequest,
    retract_deadline: Instant,
    deadline: Instant,
    replayed: &mut bool,
    fence: Option<&SendFence<'_>>,
    attribution: Option<&crate::attribution::Attribution<'_>>,
) -> Retraction {
    match timeout_at(
        retract_deadline,
        client.retract_child_send(child, submission),
    )
    .await
    {
        Ok(Ok(ChildRetract::Retracted)) => Retraction::Retracted,
        Ok(Ok(ChildRetract::NotPending)) => Retraction::Refused,
        Ok(Err(error)) if !error.outcome_unknown => Retraction::Refused,
        Ok(Ok(ChildRetract::AlreadyStarted)) => {
            let input_deleted =
                || attribution.filter(|attribution| !attribution.permits_send(&child.session));
            let reply = timeout_at(deadline, async {
                if Instant::now() >= deadline {
                    return Err(ClientError::new(TIMED_OUT));
                }
                match client
                    .child_send_status(child, SendStatusRequest::new(&request.send_id))
                    .await
                {
                    Some(status) => status,
                    // This withdrawal proves the send already started. Replay
                    // its exact body once on older runners to discover the ID.
                    None if !*replayed && Instant::now() < deadline => {
                        if input_deleted().is_some() {
                            return Err(ClientError::new("side chat input was deleted"));
                        }
                        *replayed = true;
                        if let Some(fence) = fence {
                            client
                                .send_child_guarded(child, request.clone(), fence.authorize.clone())
                                .await
                        } else {
                            client.send_child(child, request.clone()).await
                        }
                    }
                    None => Err(ClientError::new(TIMED_OUT)),
                }
            })
            .await;
            if let Some(attribution) = input_deleted() {
                attribution.release_after_deletion(&child.session);
                return Retraction::InputDeleted;
            }
            match reply {
                Ok(Ok(reply)) => {
                    if let Some(why) = NotDelivered::of(&reply) {
                        return Retraction::NotDelivered(why, reply.run_id);
                    }
                    if let Some(run_id) = named_send_run(&reply) {
                        return Retraction::Started(run_id.to_owned());
                    }
                }
                Ok(Err(error)) if error.code.as_deref() == Some(crate::client::OUTCOME_UNKNOWN) => {
                    return Retraction::OutcomeUnknown(error.to_string());
                }
                _ => {}
            }
            tracing::warn!(target: "mc_module::summary::run",
                %submission,
                session = %child.session.session,
                "ck-mc: queued send started before withdrawal; could not identify its run"
            );
            Retraction::StartedWithoutId
        }
        _ => Retraction::Unconfirmed,
    }
}

async fn follow_after_withdrawal<C: RunnerClient>(
    client: &C,
    child: &Child,
    run_id: String,
    wait: RunWait<'_>,
    usage: &mut Option<StepUsage>,
    mut reported: Option<&mut ObservedSend>,
) -> Result<Ended, CallError> {
    if let Some(observed) = reported.as_deref_mut() {
        observed.run_id = Some(run_id.clone());
    }
    let reading = wait.reading;
    tokio::select! {
        // The regular run wait can do its own cleanup after the deadline.
        // A withdrawal race must not start a second cleanup window.
        biased;
        _ = tokio::time::sleep_until(wait.deadline) => {},
        result = follow_named_run(client, child, run_id.clone(), wait, usage, reported) => {
            match &result {
                Err(CallError::Summary(error)) if matches!(error.bookkeeping(),
                    SummaryError::Failed(text) | SummaryError::Uncertain(text) if text == TIMED_OUT) => {}
                _ => return result,
            }
        }
    }
    tracing::warn!(target: "mc_module::summary::run",
        %run_id,
        session = %child.session.session,
        "ck-mc: queued send started before withdrawal; its run result did not arrive in time"
    );
    Err(withdrawal_uncertain(reading).into())
}

fn withdrawal_uncertain(reading: Option<&crate::stop_session::Reading>) -> SummaryError {
    let error = SummaryError::Uncertain(TIMED_OUT.into());
    if reading
        .and_then(crate::stop_session::Reading::deadline)
        .is_some()
    {
        error.interrupted_by_stop()
    } else {
        error
    }
}

fn named_send_run(reply: &SendReply) -> Option<&str> {
    // A pending send can already include a run ID.
    match reply.state.as_str() {
        states::ACTIVE | send_states::PENDING | send_states::PAUSED | send_states::FINISHED => {
            reply.run_id.as_deref()
        }
        // The runner refused to start the run of these words. The run has
        // ended and says why, for example which sign-in is missing or when an
        // account is free again, so it is read like any other ended run.
        send_states::NOT_DELIVERED if start_refused(reply) => reply.run_id.as_deref(),
        _ => None,
    }
}

fn start_refused(reply: &SendReply) -> bool {
    reply.reason.as_deref() == Some(cortexkit_role_llm_runner::send::REASON_START_REFUSED)
}

fn record_lab_refusal(observed: &mut ObservedSend, error: &ClientError) {
    observed.never_delivered = !observed.accepted;
    let mut refusal = json!({"code": error.code});
    for field in ["field", "reason"] {
        if let Some(value) = error
            .detail
            .as_ref()
            .and_then(|detail| detail[field].as_str())
        {
            refusal[field] = json!(value);
        }
    }
    observed.lab.as_mut().expect("lab send").refusal = Some(refusal);
}

fn permanent_send_refusal(error: &ClientError) -> bool {
    use cortexkit_role_llm_runner::errors;

    // A newer runner can refuse with a code this build doesn't know. Its
    // class says that asking again is no use.
    let class = |detail: &Value| detail["class"].as_str() == Some("permanent");
    !error.outcome_unknown
        && error.code.as_deref().is_some_and(|code| {
            code == "invalid_request"
                || if errors::CODES.contains(&code) {
                    !errors::is_retryable(code) && !errors::is_wait(code)
                } else {
                    error.detail.as_ref().is_some_and(class)
                }
        })
}

async fn resolve_permanent_refusal<C: RunnerClient>(
    client: &C,
    child: &Child,
    send_id: &str,
    error: ClientError,
    how: &Model<'_>,
) -> Result<String, SummaryError> {
    let detail = error.detail.as_ref().unwrap_or(&Value::Null);
    tracing::warn!(target: "mc_module::summary::run",
        %send_id,
        session = %child.session.session,
        code = error.code.as_deref(),
        %detail,
        "ck-mc: the runner permanently refused a retry of a send it may already hold"
    );
    let reason = send_error(&error);
    match timeout_at(
        how.deadline,
        client.child_send_status(child, SendStatusRequest::new(send_id)),
    )
    .await
    {
        Ok(Some(Ok(reply))) => {
            if let Some(run_id) = named_send_run(&reply) {
                return Ok(run_id.to_owned());
            }
            let status = reply.reason.as_deref().unwrap_or(&reply.state);
            let reason = format!("{reason}; send status: {status}");
            if reply.state == send_states::NOT_DELIVERED {
                if placement::is_send_refusal(&error) {
                    return Err(placement::summary_error(how.send));
                }
                // A spending limit is a permanent refusal of this send, but
                // not a failure of its work.
                let wait = AccountWait::of_refusal(
                    error.code.as_deref().unwrap_or_default(),
                    error.detail.as_ref(),
                    how.send,
                    now_ms(),
                );
                Err(wait.map_or(SummaryError::Failed(reason), SummaryError::AccountWait))
            } else {
                Err(SummaryError::Uncertain(reason))
            }
        }
        Ok(Some(Err(status))) if status.code.as_deref() == Some(crate::client::OUTCOME_UNKNOWN) => {
            Err(SummaryError::OutcomeUnknown(format!(
                "{reason}; send status: {status}"
            )))
        }
        Ok(Some(Err(status))) => Err(SummaryError::Uncertain(format!(
            "{reason}; send status: {status}"
        ))),
        _ => Err(SummaryError::Uncertain(reason)),
    }
}

/// The class of a run that ended before any model was asked: the host never
/// took its prompt, or the runner couldn't reach the credential vault for five
/// minutes. Such a run is no failed attempt.
pub fn never_started(run: &RunResult) -> Option<&'static str> {
    use cortexkit_role_llm_runner::errors::run_error_classes::HANDOVER_FAILED;

    let class = &run.error.as_ref()?.class;
    (run.state == states::ERROR)
        .then(|| {
            [HANDOVER_FAILED, CREDENTIAL_VAULT_UNAVAILABLE]
                .into_iter()
                .find(|known| known == class)
        })
        .flatten()
}

/// Reuse the session's wait scheduler, but not its failure accounting or
/// the one-minute minimum delay for account waits. An unavailable host gets bounded
/// probes at the existing transient backoff, not a retry on every notice.
fn never_ran(code: &str, send: SendKind) -> SummaryError {
    SummaryError::NeverRan(runner_wait(code, send, backoff(MAX_RETRIES - 1)))
}

/// The wait of a dreamer run whose send the runner kept refusing with `code`
/// although it calls that passing. It says nothing about the model, and as a
/// failure of the model it would end the run and drop its remaining batches.
pub fn unsent_wait(code: &str, floor: Duration) -> AccountWait {
    let delay = backoff(MAX_RETRIES - 1).max(floor);
    runner_wait(code, SendKind::Dream, delay)
}

pub(super) fn runner_wait(code: &str, send: SendKind, delay: Duration) -> AccountWait {
    let at_ms = now_ms();
    AccountWait {
        code: code.to_owned(),
        at_ms,
        until_ms: at_ms.saturating_add(delay.as_millis() as i64),
        send,
        refusal: None,
        cause: crate::summary::account_wait::Cause::RetryFloor,
        person_ending: None,
        no_model: None,
        spend_limit: None,
    }
}

/// Why a send was never delivered, where that names a wait.
#[derive(Clone, Copy)]
enum NotDelivered {
    Hold(Hold),
    SpendLimit,
}

impl NotDelivered {
    fn of(reply: &SendReply) -> Option<Self> {
        match reply.reason.as_deref()? {
            _ if reply.state != send_states::NOT_DELIVERED => None,
            REASON_SPEND_LIMIT_REACHED => Some(Self::SpendLimit),
            reason => Hold::of(reason).map(Self::Hold),
        }
    }

    /// The receipt proves that the words did not run, but only the error of
    /// the paired run carries the cause or the limit. If that read fails, the
    /// wait is the longer one.
    async fn error<C: RunnerClient>(
        self,
        client: &C,
        child: &Child,
        run_id: Option<&str>,
        send: SendKind,
        deadline: Instant,
    ) -> SummaryError {
        let result = if let Some(run_id) = run_id {
            timeout_at(
                deadline.min(Instant::now() + CLEANUP_GRACE),
                client.child_result(child, RunResultRequest::new(run_id)),
            )
            .await
            .ok()
            .and_then(Result::ok)
        } else {
            None
        };
        match self {
            Self::Hold(hold) => {
                let ended = result.as_ref().and_then(Hold::ended);
                let cause = ended
                    .filter(|(ended, _)| *ended == hold)
                    .and_then(|(_, error)| error.cause.as_deref());
                SummaryError::NeverRan(hold.wait(cause, send))
            }
            Self::SpendLimit => {
                let error = result.as_ref().and_then(|result| result.error.as_ref());
                let detail = error
                    .filter(|error| error.provider_code == SPEND_LIMIT_REACHED)
                    .and_then(|error| error.detail.as_ref());
                SummaryError::AccountWait(AccountWait::of_spend_limit(detail, send, now_ms()))
            }
        }
    }
}

#[cfg(any(test, feature = "test-support"))]
#[path = "session_class_tests.rs"]
pub mod session_class_tests;

#[path = "lab_store.rs"]
pub mod lab_store;

#[cfg(test)]
#[path = "pending_send_tests.rs"]
mod pending_send_tests;

#[cfg(test)]
#[path = "run_wake_tests.rs"]
mod run_wake_tests;

#[cfg(any(test, feature = "test-support"))]
#[path = "never_ran_tests.rs"]
pub mod never_ran_tests;

#[cfg(any(test, feature = "test-support"))]
#[path = "catalog_withdrawn_tests.rs"]
pub mod catalog_withdrawn_tests;

#[cfg(test)]
#[path = "hold_tests.rs"]
mod hold_tests;

#[cfg(test)]
#[path = "harness_tests.rs"]
mod harness_tests;

#[cfg(any(test, feature = "test-support"))]
#[path = "account_wait_send_tests.rs"]
pub mod account_wait_send_tests;

#[cfg(test)]
#[path = "run_awaits_tests.rs"]
pub(crate) mod run_awaits_tests;

#[cfg(any(test, feature = "test-support"))]
#[path = "run_awaits_fixture_tests.rs"]
pub mod run_awaits_fixture;

#[cfg(test)]
#[path = "send_awaits_tests.rs"]
mod send_awaits_tests;

#[cfg(test)]
#[path = "start_refused_tests.rs"]
mod start_refused_tests;

#[cfg(test)]
#[path = "vault_wait_tests.rs"]
mod vault_wait_tests;

#[cfg(test)]
#[path = "temperature_tests.rs"]
mod temperature_tests;

#[cfg(test)]
#[path = "retention_tests.rs"]
mod retention_tests;

#[cfg(test)]
#[path = "one_summarizer_tests.rs"]
mod one_summarizer_tests;

#[cfg(test)]
#[path = "attribution_tests.rs"]
mod attribution_tests;

/// A summarizer run's own parameters, which ride beside llm-runner's fields
/// of `session.send`: the model routing picked and its decision, the system
/// prompt, one model step and, on the send that creates the child, no tools.
fn run_params(how: &Model<'_>, temperature: bool) -> Map<String, Value> {
    run_params_with(how, temperature.then(|| json!(TEMPERATURE)))
}

/// [`run_params`] with the sampling temperature given as the value to send,
/// or `None` to send none.
fn run_params_with(how: &Model<'_>, temperature: Option<Value>) -> Map<String, Value> {
    let mut model = json!({
        "provider": how.model.provider,
        "model": how.model.model,
    });
    if let Some(variant) = &how.model.variant {
        model["variant"] = json!(variant);
    }
    let mut generation = json!({"max_output_tokens": how.output_tokens});
    if let Some(temperature) = temperature {
        generation["temperature"] = temperature;
    }
    // Built member by member in the order a planless call always used, so
    // its bytes don't change.
    let mut params = Map::new();
    params.insert("model".into(), model);
    if how.plan.is_none() {
        params.insert("system".into(), json!(how.system));
    }
    params.insert("generation".into(), generation);
    let steps = how.plan.map_or(1, |plan| plan.max_steps);
    params.insert("stop_when".into(), json!({"max_steps": steps}));
    if how.plan.is_none() && !how.continuation {
        params.insert("tools".into(), json!([]));
    }
    params
}

/// A run's usage as one step's. `prompt_tokens` is the whole prompt the run
/// sent, as `StepUsage` defines it: the runner's `input_tokens` counts only
/// input that was neither read from nor written to the prompt cache, so the
/// cache reads and writes are added back. The dreamer (Magic Context's
/// scheduled memory upkeep) adds these up across a run's batches to hold
/// the run to its token budget, and a tool-using batch sends most of its
/// prompt from the cache, so counting the uncached part alone let a run
/// spend several times its budget.
fn step_usage(run: &cortexkit_role_llm_runner::usage::RunUsage) -> StepUsage {
    let mut usage = StepUsage::new();
    usage.prompt_tokens = [
        run.input_tokens,
        run.cached_input_tokens,
        run.cache_write_tokens,
    ]
    .into_iter()
    .flatten()
    .reduce(|total, part| total + part);
    usage.cache_read_tokens = run.cached_input_tokens;
    usage.cache_write_tokens = run.cache_write_tokens;
    usage.output_tokens = run.output_tokens;
    usage.reasoning_tokens = run.reasoning_tokens;
    usage
}

#[cfg(test)]
mod step_usage_tests {
    use super::step_usage;

    fn run_usage(value: serde_json::Value) -> cortexkit_role_llm_runner::usage::RunUsage {
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn the_prompt_counts_cache_reads_and_writes() {
        let usage = step_usage(&run_usage(serde_json::json!({
            "steps": 3, "unreported_steps": 0,
            "input_tokens": 100, "cached_input_tokens": 900,
            "cache_write_tokens": 50, "output_tokens": 20, "by_model": []
        })));
        assert_eq!(usage.prompt_tokens, Some(1_050));
        assert_eq!(usage.cache_read_tokens, Some(900));
        assert_eq!(usage.output_tokens, Some(20));
    }

    #[test]
    fn an_unreported_prompt_stays_unknown() {
        let usage = step_usage(&run_usage(serde_json::json!({
            "steps": 0, "unreported_steps": 0
        })));
        assert_eq!(usage.prompt_tokens, None);
        let usage = step_usage(&run_usage(serde_json::json!({
            "steps": 1, "unreported_steps": 0,
            "cached_input_tokens": 400, "by_model": []
        })));
        assert_eq!(usage.prompt_tokens, Some(400));
    }
}

/// The usage of several calls on one decision, added up. A count either
/// call left out stays as the other reported it.
pub fn add_usage(total: Option<StepUsage>, more: &StepUsage) -> StepUsage {
    let Some(total) = total else {
        return *more;
    };
    let sum = |a: Option<u64>, b: Option<u64>| match (a, b) {
        (None, None) => None,
        (a, b) => Some(a.unwrap_or(0) + b.unwrap_or(0)),
    };
    let mut usage = StepUsage::new();
    usage.prompt_tokens = sum(total.prompt_tokens, more.prompt_tokens);
    usage.cache_read_tokens = sum(total.cache_read_tokens, more.cache_read_tokens);
    usage.cache_write_tokens = sum(total.cache_write_tokens, more.cache_write_tokens);
    usage.output_tokens = sum(total.output_tokens, more.output_tokens);
    usage.reasoning_tokens = sum(total.reasoning_tokens, more.reasoning_tokens);
    usage
}

/// Preserve the diagnostic text for the named `transient` refusal.
const RUNNER_TRANSIENT: &str = "the runner refused it as transient: ";

/// A failed `session.send`: an account wait when the runner refused it as
/// one, a short wait when the runner was restarting and the send never left,
/// or a refusal that the runner may accept after a short delay.
fn send_refused(error: &crate::client::ClientError, send: SendKind) -> SummaryError {
    if placement::is_send_refusal(error) {
        return placement::summary_error(send);
    }
    // The daemon refused the route because the runner module is reloading or
    // not up yet, and proved nothing was sent. That says nothing about the
    // model or the words, so probe again after the transient backoff instead
    // of failing the run: a dreamer run would otherwise end `failed` and drop
    // its remaining batches.
    if !error.outcome_unknown {
        if let Some(code @ ("module_reloading" | "target_unavailable")) = error.code.as_deref() {
            return never_ran(code, send);
        }
        if let Some(hold) = error.code.as_deref().and_then(Hold::of) {
            let cause = error
                .detail
                .as_ref()
                .and_then(|detail| detail["cause"].as_str());
            return SummaryError::NeverRan(hold.wait(cause, send));
        }
    }
    let wait = error.code.as_deref().and_then(|code| {
        AccountWait::of_refusal(
            code,
            error.detail.as_ref(),
            send,
            super::account_wait::now_ms(),
        )
    });
    if let Some(wait) = wait {
        return SummaryError::AccountWait(wait);
    }
    let detail = error.detail.as_ref().unwrap_or(&Value::Null);
    let transient = error.code.as_deref() == Some("transient")
        || detail.get("class").and_then(Value::as_str) == Some("transient");
    let text = send_error(error);
    if transient {
        if let Some(floor) = retry_floor(refusal_retry_after_secs(detail)) {
            let unsent = (!error.outcome_unknown)
                .then(|| error.code.clone().unwrap_or_else(|| "transient".into()));
            return SummaryError::RetryableSend {
                error: text,
                floor,
                unsent,
            };
        }
    }
    SummaryError::Failed(text)
}

/// A failed `session.send` as the run's error text.
fn send_error(error: &crate::client::ClientError) -> String {
    if error.code.as_deref() == Some("transient") {
        format!("session.send: {RUNNER_TRANSIENT}{}", error.message)
    } else {
        format!("session.send: {error:?}")
    }
}

/// The least wait the runner asked for before a retry, or `None` when it
/// asked for more than 30 seconds: a long provider cooldown is a reason to
/// move on to another model, not to make this route wait. A missing or
/// invalid hint is a floor of zero, so the retry waits the ordinary backoff.
fn retry_floor(hint: Option<f64>) -> Option<Duration> {
    let seconds = hint
        .filter(|seconds| seconds.is_finite() && *seconds >= 0.0)
        .unwrap_or_default();
    (seconds <= MAX_RETRY_HINT.as_secs_f64()).then(|| Duration::from_secs_f64(seconds))
}

/// The wait before retry `retry` (0 or 1): 2 to 3 s, then 6 to 8 s, with
/// jitter so parallel sessions do not retry together.
pub(crate) fn backoff(retry: usize) -> Duration {
    let jitter = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| u64::from(elapsed.subsec_nanos()));
    let (base, spread) = if retry == 0 {
        (2_000, 1_001)
    } else {
        (6_000, 2_001)
    };
    Duration::from_millis(base + jitter % spread)
}

/// The messages from `job.from` up to `job.until`, in full.
pub async fn read_range<C: crate::reads::EntryReader>(
    client: &C,
    job: &Request,
) -> Result<Vec<cortexkit_role_compaction::read::Entry>, String> {
    crate::reads::full_range(
        client,
        &job.session,
        job.from,
        job.until,
        job.limits,
        crate::reads::Purpose::SummaryChunk,
        |_| false,
    )
    .await
}

/// Whether a run in `state` has not ended: active, paused, or `pending`,
/// stored and not yet handed to the host.
fn still_running(state: &str) -> bool {
    matches!(
        state,
        states::ACTIVE | states::PAUSED | send_states::PENDING
    )
}

pub(super) struct RunWait<'a> {
    pub(super) deadline: tokio::time::Instant,
    pub(super) send: SendKind,
    pub(super) send_id: &'a str,
    pub(super) reading: Option<&'a crate::stop_session::Reading>,
    pub(super) recorded_state: Option<&'a str>,
}

/// Wait for a run's result until its deadline or when a session stop wakes
/// the reader. Between reads it sleeps the poll interval, or less when the
/// runner's run-end event wakes it ([`crate::run_ends`]). A runner may resume
/// a paused run by itself, so keep polling unless the pause names an account
/// limit or the person's spending limit. Then cancel now: the work can try
/// another account or wait without a run, and neither pause ends soon.
async fn wait_for<C: RunnerClient>(
    client: &C,
    child: &Child,
    run_id: &str,
    RunWait {
        deadline,
        send,
        send_id,
        reading,
        recorded_state,
    }: RunWait<'_>,
    usage: &mut Option<StepUsage>,
    mut observed: Option<&mut ObservedSend>,
) -> Result<RunResult, SummaryError> {
    use crate::stop_session::{Outcome, Reading};

    // Registered before the first read: an event that comes after that read
    // wakes the next pause, and one that came before it means the read
    // already sees the run's end.
    let watch = client.run_ends().map(|ends| ends.watch(&child.session));
    let mut last: Option<RunResult> = None;
    let mut reported = None;
    let mut payer_pending_until = None;
    loop {
        let answer = tokio::select! {
            biased;
            answer = tokio::time::timeout_at(deadline, client.child_result(child, RunResultRequest::new(run_id))) => answer,
            _ = Reading::requested(reading) => break,
        };
        let result = match answer {
            Ok(Ok(result)) => {
                payer_pending_until = None;
                result
            }
            Ok(Err(error)) if super::payer::refusal(error.code.as_deref()).is_some() => {
                let code = super::payer::refusal(error.code.as_deref()).expect("payer refusal");
                if code == super::payer::PENDING {
                    let now = Instant::now();
                    let until = *payer_pending_until.get_or_insert_with(|| {
                        deadline.min(now + super::account_wait::UNTRUSTED_LIST_WAIT)
                    });
                    if now < until {
                        tokio::select! {
                            _ = Reading::requested(reading) => break,
                            () = crate::run_ends::pause(watch.as_ref(), until) => {},
                        }
                        continue;
                    }
                }
                let ids = super::payer::SendIds::new(child, send_id, Some(run_id));
                match super::payer::unscoped(client, child, ids, code).await {
                    super::payer::Read::Finished(result) => *result,
                    super::payer::Read::Exit(exit) => {
                        if let Some(reported) = reported {
                            *usage = Some(add_usage(usage.take(), &reported));
                        }
                        return Err(SummaryError::Payer(exit));
                    }
                }
            }
            Ok(Err(error)) if lost_run_refusal(&error) => {
                if let Some(reported) = reported {
                    *usage = Some(add_usage(usage.take(), &reported));
                }
                return Err(SummaryError::OutcomeUnknown(error.to_string()));
            }
            // A lost read does not end a named run. Retry the same run on
            // the next poll rather than abandoning it for another child.
            Ok(Err(_)) if tokio::time::Instant::now() < deadline => {
                tokio::select! {
                    _ = Reading::requested(reading) => break,
                    () = crate::run_ends::pause(watch.as_ref(), deadline) => {},
                }
                continue;
            }
            Ok(Err(_)) | Err(_) => break,
        };
        remember_usage(&result, observed.as_deref_mut(), &mut reported);
        if result.state == "unknown" {
            if let Some(reported) = reported {
                *usage = Some(add_usage(usage.take(), &reported));
            }
            return Err(unknown_run());
        }
        let runner_wait = result
            .awaits
            .as_ref()
            .is_some_and(|wait| wait.party == AwaitParty::Runner);
        if !still_running(&result.state) && !runner_wait {
            if let Some(reading) = reading {
                reading.completed(Outcome::Finished);
            }
            if let Some(observed) = observed.as_deref_mut() {
                observed.finished = true;
                observed.terminal_usage = result.usage.is_some();
            }
            if let Some(reported) = reported {
                *usage = Some(add_usage(usage.take(), &reported));
            }
            return Ok(result);
        }
        let limit_paused = result.state == states::PAUSED
            && AccountWait::of_paused_run(&result, None, send, now_ms())
                .is_some_and(|wait| wait.refusal.is_some() || wait.spend_limit().is_some());
        last = Some(result);
        if limit_paused || tokio::time::Instant::now() >= deadline {
            break;
        }
        tokio::select! {
            _ = Reading::requested(reading) => break,
            () = crate::run_ends::pause(watch.as_ref(), deadline) => {},
        }
    }
    let result = if payer_pending_until.is_some() {
        // The service could not yet identify the payer for this child. A
        // timeout or stop now does not prove that the original send stayed home.
        let ids = super::payer::SendIds::new(child, send_id, Some(run_id));
        if reading.is_some_and(|reading| reading.deadline().is_some()) {
            if let Some(reading) = reading {
                reading.completed(Outcome::Stopped);
            }
            Err(SummaryError::Payer(super::payer::Exit::Unreachable {
                changed: false,
                by_person: false,
                ids,
            }))
        } else {
            match super::payer::unscoped(client, child, ids, super::payer::PENDING).await {
                super::payer::Read::Finished(result) => Ok(*result),
                super::payer::Read::Exit(exit) => Err(SummaryError::Payer(exit)),
            }
        }
    } else {
        stop_waiting(client, child, run_id, last, send, reading, recorded_state).await
    };
    if let Ok(result) = &result {
        remember_usage(result, observed.as_deref_mut(), &mut reported);
        if let Some(observed) = observed {
            observed.finished = !still_running(&result.state);
            observed.terminal_usage = observed.finished && result.usage.is_some();
        }
    }
    if let Some(reported) = reported {
        *usage = Some(add_usage(usage.take(), &reported));
    }
    result
}

fn unknown_run() -> SummaryError {
    SummaryError::OutcomeUnknown("the runner does not know the run".into())
}

fn lost_run_refusal(error: &ClientError) -> bool {
    matches!(
        error.code.as_deref(),
        Some(crate::client::OUTCOME_UNKNOWN | "unknown_run" | "unknown_session")
    )
}

fn known_run_result(
    result: Result<RunResult, ClientError>,
) -> Result<Option<RunResult>, SummaryError> {
    match result {
        Ok(result) if result.state == "unknown" => Err(unknown_run()),
        Err(error) if lost_run_refusal(&error) => {
            Err(SummaryError::OutcomeUnknown(error.to_string()))
        }
        Ok(result) => Ok(Some(result)),
        Err(_) => Ok(None),
    }
}

fn remember_usage(
    result: &RunResult,
    observed: Option<&mut ObservedSend>,
    reported: &mut Option<StepUsage>,
) {
    let Some(usage) = &result.usage else { return };
    if let Some(observed) = observed {
        observed.usage = Some(usage.clone());
    }
    if usage.steps > 0
        || [
            usage.input_tokens,
            usage.cached_input_tokens,
            usage.cache_write_tokens,
            usage.output_tokens,
            usage.reasoning_tokens,
        ]
        .into_iter()
        .flatten()
        .any(|tokens| tokens > 0)
    {
        // Each read reports usage for the whole child run, not a delta.
        *reported = Some(step_usage(usage));
    }
}

/// Read status before cancelling: cancellation may clear the wait. Older
/// runners may not serve status, so the last result remains the fallback.
async fn stop_waiting<C: RunnerClient>(
    client: &C,
    child: &Child,
    run_id: &str,
    last: Option<RunResult>,
    send: SendKind,
    reading: Option<&crate::stop_session::Reading>,
    recorded_state: Option<&str>,
) -> Result<RunResult, SummaryError> {
    use crate::stop_session::{Outcome, Reading};

    if let Some(result) = last.as_ref().filter(|result| !still_running(&result.state)) {
        if let Some(reading) = reading {
            reading.completed(Outcome::Finished);
        }
        return Ok(result.clone());
    }
    let status = client.child_status(child, RunStatusRequest::new().with_run_id(run_id));
    tokio::pin!(status);
    let status = tokio::select! {
        biased;
        _ = Reading::requested(reading) => {
            // Status can prove the run has already ended. A stalled status
            // read must still leave time for the actual cancellation.
            let deadline = reading.and_then(Reading::deadline).expect("stop was requested");
            tokio::time::timeout_at(deadline.min(tokio::time::Instant::now() + Duration::from_secs(1)), &mut status).await
        }
        result = tokio::time::timeout(CLEANUP_GRACE, &mut status) => result,
    }
    .ok()
    .and_then(Result::ok);
    if let Some(status) = status
        .as_ref()
        .filter(|status| placement::in_status(status))
    {
        // Status already names the terminal error; do not cancel the run or
        // turn a missing result into a model failure.
        if let Some(reading) = reading {
            reading.completed(Outcome::Finished);
        }
        let mut result = RunResult::new(run_id, states::ERROR);
        result.error.clone_from(&status.error);
        result.usage.clone_from(&status.usage);
        return Ok(result);
    }
    let stop_deadline = reading.and_then(Reading::deadline);
    let status_state = status.as_ref().map(|status| status.state.as_str());
    if status_state == Some("unknown") && stop_deadline.is_none() {
        return Err(unknown_run());
    }
    let run_state = status_state.or(recorded_state);
    let unread = recorded_state.is_some() && status.is_none() && last.is_none();
    let resume = status
        .as_ref()
        .and_then(|status| status.resume_not_before_ms);
    let mut run = last.unwrap_or_else(|| RunResult::new(run_id, states::ACTIVE));
    let cancel = run_state.map_or_else(
        || still_running(&run.state),
        |state| still_running(state) || state == "unknown",
    );
    if let Some(deadline) = stop_deadline.filter(|_| !cancel) {
        return finished_before_cancel(
            client,
            child,
            run_id,
            reading.expect("stop was requested"),
            deadline,
        )
        .await;
    }
    if !cancel {
        // Status proves there is nothing to cancel, but only the result can
        // supply the terminal reply or error. Read it once within cleanup.
        if let Some(reading) = reading {
            reading.completed(Outcome::Finished);
        }
        let result = tokio::time::timeout(
            CLEANUP_GRACE,
            client.child_result(child, RunResultRequest::new(run_id)),
        )
        .await;
        if let Ok(result) = result {
            if let Some(result) =
                known_run_result(result)?.filter(|result| !still_running(&result.state))
            {
                return Ok(result);
            }
        }
        if recorded_state.is_some() && run_state == Some(states::COMPLETED) {
            return Err(SummaryError::OutcomeUnknown(
                "the completed run's result could not be read".into(),
            ));
        }
        return Err(SummaryError::Failed(TIMED_OUT.into()));
    }
    if let Some(status) = status {
        // Without a caller- or person-owned wait, keep the run result's
        // existing error and reason instead of adopting status diagnostics.
        if status
            .awaits
            .as_ref()
            .is_some_and(|wait| matches!(wait.party, AwaitParty::Caller | AwaitParty::Person))
        {
            run.error = status.error.or(run.error);
            run.reason = status.reason.map(String::from).or(run.reason);
        }
        if status.awaits.is_some() {
            run.awaits = status.awaits;
        }
    }
    let now = now_ms();
    let person = AccountWait::of_person(&run, send, now);
    let wait = person
        .clone()
        .or_else(|| {
            if run.state == states::PAUSED {
                AccountWait::of_paused_run(&run, resume, send, now)
            } else {
                AccountWait::of_ended_run(&run, send, now).filter(|_| {
                    run.awaits
                        .as_ref()
                        .is_some_and(|wait| wait.party == AwaitParty::Caller)
                })
            }
        })
        .or_else(|| {
            caller_next_ms(&run)
                .filter(|_| {
                    run.error
                        .as_ref()
                        .is_some_and(|error| error.provider_code == "transient")
                })
                .map(|next| AccountWait::retry_at(next, send, now))
        });
    let outcome = cancel_waiting(client, child, run_id, stop_deadline).await;
    if let Some(reading) = reading {
        if let Some(deadline) = reading.deadline().filter(|_| outcome == Outcome::Finished) {
            return finished_before_cancel(client, child, run_id, reading, deadline).await;
        }
        reading.completed(outcome);
    }
    let cancelled = outcome == Outcome::Stopped;
    let error = match wait {
        // The runner resumes this run by itself once the limit has room, so
        // a wait that starts the work again needs proof that it is gone.
        Some(wait) if wait.spend_limit().is_some() && !cancelled => {
            if outcome == Outcome::Finished {
                // The limit was raised meanwhile and the run has ended.
                let read = client.child_result(child, RunResultRequest::new(run_id));
                if let Ok(result) = tokio::time::timeout(CLEANUP_GRACE, read).await {
                    if let Some(result) =
                        known_run_result(result)?.filter(|result| !still_running(&result.state))
                    {
                        return Ok(result);
                    }
                }
            }
            SummaryError::Uncertain(LIMITED_RUN_LEFT.into())
        }
        Some(wait) => SummaryError::AccountWait(wait),
        None if unread && outcome != Outcome::Stopped && stop_deadline.is_none() => {
            SummaryError::OutcomeUnknown("the run's result could not be read".into())
        }
        None if !cancelled => SummaryError::Uncertain(TIMED_OUT.into()),
        None => SummaryError::Failed(TIMED_OUT.into()),
    };
    // When cancellation fails, we saw no failure of the run. The failed
    // cancel has its own warning and reply; it must not count as a summary
    // failure. Keep the same deadline pacing as for a confirmed cancel.
    Err(if reading.and_then(Reading::deadline).is_some() {
        error.interrupted_by_stop()
    } else {
        error
    })
}

async fn finished_before_cancel<C: RunnerClient>(
    client: &C,
    child: &Child,
    run_id: &str,
    reading: &crate::stop_session::Reading,
    deadline: tokio::time::Instant,
) -> Result<RunResult, SummaryError> {
    // A person stopping work does not discard a result that already finished.
    // The stop reply need not wait for local bookkeeping of the result.
    reading.completed(crate::stop_session::Outcome::Finished);
    if let Ok(result) = tokio::time::timeout_at(
        deadline,
        client.child_result(child, RunResultRequest::new(run_id)),
    )
    .await
    {
        if let Some(result) = known_run_result(result)? {
            return Ok(result);
        }
    }
    Err(SummaryError::Uncertain(TIMED_OUT.into()).interrupted_by_stop())
}

/// Cancel a run whose caller has stopped waiting, when the runner
/// serves `run.cancel`. Best effort: a cancel that fails is logged and
/// changes nothing else.
async fn cancel_waiting<C: RunnerClient>(
    client: &C,
    child: &Child,
    run_id: &str,
    stop_deadline: Option<tokio::time::Instant>,
) -> crate::stop_session::Outcome {
    use crate::client::ChildCancel;
    use crate::stop_session::Outcome;

    let deadline = stop_deadline.unwrap_or_else(|| tokio::time::Instant::now() + CLEANUP_GRACE);
    let Ok(cancelled) =
        tokio::time::timeout_at(deadline, client.cancel_child_run_outcome(child, run_id)).await
    else {
        return Outcome::Unconfirmed;
    };
    match (stop_deadline, &cancelled) {
        (None, Ok(ChildCancel::Accepted)) => tracing::info!(target: "mc_module::summary::run",
            %run_id,
            session = %child.session.session,
            "ck-mc: a child run no longer has a reader; cancelled it"
        ),
        (None, Err(error)) => tracing::warn!(target: "mc_module::summary::run",
            %run_id,
            session = %child.session.session,
            %error,
            "ck-mc: a summarizer run was waiting without a reader; cancelling it failed"
        ),
        _ => {}
    }
    match cancelled {
        Ok(ChildCancel::Accepted) => Outcome::Stopped,
        Ok(ChildCancel::NotActive) => Outcome::Finished,
        Err(error) if error.outcome_unknown => Outcome::Unconfirmed,
        _ => Outcome::Refused,
    }
}

#[cfg(test)]
mod tests {
    use super::{truncate_to, TRUNCATION_MARKER};

    /// A chunk over its budget is cut to fit it, ending in the plugin's
    /// marker; one within it is untouched.
    #[test]
    fn an_oversized_chunk_is_cut_to_its_budget() {
        let text = "word ".repeat(10_000);
        let counter = crate::count::Counter::for_model(None);
        let cut = truncate_to(&text, 500, counter);
        assert!(cut.ends_with(TRUNCATION_MARKER));
        assert!(mc_tokenizer::estimate_tokens(&cut) as u64 <= 500);
        assert!(cut.len() > 1_000, "cut far too short: {}", cut.len());
        assert_eq!(truncate_to("short", 500, counter), "short");
    }

    /// A send the runner refused with the code `transient` is retried, while
    /// any other refusal ends the run as before.
    #[test]
    fn a_send_the_runner_refuses_as_transient_is_retried() {
        use super::{send_refused, SendKind};
        let mut transient = crate::client::ClientError::new("session changed during external I/O");
        transient.code = Some("transient".into());
        assert!(send_refused(&transient, SendKind::TurnOne)
            .retry_delay(0)
            .is_some());
        let mut refused = crate::client::ClientError::new("only the session's owner may do this");
        refused.code = Some("scope_owner_mismatch".into());
        assert!(send_refused(&refused, SendKind::TurnOne)
            .retry_delay(0)
            .is_none());
    }

    /// A send the daemon refused because the runner was reloading, with
    /// proof it never left, ends in a short wait rather than a failure. One
    /// that may have reached the runner, or another route refusal, is not.
    #[test]
    fn a_send_refused_while_the_runner_reloads_waits() {
        use super::{send_refused, SummaryError};
        use crate::summary::account_wait::SendKind;
        for code in ["module_reloading", "target_unavailable"] {
            let mut error = crate::client::ClientError::new("route.open failed");
            error.code = Some(code.into());
            match send_refused(&error, SendKind::Dream) {
                SummaryError::NeverRan(wait) => {
                    assert_eq!(wait.code, code);
                    assert!(wait.until_ms > wait.at_ms);
                }
                other => panic!("{code}: {other:?}"),
            }
            error.outcome_unknown = true;
            assert!(matches!(
                send_refused(&error, SendKind::Dream),
                SummaryError::Failed(_)
            ));
        }
        // A refusal the runner itself calls transient.
        let mut busy = crate::client::ClientError::new("no account decision in time");
        busy.code = Some("routing_unavailable".into());
        busy.detail = Some(serde_json::json!({"class": "transient", "retry_after_secs": 30}));
        assert!(matches!(
            send_refused(&busy, SendKind::Dream),
            SummaryError::RetryableSend { unsent: Some(code), .. } if code == "routing_unavailable"
        ));
        busy.outcome_unknown = true;
        assert!(matches!(
            send_refused(&busy, SendKind::Dream),
            SummaryError::RetryableSend { unsent: None, .. }
        ));
        let mut other = crate::client::ClientError::new("route.open failed");
        other.code = Some("target_not_found".into());
        assert!(matches!(
            send_refused(&other, SendKind::Dream),
            SummaryError::Failed(_)
        ));
    }
}
