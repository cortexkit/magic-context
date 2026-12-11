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
//! to send, a source that moved since the decision read it, and giving up
//! on a send whose outcome stays unknown. A decision that is malformed,
//! refused by a gate or a check, or abstains leaves its fact pending at
//! once.
//!
//! Differences from the plugin: every call names its model, and the runner
//! reports none back, so the second turn and its checks run on the first
//! turn's model and settings and no reply is matched against a frozen
//! identity. A send whose outcome is unknown is reattached by sending it
//! again under the same send id, which a runner answers with the run it
//! already started.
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
use crate::client::{Child, RunnerClient};
use crate::context_db::ContextDb;
use crate::memory_profile::visibility::{self, Reader};
use crate::module::ProjectStamp;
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
/// How long a send stays open when nothing can reach it.
pub const UNREACHABLE_MAX_AGE_MS: i64 = 24 * 60 * 60 * 1000;
/// How long one send or check may take.
const TIMEOUT: Duration = Duration::from_secs(20 * 60);
/// What a check's child session adds to its parent's.
const CHECK_CHILD: &str = "mc-check";
/// The neighbours a fact is shown at most (`TURN_TWO_NEIGHBOUR_LIMIT`).
const NEIGHBOUR_LIMIT: usize = 3;
const STATUS_RETRY_MS: i64 = 30 * 60 * 1000;
const STATUS_ABANDON_MS: i64 = 6 * 60 * 60 * 1000;

tokio::task_local! {
    static SESSION_STOPS: Arc<Sessions>;
    static STOP_JOB: Arc<MemoryJob>;
    static LIVE_PACK: Live;
    static RECOVERY_FENCE: Option<RecoveryFence>;
}

#[derive(Clone)]
pub(crate) struct RecoveryFence {
    project: ProjectStamp,
    pack_revision: Option<u64>,
}

impl RecoveryFence {
    pub(crate) fn new(project: ProjectStamp, pack: Option<&Live>) -> Self {
        Self {
            project,
            pack_revision: pack.map(|live| live.read().revision),
        }
    }

    fn pack_matches(&self, current: Option<&Current>) -> bool {
        self.pack_revision
            .is_none_or(|revision| current.is_some_and(|pack| pack.revision == revision))
    }
}

/// A Setup or pack update cannot pass the comparison and then win before
/// commit. Always acquire the folder map and live pack before the store.
fn write<T, E: From<rusqlite::Error>>(
    db: &ContextDb,
    apply: impl FnOnce(&Transaction<'_>, Option<&Current>) -> Result<T, E>,
) -> Result<Option<T>, E> {
    write_controlled(db, |tx, current| {
        let result = apply(&tx, current)?;
        tx.commit()?;
        Ok(result)
    })
}

fn write_controlled<T, E: From<rusqlite::Error>>(
    db: &ContextDb,
    apply: impl FnOnce(Transaction<'_>, Option<&Current>) -> Result<T, E>,
) -> Result<Option<T>, E> {
    let live = LIVE_PACK.try_with(Clone::clone).ok();
    let in_scope = |scope_matches: &dyn Fn() -> bool, fence: Option<&RecoveryFence>| {
        let current = live.as_ref().map(Live::read);
        db.with_connection(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            if !scope_matches()
                || fence.is_some_and(|fence| !fence.pack_matches(current.as_deref()))
            {
                return Ok(None);
            }
            apply(tx, current.as_deref()).map(Some)
        })
    };
    let fence = RECOVERY_FENCE.try_with(Clone::clone).ok().flatten();
    match &fence {
        Some(fence) => fence
            .project
            .while_locked(|matches| in_scope(matches, Some(fence))),
        None => in_scope(&|| true, None),
    }
}

fn recovery_current() -> bool {
    RECOVERY_FENCE
        .try_with(|fence| {
            fence.as_ref().is_none_or(|fence| {
                fence.project.while_locked(|matches| {
                    matches()
                        && LIVE_PACK
                            .try_with(|live| fence.pack_matches(Some(&live.read())))
                            .unwrap_or_else(|_| fence.pack_matches(None))
                })
            })
        })
        .unwrap_or(true)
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
    if generation != visibility::generation() {
        return false;
    }
    live.map(|live| {
        let current = live.read();
        current.refusal(expected).is_none() && current.reader_digest.as_deref() == reader_digest
    })
    .unwrap_or(true)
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

fn record_transport(db: &ContextDb, stage: &str, send: &str, submission: Option<&str>) -> bool {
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

fn log_drop(session: &str, facts: usize, reason: &str) {
    tracing::info!(%session, fact_count = %facts, %reason, "ck-mc: turn two: dropped held facts");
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
    pub(crate) fn own_agent(&self) -> Option<&str> {
        self.authority.as_ref()?.staged_agent(&self.project)
    }

    pub(crate) fn actual_project(&self) -> Option<String> {
        (!crate::memory_levels::is_agent_staging_key(&self.project)).then(|| self.project.clone())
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
    /// An account refused this decision. The revoked stage's facts wait for
    /// the next summary's child, but the next summary can select at once.
    Requeued,
    /// The stage is revoked without spending an attempt, and the owning
    /// session needs to honor a wait before resuming work.
    AccountWait(AccountWait),
    Failed(String),
}

impl Outcome {
    fn after_wait(wait: AccountWait) -> Self {
        if wait.refusal.is_some() {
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
struct Carrier {
    runner: String,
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
    telemetry: Option<crate::summary::telemetry::Record>,
}

impl Carrier {
    fn owner_key(&self) -> SessionRef {
        SessionRef::new(
            self.runner.clone(),
            self.harness.clone(),
            self.owner.clone(),
        )
    }

    fn of(job: &Job) -> Self {
        Self {
            runner: job.owner.runner.clone(),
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
            telemetry: job.continuation.telemetry.clone(),
        }
    }

    /// The carrier name stored on stage rows: ck-mc and the runner.
    fn name(&self) -> String {
        format!("ck-mc:{}", self.runner)
    }

    fn child(&self, session: &str) -> Child {
        Child {
            session: SessionRef::new(self.runner.clone(), self.child_harness.clone(), session),
            project_root: self.project_root.clone(),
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
        model
    }

    fn counter(&self) -> crate::count::Counter {
        crate::count::Counter::for_model(Some(&format!(
            "{}/{}",
            self.model.provider, self.model.model
        )))
    }

    /// The carrier a stage row and its request name, for recovery. Whether
    /// its check children are kept is the recovering job's current choice:
    /// stage rows don't record it.
    fn from_stage(row: &StageRow, project_root: Option<String>, keep_child: bool) -> Option<Self> {
        let runner = row.carrier.strip_prefix("ck-mc:")?.to_owned();
        let model = &row.request["model"];
        let mut chosen = ModelRef::new(
            model["provider"].as_str()?.to_owned(),
            model["model"].as_str()?.to_owned(),
        );
        chosen.variant = model["variant"].as_str().map(str::to_owned);
        Some(Self {
            runner,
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
        self.send_guarded(client, db, child, send_id, prompt, system, None)
            .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn send_guarded<'a, C: RunnerClient>(
        &self,
        client: &C,
        db: &ContextDb,
        child: &str,
        send_id: &str,
        prompt: impl Into<FollowUp<'a>> + Send,
        system: &str,
        fence: Option<run::SendFence<'_>>,
    ) -> Result<run::Reply, SummaryError> {
        use cortexkit_role_routing::report::Outcome as RouteOutcome;
        let prompt = prompt.into();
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
            creates_child: child != self.child,
            keep_child: self.keep_child,
            cache_ttl: cortexkit_role_llm_runner::cache::Ttl::Short,
            plan: None,
            send: if child == self.child {
                SendKind::TurnTwo
            } else {
                SendKind::FactCheck
            },
            attribution: Some(crate::attribution::Attribution {
                db,
                purpose: &purpose,
            }),
        };
        let mut usage: Option<StepUsage> = None;
        let result = if let Some(telemetry) = &self.telemetry {
            use crate::summary::telemetry::{summary_error_class, Pass};
            let mut observed = run::ObservedSend::default();
            let result = run::send_and_wait_guarded(
                client,
                &self.child(child),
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
                &self.child(child),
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
            .filter(|_| !matches!(&result, Err(error) if matches!(error.bookkeeping(), SummaryError::Uncertain(_))))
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
struct FactRow {
    id: i64,
    project: String,
    publication: String,
    category: String,
    content: String,
    anchor_known: bool,
    attempts: i64,
}

const FACT_COLUMNS: &str =
    "f.id, f.project_path, f.publication_id, f.category, f.content, f.anchor_known, f.fact_attempts";

fn fact_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<FactRow> {
    Ok(FactRow {
        id: row.get(0)?,
        project: row.get(1)?,
        publication: row.get(2)?,
        category: row.get(3)?,
        content: row.get(4)?,
        anchor_known: row.get::<_, i64>(5)? == 1,
        attempts: row.get(6)?,
    })
}

/// Every `retryable` fact of this publication, then at most
/// [`RETRY_BACKLOG_PER_RUN`] of earlier committed publications of the
/// project, oldest first. Only facts under one of `categories`' fact
/// categories are taken: a fact belongs to the profile whose summarizer
/// extracted it, and the rest of the project's backlog stays as it is for a
/// session whose profile has its category.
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
    let mut facts: Vec<FactRow> = conn
        .prepare_cached(&format!(
            "SELECT {FACT_COLUMNS} FROM memory_pending_facts f
             WHERE f.project_path = ?1 AND f.publication_id = ?2 AND f.state = 'retryable'
               AND f.category IN (SELECT value FROM json_each(?3))
                AND f.id NOT IN (SELECT value FROM json_each(?4))
                AND (?5 IS NULL OR EXISTS (SELECT 1 FROM memory_stage_attempts s
                    WHERE s.project_path = f.project_path AND s.publication_id = f.publication_id
                      AND s.stage = 'turn_one' AND s.state = 'published'
                      AND json_extract(s.request_json, '$.agentMemoryOwner') = ?5))
              ORDER BY f.id"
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
               AND NOT {closed}
             ORDER BY p.commit_order, f.id LIMIT ?3",
            // A fact of a chat a retire closed is never sent to the model.
            closed = crate::retire::rows::closed_sql("p.source_session_id"),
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
            ],
            fact_row,
        )?
        .collect::<Result<_, _>>()?;
    facts.extend(backlog);
    Ok(facts)
}

/// A fact's stored evidence blocks with their source session, oldest first.
pub(crate) fn fact_blocks(
    conn: &Connection,
    fact: i64,
) -> rusqlite::Result<Vec<(String, EvidenceBlock)>> {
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
                if let std::borrow::Cow::Owned(cleaned) = crate::pre_user::without_normalized_hint(part) {
                    *part = cleaned;
                }
            }
            joined_text = crate::pre_user::without_normalized_hint(&joined_text).into_owned();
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
            (!crate::memory_levels::is_agent_staging_key(project)).then_some(project),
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

/// A fact's neighbouring memories by words and, with an embedding, by
/// meaning (`retrieveTurnTwoNeighbours`). The flag is true when meaning
/// played no part. With `workspace`, the workspace's memories are
/// candidates too, and the candidate list grows by one share so the
/// project's own candidates keep the room they have without it.
fn neighbours(
    conn: &Connection,
    lexical_source: &Connection,
    job: &Job,
    workspace: Option<&str>,
    fact: &str,
    query: Option<(&[f32], &str)>,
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
    let mut semantic: Vec<i64> = Vec::new();
    let mut scores = BTreeMap::new();
    if let Some((vector, model)) = query {
        let mut stored: Vec<(i64, Vec<f32>)> = if let Some(agent) = agent {
            owner_vectors(conn, "agent", agent, model, reader)
        } else {
            crate::search::sources::memory_vectors(conn, project, model, reader)
                .into_iter()
                .collect()
        };
        if let Some(workspace) = workspace {
            stored.extend(owner_vectors(conn, "workspace", workspace, model, reader));
        }
        let mut scored: Vec<(i64, f64)> = stored
            .iter()
            .filter(|(_, stored)| stored.len() == vector.len())
            .map(|(id, stored)| (*id, crate::embedding::similarity(vector, stored)))
            .collect();
        scored.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
        for (id, score) in scored {
            scores.insert(id, score);
            semantic.push(id);
        }
    }
    let cap = NEIGHBOUR_SHORTLIST_CAP * if workspace.is_some() { 3 } else { 2 };
    let mut ordered: Vec<i64> = Vec::new();
    for id in lexical {
        if ordered.len() < cap && !ordered.contains(&id) {
            ordered.push(id);
        }
    }
    for id in &semantic {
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
    Ok((
        rank_neighbours(fact, candidates, &scores),
        semantic.is_empty(),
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
    conn.prepare_cached(&format!(
        "SELECT i.enqueue_sequence FROM memory_classification_items i
         JOIN memories m ON m.id = i.memory_id
            AND m.level = 'project' AND m.owner_id = i.project_path
         WHERE i.project_path = ?1 AND i.state = 'pending' AND i.excerpt IS NOT NULL
            AND i.enqueue_sequence <= ?2 AND {ITEM_SENDS} < ?3
            AND mc_memory_visible(m.category, m.sensitive, ?4)
         ORDER BY i.enqueue_sequence"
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
fn record_scores(conn: &Connection, sent: &[i64], scores: &[Score]) -> rusqlite::Result<usize> {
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
struct StageRow {
    project: String,
    session: String,
    harness: String,
    carrier: String,
    child: Option<String>,
    started_at: i64,
    request: Value,
    reply: Option<Value>,
    state: String,
    publication: String,
}

fn stage_row(conn: &Connection, key: &str) -> rusqlite::Result<Option<StageRow>> {
    conn.query_row(
        "SELECT project_path, session_id, harness, carrier, child_session_id, started_at, request_json, reply_json, state, publication_id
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
                publication: row.get(9)?,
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
    db.with_connection(|conn| {
        conn.prepare_cached(&format!(
            "SELECT {FACT_COLUMNS} FROM memory_pending_facts f
             WHERE f.state = 'in_flight' AND f.reserved_stage_key = ?1 ORDER BY f.id"
        ))?
        .query_map(params![stage], fact_row)?
        .collect::<Result<Vec<_>, _>>()
    })
    .map_err(|error| error.to_string())
}

/// Charge every fact `stage` still reserves one attempt and move the stage
/// to `state`, in one transaction (`consumeStageAttempts`). False when the
/// stage was no longer open.
fn charge_stage(db: &ContextDb, stage: &str, reason: &str, state: &str) -> rusqlite::Result<bool> {
    write(db, |tx, _| charge_stage_in(tx, stage, reason, state)).map(Option::unwrap_or_default)
}

fn charge_stage_in(
    tx: &Transaction<'_>,
    stage: &str,
    reason: &str,
    state: &str,
) -> rusqlite::Result<bool> {
    let open: Option<i64> = tx
        .query_row(
            "SELECT 1 FROM memory_stage_attempts WHERE stage_key = ?1 AND state IN ('reserved', 'sending', 'replied')",
            params![stage],
            |row| row.get(0),
        )
        .optional()?;
    if open.is_none() {
        return Ok(false);
    }
    let facts: Vec<(i64, String)> = tx
        .prepare_cached(
            "SELECT id, project_path FROM memory_pending_facts WHERE state = 'in_flight' AND reserved_stage_key = ?1",
        )?
        .query_map(params![stage], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<Result<_, _>>()?;
    for (fact, project) in facts {
        applier::charge(
            tx,
            &json!([stage, fact, reason]).to_string(),
            &project,
            fact,
            reason,
        )?;
    }
    tx.execute(
        "UPDATE memory_stage_attempts SET state = ?2 WHERE stage_key = ?1 AND state IN ('reserved', 'sending', 'replied')",
        params![stage, state],
    )?;
    // A retired session's material it held is gone: its copies go too.
    crate::retire::scrub::after_close(tx, stage)?;
    Ok(true)
}

/// The checks a reply goes through before it is consumed, and the revoke
/// it leads to, for the retire's tests: a stage that lost a retired
/// session's fact is revoked uncharged.
#[cfg(test)]
pub(crate) fn consume_check_for_tests(
    conn: &mut Connection,
    stage: &str,
) -> rusqlite::Result<bool> {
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
        "UPDATE memory_stage_attempts SET state = 'revoked' WHERE stage_key = ?1 AND state IN ('reserved', 'sending', 'replied')",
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
    crate::retire::scrub::after_close(tx, stage)?;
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
struct Resolver<'a, C> {
    client: Option<&'a C>,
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
enum Stopped {
    Session,
    /// Upkeep has no runner, and this decision needs a check with no saved reply.
    NeedsRunner,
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
    /// Hold the current authority only across the database decision. The
    /// runner's send and any narrow checks can outlive a project pack.
    fn admit_fact(
        &self,
        fact: &FactRow,
        reservation: &Reservation,
        key: &str,
        apply: impl FnOnce(
            &Transaction<'_>,
            Option<&crate::memory_levels::Authority>,
            &Reader,
        ) -> Result<applier::Receipt, applier::Error>,
    ) -> Result<Option<applier::Receipt>, String> {
        write(self.db, |tx, current| {
            if let Some(reason) = current.and_then(|pack| pack.refusal(&self.expected_pack)) {
                return self.reject_pack(tx, fact, reservation, key, reason);
            }
            let fallback = Reader::default();
            apply(
                tx,
                current.map_or(self.authority.as_ref(), |pack| pack.authority.as_ref()),
                current.map_or(&fallback, |pack| &pack.reader),
            )
        })
        .map_err(|error| error.to_string())
    }

    fn reject_pack(
        &self,
        tx: &Transaction<'_>,
        fact: &FactRow,
        reservation: &Reservation,
        key: &str,
        reason: &'static str,
    ) -> Result<applier::Receipt, applier::Error> {
        let receipt = applier::resolve(
            tx,
            key,
            &fact.project,
            fact.id,
            Some(reservation),
            "turn_two",
            Resolution::Pending,
            reason,
            None,
            None,
        )?;
        if receipt.reason == reason {
            if let Some(telemetry) = &self.carrier.telemetry {
                telemetry.pack_rejected(reason, 1);
            }
        }
        Ok(receipt)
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
        write(self.db, |tx, _| {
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

    /// Resolve every fact of a replied stage from its recorded reply
    /// (`resolveStage`). `Err` when it stopped: a check's outcome is unknown,
    /// or a check met an account wait.
    async fn stage(&self, stage: &str) -> Result<Result<(), Stopped>, String> {
        let row = self
            .db
            .with_connection(|conn| stage_row(conn, stage))
            .map_err(|error| error.to_string())?;
        let Some(row) = row.filter(|row| row.reply.is_some()) else {
            return Ok(Ok(()));
        };
        let reply = row.reply.clone().unwrap_or_default();
        let replied: bool = self
            .db
            .with_connection(|conn| {
                conn.query_row(
                    "SELECT EXISTS(SELECT 1 FROM memory_stage_attempts WHERE stage_key = ?1 AND state = 'replied')",
                    params![stage],
                    |row| row.get(0),
                )
            })
            .map_err(|error| error.to_string())?;
        if !replied {
            return Ok(Ok(()));
        }
        let intact = self
            .db
            .with_connection(|conn| reservations_intact(conn, stage, &row.request))
            .map_err(|error| error.to_string())?;
        if !intact {
            write(self.db, |tx, _| revoke_in(tx, stage, None))
                .map_err(|error| error.to_string())?;
            return Ok(Ok(()));
        }
        let sent = sent_attempts(&row.request);
        let items = sent_items(&row.request);
        // The workspace whose rule and memories the request showed, if any.
        let workspace = row.request["workspace"].as_str();
        let parsed = envelope::parse(
            reply["text"].as_str().unwrap_or(""),
            reply["lengthCapped"].as_bool().unwrap_or(false),
            false,
        );
        let envelope = match parsed {
            Ok(envelope) => envelope,
            Err(refusal) => {
                charge_stage(
                    self.db,
                    stage,
                    &format!("envelope_{}", refusal.as_str()),
                    "envelope_failed",
                )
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
            tracing::info!(extra_ids = ?extra, "ck-mc: turn two: ignored extra fact ids");
        }
        let facts = reserved_facts(self.db, stage)?;
        let mut needs_runner = Vec::new();
        // Apply independent decisions before asking the runner to check a revision.
        for fact in facts {
            if stop_session::stopping() {
                return Ok(Err(Stopped::Session));
            }
            let attempts = sent.get(&fact.id).copied().unwrap_or(fact.attempts);
            let reservation = self.reservation(&fact, stage, attempts);
            match self
                .fact(
                    &fact,
                    envelope.decisions.get(&fact.id),
                    &reservation,
                    stage,
                    workspace,
                    false,
                )
                .await?
            {
                Ok(()) => {}
                Err(Stopped::NeedsRunner) => needs_runner.push((fact, reservation)),
                Err(stopped) => return Ok(Err(stopped)),
            }
        }
        let settled = self.finish(stage, &row, &items, &envelope.scores)?;
        if settled || needs_runner.is_empty() {
            return Ok(Ok(()));
        }
        if self.client.is_none() {
            return Ok(Err(Stopped::NeedsRunner));
        }
        for (fact, reservation) in needs_runner {
            if !recovery_current() || stop_session::stopping() {
                return Ok(Err(Stopped::Session));
            }
            if let Err(stopped) = self
                .fact(
                    &fact,
                    envelope.decisions.get(&fact.id),
                    &reservation,
                    stage,
                    workspace,
                    true,
                )
                .await?
            {
                return Ok(Err(stopped));
            }
        }
        self.finish(stage, &row, &[], &[])?;
        Ok(Ok(()))
    }

    fn finish(
        &self,
        stage: &str,
        row: &StageRow,
        items: &[i64],
        scores: &[Score],
    ) -> Result<bool, String> {
        write(self.db, |tx, current| -> rusqlite::Result<bool> {
                let open: Option<i64> = tx
                    .query_row(
                        "SELECT 1 FROM memory_stage_attempts WHERE stage_key = ?1 AND state = 'replied'",
                        params![stage],
                        |row| row.get(0),
                    )
                    .optional()?;
                if open.is_none() {
                    return Ok(true);
                }
                if !reservations_intact(tx, stage, &row.request)? {
                    revoke_in(tx, stage, None)?;
                    return Ok(true);
                }
                if !scores.is_empty() && current.is_none_or(|pack| pack.refusal(&self.expected_pack).is_none()) {
                    record_scores(tx, items, scores)?;
                }
                if still_reserved(tx, stage)? == 0 {
                    tx.execute(
                        "UPDATE memory_stage_attempts SET state = 'resolved' WHERE stage_key = ?1 AND state = 'replied'",
                        params![stage],
                    )?;
                    // A retired session's material it held is gone: its
                    // copies go too.
                    crate::retire::scrub::after_close(tx, stage)?;
                    return Ok(true);
                }
                Ok(false)
            })
            .map(|wrote| wrote.unwrap_or(true))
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
        run_checks: bool,
    ) -> Result<Result<(), Stopped>, String> {
        let attempts = reservation.attempts;
        if LIVE_PACK
            .try_with(|live| live.read().refusal(&self.expected_pack).is_some())
            .ok()
            .unwrap_or(false)
        {
            let key = decision_key(&fact.project, fact.id, attempts, None, stage);
            write(self.db, |tx, current| {
                current
                    .and_then(|pack| pack.refusal(&self.expected_pack))
                    .map(|reason| self.reject_pack(tx, fact, reservation, &key, reason))
                    .transpose()
            })
            .map_err(|error| error.to_string())?;
            return Ok(Ok(()));
        }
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
                tracing::info!(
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
                let session = self
                    .db
                    .with_connection(|conn| publication_session(conn, &fact.publication))
                    .map_err(|error| error.to_string())?;
                let content = if conflict {
                    fact.content.clone()
                } else {
                    envelope::apply_decided_prefix(&fact.content, decision.decided)
                };
                let receipt =
                    self.admit_fact(fact, reservation, &key, |conn, authority, reader| {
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
                self.revision(fact, reservation, &key, decision, workspace, run_checks)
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
                tracing::info!(fact_id = %fact.id, reason = %why, "ck-mc: turn two: a fact asked to be stored for the workspace, but it is stored for its Alfonso");
            } else {
                tracing::info!(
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
        self.db
            .with_connection(|conn| {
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
            .map_err(|error| error.to_string())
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
            return self.resolve_fact(|tx| {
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
        let blocks = self
            .db
            .with_connection(|conn| fact_blocks(conn, fact.id))
            .map_err(|error| error.to_string())?;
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
        self.resolve_fact(|tx| {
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
        apply: impl FnOnce(&Transaction<'_>) -> Result<applier::Receipt, applier::Error>,
    ) -> Result<(), String> {
        write(self.db, |tx, _| apply(tx))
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
        let sources = self
            .db
            .with_connection(|conn| applier::sources(conn, &expected, Some(&reader)))
            .map_err(|error| error.to_string())?;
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
        let existing = self
            .db
            .with_connection(|conn| applier::read_receipt(conn, key))
            .map_err(|error| error.to_string())?;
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
            .db
            .with_connection(|conn| fact_blocks(conn, fact.id))
            .map_err(|error| error.to_string())?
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
        run_checks: bool,
    ) -> Result<Result<(), Stopped>, String> {
        let failed = |revision: &Revision, reason: &str, retryable: bool| {
            self.resolve_fact(|tx| {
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
            match self.check(key, check, run_checks).await? {
                Err(stopped) => return Ok(Err(stopped)),
                Ok(Err((reason, retryable))) => return failed(&revision, &reason, retryable),
                Ok(Ok(())) => {}
            }
        }
        self.admit_fact(fact, reservation, key, |conn, authority, reader| {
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
    async fn check(
        &self,
        decision_key: &str,
        check: &Check,
        run_check: bool,
    ) -> Result<Result<Result<(), (String, bool)>, Stopped>, String> {
        let model = self.carrier.model_json();
        let key = gates::check_key(decision_key, check, &model);
        let system = check.kind.system();
        let stored: Option<Option<String>> = self
            .db
            .with_connection(|conn| {
                conn.query_row(
                    "SELECT reply_json FROM memory_check_attempts WHERE check_key = ?1",
                    params![key],
                    |row| row.get(0),
                )
                .optional()
            })
            .map_err(|error| error.to_string())?;
        let reply: Value = match stored {
            Some(Some(json)) => serde_json::from_str(&json).unwrap_or(Value::Null),
            _ => {
                let Some(client) = self.client.filter(|_| run_check) else {
                    return Ok(Err(Stopped::NeedsRunner));
                };
                if stop_session::stopping() {
                    return Ok(Err(Stopped::Session));
                }
                if stored.is_none() {
                    let operand_ids = gates::expected_ids(check);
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
                                    json!({"kind": check.kind.name(), "prompt": gates::render_input(check)}).to_string(),
                                    crate::memory_writes::now_ms(),
                                ],
                            )
                        })
                        .map_err(|error| error.to_string())?;
                }
                let child = format!("{}:{CHECK_CHILD}:{}", self.carrier.owner, &key[..16]);
                let Ok((_, reader_digest)) = reader_for_send(&self.expected_pack) else {
                    return Ok(Err(Stopped::Session));
                };
                let generation = visibility::generation();
                let authorize =
                    dispatch_check(self.expected_pack.clone(), reader_digest, generation);
                match self
                    .carrier
                    .send_guarded(
                        client,
                        self.db,
                        &child,
                        &key,
                        gates::render_input(check).as_str(),
                        &system,
                        Some(run::SendFence::new(authorize)),
                    )
                    .await
                    .map_err(SummaryError::split_stop)
                {
                    Ok(reply) => {
                        let reply = json!({
                            "verdicts": if reply.length_capped { Vec::new() } else { gates::parse_verdicts(&reply.text) },
                            "lengthCapped": reply.length_capped,
                        });
                        self.db
                            .with_connection(|conn| {
                                let tx = conn.transaction()?;
                                tx.execute(
                                    "UPDATE memory_check_attempts SET reply_json = ?2, state = 'resolved' WHERE check_key = ?1",
                                    params![key, reply.to_string()],
                                )?;
                                // A retired chat's fact it decided is gone:
                                // its copies of that chat's text go too.
                                crate::retire::scrub::check_closed(&tx, &key)?;
                                tx.commit()
                            })
                            .map_err(|error| error.to_string())?;
                        reply
                    }
                    Err((SummaryError::Uncertain(_), by_stop)) => {
                        return Ok(Err(Stopped::Unknown { by_stop }))
                    }
                    Err((SummaryError::StoppedBeforeSend | SummaryError::PackChanged, _)) => {
                        return Ok(Err(Stopped::Session));
                    }
                    // Nothing reached a model. The ledger row only guards
                    // against sending the check twice, so it goes; the stage
                    // that asked for the check is revoked by the caller, and
                    // a later second turn decides its facts afresh.
                    Err((SummaryError::AccountWait(wait) | SummaryError::NeverRan(wait), _)) => {
                        self.db
                            .with_connection(|conn| {
                                conn.execute(
                                    "DELETE FROM memory_check_attempts WHERE check_key = ?1 AND reply_json IS NULL",
                                    params![key],
                                )
                            })
                            .map_err(|error| error.to_string())?;
                        return Ok(Err(Stopped::AccountWait(wait)));
                    }
                    Err((error, by_stop)) => {
                        if !by_stop {
                            tracing::warn!(%error, "ck-mc: turn two: check failed to send");
                        }
                        self.db
                            .with_connection(|conn| {
                                let tx = conn.transaction()?;
                                tx.execute(
                                    "UPDATE memory_check_attempts SET state = 'transport_failed' WHERE check_key = ?1",
                                    params![key],
                                )?;
                                crate::retire::scrub::check_closed(&tx, &key)?;
                                tx.commit()
                            })
                            .map_err(|error| error.to_string())?;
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
pub(in crate::summary) struct Reserved {
    pub(in crate::summary) stage: String,
    facts: Vec<i64>,
    pub(in crate::summary) prompt: String,
    scoring_only: bool,
    reader_digest: Option<String>,
    generation: u64,
}

fn close_rebuilt(conn: &Connection, source: &str) -> rusqlite::Result<usize> {
    let dropped = discard_facts(conn, source, "rebuild_does_not_fit")?;
    conn.execute(
        "UPDATE memory_stage_attempts SET state = 'revoked' WHERE stage_key = ?1",
        [source],
    )?;
    crate::retire::scrub::after_close(conn, source)?;
    Ok(dropped)
}

struct Rebuild<'a> {
    source: &'a str,
    token_limit: Option<u64>,
    token_family: Option<&'a str>,
}

impl Rebuild<'_> {
    fn fits(&self, prompt: &str) -> bool {
        prompt.encode_utf16().count() <= PROMPT_MAX
            && self.token_limit.is_none_or(|limit| {
                let tokens = match self.token_family {
                    Some(name) => cortexkit_tokens::Family::from_token_family(name)
                        .filter(|(family, revision)| {
                            family.revision() == *revision && family.is_built()
                        })
                        .and_then(|(family, _)| cortexkit_tokens::count(family, prompt)),
                    None => Some(mc_tokenizer::estimate_tokens(prompt) as u64),
                };
                tokens.is_some_and(|tokens| tokens <= limit)
            })
    }
}

/// Reserve the facts and store the stage, its classification watermark and
/// its request in one transaction before anything is sent; a fact another
/// send reserved meanwhile is left out. `None` when nothing is left to send.
#[allow(clippy::too_many_arguments)]
fn reserve(
    tx: Transaction<'_>,
    job: &Job,
    carrier: &Carrier,
    facts: &[FactRow],
    prompt_facts: &BTreeMap<i64, PromptFact>,
    lexical_only: bool,
    rule: Option<&Rule>,
    reader: &Reader,
    stamp: (Option<String>, u64),
    rebuild: Option<&Rebuild<'_>>,
) -> rusqlite::Result<Option<Reserved>> {
    if let Some(rebuild) = rebuild {
        let Some(row) = stage_row(&tx, rebuild.source)? else {
            return Ok(None);
        };
        if !is_ready(&row) || !reservations_intact(&tx, rebuild.source, &row.request)? {
            return Ok(None);
        }
    }
    let publication = &job.continuation.publication_id;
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
    let items = if rebuild.is_some() || job.own_agent().is_some() {
        Vec::new()
    } else {
        due_items(&tx, &job.project, watermark, reader)?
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
    if rebuild.is_some() && facts.iter().any(|fact| resting.contains(&fact.id)) {
        return Ok(None);
    }
    for fact in facts {
        if resting.contains(&fact.id) {
            continue;
        }
        let reserved = if let Some(rebuild) = rebuild {
            tx.execute("UPDATE memory_pending_facts SET reserved_stage_key = ?1 WHERE id = ?2 AND state = 'in_flight' AND reserved_stage_key = ?3",
                params![stage, fact.id, rebuild.source])?
        } else {
            tx.execute("UPDATE memory_pending_facts SET state = 'in_flight', reserved_stage_key = ?1 WHERE id = ?2 AND state = 'retryable'",
                params![stage, fact.id])?
        };
        if reserved == 1 {
            available.push(fact);
        }
    }
    let item_views = prompt_items(&tx, &items, reader)?;
    let prompt_facts = available
        .iter()
        .map(|fact| prompt_facts[&fact.id].clone())
        .collect::<Vec<_>>();
    let workspace_rule = rule.map(|rule| &rule.text);
    let fitted = if let Some(rebuild) = rebuild {
        // The original prompt ordered the facts before any restart. Use a
        // prefix of that order, even when re-reading neighbors costs more.
        let mut chosen = prompt_facts;
        let total = chosen.len();
        loop {
            let deferred = (total - chosen.len(), 0);
            let prompt = envelope::build_prompt(
                &job.continuation.prompts,
                &chosen,
                &[],
                lexical_only,
                deferred,
                workspace_rule,
            );
            if chosen.is_empty() || rebuild.fits(&prompt) {
                break envelope::Fitted {
                    facts: chosen,
                    items: Vec::new(),
                    deferred,
                    prompt,
                };
            }
            chosen.pop();
        }
    } else {
        envelope::fit(
            &job.continuation.prompts,
            &prompt_facts,
            &item_views,
            lexical_only,
            PROMPT_MAX,
            workspace_rule,
        )
    };
    if rebuild.is_none()
        && job
            .continuation
            .history
            .is_some_and(|history| !history.admits(job.continuation.output_tokens, &fitted.prompt))
    {
        // Neither the facts nor the scored items reached a model. Roll
        // back their reservations and leave them for a later publication.
        return Ok(None);
    }
    let selected: BTreeSet<i64> = fitted.facts.iter().map(|fact| fact.fact_id).collect();
    let mut dropped = 0;
    for fact in &available {
        if !selected.contains(&fact.id) {
            if let Some(rebuild) = rebuild {
                tx.execute("UPDATE memory_pending_facts SET reserved_stage_key = ?3 WHERE id = ?1 AND reserved_stage_key = ?2",
                    params![fact.id, stage, rebuild.source])?;
            } else {
                tx.execute(
                "UPDATE memory_pending_facts SET state = 'retryable', reserved_stage_key = NULL WHERE id = ?1 AND reserved_stage_key = ?2",
                params![fact.id, stage],
            )?;
            }
        }
    }
    if let Some(rebuild) = rebuild {
        dropped = close_rebuilt(&tx, rebuild.source)?;
    }
    if selected.is_empty() && fitted.items.is_empty() {
        tx.execute(
            "DELETE FROM memory_stage_attempts WHERE stage_key = ?1",
            params![stage],
        )?;
        tx.commit()?;
        if dropped != 0 {
            log_drop(&carrier.owner, dropped, "rebuild_does_not_fit");
        }
        return Ok(None);
    }
    if rebuild.is_none() && fitted.deferred != (0, 0) {
        tracing::info!(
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
        "factOrder": fitted.facts.iter().map(|fact| fact.fact_id).collect::<Vec<_>>(),
        "promptTokenLimit": rebuild.map_or_else(|| job.continuation.history.map(|window| window.prompt_token_limit(carrier.output_tokens)), |rebuild| rebuild.token_limit),
        "promptTokenFamily": rebuild.map_or_else(|| job.continuation.history.and_then(|window| window.window.counter.family()).map(|family| family.token_family()), |rebuild| rebuild.token_family.map(str::to_owned)),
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
    // The memory pack (the package that declares the categories and prompts
    // a session writes memories with) this session's categories come from:
    // the stage was built from its prompts, so only a session of the same
    // pack may recover it.
    request[PACK_NAME] = json!(crate::memory_levels::categories(job.authority.as_ref()).pack());
    request[PACK_DIGEST] = json!(job.continuation.prompts.digest);
    request[READER_DIGEST] = json!(stamp.0);
    request["visibilityProcess"] = json!(visibility::process_token());
    request["visibilityGeneration"] = json!(stamp.1);
    tx.execute(
        "UPDATE memory_stage_attempts SET request_json = ?2 WHERE stage_key = ?1",
        params![stage, request.to_string()],
    )?;
    tx.commit()?;
    if dropped != 0 {
        log_drop(&carrier.owner, dropped, "rebuild_does_not_fit");
    }
    Ok(Some(Reserved {
        stage,
        scoring_only: selected.is_empty(),
        facts: selected.into_iter().collect(),
        prompt: fitted.prompt,
        reader_digest: stamp.0,
        generation: stamp.1,
    }))
}

fn record_reply(
    conn: &Connection,
    stage: &str,
    carrier: &Carrier,
    reply: &run::Reply,
) -> rusqlite::Result<()> {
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

/// Recover this chat's open second turns no job is working on. A recorded
/// reply can be applied without sending. A send whose recorded reader or
/// process changed consults the child ledger. Legacy stages without those
/// records and same-process stages may replay a send under its original ID.
///
/// A send that meets an account wait revokes its stage and stops the
/// recovery: every other stage would ask the same runner for the same
/// accounts. The wait is returned.
async fn recover<C: RunnerClient>(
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
                 ORDER BY started_at, stage_key",
            )?
            .query_map(params![job.project, STAGE, format!("ck-mc:{}", job.owner.runner), job.owner.harness, job.owner.session, job.own_agent()], |row| row.get(0))?
            .collect::<Result<Vec<_>, _>>()
        })
        .map_err(|error| error.to_string())?;
    for stage in stages {
        let Some(_working) = Working::claim(db, &stage) else {
            continue;
        };
        let recovery = async {
            if let Some(wait) = recover_one(client, db, job, &stage).await? {
                return Ok(Some(wait));
            }
            match rebuild_ready(client, db, job, &stage).await? {
                Outcome::AccountWait(wait) => Ok(Some(wait)),
                _ => Ok(None),
            }
        };
        match recovery.await {
            Ok(None) => continue,
            Ok(Some(wait)) => return Ok(Some(wait)),
            Err(Unrecovered::Unverified(error)) => {
                tracing::warn!(%stage, %error, "ck-mc: turn two: recovering a stage failed");
            }
            Err(Unrecovered::Failed(error)) => {
                tracing::warn!(%stage, %error, "ck-mc: turn two: recovering a stage failed");
                let given_up = write(db, |tx, _| -> rusqlite::Result<bool> {
                    if count_visit(tx, &stage)? >= UNKNOWN_MAX_VISITS {
                        return charge_stage_in(tx, &stage, "recovery_error", "expired");
                    }
                    Ok(false)
                })
                .ok()
                .flatten()
                .unwrap_or(false);
                if given_up {
                    tracing::warn!(%stage, "ck-mc: turn two: gave up a stage (recovery_error)");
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

fn discard_facts(conn: &Connection, stage: &str, reason: &str) -> rusqlite::Result<usize> {
    conn.execute(
        "UPDATE memory_pending_facts SET state = 'decided_pending', reason = ?2, reserved_stage_key = NULL
         WHERE reserved_stage_key = ?1 AND state = 'in_flight'",
        params![stage, reason],
    )
}

fn discard_stage(db: &ContextDb, stage: &str, session: &str, reason: &str) -> Result<bool, String> {
    let discarded = write(db, |tx, _| {
        let changed = tx.execute(
            "UPDATE memory_stage_attempts SET state = 'abandoned'
             WHERE stage_key = ?1 AND state IN ('reserved', 'sending', 'replied')",
            [stage],
        )?;
        if changed == 0 {
            return Ok::<_, rusqlite::Error>(None);
        }
        let facts = discard_facts(tx, stage, reason)?;
        crate::retire::scrub::after_close(tx, stage)?;
        Ok(Some(facts))
    })
    .map_err(|error| error.to_string())?;
    if let Some(facts) = discarded.flatten() {
        log_drop(session, facts, reason);
        return Ok(true);
    }
    Ok(false)
}

pub(crate) enum UpkeepAuthority {
    Live(Live),
    CompiledCoding,
    Unavailable,
}

pub(crate) struct UpkeepContext {
    pub authority: UpkeepAuthority,
    pub root: Option<String>,
    pub memory_enabled: bool,
    pub auto_promote: bool,
    /// Keep a move from cutting the session while upkeep settles its stage.
    pub running: crate::agent_data::busy::RunGuard,
    pub fence: RecoveryFence,
}

/// Visit unfinished second turns even when none of their chats are active.
/// Share the stage claim with activity recovery so the two cannot settle the
/// same reservations concurrently. Upkeep has no runner to send or read with.
pub(crate) async fn sweep<C: RunnerClient>(
    db: &ContextDb,
    now: i64,
    sessions: Arc<Sessions>,
    context: impl Fn(&SessionRef, &str) -> Option<UpkeepContext>,
) -> Result<(), String> {
    let stages: Vec<(String, String)> = db
        .with_connection(|conn| {
            conn.prepare_cached(
                "SELECT stage_key, project_path FROM memory_stage_attempts
                 WHERE stage = ?1 AND carrier LIKE 'ck-mc:%' AND state IN ('reserved', 'sending', 'replied')
                 ORDER BY started_at, stage_key",
            )?
            .query_map([STAGE], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<_>>()
        })
        .map_err(|error| error.to_string())?;
    SESSION_STOPS
        .scope(sessions, async {
            let mut first_error = None;
            for (stage, project) in stages {
                if crate::memory_levels::is_agent_staging_key(&project) {
                    continue;
                }
                match db.with_connection(|conn| stage_row(conn, &stage)) {
                    Ok(Some(row)) if upkeep_eligible(&row) => {}
                    Ok(_) => continue,
                    Err(error) => {
                        first_error.get_or_insert_with(|| format!("{stage}: {error}"));
                        continue;
                    }
                }
                let Some(_working) = Working::claim(db, &stage) else {
                    continue;
                };
                match sweep_stage::<C>(db, &stage, &project, now, &context).await {
                    Ok(true) => db.changed(crate::app_read::Change::project_memories(&project)),
                    Ok(false) => {}
                    Err(error) => {
                        first_error.get_or_insert_with(|| format!("{stage}: {error}"));
                    }
                }
            }
            first_error.map_or(Ok(()), Err)
        })
        .await
}

async fn sweep_stage<C: RunnerClient>(
    db: &ContextDb,
    stage: &str,
    project: &str,
    now: i64,
    context: &impl Fn(&SessionRef, &str) -> Option<UpkeepContext>,
) -> Result<bool, String> {
    let Some(mut row) = db
        .with_connection(|conn| stage_row(conn, stage))
        .map_err(|error| error.to_string())?
        .filter(stage_open)
    else {
        return Ok(false);
    };
    let Some(runner) = row.carrier.strip_prefix("ck-mc:") else {
        return Ok(false);
    };
    let owner = SessionRef::new(runner, &row.harness, &row.session);
    let Some(context) = context(&owner, project) else {
        return Ok(false);
    };
    let _running = context.running;
    let expected_pack = Expected::from_request(&row.request);
    let usable = !matches!(context.authority, UpkeepAuthority::Unavailable);
    let (authority, known) = match context.authority {
        UpkeepAuthority::Live(authority) => (authority, true),
        UpkeepAuthority::CompiledCoding | UpkeepAuthority::Unavailable => (Live::default(), false),
    };
    let refusal = authority.read().refusal(&expected_pack);
    let carrier = if row.state == "replied" && usable && refusal.is_none() {
        Carrier::from_stage(&row, context.root.clone(), false)
    } else {
        None
    };
    let resolver = match carrier {
        Some(carrier) => Some(Resolver::<C> {
            client: None,
            db,
            carrier,
            memory_enabled: context.memory_enabled,
            auto_promote: context.auto_promote,
            authority: None,
            expected_pack,
            line: crate::memory_line::of_folder_async(context.root).await,
        }),
        None => None,
    };
    LIVE_PACK
        .scope(
            authority,
            RECOVERY_FENCE.scope(Some(context.fence), async {
                if row.request["visibilityFirstFailure"].as_i64().is_none() {
                    write(db, |tx, _| {
                        start_interruption_clock(tx, stage, &mut row, now)
                    })
                    .map_err(|error| error.to_string())?;
                }
                let settled = if let Some(resolver) = resolver {
                    let result =
                        track_stage(db, &resolver.carrier, stage, resolver.stage(stage)).await?;
                    if !matches!(result, Some(Ok(()) | Err(Stopped::NeedsRunner))) {
                        // A stop can interrupt local settlement. Leave the
                        // rest for an upkeep round that can finish it.
                        return Ok(false);
                    }
                    recovery_current()
                } else {
                    false
                };
                // Even the first visit after the deadline can consume saved local
                // outcomes. Only the reservations still held can expire.
                if let Some(reason) = expiry_reason(&row, now) {
                    return discard_stage(db, stage, &row.session, reason)
                        .map(|discarded| settled || discarded);
                }
                if known && row.state == "replied" && refusal == Some(CHANGED) {
                    return discard_stage(db, stage, &row.session, CHANGED);
                }
                Ok(settled)
            }),
        )
        .await
}

fn stage_open(row: &StageRow) -> bool {
    matches!(row.state.as_str(), "reserved" | "sending" | "replied")
}

fn owned_by(row: &StageRow, job: &Job) -> bool {
    row.project == job.project
        && row.session == job.owner.session
        && row.harness == job.owner.harness
        && row.carrier == format!("ck-mc:{}", job.owner.runner)
        && job
            .own_agent()
            .is_none_or(|agent| row.request["agentMemoryOwner"].as_str() == Some(agent))
}

fn upkeep_eligible(row: &StageRow) -> bool {
    stage_open(row)
        && (row.state == "replied"
            || row.request["visibilityProcess"].as_str() != Some(visibility::process_token()))
}

fn start_interruption_clock(
    conn: &Connection,
    stage: &str,
    row: &mut StageRow,
    now: i64,
) -> rusqlite::Result<()> {
    if row.request.is_object()
        && row.request["visibilityFirstFailure"].as_i64().is_none()
        && (row.state == "replied"
            || row.request["visibilityProcess"].as_str() != Some(visibility::process_token()))
    {
        // Use the existing visibilityFirstFailure field so stages that already
        // recorded a failed lookup keep their earlier deadline.
        let first = conn.query_row(
            "UPDATE memory_stage_attempts SET request_json = json_set(request_json, '$.visibilityFirstFailure',
                COALESCE(json_extract(request_json, '$.visibilityFirstFailure'), ?2))
             WHERE stage_key = ?1 AND state IN ('reserved', 'sending', 'replied')
             RETURNING json_extract(request_json, '$.visibilityFirstFailure')",
            params![stage, now],
            |row| row.get::<_, i64>(0),
        ).optional()?;
        if let Some(first) = first {
            row.request["visibilityFirstFailure"] = json!(first);
        }
    }
    Ok(())
}

fn expiry_reason(row: &StageRow, now: i64) -> Option<&'static str> {
    row.request["visibilityFirstFailure"]
        .as_i64()
        .filter(|first| now >= first.saturating_add(STATUS_ABANDON_MS))
        .map(|_| {
            if row.state == "replied" {
                "reply_recovery_expired"
            } else {
                "send_status_unknown"
            }
        })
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

enum StaleDelivery {
    Held,
    Delivered(String),
    Withdrawn,
}

async fn lookup_child_send<C: RunnerClient>(
    client: &C,
    child: &Child,
    send_id: &str,
) -> Result<cortexkit_role_llm_runner::send_status::SendStatusReply, StaleDelivery> {
    use cortexkit_role_llm_runner::{errors, send_status::SendStatusRequest};
    match tokio::time::timeout(
        Duration::from_millis(500),
        client.child_send_status(child, SendStatusRequest::new(send_id.to_owned())),
    )
    .await
    {
        Ok(Ok(reply)) => Ok(reply),
        Ok(Err(error))
            if !error.outcome_unknown
                && matches!(
                    error.code.as_deref(),
                    Some(errors::UNKNOWN_SEND | errors::SEND_RETRACTED)
                ) =>
        {
            Err(StaleDelivery::Withdrawn)
        }
        _ => Err(StaleDelivery::Held),
    }
}

fn status_delivery(
    reply: cortexkit_role_llm_runner::send_status::SendStatusReply,
) -> StaleDelivery {
    use cortexkit_role_llm_runner::send::states;
    if let Some(receipt) = reply.delivered {
        return reply
            .run_id
            .or_else(|| (receipt.r#as == "turn").then_some(receipt.r#ref).flatten())
            .map_or(StaleDelivery::Held, StaleDelivery::Delivered);
    }
    match reply.state.as_str() {
        states::NOT_DELIVERED
        | states::EXPIRED
        | states::SUPERSEDED
        | states::TEMPLATE_PART_GONE => StaleDelivery::Withdrawn,
        states::ACTIVE | states::FINISHED | states::PAUSED => reply
            .run_id
            .map_or(StaleDelivery::Held, StaleDelivery::Delivered),
        _ => StaleDelivery::Held,
    }
}

/// A saved prompt may already be queued on the runner. Do not retry its
/// facts or replay the prompt until the runner establishes what happened.
async fn stale_delivery<C: RunnerClient>(
    client: &C,
    db: &ContextDb,
    stage: &str,
    row: &StageRow,
    carrier: &Carrier,
) -> Result<StaleDelivery, Unrecovered> {
    use cortexkit_role_llm_runner::send::states;
    if let Some(run_id) = row.request["visibilityDeliveredRun"].as_str() {
        return Ok(StaleDelivery::Delivered(run_id.to_owned()));
    }
    let Some(send_id) = row.request["transportSendId"].as_str() else {
        // The send id is journaled before handing any request to the runner.
        return Ok(StaleDelivery::Withdrawn);
    };
    let now = crate::memory_writes::now_ms();
    if row.request["visibilityCheckAfter"]
        .as_i64()
        .is_some_and(|after| now < after)
    {
        return Ok(StaleDelivery::Held);
    }
    db.with_connection(|conn| conn.execute(
        "UPDATE memory_stage_attempts SET request_json = json_set(request_json, '$.visibilityCheckAfter', ?2)
           WHERE stage_key = ?1", params![stage, now.saturating_add(STATUS_RETRY_MS)],
    )).map_err(|error| Unrecovered::Unverified(error.to_string()))?;
    let child = carrier.child(&carrier.child);
    let delivery = match lookup_child_send(client, &child, send_id).await {
        Err(delivery) => delivery,
        Ok(reply) if reply.delivered.is_none() && reply.state == states::PENDING => {
            let submission = reply
                .submission_id
                .as_deref()
                .or_else(|| row.request["transportSubmissionId"].as_str());
            if let Some(submission) = submission {
                match tokio::time::timeout(
                    Duration::from_millis(500),
                    client.retract_child_send(&child, submission),
                )
                .await
                {
                    Ok(Ok(true)) => StaleDelivery::Withdrawn,
                    // Admission can win the race with retraction. Read the
                    // ledger again before going back to sleep.
                    _ => lookup_child_send(client, &child, send_id)
                        .await
                        .map_or_else(|delivery| delivery, status_delivery),
                }
            } else {
                StaleDelivery::Held
            }
        }
        Ok(reply) => status_delivery(reply),
    };
    let update = match &delivery {
        StaleDelivery::Held => Some((
            "json_set(request_json, '$.visibilityFirstFailure', COALESCE(json_extract(request_json, '$.visibilityFirstFailure'), ?2))",
            rusqlite::types::Value::Integer(now),
        )),
        StaleDelivery::Delivered(run_id) => Some((
            "json_set(json_remove(request_json, '$.visibilityCheckAfter'), '$.visibilityDeliveredRun', ?2)",
            rusqlite::types::Value::Text(run_id.clone()),
        )),
        StaleDelivery::Withdrawn => None,
    };
    if let Some((expression, value)) = update {
        db.with_connection(|conn| conn.execute(
            &format!("UPDATE memory_stage_attempts SET request_json = {expression} WHERE stage_key = ?1"),
            params![stage, value],
        )).map_err(|error| Unrecovered::Unverified(error.to_string()))?;
    }
    Ok(delivery)
}

impl From<String> for Unrecovered {
    fn from(error: String) -> Self {
        Self::Failed(error)
    }
}

fn is_ready(row: &StageRow) -> bool {
    row.state == "reserved" && row.request["readyToRebuild"].as_i64() == Some(1)
}

fn ready_to_rebuild(db: &ContextDb, stage: &str, carrier: &Carrier) -> Result<(), String> {
    write(db, |tx, _| -> rusqlite::Result<()> {
        let Some(mut row) = stage_row(tx, stage)? else {
            return Ok(());
        };
        if row.request.get("promptTokenLimit").is_none() {
            // Stages saved before we stored the child window have no fit record. The original prompt
            // already fit, so its token count is a conservative upper bound.
            let counter = carrier.counter();
            row.request["promptTokenLimit"] =
                json!(counter.count(row.request["prompt"].as_str().unwrap_or("")));
            row.request["promptTokenFamily"] =
                json!(counter.family().map(|family| family.token_family()));
        }
        if let Some(request) = row.request.as_object_mut() {
            for key in [
                "prompt",
                "items",
                "transportSendId",
                "transportSubmissionId",
                "visibilityCheckAfter",
            ] {
                request.remove(key);
            }
            request.insert("readyToRebuild".into(), json!(1));
        }
        tx.execute(
            "UPDATE memory_stage_attempts SET state = 'reserved', request_json = ?2
                    WHERE stage_key = ?1 AND state IN ('reserved', 'sending')",
            params![stage, row.request.to_string()],
        )?;
        Ok(())
    })
    .map(|_| ())
    .map_err(|error| error.to_string())
}

async fn recover_one<C: RunnerClient>(
    client: &C,
    db: &ContextDb,
    job: &Job,
    stage: &str,
) -> Result<Option<AccountWait>, Unrecovered> {
    recover_stage(client, db, job, stage, false).await
}

async fn recover_stage<C: RunnerClient>(
    client: &C,
    db: &ContextDb,
    job: &Job,
    stage: &str,
    at_owner_activity: bool,
) -> Result<Option<AccountWait>, Unrecovered> {
    let now = crate::memory_writes::now_ms();
    let mut row = db
        .with_connection(|conn| stage_row(conn, stage))
        .map_err(|error| Unrecovered::Unverified(error.to_string()))?
        .ok_or_else(|| Unrecovered::Unverified("the stage is gone".into()))?;
    if !stage_open(&row) || !owned_by(&row, job) || !recovery_current() {
        return Ok(None);
    }
    if let Some(runner) = row.carrier.strip_prefix("ck-mc:") {
        let owner = SessionRef::new(runner, &row.harness, &row.session);
        if STOP_JOB
            .try_with(|job| job.suppresses(&owner))
            .unwrap_or(false)
        {
            return Ok(None);
        }
    }
    if !row.request.is_object() {
        return Err(Unrecovered::Unverified(
            "the stage's request is not a JSON object".into(),
        ));
    }
    // A stage saved without a digest can be recovered only with the matching
    // bundled memory pack.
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
    if at_owner_activity && row.state == "replied" && refusal == Some(CHANGED) {
        discard_stage(db, stage, &row.session, CHANGED)?;
        return Ok(None);
    }
    if is_ready(&row) {
        if refusal == Some(CHANGED) {
            discard_stage(db, stage, &row.session, CHANGED)?;
        } else if refusal.is_none() {
            write(db, |tx, _| {
                start_interruption_clock(tx, stage, &mut row, now)
            })
            .map_err(|error| Unrecovered::Unverified(error.to_string()))?;
        }
        return Ok(None);
    }
    let generation = visibility::generation();
    let stale = row.reply.is_none()
        && row.request.get("visibilityProcess").is_some()
        && (row.request["visibilityProcess"].as_str() != Some(visibility::process_token())
            || row.request["visibilityGeneration"].as_u64() != Some(generation)
            || !may_send(&expected, row.request[READER_DIGEST].as_str(), generation));
    if refusal.is_some() && !stale {
        return Ok(None);
    }
    write(db, |tx, _| {
        start_interruption_clock(tx, stage, &mut row, now)
    })
    .map_err(|error| Unrecovered::Unverified(error.to_string()))?;
    let give_up = |reason: &str, state: &str| {
        charge_stage(db, stage, reason, state)
            .map(|given_up| {
                if given_up && reason != "stopped" {
                    tracing::warn!(%stage, %reason, "ck-mc: turn two: gave up a stage");
                }
            })
            .map_err(|error| error.to_string())
    };
    let Some(mut carrier) =
        Carrier::from_stage(&row, job.project_root.clone(), job.continuation.keep_child)
    else {
        if crate::memory_writes::now_ms() - row.started_at >= UNREACHABLE_MAX_AGE_MS {
            give_up("carrier_unreachable", "expired")?;
        }
        return Ok(None);
    };
    carrier.attribute_for(job);
    let mut delivered = None;
    if stale {
        match stale_delivery(client, db, stage, &row, &carrier).await? {
            StaleDelivery::Held => return Ok(None),
            StaleDelivery::Withdrawn => {
                ready_to_rebuild(db, stage, &carrier)?;
                if refusal == Some(CHANGED) {
                    discard_stage(db, stage, &carrier.owner, CHANGED)?;
                }
                return Ok(None);
            }
            StaleDelivery::Delivered(_) if refusal == Some(CHANGED) => {
                discard_stage(db, stage, &carrier.owner, CHANGED)?;
                return Ok(None);
            }
            StaleDelivery::Delivered(_) if refusal.is_some() => return Ok(None),
            StaleDelivery::Delivered(run_id) => delivered = Some(run_id),
        }
    }
    track_stage(
        db,
        &carrier,
        stage,
        reattach(
            client,
            db,
            job,
            stage,
            &row,
            carrier.clone(),
            give_up,
            delivered,
        ),
    )
    .await
    .map(Option::flatten)
}

#[allow(clippy::too_many_arguments)]
async fn reattach<C: RunnerClient>(
    client: &C,
    db: &ContextDb,
    job: &Job,
    stage: &str,
    row: &StageRow,
    carrier: Carrier,
    give_up: impl Fn(&str, &str) -> Result<(), String>,
    delivered: Option<String>,
) -> Result<Option<AccountWait>, Unrecovered> {
    if stop_session::stopping() {
        return Ok(None);
    }
    if row.reply.is_none() {
        let following = delivered.is_some();
        let reply = if let Some(run_id) = delivered {
            follow_delivery(client, &carrier, run_id, row).await
        } else {
            let prompt = row.request["prompt"].as_str().unwrap_or("").to_owned();
            let system = run::two_pass_system(
                &job.continuation.prompts.system,
                carrier.language.as_deref(),
                &job.continuation.prompts.categories,
            );
            let expected = Expected::from_request(&row.request);
            let legacy_digest = reader_for_send(&expected)
                .ok()
                .and_then(|(_, digest)| digest);
            let digest = row
                .request
                .get(READER_DIGEST)
                .map_or(legacy_digest, |value| value.as_str().map(str::to_owned));
            let generation = visibility::generation();
            let authorize = dispatch_check(expected, digest, generation);
            let record = |send: &str, submission: Option<&str>| {
                record_transport(db, stage, send, submission)
            };
            let mut fence = run::SendFence::new(authorize);
            fence.record = Some(&record);
            carrier
                .send_guarded(
                    client,
                    db,
                    &carrier.child,
                    row.request["transportSendId"].as_str().unwrap_or(stage),
                    FollowUp {
                        text: &prompt,
                        scoring_only: row.request["factAttempts"]
                            .as_object()
                            .is_some_and(|facts| facts.is_empty()),
                    },
                    &system,
                    Some(fence),
                )
                .await
        };
        if following
            && LIVE_PACK
                .try_with(|live| live.read().refusal(&Expected::from_request(&row.request)))
                .ok()
                .flatten()
                == Some(CHANGED)
        {
            discard_stage(db, stage, &carrier.owner, CHANGED)?;
            return Ok(None);
        }
        match reply.map_err(SummaryError::split_stop) {
            Ok(reply) => db
                .with_connection(|conn| record_reply(conn, stage, &carrier, &reply))
                .map_err(|error| error.to_string())?,
            Err((SummaryError::AccountWait(wait) | SummaryError::NeverRan(wait), _)) => {
                revoke_for_account(db, stage)?;
                return Ok(Some(wait));
            }
            Err((SummaryError::Uncertain(error), by_stop)) => {
                if !by_stop {
                    tracing::warn!(%stage, %error, "ck-mc: turn two: reattaching a stage failed");
                }
                let visits =
                    write(db, |tx, _| count_visit(tx, stage)).map_err(|error| error.to_string())?;
                if visits.is_some_and(|visits| visits >= UNKNOWN_MAX_VISITS) {
                    give_up(
                        if by_stop {
                            "stopped"
                        } else {
                            "outcome_unknown"
                        },
                        "expired",
                    )?;
                }
                return Ok(None);
            }
            Err((SummaryError::StoppedBeforeSend, _)) => return Ok(None),
            Err((SummaryError::PackChanged, _)) => {
                // This was an existing send. Its earlier delivery may still
                // need withdrawal; the next activity checks the receipt.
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
                return Ok(None);
            }
        }
    }
    let resolver = Resolver {
        client: Some(client),
        db,
        carrier,
        memory_enabled: job.memory_enabled,
        auto_promote: job.auto_promote,
        authority: job.authority.clone(),
        expected_pack: Expected::from_request(&row.request),
        line: crate::memory_line::of_folder_async(
            job.actual_project().and(job.project_root.clone()),
        )
        .await,
    };
    match resolver.stage(stage).await? {
        Ok(()) => {}
        Err(Stopped::Session | Stopped::NeedsRunner) => {}
        Err(Stopped::AccountWait(wait)) => {
            revoke_for_account(db, stage)?;
            return Ok(Some(wait));
        }
        Err(Stopped::Unknown { by_stop }) => {
            let visits =
                write(db, |tx, _| count_visit(tx, stage)).map_err(|error| error.to_string())?;
            if visits.is_some_and(|visits| visits >= UNKNOWN_MAX_VISITS) {
                give_up(
                    if by_stop {
                        "stopped"
                    } else {
                        "check_outcome_unknown"
                    },
                    "expired",
                )?;
            }
        }
    }
    Ok(None)
}

async fn follow_delivery<C: RunnerClient>(
    client: &C,
    carrier: &Carrier,
    run_id: String,
    row: &StageRow,
) -> Result<run::Reply, SummaryError> {
    let reading = stop_session::Reading::start().map_err(|()| SummaryError::StoppedBeforeSend)?;
    let mut usage = None;
    let result = run::follow_named_run(
        client,
        &carrier.child(&carrier.child),
        run_id,
        run::RunWait {
            deadline: tokio::time::Instant::now() + TIMEOUT,
            send: SendKind::TurnTwo,
            reading: reading.as_ref(),
        },
        &mut usage,
        None,
    )
    .await;
    let result = match result {
        Ok(ended) => ended.completed(),
        Err(run::CallError::Summary(error) | run::CallError::HostRefused(error)) => Err(error),
        Err(run::CallError::RetryAt { next_ms, .. }) => Err(SummaryError::AccountWait(
            AccountWait::retry_at(next_ms, SendKind::TurnTwo, run::now_ms()),
        )),
    };
    if let Some(usage) = usage.as_ref().filter(|_| !matches!(result, Err(ref error) if matches!(error.bookkeeping(), SummaryError::Uncertain(_)))) {
        use cortexkit_role_routing::report::Outcome;
        let root = run::summary_run_id(&carrier.child);
        let suffix = if sent_attempts(&row.request).is_empty() { "score" } else { "turn2" };
        client.report_child_usage(crate::routing::report(&carrier.decision_id,
            if result.is_ok() { Outcome::Completed } else { Outcome::Cancelled },
            Some((&format!("{root}:{suffix}"), usage)),
        )).await;
    }
    result
}

/// Run the second turn for the publication the first turn just committed
/// (`runTurnTwo`): recover the chat's open sends, then reconcile this
/// publication's candidates and some older ones with the project's
/// memories in the first turn's conversation.
pub async fn run<C: RunnerClient>(client: &C, db: &ContextDb, job: &Job) -> Outcome {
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
        return Outcome::Skipped(reason);
    }
    if !job.memory_enabled {
        return Outcome::Skipped("memory_disabled");
    }
    // A session whose categories let it write no memory (its pack was
    // refused, or can't be written with here) sends nothing and leaves every
    // fact and send of the project as it is.
    if crate::memory_levels::categories(job.authority.as_ref())
        .refused()
        .is_some()
    {
        return Outcome::Skipped("memory_refused");
    }
    match recover(client, db, job).await {
        Ok(None) => {}
        // This publication's own send would ask for the same accounts.
        Ok(Some(wait)) => return Outcome::after_wait(wait),
        Err(error) => tracing::warn!(%error, "ck-mc: turn two: recovery failed"),
    }
    match RECOVERY_FENCE.scope(None, send(client, db, job)).await {
        Ok(outcome) => outcome,
        Err(error) => Outcome::Failed(error),
    }
}

pub(crate) async fn run_tracked<C: RunnerClient>(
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

pub(crate) async fn run_live<C: RunnerClient>(
    client: &C,
    db: &ContextDb,
    job: &Job,
    sessions: Arc<Sessions>,
    authority: Live,
    fence: Option<RecoveryFence>,
) -> Outcome {
    LIVE_PACK
        .scope(
            authority,
            RECOVERY_FENCE.scope(fence, run_tracked(client, db, job, sessions)),
        )
        .await
}

/// A chat can finish a saved reply or resume checking a held send even if
/// its next activity does not need another summary.
pub(crate) fn held_at_activity(
    db: &ContextDb,
    owner: &SessionRef,
    scope: (&str, Option<&str>),
    root: Option<&str>,
    digest: Option<&str>,
    prompts: impl FnOnce() -> Option<Arc<crate::summary::prompts::SummaryPrompts>>,
    keep_child: bool,
) -> rusqlite::Result<Option<(String, Continuation)>> {
    let (project, agent) = scope;
    db.with_connection(|conn| {
        let rows: Vec<(String, String)> = conn
            .prepare_cached(
                "SELECT stage_key, publication_id FROM memory_stage_attempts
               WHERE project_path = ?1 AND carrier = ?2 AND harness = ?3 AND session_id = ?4
                 AND stage = ?5 AND state IN ('reserved', 'sending', 'replied')
                 AND (?6 IS NULL OR json_extract(request_json, '$.agentMemoryOwner') = ?6)
               ORDER BY started_at, stage_key",
            )?
            .query_map(
                params![
                    project,
                    format!("ck-mc:{}", owner.runner),
                    owner.harness,
                    owner.session,
                    STAGE,
                    agent
                ],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?
            .collect::<Result<_, _>>()?;
        for (stage, publication_id) in rows {
            let Some(_working) = Working::claim(db, &stage) else {
                continue;
            };
            let Some(mut row) = stage_row(conn, &stage)?.filter(stage_open) else {
                continue;
            };
            let now = crate::memory_writes::now_ms();
            start_interruption_clock(conn, &stage, &mut row, now)?;
            if row.state != "replied" {
                // Only recovery during a later turn two may reattach a send
                // without a recorded process token.
                if row.request.get("visibilityProcess").is_none()
                    || row.request["visibilityCheckAfter"]
                        .as_i64()
                        .is_some_and(|after| now < after)
                    || (!is_ready(&row)
                        && row.request["visibilityProcess"].as_str()
                            == Some(visibility::process_token())
                        && row.request["visibilityGeneration"].as_u64()
                            == Some(visibility::generation())
                        && row.request[READER_DIGEST].as_str() == digest)
                {
                    continue;
                }
            }
            let Some(carrier) = Carrier::from_stage(&row, root.map(str::to_owned), keep_child)
            else {
                continue;
            };
            let Some(prompts) = prompts() else {
                return Ok(None);
            };
            return Ok(Some((
                stage,
                Continuation {
                    child: carrier.child(&carrier.child),
                    telemetry: None,
                    model: carrier.model,
                    decision_id: carrier.decision_id,
                    output_tokens: carrier.output_tokens,
                    history: None,
                    language: carrier.language,
                    publication_id,
                    prompts,
                    keep_child,
                },
            )));
        }
        Ok(None)
    })
}

pub(crate) async fn run_held_live<C: RunnerClient>(
    client: &C,
    db: &ContextDb,
    job: &Job,
    stage: &str,
    sessions: Arc<Sessions>,
    authority: Live,
    fence: Option<RecoveryFence>,
) -> Outcome {
    let marker = Arc::new(sessions.memory_job());
    LIVE_PACK
        .scope(
            authority,
            RECOVERY_FENCE.scope(
                fence,
                SESSION_STOPS.scope(
                    sessions,
                    STOP_JOB.scope(marker, async {
                        let Some(_working) = Working::claim(db, stage) else {
                            return Outcome::InFlight;
                        };
                        match recover_stage(client, db, job, stage, true).await {
                            Ok(Some(wait)) => return Outcome::after_wait(wait),
                            Err(_) => return Outcome::InFlight,
                            Ok(None) => {}
                        }
                        rebuild_ready(client, db, job, stage)
                            .await
                            .unwrap_or_else(Outcome::Failed)
                    }),
                ),
            ),
        )
        .await
}

/// Keep the old reservations until the replacement request and reservation
/// transfer commit together. Nothing can top up this child's second turn.
async fn rebuild_ready<C: RunnerClient>(
    client: &C,
    db: &ContextDb,
    job: &Job,
    stage: &str,
) -> Result<Outcome, String> {
    let Some(row) = db
        .with_connection(|conn| stage_row(conn, stage))
        .map_err(|error| error.to_string())?
    else {
        return Ok(Outcome::NothingToSend);
    };
    if !job.memory_enabled
        || !owned_by(&row, job)
        || !recovery_current()
        || !is_ready(&row)
        || row.request[PACK_DIGEST].as_str() != Some(&job.continuation.prompts.digest)
    {
        return Ok(Outcome::NothingToSend);
    }
    let Some(mut carrier) =
        Carrier::from_stage(&row, job.project_root.clone(), job.continuation.keep_child)
    else {
        return Ok(Outcome::NothingToSend);
    };
    carrier.attribute_for(job);
    let owner = carrier.owner_key();
    if STOP_JOB
        .try_with(|job| job.suppresses(&owner))
        .unwrap_or(false)
    {
        return Ok(Outcome::Stopped);
    }
    let rebuilt = track_stage(
        db,
        &carrier,
        stage,
        rebuild(client, db, job, stage, &row, carrier.clone()),
    )
    .await?;
    Ok(rebuilt.unwrap_or(Outcome::Stopped))
}

async fn rebuild<C: RunnerClient>(
    client: &C,
    db: &ContextDb,
    job: &Job,
    stage: &str,
    row: &StageRow,
    carrier: Carrier,
) -> Result<Outcome, String> {
    let mut job = job.clone();
    job.continuation.publication_id = row.publication.clone();
    let mut facts = reserved_facts(db, stage)?;
    let held = sent_attempts(&row.request);
    facts.retain(|fact| held.contains_key(&fact.id));
    if let Some(order) = row.request["factOrder"].as_array() {
        facts.sort_by_cached_key(|fact| order.iter().position(|id| id.as_i64() == Some(fact.id)));
    } else {
        // Before the prompt order was journaled, fresh facts were ordered
        // by id, then backlog by publication commit order and id.
        let order: Vec<i64> = db.with_connection(|conn| conn.prepare_cached(
            "SELECT f.id FROM memory_pending_facts f JOIN memory_publications p USING(publication_id)
             WHERE f.reserved_stage_key = ?1 ORDER BY f.publication_id <> ?2, p.commit_order, f.id",
        )?.query_map(params![stage, row.publication], |row| row.get(0))?.collect::<rusqlite::Result<_>>())
            .map_err(|error| error.to_string())?;
        facts.sort_by_cached_key(|fact| order.iter().position(|id| *id == fact.id));
    }
    let rule = if facts.is_empty() {
        None
    } else {
        workspace_rule(client, &job).await
    };
    let rebuild = Rebuild {
        source: stage,
        token_limit: row.request["promptTokenLimit"].as_u64(),
        token_family: row.request["promptTokenFamily"].as_str(),
    };
    let Some(reserved) = prepare_for(
        db,
        &job,
        &carrier,
        &facts,
        rule.as_ref(),
        None,
        Some(&rebuild),
    )
    .await?
    else {
        return Ok(Outcome::NothingToSend);
    };
    send_reserved(client, db, &job, &reserved, carrier).await
}

/// The workspace rule a send carries, and the workspace it names.
#[derive(Clone, Debug)]
pub(in crate::summary) struct Rule {
    pub(in crate::summary) workspace: String,
    text: WorkspaceRule,
}

/// The workspace rule for this send. It is sent only when the session's
/// project is in a workspace that holds two or more projects, by its
/// memory context's workspace and Entorhinal's list of that workspace's
/// projects. Without an answer from Entorhinal no rule is sent, so every
/// new memory stays with its project; that is logged once per workspace.
pub(in crate::summary) async fn workspace_rule<C: RunnerClient>(
    client: &C,
    job: &Job,
) -> Option<Rule> {
    workspace_rule_for(client, job, true).await
}

pub(in crate::summary) async fn lab_workspace_rule<C: RunnerClient>(
    client: &C,
    job: &Job,
) -> Option<Rule> {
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
                    tracing::warn!(%workspace, "ck-mc: turn two: Entorhinal did not say which projects the workspace holds; the second turn offers no workspace level, so new memories stay with their Alfonso");
                } else {
                    tracing::warn!(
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

fn turn_facts(db: &ContextDb, job: &Job) -> Result<Vec<FactRow>, String> {
    let compiled = LIVE_PACK.try_with(|live| live.read().compiled.clone());
    let required = compiled
        .is_ok()
        .then_some(job.continuation.prompts.digest.as_str());
    db.with_connection(|conn| {
        select_facts(
            conn,
            &job.project,
            &job.continuation.publication_id,
            crate::memory_levels::categories(job.authority.as_ref()),
            required,
            compiled.ok().flatten().as_deref(),
            job.own_agent(),
        )
    })
    .map_err(|error| error.to_string())
}

pub(in crate::summary) fn lab_has_facts(db: &ContextDb, job: &Job) -> Result<bool, String> {
    Ok(!turn_facts(db, job)?.is_empty())
}

pub(in crate::summary) async fn prepare_lab(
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

pub(in crate::summary) fn lab_verdict<C: RunnerClient>(
    client: &C,
    db: &ContextDb,
    job: &Job,
    prepared: &Reserved,
    reply: &run::Reply,
) -> Result<Value, String> {
    let envelope = match envelope::parse(&reply.text, reply.length_capped, false) {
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
        client: Some(client),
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

async fn prepare(
    db: &ContextDb,
    job: &Job,
    carrier: &Carrier,
    facts: &[FactRow],
    rule: Option<&Rule>,
    lexical_source: Option<Connection>,
) -> Result<Option<Reserved>, String> {
    prepare_for(db, job, carrier, facts, rule, lexical_source, None).await
}

async fn prepare_for(
    db: &ContextDb,
    job: &Job,
    carrier: &Carrier,
    facts: &[FactRow],
    rule: Option<&Rule>,
    lexical_source: Option<Connection>,
    rebuild: Option<&Rebuild<'_>>,
) -> Result<Option<Reserved>, String> {
    let workspace = rule.as_ref().map(|rule| rule.workspace.as_str());
    let expected = Expected::from_prompts(&job.continuation.prompts);
    let generation = visibility::generation();
    let Ok((reader, reader_digest)) = reader_for_send(&expected) else {
        return Ok(None);
    };
    // One query embedding per fact, under the provider's current model.
    let mut prompt_facts = BTreeMap::new();
    let mut lexical_only = false;
    for fact in facts {
        if stop_session::stopping() {
            return Ok(None);
        }
        let vector = match &job.embedding {
            Some(provider) => provider.embed_query(&fact.content).await,
            None => None,
        };
        let model = job.embedding.as_ref().map(|provider| provider.model_id());
        let query = vector.as_deref().zip(model.as_deref());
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
                        lexical_source.as_ref().unwrap_or(conn),
                        job,
                        workspace,
                        &fact.content,
                        query,
                        &reader,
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
    if stop_session::stopping() {
        return Ok(None);
    }
    if !may_send(&expected, reader_digest.as_deref(), generation) {
        return Ok(None);
    }
    write_controlled(db, |tx, _| {
        reserve(
            tx,
            job,
            carrier,
            facts,
            &prompt_facts,
            lexical_only,
            rule,
            &reader,
            (reader_digest, generation),
            rebuild,
        )
    })
    .map(Option::flatten)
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
    if matches!(outcome, Outcome::NothingToSend)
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
    let outcome = send_reserved(client, db, job, &reserved, carrier).await?;
    if outcome == Outcome::Skipped(CHANGED) {
        if let Some(_working) = Working::claim(db, &reserved.stage) {
            let rebuilt = rebuild_ready(client, db, job, &reserved.stage).await?;
            if rebuilt != Outcome::NothingToSend {
                return Ok(rebuilt);
            }
        }
    }
    Ok(outcome)
}

async fn send_reserved<C: RunnerClient>(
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
        expected,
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
            &carrier.child,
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
        Err((SummaryError::PackChanged, _)) => {
            ready_to_rebuild(db, &reserved.stage, &carrier)?;
            let reason = reader_for_send(&Expected::from_prompts(&job.continuation.prompts)).err();
            if reason == Some(CHANGED) {
                discard_stage(db, &reserved.stage, &carrier.owner, CHANGED)?;
            }
            return Ok(Outcome::Skipped(reason.unwrap_or(CHANGED)));
        }
        Err((SummaryError::Uncertain(_) | SummaryError::StoppedBeforeSend, _)) => {
            return Ok(Outcome::InFlight)
        }
        Err((SummaryError::AccountWait(wait) | SummaryError::NeverRan(wait), _)) => {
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
            if stopped {
                return Ok(Outcome::Stopped);
            }
            return Ok(Outcome::Failed(format!(
                "the second turn failed to send: {error}"
            )));
        }
    };
    db.with_connection(|conn| record_reply(conn, &reserved.stage, &carrier, &reply))
        .map_err(|error| error.to_string())?;
    let resolver = Resolver {
        client: Some(client),
        db,
        carrier,
        memory_enabled: job.memory_enabled,
        auto_promote: job.auto_promote,
        authority: job.authority.clone(),
        expected_pack: Expected::from_prompts(&job.continuation.prompts),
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

#[cfg(test)]
#[path = "restart_tests.rs"]
mod restart_tests;

#[cfg(test)]
#[path = "workspace_tests.rs"]
pub(in crate::summary) mod workspace_tests;

#[cfg(test)]
#[path = "line_tests.rs"]
mod line_tests;

#[cfg(test)]
#[path = "profile_tests.rs"]
mod profile_tests;
