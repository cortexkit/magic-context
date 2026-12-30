//! The two-pass historian's second turn: reconcile candidate facts with the
//! project's memories in the conversation the first turn answered in, and
//! resolve each fact through the shared applier. Ported from the plugin's
//! `memory/turn-two.ts`, `turn-two-retrieval.ts` and `turn-two-scoring.ts`.
//!
//! Fact states (`memory_pending_facts.state`): `retryable` facts are the only
//! ones sent; `in_flight` facts are reserved by one send (a stage) from
//! before it goes out until each resolves, and stay reserved across an
//! unknown outcome; `applied`, `covered` and `decided_pending` are final.
//!
//! What spends one of a fact's three attempts: a send that fails, a reply
//! that is no valid envelope (every fact of the send), a check that fails
//! to send, a source that moved since the decision read it, giving up on a
//! send whose outcome stays unknown, a memory pack that changed while the
//! stage held the fact, and a module process that ended while it worked on
//! the fact itself. A decision that is malformed, refused by a gate or a
//! check, or abstains leaves its fact pending at once.
//!
//! A module restart spends none: people restart the module many times a day,
//! and three restarts must not lose a fact. But a fact can also be the
//! reason the module ended, and without a limit it would end the next
//! process too, and the one after it. Two rules tell the cases apart:
//! - While a saved reply is worked on, the stage names the facts in work
//!   ([`IN_WORK`]): every one it holds while the reply is parsed, then each
//!   in turn. It names none while a fact waits for a check's model. A fact
//!   still named when the next process starts spends an attempt.
//! - Reading or sending text about a fact can end the process too, and looks
//!   the same as a restart during the wait for the model. So only a fact's
//!   first [`FREE_RESTARTS`] interruptions are free.
//!
//! Differences from the plugin: every call names its model, and the runner
//! reports none back, so the second turn and its checks run on the first
//! turn's model and settings and no reply is matched against a frozen
//! identity. Within one module process, a send whose outcome is unknown is
//! reattached by sending it again under the same send id, which a runner
//! answers with the run it already started. An unanswered send of an earlier
//! process is never resumed: module start hands its facts back to the
//! backlog ([`release_at_restart`]). A reply an earlier process saved is
//! kept, because it is paid for. Its stage keeps its facts until the chat is
//! live again and can say which settings and memory authority apply; then it
//! is checked and applied like a reply that just came in ([`take_up`]). If
//! the chat stays away for [`UNREACHABLE_MAX_AGE_MS`], the facts go back
//! ([`release_unclaimed`]).
//!
//! Workspace level: a project in a workspace of two or more projects (its
//! memory context's workspace, as Entorhinal lists that workspace's
//! projects) is sent one more decision rule, and its facts' neighbours
//! include the workspace's memories, marked as such. Only then may a `new`
//! decision store its memory for the workspace, and an `edit`, `replaces`
//! or `merge` change a workspace memory, which keeps its level; a merge of
//! memories at different levels is refused. The stage's request records the
//! workspace, so resolving its reply, recovery included, knows what the
//! request showed.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use cortexkit_role_compaction::read::{SessionRef, StepUsage};
use cortexkit_role_compaction::setup::ModelRef;
use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};
use serde_json::{json, Value};

use super::applier::{self, Admission, Reservation, Resolution};
use super::constants::{MAX_STAGE2_ATTEMPTS, NEIGHBOUR_SHORTLIST_CAP, RETRY_BACKLOG_PER_RUN};
use super::envelope::{
    self, Decision, Entry, Neighbour, PromptBlock, PromptFact, PromptItem, Score,
};
use super::gates::{self, AddedClause, ChangedClause, Check, Revision, Verdict};
use super::text::{
    lifecycle_text_hash, normalize_lifecycle_text, split_memory_clauses, EvidenceBlock,
};
use super::{closed_material, stored_text_sql as stored_text};
use crate::client::{Child, RunnerClient};
use crate::context_db::ContextDb;
use crate::memory_profile::visibility::{self, Reader};
use crate::stop_session::{self, Kind, MemoryJob, Sessions};
use crate::summary::account_wait::{AccountWait, SendKind};
use crate::summary::prompts::WorkspaceRule;
use crate::summary::run::{self, Continuation, Model, SummaryError};
use crate::workspace_members::Lookup;

use super::pack_authority::{
    Current, Expected, Live, CHANGED, PACK_DIGEST, PACK_NAME, READER_DIGEST,
};

pub const STAGE: &str = "turn_two";
/// The second turn's prompt bound in UTF-16 units: whole facts and items
/// only; the rest wait, and the prompt says how many.
pub const PROMPT_MAX: usize = 160_000;
/// Recovery visits after which a send whose outcome is still unknown is
/// given up.
pub const UNKNOWN_MAX_VISITS: i64 = 3;
/// How long recovery may rely on a child: the runner can delete an unkept
/// child a day after its last activity.
pub const UNREACHABLE_MAX_AGE_MS: i64 = 24 * 60 * 60 * 1000;
/// The restarts that may interrupt one fact without spending an attempt. A
/// fact that ends the process while it is sent looks like an ordinary restart,
/// and nobody restarts eleven times while the same fact is under way.
pub const FREE_RESTARTS: i64 = 10;
/// The member of a stage's request that lists the facts whose saved decision
/// this process is working on.
const IN_WORK: &str = "$.factsInWork";
/// The member that counts the module processes after the first that worked on
/// a stage's saved reply.
const TAKEN_UP: &str = "$.replyTakenUp";
/// How long one send or check may take.
const TIMEOUT: Duration = Duration::from_secs(20 * 60);
/// What a check's child session adds to its parent's.
const CHECK_CHILD: &str = "mc-check";
/// The neighbours a fact is shown at most (`TURN_TWO_NEIGHBOUR_LIMIT`).
const NEIGHBOUR_LIMIT: usize = 3;

tokio::task_local! {
    static SESSION_STOPS: Arc<Sessions>;
    static STOP_JOB: Arc<MemoryJob>;
    pub static LIVE_PACK: Live;
}

/// Run `apply` in one immediate transaction and commit it, handing it the
/// live memory pack read just before the transaction started.
fn write<T, E: From<rusqlite::Error>>(
    db: &ContextDb,
    apply: impl FnOnce(&Transaction<'_>, Option<&Current>) -> Result<T, E>,
) -> Result<T, E> {
    let live = LIVE_PACK.try_with(Clone::clone).ok();
    let current = live.as_ref().map(Live::read);
    db.with_connection(|conn| {
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let result = apply(&tx, current.as_deref())?;
        tx.commit()?;
        Ok(result)
    })
}

fn memory_reader(expected: &Expected) -> Reader {
    LIVE_PACK
        .try_with(|live| {
            let current = live.read();
            if current.refusal(expected).is_none() {
                current.reader.clone()
            } else {
                Reader::default()
            }
        })
        .unwrap_or_default()
}

fn reader_for_send(expected: &Expected) -> Result<(Reader, Option<String>), &'static str> {
    LIVE_PACK
        .try_with(|live| {
            let current = live.read();
            match current.refusal(expected) {
                Some(reason) => Err(reason),
                None => Ok((current.reader.clone(), current.reader_digest.clone())),
            }
        })
        .unwrap_or_else(|_| Ok((Reader::default(), None)))
}

fn may_send(expected: &Expected, reader_digest: Option<&str>, generation: u64) -> bool {
    let live = LIVE_PACK.try_with(Clone::clone).ok();
    stamp_matches(live.as_ref(), expected, reader_digest, generation)
}

fn stamp_matches(
    live: Option<&Live>,
    expected: &Expected,
    reader_digest: Option<&str>,
    generation: u64,
) -> bool {
    let current = live.map(Live::read);
    stamp_refusal(current.as_deref(), expected, reader_digest, generation).is_none()
}

fn stamp_refusal(
    current: Option<&Current>,
    expected: &Expected,
    reader_digest: Option<&str>,
    generation: u64,
) -> Option<&'static str> {
    current
        .and_then(|current| current.refusal(expected))
        .or_else(|| {
            (generation != visibility::generation()
                || current.is_some_and(|current| current.reader_digest.as_deref() != reader_digest))
            .then_some(CHANGED)
        })
}

fn dispatch_check(
    expected: Expected,
    reader_digest: Option<String>,
    generation: u64,
) -> crate::client::DispatchCheck {
    let live = LIVE_PACK.try_with(Clone::clone).ok();
    Arc::new(move || {
        stamp_matches(
            live.as_ref(),
            &expected,
            reader_digest.as_deref(),
            generation,
        )
    })
}

pub fn record_transport(db: &ContextDb, stage: &str, send: &str, submission: Option<&str>) -> bool {
    db.with_connection(|conn| {
        conn.execute(
            "UPDATE memory_stage_attempts SET request_json = json_set(request_json,
           '$.transportSubmissionId', CASE WHEN ?3 IS NOT NULL THEN ?3
               WHEN json_extract(request_json, '$.transportSendId') = ?2
                 THEN json_extract(request_json, '$.transportSubmissionId') END,
           '$.transportSendId', ?2)
           WHERE stage_key = ?1 AND state IN ('reserved', 'sending')",
            params![stage, send, submission],
        )
    })
    .is_ok_and(|changed| changed == 1)
}

async fn track_stage<T, E: From<String>>(
    db: &ContextDb,
    carrier: &Carrier,
    stage: &str,
    work: impl std::future::Future<Output = Result<T, E>>,
) -> Result<Option<T>, E> {
    let Ok(sessions) = SESSION_STOPS.try_with(Arc::clone) else {
        return work.await.map(Some);
    };
    let facts = reserved_facts(db, stage)?
        .into_iter()
        .map(|fact| fact.id)
        .collect();
    let owner = carrier.owner_key();
    let stage = Some((stage.to_owned(), facts));
    if let Ok(job) = STOP_JOB.try_with(Arc::clone) {
        job.track(&owner, stage, work).await.transpose()
    } else {
        sessions
            .track(&owner, Kind::MemoryStep, stage, work)
            .await
            .map(Some)
    }
}
/// One second turn to run.
#[derive(Clone)]
pub struct Job {
    /// The session the summary ran for; it owns the send.
    pub owner: SessionRef,
    pub project: String,
    /// The session's project folder, where the runner creates check children.
    pub project_root: Option<String>,
    pub continuation: Continuation,
    pub memory_enabled: bool,
    pub auto_promote: bool,
    pub embedding: Option<crate::embedding::Provider>,
    /// The session's writer authority, for new memories' level records.
    pub authority: Option<crate::memory_levels::Authority>,
    /// The agent the session works for, as its route's scope names it: the
    /// attribution facts of the check children name it
    /// ([`crate::attribution`]).
    pub agent_id: Option<String>,
}

impl Job {
    pub fn own_agent(&self) -> Option<&str> {
        self.authority.as_ref()?.staged_agent(&self.project)
    }

    pub fn actual_project(&self) -> Option<String> {
        (!crate::memory_levels::is_reserved_project_key(&self.project))
            .then(|| self.project.clone())
    }
}

/// How a second turn ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    Skipped(&'static str),
    Stopped,
    NothingToSend,
    Resolved,
    /// A send or check outcome is unknown: its facts stay reserved for
    /// recovery.
    InFlight,
    /// An account or a spending limit refused this decision. The revoked
    /// stage's facts wait for the next summary's child, but the next summary
    /// can select at once.
    Requeued,
    /// The stage is revoked without spending an attempt, and the owning
    /// session needs to honor a wait before resuming work.
    AccountWait(AccountWait),
    /// Only the chat's open sends were recovered; nothing new was to be sent.
    Recovered,
    Failed(String),
}

impl Outcome {
    fn after_wait(wait: AccountWait) -> Self {
        if wait.refusal.is_some() || wait.spend_limit().is_some() {
            Self::Requeued
        } else {
            Self::AccountWait(wait)
        }
    }
}

/// Stages this process is working on, so recovery leaves them alone. A
/// stage is named by its store and its key: two stores can hold the same
/// key (every test store does), and work on one must not hide the other's.
fn working() -> &'static Mutex<BTreeSet<(std::path::PathBuf, String)>> {
    static WORKING: OnceLock<Mutex<BTreeSet<(std::path::PathBuf, String)>>> = OnceLock::new();
    WORKING.get_or_init(|| Mutex::new(BTreeSet::new()))
}

/// Holds a store's stage in [`working`] until dropped. A first turn's
/// recovery claims its send record the same way ([`crate::summary::follow`]).
#[derive(Debug)]
pub(in crate::summary) struct Working((std::path::PathBuf, String));

impl Working {
    pub(in crate::summary) fn claim(db: &ContextDb, stage: &str) -> Option<Self> {
        let held = (db.path.clone(), stage.to_owned());
        let claimed = working()
            .lock()
            .expect("working stages")
            .insert(held.clone());
        // Check the rest after claiming, so no retiring reader can mark the
        // stage between the check and the claim. Dropping this guard removes
        // only its own claim.
        let working = claimed.then(|| Self(held))?;
        if SESSION_STOPS
            .try_with(|sessions| sessions.stage_resting(stage))
            .unwrap_or(false)
        {
            return None;
        }
        Some(working)
    }
}

impl Drop for Working {
    fn drop(&mut self) {
        working().lock().expect("working stages").remove(&self.0);
    }
}

/// Where a send goes and how it is made: the first turn's child and model.
#[derive(Clone, Debug)]
pub struct Carrier {
    runner: String,
    app: bool,
    /// Stage and check-attempt rows belong to the owning session's harness.
    harness: String,
    child_harness: String,
    owner: String,
    child: String,
    project_root: Option<String>,
    model: ModelRef,
    decision_id: String,
    output_tokens: u64,
    language: Option<String>,
    /// Keep the check children this carrier creates ([`Model::keep_child`]).
    keep_child: bool,
    /// The agent and the project the check children this carrier creates
    /// are attributed to, with the owning session as their parent.
    alfonso: Option<String>,
    project: Option<String>,
    payer: crate::client::Payer,
    telemetry: Option<crate::summary::telemetry::Record>,
}

const APP_CARRIER: &str = "ck-mc:app:";

fn carrier_name(runner: &str, app: bool) -> String {
    let prefix = if app { APP_CARRIER } else { "ck-mc:" };
    format!("{prefix}{runner}")
}

fn carrier_runner(carrier: &str) -> Option<(&str, bool)> {
    carrier
        .strip_prefix(APP_CARRIER)
        .map(|runner| (runner, true))
        .or_else(|| carrier.strip_prefix("ck-mc:").map(|runner| (runner, false)))
}

impl Carrier {
    fn owner_key(&self) -> SessionRef {
        SessionRef::new(
            self.runner.clone(),
            self.harness.clone(),
            self.owner.clone(),
        )
    }

    pub fn of(job: &Job) -> Self {
        Self {
            runner: job.owner.runner.clone(),
            app: chat_origin::personal(),
            harness: job.owner.harness.clone(),
            child_harness: job.continuation.child.session.harness.clone(),
            owner: job.owner.session.clone(),
            child: job.continuation.child.session.session.clone(),
            project_root: job.project_root.clone(),
            model: job.continuation.model.clone(),
            decision_id: job.continuation.decision_id.clone(),
            output_tokens: job.continuation.output_tokens,
            language: job.continuation.language.clone(),
            keep_child: job.continuation.keep_child,
            alfonso: job.agent_id.clone(),
            project: job.actual_project(),
            payer: job.continuation.child.payer.clone(),
            telemetry: job.continuation.telemetry.clone(),
        }
    }

    /// App sends have a distinct durable carrier so restart can settle them
    /// without assuming that sending the same facts again is free.
    fn name(&self) -> String {
        carrier_name(&self.runner, self.app)
    }

    fn child(&self, session: &str) -> Child {
        Child {
            session: SessionRef::new(self.runner.clone(), self.child_harness.clone(), session),
            project_root: self.project_root.clone(),
            payer: crate::client::Payer::Unnamed,
        }
    }

    fn model_json(&self) -> Value {
        json!({
            "provider": self.model.provider,
            "model": self.model.model,
            "variant": self.model.variant,
            "decision": self.decision_id,
            "outputTokens": self.output_tokens,
            "language": self.language,
        })
    }

    fn stage_model_json(&self) -> Value {
        let mut model = self.model_json();
        // Recovery needs the child's route, but check keys hash only the model
        // profile so a route change never causes the same check to be sent twice.
        model["childHarness"] = json!(self.child_harness);
        if !self.payer.is_unnamed() {
            model["payer"] = json!(self.payer);
        }
        model
    }

    /// The carrier a stage row and its request name, for recovery. Whether
    /// its check children are kept is the recovering job's current choice:
    /// stage rows don't record it.
    fn from_stage(row: &StageRow, project_root: Option<String>, keep_child: bool) -> Option<Self> {
        let (runner, app) = carrier_runner(&row.carrier)?;
        let model = &row.request["model"];
        let mut chosen = ModelRef::new(
            model["provider"].as_str()?.to_owned(),
            model["model"].as_str()?.to_owned(),
        );
        chosen.variant = model["variant"].as_str().map(str::to_owned);
        Some(Self {
            runner: runner.to_owned(),
            app,
            harness: row.harness.clone(),
            // Older stages did not record a child route and used the owner's.
            child_harness: model["childHarness"]
                .as_str()
                .unwrap_or(&row.harness)
                .to_owned(),
            owner: row.session.clone(),
            child: row.child.clone()?,
            project_root,
            model: chosen,
            decision_id: model["decision"].as_str()?.to_owned(),
            output_tokens: model["outputTokens"].as_u64()?,
            language: model["language"].as_str().map(str::to_owned),
            keep_child,
            alfonso: None,
            project: None,
            payer: model.get("payer").map_or_else(
                || Some(crate::client::Payer::Unnamed),
                |payer| serde_json::from_value(payer.clone()).ok(),
            )?,
            // Recovered stages belong to an earlier publication, not to the
            // run whose second turn happens to recover them.
            telemetry: None,
        })
    }

    /// Attribute the check children of a carrier recovered by `job` to the
    /// job's project, which every stage it recovers belongs to, and to the
    /// job's agent when the stage is the job's own session's. A stage of
    /// another session of the project names no agent: the job doesn't know
    /// that session's.
    fn attribute_for(&mut self, job: &Job) {
        let own = self.runner == job.owner.runner
            && self.harness == job.owner.harness
            && self.owner == job.owner.session;
        self.alfonso = if own { job.agent_id.clone() } else { None };
        self.project = job.actual_project();
    }

    /// What the check children this carrier creates are for: the owning
    /// session's summary.
    fn purpose(&self) -> crate::attribution::Purpose {
        crate::attribution::Purpose::summary(
            &self.owner_key(),
            self.alfonso.as_deref(),
            self.project.as_deref(),
        )
    }

    fn input_deleted(&self, conn: &Connection) -> rusqlite::Result<bool> {
        let carrier = self.child(&self.child).session;
        if crate::attribution::child_may_publish(conn, &carrier, false)? {
            return Ok(false);
        }
        mc_db::side_chats::requeue(conn, &carrier, crate::memory_writes::now_ms())?;
        Ok(true)
    }

    /// Send `prompt` in `child` under `send_id` with `system`, and wait. A
    /// send that creates a check child records its attribution fact in `db`
    /// first.
    #[cfg(test)]
    async fn send<'a, C: RunnerClient>(
        &self,
        client: &C,
        db: &ContextDb,
        child: &str,
        send_id: &str,
        prompt: impl Into<FollowUp<'a>> + Send,
        system: &str,
    ) -> Result<run::Reply, SummaryError> {
        self.send_guarded(client, db, self.child(child), send_id, prompt, system, None)
            .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn send_guarded<'a, C: RunnerClient>(
        &self,
        client: &C,
        db: &ContextDb,
        child: Child,
        send_id: &str,
        prompt: impl Into<FollowUp<'a>> + Send,
        system: &str,
        fence: Option<run::SendFence<'_>>,
    ) -> Result<run::Reply, SummaryError> {
        use cortexkit_role_routing::report::Outcome as RouteOutcome;
        let prompt = prompt.into();
        let deletion_fence = db
            .with_connection(|conn| {
                let first = self.child(&self.child).session;
                mc_db::side_chats::Fence::stored(conn, &crate::attribution::fact_id(&first))
            })
            .map_err(|error| {
                SummaryError::Failed(format!("reading the summary input fence: {error}"))
            })?;
        if db
            .with_connection(|conn| self.input_deleted(conn))
            .map_err(|error| {
                SummaryError::Failed(format!("checking the summary input fence: {error}"))
            })?
        {
            return Err(SummaryError::InputDeleted);
        }
        let deletion_fence = match deletion_fence {
            Some(fence) => fence,
            None => run::summary_deletion_fence(db, &self.owner_key(), self.project.as_deref())?,
        };
        let purpose = self.purpose();
        let how = Model {
            model: &self.model,
            decision_id: &self.decision_id,
            output_tokens: self.output_tokens,
            system,
            deadline: tokio::time::Instant::now() + TIMEOUT,
            // Preserve the existing second-turn and memory-check parameters.
            continuation: true,
            // Turn two reuses the first turn's child; memory fact checks use their
            // own child, even when reattaching an interrupted check by send id.
            creates_child: child.session.session != self.child,
            keep_child: self.keep_child,
            cache_ttl: cortexkit_role_llm_runner::cache::Ttl::Short,
            plan: None,
            send: if child.session.session == self.child {
                SendKind::TurnTwo
            } else {
                SendKind::FactCheck
            },
            attribution: Some(crate::attribution::Attribution {
                db,
                purpose: &purpose,
                deletion_fence: Some(&deletion_fence),
            }),
        };
        let mut usage: Option<StepUsage> = None;
        let result = if let Some(telemetry) = &self.telemetry {
            use crate::summary::telemetry::{summary_error_class, Pass};
            let mut observed = run::ObservedSend::default();
            let result = run::send_and_wait_guarded(
                client,
                &child,
                send_id,
                prompt.text,
                &how,
                &mut usage,
                Some(&mut observed),
                fence,
            )
            .await
            .and_then(|ended| ended.completed());
            let error = match &result {
                Ok(reply) if reply.length_capped => Some("output_limit"),
                Ok(_) => None,
                Err(error) => Some(summary_error_class(error)),
            };
            let pass = if how.send == SendKind::FactCheck {
                Pass::FactCheck
            } else {
                Pass::Two
            };
            telemetry.observed(pass, &self.model, observed, usage.is_some(), error);
            result
        } else {
            run::send_and_wait_guarded(
                client,
                &child,
                send_id,
                prompt.text,
                &how,
                &mut usage,
                None,
                fence,
            )
            .await
            .and_then(run::Ended::completed)
            .map_err(|error| match error {
                SummaryError::RunFailed(error) => SummaryError::Failed(error.to_string()),
                SummaryError::RetryableSend { error, .. } => SummaryError::Failed(error),
                error => error,
            })
        };
        if let Some(usage) = usage
            .as_ref()
            .filter(|_| !matches!(&result, Err(error) if matches!(error.bookkeeping(), SummaryError::Uncertain(_) | SummaryError::OutcomeUnknown(_) | SummaryError::Payer(_))))
        {
            let root = run::summary_run_id(&self.child);
            let id = if how.send == SendKind::FactCheck {
                format!("{root}:check:{send_id}")
            } else if prompt.scoring_only {
                format!("{root}:score")
            } else {
                format!("{root}:turn2")
            };
            let outcome = if result.is_ok() {
                RouteOutcome::Completed
            } else {
                RouteOutcome::Cancelled
            };
            client
                .report_child_usage(crate::routing::report(
                    &self.decision_id,
                    outcome,
                    Some((&id, usage)),
                ))
                .await;
        }
        result
    }
}

struct FollowUp<'a> {
    text: &'a str,
    scoring_only: bool,
}

impl<'a> From<&'a str> for FollowUp<'a> {
    fn from(text: &'a str) -> Self {
        Self {
            text,
            scoring_only: false,
        }
    }
}

/// A candidate fact as the second turn reads it.
#[derive(Clone, Debug)]
pub struct FactRow {
    pub id: i64,
    project: String,
    publication: String,
    category: String,
    content: String,
    anchor_known: bool,
    attempts: i64,
    reason: Option<String>,
}

const FACT_COLUMNS: &str =
    "f.id, f.project_path, f.publication_id, f.category, f.content, f.anchor_known, f.fact_attempts, f.reason";

fn fact_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<FactRow> {
    Ok(FactRow {
        id: row.get(0)?,
        project: row.get(1)?,
        publication: row.get(2)?,
        category: row.get(3)?,
        content: row.get(4)?,
        anchor_known: row.get::<_, i64>(5)? == 1,
        attempts: row.get(6)?,
        reason: row.get(7)?,
    })
}

mod chat_origin;
pub use chat_origin::with_chat_sources;

const PUBLISHED_SOURCE: &str = "LEFT JOIN memory_stage_attempts source ON source.rowid = (
                 SELECT first.rowid FROM memory_stage_attempts first
                  WHERE first.project_path=f.project_path AND first.publication_id=f.publication_id
                    AND first.stage='turn_one' AND first.state='published'
                  ORDER BY first.run_attempt DESC LIMIT 1
             )";

fn fact_origin() -> String {
    if !chat_origin::restricting() {
        return String::new();
    }
    format!(
        " AND source.session_id = p.source_session_id AND source.harness <> ''{}",
        chat_origin::for_chat("source.harness", "source.session_id")
    )
}

/// Every `retryable` fact of this publication, then at most
/// [`RETRY_BACKLOG_PER_RUN`] of earlier committed publications of the
/// project. The backlog takes facts that can start a request first, then
/// lost answers, oldest first within each group. Only facts under one of `categories`' fact
/// categories are taken: a fact belongs to the profile whose summarizer
/// extracted it, and the rest of the project's backlog stays as it is for a
/// session whose profile has its category. Lost answers can ride with other
/// facts, but cannot start another paid send on their own.
fn select_facts(
    conn: &Connection,
    project: &str,
    publication: &str,
    categories: &crate::memory_categories::Categories,
    required_digest: Option<&str>,
    compiled: Option<&str>,
    agent: Option<&str>,
) -> rusqlite::Result<Vec<FactRow>> {
    let tags = Value::from(
        categories
            .facts()
            .map(|category| category.tag.as_str())
            .collect::<Vec<_>>(),
    )
    .to_string();
    let resting = json!(SESSION_STOPS
        .try_with(|sessions| sessions.resting_facts())
        .unwrap_or_default())
    .to_string();
    let origin = fact_origin();
    let current_join = if origin.is_empty() {
        String::new()
    } else {
        format!("\n             {PUBLISHED_SOURCE}")
    };
    let mut facts: Vec<FactRow> = conn
        .prepare_cached(&format!(
            "SELECT {FACT_COLUMNS} FROM memory_pending_facts f
             JOIN memory_publications p ON p.publication_id = f.publication_id{current_join}
             WHERE f.project_path = ?1 AND f.publication_id = ?2 AND f.state = 'retryable'
               AND NOT {closed}
               AND f.category IN (SELECT value FROM json_each(?3))
                AND f.id NOT IN (SELECT value FROM json_each(?4))
                AND (?5 IS NULL OR EXISTS (SELECT 1 FROM memory_stage_attempts s
                    WHERE s.project_path = f.project_path AND s.publication_id = f.publication_id
                      AND s.stage = 'turn_one' AND s.state = 'published'
                      AND json_extract(s.request_json, '$.agentMemoryOwner') = ?5)){origin}
               ORDER BY f.id",
            closed = closed_material::source_closed("p.source_session_id"),
        ))?
        .query_map(
            params![project, publication, tags, resting, agent],
            fact_row,
        )?
        .collect::<Result<_, _>>()?;
    let backlog: Vec<FactRow> = conn
        .prepare_cached(&format!(
            "SELECT {FACT_COLUMNS} FROM memory_pending_facts f
             JOIN memory_publications p ON p.publication_id = f.publication_id
             LEFT JOIN memory_stage_attempts source ON source.rowid = (
                 SELECT first.rowid FROM memory_stage_attempts first
                  WHERE first.project_path=f.project_path AND first.publication_id=f.publication_id
                    AND first.stage='turn_one' AND first.state='published'
                  ORDER BY first.run_attempt DESC LIMIT 1
             )
             WHERE f.project_path = ?1 AND f.publication_id != ?2 AND f.state = 'retryable'
               AND p.commit_order IS NOT NULL
               AND f.category IN (SELECT value FROM json_each(?4))
                AND f.id NOT IN (SELECT value FROM json_each(?5))
                 AND (?6 IS NULL OR json_extract({request}, '$.{PACK_DIGEST}') = ?6
                     OR (json_type({request}, '$.{PACK_DIGEST}') IS NULL
                          AND COALESCE(json_extract({request}, '$.{PACK_NAME}'), ?8) = ?7))
                 AND (?9 IS NULL OR json_extract({request}, '$.agentMemoryOwner') = ?9)
               AND NOT {closed}{origin}
             ORDER BY CASE WHEN f.reason IN (SELECT value FROM json_each(?10)) THEN 1 ELSE 0 END,
                      p.commit_order, f.id LIMIT ?3",
            // A fact of a chat a retire closed is never sent to the model.
            closed = closed_material::source_closed("p.source_session_id"),
            request =
                "CASE WHEN json_valid(source.request_json) THEN source.request_json ELSE '{}' END"
        ))?
        .query_map(
            params![
                project,
                publication,
                RETRY_BACKLOG_PER_RUN as i64,
                tags,
                resting,
                required_digest,
                compiled,
                crate::memory_categories::Categories::bundled().pack(),
                agent,
                json!(LOST_ANSWER_REASONS).to_string(),
            ],
            fact_row,
        )?
        .collect::<Result<_, _>>()?;
    facts.extend(backlog);
    if facts.iter().all(|fact| lost_answer(fact.reason.as_deref())) {
        facts.clear();
    }
    Ok(facts)
}

/// A fact's stored evidence blocks with their source session, oldest first.
pub fn fact_blocks(conn: &Connection, fact: i64) -> rusqlite::Result<Vec<(String, EvidenceBlock)>> {
    conn.prepare_cached(
        "SELECT b.source_session_id, b.start_ordinal, b.end_ordinal, b.role, b.parts_json, b.joined_text
         FROM memory_fact_block_links l JOIN memory_fact_blocks b ON b.id = l.block_id
         WHERE l.fact_id = ?1 ORDER BY b.start_ordinal",
    )?
    .query_map(params![fact], |row| {
        let role: String = row.get(3)?;
        let mut parts: Vec<String> = serde_json::from_str(&row.get::<_, String>(4)?).unwrap_or_default();
        let mut joined_text: String = row.get(5)?;
        if matches!(role.as_str(), "U" | "user") {
            for part in &mut parts {
                if let std::borrow::Cow::Owned(cleaned) = mc_base::hint_text::without_normalized_hint(part) {
                    *part = cleaned;
                }
            }
            joined_text = mc_base::hint_text::without_normalized_hint(&joined_text).into_owned();
        }
        Ok((
            row.get::<_, String>(0)?,
            EvidenceBlock {
                start_ordinal: row.get(1)?,
                end_ordinal: row.get(2)?,
                role,
                parts,
                joined_text,
            },
        ))
    })?
    .collect()
}

fn publication_session(conn: &Connection, publication: &str) -> rusqlite::Result<String> {
    Ok(conn
        .query_row(
            "SELECT source_session_id FROM memory_publications WHERE publication_id = ?1",
            params![publication],
            |row| row.get(0),
        )
        .optional()?
        .unwrap_or_default())
}

/// A memory as a neighbour: live, with its revision. A memory of the
/// project's `workspace` is one too when the request shows them.
fn neighbour_of(
    conn: &Connection,
    project: &str,
    workspace: Option<&str>,
    agent: Option<&str>,
    id: i64,
    reader: &Reader,
) -> rusqlite::Result<Option<Neighbour>> {
    conn.query_row(
        "SELECT id, revision, origin_category, content, level FROM memories
         WHERE id = ?1 AND ((level = 'project' AND owner_id = ?2)
            OR (level = 'workspace' AND owner_id = ?3)
            OR (level = 'agent' AND owner_id = ?5 AND (expires_at IS NULL OR expires_at > ?6)))
           AND COALESCE(status, 'active') != 'archived'
           AND mc_memory_visible(category, sensitive, ?4)",
        params![
            id,
            (!crate::memory_levels::is_reserved_project_key(project)).then_some(project),
            workspace,
            reader.sql_arg(),
            agent,
            crate::memory_writes::now_ms()
        ],
        |row| {
            Ok(Neighbour {
                id: row.get(0)?,
                revision: row.get(1)?,
                category: row.get(2)?,
                content: row.get(3)?,
                workspace: row.get::<_, String>(4)? == "workspace",
            })
        },
    )
    .optional()
}

/// The workspace's live memories whose words match `fact`, best first, as
/// [`crate::search::sources::memory_words`] finds a project's.
fn owner_words(
    conn: &Connection,
    level: &str,
    owner: &str,
    fact: &str,
    limit: usize,
    reader: &Reader,
) -> Vec<i64> {
    let query = fact.trim();
    if query.is_empty() || limit == 0 {
        return Vec::new();
    }
    let read = |fts: &str| -> Vec<i64> {
        if fts.is_empty() {
            return Vec::new();
        }
        let found = || -> rusqlite::Result<Vec<i64>> {
            conn.prepare_cached(
                "SELECT memories.id FROM memories_fts INNER JOIN memories ON memories.id = memories_fts.rowid
                  WHERE memories.level = ?6 AND memories.owner_id = ?1
                    AND memories.status IN ('active', 'permanent')
                    AND (memories.expires_at IS NULL OR memories.expires_at > ?2)
                    AND memories_fts MATCH ?3
                    AND mc_memory_visible(memories.category, memories.sensitive, ?5)
                  ORDER BY bm25(memories_fts), memories.updated_at DESC, memories.id ASC LIMIT ?4",
            )?
            .query_map(
                 params![owner, crate::memory_writes::now_ms(), fts, limit as i64, reader.sql_arg(), level],
                |row| row.get(0),
            )?
            .collect()
        };
        found().unwrap_or_default()
    };
    let ids = read(&crate::search::text::sanitize_fts_query(query));
    if ids.is_empty() {
        read(&crate::search::text::relaxed_fts_query(query))
    } else {
        ids
    }
}

/// Every vector the workspace's memories have under `model`.
fn owner_vectors(
    conn: &Connection,
    level: &str,
    owner: &str,
    model: &str,
    reader: &Reader,
) -> Vec<(i64, Vec<f32>)> {
    let found = || -> rusqlite::Result<Vec<(i64, Vec<u8>)>> {
        conn.prepare_cached(
            "SELECT e.memory_id, e.embedding FROM memory_embeddings e
               JOIN memories m ON m.id = e.memory_id
              WHERE m.level = ?4 AND m.owner_id = ?1 AND e.model_id = ?2
                AND mc_memory_visible(m.category, m.sensitive, ?3)",
        )?
        .query_map(params![owner, model, reader.sql_arg(), level], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })?
        .collect()
    };
    found()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|(id, blob)| Some((id, crate::embedding::decode(&blob)?)))
        .collect()
}

const STOP_WORDS: &str = "a an the is are was were be been to of for in on at with by from and or not no it its this that as must should always never use only project user agent when after before every all can do does into than then same both";

fn terms(text: &str) -> BTreeSet<String> {
    let stop: BTreeSet<&str> = STOP_WORDS.split(' ').collect();
    text.to_lowercase()
        .split(|ch: char| !(ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_'))
        .filter(|word| word.len() > 2 && !stop.contains(word))
        .map(str::to_owned)
        .collect()
}

/// The neighbours worth showing: substantial shared words, or close
/// meaning; a lone generic keyword is not a neighbour
/// (`rankTurnTwoNeighbours`).
fn rank_neighbours(
    fact: &str,
    candidates: Vec<Neighbour>,
    semantic: &BTreeMap<i64, f64>,
) -> Vec<Neighbour> {
    let query = terms(fact);
    let mut ranked: Vec<(f64, Neighbour)> = candidates
        .into_iter()
        .filter_map(|neighbour| {
            let words = terms(&neighbour.content);
            let shared = query.iter().filter(|word| words.contains(*word)).count();
            let lexical = shared as f64 / query.len().max(1) as f64;
            let meaning = semantic.get(&neighbour.id).copied().unwrap_or(0.0);
            let relevant = (shared >= query.len().min(2) && lexical >= 0.35 && !query.is_empty())
                || meaning >= 0.75;
            relevant.then_some((lexical.max(meaning), neighbour))
        })
        .collect();
    ranked.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.id.cmp(&b.1.id)));
    ranked
        .into_iter()
        .take(NEIGHBOUR_LIMIT)
        .map(|(_, neighbour)| neighbour)
        .collect()
}

/// Every vector under `model` a fact of `job` can be compared with: its
/// agent's memories or its project's, and those of `workspace`.
fn eligible_vectors(
    conn: &Connection,
    job: &Job,
    workspace: Option<&str>,
    model: &str,
    reader: &Reader,
) -> Vec<(i64, Vec<f32>)> {
    let mut stored: Vec<(i64, Vec<f32>)> = if let Some(agent) = job.own_agent() {
        owner_vectors(conn, "agent", agent, model, reader)
    } else {
        crate::search::sources::memory_vectors(conn, &job.project, model, reader)
            .into_iter()
            .collect()
    };
    if let Some(workspace) = workspace {
        stored.extend(owner_vectors(conn, "workspace", workspace, model, reader));
    }
    stored
}

/// How close each memory of `stored` is to `query`, closest first.
fn by_meaning(query: &[f32], stored: &[(i64, Vec<f32>)]) -> Vec<(i64, f64)> {
    let mut scored: Vec<(i64, f64)> = stored
        .iter()
        .filter(|(_, stored)| stored.len() == query.len())
        .map(|(id, stored)| (*id, crate::embedding::similarity(query, stored)))
        .collect();
    scored.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
    scored
}

/// A fact's neighbouring memories by words and by `meaning`, the memories
/// closest to it as [`by_meaning`] lists them, empty without an embedding
/// (`retrieveTurnTwoNeighbours`). The flag is true when meaning
/// played no part. With `workspace`, the workspace's memories are
/// candidates too, and the candidate list grows by one share so the
/// project's own candidates keep the room they have without it.
fn neighbours(
    conn: &Connection,
    lexical_source: &Connection,
    job: &Job,
    workspace: Option<&str>,
    fact: &str,
    meaning: &[(i64, f64)],
    reader: &Reader,
) -> rusqlite::Result<(Vec<Neighbour>, bool)> {
    let project = &job.project;
    let agent = job.own_agent();
    let mut lexical = if let Some(agent) = agent {
        owner_words(
            lexical_source,
            "agent",
            agent,
            fact,
            NEIGHBOUR_SHORTLIST_CAP,
            reader,
        )
    } else {
        crate::search::sources::memory_words(
            lexical_source,
            project,
            fact,
            NEIGHBOUR_SHORTLIST_CAP,
            reader,
        )
    };
    if let Some(workspace) = workspace {
        lexical.extend(owner_words(
            lexical_source,
            "workspace",
            workspace,
            fact,
            NEIGHBOUR_SHORTLIST_CAP,
            reader,
        ));
    }
    let cap = NEIGHBOUR_SHORTLIST_CAP * if workspace.is_some() { 3 } else { 2 };
    let mut ordered: Vec<i64> = Vec::new();
    for id in lexical {
        if ordered.len() < cap && !ordered.contains(&id) {
            ordered.push(id);
        }
    }
    for (id, _) in meaning {
        if ordered.len() >= cap {
            break;
        }
        if !ordered.contains(id)
            && neighbour_of(conn, project, workspace, agent, *id, reader)?.is_some()
        {
            ordered.push(*id);
        }
    }
    let mut candidates = Vec::new();
    for id in ordered {
        candidates.extend(neighbour_of(conn, project, workspace, agent, id, reader)?);
    }
    let scores = meaning.iter().copied().collect();
    Ok((
        rank_neighbours(fact, candidates, &scores),
        meaning.is_empty(),
    ))
}

/// How many second-turn sends carried an item: its attempts. Every stage of
/// the project is read, whichever session or publication it belonged to, so
/// one request that can't be read must not fail the count for all of them:
/// a request that isn't well-formed JSON text (other text, or a BLOB, which
/// SQLite would try to read as its binary JSON) counts as carrying no item,
/// and its row is left as it is. ck-mc stores every request as JSON text.
const ITEM_SENDS: &str = "(SELECT COUNT(*) FROM memory_stage_attempts s,
        json_each(CASE WHEN typeof(s.request_json) = 'text' AND json_valid(s.request_json)
                       THEN s.request_json ELSE '{}' END, '$.items') j
    WHERE s.project_path = i.project_path AND s.stage = 'turn_two' AND j.value = i.enqueue_sequence)";

/// Agent memories due for scoring: pending, with a stored excerpt, at or
/// below the stage's watermark, sent fewer than three times, and still owned
/// by the item's project at the project level. The owner predicate keeps a
/// stranded item from starting a scoring-only turn with nothing to send.
fn due_items(
    conn: &Connection,
    project: &str,
    watermark: i64,
    reader: &Reader,
) -> rusqlite::Result<Vec<i64>> {
    let origin = chat_origin::for_scoring_item();
    conn.prepare_cached(&format!(
        "SELECT i.enqueue_sequence FROM memory_classification_items i
         JOIN memories m ON m.id = i.memory_id
            AND m.level = 'project' AND m.owner_id = i.project_path
         WHERE i.project_path = ?1 AND i.state = 'pending' AND i.excerpt IS NOT NULL
             AND i.enqueue_sequence <= ?2 AND {ITEM_SENDS} < ?3
             AND NOT {closed}
            AND mc_memory_visible(m.category, m.sensitive, ?4){origin}
          ORDER BY i.enqueue_sequence",
        closed = closed_material::source_closed("i.source_session_id"),
    ))?
    .query_map(
        params![project, watermark, MAX_STAGE2_ATTEMPTS, reader.sql_arg()],
        |row| row.get(0),
    )?
    .collect()
}

fn prompt_items(
    conn: &Connection,
    items: &[i64],
    reader: &Reader,
) -> rusqlite::Result<Vec<PromptItem>> {
    let mut found = Vec::new();
    for item in items {
        let row = conn
            .query_row(
                "SELECT i.enqueue_sequence, i.memory_id, m.content, i.excerpt
                 FROM memory_classification_items i JOIN memories m ON m.id = i.memory_id
                 WHERE i.enqueue_sequence = ?1 AND i.state = 'pending' AND i.excerpt IS NOT NULL
                   AND m.level = 'project' AND m.owner_id = i.project_path
                   AND mc_memory_visible(m.category, m.sensitive, ?2)",
                params![item, reader.sql_arg()],
                |row| {
                    Ok(PromptItem {
                        item: row.get(0)?,
                        memory_id: row.get(1)?,
                        content: row.get(2)?,
                        excerpt: row.get(3)?,
                    })
                },
            )
            .optional()?;
        found.extend(row);
    }
    Ok(found)
}

/// Record a reply's scores for the items its send carried. A score lands
/// only on an item still pending whose memory is still a project-level memory
/// of the item's project; an owner change after the send leaves both rows
/// untouched. A recorded score copies the importance onto the memory (keeping
/// a safety-critical memory at 80 or more) and keeps the class as a proposal
/// on the item.
pub fn record_scores(conn: &Connection, sent: &[i64], scores: &[Score]) -> rusqlite::Result<usize> {
    let safety: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('memories') WHERE name = 'safety_critical')",
        [],
        |row| row.get(0),
    )?;
    let now = crate::memory_writes::now_ms();
    let mut recorded = 0;
    for score in scores {
        if !sent.contains(&score.item) {
            continue;
        }
        let won = conn.execute(
            "UPDATE memory_classification_items SET state = 'scored', importance = ?1, proposed_class = ?2, scored_at = ?3
             WHERE enqueue_sequence = ?4 AND state = 'pending'
                AND EXISTS(SELECT 1 FROM memories m
                            WHERE m.id = memory_classification_items.memory_id
                              AND m.level = 'project'
                              AND m.owner_id = memory_classification_items.project_path)",
            params![score.importance, score.proposed_class, now, score.item],
        )?;
        if won != 1 {
            continue;
        }
        let importance = if safety {
            format!(
                "CASE WHEN safety_critical = 1 THEN MAX({}, ?1) ELSE ?1 END",
                crate::memory_writes::SAFETY_CRITICAL_MIN_IMPORTANCE
            )
        } else {
            "?1".to_owned()
        };
        conn.execute(
            &format!(
                "UPDATE memories SET importance = {importance}, classified_at = ?2
                 WHERE id = (SELECT memory_id FROM memory_classification_items WHERE enqueue_sequence = ?3)
                   AND level = 'project'
                   AND owner_id = (SELECT project_path FROM memory_classification_items WHERE enqueue_sequence = ?3)
                   AND status != 'archived'"
            ),
            params![score.importance, now, score.item],
        )?;
        recorded += 1;
    }
    Ok(recorded)
}

/// A stage row as recovery and resolution read it.
#[derive(Clone, Debug)]
pub struct StageRow {
    project: String,
    session: String,
    harness: String,
    carrier: String,
    child: Option<String>,
    started_at: i64,
    pub request: Value,
    pub reply: Option<Value>,
    pub state: String,
}

pub fn stage_row(conn: &Connection, key: &str) -> rusqlite::Result<Option<StageRow>> {
    conn.query_row(
        "SELECT project_path, session_id, harness, carrier, child_session_id, started_at, request_json, reply_json, state
         FROM memory_stage_attempts WHERE stage_key = ?1",
        params![key],
        |row| {
            Ok(StageRow {
                project: row.get(0)?,
                session: row.get(1)?,
                harness: row.get(2)?,
                carrier: row.get(3)?,
                child: row.get(4)?,
                started_at: row.get(5)?,
                request: serde_json::from_str(&row.get::<_, String>(6)?).unwrap_or(Value::Null),
                reply: row
                    .get::<_, Option<String>>(7)?
                    .and_then(|json| serde_json::from_str(&json).ok()),
                state: row.get(8)?,
            })
        },
    )
    .optional()
}

/// The facts a send carried, with the attempts each had then.
fn sent_attempts(request: &Value) -> BTreeMap<i64, i64> {
    request["factAttempts"]
        .as_object()
        .map(|map| {
            map.iter()
                .filter_map(|(id, attempts)| Some((id.parse().ok()?, attempts.as_i64()?)))
                .collect()
        })
        .unwrap_or_default()
}

fn sent_items(request: &Value) -> Vec<i64> {
    request["items"]
        .as_array()
        .map(|items| items.iter().filter_map(Value::as_i64).collect())
        .unwrap_or_default()
}

fn reserved_facts(db: &ContextDb, stage: &str) -> Result<Vec<FactRow>, String> {
    db.with_connection(|conn| reserved_facts_in(conn, stage))
        .map_err(|error| error.to_string())
}

fn reserved_facts_in(conn: &Connection, stage: &str) -> rusqlite::Result<Vec<FactRow>> {
    conn.prepare_cached(&format!(
        "SELECT {FACT_COLUMNS} FROM memory_pending_facts f
         WHERE f.state = 'in_flight' AND f.reserved_stage_key = ?1 ORDER BY f.id"
    ))?
    .query_map(params![stage], fact_row)?
    .collect()
}

/// Charge every fact `stage` still reserves one attempt and move the stage
/// to `state`, in one transaction (`consumeStageAttempts`). False when the
/// stage was no longer open.
fn charge_stage(db: &ContextDb, stage: &str, reason: &str, state: &str) -> rusqlite::Result<bool> {
    write(db, |tx, _| charge_stage_in(tx, stage, reason, state))
}

fn charge_stage_in(
    tx: &Transaction<'_>,
    stage: &str,
    reason: &str,
    state: &str,
) -> rusqlite::Result<bool> {
    Ok(close_stage(tx, stage, reason, state, |_, _| Ok(true))?.is_some())
}

/// What became of the facts a stage let go.
#[derive(Default)]
struct Released {
    /// Back in the backlog, with or without an attempt spent.
    retryable: usize,
    /// Out of attempts.
    capped: usize,
}

impl Released {
    fn count(&mut self, receipt: &applier::Receipt) {
        if receipt.state == "retryable" {
            self.retryable += 1;
        } else if receipt.state == "decided_pending" {
            self.capped += 1;
        }
    }
}

/// Close an open stage as `state` and let go of every fact it still holds.
/// `costs` says, by project and fact, whether that spends an attempt.
/// `None` when the stage was no longer open.
fn close_stage(
    tx: &Transaction<'_>,
    stage: &str,
    reason: &str,
    state: &str,
    costs: impl Fn(&str, i64) -> rusqlite::Result<bool>,
) -> rusqlite::Result<Option<Released>> {
    let open: Option<i64> = tx
        .query_row(
            "SELECT 1 FROM memory_stage_attempts WHERE stage_key = ?1 AND state IN ('reserved', 'sending', 'replied')",
            params![stage],
            |row| row.get(0),
        )
        .optional()?;
    if open.is_none() {
        return Ok(None);
    }
    let facts: Vec<(i64, String)> = tx
        .prepare_cached(
            "SELECT id, project_path FROM memory_pending_facts WHERE state = 'in_flight' AND reserved_stage_key = ?1",
        )?
        .query_map(params![stage], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<Result<_, _>>()?;
    let mut released = Released::default();
    for (fact, project) in facts {
        if !costs(&project, fact)? {
            tx.execute(
                "UPDATE memory_pending_facts SET state = 'retryable', reason = ?2, reserved_stage_key = NULL
                 WHERE id = ?1",
                params![fact, reason],
            )?;
            released.retryable += 1;
            continue;
        }
        released.count(&applier::charge(
            tx,
            &json!([stage, fact, reason]).to_string(),
            &project,
            fact,
            reason,
        )?);
    }
    // A failed attempt keeps its texts for a while: they explain the failure.
    // A send already older than that was passed by the background clean-up, so
    // its texts go now.
    tx.execute(
        &format!(
            "UPDATE memory_stage_attempts SET state = ?2, {}
              WHERE stage_key = ?1 AND state IN ('reserved', 'sending', 'replied')",
            stored_text::clear_stage(&format!(
                "started_at < ?3 OR {}",
                payer_rest("memory_stage_attempts")
            ))
        ),
        params![
            stage,
            state,
            crate::memory_writes::now_ms() - stored_text::KEEP_FAILED_MS
        ],
    )?;
    // A retired session's material it held is gone: its copies go too.
    closed_material::after_close(tx, stage)?;
    Ok(Some(released))
}

/// The checks a reply goes through before it is consumed, and the revoke
/// it leads to, for the retire's tests: a stage that lost a retired
/// session's fact is revoked uncharged.
#[cfg(any(test, feature = "test-support"))]
pub fn consume_check_for_tests(conn: &mut Connection, stage: &str) -> rusqlite::Result<bool> {
    let request: Value = conn
        .query_row(
            "SELECT request_json FROM memory_stage_attempts WHERE stage_key = ?1",
            params![stage],
            |row| row.get::<_, String>(0),
        )
        .map(|text| serde_json::from_str(&text).unwrap_or(Value::Null))?;
    if reservations_intact(conn, stage, &request)? {
        return Ok(false);
    }
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let result = revoke_in(&tx, stage, None)?;
    tx.commit()?;
    Ok(result)
}

/// Revoke an open stage: its facts go back to `retryable` without spending
/// an attempt. With `items_unsent`, the classification items the stage
/// carried spend no send either: their sequences move from the request's
/// `items` to `itemsHeldForAccount`. An item's sends are counted from
/// `items` of every second-turn row in any state, by ck-mc ([`ITEM_SENDS`])
/// and by the plugin hosts alike, so neither side counts them. The other
/// revocations come after the stage's reply, when the model has scored or
/// passed over the items, and their sends still count.
fn revoke_in(tx: &Transaction<'_>, stage: &str, unsent: Option<&str>) -> rusqlite::Result<bool> {
    if let Some(unsent) = unsent {
        tx.execute(
            "UPDATE memory_stage_attempts
             SET request_json = json_set(json_remove(request_json, '$.items'),
                                          ?2, json(json_extract(request_json, '$.items')))
             WHERE stage_key = ?1 AND state IN ('reserved', 'sending')
               AND json_type(request_json, '$.items') = 'array'",
            params![stage, unsent],
        )?;
    }
    let changed = tx.execute(
        &format!(
            "UPDATE memory_stage_attempts SET state = 'revoked', {}
              WHERE stage_key = ?1 AND state IN ('reserved', 'sending', 'replied')",
            stored_text::clear_stage("1")
        ),
        params![stage],
    )?;
    if changed == 0 {
        return Ok(false);
    }
    tx.execute(
        "UPDATE memory_pending_facts SET state = 'retryable', reason = 'turn_two_revoked', reserved_stage_key = NULL
         WHERE reserved_stage_key = ?1 AND state = 'in_flight'",
        params![stage],
    )?;
    // A retired session's material it held is gone: its copies go too.
    closed_material::after_close(tx, stage)?;
    Ok(true)
}

/// The memory pack a stage was built under, by name: what its request
/// records ([`PACK_NAME`]). A stage that records none was built before
/// stages recorded it, when the bundled coding pack was the only pack, and
/// counts as built by it. `None` when the recorded name isn't one.
fn stage_pack(request: &Value) -> Option<&str> {
    match request.get(PACK_NAME) {
        None => crate::memory_categories::Categories::bundled().pack(),
        Some(pack) => pack.as_str(),
    }
}

/// Every fact the send carried is still held by it, or resolved under its
/// own receipt.
fn reservations_intact(conn: &Connection, stage: &str, request: &Value) -> rusqlite::Result<bool> {
    for fact in sent_attempts(request).keys() {
        let row: Option<(String, Option<String>)> = conn
            .query_row(
                "SELECT state, reserved_stage_key FROM memory_pending_facts WHERE id = ?1",
                params![fact],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let Some((state, reserved)) = row else {
            return Ok(false);
        };
        if state == "in_flight" && reserved.as_deref() == Some(stage) {
            continue;
        }
        let own: Option<i64> = conn
            .query_row(
                "SELECT 1 FROM memory_decision_receipts WHERE fact_id = ?1
                   AND CASE WHEN json_valid(decision_key) THEN json_extract(decision_key, '$[5]') END = ?2",
                params![fact, stage],
                |row| row.get(0),
            )
            .optional()?;
        if own.is_none() {
            return Ok(false);
        }
    }
    Ok(true)
}

fn still_reserved(conn: &Connection, stage: &str) -> rusqlite::Result<i64> {
    conn.query_row(
        "SELECT COUNT(*) FROM memory_pending_facts WHERE state = 'in_flight' AND reserved_stage_key = ?1",
        params![stage],
        |row| row.get(0),
    )
}

/// The decision key: the project, the fact, its attempts at send, the
/// decision's position in the reply, the targets with the revisions it
/// read, and the stage, so the same reply never applies twice.
fn decision_key(
    project: &str,
    fact: i64,
    attempts: i64,
    decision: Option<&Decision>,
    stage: &str,
) -> String {
    let mut targets: Vec<(i64, Option<i64>)> = match decision {
        Some(Decision {
            sources: Some(sources),
            ..
        }) => sources
            .iter()
            .map(|(id, revision)| (*id, Some(*revision)))
            .collect(),
        Some(decision) => decision
            .target_id
            .map(|target| vec![(target, decision.revision)])
            .unwrap_or_default(),
        None => Vec::new(),
    };
    targets.sort_by_key(|target| target.0);
    json!([
        project,
        fact,
        attempts,
        decision.map_or(-1, |decision| decision.ordinal as i64),
        targets
            .iter()
            .map(|(id, revision)| json!([id, revision]))
            .collect::<Vec<_>>(),
        stage
    ])
    .to_string()
}

/// What resolving a stage needs besides the store.
pub struct Resolver<'a, C> {
    client: &'a C,
    db: &'a ContextDb,
    carrier: Carrier,
    memory_enabled: bool,
    auto_promote: bool,
    authority: Option<crate::memory_levels::Authority>,
    expected_pack: Expected,
    /// The git line of the summarized session's folder, read when the reply
    /// came in: the memories the reply writes record it.
    line: Option<crate::memory_line::Line>,
}

/// Why resolving a stage stopped before every fact was resolved.
pub enum Stopped {
    Session,
    /// A check's outcome could not be known: the stage keeps the rest of its
    /// facts reserved for recovery.
    Unknown {
        by_stop: bool,
    },
    /// The runner holds summarizer sends back until an account has room. The
    /// caller revokes the stage, which returns its unresolved facts to
    /// `retryable` without spending an attempt.
    AccountWait(AccountWait),
}

enum RevisionPreparation {
    AlreadyResolved,
    Pending,
    Refused {
        revision: Revision,
        reason: &'static str,
        retryable: bool,
    },
    Ready {
        revision: Revision,
        plan: gates::Plan,
    },
}

impl<C: RunnerClient> Resolver<'_, C> {
    fn read<T>(&self, read: impl FnOnce(&Connection) -> rusqlite::Result<T>) -> Result<T, String> {
        self.db
            .with_connection(|conn| read(conn))
            .map_err(|error| error.to_string())
    }

    fn write_reply<T, E: From<rusqlite::Error>>(
        &self,
        stage: &str,
        apply: impl FnOnce(&Transaction<'_>, Option<&Current>) -> Result<T, E>,
    ) -> Result<Option<T>, E> {
        // A pack update can also land while a decision is waiting on a check.
        // Fence the decision write itself, not just receipt of the main reply.
        let (result, released) = write(self.db, |tx, current| -> Result<_, E> {
            if self.carrier.input_deleted(tx)? {
                revoke_in(tx, stage, None)?;
                return Ok((None, None));
            }
            let stamp: Option<(Option<String>, Option<i64>)> = tx
                .query_row(
                    "SELECT json_extract(request_json, '$.memoryReaderDigest'),
                        json_extract(request_json, '$.visibilityGeneration')
                 FROM memory_stage_attempts WHERE stage_key = ?1 AND state = 'replied'",
                    [stage],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            let Some((reader, generation)) = stamp else {
                return Ok((None, None));
            };
            let refusal = generation.map_or_else(
                || current.and_then(|pack| pack.refusal(&self.expected_pack)),
                |generation| {
                    stamp_refusal(
                        current,
                        &self.expected_pack,
                        reader.as_deref(),
                        generation as u64,
                    )
                },
            );
            if let Some(reason) = refusal {
                let released = release_changed_pack(tx, stage)?;
                return Ok((None, released.map(|facts| (reason, facts))));
            }
            Ok((Some(apply(tx, current)?), None))
        })?;
        if let Some((reason, facts)) = released {
            log_pack_release(&self.carrier, reason, facts);
        }
        Ok(result)
    }

    /// Hold the current authority only across the database decision. The
    /// runner's send and any narrow checks can outlive a project pack.
    fn admit_fact(
        &self,
        reservation: &Reservation,
        apply: impl FnOnce(
            &Transaction<'_>,
            Option<&crate::memory_levels::Authority>,
            &Reader,
        ) -> Result<applier::Receipt, applier::Error>,
    ) -> Result<Option<applier::Receipt>, String> {
        self.write_reply(&reservation.stage_key, |tx, current| {
            let fallback = Reader::default();
            apply(
                tx,
                current.map_or(self.authority.as_ref(), |pack| pack.authority.as_ref()),
                current.map_or(&fallback, |pack| &pack.reader),
            )
        })
        .map_err(|error| error.to_string())
    }

    fn reservation(&self, fact: &FactRow, stage: &str, attempts: i64) -> Reservation {
        Reservation {
            stage_key: stage.to_owned(),
            fact_id: fact.id,
            project: fact.project.clone(),
            attempts,
        }
    }

    fn pending(
        &self,
        fact: &FactRow,
        reservation: &Reservation,
        key: &str,
        reason: &str,
        memory: Option<i64>,
        mapping: Option<Value>,
    ) -> Result<(), String> {
        self.write_reply(&reservation.stage_key, |tx, _| {
            applier::resolve(
                tx,
                key,
                &fact.project,
                fact.id,
                Some(reservation),
                "turn_two",
                Resolution::Pending,
                reason,
                memory,
                mapping,
            )
        })
        .map(|_| ())
        .map_err(|error| error.to_string())
    }

    /// Write down in the stage which facts are in work now, or that none is
    /// ([`IN_WORK`]), before the work that could end the process.
    fn note_work(&self, stage: &str, facts: Option<&[i64]>) -> Result<(), String> {
        self.db
            .with_connection(|conn| match facts {
                Some(facts) => conn.execute(
                    "UPDATE memory_stage_attempts SET request_json = json_set(request_json, ?2, json(?3))
                     WHERE stage_key = ?1 AND state = 'replied'",
                    params![stage, IN_WORK, json!(facts).to_string()],
                ),
                None => conn.execute(
                    "UPDATE memory_stage_attempts SET request_json = json_remove(request_json, ?2)
                     WHERE stage_key = ?1 AND json_type(request_json, ?2) IS NOT NULL",
                    params![stage, IN_WORK],
                ),
            })
            .map(|_| ())
            .map_err(|error| error.to_string())
    }

    /// Resolve every fact of a replied stage in reply order. `Err` when stopped, a check's
    /// outcome is unknown, or a check met an account wait.
    async fn stage(&self, stage: &str) -> Result<Result<(), Stopped>, String> {
        let done = self.resolve_reply(stage).await;
        // However the work ended, it didn't end the process. The result
        // stands if this write fails: at worst the next start charges a fact.
        let _ = self.note_work(stage, None);
        done
    }

    async fn resolve_reply(&self, stage: &str) -> Result<Result<(), Stopped>, String> {
        let row = self.read(|conn| stage_row(conn, stage))?;
        let Some(row) = row.filter(|row| row.reply.is_some()) else {
            return Ok(Ok(()));
        };
        let reply = row.reply.clone().unwrap_or_default();
        let replied: bool = self.read(|conn| {
            conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM memory_stage_attempts WHERE stage_key = ?1 AND state = 'replied')",
                params![stage],
                |row| row.get(0),
            )
        })?;
        if !replied {
            return Ok(Ok(()));
        }
        let intact = self.read(|conn| reservations_intact(conn, stage, &row.request))?;
        if !intact {
            self.write_reply(stage, |tx, _| revoke_in(tx, stage, None))
                .map_err(|error| error.to_string())?;
            return Ok(Ok(()));
        }
        let sent = sent_attempts(&row.request);
        let items = sent_items(&row.request);
        // The workspace whose rule and memories the request showed, if any.
        let workspace = row.request["workspace"].as_str();
        let facts = self.read(|conn| reserved_facts_in(conn, stage))?;
        let held: Vec<i64> = facts.iter().map(|fact| fact.id).collect();
        self.note_work(stage, Some(&held))?;
        let parsed = envelope::parse_for_model(
            reply["text"].as_str().unwrap_or(""),
            reply["lengthCapped"].as_bool().unwrap_or(false),
            false,
            Some(&self.carrier.model.model),
        );
        let envelope = match parsed {
            Ok(envelope) => envelope,
            Err(refusal) => {
                let reason = format!("envelope_{}", refusal.as_str());
                self.write_reply(stage, |tx, _| {
                    charge_stage_in(tx, stage, &reason, "envelope_failed")
                })
                .map_err(|error| error.to_string())?;
                return Ok(Ok(()));
            }
        };
        let extra: Vec<i64> = envelope
            .decisions
            .keys()
            .filter(|id| !sent.contains_key(id))
            .copied()
            .collect();
        if !extra.is_empty() {
            tracing::info!(target: "mc_module::summary::two_pass::turn_two", extra_ids = ?extra, "ck-mc: turn two: ignored extra fact ids");
        }
        let mut stopped = None;
        for fact in &facts {
            if stop_session::stopping() {
                return Ok(Err(Stopped::Session));
            }
            self.note_work(stage, Some(&[fact.id]))?;
            let attempts = sent.get(&fact.id).copied().unwrap_or(fact.attempts);
            let reservation = self.reservation(fact, stage, attempts);
            match self
                .fact(
                    fact,
                    envelope.decisions.get(&fact.id),
                    &reservation,
                    stage,
                    workspace,
                )
                .await?
            {
                Ok(()) => {}
                Err(Stopped::AccountWait(wait)) => {
                    // This refusal is for a separate check, not the prompt
                    // that returned these scores. Save those before the
                    // caller revokes the stage.
                    stopped = Some(Stopped::AccountWait(wait));
                    break;
                }
                Err(stopped @ (Stopped::Unknown { .. } | Stopped::Session)) => {
                    return Ok(Err(stopped))
                }
            }
        }
        self.finish(stage, &row, &items, &envelope.scores)?;
        Ok(stopped.map_or(Ok(()), Err))
    }

    fn finish(
        &self,
        stage: &str,
        row: &StageRow,
        items: &[i64],
        scores: &[Score],
    ) -> Result<(), String> {
        self.write_reply(stage, |tx, _| -> rusqlite::Result<()> {
            if !reservations_intact(tx, stage, &row.request)? {
                revoke_in(tx, stage, None)?;
                return Ok(());
            }
            if !scores.is_empty() {
                record_scores(tx, items, scores)?;
            }
            if still_reserved(tx, stage)? == 0 {
                tx.execute(
                    &format!(
                        "UPDATE memory_stage_attempts SET state = 'resolved', {}
                              WHERE stage_key = ?1 AND state = 'replied'",
                        stored_text::clear_stage("1")
                    ),
                    params![stage],
                )?;
                // A retired session's material it held is gone: its
                // copies go too.
                closed_material::after_close(tx, stage)?;
            }
            Ok(())
        })
        .map(|_| ())
        .map_err(|error| error.to_string())
    }

    /// Resolve one fact from its decision (`resolveFact`). `workspace` is
    /// the workspace the request showed, if any.
    async fn fact(
        &self,
        fact: &FactRow,
        entry: Option<&Entry>,
        reservation: &Reservation,
        stage: &str,
        workspace: Option<&str>,
    ) -> Result<Result<(), Stopped>, String> {
        let attempts = reservation.attempts;
        let decision = match entry {
            Some(Entry::Decision(decision)) => decision.as_ref(),
            other => {
                let key = decision_key(&fact.project, fact.id, attempts, None, stage);
                let reason = if other.is_none() {
                    "missing_decision"
                } else {
                    "malformed_decision"
                };
                return self
                    .pending(fact, reservation, &key, reason, None, None)
                    .map(Ok);
            }
        };
        let key = decision_key(&fact.project, fact.id, attempts, Some(decision), stage);
        match decision.action.as_str() {
            "abstain" => self
                .pending(fact, reservation, &key, "abstain", None, None)
                .map(Ok),
            "retire" | "promote_rule" => {
                tracing::info!(target: "mc_module::summary::two_pass::turn_two",
                    action = %decision.action,
                    fact_id = %fact.id,
                    "ck-mc: turn two: dropped an action for a fact"
                );
                let reason = format!("{}_dropped", decision.action);
                self.pending(fact, reservation, &key, &reason, None, None)
                    .map(Ok)
            }
            "new" | "conflict" => {
                let conflict = decision.action == "conflict";
                if conflict && !self.auto_promote {
                    let target = self.live_target(&fact.project, None, decision.target_id)?;
                    return match target {
                        None => {
                            self.pending(fact, reservation, &key, "conflict_target", None, None)
                        }
                        Some(target) => self.pending(
                            fact,
                            reservation,
                            &key,
                            "auto_promote_disabled",
                            Some(target.id),
                            Some(json!({"conflictWith": target.id})),
                        ),
                    }
                    .map(Ok);
                }
                let session = self.read(|conn| publication_session(conn, &fact.publication))?;
                let content = if conflict {
                    fact.content.clone()
                } else {
                    envelope::apply_decided_prefix(&fact.content, decision.decided)
                };
                let receipt = self.admit_fact(reservation, |conn, authority, reader| {
                    let owner = self.new_owner(fact, decision, workspace, authority);
                    applier::admit_as(
                        conn,
                        &Admission {
                            key: &key,
                            operation: &decision.action,
                            project: &fact.project,
                            category: &fact.category,
                            content: &content,
                            source_session: &session,
                            memory_enabled: self.memory_enabled,
                            auto_promote: self.auto_promote,
                            conflict_target: decision.target_id.filter(|_| conflict),
                            fact_id: fact.id,
                            reservation: Some(reservation),
                            authority,
                            owner: owner.as_ref(),
                            expires: decision.expires.as_deref().filter(|_| !conflict),
                            line: self.line.as_ref(),
                        },
                        Some(reader),
                    )
                })?;
                if receipt
                    .is_some_and(|receipt| receipt.state == "applied" && receipt.inserted.is_some())
                {
                    if let Some(telemetry) = &self.carrier.telemetry {
                        telemetry.promoted(&fact.publication);
                    }
                }
                Ok(Ok(()))
            }
            "covered" => self
                .covered(fact, reservation, &key, decision, workspace)
                .map(Ok),
            "edit" | "replaces" | "merge" => {
                self.revision(fact, reservation, &key, decision, workspace)
                    .await
            }
            _ => self
                .pending(fact, reservation, &key, "malformed_decision", None, None)
                .map(Ok),
        }
    }

    /// Where a `new` decision's memory is filed: the project's workspace when
    /// the decision asks for it and the request carried the workspace rule,
    /// else the project (`None`). A decision that asked for the workspace
    /// and doesn't get it is noted in the log.
    fn new_owner(
        &self,
        fact: &FactRow,
        decision: &Decision,
        workspace: Option<&str>,
        authority: Option<&crate::memory_levels::Authority>,
    ) -> Option<crate::memory_levels::Owner> {
        if decision.action != "new" || decision.level.as_deref() != Some("workspace") {
            return None;
        }
        let refused = |why: &str| {
            if self
                .authority
                .as_ref()
                .and_then(|authority| authority.staged_agent(&fact.project))
                .is_some()
            {
                tracing::info!(target: "mc_module::summary::two_pass::turn_two", fact_id = %fact.id, reason = %why, "ck-mc: turn two: a fact asked to be stored for the workspace, but it is stored for its Fonso");
            } else {
                tracing::info!(target: "mc_module::summary::two_pass::turn_two",
                    fact_id = %fact.id,
                    reason = %why,
                    "ck-mc: turn two: a fact asked to be stored for the workspace, but it is stored for its project"
                );
            }
            None
        };
        let Some(workspace) = workspace else {
            return refused("its request carried no workspace rule");
        };
        let Some(authority) = authority else {
            return refused("the session has no memory context");
        };
        if authority.workspace_id.as_deref() != Some(workspace) {
            return refused("the project is no longer in the workspace the request named");
        }
        // The same conditions the agent's memory tool (`ctx_memory`) sets
        // for a workspace write: only a context that names the project can
        // vouch for its workspace, and the profile must allow the category
        // at the workspace level.
        if authority.project_id.is_none() && authority.staged_agent(&fact.project).is_none() {
            return refused("the session's memory context names no project");
        }
        // The level is decided with the id the new row will be filed under
        // (the session's categories, [`crate::memory_levels::new_row_id`]),
        // not the stored lookup, which serves rows that already exist.
        let allowed = crate::memory_levels::new_row_id(&fact.category, Some(authority))
            .is_some_and(|category_id| authority.allows(category_id, "workspace"));
        if !allowed {
            return refused(&format!(
                "the memory profile does not allow {} memories at the workspace level",
                fact.category
            ));
        }
        Some(crate::memory_levels::Owner {
            kind: "workspace".into(),
            id: workspace.to_owned(),
        })
    }

    /// A live memory of the project, with its revision, or of its
    /// `workspace` when one is given.
    fn live_target(
        &self,
        project: &str,
        workspace: Option<&str>,
        id: Option<i64>,
    ) -> Result<Option<Neighbour>, String> {
        let Some(id) = id else {
            return Ok(None);
        };
        self.read(|conn| {
            neighbour_of(
                conn,
                project,
                workspace,
                self.authority
                    .as_ref()
                    .and_then(|authority| authority.staged_agent(project)),
                id,
                &memory_reader(&self.expected_pack),
            )
        })
    }

    /// `covered`: an existing memory already states the fact. Only evidence
    /// a person wrote can show that; a fact with no stored lines, or one
    /// whose excerpt is just a clause of the memory, could be the model
    /// repeating memory back, so it stays pending (`resolveCovered`).
    fn covered(
        &self,
        fact: &FactRow,
        reservation: &Reservation,
        key: &str,
        decision: &Decision,
        workspace: Option<&str>,
    ) -> Result<(), String> {
        let Some(neighbour) = self.live_target(&fact.project, workspace, decision.target_id)?
        else {
            return self.pending(fact, reservation, key, "covered_target", None, None);
        };
        let (target, revision, content) = (neighbour.id, neighbour.revision, neighbour.content);
        if Some(revision) != decision.revision {
            return self.resolve_fact(reservation, |tx| {
                applier::resolve(
                    tx,
                    key,
                    &fact.project,
                    fact.id,
                    Some(reservation),
                    "turn_two",
                    Resolution::Retryable,
                    "cas_loss",
                    None,
                    None,
                )
            });
        }
        let clauses = split_memory_clauses(&content);
        let ordinals = decision.clauses.clone().unwrap_or_default();
        let distinct: BTreeSet<i64> = ordinals.iter().copied().collect();
        if distinct.len() != ordinals.len()
            || ordinals
                .iter()
                .any(|ordinal| *ordinal < 1 || *ordinal > clauses.len() as i64)
        {
            return self.pending(fact, reservation, key, "covered_mapping", None, None);
        }
        let blocks = self.read(|conn| fact_blocks(conn, fact.id))?;
        if !fact.anchor_known || blocks.is_empty() {
            return self.pending(fact, reservation, key, "unknown_lineage", None, None);
        }
        if !blocks.iter().any(|(_, block)| person_wrote(block)) {
            return self.pending(fact, reservation, key, "recitation", None, None);
        }
        if let Some(excerpt) = &decision.excerpt {
            let excerpt = normalize_lifecycle_text(excerpt);
            if clauses
                .iter()
                .any(|clause| normalize_lifecycle_text(&clause.text) == excerpt)
            {
                return self.pending(fact, reservation, key, "recitation", None, None);
            }
        }
        self.resolve_fact(reservation, |tx| {
            applier::resolve(
                tx,
                key,
                &fact.project,
                fact.id,
                Some(reservation),
                "covered",
                Resolution::Covered,
                "covered",
                Some(target),
                Some(json!({"memoryId": target, "revision": revision, "clauses": ordinals})),
            )
        })
    }

    fn resolve_fact(
        &self,
        reservation: &Reservation,
        apply: impl FnOnce(&Transaction<'_>) -> Result<applier::Receipt, applier::Error>,
    ) -> Result<(), String> {
        self.write_reply(&reservation.stage_key, |tx, _| apply(tx))
            .map(|_| ())
            .map_err(|error| error.to_string())
    }

    /// Read a proposed revision's receipt, operands and evidence and run its
    /// gates without resolving it or contacting a model.
    fn prepare_revision(
        &self,
        fact: &FactRow,
        key: &str,
        decision: &Decision,
        workspace: Option<&str>,
    ) -> Result<RevisionPreparation, String> {
        let expected: Vec<(i64, i64)> = if decision.action == "merge" {
            decision.sources.clone().unwrap_or_default()
        } else {
            vec![(
                decision.target_id.unwrap_or(-1),
                decision.revision.unwrap_or(-1),
            )]
        };
        let changes: Vec<ChangedClause> = decision
            .removed
            .iter()
            .map(|clause| (clause, false))
            .chain(decision.replaced.iter().map(|clause| (clause, true)))
            .map(|(clause, replacement)| ChangedClause {
                memory_id: clause.memory_id,
                ordinal: clause.clause,
                block: clause.block,
                excerpt: clause.excerpt.clone(),
                replacement,
            })
            .collect();
        let added: Vec<AddedClause> = decision
            .added
            .iter()
            .map(|clause| AddedClause {
                text: clause.text.clone(),
                block: clause.block,
                excerpt: clause.excerpt.clone(),
            })
            .collect();
        // The kept clauses must be exactly the clauses the decision doesn't
        // change, read at the revisions it cites. A source that moved since
        // is left to the commit, which retries it as a compare-and-swap loss.
        let reader = memory_reader(&self.expected_pack);
        let sources = self.read(|conn| applier::sources(conn, &expected, Some(&reader)))?;
        let agent = self
            .authority
            .as_ref()
            .and_then(|authority| authority.staged_agent(&fact.project));
        let current = |id, rev| {
            sources.iter().find(|source| {
                source.id == id
                    && source.revision == rev
                    && source.status != "archived"
                    && gates::in_scope(source, &fact.project, workspace, agent)
            })
        };
        if expected
            .iter()
            .all(|(id, rev)| current(*id, *rev).is_some())
        {
            let mut expected_kept = BTreeSet::new();
            for (id, rev) in &expected {
                let source = current(*id, *rev).expect("all targets are current");
                for clause in split_memory_clauses(&source.content) {
                    if !changes.iter().any(|change| {
                        change.memory_id == *id && change.ordinal == clause.ordinal as i64
                    }) {
                        expected_kept.insert((*id, clause.ordinal as i64));
                    }
                }
            }
            let named: Vec<(i64, i64)> = decision.kept.clone();
            let distinct: BTreeSet<(i64, i64)> = named.iter().copied().collect();
            if named.len() != expected_kept.len()
                || distinct.len() != named.len()
                || named.iter().any(|entry| !expected_kept.contains(entry))
            {
                return Ok(RevisionPreparation::Pending);
            }
        }
        let revision = Revision {
            key: key.to_owned(),
            action: decision.action.clone(),
            project: fact.project.clone(),
            workspace: workspace.map(str::to_owned),
            expected: expected.clone(),
            survivor: if decision.action == "merge" {
                decision.survivor_id.unwrap_or(-1)
            } else {
                decision.target_id.unwrap_or(-1)
            },
            final_text: decision.final_text.clone().unwrap_or_default(),
            changes,
            added,
            expires: decision.expires.clone(),
        };
        let existing = self.read(|conn| applier::read_receipt(conn, key))?;
        if existing.is_some() {
            return Ok(RevisionPreparation::AlreadyResolved);
        }
        // A source of the project (or of the workspace the request showed)
        // archived or revised since the decision read it: the decision is
        // stale, not wrong, so it is retried.
        if expected.iter().any(|(id, revision)| {
            sources.iter().any(|source| {
                source.id == *id
                    && gates::in_scope(source, &fact.project, workspace, agent)
                    && (source.status == "archived" || source.revision != *revision)
            })
        }) {
            return Ok(RevisionPreparation::Refused {
                revision,
                reason: "cas_loss",
                retryable: true,
            });
        }
        let blocks: Vec<EvidenceBlock> = self
            .read(|conn| fact_blocks(conn, fact.id))?
            .into_iter()
            .map(|(_, block)| block)
            .collect();
        let context = gates::Context {
            memory_enabled: self.memory_enabled,
            auto_promote: self.auto_promote,
            anchor_known: fact.anchor_known,
            blocks: &blocks,
            sources: &sources,
            agent,
        };
        Ok(match gates::plan(&revision, &context) {
            Ok(plan) => RevisionPreparation::Ready { revision, plan },
            Err(reason) => RevisionPreparation::Refused {
                revision,
                reason,
                retryable: false,
            },
        })
    }

    /// `edit`, `replaces`, `merge`: the gates, then the narrow checks, then
    /// the commit (`resolveRevision`, `applyHistorianRevision`).
    async fn revision(
        &self,
        fact: &FactRow,
        reservation: &Reservation,
        key: &str,
        decision: &Decision,
        workspace: Option<&str>,
    ) -> Result<Result<(), Stopped>, String> {
        let failed = |revision: &Revision, reason: &str, retryable: bool| {
            self.resolve_fact(reservation, |tx| {
                applier::revision_failed(
                    tx,
                    revision,
                    fact.id,
                    Some(reservation),
                    reason,
                    retryable,
                )
            })
            .map(Ok)
        };
        let (revision, plan) = match self.prepare_revision(fact, key, decision, workspace)? {
            RevisionPreparation::AlreadyResolved => return Ok(Ok(())),
            RevisionPreparation::Pending => {
                return self
                    .pending(fact, reservation, key, "kept_mismatch", None, None)
                    .map(Ok)
            }
            RevisionPreparation::Refused {
                revision,
                reason,
                retryable,
            } => return failed(&revision, reason, retryable),
            RevisionPreparation::Ready { revision, plan } => (revision, plan),
        };
        for check in &plan.checks {
            match self.check(key, check, reservation).await? {
                Err(stopped) => return Ok(Err(stopped)),
                Ok(Err((reason, retryable))) => return failed(&revision, &reason, retryable),
                Ok(Ok(())) => {}
            }
        }
        self.admit_fact(reservation, |conn, authority, reader| {
            applier::commit_revision_as(
                conn,
                &revision,
                &plan,
                fact.id,
                Some(reservation),
                authority,
                self.line.as_ref(),
                Some(reader),
            )
        })
        .map(|_| Ok(()))
    }

    /// Run one narrow check through the attempt ledger: a stored reply
    /// answers at once; otherwise the request is recorded before it goes
    /// out, in a fresh child of its own, under its key as the send id, so an
    /// interrupted check is reattached rather than sent twice.
    /// `Ok(Err((reason, retryable)))` when it sank the revision.
    pub async fn check(
        &self,
        decision_key: &str,
        check: &Check,
        reservation: &Reservation,
    ) -> Result<Result<Result<(), (String, bool)>, Stopped>, String> {
        let model = self.carrier.model_json();
        let key = gates::check_key(decision_key, check, &model);
        let child_name = format!("{}:{CHECK_CHILD}:{}", self.carrier.owner, &key[..16]);
        let system = check.kind.system();
        let stored: Option<(Option<String>, Option<String>)> = self.read(|conn| {
            conn.query_row(
                "SELECT reply_json, json_extract(request_json, '$.payer')
                   FROM memory_check_attempts WHERE check_key = ?1",
                params![key],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
        })?;
        let reattach = stored.is_some();
        let reply: Value = match stored {
            Some((Some(json), _)) => serde_json::from_str(&json).unwrap_or(Value::Null),
            _ => {
                if stop_session::stopping() {
                    return Ok(Err(Stopped::Session));
                }
                let mut payer = self.carrier.payer.clone();
                if let Some((_, stored_payer)) = stored {
                    payer = stored_payer
                        .as_deref()
                        .map(serde_json::from_str)
                        .transpose()
                        .map_err(|error| error.to_string())?
                        .unwrap_or_default();
                } else {
                    let operand_ids = gates::expected_ids(check);
                    let mut request = json!({"kind": check.kind.name(), "prompt": gates::render_input(check), "childSession": child_name});
                    if !payer.is_unnamed() {
                        request["payer"] = json!(payer);
                    }
                    self.db
                        .with_connection(|conn| {
                            conn.execute(
                                "INSERT OR IGNORE INTO memory_check_attempts
                                    (check_key, decision_key, session_id, harness, kind, operand_ids_json, input_hash,
                                     request_profile_hash, request_json, state, started_at)
                                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 'in_flight', ?10)",
                                params![
                                    key,
                                    decision_key,
                                    self.carrier.owner,
                                    self.carrier.harness,
                                    check.kind.name(),
                                    serde_json::to_string(&operand_ids).expect("ids serialize"),
                                    lifecycle_text_hash(&check.input),
                                    lifecycle_text_hash(&json!({"model": model, "system": lifecycle_text_hash(&system)}).to_string()),
                                    request.to_string(),
                                    crate::memory_writes::now_ms(),
                                ],
                            )
                        })
                        .map_err(|error| error.to_string())?;
                }
                let child = Child {
                    payer,
                    ..self.carrier.child(&child_name)
                };
                let Ok((_, reader_digest)) = reader_for_send(&self.expected_pack) else {
                    return Ok(Err(Stopped::Session));
                };
                let generation = visibility::generation();
                let authorize =
                    dispatch_check(self.expected_pack.clone(), reader_digest, generation);
                let mut fence = run::SendFence::new(authorize);
                fence.reattach = reattach;
                // The model can take minutes. A restart meanwhile finds the
                // check under its send id and is not the fact's doing.
                self.note_work(&reservation.stage_key, None)?;
                let sent = self
                    .carrier
                    .send_guarded(
                        self.client,
                        self.db,
                        child.clone(),
                        &key,
                        gates::render_input(check).as_str(),
                        &system,
                        Some(fence),
                    )
                    .await
                    .map_err(SummaryError::split_stop);
                self.note_work(&reservation.stage_key, Some(&[reservation.fact_id]))?;
                match sent {
                    Ok(reply) => {
                        let reply = json!({
                            "verdicts": if reply.length_capped { Vec::new() } else { gates::parse_verdicts(&reply.text) },
                            "lengthCapped": reply.length_capped,
                        });
                        let recorded = self.db
                            .with_connection(|conn| {
                                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                                if self.carrier.input_deleted(&tx)? {
                                    revoke_in(&tx, &reservation.stage_key, None)?;
                                    tx.commit()?;
                                    return Ok(false);
                                }
                                tx.execute(
                                    &format!(
                                        "UPDATE memory_check_attempts
                                            SET reply_json = ?2, state = 'resolved', request_json = {}
                                          WHERE check_key = ?1",
                                        stored_text::CHECK_REQUEST
                                    ),
                                    params![key, reply.to_string()],
                                )?;
                                // A retired chat's fact it decided is gone:
                                // its copies of that chat's text go too.
                                closed_material::check_closed(&tx, &key)?;
                                tx.commit()?;
                                Ok(true)
                            })
                            .map_err(|error: rusqlite::Error| error.to_string())?;
                        self.client.child_done(&child).await;
                        if !recorded {
                            return Ok(Err(Stopped::Session));
                        }
                        reply
                    }
                    Err((
                        SummaryError::Uncertain(_) | SummaryError::OutcomeUnknown(_),
                        by_stop,
                    )) => return Ok(Err(Stopped::Unknown { by_stop })),
                    Err((error, _))
                        if matches!(
                            error,
                            SummaryError::StoppedBeforeSend | SummaryError::PackChanged
                        ) || error.input_deleted() =>
                    {
                        return Ok(Err(Stopped::Session));
                    }
                    Err((error, _)) if error.own_app_cancelled() => {
                        self.client.child_done(&child).await;
                        return Ok(Err(Stopped::Session));
                    }
                    // This check won't be reattached. The caller revokes the
                    // stage, and a later second turn decides its facts afresh.
                    // The send has already reported any model usage.
                    Err((
                        SummaryError::AccountWait(wait)
                        | SummaryError::NeverRan(wait)
                        | SummaryError::PaidThenWait { wait, .. },
                        _,
                    )) => {
                        self.db
                            .with_connection(|conn| {
                                conn.execute(
                                    "DELETE FROM memory_check_attempts WHERE check_key = ?1 AND reply_json IS NULL",
                                    params![key],
                                )
                            })
                            .map_err(|error| error.to_string())?;
                        self.client.child_done(&child).await;
                        return Ok(Err(Stopped::AccountWait(wait)));
                    }
                    Err((error, by_stop)) => {
                        if !by_stop {
                            tracing::warn!(target: "mc_module::summary::two_pass::turn_two", %error, "ck-mc: turn two: check failed to send");
                        }
                        self.db
                            .with_connection(|conn| {
                                let tx = conn.transaction()?;
                                tx.execute(
                                    "UPDATE memory_check_attempts SET state = 'transport_failed' WHERE check_key = ?1",
                                    params![key],
                                )?;
                                closed_material::check_closed(&tx, &key)?;
                                tx.commit()
                            })
                            .map_err(|error| error.to_string())?;
                        self.client.child_done(&child).await;
                        return Ok(Ok(Err((
                            if by_stop {
                                "stopped"
                            } else {
                                "check_transport"
                            }
                            .into(),
                            true,
                        ))));
                    }
                }
            }
        };
        let verdicts = reply["verdicts"].as_array().cloned().unwrap_or_default();
        Ok(Ok(
            match gates::judge(
                check,
                &verdicts,
                reply["lengthCapped"].as_bool().unwrap_or(false),
            ) {
                Verdict::Passed => Ok(()),
                Verdict::Malformed => Err(("malformed_check".into(), false)),
                Verdict::Refused(kind) => Err((format!("{}_refused", kind.name()), false)),
            },
        ))
    }
}

/// Evidence a person wrote: a user line, or a mixed block holding one.
///
/// The plugin asks for a `user` or `tool` block, but its stored blocks carry
/// the chunk's role letters (`U`, `A`, `mixed`), so no block ever matches
/// there and every `covered` decision stays pending. ck-mc applies the rule
/// as meant; tool output never reaches the summarizer's lines.
fn person_wrote(block: &EvidenceBlock) -> bool {
    match block.role.as_str() {
        "U" | "user" => true,
        "mixed" => block.parts.iter().any(|part| {
            part.split_once("] ")
                .is_some_and(|(_, rest)| rest.starts_with("U: "))
        }),
        _ => false,
    }
}

/// What a send reserved.
pub struct Reserved {
    pub stage: String,
    facts: Vec<i64>,
    pub prompt: String,
    scoring_only: bool,
    reader_digest: Option<String>,
    generation: u64,
}

/// Reserve the facts and store the stage, its classification watermark and
/// its request in one transaction before anything is sent; a fact another
/// send reserved meanwhile is left out. `None` when nothing is left to send.
#[allow(clippy::too_many_arguments)]
pub fn reserve(
    conn: &mut Connection,
    job: &Job,
    carrier: &Carrier,
    facts: &[FactRow],
    prompt_facts: &BTreeMap<i64, PromptFact>,
    lexical_only: bool,
    rule: Option<&Rule>,
    reader: &Reader,
    stamp: (Option<String>, u64),
) -> rusqlite::Result<Option<Reserved>> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let publication = &job.continuation.publication_id;
    if carrier.input_deleted(&tx)? {
        tx.commit()?;
        return Ok(None);
    }
    let summary_only = crate::memory_levels::SUMMARY_ONLY_STAGE_KEY;
    if job.project == summary_only || tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM memory_publications WHERE publication_id = ?1 AND project_path = ?2)",
        params![publication, summary_only],
        |row| row.get::<_, bool>(0),
    )? {
        return Ok(None);
    }
    let attempt: i64 = tx.query_row(
        "SELECT COALESCE(MAX(run_attempt), 0) + 1 FROM memory_stage_attempts
         WHERE project_path = ?1 AND publication_id = ?2 AND stage = ?3",
        params![job.project, publication, STAGE],
        |row| row.get(0),
    )?;
    let stage = json!([job.project, publication, attempt, STAGE]).to_string();
    let watermark: i64 = tx.query_row(
        "SELECT COALESCE(MAX(enqueue_sequence), 0) FROM memory_classification_items WHERE project_path = ?1",
        params![job.project],
        |row| row.get(0),
    )?;
    let items = if job.own_agent().is_some() {
        Vec::new()
    } else {
        let mut items = due_items(&tx, &job.project, watermark, reader)?;
        let _ = chat_origin::SCORING_ITEMS.try_with(|allowed| {
            if let Some(allowed) = allowed {
                items.retain(|id| allowed.contains(id));
            }
        });
        items
    };
    tx.execute(
        "INSERT INTO memory_stage_attempts
            (stage_key, project_path, publication_id, run_attempt, stage, session_id, harness, child_session_id,
             carrier, state, classification_watermark, request_json, started_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 'reserved', ?10, '{}', ?11)",
        params![
            stage,
            job.project,
            publication,
            attempt,
            STAGE,
            carrier.owner,
            carrier.harness,
            carrier.child,
            carrier.name(),
            watermark,
            crate::memory_writes::now_ms(),
        ],
    )?;
    let mut available = Vec::new();
    // Prompt assembly awaits outside this transaction. Recheck before
    // taking a reservation in case the old stage was stopped meanwhile.
    let resting = SESSION_STOPS
        .try_with(|sessions| sessions.resting_facts())
        .unwrap_or_default();
    for fact in facts {
        if resting.contains(&fact.id) {
            continue;
        }
        let reserved = tx
            .prepare_cached(&format!(
                "UPDATE memory_pending_facts SET state = 'in_flight', reserved_stage_key = ?1
             WHERE id = ?2 AND state = 'retryable'
               AND EXISTS (SELECT 1 FROM memory_publications p
                    WHERE p.publication_id = memory_pending_facts.publication_id AND NOT {})",
                closed_material::source_closed("p.source_session_id"),
            ))?
            .execute(params![stage, fact.id])?;
        if reserved == 1 {
            available.push(fact);
        }
    }
    let item_views = prompt_items(&tx, &items, reader)?;
    let fitted = envelope::fit(
        &job.continuation.prompts,
        &available
            .iter()
            .map(|fact| prompt_facts[&fact.id].clone())
            .collect::<Vec<_>>(),
        &item_views,
        lexical_only,
        PROMPT_MAX,
        rule.map(|rule| &rule.text),
    );
    if job
        .continuation
        .history
        .is_some_and(|history| !history.admits(job.continuation.output_tokens, &fitted.prompt))
    {
        // Neither the facts nor the scored items reached a model. Roll
        // back their reservations and leave them for a later publication.
        return Ok(None);
    }
    let selected: BTreeSet<i64> = fitted.facts.iter().map(|fact| fact.fact_id).collect();
    for fact in &available {
        if !selected.contains(&fact.id) {
            tx.execute(
                "UPDATE memory_pending_facts SET state = 'retryable', reserved_stage_key = NULL WHERE id = ?1 AND reserved_stage_key = ?2",
                params![fact.id, stage],
            )?;
        }
    }
    if selected.is_empty() && fitted.items.is_empty() {
        tx.execute(
            "DELETE FROM memory_stage_attempts WHERE stage_key = ?1",
            params![stage],
        )?;
        tx.commit()?;
        return Ok(None);
    }
    if fitted.deferred != (0, 0) {
        tracing::info!(target: "mc_module::summary::two_pass::turn_two",
            fact_count = %fitted.deferred.0,
            item_count = %fitted.deferred.1,
            "ck-mc: turn two: the prompt size bound left out facts and items; they wait for a later run"
        );
    }
    let attempts: serde_json::Map<String, Value> = available
        .iter()
        .filter(|fact| selected.contains(&fact.id))
        .map(|fact| (fact.id.to_string(), json!(fact.attempts)))
        .collect();
    let mut request = json!({
        "model": carrier.stage_model_json(),
        "factAttempts": attempts,
        "items": fitted.items.iter().map(|item| item.item).collect::<Vec<_>>(),
        "lexicalOnly": lexical_only,
        "prompt": fitted.prompt,
    });
    if let Some(agent) = job.own_agent() {
        request["agentMemoryOwner"] = json!(agent);
    }
    // Resolving the reply needs to know the request showed the workspace:
    // only then may a decision store a memory there or change one of its
    // memories.
    if let Some(rule) = rule {
        request["workspace"] = json!(rule.workspace);
    }
    // Record the memory pack and reader that supplied the prompt so a
    // same-process send can be released if its authority changes.
    request[PACK_NAME] = json!(crate::memory_levels::categories(job.authority.as_ref()).pack());
    request[PACK_DIGEST] = json!(job.continuation.prompts.digest);
    request[READER_DIGEST] = json!(stamp.0);
    // The process that built the stage: at the next module start the stage
    // is released, or kept with its saved reply ([`release_at_restart`]).
    request["visibilityProcess"] = json!(visibility::process_token());
    request["visibilityGeneration"] = json!(stamp.1);
    tx.execute(
        "UPDATE memory_stage_attempts SET request_json = ?2 WHERE stage_key = ?1",
        params![stage, request.to_string()],
    )?;
    tx.commit()?;
    Ok(Some(Reserved {
        stage,
        scoring_only: selected.is_empty(),
        facts: selected.into_iter().collect(),
        prompt: fitted.prompt,
        reader_digest: stamp.0,
        generation: stamp.1,
    }))
}

/// Journal a stage's reply. A reply for a stage that is no longer open, such
/// as one released at a module restart, changes nothing.
pub fn record_reply(
    conn: &Connection,
    stage: &str,
    carrier: &Carrier,
    reply: &run::Reply,
) -> rusqlite::Result<()> {
    if carrier.input_deleted(conn)? {
        return Ok(());
    }
    conn.execute(
        "UPDATE memory_stage_attempts SET reply_json = ?2, reported_profile_json = ?3, state = 'replied'
         WHERE stage_key = ?1 AND state IN ('reserved', 'sending')",
        params![
            stage,
            json!({"text": reply.text, "lengthCapped": reply.length_capped, "toolActivity": false}).to_string(),
            carrier.model_json().to_string(),
        ],
    )?;
    Ok(())
}

/// A runner can finish after the authority used to build its prompt changed.
/// Check the reservation stamp under the same lock as the reply write.
fn accept_reply(
    db: &ContextDb,
    stage: &str,
    carrier: &Carrier,
    reply: &run::Reply,
    expected: &Expected,
    reader_digest: Option<&str>,
    generation: u64,
) -> Result<Option<&'static str>, String> {
    let refusal = write(db, |tx, current| -> rusqlite::Result<_> {
        if carrier.input_deleted(tx)? {
            revoke_in(tx, stage, Some("$.itemsHeldForDeletion"))?;
            return Ok(Some(("input_deleted", None)));
        }
        if let Some(reason) = stamp_refusal(current, expected, reader_digest, generation) {
            return Ok(Some((reason, release_changed_pack(tx, stage)?)));
        }
        record_reply(tx, stage, carrier, reply)?;
        Ok(None)
    })
    .map_err(|error| error.to_string())?;
    Ok(refusal.map(|(reason, released)| {
        if let Some(facts) = released {
            log_pack_release(carrier, reason, facts);
        }
        reason
    }))
}

/// Count one more recovery visit of a stage and return the count. A first
/// turn's recovery counts its visits with it too.
pub(in crate::summary) fn count_visit(conn: &Connection, stage: &str) -> rusqlite::Result<i64> {
    let Some(row) = stage_row(conn, stage)? else {
        return Ok(UNKNOWN_MAX_VISITS);
    };
    let mut request = row.request;
    let visits = request["recoveryVisits"].as_i64().unwrap_or(0) + 1;
    request["recoveryVisits"] = json!(visits);
    conn.execute(
        "UPDATE memory_stage_attempts SET request_json = ?2 WHERE stage_key = ?1",
        params![stage, request.to_string()],
    )?;
    Ok(visits)
}

/// The closing state of a stage an earlier module process left open and
/// unanswered, or whose saved reply can't be used.
pub const RELEASED_AT_RESTART: &str = "released_at_restart";
const OUTCOME_UNKNOWN: &str = "outcome_unknown";
const CHECK_OUTCOME_UNKNOWN: &str = "check_outcome_unknown";
const PAYER_CHANGED: &str = "payer_changed";
const TOO_OLD: &str = "too_old";
const CHILD_AGE_UNKNOWN: &str = "child_age_unknown";
const CARRIER_UNREACHABLE: &str = "carrier_unreachable";

const LOST_ANSWER_REASONS: &[&str] = &[
    OUTCOME_UNKNOWN,
    CHECK_OUTCOME_UNKNOWN,
    RELEASED_AT_RESTART,
    PAYER_CHANGED,
    TOO_OLD,
    CHILD_AGE_UNKNOWN,
    CARRIER_UNREACHABLE,
];

fn lost_answer(reason: Option<&str>) -> bool {
    reason.is_some_and(|reason| LOST_ANSWER_REASONS.contains(&reason))
}
/// Why the facts of a saved reply went back: its chat did not return in time.
const SAVED_REPLY_UNCLAIMED: &str = "saved_reply_unclaimed";
/// The closing state of a stage of this process whose memory pack, or whose
/// pack registry generation or reader, changed before it was settled.
pub const RELEASED_ON_PACK_CHANGE: &str = "released_on_pack_change";

/// Close an open stage whose memory pack changed and charge its held facts.
/// Facts with attempts left return to the backlog; the rest become pending.
/// The child is left alone and a late reply cannot reopen the stage.
fn release_changed_pack(tx: &Transaction<'_>, stage: &str) -> rusqlite::Result<Option<Released>> {
    // A stage not yet claimed for sending did not spend any scoring sends.
    tx.execute(
        "UPDATE memory_stage_attempts
         SET request_json = json_set(json_remove(request_json, '$.items'),
                                     '$.itemsHeldForPackChange', json(json_extract(request_json, '$.items')))
         WHERE stage_key = ?1 AND state = 'reserved'
            AND json_type(request_json, '$.items') = 'array'",
        [stage],
    )?;
    close_stage(
        tx,
        stage,
        RELEASED_ON_PACK_CHANGE,
        RELEASED_ON_PACK_CHANGE,
        |_, _| Ok(true),
    )
}

fn log_release(session: &str, facts: Released, reason: &str) {
    if facts.retryable != 0 || facts.capped != 0 {
        tracing::info!(target: "mc_module::summary::two_pass::turn_two", %session, retryable_facts = facts.retryable, capped_facts = facts.capped, %reason, "ck-mc: turn two: released held facts");
    }
}

fn log_pack_release(carrier: &Carrier, refusal: &str, facts: Released) {
    if let Some(telemetry) = &carrier.telemetry {
        telemetry.pack_rejected(refusal, facts.retryable + facts.capped);
    }
    log_release(&carrier.owner, facts, RELEASED_ON_PACK_CHANGE);
}

/// An outcome whose project equals the stamp its read was made with can close
/// that project's stale stages, even if their owners are quiet. Older project
/// reads cannot release stages.
pub fn release_on_project_pack(
    db: &ContextDb,
    project: &str,
    read: u64,
    context: &crate::memory_profile::MemoryContext,
) -> rusqlite::Result<()> {
    let current = Current::of_context(context, None);
    let mut reads = db.turn_two_pack_reads.lock().expect("project pack reads");
    if reads.get(project).is_some_and(|latest| read < *latest) {
        return Ok(());
    }
    // Even if this release fails, an older answer cannot speak for the project.
    reads.insert(project.to_owned(), read);
    let released = write(db, |tx, _| -> rusqlite::Result<_> {
        let stages = tx
            .prepare_cached(
                "SELECT stage_key, session_id,
                    json_extract(request_json, '$.memoryPack'),
                    json_extract(request_json, '$.memoryPackDigest'),
                    json_extract(request_json, '$.memoryReaderDigest'),
                    json_extract(request_json, '$.visibilityGeneration')
             FROM memory_stage_attempts
             WHERE project_path = ?1 AND stage = ?2 AND carrier LIKE 'ck-mc:%'
               AND state IN ('reserved', 'sending', 'replied')
               AND CASE WHEN json_valid(request_json)
                        THEN json_extract(request_json, '$.visibilityProcess') END = ?3
             ORDER BY started_at, stage_key",
            )?
            .query_map(
                params![project, STAGE, visibility::process_token()],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        Expected {
                            name: row.get(2)?,
                            digest: row.get(3)?,
                        },
                        row.get::<_, Option<String>>(4)?,
                        row.get::<_, Option<i64>>(5)?,
                    ))
                },
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut released = Vec::new();
        for (stage, session, expected, reader, generation) in stages {
            let matches = generation.is_some_and(|generation| {
                stamp_refusal(
                    Some(&current),
                    &expected,
                    reader.as_deref(),
                    generation as u64,
                )
                .is_none()
            });
            if !matches {
                if let Some(facts) = release_changed_pack(tx, &stage)? {
                    released.push((session, facts));
                }
            }
        }
        Ok(released)
    })?;
    drop(reads);
    if !released.is_empty() {
        db.changed(mc_db::context_db::Change::project_memories(project));
    }
    for (session, facts) in released {
        log_release(&session, facts, RELEASED_ON_PACK_CHANGE);
    }
    Ok(())
}

/// Release a stage of this process whose memory pack changed
/// ([`RELEASED_ON_PACK_CHANGE`]). `unsent` names where its classification
/// items move when nothing reached a model, so they spend no send (as in
/// [`revoke_in`]).
fn release_on_pack_change(
    db: &ContextDb,
    stage: &str,
    session: &str,
    unsent: Option<&str>,
) -> Result<(), String> {
    let released = write(db, |tx, _| {
        if let Some(unsent) = unsent {
            tx.execute(
                "UPDATE memory_stage_attempts
                 SET request_json = json_set(json_remove(request_json, '$.items'),
                                              ?2, json(json_extract(request_json, '$.items')))
                 WHERE stage_key = ?1 AND state IN ('reserved', 'sending', 'released_on_pack_change')
                   AND json_type(request_json, '$.items') = 'array'",
                params![stage, unsent],
            )?;
        }
        release_changed_pack(tx, stage)
    })
    .map_err(|error: rusqlite::Error| error.to_string())?;
    if let Some(facts) = released {
        log_release(session, facts, RELEASED_ON_PACK_CHANGE);
    }
    Ok(())
}

/// Settle the open second turns an earlier process left, keeping saved replies
/// for their chats. An interrupted app question is never billed a second time.
/// No reply is applied here: only a live chat can establish its settings and
/// memory authority ([`take_up`]).
pub fn release_at_restart(conn: &mut Connection) -> rusqlite::Result<()> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let (released, app_stages, app_facts) = release_at_restart_in(&tx)?;
    tx.commit()?;
    for facts in released {
        log_release(&facts.session, facts.facts, facts.reason);
    }
    if app_stages != 0 {
        tracing::info!(target: "mc_module::summary::two_pass::turn_two", app_stages, app_facts,
            "ck-mc: turn two: held facts after the module restarted during an app question");
    }
    Ok(())
}

/// Hand back the facts of saved replies and payer rests whose chats did not
/// come back in time. Other chats in the project may be waiting for those facts.
pub fn release_unclaimed(db: &ContextDb) -> rusqlite::Result<()> {
    let released = write(db, |tx, _| -> rusqlite::Result<_> {
        let cutoff = unclaimed_before();
        // A younger reply was settled at the start and waits for its chat.
        // Settling it again would charge its facts for the same interruptions.
        release_earlier_stages(
            tx,
            earlier_stages(tx, cutoff)?
                .into_iter()
                .filter(|stage| stage.started_at <= cutoff)
                .collect(),
            cutoff,
        )
    })?;
    for facts in released {
        db.changed(mc_db::context_db::Change::project_memories(&facts.project));
        log_release(&facts.session, facts.facts, facts.reason);
    }
    Ok(())
}

/// The SQL condition on the stage under `alias` that its reply was saved by an
/// earlier module process and not taken up by this one ([`take_up`]). Nobody
/// works on such a stage, so the facts it holds must keep no chat busy.
/// Outside the serving module every saved reply counts as an earlier one's.
pub fn unclaimed_reply(alias: &str) -> String {
    format!(
        "({alias}.stage = '{STAGE}' AND {alias}.state = 'replied' AND {alias}.carrier LIKE 'ck-mc:%'
          AND CASE WHEN json_valid({alias}.request_json)
                   THEN json_extract({alias}.request_json, '$.visibilityProcess') END IS NOT '{}')",
        visibility::process_token()
    )
}

fn payer_rest(alias: &str) -> String {
    format!(
        "({alias}.state = 'sending' AND CASE WHEN json_valid({alias}.request_json)
             THEN json_type({alias}.request_json, '$.payerRest') = 'true' END IS TRUE)"
    )
}

/// Sends whose facts can go back without waiting for a runner or a chat.
pub fn unclaimed_turn(alias: &str) -> String {
    format!(
        "({} OR ({alias}.stage = '{STAGE}' AND {alias}.carrier LIKE 'ck-mc:%' AND {}))",
        unclaimed_reply(alias),
        payer_rest(alias)
    )
}

/// The saved replies and rests given up, to log after the transaction commits.
pub struct GivenUp(Vec<EarlierRelease>);

impl GivenUp {
    pub fn log(self) {
        for facts in self.0 {
            log_release(&facts.session, facts.facts, facts.reason);
        }
    }
}

/// The stage, chat and project of every unclaimed turn that holds a fact
/// and that `which` selects: a
/// condition on the held fact `memory_pending_facts f` and its stage
/// `memory_stage_attempts s`, with `params`.
pub fn unclaimed_stages(
    conn: &Connection,
    which: &str,
    params: &[&dyn rusqlite::ToSql],
) -> rusqlite::Result<Vec<(String, String, String)>> {
    conn.prepare(&format!(
        "SELECT DISTINCT s.stage_key, s.session_id, s.project_path
         FROM memory_pending_facts f JOIN memory_stage_attempts s ON s.stage_key = f.reserved_stage_key
         WHERE f.state = 'in_flight' AND {} AND ({which}) ORDER BY s.stage_key",
         unclaimed_turn("s")
    ))?
    .query_map(params, |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
    .collect()
}

/// Give up the unclaimed turns `which` selects ([`unclaimed_stages`]), in the
/// transaction of the move or before the deletion that takes a chat away. All
/// facts of such a stage go back to the backlog and none spends an attempt.
pub fn give_up_unclaimed(
    tx: &Transaction<'_>,
    which: &str,
    params: &[&dyn rusqlite::ToSql],
) -> rusqlite::Result<GivenUp> {
    let stages = unclaimed_stages(tx, which, params)?;
    give_up(tx, stages)
}

/// [`give_up_unclaimed`] for stages named by key. One that was taken up or
/// closed since it was found is left alone.
pub fn give_up_unclaimed_keys(
    tx: &Transaction<'_>,
    stages: &[String],
) -> rusqlite::Result<GivenUp> {
    let mut find = tx.prepare(&format!(
        "SELECT s.stage_key, s.session_id, s.project_path FROM memory_stage_attempts s
          WHERE s.stage_key = ?1 AND {}",
        unclaimed_turn("s")
    ))?;
    let mut found = Vec::new();
    for stage in stages {
        found.extend(
            find.query_row([stage], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
                .optional()?,
        );
    }
    give_up(tx, found)
}

/// Close the unclaimed turns, each by its stage, chat and project.
fn give_up(
    tx: &Transaction<'_>,
    stages: Vec<(String, String, String)>,
) -> rusqlite::Result<GivenUp> {
    let mut given_up = Vec::new();
    for (stage, session, project) in stages {
        if let Some(facts) = close_stage(
            tx,
            &stage,
            RELEASED_AT_RESTART,
            RELEASED_AT_RESTART,
            |_, _| Ok(false),
        )? {
            given_up.push(EarlierRelease {
                session,
                project,
                facts,
                reason: RELEASED_AT_RESTART,
            });
        }
    }
    Ok(GivenUp(given_up))
}

/// Let the startup rehearsal read the results before rolling back its trial.
#[cfg(any(test, feature = "test-support"))]
pub fn predict_restart_release(tx: &Transaction<'_>) -> rusqlite::Result<()> {
    release_at_restart_in(tx).map(drop)
}

/// The facts one stage of an earlier process let go.
struct EarlierRelease {
    session: String,
    project: String,
    facts: Released,
    reason: &'static str,
}

const APP_INTERRUPTED: &str = "app_interrupted_at_restart";

fn release_at_restart_in(
    tx: &Transaction<'_>,
) -> rusqlite::Result<(Vec<EarlierRelease>, usize, usize)> {
    let (app_stages, app_facts) = settle_interrupted_app_turns(tx)?;
    let cutoff = unclaimed_before();
    let released = release_earlier_stages(tx, earlier_stages(tx, cutoff)?, cutoff)?;
    Ok((released, app_stages, app_facts))
}

fn settle_interrupted_app_turns(tx: &Transaction<'_>) -> rusqlite::Result<(usize, usize)> {
    // A reserved stage has certainly not sent. Once it is armed as 'sending',
    // a crash cannot distinguish the dispatch boundary from a paid question.
    let stages = tx.prepare_cached(
        "SELECT stage_key FROM memory_stage_attempts
          WHERE stage = ?1 AND carrier LIKE 'ck-mc:app:%' AND (
            state = 'sending' OR (state = 'replied' AND (reply_json IS NULL OR NOT json_valid(reply_json)
                OR CASE WHEN json_valid(request_json) THEN json_type(request_json, ?3) END IS NULL))
          ) AND CASE WHEN json_valid(request_json)
                    THEN json_extract(request_json, '$.visibilityProcess') END IS NOT ?2
          ORDER BY stage_key",
    )?.query_map(params![STAGE, visibility::process_token(), format!("$.{PACK_DIGEST}")], |row| row.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    let mut decided = 0;
    for stage in &stages {
        for fact in reserved_facts_in(tx, stage)? {
            applier::resolve(
                tx,
                &json!([stage, fact.id, APP_INTERRUPTED]).to_string(),
                &fact.project,
                fact.id,
                None,
                STAGE,
                Resolution::Pending,
                APP_INTERRUPTED,
                None,
                None,
            )
            .map_err(|error| match error {
                applier::Error::Store(error) => error,
                applier::Error::ReservationLost => {
                    unreachable!("startup owns the write transaction")
                }
            })?;
            decided += 1;
        }
        tx.execute(
            "UPDATE memory_stage_attempts SET state = ?2 WHERE stage_key = ?1",
            params![stage, APP_INTERRUPTED],
        )?;
    }
    Ok((stages.len(), decided))
}

/// A saved reply whose send started by then is no longer kept for its chat.
/// The harness-switch rehearsal freezes this clock, so that its predicted and
/// its real start decide alike.
fn unclaimed_before() -> i64 {
    mc_base::wall_clock::app_read_ms() as i64 - UNREACHABLE_MAX_AGE_MS
}

/// An open stage an earlier module process built.
struct EarlierStage {
    key: String,
    session: String,
    project: String,
    started_at: i64,
    /// It holds a reply, and the memory pack the reply can be checked against.
    replied: bool,
    /// The facts that process was working on when it ended ([`IN_WORK`]).
    /// `None` when it was working on none.
    in_work: Option<BTreeSet<i64>>,
}

/// The open stages of earlier processes. A request or reply that can't be read
/// is no reason to fail the module's start: its stage counts as unanswered.
fn earlier_stages(tx: &Transaction<'_>, cutoff: i64) -> rusqlite::Result<Vec<EarlierStage>> {
    tx.prepare_cached(&format!(
        "SELECT stage_key, session_id, project_path, started_at,
                state = 'replied' AND reply_json IS NOT NULL
                  AND CASE WHEN json_valid(request_json)
                           THEN json_type(request_json, ?3) IS NOT NULL ELSE 0 END,
                CASE WHEN json_valid(request_json) THEN json_extract(request_json, ?4) END
         FROM memory_stage_attempts s
         WHERE stage = ?1 AND carrier LIKE 'ck-mc:%' AND state IN ('reserved', 'sending', 'replied')
           AND CASE WHEN {} THEN
                 COALESCE(json_extract(request_json, '$.payerWakeAt'), started_at) <= ?5
               ELSE CASE WHEN json_valid(request_json)
                      THEN json_extract(request_json, '$.visibilityProcess') END IS NOT ?2 END
         ORDER BY started_at, stage_key",
        payer_rest("s")
    ))?
    .query_map(
        params![
            STAGE,
            visibility::process_token(),
            format!("$.{PACK_DIGEST}"),
            IN_WORK,
            cutoff,
        ],
        |row| {
            Ok(EarlierStage {
                key: row.get(0)?,
                session: row.get(1)?,
                project: row.get(2)?,
                started_at: row.get(3)?,
                replied: row.get(4)?,
                in_work: row
                    .get::<_, Option<String>>(5)?
                    .and_then(|facts| serde_json::from_str(&facts).ok()),
            })
        },
    )?
    .collect()
}

type Interruptions = BTreeMap<String, BTreeMap<String, i64>>;

fn release_earlier_stages(
    tx: &Transaction<'_>,
    stages: Vec<EarlierStage>,
    cutoff: i64,
) -> rusqlite::Result<Vec<EarlierRelease>> {
    let mut ids = BTreeMap::<String, BTreeSet<String>>::new();
    for stage in &stages {
        let mut query = tx.prepare_cached(
            "SELECT id, project_path FROM memory_pending_facts
             WHERE state = 'in_flight' AND reserved_stage_key = ?1",
        )?;
        for row in query.query_map([&stage.key], |r| Ok((r.get::<_, i64>(0)?, r.get(1)?)))? {
            let (fact, project) = row?;
            ids.entry(project).or_default().insert(fact.to_string());
        }
    }
    let mut counts = ids
        .into_iter()
        .map(|(project, ids)| Ok((project.clone(), interruptions(tx, &project, &ids)?)))
        .collect::<rusqlite::Result<Interruptions>>()?;
    let mut released = Vec::new();
    for stage in stages {
        released.extend(release_earlier(tx, &stage, cutoff, &counts)?);
        // A stage just released may have carried a fact that is now held
        // by a later stage. That later release counts this interruption too.
        if let Some(project) = counts.get_mut(&stage.project) {
            let mut query = tx.prepare_cached(&format!(
                "SELECT DISTINCT j.key FROM memory_stage_attempts s, {FACT_ATTEMPTS} j
                 WHERE s.stage_key = ?1 AND s.state = ?2 AND typeof(j.key) = 'text'",
            ))?;
            for key in query.query_map(params![stage.key, RELEASED_AT_RESTART], |r| {
                r.get::<_, String>(0)
            })? {
                if let Some(count) = project.get_mut(&key?) {
                    *count += 1;
                }
            }
        }
    }
    Ok(released)
}

const FACT_ATTEMPTS: &str = "json_each(CASE WHEN typeof(s.request_json) = 'text'
    AND json_valid(s.request_json) THEN s.request_json ELSE '{}' END, '$.factAttempts')";

/// Count a release and each time another process adopted the saved reply,
/// once per fact the stage carried.
/// Read each project's request history once, even for many interrupted facts.
fn interruptions(
    conn: &Connection,
    project: &str,
    ids: &BTreeSet<String>,
) -> rusqlite::Result<BTreeMap<String, i64>> {
    let mut counts: BTreeMap<_, _> = ids.iter().map(|id| (id.clone(), 0)).collect();
    let mut query = conn.prepare_cached(&format!(
        "SELECT fact, SUM(charge) FROM (
            SELECT DISTINCT s.rowid, j.key AS fact,
                   (s.state = ?4) + COALESCE(json_extract(s.request_json, ?5), 0) AS charge
            FROM memory_stage_attempts s, {FACT_ATTEMPTS} j
            WHERE s.project_path = ?1 AND s.stage = ?2
              AND j.key IN (SELECT value FROM json_each(?3))
         ) GROUP BY fact",
    ))?;
    let ids = serde_json::to_string(ids).expect("fact IDs are JSON strings");
    for row in query.query_map(
        params![project, STAGE, ids, RELEASED_AT_RESTART, TAKEN_UP],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )? {
        let (fact, count) = row?;
        counts.insert(fact, count);
    }
    Ok(counts)
}

/// Settle one stage of an earlier process: keep it while its saved reply can
/// still be used, and release it otherwise. Either way a fact that process
/// was working on when it ended, and one interrupted more often than
/// [`FREE_RESTARTS`], spends an attempt. `None` when no fact was let go.
fn release_earlier(
    tx: &Transaction<'_>,
    stage: &EarlierStage,
    cutoff: i64,
    counts: &Interruptions,
) -> rusqlite::Result<Option<EarlierRelease>> {
    let costs = |project: &str, fact: i64| -> rusqlite::Result<bool> {
        Ok(stage
            .in_work
            .as_ref()
            .is_some_and(|facts| facts.contains(&fact))
            || counts
                .get(project)
                .and_then(|counts| counts.get(&fact.to_string()))
                .is_some_and(|count| *count >= FREE_RESTARTS))
    };
    let of = |facts: Released, reason: &'static str| EarlierRelease {
        session: stage.session.clone(),
        project: stage.project.clone(),
        facts,
        reason,
    };
    if !stage.replied {
        return Ok(close_stage(
            tx,
            &stage.key,
            RELEASED_AT_RESTART,
            RELEASED_AT_RESTART,
            costs,
        )?
        .map(|facts| of(facts, RELEASED_AT_RESTART)));
    }
    if stage.started_at <= cutoff {
        return Ok(
            close_stage(tx, &stage.key, SAVED_REPLY_UNCLAIMED, "expired", costs)?
                .map(|facts| of(facts, SAVED_REPLY_UNCLAIMED)),
        );
    }
    let mut released = Released::default();
    for fact in reserved_facts_in(tx, &stage.key)? {
        if costs(&fact.project, fact.id)? {
            // A receipt under a decision key of this stage says that the
            // stage settled the fact, so the reply still serves the others
            // ([`reservations_intact`]).
            released.count(&applier::charge(
                tx,
                &decision_key(&fact.project, fact.id, fact.attempts, None, &stage.key),
                &fact.project,
                fact.id,
                RELEASED_AT_RESTART,
            )?);
        }
    }
    if stage.in_work.is_some() {
        if still_reserved(tx, &stage.key)? == 0 {
            // Only the reply's scores could be left, and working on them may
            // be what ended the process.
            close_stage(
                tx,
                &stage.key,
                RELEASED_AT_RESTART,
                RELEASED_AT_RESTART,
                costs,
            )?;
        } else {
            tx.execute(
                "UPDATE memory_stage_attempts SET request_json = json_remove(request_json, ?2)
                 WHERE stage_key = ?1",
                params![stage.key, IN_WORK],
            )?;
        }
    }
    Ok((released.retryable + released.capped > 0).then(|| of(released, RELEASED_AT_RESTART)))
}

/// What a chat's replies saved before a restart are waiting for.
pub enum SavedReply {
    /// There is none.
    Nothing,
    /// The chat's memory pack is not known yet.
    Waiting,
    /// The conversation of the oldest one.
    Ready(Box<Continuation>),
}

/// Whether `owner`, a chat that is live in this process, can now take up a
/// reply an earlier process saved for it.
pub fn saved_reply(
    db: &ContextDb,
    owner: &SessionRef,
    project: &str,
    project_root: Option<String>,
    live: &Live,
    prompts: Arc<crate::summary::prompts::SummaryPrompts>,
    keep_child: bool,
) -> rusqlite::Result<SavedReply> {
    saved_reply_or_payer(
        db,
        owner,
        project,
        project_root,
        live,
        prompts,
        keep_child,
        false,
        false,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn saved_reply_or_payer(
    db: &ContextDb,
    owner: &SessionRef,
    project: &str,
    project_root: Option<String>,
    live: &Live,
    prompts: Arc<crate::summary::prompts::SummaryPrompts>,
    keep_child: bool,
    payer_wake: bool,
    app: bool,
) -> rusqlite::Result<SavedReply> {
    let found: Option<(String, String)> = db.with_connection(|conn| {
        conn.query_row(
            "SELECT stage_key, publication_id FROM memory_stage_attempts
             WHERE project_path = ?1 AND stage = ?2
               AND carrier = ?3 AND harness = ?4 AND session_id = ?5
                AND ((state = 'replied' AND CASE WHEN json_valid(request_json)
                         THEN json_extract(request_json, '$.visibilityProcess') END IS NOT ?6)
                     OR (?7 AND state = 'sending' AND json_type(request_json, '$.payerRest') IS NOT NULL))
             ORDER BY started_at, stage_key LIMIT 1",
            params![
                project,
                STAGE,
                carrier_name(&owner.runner, app),
                owner.harness,
                owner.session,
                visibility::process_token(), payer_wake,
            ],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
    })?;
    let Some((stage, publication_id)) = found else {
        return Ok(SavedReply::Nothing);
    };
    let Some(row) = db.with_connection(|conn| stage_row(conn, &stage))? else {
        return Ok(SavedReply::Nothing);
    };
    if !live.read().can_judge(row.request[READER_DIGEST].as_str()) {
        return Ok(SavedReply::Waiting);
    }
    let Some(carrier) = Carrier::from_stage(&row, project_root, keep_child) else {
        return Ok(SavedReply::Nothing);
    };
    Ok(SavedReply::Ready(Box::new(Continuation {
        child: Child {
            payer: carrier.payer.clone(),
            ..carrier.child(&carrier.child)
        },
        telemetry: None,
        model: carrier.model,
        decision_id: carrier.decision_id,
        output_tokens: carrier.output_tokens,
        history: None,
        language: carrier.language,
        publication_id,
        prompts,
        keep_child,
    })))
}

/// Make a reply an earlier process saved this process's own, so that it is
/// checked and applied like one that arrives now. The pack registry's
/// generation counts changes within one process, so the stage takes this
/// process's; the pack and the reader it was sent under are recorded by digest
/// and are still compared. False when the chat can't judge the stage yet, or
/// it was released meanwhile.
pub fn take_up(db: &ContextDb, stage: &str, row: &StageRow) -> Result<bool, String> {
    if LIVE_PACK
        .try_with(|live| !live.read().can_judge(row.request[READER_DIGEST].as_str()))
        .unwrap_or(false)
    {
        return Ok(false);
    }
    let taken = write(db, |tx, _| {
        tx.execute(
            "UPDATE memory_stage_attempts
             SET request_json = json_set(request_json, '$.visibilityProcess', ?2,
                                         '$.visibilityGeneration', ?3,
                                         ?4, COALESCE(json_extract(request_json, ?4), 0) + 1)
              WHERE stage_key = ?1 AND state = 'replied'
                AND json_extract(request_json, '$.visibilityProcess') IS ?5",
            params![
                stage,
                visibility::process_token(),
                visibility::generation() as i64,
                TAKEN_UP,
                row.request["visibilityProcess"].as_str(),
            ],
        )
    })
    .map_err(|error| error.to_string())?;
    if taken == 1 {
        tracing::info!(target: "mc_module::summary::two_pass::turn_two", session = %row.session, %stage, "ck-mc: turn two: taking up a reply saved before a restart");
    }
    Ok(taken == 1)
}

tokio::task_local! { static PAYER_WAKE: (); }

/// Recover this chat's open second turns that no job is working on. Module
/// start released what an earlier process left unanswered
/// ([`release_at_restart`]), so each is this process's own or holds a reply
/// that this process takes up ([`take_up`]). A recorded reply is resolved
/// without sending again. An unanswered send is made
/// again under its own send id only while the child is young enough to
/// still be retained. A stage whose memory pack, pack registry generation
/// or reader changed is released instead ([`RELEASED_ON_PACK_CHANGE`]). An
/// outcome still unknown after three visits is given up.
///
/// A send that meets an account wait revokes its stage and stops the
/// recovery: every other stage would ask the same runner for the same
/// accounts. The wait is returned.
pub async fn recover<C: RunnerClient>(
    client: &C,
    db: &ContextDb,
    job: &Job,
) -> Result<Option<AccountWait>, String> {
    let stages: Vec<String> = db
        .with_connection(|conn| {
            conn.prepare_cached(
                "SELECT stage_key FROM memory_stage_attempts
                 WHERE project_path = ?1 AND stage = ?2 AND state IN ('reserved', 'sending', 'replied')
                   AND carrier = ?3 AND harness = ?4 AND session_id = ?5
                   AND (?6 IS NULL OR json_extract(request_json, '$.agentMemoryOwner') = ?6)
                    AND (?7 OR state <> 'sending' OR json_type(request_json, '$.payerRest') IS NULL)
                 ORDER BY started_at, stage_key",
            )?
             .query_map(params![job.project, STAGE, carrier_name(&job.owner.runner, chat_origin::personal()), job.owner.harness, job.owner.session, job.own_agent(), PAYER_WAKE.try_with(|_| ()).is_ok()], |row| row.get(0))?
            .collect::<Result<Vec<_>, _>>()
        })
        .map_err(|error| error.to_string())?;
    for stage in stages {
        let Some(_working) = Working::claim(db, &stage) else {
            continue;
        };
        match recover_one(client, db, job, &stage).await {
            Ok(None) => continue,
            Ok(Some(wait)) => return Ok(Some(wait)),
            Err(Unrecovered::Unverified(error)) => {
                tracing::warn!(target: "mc_module::summary::two_pass::turn_two", %stage, %error, "ck-mc: turn two: recovering a stage failed");
            }
            Err(Unrecovered::Failed(error)) => {
                tracing::warn!(target: "mc_module::summary::two_pass::turn_two", %stage, %error, "ck-mc: turn two: recovering a stage failed");
                let given_up = write(db, |tx, _| -> rusqlite::Result<bool> {
                    if count_visit(tx, &stage)? >= UNKNOWN_MAX_VISITS {
                        return charge_stage_in(tx, &stage, "recovery_error", "expired");
                    }
                    Ok(false)
                })
                .unwrap_or(false);
                if given_up {
                    tracing::warn!(target: "mc_module::summary::two_pass::turn_two", %stage, "ck-mc: turn two: gave up a stage (recovery_error)");
                }
            }
        }
    }
    Ok(None)
}

/// Revoke `stage` for an account wait: its unresolved facts return to
/// `retryable` with no attempt spent. Classification items spend no send
/// unless this stage already replied. A later second turn sends unresolved facts
/// under a new stage, in the child of the summary run that starts it. This
/// child gets nothing more: a run may have begun in it, so a new send would
/// repeat the prompt in its transcript, and a send under this stage's own
/// send id would only reattach to the run the runner already refused.
fn revoke_for_account(db: &ContextDb, stage: &str) -> Result<(), String> {
    write(db, |tx, _| {
        revoke_in(tx, stage, Some("$.itemsHeldForAccount"))
    })
    .map(|_| ())
    .map_err(|error| error.to_string())
}

fn mark_payer_rest(
    tx: &Transaction<'_>,
    stage: &str,
    ids: &crate::summary::payer::SendIds,
) -> rusqlite::Result<()> {
    let marked = tx.execute(
        "UPDATE memory_stage_attempts
         SET request_json = json_set(json_remove(request_json, '$.payerWakeAt'),
             '$.payerRest', json('true'), '$.payerRunId', ?2, '$.transportSendId', ?3)
         WHERE stage_key = ?1 AND state = 'sending'",
        params![stage, ids.run, ids.send],
    )?;
    if marked == 1 && closed_material::cannot_park(tx, stage)? {
        revoke_in(tx, stage, None)?;
    }
    Ok(())
}

fn payer_exit(
    db: &ContextDb,
    stage: &str,
    owner: &SessionRef,
    exit: &crate::summary::payer::Exit,
) -> Result<Option<AccountWait>, String> {
    write(db, |tx, _| payer_exit_in(tx, stage, owner, exit)).map_err(|error| error.to_string())
}

fn payer_exit_in(
    tx: &Transaction<'_>,
    stage: &str,
    owner: &SessionRef,
    exit: &crate::summary::payer::Exit,
) -> rusqlite::Result<Option<AccountWait>> {
    use crate::summary::payer::Exit;
    let ids = exit.ids();
    match exit {
        Exit::Held { code, .. } => {
            tracing::info!(target: "mc_module::summary::two_pass::turn_two", session = %owner.session,
                run_id = ids.run.as_deref().unwrap_or(""), "ck-mc: turn two: held for its payer");
            revoke_in(tx, stage, Some("$.itemsHeldForAccount"))?;
            Ok((*code == crate::summary::payer::PENDING).then(|| {
                run::runner_wait(
                    code,
                    SendKind::TurnTwo,
                    crate::summary::account_wait::UNTRUSTED_LIST_WAIT,
                )
            }))
        }
        Exit::Unreachable { changed, .. } => {
            mark_payer_rest(tx, stage, ids)?;
            if *changed {
                charge_stage_in(tx, stage, PAYER_CHANGED, "expired")?;
            }
            tracing::info!(target: "mc_module::summary::two_pass::turn_two", session = %owner.session,
                run_id = ids.run.as_deref().unwrap_or(""), state = if *changed { "lost" } else { "resting" },
                "ck-mc: turn two: summary payer state changed");
            Ok(None)
        }
    }
}

fn stage_open(row: &StageRow) -> bool {
    matches!(row.state.as_str(), "reserved" | "sending" | "replied")
}

fn owned_by(row: &StageRow, job: &Job) -> bool {
    row.project == job.project
        && row.session == job.owner.session
        && row.harness == job.owner.harness
        && row.carrier == carrier_name(&job.owner.runner, chat_origin::personal())
        && job
            .own_agent()
            .is_none_or(|agent| row.request["agentMemoryOwner"].as_str() == Some(agent))
}

/// Why recovering a stage stopped short.
#[derive(Debug)]
enum Unrecovered {
    /// What recovery decides by could not be read: nothing is known about
    /// the stage, so it is left for a later pass and no visit is counted.
    Unverified(String),
    /// Recovery failed once it had decided to recover the stage: a visit
    /// is counted toward giving it up.
    Failed(String),
}

impl From<String> for Unrecovered {
    fn from(error: String) -> Self {
        Self::Failed(error)
    }
}

async fn recover_one<C: RunnerClient>(
    client: &C,
    db: &ContextDb,
    job: &Job,
    stage: &str,
) -> Result<Option<AccountWait>, Unrecovered> {
    let read = || {
        db.with_connection(|conn| stage_row(conn, stage))
            .map_err(|error| Unrecovered::Unverified(error.to_string()))?
            .ok_or_else(|| Unrecovered::Unverified("the stage is gone".into()))
    };
    let mut row = read()?;
    if !stage_open(&row) || !owned_by(&row, job) {
        return Ok(None);
    }
    if !chat_origin::route_matches(&row.harness, &row.session)
        || !chat_origin::recovered_evidence_matches(db, &row.request).unwrap_or(false)
    {
        chat_origin::note_held(1);
        return Ok(None);
    }
    // An unanswered stage another process built is that process's to settle,
    // or is released at the next module start. So is a reply that names no
    // pack to check it against.
    let earlier = row.request["visibilityProcess"].as_str() != Some(visibility::process_token());
    let payer_rest = row.state == "sending" && row.request["payerRest"].as_bool() == Some(true);
    if earlier
        && ((!payer_rest && row.state != "replied") || row.request.get(PACK_DIGEST).is_none())
    {
        return Ok(None);
    }
    if let Some((runner, _)) = carrier_runner(&row.carrier) {
        let owner = SessionRef::new(runner, &row.harness, &row.session);
        if STOP_JOB
            .try_with(|job| job.suppresses(&owner))
            .unwrap_or(false)
        {
            return Ok(None);
        }
    }
    if earlier && !payer_rest {
        if !take_up(db, stage, &row).map_err(Unrecovered::Unverified)? {
            return Ok(None);
        }
        row = read()?;
    } else if earlier {
        // A wake reads under the current pack but owns nothing until its
        // reply is written. Another process can still give the rest up.
        row.request["visibilityGeneration"] = json!(visibility::generation());
    }
    let expected = Expected::from_request(&row.request);
    let refusal = LIVE_PACK
        .try_with(|live| live.read().refusal(&expected))
        .unwrap_or_else(|_| {
            if let Some(digest) = &expected.digest {
                return (digest != &job.continuation.prompts.digest).then_some(CHANGED);
            }
            let recovering = crate::memory_levels::categories(job.authority.as_ref()).pack();
            (recovering.is_none() || stage_pack(&row.request) != recovering).then_some(CHANGED)
        });
    // Same-process rows carry the stamp of the original reservation, not
    // the registry generation when recovery happens to revisit them.
    let stale = match row.request["visibilityGeneration"].as_u64() {
        Some(generation) => !may_send(&expected, row.request[READER_DIGEST].as_str(), generation),
        None => row.reply.is_none(),
    };
    if stale || refusal == Some(CHANGED) {
        if payer_rest {
            let rest = PayerRest::of(stage, &row);
            let released = write(db, |tx, _| {
                if rest.still_resting(tx)? {
                    release_changed_pack(tx, stage)
                } else {
                    Ok(None)
                }
            })
            .map_err(|error| error.to_string())?;
            if let Some(facts) = released {
                log_release(&row.session, facts, RELEASED_ON_PACK_CHANGE);
            }
        } else {
            release_on_pack_change(db, stage, &row.session, None)?;
        }
        return Ok(None);
    }
    if refusal.is_some() {
        return Ok(None);
    }
    let give_up = |reason: &str, state: &str| {
        charge_stage(db, stage, reason, state)
            .map(|given_up| {
                if given_up && reason != "stopped" {
                    tracing::warn!(target: "mc_module::summary::two_pass::turn_two", %stage, %reason, "ck-mc: turn two: gave up a stage");
                }
            })
            .map_err(|error| error.to_string())
    };
    let Some(mut carrier) =
        Carrier::from_stage(&row, job.project_root.clone(), job.continuation.keep_child)
    else {
        if payer_rest {
            // Upkeep can release a rest whose runner cannot be addressed.
            return Ok(None);
        }
        let reason = if crate::memory_writes::now_ms() - row.started_at >= UNREACHABLE_MAX_AGE_MS {
            Some(CARRIER_UNREACHABLE)
        } else if row.reply.is_none() {
            child_reattach_refusal(db, stage, row.carrier.starts_with(APP_CARRIER))?
        } else {
            None
        };
        if let Some(reason) = reason {
            give_up(reason, "expired")?;
        }
        return Ok(None);
    };
    carrier.attribute_for(job);
    if write(db, |tx, _| -> rusqlite::Result<_> {
        if !carrier.input_deleted(tx)? {
            return Ok(false);
        }
        revoke_in(tx, stage, Some("$.itemsHeldForDeletion"))?;
        Ok(true)
    })
    .map_err(|error| error.to_string())?
    {
        return Ok(None);
    }
    track_stage(
        db,
        &carrier,
        stage,
        reattach(client, db, job, stage, &row, carrier.clone(), give_up),
    )
    .await
    .map(Option::flatten)
}

/// A delayed second turn may never have reached the child. Its age tells us
/// nothing about when the runner can delete the conversation and execute the
/// same send ID in an empty one. Use the oldest evidence from turn one.
fn child_reattach_refusal(
    db: &ContextDb,
    stage: &str,
    app: bool,
) -> Result<Option<&'static str>, Unrecovered> {
    // Turn one's journal still names the owning runner; only turn two has
    // a separate carrier for the app's interrupted-send policy.
    let first_carrier = if app {
        format!(
            "('ck-mc:' || substr(pending.carrier, {}))",
            APP_CARRIER.len() + 1
        )
    } else {
        "pending.carrier".to_owned()
    };
    let timestamps = db
        .with_connection(|conn| {
            conn.query_row(
                &format!("SELECT (
                     SELECT MIN(first.started_at) FROM memory_stage_attempts first
                     WHERE first.project_path = pending.project_path
                       AND first.publication_id = pending.publication_id
                       AND first.session_id = pending.session_id AND first.harness = pending.harness
                       AND first.carrier = {first_carrier} AND first.stage = 'turn_one'
                       AND first.state = 'published'
                 ), publication.committed_at
                 FROM memory_stage_attempts pending
                 LEFT JOIN memory_publications publication ON publication.publication_id = pending.publication_id
                 WHERE pending.stage_key = ?1"),
                [stage],
                |row| Ok((row.get::<_, Option<i64>>(0)?, row.get::<_, Option<i64>>(1)?)),
            )
            .optional()
        })
        .map_err(|error| Unrecovered::Unverified(error.to_string()))?;
    let Some(started) =
        timestamps.and_then(|(first, published)| first.into_iter().chain(published).min())
    else {
        return Ok(Some(CHILD_AGE_UNKNOWN));
    };
    Ok(
        (crate::memory_writes::now_ms().saturating_sub(started) >= UNREACHABLE_MAX_AGE_MS)
            .then_some(TOO_OLD),
    )
}

struct PayerRest<'a> {
    stage: &'a str,
    send: &'a str,
}

impl<'a> PayerRest<'a> {
    fn of(stage: &'a str, row: &'a StageRow) -> Self {
        Self {
            stage,
            send: row.request["transportSendId"].as_str().unwrap_or(stage),
        }
    }

    fn condition() -> String {
        format!("stage_key = ?1 AND {} AND COALESCE(json_extract(request_json, '$.transportSendId'), stage_key) = ?2",
            payer_rest("memory_stage_attempts"))
    }

    fn still_resting(&self, tx: &Transaction<'_>) -> rusqlite::Result<bool> {
        tx.prepare_cached(&format!(
            "SELECT EXISTS(SELECT 1 FROM memory_stage_attempts WHERE {})",
            Self::condition()
        ))?
        .query_row(params![self.stage, self.send], |r| r.get(0))
    }

    fn touch(&self, conn: &Connection) -> rusqlite::Result<bool> {
        Ok(conn.prepare_cached(&format!(
            "UPDATE memory_stage_attempts SET request_json=json_set(request_json, '$.payerWakeAt', ?3) WHERE {}",
            Self::condition(),
        ))?.execute(params![self.stage, self.send, mc_base::wall_clock::app_read_ms() as i64])? == 1)
    }
}

enum PayerWake {
    Replied,
    Waiting(Option<AccountWait>),
    LostRace,
}

async fn wake_payer<C: RunnerClient>(
    client: &C,
    db: &ContextDb,
    rest: PayerRest<'_>,
    row: &StageRow,
    carrier: &Carrier,
) -> Result<PayerWake, Unrecovered> {
    let unverified = |error: rusqlite::Error| Unrecovered::Unverified(error.to_string());
    if !db
        .with_connection(|conn| rest.touch(conn))
        .map_err(unverified)?
    {
        return Ok(PayerWake::LostRace);
    }
    let child = carrier.child(&carrier.child);
    let ids =
        crate::summary::payer::SendIds::new(&child, rest.send, row.request["payerRunId"].as_str());
    tracing::info!(target: "mc_module::summary::two_pass::turn_two", session = %carrier.owner,
        run_id = ids.run.as_deref().unwrap_or(""), "ck-mc: turn two: waking a run waiting for its payer");
    let recovered = crate::summary::payer::wake(client, &child, ids, None).await;
    let (wake, released) = write(db, |tx, current| -> rusqlite::Result<_> {
        // Reading a runner is not a claim. Only a reply to the same rest
        // can win, under the write lock that also lets a move or delete win.
        if !rest.still_resting(tx)? {
            return Ok((PayerWake::LostRace, None));
        }
        let stage = rest.stage;
        let crate::summary::payer::Read::Finished(result) = recovered else {
            let crate::summary::payer::Read::Exit(exit) = recovered else {
                unreachable!()
            };
            return Ok((
                PayerWake::Waiting(payer_exit_in(tx, stage, &carrier.owner_key(), &exit)?),
                None,
            ));
        };
        if closed_material::cannot_park(tx, stage)? {
            revoke_in(tx, stage, None)?;
            return Ok((PayerWake::Waiting(None), None));
        }
        let expected = Expected::from_request(&row.request);
        let generation = row.request["visibilityGeneration"]
            .as_u64()
            .unwrap_or_default();
        if let Some(reason) = stamp_refusal(
            current,
            &expected,
            row.request[READER_DIGEST].as_str(),
            generation,
        ) {
            let released = release_changed_pack(tx, stage)?.map(|facts| (reason, facts));
            return Ok((PayerWake::Waiting(None), released));
        }
        tx.execute(
            "UPDATE memory_stage_attempts SET request_json = json_set(
                 json_remove(request_json, '$.payerRest', '$.payerWakeAt'),
                 '$.visibilityProcess', ?2, '$.visibilityGeneration', ?3,
                 ?4, COALESCE(json_extract(request_json, ?4), 0)
                     + (json_extract(request_json, '$.visibilityProcess') IS NOT ?2))
             WHERE stage_key = ?1",
            params![
                stage,
                visibility::process_token(),
                generation as i64,
                TAKEN_UP
            ],
        )?;
        record_reply(
            tx,
            stage,
            carrier,
            &run::Reply {
                length_capped: result.finish
                    == Some(cortexkit_role_llm_runner::finish::Finish::Length),
                steps: result.usage.as_ref().map(|usage| usage.steps),
                text: result
                    .final_message
                    .map(|message| message.text)
                    .unwrap_or_default(),
            },
        )?;
        Ok((PayerWake::Replied, None))
    })
    .map_err(unverified)?;
    if let Some((reason, facts)) = released {
        log_pack_release(carrier, reason, facts);
    }
    if matches!(wake, PayerWake::LostRace) {
        tracing::info!(target: "mc_module::summary::two_pass::turn_two", session = %carrier.owner,
            stage = %rest.stage, "ck-mc: turn two: ignoring a payer wake after the rest ended");
    }
    Ok(wake)
}

async fn reattach<C: RunnerClient>(
    client: &C,
    db: &ContextDb,
    job: &Job,
    stage: &str,
    row: &StageRow,
    carrier: Carrier,
    give_up: impl Fn(&str, &str) -> Result<(), String>,
) -> Result<Option<AccountWait>, Unrecovered> {
    if stop_session::stopping() {
        return Ok(None);
    }
    let expected = Expected::from_request(&row.request);
    if row.state == "sending" && row.request["payerRest"].as_bool() == Some(true) {
        match wake_payer(client, db, PayerRest::of(stage, row), row, &carrier).await? {
            PayerWake::Replied => {}
            PayerWake::Waiting(wait) => return Ok(wait),
            PayerWake::LostRace => return Ok(None),
        }
    } else if row.reply.is_none() {
        if let Some(reason) =
            child_reattach_refusal(db, stage, row.carrier.starts_with(APP_CARRIER))?
        {
            give_up(reason, "expired")?;
            return Ok(None);
        }
        let prompt = row.request["prompt"].as_str().unwrap_or("").to_owned();
        let system = run::two_pass_system(
            &job.continuation.prompts.system,
            carrier.language.as_deref(),
            &job.continuation.prompts.categories,
        );
        let Some(generation) = row.request["visibilityGeneration"].as_u64() else {
            release_on_pack_change(db, stage, &carrier.owner, None)?;
            return Ok(None);
        };
        let digest = row.request[READER_DIGEST].as_str();
        let authorize = dispatch_check(expected.clone(), digest.map(str::to_owned), generation);
        let record =
            |send: &str, submission: Option<&str>| record_transport(db, stage, send, submission);
        let mut fence = run::SendFence::new(authorize);
        fence.record = Some(&record);
        fence.reattach = true;
        let send_id = row.request["transportSendId"].as_str().unwrap_or(stage);
        let result = carrier
            .send_guarded(
                client,
                db,
                carrier.child(&carrier.child),
                send_id,
                FollowUp {
                    text: &prompt,
                    scoring_only: row.request["factAttempts"]
                        .as_object()
                        .is_some_and(|facts| facts.is_empty()),
                },
                &system,
                Some(fence),
            )
            .await;
        match result.map_err(SummaryError::split_stop) {
            Ok(reply) => {
                let released =
                    accept_reply(db, stage, &carrier, &reply, &expected, digest, generation)?;
                if !carrier.app {
                    client.child_done(&carrier.child(&carrier.child)).await;
                }
                if released.is_some() {
                    return Ok(None);
                }
            }
            Err((
                SummaryError::AccountWait(wait)
                | SummaryError::NeverRan(wait)
                | SummaryError::PaidThenWait { wait, .. },
                _,
            )) => {
                revoke_for_account(db, stage)?;
                client.child_done(&carrier.child(&carrier.child)).await;
                return Ok(Some(wait));
            }
            Err((
                SummaryError::Uncertain(error) | SummaryError::OutcomeUnknown(error),
                by_stop,
            )) => {
                if !by_stop {
                    tracing::warn!(target: "mc_module::summary::two_pass::turn_two", %stage, %error, "ck-mc: turn two: reattaching a stage failed");
                }
                let visits =
                    write(db, |tx, _| count_visit(tx, stage)).map_err(|error| error.to_string())?;
                if visits >= UNKNOWN_MAX_VISITS {
                    give_up(if by_stop { "stopped" } else { OUTCOME_UNKNOWN }, "expired")?;
                    client.child_done(&carrier.child(&carrier.child)).await;
                }
                return Ok(None);
            }
            Err((SummaryError::Payer(exit), _)) => {
                return Ok(payer_exit(db, stage, &job.owner, &exit)?)
            }
            Err((SummaryError::StoppedBeforeSend, _)) => return Ok(None),
            Err((error, _)) if error.own_app_cancelled() => {
                revoke_for_account(db, stage)?;
                client.child_done(&carrier.child(&carrier.child)).await;
                return Ok(None);
            }
            Err((error, _)) if error.input_deleted() => {
                write(db, |tx, _| {
                    revoke_in(tx, stage, Some("$.itemsHeldForDeletion"))
                })
                .map_err(|error| error.to_string())?;
                return Ok(None);
            }
            Err((SummaryError::PackChanged, _)) => {
                // The input authority changed before the send went out again.
                release_on_pack_change(db, stage, &carrier.owner, None)?;
                return Ok(None);
            }
            Err((_, by_stop)) => {
                give_up(
                    if by_stop {
                        "stopped"
                    } else {
                        "transport_failed"
                    },
                    "transport_failed",
                )?;
                client.child_done(&carrier.child(&carrier.child)).await;
                return Ok(None);
            }
        }
    }
    let resolver = Resolver {
        client,
        db,
        carrier,
        memory_enabled: job.memory_enabled,
        auto_promote: job.auto_promote,
        authority: job.authority.clone(),
        expected_pack: expected,
        line: crate::memory_line::of_folder_async(
            job.actual_project().and(job.project_root.clone()),
        )
        .await,
    };
    match resolver.stage(stage).await? {
        Ok(()) => {}
        Err(Stopped::Session) => {}
        Err(Stopped::AccountWait(wait)) => {
            revoke_for_account(db, stage)?;
            return Ok(Some(wait));
        }
        Err(Stopped::Unknown { by_stop }) => {
            let visits =
                write(db, |tx, _| count_visit(tx, stage)).map_err(|error| error.to_string())?;
            if visits >= UNKNOWN_MAX_VISITS {
                give_up(
                    if by_stop {
                        "stopped"
                    } else {
                        CHECK_OUTCOME_UNKNOWN
                    },
                    "expired",
                )?;
            }
        }
    }
    Ok(None)
}

/// Run the second turn for the publication the first turn just committed
/// (`runTurnTwo`): recover the chat's open sends, then reconcile this
/// publication's candidates and some older ones with the project's
/// memories in the first turn's conversation.
pub async fn run<C: RunnerClient>(client: &C, db: &ContextDb, job: &Job) -> Outcome {
    if !chat_origin::route_matches(&job.owner.harness, &job.owner.session) {
        chat_origin::note_held(1);
        return Outcome::NothingToSend;
    }
    if let Some(ended) = run_recovery(client, db, job).await {
        client.child_done(&job.continuation.child).await;
        return ended;
    }
    let result = match send(client, db, job).await {
        Ok(outcome) => outcome,
        Err(error) => Outcome::Failed(error),
    };
    if matches!(
        result,
        Outcome::NothingToSend | Outcome::Skipped(_) | Outcome::Requeued | Outcome::AccountWait(_)
    ) {
        client.child_done(&job.continuation.child).await;
    }
    result
}

/// Recover the chat's open sends, if its pack and settings let it write
/// memories. `Some` when nothing may be sent after it.
async fn run_recovery<C: RunnerClient>(client: &C, db: &ContextDb, job: &Job) -> Option<Outcome> {
    let expected = Expected::from_prompts(&job.continuation.prompts);
    if let Some(reason) = LIVE_PACK
        .try_with(|live| live.read().refusal(&expected))
        .ok()
        .flatten()
    {
        if let Some(telemetry) = &job.continuation.telemetry {
            let facts = db.with_connection(|conn| conn.query_row(
                "SELECT count(*) FROM memory_pending_facts WHERE project_path=?1 AND publication_id=?2 AND state='retryable'",
                params![job.project, job.continuation.publication_id], |row| row.get::<_, i64>(0),
            )).unwrap_or_default();
            telemetry.pack_rejected(reason, facts as usize);
        }
        return Some(Outcome::Skipped(reason));
    }
    if !job.memory_enabled {
        return Some(Outcome::Skipped("memory_disabled"));
    }
    // A session whose categories let it write no memory (its pack was
    // refused, or can't be written with here) sends nothing and leaves every
    // fact and send of the project as it is.
    if crate::memory_levels::categories(job.authority.as_ref())
        .refused()
        .is_some()
    {
        return Some(Outcome::Skipped("memory_refused"));
    }
    match recover(client, db, job).await {
        Ok(None) => {}
        // This publication's own send would ask for the same accounts.
        Ok(Some(wait)) => return Some(Outcome::after_wait(wait)),
        Err(error) => {
            tracing::warn!(target: "mc_module::summary::two_pass::turn_two", %error, "ck-mc: turn two: recovery failed")
        }
    }
    None
}

pub async fn run_tracked<C: RunnerClient>(
    client: &C,
    db: &ContextDb,
    job: &Job,
    sessions: Arc<Sessions>,
) -> Outcome {
    let marker = Arc::new(sessions.memory_job());
    SESSION_STOPS
        .scope(sessions, STOP_JOB.scope(marker, run(client, db, job)))
        .await
}

pub async fn run_live<C: RunnerClient>(
    client: &C,
    db: &ContextDb,
    job: &Job,
    sessions: Arc<Sessions>,
    authority: Live,
) -> Outcome {
    LIVE_PACK
        .scope(authority, run_tracked(client, db, job, sessions))
        .await
}

/// Settle what the chat's second turns left open, a reply saved before a
/// restart included, and send nothing new.
pub async fn recover_live<C: RunnerClient>(
    client: &C,
    db: &ContextDb,
    job: &Job,
    sessions: Arc<Sessions>,
    authority: Live,
) -> Outcome {
    let marker = Arc::new(sessions.memory_job());
    let recovery = async {
        run_recovery(client, db, job)
            .await
            .unwrap_or(Outcome::Recovered)
    };
    LIVE_PACK
        .scope(
            authority,
            SESSION_STOPS.scope(sessions, STOP_JOB.scope(marker, recovery)),
        )
        .await
}

pub async fn recover_at_setup<C: RunnerClient>(
    client: &C,
    db: &ContextDb,
    job: &Job,
    sessions: Arc<Sessions>,
    authority: Live,
) -> Outcome {
    PAYER_WAKE
        .scope((), recover_live(client, db, job, sessions, authority))
        .await
}

/// The workspace rule a send carries, and the workspace it names.
#[derive(Clone, Debug)]
pub struct Rule {
    pub workspace: String,
    text: WorkspaceRule,
}

/// The workspace rule for this send. It is sent only when the session's
/// project is in a workspace that holds two or more projects, by its
/// memory context's workspace and Entorhinal's list of that workspace's
/// projects. Without an answer from Entorhinal no rule is sent, so every
/// new memory stays with its project; that is logged once per workspace.
pub async fn workspace_rule<C: RunnerClient>(client: &C, job: &Job) -> Option<Rule> {
    workspace_rule_for(client, job, true).await
}

pub async fn lab_workspace_rule<C: RunnerClient>(client: &C, job: &Job) -> Option<Rule> {
    workspace_rule_for(client, job, false).await
}

async fn workspace_rule_for<C: RunnerClient>(
    client: &C,
    job: &Job,
    warn_missing: bool,
) -> Option<Rule> {
    let workspace = job.authority.as_ref()?.workspace_id.clone()?;
    match crate::workspace_members::workspace_members(client, &workspace).await {
        Lookup::Members(members) if members.members.len() >= 2 => Some(Rule {
            workspace,
            text: WorkspaceRule {
                name: members.name.clone(),
                projects: members
                    .members
                    .iter()
                    .map(|member| member.name.clone())
                    .collect(),
            },
        }),
        Lookup::NotAnswering if warn_missing => {
            static LOGGED: OnceLock<Mutex<BTreeSet<String>>> = OnceLock::new();
            let first = LOGGED
                .get_or_init(Default::default)
                .lock()
                .expect("logged workspaces")
                .insert(workspace.clone());
            if first {
                if job.own_agent().is_some() {
                    tracing::warn!(target: "mc_module::summary::two_pass::turn_two", %workspace, "ck-mc: turn two: Entorhinal did not say which projects the workspace holds; the second turn offers no workspace level, so new memories stay with their Fonso");
                } else {
                    tracing::warn!(target: "mc_module::summary::two_pass::turn_two",
                        %workspace,
                        "ck-mc: turn two: Entorhinal did not say which projects the workspace holds; the second turn offers no workspace level, so new memories stay with their project"
                    );
                }
            }
            None
        }
        Lookup::Members(_) | Lookup::Unknown | Lookup::NotAnswering => None,
    }
}

pub fn turn_facts(db: &ContextDb, job: &Job) -> Result<Vec<FactRow>, String> {
    let (facts, held) = chat_origin::verified(|| {
        db.with_connection(|conn| {
            let facts = read_facts(conn, job)?;
            let held = chat_origin::count_without_filter(|| read_facts(conn, job))
                .transpose()?
                .map_or(0, |unfiltered| {
                    let allowed: BTreeSet<_> = facts.iter().map(|fact| fact.id).collect();
                    unfiltered
                        .iter()
                        .filter(|fact| !allowed.contains(&fact.id))
                        .count()
                });
            Ok::<_, rusqlite::Error>((facts, held))
        })
        .map_err(|error| error.to_string())
    })?;
    chat_origin::note_held(held);
    Ok(facts)
}

fn read_facts(conn: &Connection, job: &Job) -> rusqlite::Result<Vec<FactRow>> {
    let compiled = LIVE_PACK.try_with(|live| live.read().compiled.clone());
    let required = compiled
        .is_ok()
        .then_some(job.continuation.prompts.digest.as_str());
    select_facts(
        conn,
        &job.project,
        &job.continuation.publication_id,
        crate::memory_levels::categories(job.authority.as_ref()),
        required,
        compiled.ok().flatten().as_deref(),
        job.own_agent(),
    )
}

pub fn lab_has_facts(db: &ContextDb, job: &Job) -> Result<bool, String> {
    Ok(!turn_facts(db, job)?.is_empty())
}

pub async fn prepare_lab(
    db: &ContextDb,
    job: &Job,
    rule: Option<&Rule>,
    source: &std::path::Path,
) -> Result<Option<Reserved>, String> {
    let facts = turn_facts(db, job)?;
    let rule = rule.filter(|_| !facts.is_empty());
    let lexical_source = (!facts.is_empty())
        .then(|| run::lab_store::open(source))
        .transpose()?;
    prepare(db, job, &Carrier::of(job), &facts, rule, lexical_source).await
}

pub fn lab_verdict<C: RunnerClient>(
    client: &C,
    db: &ContextDb,
    job: &Job,
    prepared: &Reserved,
    reply: &run::Reply,
) -> Result<Value, String> {
    let envelope = match envelope::parse_for_model(
        &reply.text,
        reply.length_capped,
        false,
        Some(&job.continuation.model.model),
    ) {
        Ok(envelope) => envelope,
        Err(reason) => return Ok(json!({"outcome":"invalid","reason":reason.as_str()})),
    };
    let stage = db
        .with_connection(|conn| stage_row(conn, &prepared.stage))
        .map_err(|error| error.to_string())?
        .ok_or("turn-two stage was not prepared")?;
    let sent = sent_attempts(&stage.request);
    let items = sent_items(&stage.request);
    let resolver = Resolver {
        client,
        db,
        carrier: Carrier::of(job),
        memory_enabled: job.memory_enabled,
        auto_promote: job.auto_promote,
        authority: job.authority.clone(),
        expected_pack: Expected::from_prompts(&job.continuation.prompts),
        line: None,
    };
    let facts = reserved_facts(db, &prepared.stage)?;
    let mut admitted = 0;
    let mut local = 0;
    let mut checks = 0;
    for fact in &facts {
        let Some(Entry::Decision(decision)) = envelope.decisions.get(&fact.id) else {
            continue;
        };
        admitted += 1;
        match decision.action.as_str() {
            "edit" | "replaces" | "merge" => {
                let attempts = sent.get(&fact.id).copied().unwrap_or(fact.attempts);
                let key = decision_key(
                    &fact.project,
                    fact.id,
                    attempts,
                    Some(decision),
                    &prepared.stage,
                );
                let workspace = stage.request["workspace"].as_str();
                if let RevisionPreparation::Ready { plan, .. } =
                    resolver.prepare_revision(fact, &key, decision, workspace)?
                {
                    checks += plan.checks.len();
                    local += usize::from(plan.checks.is_empty());
                }
            }
            "new" | "conflict" | "covered" => local += 1,
            _ => {}
        }
    }
    Ok(
        json!({"outcome":"complete","decisionsForSentFacts":admitted,
        "scoresForSentItems":envelope.scores.iter().filter(|score| items.contains(&score.item)).count(),
        "decisionsOfferedToLocalResolution":local,"plannedFactChecks":checks,
        "decisionsApplied":0,"factChecksSent":0}),
    )
}

/// Memories' ids with their stored vectors.
type StoredVectors = Vec<(i64, Vec<f32>)>;

/// The facts of a prompt by their id, and whether a neighbouring memory of one
/// was matched by words alone.
type PromptFacts = (BTreeMap<i64, PromptFact>, bool);

/// Each fact with its evidence and its neighbouring memories. `queries` holds each fact's
/// embedding and the model it is under. `None` once the session is stopping.
///
/// The memories' vectors are read once for all facts. They can fill many
/// megabytes, and the connection they are read on is the one every other call
/// uses, so it is given back before they are compared, and between two facts.
/// A memory changed meanwhile is read as it is now before it is shown.
fn prompt_facts(
    db: &ContextDb,
    job: &Job,
    workspace: Option<&str>,
    facts: &[FactRow],
    queries: &[Option<(Vec<f32>, String)>],
    lexical_source: Option<&Connection>,
    reader: &Reader,
) -> Result<Option<PromptFacts>, String> {
    let mut prompt_facts = BTreeMap::new();
    let mut lexical_only = false;
    let mut vectors: Option<(&str, StoredVectors)> = None;
    for (fact, query) in facts.iter().zip(queries) {
        if stop_session::stopping() {
            return Ok(None);
        }
        let meaning = match query {
            Some((query, model)) => {
                let stored = match vectors.take().filter(|(read, _)| read == model) {
                    Some((_, stored)) => stored,
                    None => db.with_connection(|conn| {
                        eligible_vectors(conn, job, workspace, model, reader)
                    }),
                };
                let meaning = by_meaning(query, &stored);
                vectors = Some((model.as_str(), stored));
                meaning
            }
            None => Vec::new(),
        };
        let (blocks, session, (neighbours, lexical)) = db
            .with_connection(|conn| -> rusqlite::Result<_> {
                // Full-text ranking uses corpus-wide statistics, but the
                // shown rows and vectors must agree with the snapshot that
                // will check the reply. A missing snapshot row isn't shown.
                Ok((
                    fact_blocks(conn, fact.id)?,
                    publication_session(conn, &fact.publication)?,
                    neighbours(
                        conn,
                        lexical_source.unwrap_or(conn),
                        job,
                        workspace,
                        &fact.content,
                        &meaning,
                        reader,
                    )?,
                ))
            })
            .map_err(|error| error.to_string())?;
        lexical_only |= lexical;
        prompt_facts.insert(
            fact.id,
            PromptFact {
                fact_id: fact.id,
                category: fact.category.clone(),
                content: fact.content.clone(),
                source_session_id: blocks
                    .first()
                    .map_or(session, |(session, _)| session.clone()),
                anchor_known: fact.anchor_known,
                backlog: fact.publication != job.continuation.publication_id,
                blocks: blocks
                    .iter()
                    .map(|(_, block)| PromptBlock {
                        start_ordinal: block.start_ordinal,
                        end_ordinal: block.end_ordinal,
                        role: block.role.clone(),
                        parts: block.parts.clone(),
                    })
                    .collect(),
                neighbours,
            },
        );
    }
    Ok(Some((prompt_facts, lexical_only)))
}

pub async fn prepare(
    db: &ContextDb,
    job: &Job,
    carrier: &Carrier,
    facts: &[FactRow],
    rule: Option<&Rule>,
    lexical_source: Option<Connection>,
) -> Result<Option<Reserved>, String> {
    let workspace = rule.as_ref().map(|rule| rule.workspace.as_str());
    let expected = Expected::from_prompts(&job.continuation.prompts);
    let generation = visibility::generation();
    let Ok((reader, reader_digest)) = reader_for_send(&expected) else {
        return Ok(None);
    };
    // One query embedding per fact, under the provider's current model. All of
    // them come first: each waits for the provider, and the memories are read
    // once after the last.
    let mut queries = Vec::with_capacity(facts.len());
    for fact in facts {
        if stop_session::stopping() {
            return Ok(None);
        }
        let vector = match &job.embedding {
            Some(provider) => provider.embed_query(&fact.content).await,
            None => None,
        };
        let model = job.embedding.as_ref().map(|provider| provider.model_id());
        queries.push(vector.zip(model));
    }
    let Some((prompt_facts, lexical_only)) = prompt_facts(
        db,
        job,
        workspace,
        facts,
        &queries,
        lexical_source.as_ref(),
        &reader,
    )?
    else {
        return Ok(None);
    };
    if stop_session::stopping() {
        return Ok(None);
    }
    if !may_send(&expected, reader_digest.as_deref(), generation) {
        return Ok(None);
    }
    let (checked_facts, items) = if chat_origin::active() {
        let (eligible, items, held_items) = chat_origin::verified(|| {
            db.with_connection(|conn| {
                let eligible: BTreeSet<_> = read_facts(conn, job)?
                    .into_iter()
                    .map(|fact| fact.id)
                    .collect();
                let (items, held_items) = if job.own_agent().is_none() {
                    let items = due_items(conn, &job.project, i64::MAX, &reader)?;
                    let held = chat_origin::count_without_filter(|| {
                        due_items(conn, &job.project, i64::MAX, &reader)
                    })
                    .transpose()?
                    .map_or(0, |all| all.len().saturating_sub(items.len()));
                    (items.into_iter().collect(), held)
                } else {
                    (BTreeSet::new(), 0)
                };
                Ok::<_, rusqlite::Error>((eligible, items, held_items))
            })
            .map_err(|error| error.to_string())
        })?;
        let eligible: Vec<_> = facts
            .iter()
            .filter(|fact| eligible.contains(&fact.id))
            .cloned()
            .collect();
        chat_origin::note_held(held_items + facts.len() - eligible.len());
        (Some(eligible), Some(items))
    } else {
        (None, None)
    };
    chat_origin::SCORING_ITEMS
        .sync_scope(items, || {
            db.with_connection(|conn| {
                reserve(
                    conn,
                    job,
                    carrier,
                    checked_facts.as_deref().unwrap_or(facts),
                    &prompt_facts,
                    lexical_only,
                    rule,
                    &reader,
                    (reader_digest, generation),
                )
            })
        })
        .map_err(|error| error.to_string())
}

async fn send<C: RunnerClient>(client: &C, db: &ContextDb, job: &Job) -> Result<Outcome, String> {
    if let Ok(registration) = STOP_JOB.try_with(Arc::clone) {
        return registration
            .track(&job.owner, None, send_preparing(client, db, job))
            .await
            .unwrap_or(Ok(Outcome::Stopped));
    }
    send_preparing(client, db, job).await
}

async fn send_preparing<C: RunnerClient>(
    client: &C,
    db: &ContextDb,
    job: &Job,
) -> Result<Outcome, String> {
    let expected = Expected::from_prompts(&job.continuation.prompts);
    let generation = visibility::generation();
    let before = reader_for_send(&expected).ok().map(|(_, digest)| digest);
    let outcome = send_preparing_once(client, db, job).await?;
    let after = reader_for_send(&expected).ok().map(|(_, digest)| digest);
    if matches!(outcome, Outcome::NothingToSend | Outcome::Skipped(CHANGED))
        && after.is_some()
        && (generation != visibility::generation() || before != after)
    {
        // The child's pack is still compatible. Re-read everything under
        // the new authority instead of reusing the withdrawn prompt.
        return send_preparing_once(client, db, job).await;
    }
    Ok(outcome)
}

async fn send_preparing_once<C: RunnerClient>(
    client: &C,
    db: &ContextDb,
    job: &Job,
) -> Result<Outcome, String> {
    let carrier = Carrier::of(job);
    let facts = turn_facts(db, job)?;
    let rule = if facts.is_empty() {
        None
    } else {
        workspace_rule(client, job).await
    };
    if stop_session::stopping() {
        return Ok(Outcome::Stopped);
    }
    let reserved = prepare(db, job, &carrier, &facts, rule.as_ref(), None).await?;
    let Some(reserved) = reserved else {
        return Ok(if stop_session::stopping() {
            Outcome::Stopped
        } else if reader_for_send(&Expected::from_prompts(&job.continuation.prompts)).is_err() {
            Outcome::Skipped(CHANGED)
        } else {
            Outcome::NothingToSend
        });
    };
    send_reserved(client, db, job, &reserved, carrier).await
}

pub async fn send_reserved<C: RunnerClient>(
    client: &C,
    db: &ContextDb,
    job: &Job,
    reserved: &Reserved,
    carrier: Carrier,
) -> Result<Outcome, String> {
    // Recovery can see the reserved row as soon as its transaction commits.
    // Only the job that claimed it may expose or cancel its model run.
    let Some(_working) = Working::claim(db, &reserved.stage) else {
        return Ok(Outcome::InFlight);
    };
    stop_session::prepared_stage(reserved.stage.clone(), reserved.facts.clone());
    send_claimed(client, db, job, reserved, carrier).await
}

async fn send_claimed<C: RunnerClient>(
    client: &C,
    db: &ContextDb,
    job: &Job,
    reserved: &Reserved,
    carrier: Carrier,
) -> Result<Outcome, String> {
    if stop_session::stopping() {
        return Ok(Outcome::InFlight);
    }
    let started = db.with_connection(|conn| {
        conn.execute(
            "UPDATE memory_stage_attempts SET state = 'sending' WHERE stage_key = ?1 AND state = 'reserved'",
            params![reserved.stage],
        )
    })
    .map_err(|error| error.to_string())?;
    if started == 0 {
        return Ok(Outcome::InFlight);
    }
    let system = run::two_pass_system(
        &job.continuation.prompts.system,
        carrier.language.as_deref(),
        &job.continuation.prompts.categories,
    );
    let expected = Expected::from_prompts(&job.continuation.prompts);
    let authorize = dispatch_check(
        expected.clone(),
        reserved.reader_digest.clone(),
        reserved.generation,
    );
    let record = |send: &str, submission: Option<&str>| {
        record_transport(db, &reserved.stage, send, submission)
    };
    let mut fence = run::SendFence::new(authorize);
    fence.record = Some(&record);
    let reply = match carrier
        .send_guarded(
            client,
            db,
            carrier.child(&carrier.child),
            &reserved.stage,
            FollowUp {
                text: &reserved.prompt,
                scoring_only: reserved.scoring_only,
            },
            &system,
            Some(fence),
        )
        .await
        .map_err(SummaryError::split_stop)
    {
        Ok(reply) => reply,
        Err((error, _)) if error.input_deleted() => {
            write(db, |tx, _| {
                revoke_in(tx, &reserved.stage, Some("$.itemsHeldForDeletion"))
            })
            .map_err(|error| error.to_string())?;
            return Ok(Outcome::Skipped("input_deleted"));
        }
        Err((SummaryError::PackChanged, _)) => {
            // The input authority changed before the prompt was dispatched,
            // so nothing reached a model: its items spend no send.
            release_on_pack_change(
                db,
                &reserved.stage,
                &carrier.owner,
                Some("$.itemsHeldForPackChange"),
            )?;
            return Ok(Outcome::Skipped(CHANGED));
        }
        Err((
            SummaryError::Uncertain(_)
            | SummaryError::OutcomeUnknown(_)
            | SummaryError::StoppedBeforeSend,
            _,
        )) => return Ok(Outcome::InFlight),
        Err((SummaryError::Payer(exit), _)) => {
            return Ok(payer_exit(db, &reserved.stage, &job.owner, &exit)?
                .map_or(Outcome::InFlight, Outcome::after_wait));
        }
        Err((error, _)) if error.own_app_cancelled() => {
            revoke_for_account(db, &reserved.stage)?;
            client.child_done(&carrier.child(&carrier.child)).await;
            return Ok(Outcome::Stopped);
        }
        Err((
            SummaryError::AccountWait(wait)
            | SummaryError::NeverRan(wait)
            | SummaryError::PaidThenWait { wait, .. },
            _,
        )) => {
            revoke_for_account(db, &reserved.stage)?;
            return Ok(Outcome::after_wait(wait));
        }
        Err((error, stopped)) => {
            let error = error.to_string();
            // A known failure spends an attempt; facts with attempts left retry later.
            charge_stage(
                db,
                &reserved.stage,
                if stopped {
                    "stopped"
                } else {
                    "stage2_transport"
                },
                "transport_failed",
            )
            .map_err(|error| error.to_string())?;
            client.child_done(&carrier.child(&carrier.child)).await;
            if stopped {
                return Ok(Outcome::Stopped);
            }
            return Ok(Outcome::Failed(format!(
                "the second turn failed to send: {error}"
            )));
        }
    };
    let released = accept_reply(
        db,
        &reserved.stage,
        &carrier,
        &reply,
        &expected,
        reserved.reader_digest.as_deref(),
        reserved.generation,
    )?;
    // Managed checks use separate children, so preserve the runner's early
    // close. App work owns its conversation until the facts are durable.
    if !carrier.app {
        client.child_done(&carrier.child(&carrier.child)).await;
    }
    if released.is_some() {
        // A prompt already reached the runner. Only pre-dispatch changes
        // may rebuild a prompt in this child; the next turn takes these facts.
        return Ok(Outcome::Skipped(RELEASED_ON_PACK_CHANGE));
    }
    let resolver = Resolver {
        client,
        db,
        carrier,
        memory_enabled: job.memory_enabled,
        auto_promote: job.auto_promote,
        authority: job.authority.clone(),
        expected_pack: expected,
        line: crate::memory_line::of_folder_async(
            job.actual_project().and(job.project_root.clone()),
        )
        .await,
    };
    let done = resolver.stage(&reserved.stage).await?;
    if let Err(Stopped::AccountWait(wait)) = done {
        // A fact check met the wait. Facts the reply already resolved stay
        // resolved; the rest go back to retryable with no attempt spent.
        revoke_for_account(db, &reserved.stage)?;
        return Ok(Outcome::after_wait(wait));
    }
    let reserved_left = db
        .with_connection(|conn| still_reserved(conn, &reserved.stage))
        .map_err(|error| error.to_string())?;
    Ok(if done.is_err() || reserved_left > 0 {
        Outcome::InFlight
    } else {
        Outcome::Resolved
    })
}

#[cfg(test)]
#[path = "turn_two_tests.rs"]
mod tests;

#[cfg(any(test, feature = "test-support"))]
#[path = "turn_two_fixture_tests.rs"]
pub mod test_support;

#[cfg(any(test, feature = "test-support"))]
#[path = "turn_two_stop_fixture_tests.rs"]
pub mod stop_fixture;

#[cfg(any(test, feature = "test-support"))]
#[path = "workspace_fixture_tests.rs"]
pub mod workspace_tests;

#[cfg(test)]
#[path = "workspace_tests.rs"]
mod workspace_cases;

#[cfg(test)]
#[path = "profile_tests.rs"]
mod profile_tests;

#[cfg(test)]
#[path = "turn_two_vector_tests.rs"]
mod vector_tests;
