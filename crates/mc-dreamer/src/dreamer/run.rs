//! One dreamer task run on a model.
//!
//! Routing picks a model for the task's kind (`magic-context.dream.<kind>`)
//! on whatever runner it chooses. The run happens in a child session of
//! Magic Context's own on that runner, in the project's folder, the same way
//! a summary run does ([`crate::summary::run`]): one message with the task's
//! input under the task's system prompt, no tools, one model step, and one
//! reply that the task reads. A task may ask the same child to correct an
//! otherwise usable reply ([`TaskInput::repair`]).
//!
//! A task that reads the project's code gets a tool provider's read-only
//! tools instead (the engine chose the provider, [`super::plan::select_reader`]):
//! its child is created with a fetch plan ([`super::plan`]) on a runner that
//! takes plans, and its run may take as many steps as the task's kind
//! allows. A runner without plans can't run such a task, so its model counts
//! as unusable and the next one is tried. A task with a step cap
//! ([`TaskInput::step_cap`]) runs at most that many steps; a run that
//! reaches it is sent the task's finalize message ([`StepCap::finalize`]) in
//! the same child, and that reply is the
//! run's answer. When it can't be used, the run is skipped
//! ([`TaskError::Skipped`]) instead of trying another model. A code-reading
//! run that completes with a reply its task can't use is asked once, in the
//! same child and for one step, to answer again in the task's format
//! ([`TaskInput::reformat`]); only when that reply can't be used either does
//! the model fail.
//!
//! The task's input is built after the model is chosen, so it can fit the
//! model's window. A transient provider error retries twice on the same
//! model in a new child; a model that still fails, or whose reply the task
//! can't use, is replaced by the next one routing picks without it, at most
//! twice. Every routing decision's outcome is reported back to routing. An
//! account refusal from the runner re-selects on the same ladder, because the
//! wait names one account, not the work. If the ladder is blocked, the engine
//! schedules another try at routing's reset. A route held by a spending limit
//! is not a failure. If routing can prove a selection costs nothing extra,
//! another child can start on that decision, including on the same model's
//! subscription within its allowance. Otherwise the ordinary ladder still
//! applies. Capacity and person-owned waits still park the run without
//! counting a failure.

use std::time::Duration;

use cortexkit_role_compaction::read::{SessionRef, StepUsage};
use cortexkit_role_compaction::setup::ModelRef;
use cortexkit_role_routing::report::Outcome;

use super::tasks::keeper::session::Session as KeeperSession;
use crate::client::{Child, ChildCancel, RunnerClient};
use crate::routing::{self, DreamDemand, Router, DREAM_OUTPUT_TOKENS};
use crate::summary::account_wait::{AccountWait, Reselect, SendKind};
use crate::summary::fit::{routed_window, RoutedWindow, Window};
use crate::summary::hold::Hold;
use crate::summary::run::{
    now_ms, send_and_wait_guarded, send_and_wait_recorded, Ended, Model, ObservedSend, PlanRun,
    Reply, SendFence, SummaryError,
};

mod tool_evidence;

/// How long one task run may take, retries and fallbacks included.
pub const RUN_TIMEOUT: Duration = Duration::from_secs(20 * 60);
/// After the first model routing picks fails, this many others are tried.
const MAX_FALLBACKS: usize = 2;
pub(super) const NO_AVAILABLE_MODEL: &str = "no_route:no_available_model";
/// What a dreamer child's session id starts with. The engine's run id
/// follows, then the attempt, so each attempt has a child of its own and a
/// runner's owner can find the run in their records.
pub const CHILD: &str = "mc-dream";
/// The most model steps one child run of a task with a step cap takes
/// ([`TaskInput::step_cap`]). Every step resends each tool result read so
/// far, so a run costs roughly the square of its steps: a verify batch that
/// ran 32 steps ended on a request about 24 times its first.
pub const STEP_CAP: u64 = 12;
/// The model steps the run that answers a finalize message may take: one,
/// so the child answers from what it already read instead of reading on.
const FINALIZE_STEPS: u64 = 1;
/// A batch can ask for no more than two repairs of an accepted reply.
const MAX_REPAIRS: usize = 2;
/// How many characters of each unusable reply a failed format request
/// quotes in its error, so the batch's recorded error shows what the model
/// answered.
const REPLY_HEAD_CHARS: usize = 300;

/// How a task's child runs are capped ([`TaskInput::step_cap`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StepCap {
    /// The most model steps one child run takes ([`STEP_CAP`]).
    pub steps: u64,
    /// What a child whose run reached `steps` is sent, once, in the same
    /// conversation. Its reply is read as the run's answer.
    pub finalize: &'static str,
}

/// What a task gives a run: its system prompt, and its message for a model
/// once the model's window is known.
pub trait TaskInput: Sync {
    /// The system prompt the task runs under.
    fn system(&self) -> &str;
    /// The task's message for a model that can take `window`'s input next to
    /// `output_tokens` of reply. `None` when not even the smallest input the
    /// task can send fits this model; the engine only starts a run that has
    /// something to do.
    fn prompt(&self, window: Window, output_tokens: u64) -> Option<String>;
    /// Whether the task can use `reply`. A reply it can't use counts as a
    /// failed model, and the next model is tried with the same input.
    fn accepts(&self, reply: &str) -> Result<(), String>;
    /// Ask the same child to correct rejected items in an otherwise usable
    /// answer. These tasks can keep the earlier answer if the repair fails.
    fn repair(&self, _reply: &str) -> Option<Box<dyn Repair>> {
        None
    }
    /// How one child run of the task is capped: the most model steps it
    /// takes before it is sent the finalize message, whose reply is read as
    /// its answer. `None` for a task bounded only by its demand's
    /// `max_steps`, where a run that reaches the bound fails its model like
    /// any reply the task can't use. Only a task that reads code takes more
    /// than one step.
    fn step_cap(&self) -> Option<StepCap> {
        None
    }
    /// The task's answer format, restated for a code-reading child whose
    /// completed reply the task can't use. That child is asked once more,
    /// in the same conversation and for one step, to answer in this format
    /// ([`reformat_message`]), and that reply is read instead. `None` asks
    /// nothing, and the reply fails its model as it is.
    fn reformat(&self) -> Option<&'static str> {
        None
    }
}

pub trait Repair: Send {
    fn prompt(&self) -> &str;
    /// Combine the correction with the earlier answer, or keep it as it was
    /// if the repair reply does not have the requested shape.
    fn merge(&self, reply: &str) -> Option<String>;
}

/// One task run's request.
pub struct TaskRun<'a> {
    pub demand: &'static DreamDemand,
    /// The engine's id for this run; it names the run's child sessions.
    pub run_id: &'a str,
    /// The folder the child runs in: the project's root, where the runner
    /// creates it under Magic Context's scope for that folder.
    pub project_root: &'a str,
    /// The tool provider whose `reader` preset a code-reading child reads
    /// with; `None` for a task that reads no code.
    pub reader: Option<&'a super::plan::Reader>,
    /// Tokens this scheduled run of the task (one night's slot) can still
    /// spend before starting this batch.
    pub remaining_tokens: u64,
    /// Where the run's children are attributed, each right before the send
    /// that creates it ([`crate::attribution`]); `None` attributes none.
    pub attribution: Option<crate::attribution::Attribution<'a>>,
}

/// A run that got a reply the task accepted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TaskReply {
    pub text: String,
    pub model: ModelRef,
    pub runner: String,
    pub child: String,
    pub usage: Option<StepUsage>,
    /// The model steps across the child's turns, when the runner reported them.
    pub steps: Option<u64>,
    /// The runner confirmed a non-error tool result for this primer investigation.
    pub has_tool_result: bool,
}

impl TaskReply {
    pub(super) fn own_app_child<C: RunnerClient>(&self, client: &C) -> Option<Child> {
        client.own_app_harness().map(|harness| Child {
            session: SessionRef::new(&self.runner, harness, &self.child),
            project_root: None,
            payer: crate::client::Payer::Unnamed,
        })
    }
}

/// Why a run ended without a usable reply.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TaskError {
    /// Routing or the runner said to wait. The refusal itself is not a failure.
    AccountWait {
        wait: AccountWait,
        usage: Option<Box<StepUsage>>,
        /// A model failed before the app ran out of entries to try.
        prior_failure: Option<Box<str>>,
        /// The first unpinned route selection found no available model.
        pre_admission_no_model: bool,
    },
    /// A send spent the balance, leaving none for a retry, fallback or finalize.
    BudgetStopped(Option<StepUsage>),
    Cancelled(Option<StepUsage>),
    PackChanged(Option<StepUsage>),
    Failed {
        error: String,
        usage: Option<StepUsage>,
        /// A child returned an unusable answer and no fallback succeeded.
        /// Failures to start or reach a model don't count as answers.
        unusable_reply: bool,
        /// Every route that was tried explicitly rejected this particular
        /// request, has a window it doesn't fit in, or, for a task without a
        /// step cap, was still working on it at its step limit.
        request_specific: bool,
    },
    /// The child's run reached its step cap ([`TaskInput::step_cap`]) and
    /// its answer to the finalize message can't be used. No other model is tried:
    /// the batch counts as skipped, and the run goes on to its next batch.
    Skipped(Box<Skipped>),
}

impl TaskError {
    fn account_wait(wait: AccountWait, usage: Option<Box<StepUsage>>) -> Self {
        Self::AccountWait {
            wait,
            usage,
            prior_failure: None,
            pre_admission_no_model: false,
        }
    }
}

/// A batch whose child reached its step cap without an answer the task can
/// use.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Skipped {
    /// Why the answer can't be used, naming the child.
    pub reason: String,
    /// The run as it ended: its model, runner and child, the tokens of both
    /// sends, every step, and the unusable answer as its text.
    pub reply: TaskReply,
}

impl std::fmt::Display for TaskError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::AccountWait { wait, .. } => match wait.person_ending.as_deref() {
                Some(message) if !message.is_empty() => {
                    write!(f, "waiting for a person ({}): {message}", wait.code)
                }
                Some(_) => write!(f, "waiting for a person: {}", wait.code),
                None if wait.code == crate::summary::run::CATALOG_WITHDRAWN => {
                    write!(f, "waiting for a trusted model list: {}", wait.code)
                }
                None if Hold::of(&wait.code) == Some(Hold::SpendCheck) => {
                    write!(f, "the spending limits can't be checked: {}", wait.code)
                }
                None if Hold::of(&wait.code) == Some(Hold::Unsettled) => {
                    write!(f, "earlier spending isn't added up yet: {}", wait.code)
                }
                None if wait.spend_limit().is_some() => {
                    write!(f, "held back by a spending limit: {}", wait.code)
                }
                None => write!(f, "waiting on an account: {}", wait.code),
            },
            Self::BudgetStopped(_) => f.write_str("the task's token budget is spent"),
            Self::Cancelled(_) => f.write_str("the app task was cancelled"),
            Self::PackChanged(_) => f.write_str("pack changed"),
            Self::Failed { error, .. } => f.write_str(error),
            Self::Skipped(skipped) => write!(f, "skipped at the step cap: {}", skipped.reason),
        }
    }
}

fn budget_spent(remaining: u64, usage: Option<StepUsage>) -> bool {
    let (input, output) = usage_tokens(usage.as_ref());
    input.saturating_add(output) >= remaining
}

pub(super) fn usage_tokens(usage: Option<&StepUsage>) -> (u64, u64) {
    // Prompt tokens include uncached input, cache reads and cache writes.
    usage.map_or((0, 0), |usage| {
        (
            usage.prompt_tokens.unwrap_or(0),
            usage.output_tokens.unwrap_or(0),
        )
    })
}

enum AttemptError {
    Failed {
        error: String,
        request_specific: bool,
    },
    Wait(AccountWait),
}

pub(super) fn task_usage(result: &Result<TaskReply, TaskError>) -> Option<&StepUsage> {
    match result {
        Ok(reply) => reply.usage.as_ref(),
        Err(TaskError::Skipped(skipped)) => skipped.reply.usage.as_ref(),
        Err(TaskError::AccountWait { usage, .. }) => usage.as_deref(),
        Err(
            TaskError::BudgetStopped(usage)
            | TaskError::Cancelled(usage)
            | TaskError::PackChanged(usage)
            | TaskError::Failed { usage, .. },
        ) => usage.as_ref(),
    }
}

/// Run `task` once.
#[cfg(any(test, feature = "test-support"))]
pub async fn run<C: RunnerClient + Router>(
    client: &C,
    job: &TaskRun<'_>,
    task: &dyn TaskInput,
) -> Result<TaskReply, TaskError> {
    run_inner(client, job, Some(task), None, None, None, None).await
}

pub(super) async fn run_guarded<C: RunnerClient + Router>(
    client: &C,
    job: &TaskRun<'_>,
    task: &dyn TaskInput,
    fence: SendFence<'_>,
    work: (
        &mc_db::context_db::ContextDb,
        crate::summary::account_wait::WorkKey,
    ),
) -> Result<TaskReply, TaskError> {
    run_inner(client, job, Some(task), None, Some(fence), None, Some(work)).await
}

pub(crate) async fn run_keeper<C: RunnerClient + Router>(
    client: &C,
    job: &TaskRun<'_>,
    session: &KeeperSession,
    fence: Option<SendFence<'_>>,
    work: Option<(
        &mc_db::context_db::ContextDb,
        crate::summary::account_wait::WorkKey,
    )>,
) -> Result<TaskReply, TaskError> {
    let mut keeper = KeeperRun {
        session,
        can_release_slots: false,
    };
    let result = run_inner(client, job, None, None, fence, Some(&mut keeper), work).await;
    if keeper.can_release_slots && result.is_err() {
        session
            .never_ran()
            .map_err(|error| keeper_failure(error, None))?;
    }
    result
}

struct KeeperRun<'a> {
    session: &'a KeeperSession,
    can_release_slots: bool,
}

pub(super) enum LabEnd {
    StepCap,
    AccountLimit(String),
    Refused(String),
    Error(String),
}

struct LabRun<'a> {
    lab: &'a std::sync::Arc<super::lab::Lab>,
    registry: &'a super::lab::Registry,
    observed: &'a mut super::lab::Observed,
    capped: bool,
    deadline: tokio::time::Instant,
}

pub(super) async fn run_lab<C: RunnerClient + Router>(
    client: &C,
    job: &TaskRun<'_>,
    lab: &std::sync::Arc<super::lab::Lab>,
    registry: &super::lab::Registry,
    observed: &mut super::lab::Observed,
    deadline: tokio::time::Instant,
) -> Result<(), LabEnd> {
    let mut lab = LabRun {
        lab,
        registry,
        observed,
        capped: false,
        deadline,
    };
    let result = run_inner(client, job, None, Some(&mut lab), None, None, None).await;
    if lab.capped {
        return Err(LabEnd::StepCap);
    }
    result.map(|_| ()).map_err(|error| {
        if matches!(error, TaskError::AccountWait { .. }) {
            lab.observed
                .account_limit_detail
                .get_or_insert("refused_before_accept");
            return LabEnd::AccountLimit(error.to_string());
        }
        if matches!(
            error,
            TaskError::Failed {
                request_specific: true,
                ..
            }
        ) || lab.observed.child.is_none()
        {
            LabEnd::Refused(error.to_string())
        } else {
            LabEnd::Error(error.to_string())
        }
    })
}

async fn run_inner<C: RunnerClient + Router>(
    client: &C,
    job: &TaskRun<'_>,
    task: Option<&dyn TaskInput>,
    mut lab: Option<&mut LabRun<'_>>,
    fence: Option<SendFence<'_>>,
    mut keeper: Option<&mut KeeperRun<'_>>,
    work: Option<(
        &mc_db::context_db::ContextDb,
        crate::summary::account_wait::WorkKey,
    )>,
) -> Result<TaskReply, TaskError> {
    let app = client.own_app_harness();
    if let Some(app) = app.filter(|_| job.demand.reads_code || keeper.is_some() || lab.is_some()) {
        let wait = AccountWait::own_app_wait(
            app,
            "tools_unsupported",
            "This app can't run a task with tools.",
            None,
            SendKind::Dream,
            now_ms(),
        )
        .expect("tools are a lasting app refusal");
        return Err(TaskError::account_wait(wait, None));
    }
    let deadline = lab.as_ref().map_or_else(
        || {
            keeper.as_ref().map_or_else(
                || tokio::time::Instant::now() + RUN_TIMEOUT,
                |run| run.session.deadline,
            )
        },
        |lab| lab.deadline,
    );
    let mut failure: Option<String> = None;
    let mut paid_failure: Option<String> = None;
    let mut unusable_reply = false;
    let mut total = None;
    let mut only_request_failures = true;
    let mut unfit = false;
    // A route the person's spending limit holds back, kept for when no other
    // route does the work.
    let mut reselect = Reselect::start(client, work, SendKind::Dream, None, false, deadline)
        .await
        .map_err(|wait| TaskError::account_wait(wait, None))?;
    let mut spend_limit = reselect.covered_wait().cloned();
    let mut app_account_wait = None;
    let mut fresh_app_selections = 0;
    let mut next = None;
    let keeper_bench = keeper.as_ref().is_some_and(|run| run.session.is_bench());
    let mut selections_left = if keeper_bench { 1 } else { 1 + MAX_FALLBACKS };
    // The attribution purpose names a project only for a project-owned task,
    // even when a workspace or personal task runs inside a member's folder.
    let payer = crate::client::Payer::project(
        job.attribution
            .and_then(|attribution| attribution.purpose.project_id.as_deref()),
    );
    let mut decisions = 0;
    while next.is_some() || selections_left > 0 {
        if keeper.is_some() && tokio::time::Instant::now() >= deadline {
            return Err(keeper_failure(
                "the keeper session reached its deadline".into(),
                total,
            ));
        }
        if budget_spent(job.remaining_tokens, total) {
            return Err(TaskError::BudgetStopped(total));
        }
        let mut select = reselect.exclusions(routing::dream_select(job.demand, &[]));
        if let Some(lab) = lab.as_deref() {
            lab.lab.route_select(&mut select);
        } else if keeper_bench {
            select.pin = Some(super::tasks::keeper::bench::ROUTE.into());
        }
        let answer = if let Some(answer) = next.take() {
            answer
        } else if let Some(wait) = reselect.covered_wait() {
            selections_left -= 1;
            reselect
                .select_covered(client, select.clone(), wait, deadline)
                .await
                .map_err(|wait| TaskError::account_wait(wait, total.map(Box::new)))?
        } else {
            selections_left -= 1;
            let selected = if keeper.is_some() {
                tokio::time::timeout_at(deadline, client.select(select.clone()))
                    .await
                    .map_err(|_| {
                        keeper_failure("the keeper session reached its deadline".into(), total)
                    })?
            } else {
                client.select(select.clone()).await
            };
            match selected {
                Ok(answer) => answer,
                Err(error) => {
                    if app.is_some() && error.code == "chat_deleted" {
                        return Err(TaskError::Cancelled(total));
                    }
                    let mut app_selection_wait = app.and_then(|app| {
                        AccountWait::own_app_selection(app, &error, SendKind::Dream)
                    });
                    if let Some(wait) = app_selection_wait.take_if(|wait| wait.code == "tried_out")
                    {
                        return Err(TaskError::AccountWait {
                            wait: wait.after_app_exhaustion(app_account_wait),
                            usage: total.map(Box::new),
                            prior_failure: paid_failure.map(String::into_boxed_str),
                            pre_admission_no_model: false,
                        });
                    }
                    if paid_failure.is_none() {
                        if let Some(wait) = app_account_wait.take().or(app_selection_wait) {
                            return Err(TaskError::account_wait(wait, total.map(Box::new)));
                        }
                    }
                    // A wait after a failed model would hide the failure that
                    // made the fallback necessary.
                    if paid_failure.is_none() && (failure.is_none() || spend_limit.is_some()) {
                        let now = now_ms();
                        let wait =
                            match AccountWait::of_routing_unready(&error, SendKind::Dream, now) {
                                // The lab reports the refusal; it has no scheduled retry.
                                Some(_) if lab.is_some() => None,
                                Some(wait) => Some(wait),
                                None => AccountWait::of_routing(&error, SendKind::Dream, now),
                            };
                        // Routing's own time for the other routes only moves
                        // the next try forward.
                        let wait = match spend_limit.take() {
                            Some(limit) => Some(limit.or_sooner(wait)),
                            None => wait,
                        };
                        if let Some(wait) = wait {
                            let pre_admission_no_model = decisions == 0
                                && lab.is_none()
                                && select.pin.is_none()
                                && wait.code == NO_AVAILABLE_MODEL;
                            return Err(TaskError::AccountWait {
                                wait,
                                usage: total.map(Box::new),
                                prior_failure: None,
                                pre_admission_no_model,
                            });
                        }
                    }
                    return Err(TaskError::Failed {
                        request_specific: (paid_failure.is_some() || unfit)
                            && only_request_failures
                            && error.code == "no_route",
                        error: paid_failure
                            .or(failure)
                            .unwrap_or_else(|| error.to_string()),
                        usage: total,
                        unusable_reply,
                    });
                }
            }
        };
        let attempt = decisions;
        decisions += 1;
        let report = async |outcome, runs: &[(String, StepUsage)]| {
            routing::report_runs(client, &answer.decision_id, outcome, runs).await;
        };
        if keeper_bench && answer.route.route_key() != super::tasks::keeper::bench::ROUTE {
            report(Outcome::Cancelled, &[]).await;
            return Err(keeper_failure(
                format!(
                    "routing did not honor the keeper bench pin: {}",
                    answer.route.route_key()
                ),
                total,
            ));
        }
        // A runner session can only be bound on an answer that names the
        // harness to run it in.
        let Some(harness) = answer.runner.harness.clone() else {
            only_request_failures = false;
            report(Outcome::Cancelled, &[]).await;
            failure = Some(format!(
                "routing named no harness on {} for {}",
                answer.runner.module,
                answer.route.route_key()
            ));
            reselect.exclude(mc_ports::own_app::exclusion_key(&answer));
            continue;
        };
        // The keeper uses the reply allowance measured in the lab. Other
        // scheduled tasks keep their maintenance limit.
        let output_ceiling = if lab.is_some() || keeper.is_some() {
            u64::MAX
        } else {
            DREAM_OUTPUT_TOKENS
        };
        let RoutedWindow {
            window,
            output_tokens,
            ..
        } = routed_window(&answer, output_ceiling);
        let model = routing::model_of(&answer);
        let first_child = Child {
            session: SessionRef::new(
                answer.runner.module.clone(),
                harness.clone(),
                child_session(job.run_id, attempt, 0),
            ),
            project_root: Some(job.project_root.to_owned()),
            payer: payer.clone(),
        };
        reselect
            .check_covered_runner(client, &answer, &first_child.session, deadline)
            .await
            .map_err(|wait| TaskError::account_wait(wait, total.map(Box::new)))?;
        if let Some(keeper_run) = keeper.as_deref_mut() {
            let keeper = keeper_run.session;
            if !tokio::time::timeout_at(deadline, client.child_plans(&first_child))
                .await
                .unwrap_or(false)
            {
                report(Outcome::Cancelled, &[]).await;
                failure = Some(format!(
                    "{} takes no fetch plan, so it can't run the keeper",
                    answer.runner.module
                ));
                reselect.exclude(mc_ports::own_app::exclusion_key(&answer));
                continue;
            }
            let reader = job
                .reader
                .ok_or_else(|| keeper_failure("the keeper requires a reader".into(), total))?;
            let route = serde_json::json!({ "model": model, "route_key": answer.route.route_key(), "runner": answer.runner.module });
            let prepared = tokio::time::timeout_at(
                deadline,
                keeper.prepare(client, &first_child, reader, route, window, output_tokens),
            )
            .await;
            let prepared = match prepared {
                Ok(Ok(Some(prepared))) => prepared,
                Ok(Ok(None)) => {
                    report(Outcome::Cancelled, &[]).await;
                    return Err(keeper_failure(
                        "the keeper has no remaining input that fits this model".into(),
                        total,
                    ));
                }
                Ok(Err(error)) => {
                    report(Outcome::Cancelled, &[]).await;
                    return Err(keeper_failure(error, total));
                }
                Err(_) => {
                    report(Outcome::Cancelled, &[]).await;
                    return Err(keeper_failure(
                        "the keeper session reached its deadline".into(),
                        total,
                    ));
                }
            };
            let how = Model {
                model: &model,
                decision_id: &answer.decision_id,
                output_tokens,
                system: &prepared.system,
                deadline,
                continuation: false,
                creates_child: true,
                keep_child: true,
                send: SendKind::Dream,
                cache_ttl: cortexkit_role_llm_runner::cache::Ttl::Short,
                plan: Some(&prepared.plan),
                attribution: job.attribution,
            };
            let registered = prepared
                .attempt
                .register(&first_child)
                .map_err(|error| keeper_failure(error, total))?;
            let first = keeper
                .show(&prepared)
                .map_err(|error| keeper_failure(error, total))?;
            let tier = keeper_bench.then(super::tasks::keeper::bench::tier);
            let mut observed = ObservedSend::for_keeper(tier);
            let mut spent = None;
            let child_id = &first_child.session.session;
            let mut sent = tokio::time::timeout_at(
                deadline,
                send_and_wait_guarded(
                    client,
                    &first_child,
                    child_id,
                    &prepared.prompt,
                    &how,
                    &mut spent,
                    Some(&mut observed),
                    fence.clone(),
                ),
            )
            .await;
            // Revoke tool admission before cancelling or selecting any other
            // route. A dispatch already holding this write gate finishes first.
            drop(registered);
            // Such a wait is only answered when no run is left: the runner
            // refused the send, ended the run, or confirmed our cancel.
            let spend_limited = matches!(&sent, Ok(Err(SummaryError::AccountWait(wait)))
                if wait.spend_limit().is_some());
            let cancelled = if spend_limited {
                true
            } else if !observed.finished && !matches!(&sent, Ok(Ok(_))) {
                let cleanup = tokio::time::Instant::now() + Duration::from_secs(2);
                if let Some(id) = &observed.run_id {
                    matches!(
                        tokio::time::timeout_at(
                            cleanup,
                            client.cancel_child_run_outcome(&first_child, id)
                        )
                        .await,
                        Ok(Ok(ChildCancel::Accepted | ChildCancel::NotActive))
                    )
                } else {
                    let mut recovered_usage = None;
                    let follow = if tokio::time::Instant::now() < deadline {
                        deadline.min(cleanup)
                    } else {
                        cleanup
                    };
                    if let Some(recovered) = observed
                        .withdraw_queued_guarded(
                            client,
                            &first_child,
                            follow,
                            &mut recovered_usage,
                            fence.as_ref(),
                            job.attribution.as_ref(),
                        )
                        .await
                    {
                        sent = Ok(recovered);
                        // The named run's final counters replace any partial
                        // read of that same run, rather than adding to it.
                        spent = recovered_usage.or(spent);
                    }
                    observed.never_delivered
                }
            } else {
                false
            };
            let mut reports = Vec::new();
            retain_usage(&mut total, &mut reports, child_id.clone(), spent);
            let never_ran = matches!(&sent, Ok(Err(SummaryError::NeverRan(_))));
            // The run's own final usage proves that no model step completed:
            // for example the provider refused the request itself (HTTP 400).
            // A spending limit pauses a run between two steps, and we cancel
            // it there, so the usage read with the pause is final too.
            let no_step = (observed.terminal_usage || spend_limited)
                && observed
                    .usage
                    .as_ref()
                    .is_some_and(|usage| usage.steps == 0 && usage.unreported_steps == 0);
            let refused_before_model = never_ran
                || (!observed.accepted && observed.never_delivered)
                || matches!(
                    &sent,
                    Ok(Err(error)) if matches!(error, SummaryError::PackChanged) || error.input_deleted()
                )
                || (matches!(&sent, Ok(Err(SummaryError::AccountWait(_))))
                    && (!observed.accepted || no_step))
                || (matches!(&sent, Ok(Err(_))) && no_step);
            // Routing may try another child with the same charged cohort. Keep
            // that charge if any attempt ran or might have run, even if a later
            // child refuses the send before doing any work.
            keeper_run.can_release_slots = (first || keeper_run.can_release_slots)
                && refused_before_model
                && !prepared.attempt.called_tool();
            if tokio::time::Instant::now() >= deadline {
                report(Outcome::Cancelled, &reports).await;
                return Err(keeper_failure(
                    "the keeper session reached its deadline".into(),
                    total,
                ));
            }
            if observed.accepted
                && !observed.finished
                && !cancelled
                && !never_ran
                && matches!(&sent, Ok(Err(_)))
            {
                report(Outcome::Failed, &reports).await;
                return Err(keeper_failure(
                    "the keeper child could not be confirmed stopped".into(),
                    total,
                ));
            }
            match sent {
                Ok(Err(error))
                    if matches!(error, SummaryError::PackChanged) || error.input_deleted() =>
                {
                    report(Outcome::Cancelled, &reports).await;
                    return Err(TaskError::PackChanged(total));
                }
                Ok(Ok(ended)) if !ended.step_capped && !ended.reply.length_capped => {
                    if keeper_bench
                        && observed
                            .lab_service_tier_applied()
                            .is_some_and(|tier| tier != "ultrafast")
                    {
                        report(Outcome::Failed, &reports).await;
                        return Err(keeper_failure(
                            "the runner did not apply the ultrafast bench tier".into(),
                            total,
                        ));
                    }
                    report(Outcome::Completed, &reports).await;
                    return Ok(TaskReply {
                        text: ended.reply.text,
                        model,
                        runner: answer.runner.module.clone(),
                        child: child_id.clone(),
                        usage: total,
                        steps: ended.reply.steps,
                        has_tool_result: false,
                    });
                }
                Ok(Err(SummaryError::AccountWait(wait))) if spend_limited => {
                    report(Outcome::Cancelled, &reports).await;
                    only_request_failures = false;
                    selections_left += usize::from(
                        reselect
                            .after_spend_refusal(
                                client,
                                answer.route.route_key(),
                                &wait,
                                (!keeper_bench).then_some(&first_child.session),
                                deadline,
                            )
                            .await
                            .ok_or_else(|| {
                                TaskError::account_wait(wait.clone(), total.map(Box::new))
                            })?,
                    );
                    spend_limit = Some(wait.or_sooner(spend_limit));
                    continue;
                }
                Ok(Err(
                    SummaryError::AccountWait(wait)
                    | SummaryError::NeverRan(wait)
                    | SummaryError::PaidThenWait { wait, .. },
                )) => {
                    report(Outcome::Cancelled, &reports).await;
                    if wait.is_placement_changed() {
                        return Err(TaskError::account_wait(wait, total.map(Box::new)));
                    }
                    let wait = match spend_limit {
                        Some(limit) => limit.or_sooner(Some(wait)),
                        None => wait,
                    };
                    return Err(TaskError::account_wait(wait, total.map(Box::new)));
                }
                Err(_) => {
                    report(Outcome::Cancelled, &reports).await;
                    return Err(keeper_failure(
                        "the keeper session reached its deadline".into(),
                        total,
                    ));
                }
                Ok(Err(SummaryError::Uncertain(error) | SummaryError::OutcomeUnknown(error))) => {
                    report(Outcome::Failed, &reports).await;
                    return Err(keeper_failure(error, total));
                }
                other => {
                    report(Outcome::Failed, &reports).await;
                    only_request_failures = false;
                    paid_failure = Some(match other {
                        Ok(Err(error)) => error.to_string(),
                        _ => "the keeper child hit its step or output limit".into(),
                    });
                    reselect.exclude(mc_ports::own_app::exclusion_key(&answer));
                    continue;
                }
            }
        }
        let prepared = if let Some(lab) = lab.as_deref() {
            if !client.child_plans(&first_child).await {
                only_request_failures = false;
                report(Outcome::Cancelled, &[]).await;
                failure = Some(format!(
                    "{} takes no fetch plan, so it can't run the lab",
                    answer.runner.module
                ));
                reselect.exclude(mc_ports::own_app::exclusion_key(&answer));
                continue;
            }
            match lab
                .lab
                .prepare(
                    client,
                    &first_child,
                    job.reader,
                    &model,
                    window,
                    output_tokens,
                    deadline,
                )
                .await
            {
                Ok(prepared) => Some(prepared),
                Err(error) => {
                    report(Outcome::Cancelled, &[]).await;
                    return Err(TaskError::Failed {
                        error,
                        usage: total,
                        request_specific: true,
                        unusable_reply,
                    });
                }
            }
        } else {
            None
        };
        let prompt = if let Some(prepared) = &prepared {
            std::borrow::Cow::Borrowed(prepared.prompt.as_str())
        } else if let Some(prompt) = task
            .expect("a scheduled task")
            .prompt(window, output_tokens)
        {
            std::borrow::Cow::Owned(prompt)
        } else {
            unfit = true;
            report(Outcome::Cancelled, &[]).await;
            failure = Some(format!(
                "the task's input doesn't fit {}",
                answer.route.route_key()
            ));
            reselect.exclude(mc_ports::own_app::exclusion_key(&answer));
            continue;
        };
        let system = prepared.as_ref().map_or_else(
            || task.expect("a scheduled task").system(),
            |p| p.system.as_str(),
        );
        let cap = task.and_then(TaskInput::step_cap);
        let scheduled_plan = if prepared.is_none() && job.demand.reads_code {
            let Some(reader) = job.reader else {
                report(Outcome::Cancelled, &[]).await;
                return Err(TaskError::Failed {
                    error: "the task reads code, and no tool provider was chosen to read it with"
                        .into(),
                    usage: total,
                    unusable_reply,
                    request_specific: false,
                });
            };
            match reader_plan(client, &first_child, reader, system, deadline).await {
                Ok(plan) => Some(PlanRun {
                    plan,
                    max_steps: cap.map_or(job.demand.max_steps, |cap| {
                        cap.steps.min(job.demand.max_steps)
                    }),
                }),
                Err(ReaderPlan::Runner(problem)) => {
                    only_request_failures = false;
                    report(Outcome::Cancelled, &[]).await;
                    failure = Some(problem);
                    reselect.exclude(mc_ports::own_app::exclusion_key(&answer));
                    continue;
                }
                // The tools are missing whichever model runs: no other
                // model would get further.
                Err(ReaderPlan::Tools(problem)) => {
                    report(Outcome::Cancelled, &[]).await;
                    return Err(TaskError::Failed {
                        error: problem,
                        usage: total,
                        unusable_reply,
                        request_specific: false,
                    });
                }
            }
        } else {
            None
        };
        let how = Model {
            model: &model,
            decision_id: &answer.decision_id,
            output_tokens,
            system,
            deadline,
            continuation: false,
            creates_child: true,
            // A dreamer child's transcript is read when tuning the task's
            // prompt, so it is kept whatever `keep_subagents` says.
            keep_child: true,
            send: SendKind::Dream,
            cache_ttl: cortexkit_role_llm_runner::cache::Ttl::Short,
            plan: prepared
                .as_ref()
                .map(|p| &p.plan)
                .or(scheduled_plan.as_ref()),
            attribution: job.attribution,
        };
        let mut usage = None;
        let mut reports = Vec::new();
        // Routing wants just this decision's usage. The task's budget and
        // journal must also count every earlier route that was tried.
        let batch_usage = |usage: Option<StepUsage>| {
            usage.map_or(total, |more| {
                Some(crate::summary::run::add_usage(total, &more))
            })
        };
        if let (Some(lab), Some(prepared)) = (lab.as_deref_mut(), &prepared) {
            let _registered = lab.lab.register(lab.registry, &first_child);
            let child_id = first_child.session.session.clone();
            lab.observed
                .record_attempt(&first_child, prepared, lab.lab.tools());
            lab.observed.model = Some(model.clone());
            lab.observed.route = Some(answer.route.route_key());
            let mut spent = None;
            let send = send_and_wait_recorded(
                client,
                &first_child,
                &child_id,
                &prompt,
                &how,
                &mut spent,
                &mut lab.observed.send,
            );
            let sent = lab
                .observed
                .readers
                .during(client, &child_id, lab.lab.reader_input_tokens_max(), send)
                .await;
            retain_usage(&mut usage, &mut reports, child_id.clone(), spent);
            let used = batch_usage(usage);
            // A lab records one child that ran, not several paid transcripts.
            // Only a pre-step account refusal can go back through routing.
            match sent {
                Ok(ended) => {
                    lab.capped = ended.step_capped;
                    let failed = ended.reply.length_capped;
                    report(
                        if lab.capped || failed {
                            Outcome::Failed
                        } else {
                            Outcome::Completed
                        },
                        &reports,
                    )
                    .await;
                    if failed {
                        return Err(TaskError::Failed {
                            error: "the reply hit its output limit".into(),
                            usage: used,
                            unusable_reply: true,
                            request_specific: false,
                        });
                    }
                    return Ok(TaskReply {
                        text: ended.reply.text,
                        model,
                        runner: answer.runner.module.clone(),
                        child: child_id,
                        usage: used,
                        steps: ended.reply.steps,
                        has_tool_result: false,
                    });
                }
                Err(
                    SummaryError::AccountWait(wait)
                    | SummaryError::NeverRan(wait)
                    | SummaryError::PaidThenWait { wait, .. },
                ) => {
                    report(Outcome::Cancelled, &reports).await;
                    let send = &lab.observed.send;
                    let (known_idle, detail) = if lab.lab.called_tool() {
                        (false, "child_had_tool_calls")
                    } else if !send.accepted {
                        (true, "refused_before_accept")
                    } else if send.terminal_usage
                        && usage.is_none()
                        && send
                            .usage
                            .as_ref()
                            .is_some_and(|usage| usage.steps == 0 && usage.unreported_steps == 0)
                    {
                        (true, "zero_steps_reselected")
                    } else {
                        // The runner sends Reader calls straight to the code
                        // provider. Missing usage or recorded steps cannot
                        // establish that no tool ran.
                        (false, "accepted_usage_unknown")
                    };
                    lab.observed.account_limit_detail = Some(detail);
                    if !known_idle || wait.refusal.is_none() {
                        return Err(TaskError::account_wait(wait, used.map(Box::new)));
                    }
                    match reselect
                        .after_refusal(client, select, &answer, wait, deadline)
                        .await
                    {
                        Ok(answer) => {
                            next = Some(answer);
                            continue;
                        }
                        Err(wait) => return Err(TaskError::account_wait(wait, used.map(Box::new))),
                    }
                }
                Err(error) => {
                    report(Outcome::Failed, &reports).await;
                    return Err(TaskError::Failed {
                        request_specific: lab.observed.send.lab_refusal().is_some()
                            || request_refusal(&error),
                        error: error.to_string(),
                        usage: used,
                        unusable_reply,
                    });
                }
            }
        }
        let task = task.expect("a scheduled task");
        let mut retry = 0;
        let outcome = 'attempt: loop {
            let child = Child {
                session: SessionRef::new(
                    answer.runner.module.clone(),
                    harness.clone(),
                    child_session(job.run_id, attempt, retry),
                ),
                project_root: Some(job.project_root.to_owned()),
                payer: payer.clone(),
            };
            // The child names the send, so a retry after a lost answer finds
            // the run already started instead of starting a second one.
            let send_id = child.session.session.clone();
            let mut spent = None;
            let sent = send_and_wait_guarded(
                client,
                &child,
                &send_id,
                &prompt,
                &how,
                &mut spent,
                None,
                fence.clone(),
            )
            .await;
            retain_usage(&mut usage, &mut reports, send_id.clone(), spent);
            let mut step_limited = false;
            let sent = match (sent, cap) {
                // A run that reached the task's step cap answers once more in
                // the same child, and no other model is tried after it.
                (Ok(ended), Some(cap)) if ended.step_capped => {
                    let used = batch_usage(usage);
                    if budget_spent(job.remaining_tokens, used) {
                        report(Outcome::Failed, &reports).await;
                        return Err(TaskError::BudgetStopped(used));
                    }
                    let capped_steps = ended.reply.steps;
                    let mut spent = None;
                    let finalized = finalize(
                        client,
                        task,
                        cap.finalize,
                        &child,
                        &send_id,
                        &how,
                        &mut spent,
                        fence.clone(),
                    )
                    .await;
                    retain_usage(
                        &mut usage,
                        &mut reports,
                        format!("{send_id}:finalize"),
                        spent,
                    );
                    let (last, usable) = match finalized {
                        Ok(answered) => answered,
                        Err(AttemptError::Wait(wait)) => break Err(AttemptError::Wait(wait)),
                        Err(_) => {
                            report(Outcome::Cancelled, &reports).await;
                            return Err(TaskError::PackChanged(batch_usage(usage)));
                        }
                    };
                    let reply = TaskReply {
                        text: last.text,
                        model: model.clone(),
                        runner: answer.runner.module.clone(),
                        child: child.session.session.clone(),
                        usage: batch_usage(usage),
                        steps: capped_steps
                            .zip(last.steps)
                            .map(|(capped, last)| capped + last),
                        has_tool_result: false,
                    };
                    return match usable {
                        Ok(()) => {
                            report(Outcome::Completed, &reports).await;
                            Ok(reply)
                        }
                        Err(problem) => {
                            report(Outcome::Failed, &reports).await;
                            Err(TaskError::Skipped(Box::new(Skipped {
                                reason: format!(
                                    "the run reached its step cap, and its answer to the request to stop reading can't be used: {problem} (child {})",
                                    child.session.session
                                ),
                                reply,
                            })))
                        }
                    };
                }
                // Any other task takes a run stopped at its step limit as
                // the failure it always was.
                (Ok(ended), _) => {
                    step_limited = ended.step_capped;
                    ended.completed_with_id()
                }
                (Err(error), _) => Err(error),
            };
            if let Err(error) = &sent {
                if let Some(delay) = error.retry_delay(retry) {
                    client.child_done(&child).await;
                    let used = batch_usage(usage);
                    if budget_spent(job.remaining_tokens, used) {
                        report(Outcome::Failed, &reports).await;
                        return Err(TaskError::BudgetStopped(used));
                    }
                    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                    tokio::time::sleep(delay.min(remaining)).await;
                    retry += 1;
                    continue;
                }
            }
            match sent.map_err(|error| {
                if error.input_deleted() {
                    SummaryError::InputDeleted
                } else {
                    error
                }
            }) {
                Ok((reply, _)) if reply.length_capped => {
                    unusable_reply = true;
                    break Err(AttemptError::Failed {
                        error: format!(
                            "the reply hit its output limit (child {})",
                            child.session.session
                        ),
                        request_specific: false,
                    });
                }
                Ok((mut reply, run_id)) => {
                    let usable = match task.accepts(&reply.text) {
                        Ok(()) => Ok(()),
                        Err(problem) => {
                            let unusable = format!(
                                "the reply can't be used: {problem} (child {})",
                                child.session.session
                            );
                            match task.reformat().filter(|_| job.demand.reads_code) {
                                None => Err(unusable),
                                Some(format) => {
                                    // A long run of tool reads can end in prose,
                                    // or in an answer wrapped in more than the
                                    // task reads. Ask once, without more reads,
                                    // for the answer alone before failing the
                                    // model.
                                    if budget_spent(job.remaining_tokens, batch_usage(usage)) {
                                        report(Outcome::Failed, &reports).await;
                                        return Err(TaskError::BudgetStopped(batch_usage(usage)));
                                    }
                                    let reformat_id = format!("{send_id}:reformat");
                                    let mut spent = None;
                                    let answered = continue_child(
                                        client,
                                        &reformat_message(&problem, format),
                                        &child,
                                        &reformat_id,
                                        &how,
                                        &mut spent,
                                        fence.clone(),
                                    )
                                    .await;
                                    retain_usage(&mut usage, &mut reports, reformat_id, spent);
                                    let again = match answered {
                                        Ok(ended) => {
                                            reply.steps = reply
                                                .steps
                                                .zip(ended.reply.steps)
                                                .map(|(before, after)| before + after);
                                            let usable = if ended.step_capped {
                                                Err("it asked for another read instead of answering"
                                                .to_owned())
                                            } else if ended.reply.length_capped {
                                                Err("the reply hit its output limit".to_owned())
                                            } else {
                                                task.accepts(&ended.reply.text)
                                            };
                                            let text = ended.reply.text;
                                            match usable {
                                                Ok(()) => Ok(text),
                                                Err(problem) => Err((problem, text)),
                                            }
                                        }
                                        Err(
                                            SummaryError::AccountWait(wait)
                                            | SummaryError::NeverRan(wait)
                                            | SummaryError::PaidThenWait { wait, .. },
                                        ) => {
                                            break Err(AttemptError::Wait(wait));
                                        }
                                        Err(error)
                                            if matches!(error, SummaryError::PackChanged)
                                                || error.input_deleted() =>
                                        {
                                            report(Outcome::Cancelled, &reports).await;
                                            return Err(TaskError::PackChanged(batch_usage(usage)));
                                        }
                                        Err(SummaryError::OutcomeUnknown(error)) => {
                                            // A new route would redo the original batch without
                                            // knowing whether the format request already answered it.
                                            report(Outcome::Failed, &reports).await;
                                            return Err(TaskError::Failed {
                                                error,
                                                usage: batch_usage(usage),
                                                unusable_reply: false,
                                                request_specific: false,
                                            });
                                        }
                                        Err(error) => Err((
                                            format!("the send failed: {error}"),
                                            String::new(),
                                        )),
                                    };
                                    match again {
                                    Ok(text) => {
                                        reply.text = text;
                                        Ok(())
                                    }
                                    Err((problem, text)) => Err(format!(
                                        "{unusable}; asked once more for the answer alone, it still can't be used: {problem}; the first reply began {}; the second began {}",
                                        reply_head(&reply.text),
                                        reply_head(&text)
                                    )),
                                }
                                }
                            }
                        }
                    };
                    match usable {
                        Ok(()) => {
                            for turn in 1..=MAX_REPAIRS {
                                let Some(repair) = task.repair(&reply.text) else {
                                    break;
                                };
                                if budget_spent(job.remaining_tokens, batch_usage(usage)) {
                                    report(Outcome::Failed, &reports).await;
                                    return Err(TaskError::BudgetStopped(batch_usage(usage)));
                                }
                                let repair_id = format!("{send_id}:repair:{turn}");
                                let mut spent = None;
                                let repaired = continue_child(
                                    client,
                                    repair.prompt(),
                                    &child,
                                    &repair_id,
                                    &how,
                                    &mut spent,
                                    fence.clone(),
                                )
                                .await;
                                retain_usage(&mut usage, &mut reports, repair_id, spent);
                                match repaired {
                                    Ok(ended) => {
                                        reply.steps = reply
                                            .steps
                                            .zip(ended.reply.steps)
                                            .map(|(before, after)| before + after);
                                        if let Some(text) = (!ended.step_capped
                                            && !ended.reply.length_capped)
                                            .then(|| repair.merge(&ended.reply.text))
                                            .flatten()
                                        {
                                            reply.text = text;
                                        }
                                    }
                                    Err(error)
                                        if matches!(error, SummaryError::PackChanged)
                                            || error.input_deleted() =>
                                    {
                                        report(Outcome::Cancelled, &reports).await;
                                        return Err(TaskError::PackChanged(batch_usage(usage)));
                                    }
                                    Err(SummaryError::NeverRan(wait))
                                        if wait.is_placement_changed() =>
                                    {
                                        break 'attempt Err(AttemptError::Wait(wait));
                                    }
                                    // The original answer is still usable. Don't reroute the
                                    // whole batch or charge another attempt after a failed send.
                                    Err(_) => break,
                                }
                            }
                            let has_tool_result = job.demand.kind
                                == super::tasks::refresh_primers::KIND
                                && tool_evidence::confirmed(client, &child, &run_id, deadline)
                                    .await;
                            break Ok(TaskReply {
                                text: reply.text,
                                model: model.clone(),
                                runner: answer.runner.module.clone(),
                                child: child.session.session,
                                usage,
                                steps: reply.steps,
                                has_tool_result,
                            });
                        }
                        Err(error) => {
                            unusable_reply = true;
                            break Err(AttemptError::Failed {
                                error,
                                request_specific: false,
                            });
                        }
                    }
                }
                Err(SummaryError::PaidThenWait { error, wait })
                    if wait.code == "tried_out" && wait.own_app_lasting() =>
                {
                    client.child_done(&child).await;
                    report(Outcome::Failed, &reports).await;
                    return Err(TaskError::AccountWait {
                        wait: wait.after_app_exhaustion(app_account_wait),
                        usage: batch_usage(usage).map(Box::new),
                        prior_failure: Some(error.into_boxed_str()),
                        pre_admission_no_model: false,
                    });
                }
                Err(SummaryError::PaidThenWait { error, wait })
                    if app.is_some() && matches!(wait.code.as_str(), "limit" | "sign_in") =>
                {
                    paid_failure = Some(error);
                    break Err(AttemptError::Wait(wait));
                }
                Err(
                    SummaryError::AccountWait(wait)
                    | SummaryError::NeverRan(wait)
                    | SummaryError::PaidThenWait { wait, .. },
                ) => {
                    break Err(AttemptError::Wait(wait));
                }
                // The retries above are used up.
                Err(SummaryError::RetryableSend {
                    floor,
                    unsent: Some(code),
                    ..
                }) => {
                    break Err(AttemptError::Wait(crate::summary::run::unsent_wait(
                        &code, floor,
                    )));
                }
                Err(SummaryError::PackChanged | SummaryError::InputDeleted) => {
                    report(Outcome::Cancelled, &reports).await;
                    return Err(TaskError::PackChanged(batch_usage(usage)));
                }
                Err(SummaryError::Uncertain(error) | SummaryError::OutcomeUnknown(error)) => {
                    client.child_done(&child).await;
                    report(Outcome::Failed, &reports).await;
                    return Err(TaskError::Failed {
                        error,
                        usage: batch_usage(usage),
                        unusable_reply,
                        request_specific: false,
                    });
                }
                Err(error) if error.own_app_cancelled() => {
                    client.child_done(&child).await;
                    return Err(TaskError::Cancelled(batch_usage(usage)));
                }
                Err(error) if error.own_app_terminal() => {
                    client.child_done(&child).await;
                    return Err(TaskError::Failed {
                        error: error.to_string(),
                        usage: batch_usage(usage),
                        unusable_reply: false,
                        request_specific: false,
                    });
                }
                Err(SummaryError::Payer(exit)) => {
                    return Err(TaskError::Failed {
                        error: exit.to_string(),
                        usage: batch_usage(usage),
                        unusable_reply,
                        request_specific: false,
                    });
                }
                Err(
                    error @ (SummaryError::Failed(_)
                    | SummaryError::NoModel { .. }
                    | SummaryError::TranscriptReadWait(_)
                    | SummaryError::RetryableSend { .. }
                    | SummaryError::StoppedBeforeSend
                    | SummaryError::SessionStopped(_)
                    | SummaryError::NothingToShow { .. }
                    | SummaryError::RunFailed(_)),
                ) => {
                    let suffix = format!(" (child {})", child.session.session);
                    break Err(AttemptError::Failed {
                        error: format!("{error}{suffix}"),
                        request_specific: step_limited || request_refusal(&error),
                    });
                }
            }
        };
        if app.is_some() && outcome.is_err() {
            let child = Child {
                session: SessionRef::new(
                    &answer.runner.module,
                    &harness,
                    child_session(job.run_id, attempt, retry),
                ),
                project_root: Some(job.project_root.to_owned()),
                payer: payer.clone(),
            };
            client.child_done(&child).await;
        }
        match outcome {
            Ok(mut reply) => {
                report(Outcome::Completed, &reports).await;
                reply.usage = batch_usage(reply.usage);
                return Ok(reply);
            }
            Err(AttemptError::Failed {
                error,
                request_specific,
            }) => {
                only_request_failures &= request_specific;
                report(Outcome::Failed, &reports).await;
                total = batch_usage(usage);
                paid_failure = Some(error);
                reselect.exclude(mc_ports::own_app::exclusion_key(&answer));
            }
            Err(AttemptError::Wait(wait)) => {
                report(Outcome::Cancelled, &reports).await;
                total = batch_usage(usage);
                if app.is_some() && wait.code == "chat_deleted" {
                    return Err(TaskError::Cancelled(total));
                }
                if wait.code == "tried_out" && wait.own_app_lasting() {
                    return Err(TaskError::AccountWait {
                        wait: wait.after_app_exhaustion(app_account_wait),
                        usage: total.map(Box::new),
                        prior_failure: paid_failure.map(String::into_boxed_str),
                        pre_admission_no_model: false,
                    });
                }
                if app.is_some() && wait.code == "model_unavailable_now" {
                    if fresh_app_selections >= 3 {
                        return Err(TaskError::account_wait(wait, total.map(Box::new)));
                    }
                    fresh_app_selections += 1;
                    selections_left += 1;
                    continue;
                }
                if app.is_some() && matches!(wait.code.as_str(), "limit" | "sign_in") {
                    reselect.exclude(mc_ports::own_app::exclusion_key(&answer));
                    app_account_wait = Some(wait.earliest_app_retry(app_account_wait));
                    continue;
                }
                // A spend limit on an earlier model does not permit a new
                // attempt after the current request's approval was refused.
                if wait.is_placement_changed() {
                    return Err(TaskError::account_wait(wait, total.map(Box::new)));
                }
                if wait.spend_limit().is_some() {
                    only_request_failures = false;
                    selections_left += usize::from(
                        reselect
                            .after_spend_refusal(
                                client,
                                mc_ports::own_app::exclusion_key(&answer),
                                &wait,
                                Some(&first_child.session),
                                deadline,
                            )
                            .await
                            .ok_or_else(|| {
                                TaskError::account_wait(wait.clone(), total.map(Box::new))
                            })?,
                    );
                    spend_limit = Some(wait.or_sooner(spend_limit));
                    continue;
                }
                let rerouting = wait.refusal.is_some();
                if rerouting && budget_spent(job.remaining_tokens, total) {
                    return Err(TaskError::BudgetStopped(total));
                }
                match reselect
                    .after_refusal(client, select, &answer, wait, deadline)
                    .await
                {
                    Ok(answer) => next = Some(answer),
                    Err(wait) => {
                        let wait = match spend_limit {
                            Some(limit) => limit.or_sooner(Some(wait)),
                            None => wait,
                        };
                        let keep_wait = rerouting || Hold::of(&wait.code).is_some();
                        return Err(waiting(
                            wait,
                            if keep_wait { None } else { paid_failure },
                            total,
                            unusable_reply,
                        ));
                    }
                }
            }
        }
    }
    if let Some(wait) = app_account_wait.filter(|_| paid_failure.is_none()) {
        return Err(TaskError::account_wait(wait, total.map(Box::new)));
    }
    if let Some(wait) =
        spend_limit.filter(|_| paid_failure.is_none() || reselect.covered_wait().is_some())
    {
        return Err(TaskError::account_wait(wait, total.map(Box::new)));
    }
    Err(TaskError::Failed {
        request_specific: (paid_failure.is_some() || unfit) && only_request_failures,
        error: paid_failure.or(failure).unwrap_or_default(),
        usage: total,
        unusable_reply,
    })
}

fn keeper_failure(error: String, usage: Option<StepUsage>) -> TaskError {
    TaskError::Failed {
        error,
        usage,
        unusable_reply: false,
        request_specific: false,
    }
}

fn retain_usage(
    total: &mut Option<StepUsage>,
    reports: &mut Vec<(String, StepUsage)>,
    id: String,
    spent: Option<StepUsage>,
) {
    if let Some(spent) = spent {
        *total = Some(crate::summary::run::add_usage(total.take(), &spent));
        reports.push((id, spent));
    }
}

/// A code belongs here when this one request can never succeed as sent and
/// the code says nothing about the account, model availability or runner.
const REQUEST_REFUSALS: &[&str] = &[
    "request_invalid",
    "invalid_request_error",
    "invalid_request",
    "context_length_exceeded",
    "context_overflow",
    "content_policy_violation",
    "request_too_large",
    "safety_refusal",
];

/// Only explicit request-level provider errors may move a memory back in
/// the queue. An unknown error, including a missing provider, must stop the
/// run instead of making the next batch pay for the same failure.
fn request_refusal(error: &SummaryError) -> bool {
    error.run_policy_error().is_some_and(|error| {
        error.class == "context_overflow"
            || REQUEST_REFUSALS.contains(&error.provider_code.as_str())
            || (matches!(
                error.class.as_str(),
                mc_ports::own_app::FAILED_CLASS | mc_ports::own_app::NEVER_STARTED
            ) && matches!(error.provider_code.as_str(), "too_long" | "content_refused"))
    })
}

fn waiting(
    wait: AccountWait,
    failed: Option<String>,
    usage: Option<StepUsage>,
    unusable_reply: bool,
) -> TaskError {
    failed.map_or_else(
        || TaskError::account_wait(wait, usage.map(Box::new)),
        |error| TaskError::Failed {
            error,
            usage,
            unusable_reply,
            request_specific: false,
        },
    )
}

/// Send `message`, the task's finalize message, to `child`, whose run under
/// `how` stopped at its step cap, and wait for the run that answers it: the
/// same conversation and plan, with [`FINALIZE_STEPS`] steps. Its reply, and
/// whether `task` can use it; a failed send counts as an answer it can't
/// use. An account wait or a send that never ran is returned as the wait.
#[allow(clippy::too_many_arguments)]
async fn finalize<C: RunnerClient>(
    client: &C,
    task: &dyn TaskInput,
    message: &str,
    child: &Child,
    send_id: &str,
    how: &Model<'_>,
    usage: &mut Option<StepUsage>,
    fence: Option<SendFence<'_>>,
) -> Result<(Reply, Result<(), String>), AttemptError> {
    let send_id = format!("{send_id}:finalize");
    match continue_child(client, message, child, &send_id, how, usage, fence).await {
        Ok(ended) if ended.step_capped => Ok((
            ended.reply,
            Err("it asked for another read instead of answering".into()),
        )),
        Ok(Ended { reply, .. }) if reply.length_capped => {
            Ok((reply, Err("the reply hit its output limit".into())))
        }
        Ok(Ended { reply, .. }) => {
            let usable = task.accepts(&reply.text);
            Ok((reply, usable))
        }
        Err(
            SummaryError::AccountWait(wait)
            | SummaryError::NeverRan(wait)
            | SummaryError::PaidThenWait { wait, .. },
        ) => Err(AttemptError::Wait(wait)),
        Err(error) if matches!(error, SummaryError::PackChanged) || error.input_deleted() => {
            Err(AttemptError::Failed {
                error: "pack changed".into(),
                request_specific: false,
            })
        }
        Err(error) => Ok((
            Reply {
                text: String::new(),
                length_capped: false,
                steps: None,
            },
            Err(format!("the send failed: {error}")),
        )),
    }
}

/// What a code-reading child whose completed reply its task can't use is
/// sent, once: why that reply can't be read, then the task's answer format
/// ([`TaskInput::reformat`]).
pub(crate) fn reformat_message(problem: &str, format: &str) -> String {
    format!("Your last message can't be read as your answer: {problem}. Don't read anything more. {format}")
}

/// The start of an unusable reply, quoted on one line, for a failed batch's
/// error.
fn reply_head(text: &str) -> String {
    format!(
        "{:?}",
        text.chars().take(REPLY_HEAD_CHARS).collect::<String>()
    )
}

/// Send one more turn without changing the child's system, tools or policy.
async fn continue_child<C: RunnerClient>(
    client: &C,
    message: &str,
    child: &Child,
    send_id: &str,
    how: &Model<'_>,
    usage: &mut Option<StepUsage>,
    fence: Option<SendFence<'_>>,
) -> Result<Ended, SummaryError> {
    let plan = how.plan.map(|plan| PlanRun {
        plan: plan.plan.clone(),
        max_steps: FINALIZE_STEPS,
    });
    let how = Model {
        model: how.model,
        decision_id: how.decision_id,
        output_tokens: how.output_tokens,
        system: how.system,
        deadline: how.deadline,
        // The child exists, with its plan; a later send carries neither
        // the plan nor the creating send's policies.
        continuation: true,
        creates_child: false,
        keep_child: how.keep_child,
        send: how.send,
        cache_ttl: how.cache_ttl,
        plan: plan.as_ref(),
        attribution: how.attribution,
    };
    send_and_wait_guarded(client, child, send_id, message, &how, usage, None, fence).await
}

/// Why a code-reading child has no plan.
enum ReaderPlan {
    /// This model's runner can't take one: try another model.
    Runner(String),
    /// The code-reading tools themselves are unavailable.
    Tools(String),
}

/// The plan a code-reading child of `child`'s runner is created with:
/// `reader`'s reader tools in the child's folder, and `system` as its text.
async fn reader_plan<C: RunnerClient>(
    client: &C,
    child: &Child,
    reader: &super::plan::Reader,
    system: &str,
    deadline: tokio::time::Instant,
) -> Result<serde_json::Map<String, serde_json::Value>, ReaderPlan> {
    if !client.child_plans(child).await {
        return Err(ReaderPlan::Runner(format!(
            "{} takes no fetch plan, so it can't give the task tools",
            child.session.runner
        )));
    }
    let answer = reader
        .catalog(client, child, Some(deadline))
        .await
        .map_err(|error| ReaderPlan::Tools(format!("the code-reading tools: {error}")))?;
    let tools = super::plan::reader_tools(reader.provider(), &answer).map_err(ReaderPlan::Tools)?;
    match super::plan::plan(&tools, reader, crate::MODULE_ID, system).map_err(ReaderPlan::Tools)? {
        serde_json::Value::Object(plan) => Ok(plan),
        _ => unreachable!("a plan is an object"),
    }
}

/// The child session of a run's `attempt` (one per model) and `retry`.
pub fn child_session(run_id: &str, attempt: usize, retry: usize) -> String {
    format!("{CHILD}:{run_id}:{attempt}.{retry}")
}

#[cfg(any(test, feature = "test-support"))]
#[cfg_attr(not(test), allow(dead_code, unused_imports))]
#[path = "run_tests.rs"]
pub mod tests;
