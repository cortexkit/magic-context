//! Embeddings from a Synapse module: the provider behind `embedding.provider`
//! `synapse`, `local` and unset.
//!
//! Synapse serves each embedding model on one lane per backend:
//! `<model>-ane` and `<model>-metal` on Apple, `<model>-cuda` and
//! `<model>-vulkan` on Linux and Windows, and `<model>-cpu` for a small model
//! that runs on the processor. Each lane has its own fingerprint,
//! and vectors from two lanes live in different spaces. With no model set,
//! ck-mc pins the lane marked `default_for_task: "embed"` in `models.list`.
//! For a configured model, it chooses the first enabled lane in the order
//! above. A lane can accept requests when `serving_admission` is `enabled`.
//! Do not require `certified`: a lane only certifies itself on its first
//! request.
//!
//! The lane is part of the vectors' identity: `synapse:v1:` and the SHA-256
//! of the stable JSON of `{fingerprint, model}`, the formula 0.49 used, with
//! the lane's catalog id as the model. Another lane is another identity, so
//! upkeep embeds everything again in the background, and two lanes' vectors
//! are never compared with each other.
//!
//! Every request names the lane and its fingerprint (`required_fingerprint`),
//! and a reply that carries another fingerprint is refused. A query goes in
//! the form the lane's model was trained with: the `query_template` of its
//! row in `models.list`, without one the instruction Qwen3 wants
//! ([`QUERY_INSTRUCTION`]) for its lanes, and the plain question for every
//! other lane. Documents are sent as they are, since Synapse adds no prefix
//! of its own. Each input is cut to fit the lane's token limit before it is
//! sent: Synapse refuses a longer input (`sequence_too_long`) instead of
//! cutting it.
//!
//! When no lane serves (no Synapse module, no model that runs here, the model not
//! downloaded, no default marked, or no lane admits requests), search uses words
//! only. The cause is logged once, and again when it changes, with what fixes
//! it. ck-mc never downloads a model. While no lane serves, the catalog is
//! listed again at most once a minute.
//!
//! One [`Link`] carries a process's calls to Synapse (the module makes it
//! over its runner client) and keeps the lane chosen for each module and
//! model. A [`Synapse`] provider is resolved from the settings for each pass,
//! search, upkeep round or dreamer run. It keeps the first lane it learns of
//! for its whole life, so the id it reads and writes vectors under is always
//! the id of the lane that made them.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::ops::Range;
use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Duration;

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::time::Instant;

use super::{DocumentsFailure, SearchFailure};
#[cfg(any(test, feature = "test-support"))]
pub mod test_support;
use crate::client::RunnerClient;
use crate::synapse_catalog::{
    self as catalog_diagnostics, Cause as DiagnosticCause, MissingDefault,
};

/// A model's lane suffixes, in the order ck-mc prefers them.
pub const LANE_ORDER: [&str; 5] = ["ane", "metal", "cuda", "vulkan", "cpu"];
/// What a search is for, as a model that takes an instruction is told it.
macro_rules! task {
    () => {
        "Given a question about a software project, retrieve the saved memories and conversation history that answer it"
    };
}
const TASK: &str = task!();
/// What a search query is prefixed with on a Qwen3 lane whose row in
/// `models.list` has no `query_template`. Stored documents get no prefix.
pub const QUERY_INSTRUCTION: &str = concat!("Instruct: ", task!(), "\nQuery: ");
/// The lanes whose questions carry [`QUERY_INSTRUCTION`] when an engine names
/// no template. Every other lane then gets the plain question.
const QWEN3_EMBEDDING: &str = "qwen3-embedding-";
/// Families whose tokenizers work on bytes: each of their tokens covers at
/// least one byte of the text ([`Lane::weight`]).
const BYTE_LEVEL: [&str; 2] = [QWEN3_EMBEDDING, "gte-"];
/// While no lane serves, the catalog is listed at most this often.
const RELIST_AFTER: Duration = Duration::from_secs(60);
/// The longest one `models.list` call may take.
const CATALOG_DEADLINE: Duration = Duration::from_secs(5);
/// A lane's input limit when its catalog row names none: every embedding
/// model Synapse has so far takes 8,192 tokens.
const DEFAULT_MAX_TOKENS: u64 = 8_192;
/// Tokens of the limit left for the start and end tokens the model adds.
const SPECIAL_TOKENS: u64 = 16;
/// Texts per `embed.batch` call when the lane's row recommends no number.
const DEFAULT_BATCH: usize = 16;
const MAX_BATCH: usize = 64;
/// How long one group of texts may take on a lane that runs on the processor.
/// Such a lane does about a thousand tokens a second when the computer is
/// idle, and less beside other work.
const PROCESSOR_GROUP_TIME: Duration = Duration::from_secs(120);
/// How long a `model_loading` refusal that names no wait is waited out.
const LOADING_WAIT: Duration = Duration::from_millis(250);
/// How long to wait before asking `embed.result` again for a batch job's
/// page that is not committed yet. Each wait for the same job is twice the
/// one before, up to [`POLL_WAIT_MAX`].
const POLL_WAIT: Duration = Duration::from_millis(250);
const POLL_WAIT_MAX: Duration = Duration::from_secs(2);
/// The longest ck-mc reads one batch job, from its first `embed.result`
/// call. A job not done by then keeps running in Synapse; the items it has
/// not given vectors for are embedded on a later run.
const JOB_LIMIT: Duration = Duration::from_secs(5 * 60);
/// The id a provider with no serving lane reports. Nothing is stored under
/// it, since such a provider embeds nothing, so a search with it finds no
/// vectors.
const PENDING: &str = "synapse:v1:pending";
/// Refusals that mean the pinned lane no longer serves the fingerprint it
/// was pinned with, so the lanes are listed again.
const LANE_GONE: [&str; 9] = [
    "catalog_changed",
    "epoch_mismatch",
    "substitution_rejected",
    "fingerprint_mismatch",
    "migration_required",
    "not_certified",
    "probe_required",
    "remote_identity_drift",
    "remote_deployment_changed",
];

/// Texts that can wait are refused with this while the computer runs on
/// battery. Nothing is wrong then, and the next round asks again.
const ON_BATTERY: &str = "on_battery";

/// Refusals of what one text of a request carries. The lane is fine, and the
/// other texts pass without that one.
const TEXT_REFUSED: [&str; 1] = ["sequence_too_long"];

/// A Synapse call that got no usable answer: the module's refusal code, or a
/// fixed one such as `missing_synapse` when ck-mc couldn't reach the module,
/// how long to wait before trying again when the refusal says so, and the
/// item of a batch it is about when it names one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Refusal {
    pub code: String,
    pub retry_after: Option<Duration>,
    pub item: Option<String>,
}

impl Refusal {
    pub fn new(code: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            retry_after: None,
            item: None,
        }
    }

    /// A refusal whose error `detail` may carry `retry_after_ms` and
    /// `item_id`.
    pub fn from_detail(code: impl Into<String>, detail: Option<&Value>) -> Self {
        Self {
            code: code.into(),
            retry_after: detail.and_then(retry_after),
            item: detail.and_then(item),
        }
    }
}

fn retry_after(value: &Value) -> Option<Duration> {
    value
        .get("retry_after_ms")
        .and_then(Value::as_u64)
        .map(Duration::from_millis)
}

fn item(detail: &Value) -> Option<String> {
    detail.get("item_id")?.as_str().map(str::to_owned)
}

type Answer = Pin<Box<dyn Future<Output = Result<Value, Refusal>> + Send>>;

/// How a [`Link`] reaches Synapse.
trait Call: Send + Sync {
    fn call(&self, module: &str, method: &'static str, params: Value, timeout: Duration) -> Answer;
}

/// Synapse through the runner client's
/// [`RunnerClient::synapse_embedding_call`].
struct Client<C>(Arc<C>);

impl<C: RunnerClient + Send + Sync + 'static> Call for Client<C> {
    fn call(&self, module: &str, method: &'static str, params: Value, timeout: Duration) -> Answer {
        let (client, module) = (Arc::clone(&self.0), module.to_owned());
        Box::pin(async move {
            client
                .synapse_embedding_call(&module, method, params, timeout)
                .await
        })
    }
}

/// A process's calls to Synapse for embeddings, and the lane chosen for each
/// module and model.
pub struct Link {
    call: Arc<dyn Call>,
    choices: Mutex<HashMap<(String, String), Choice>>,
    /// Failures already logged, by method and code, and lanes whose template
    /// is unusable, so the same failure doesn't log on every search.
    logged: Mutex<HashSet<String>>,
}

/// What ck-mc knows of one module's lanes for one configured model.
#[derive(Default)]
struct Choice {
    /// The lane in use, while it serves.
    lane: Option<Lane>,
    /// When the catalog was last listed, or a lane last stopped serving.
    listed: Option<Instant>,
    /// Why the last attempt left the choice without a lane.
    unavailable: Option<SearchFailure>,
    /// Why no lane serves, as last logged.
    cause: Option<Cause>,
    /// The identity of the lane pinned last, so a new lane is logged once.
    last: Option<String>,
    /// Whether the configured model has already been reported missing.
    missing_logged: bool,
    /// A diagnostic belongs to this choice, not to the caller that found it.
    diagnostic: Option<tokio::task::JoinHandle<()>>,
    /// The last lookup's actual start. Skip another lookup within a minute.
    diagnostic_started: Option<Instant>,
}

impl Drop for Choice {
    fn drop(&mut self) {
        if let Some(task) = &self.diagnostic {
            task.abort();
        }
    }
}

impl Link {
    /// A link that calls Synapse through `client`.
    pub fn over<C: RunnerClient + Send + Sync + 'static>(client: Arc<C>) -> Arc<Self> {
        Arc::new(Self {
            call: Arc::new(Client(client)),
            choices: Mutex::default(),
            logged: Mutex::default(),
        })
    }

    fn with_choice<T>(&self, module: &str, model: &str, f: impl FnOnce(&mut Choice) -> T) -> T {
        let mut choices = self.choices.lock().unwrap_or_else(PoisonError::into_inner);
        f(choices
            .entry((module.to_owned(), model.to_owned()))
            .or_default())
    }

    /// The lane `module` serves `model` on now, without asking it.
    fn pinned(&self, module: &str, model: &str) -> Option<Lane> {
        self.with_choice(module, model, |choice| choice.lane.clone())
    }

    /// The lane `module` serves `model` on: the pinned one, or the first
    /// admitted lane the catalog lists, unless the catalog was listed less
    /// than a minute ago.
    async fn lane(self: &Arc<Self>, module: &str, model: &str) -> Result<Lane, SearchFailure> {
        let known = self.with_choice(module, model, |choice| {
            if let Some(lane) = &choice.lane {
                return Some(Ok(lane.clone()));
            }
            if choice.listed.is_some_and(|at| at.elapsed() < RELIST_AFTER) {
                return Some(Err(choice.unavailable.unwrap_or(SearchFailure::Failed)));
            }
            choice.listed = Some(Instant::now());
            None
        });
        if let Some(known) = known {
            return known;
        }
        let link = Arc::clone(self);
        let (module, model) = (module.to_owned(), model.to_owned());
        let listing = async move { link.list(&module, &model).await };
        // Spawned, so that a caller that stops waiting (an automatic search
        // with a short budget) doesn't lose an answer the next minute of
        // searches depends on.
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => runtime
                .spawn(listing)
                .await
                .unwrap_or(Err(SearchFailure::Failed)),
            Err(_) => listing.await,
        }
    }

    /// List the catalog and pin `model`'s lane, or record why none serves.
    async fn list(self: &Arc<Self>, module: &str, model: &str) -> Result<Lane, SearchFailure> {
        let answer = self
            .call
            .call(module, "models.list", json!({}), CATALOG_DEADLINE)
            .await
            .and_then(body);
        let catalog = match answer {
            Ok(catalog) => catalog,
            Err(refusal) => {
                let cause = Cause::of(&refusal.code, model);
                let reason = if cause.is_some() {
                    SearchFailure::Unavailable
                } else if refusal.code == "deadline_exceeded" {
                    SearchFailure::TimedOut
                } else {
                    SearchFailure::Failed
                };
                self.with_choice(module, model, |choice| {
                    choice.unavailable = Some(reason);
                    if let Some(cause) = cause {
                        choice.record(module, cause);
                    }
                });
                if reason != SearchFailure::Unavailable {
                    self.note_failure("models.list", &refusal.code);
                }
                return Err(reason);
            }
        };
        let Some(rows) = catalog["models"]
            .as_array()
            .or_else(|| catalog["entries"].as_array())
        else {
            self.with_choice(module, model, |choice| {
                choice.unavailable = Some(SearchFailure::Failed);
            });
            return Err(SearchFailure::Failed);
        };
        let chosen = choose(rows, catalog["table_epoch"].as_i64(), model);
        self.with_choice(module, model, |choice| {
            match chosen {
                Ok(lane) => {
                    let identity = lane.identity();
                    match choice.last.replace(identity.clone()) {
                        Some(last) if last != identity => tracing::info!(
                            target: "mc_module::embedding::synapse",
                            lane_id = %lane.id,
                            %module,
                            "ck-mc: embeddings switched to a Synapse lane; vectors from the previous lane are set aside and upkeep embeds again in the background"
                        ),
                        Some(_) => {}
                        None => tracing::info!(
                            target: "mc_module::embedding::synapse",
                            lane_id = %lane.id,
                            %module,
                            "ck-mc: embeddings use a Synapse lane"
                        ),
                    }
                    choice.lane = Some(lane.clone());
                    choice.unavailable = None;
                    Ok(lane)
                }
                Err(unavailable) => {
                    let reason = SearchFailure::Unavailable;
                    choice.unavailable = Some(reason);
                    match unavailable {
                        Missing::Configured => {
                            let cause = Cause::ConfiguredNotInstalled(model.to_owned());
                            if std::mem::replace(&mut choice.missing_logged, true) {
                                choice.cause = Some(cause);
                            } else {
                                choice.record(module, cause);
                            }
                        }
                        Missing::Default => {
                            if catalog_diagnostics::unmarked(rows) {
                                catalog_diagnostics::report_unmarked(module);
                                choice.record(module, Cause::Unmarked);
                            } else {
                                self.diagnose(
                                    module,
                                    model,
                                    json!({"task": "embed", "runnable_here": true}),
                                    choice,
                                    |reply| Cause::without_default(reply.as_ref()),
                                );
                            }
                        }
                        Missing::Unadmitted(family) => {
                            let family = family.to_owned();
                            self.diagnose(module, model, json!({}), choice, |reply| {
                                Cause::without_lane(reply.as_ref(), family)
                            });
                        }
                    }
                    Err(reason)
                }
            }
        })
    }

    /// Lookup the cause in the module's `models.catalog`, asked with `params`,
    /// without holding up a word-only search. `cause` reads the reply, `None`
    /// when there is none. The choice owns the task and aborts it on drop; the
    /// task must not keep the link alive or log after a newer list or pin
    /// supersedes its result.
    fn diagnose(
        self: &Arc<Self>,
        module: &str,
        model: &str,
        params: Value,
        choice: &mut Choice,
        cause: impl FnOnce(Option<Value>) -> Cause + Send + 'static,
    ) {
        if choice
            .diagnostic
            .as_ref()
            .is_some_and(|task| !task.is_finished())
            || choice
                .diagnostic_started
                .is_some_and(|at| at.elapsed() < RELIST_AFTER)
        {
            return;
        }
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            choice.record(module, cause(None));
            return;
        };
        let link = Arc::downgrade(self);
        let call = Arc::clone(&self.call);
        let listed = choice.listed;
        let (module, model) = (module.to_owned(), model.to_owned());
        choice.diagnostic = Some(runtime.spawn(async move {
            let started = Instant::now();
            if let Some(link) = link.upgrade() {
                link.with_choice(&module, &model, |choice| {
                    choice.diagnostic_started = Some(started)
                });
            } else {
                return;
            }
            let request = async {
                call.call(&module, "models.catalog", params, CATALOG_DEADLINE)
                    .await
            };
            let reply = catalog_diagnostics::answered(request, started + CATALOG_DEADLINE).await;
            if let Some(link) = link.upgrade() {
                let cause = cause(reply);
                link.with_choice(&module, &model, |choice| {
                    if choice.listed == listed && choice.lane.is_none() {
                        choice.record(&module, cause);
                    }
                });
            }
        }));
    }

    /// Stop using `lane`, which refused with `code` or answered for another
    /// fingerprint. With a `cause`, no lane serves until the catalog is listed
    /// again a minute from now.
    fn forget(&self, module: &str, model: &str, lane: &Lane, code: &str, cause: Option<Cause>) {
        self.with_choice(module, model, |choice| {
            // A late refusal from a previous lane must not delay a newer pin.
            if choice.lane.as_ref() != Some(lane) {
                return;
            }
            choice.lane = None;
            choice.unavailable = Some(if cause.is_some() {
                SearchFailure::Unavailable
            } else {
                SearchFailure::Failed
            });
            match cause {
                Some(cause) => {
                    choice.listed = Some(Instant::now());
                    choice.record(module, cause);
                }
                None => tracing::info!(
                    target: "mc_module::embedding::synapse",
                    lane_id = %lane.id,
                    %module,
                    %code,
                    "ck-mc: a Synapse lane no longer serves its fingerprint; listing the module's lanes again"
                ),
            }
        });
    }

    /// Record that `lane` answered. A cause logged before is over, which
    /// is logged once.
    fn served(&self, module: &str, model: &str, lane: &Lane) {
        self.with_choice(module, model, |choice| {
            if choice.cause.take().is_some() {
                tracing::info!(
                    target: "mc_module::embedding::synapse",
                    lane_id = %lane.id,
                    %module,
                    "ck-mc: semantic search is on again: a Synapse lane is serving"
                );
            }
        });
    }

    /// Log a failure that leaves the lane in use, once for each method and
    /// code.
    fn note_failure(&self, method: &str, code: &str) {
        let key = format!("{method}:{code}");
        if self
            .logged
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(key)
        {
            tracing::warn!(
                target: "mc_module::embedding::synapse",
                %method,
                %code,
                "ck-mc: a Synapse method for embeddings failed; that request falls back to words only"
            );
        }
    }

    /// Log, once for each lane, that the engine's template for questions can't
    /// be used.
    fn note_broken_template(&self, module: &str, lane: &Lane) {
        let key = format!("query_template:{module}:{}", lane.id);
        if self
            .logged
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(key)
        {
            tracing::warn!(
                target: "mc_module::embedding::synapse",
                lane_id = %lane.id,
                %module,
                "ck-mc: the Synapse module's query_template for a lane has no place for the question; questions go to it without a template"
            );
        }
    }

    /// One call on `lane`, waiting out `model_loading` until `deadline`. A
    /// reply is returned only when it comes from the lane's fingerprint.
    async fn send(
        &self,
        module: &str,
        model: &str,
        lane: &Lane,
        method: &'static str,
        params: &Value,
        deadline: Instant,
    ) -> Result<Value, Failure> {
        match self
            .exchange(module, model, lane, method, params, deadline)
            .await
        {
            Ok(reply) => Ok(reply),
            Err(Refused::Ended(failure)) => Err(failure),
            Err(Refused::Said { refusal, .. }) => {
                Err(self.refused(module, model, lane, method, &refusal))
            }
        }
    }

    /// [`Self::send`] before a refusal is classified, so that a caller can
    /// tell a refusal of the request itself from an error the reply carries.
    async fn exchange(
        &self,
        module: &str,
        model: &str,
        lane: &Lane,
        method: &'static str,
        params: &Value,
        deadline: Instant,
    ) -> Result<Value, Refused> {
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(Refused::Ended(Failure::TimedOut));
            }
            let answer = self.call.call(module, method, params.clone(), left).await;
            let (refusal, channel) = match answer {
                Err(refusal) => (refusal, true),
                Ok(reply) => match body(reply) {
                    Ok(reply) if lane.made(&reply) => {
                        self.served(module, model, lane);
                        return Ok(reply);
                    }
                    Ok(_) => {
                        tracing::warn!(
                            target: "mc_module::embedding::synapse",
                            %method,
                            lane_id = %lane.id,
                            "ck-mc: a Synapse reply had a different fingerprint than the lane's; the vectors are refused"
                        );
                        self.forget(module, model, lane, "fingerprint_mismatch", None);
                        return Err(Refused::Ended(Failure::Failed));
                    }
                    Err(refusal) => (refusal, false),
                },
            };
            if refusal.code == "model_loading" {
                tokio::time::sleep(refusal.retry_after.unwrap_or(LOADING_WAIT).min(left)).await;
                continue;
            }
            return Err(Refused::Said { refusal, channel });
        }
    }

    /// What a refusal of `method` on `lane` means: the lane is let go when
    /// the refusal says it no longer serves, and other failures are logged
    /// once.
    fn refused(
        &self,
        module: &str,
        model: &str,
        lane: &Lane,
        method: &str,
        refusal: &Refusal,
    ) -> Failure {
        let cause = Cause::of(&refusal.code, &lane.model);
        let unavailable = cause.is_some();
        if unavailable || LANE_GONE.contains(&refusal.code.as_str()) {
            self.forget(module, model, lane, &refusal.code, cause);
        } else if refusal.code != ON_BATTERY {
            self.note_failure(method, &refusal.code);
        }
        if unavailable {
            Failure::Unavailable(SearchFailure::Unavailable)
        } else if refusal.code == "deadline_exceeded" {
            Failure::TimedOut
        } else if TEXT_REFUSED.contains(&refusal.code.as_str()) {
            Failure::Refused(refusal.item.clone())
        } else {
            Failure::Failed
        }
    }

    /// The rows of batch job `job`, read page by page with `embed.result`
    /// until the job is done, the job fails, the job is gone, or the time
    /// for reading it runs out: `deadline`, or [`JOB_LIMIT`] after the first
    /// read, whichever comes first.
    ///
    /// Synapse keeps the job's pages, numbered from 0, and answers a request
    /// for a page that is not committed yet with the job's state instead.
    /// A job's `page_count` grows while it runs and is final only once its
    /// state is `done`, so the job is read when it is done and the next
    /// page to read is its `page_count`.
    async fn results(
        &self,
        module: &str,
        model: &str,
        lane: &Lane,
        job: &str,
        deadline: Instant,
    ) -> Result<Pages, Failure> {
        let limit = deadline.min(Instant::now() + JOB_LIMIT);
        let mut pages = Pages::default();
        let mut seen = HashSet::new();
        let mut wait = POLL_WAIT;
        let mut state = "queued";
        let mut page: u64 = 0;
        loop {
            // Synapse checked the lane's constraints when it took the batch, so
            // they are not sent again. `release` lets it delete the results ten
            // minutes after the last page was read, instead of keeping them for
            // a day: each page is read once here. An older Synapse ignores it.
            let params = json!({"job_id": job, "page": page, "release": true});
            let reply = match self
                .exchange(module, model, lane, "embed.result", &params, limit)
                .await
            {
                Ok(reply) => reply,
                Err(Refused::Said { refusal, channel })
                    if channel && refusal.code == "invalid_request" =>
                {
                    // The job id is unknown or its results expired, or the
                    // page is past the job's end. That ends this job only:
                    // nothing is wrong with the lane.
                    tracing::info!(
                        target: "mc_module::embedding::synapse",
                        job_id = %job,
                        page,
                        "ck-mc: a Synapse embedding job has no more results to read (invalid_request); its items without a vector are embedded on a later run"
                    );
                    pages.end = End::Gone;
                    return Ok(pages);
                }
                Err(_) if Instant::now() >= limit => {
                    // Out of time. The job keeps running in Synapse, and an
                    // identical batch later finds it by its request key.
                    tracing::info!(
                        target: "mc_module::embedding::synapse",
                        job_id = %job,
                        %state,
                        pages_read = page,
                        "ck-mc: stopped reading a Synapse embedding job at its time limit; its items without a vector are embedded on a later run"
                    );
                    pages.end = End::OutOfTime;
                    return Ok(pages);
                }
                // A reply from another fingerprint refuses the whole batch,
                // as it does for a batch answered inline.
                Err(Refused::Ended(failure)) => return Err(failure),
                // A failed job (its status carries the error), or a refusal
                // of the request: classified as the same refusal of
                // `embed.batch` is, keeping the rows already read.
                Err(Refused::Said { refusal, .. }) => {
                    let failure = self.refused(module, model, lane, "embed.result", &refusal);
                    pages.end = End::Failed(failure);
                    return Ok(pages);
                }
            };
            if reply["job_id"].as_str() != Some(job) {
                return Err(Failure::Unusable);
            }
            state = match reply["state"].as_str() {
                Some("queued") => "queued",
                Some("running") => "running",
                Some("done") => "done",
                _ => return Err(Failure::Unusable),
            };
            let Some(rows) = rows(&reply) else {
                if state == "done" {
                    // The last page was read while the job still ran. Its
                    // end is known only now, from the page count.
                    if page > 0 && reply["page_count"].as_u64() == Some(page) {
                        return Ok(pages);
                    }
                    return Err(Failure::Unusable);
                }
                // A status: the page is not committed yet.
                tokio::time::sleep(wait.min(limit.saturating_duration_since(Instant::now()))).await;
                wait = (wait * 2).min(POLL_WAIT_MAX);
                continue;
            };
            let count = reply["page_count"].as_u64();
            if state == "queued"
                || reply["page"].as_u64() != Some(page)
                || count.is_none_or(|count| count <= page)
            {
                return Err(Failure::Unusable);
            }
            for row in rows {
                // A row whose id came on an earlier page is taken once.
                if row["id"]
                    .as_str()
                    .is_none_or(|id| seen.insert(id.to_owned()))
                {
                    pages.rows.push(row.clone());
                }
            }
            page += 1;
            if state == "done" && count == Some(page) {
                return Ok(pages);
            }
        }
    }
}

/// How one call on a lane ended without a reply from the lane.
enum Refused {
    /// The deadline passed, or the reply came from another fingerprint
    /// (already logged, and the lane let go).
    Ended(Failure),
    /// A refusal other than `model_loading`, not yet classified. `channel`
    /// when the request itself was refused, rather than the reply carrying
    /// an `error`.
    Said { refusal: Refusal, channel: bool },
}

/// What reading a batch job came to: the rows of every page read, and why
/// reading stopped.
#[derive(Default)]
struct Pages {
    rows: Vec<Value>,
    end: End,
}

/// Why ck-mc stopped reading a batch job.
#[derive(Default)]
enum End {
    /// Every page was read.
    #[default]
    Done,
    /// Synapse knows no such job or page any more.
    Gone,
    /// The time for reading the job ran out.
    OutOfTime,
    /// The job failed, or `embed.result` was refused.
    Failed(Failure),
}

/// Why no lane serves.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Cause {
    /// No Synapse module by that id answers, or ck-mc can't reach the daemon.
    NoModule,
    /// No model of Synapse runs on this computer; the diagnostic may say why.
    NoBackend(Option<String>),
    /// `model_not_installed`, or the catalog names a default model that was
    /// never downloaded.
    NotInstalled(String),
    /// The default model is being downloaded now.
    Downloading(String),
    /// An explicit `embedding.model` does not appear in the serving catalog.
    ConfiguredNotInstalled(String),
    NoDefault,
    Unmarked,
    /// The catalog lists no lane of the model that admits requests.
    NoLane(String, Option<String>),
}

impl Cause {
    /// The cause a refusal `code` names, for `model`; `None` for a refusal
    /// that leaves the lane in use, such as a deadline.
    fn of(code: &str, model: &str) -> Option<Self> {
        match code {
            "unknown_module" | "missing_synapse" => Some(Self::NoModule),
            "backend_unavailable" => Some(Self::NoBackend(None)),
            "model_not_installed" => Some(Self::NotInstalled(model.to_owned())),
            _ => None,
        }
    }

    /// Why no row of `models.list` is the default, from the catalog of what
    /// this computer can run. Synapse lists only downloaded models, so on a
    /// new computer the default is missing there.
    fn without_default(reply: Option<&Value>) -> Self {
        match reply.and_then(|reply| catalog_diagnostics::missing_default(reply, "embed")) {
            Some(MissingDefault::Download(model)) => Self::NotInstalled(model),
            Some(MissingDefault::Downloading(model)) => Self::Downloading(model),
            Some(MissingDefault::NothingRuns) => Self::NoBackend(None),
            None => Self::NoDefault,
        }
    }

    /// Why no lane of `family` admits requests.
    fn without_lane(reply: Option<&Value>, family: String) -> Self {
        match catalog_diagnostics::explain(reply, &family, &LANE_ORDER) {
            DiagnosticCause::General(state) => Self::NoLane(family, state),
            DiagnosticCause::NotInstalled => Self::NotInstalled(family),
            DiagnosticCause::NoBackend(reasons) => Self::NoBackend(Some(reasons)),
        }
    }

    /// Log the cause with what fixes it.
    fn log(&self, module: &str) {
        match self {
            Self::NoModule => tracing::info!(
                target: "mc_module::embedding::synapse",
                %module,
                "ck-mc: semantic search is off: the Synapse module does not answer, so search uses words only. To embed without Synapse, set an HTTP endpoint in `embedding` (provider \"openai-compatible\")"
            ),
            Self::NoBackend(reasons) => tracing::info!(
                target: "mc_module::embedding::synapse",
                %module,
                backends = reasons.as_deref().map(catalog_diagnostics::log_backends),
                "ck-mc: semantic search is off: the Synapse module has no model that can run on this computer, so search uses words only. To embed without Synapse, set an HTTP endpoint in `embedding` (provider \"openai-compatible\")"
            ),
            Self::NotInstalled(model) => tracing::info!(
                target: "mc_module::embedding::synapse",
                %module,
                %model,
                "ck-mc: semantic search is off: the Synapse module has not downloaded the model, so search uses words only. Download the model with `ck synapse models download <model>`"
            ),
            Self::Downloading(model) => tracing::info!(
                target: "mc_module::embedding::synapse",
                %module,
                %model,
                "ck-mc: semantic search is off: the Synapse module's default embedding model is being downloaded, so search uses words only until it is there"
            ),
            Self::ConfiguredNotInstalled(model) => tracing::info!(
                target: "mc_module::embedding::synapse",
                %module,
                %model,
                "ck-mc: the configured embedding model is not installed on the Synapse module, so search uses words only"
            ),
            Self::NoDefault => tracing::info!(
                target: "mc_module::embedding::synapse",
                %module,
                "ck-mc: the Synapse module lists no default embedding model, so search uses words only"
            ),
            // Logged once per module, whichever of embedding and reranking
            // meets it first.
            Self::Unmarked => {}
            Self::NoLane(model, state) => tracing::info!(
                target: "mc_module::embedding::synapse",
                %module,
                %model,
                self_check = state.as_deref(),
                "ck-mc: semantic search is off: the Synapse module lists no lane for the model that admits requests, so search uses words only. Download the model with `ck synapse models download <model>`, or set an HTTP endpoint in `embedding` (provider \"openai-compatible\")"
            ),
        }
    }
}

impl Choice {
    /// Make `cause` the reason no lane serves, logging it when it changed.
    fn record(&mut self, module: &str, cause: Cause) {
        if self.cause.as_ref() != Some(&cause) {
            cause.log(module);
            self.cause = Some(cause);
        }
    }
}

/// One lane of a model, as the catalog lists it.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Lane {
    /// The lane's exact id in the catalog.
    id: String,
    /// The model family the lane serves, for diagnostics.
    model: String,
    fingerprint: String,
    /// The catalog's table epoch, sent as `required_epoch` when known.
    table_epoch: Option<i64>,
    /// The most input tokens the lane takes.
    max_tokens: u64,
    /// Texts per `embed.batch` call.
    batch: usize,
    /// About how many tokens one `embed.batch` call should carry, when the
    /// lane's row says so.
    batch_tokens: Option<u64>,
    /// The lane runs on the processor.
    processor: bool,
    question: Question,
}

/// The form a lane's model wants a search question in. Only questions use
/// it, so it is no part of the vectors' identity.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Question {
    before: String,
    after: String,
    /// The engine's template has no place for the question, so the question
    /// goes plain.
    broken: bool,
}

impl Question {
    fn of(row: &Value, lane: &str) -> Self {
        let plain = |before: &str, broken| Self {
            before: before.to_owned(),
            after: String::new(),
            broken,
        };
        match &row["query_template"] {
            Value::Null if lane.starts_with(QWEN3_EMBEDDING) => plain(QUERY_INSTRUCTION, false),
            Value::Null => plain("", false),
            template => match template.as_str().and_then(|text| text.split_once("{text}")) {
                Some((before, after)) => Self {
                    before: before.replace("{task}", TASK),
                    after: after.replace("{task}", TASK),
                    broken: false,
                },
                None => plain("", true),
            },
        }
    }
}

impl Lane {
    /// The lane in catalog `row`, when the row admits requests and names
    /// exactly one fingerprint.
    fn admitted(row: &Value, id: &str, model: &str, envelope_epoch: Option<i64>) -> Option<Self> {
        if row["serving_admission"].as_str() != Some("enabled") {
            return None;
        }
        let fingerprint = match row.get("fingerprints").and_then(Value::as_array) {
            Some(fingerprints) => match fingerprints.as_slice() {
                [only] => only.as_str()?,
                _ => return None,
            },
            None => row["fingerprint"].as_str()?,
        };
        if fingerprint.is_empty()
            || fingerprint
                .chars()
                .any(|ch| ch.is_whitespace() || ch.is_control())
        {
            return None;
        }
        let (batch, batch_tokens) = match &row["recommended_batch"] {
            Value::Object(policy) => {
                let number = |key| policy.get(key).and_then(crate::config::integer);
                (number("rows"), number("token_budget"))
            }
            value => (crate::config::integer(value), None),
        };
        Some(Self {
            id: id.to_owned(),
            model: model.to_owned(),
            fingerprint: fingerprint.to_owned(),
            table_epoch: row["table_epoch"].as_i64().or(envelope_epoch),
            max_tokens: crate::config::integer(&row["max_tokens"])
                .filter(|tokens| *tokens > SPECIAL_TOKENS)
                .unwrap_or(DEFAULT_MAX_TOKENS),
            batch: batch.map_or(DEFAULT_BATCH, |rows| {
                rows.clamp(1, MAX_BATCH as u64) as usize
            }),
            batch_tokens: batch_tokens.filter(|tokens| *tokens > 0),
            processor: row["device_class"].as_str() == Some("cpu"),
            question: Question::of(row, id),
        })
    }

    fn identity(&self) -> String {
        identity(&self.id, &self.fingerprint)
    }

    fn byte_level(&self) -> bool {
        BYTE_LEVEL.iter().any(|family| self.id.starts_with(family))
    }

    /// The most `text` can cost in tokens, whatever is in it, without the
    /// start and end tokens. A byte-level tokenizer (Qwen3, GTE) makes at most
    /// one token of each byte. Bekko's comes from Gemma 2 and does so too,
    /// except that a line break is a token of its own and the text behind it,
    /// like the text at the start, gets a mark in front that can be one more
    /// token. Lines of digits really cost that much. A family not known here
    /// is counted the careful way as well.
    fn weight(&self, text: &str) -> usize {
        text.len()
            + if self.byte_level() {
                0
            } else {
                text.matches('\n').count()
            }
    }

    /// The most an input may weigh ([`Self::weight`]) to stay within the
    /// lane's token limit.
    fn input_limit(&self) -> usize {
        let start_mark = u64::from(!self.byte_level());
        self.max_tokens
            .saturating_sub(SPECIAL_TOKENS + start_mark)
            .max(1) as usize
    }

    /// Cut `text` at a character boundary to weigh at most `limit`, keeping
    /// its start.
    fn cut(&self, text: &mut String, limit: usize) {
        if self.weight(text) <= limit {
            return;
        }
        let mut weight = 0;
        let end = text
            .char_indices()
            .find(|(at, char)| {
                weight += self.weight(&text[*at..at + char.len_utf8()]);
                weight > limit
            })
            .map_or(text.len(), |(at, _)| at);
        text.truncate(end);
    }

    /// The text sent for a search question: the model's form around the
    /// question. Only the question is cut to fit.
    fn asked(&self, query: &str) -> String {
        let Question { before, after, .. } = &self.question;
        let mut query = if query.trim().is_empty() { " " } else { query }.to_owned();
        let form = self.weight(before) + self.weight(after);
        self.cut(&mut query, self.input_limit().saturating_sub(form));
        format!("{before}{query}{after}")
    }

    /// How `inputs` are divided over `embed.batch` calls: a group ends at the
    /// number of texts or of tokens the lane recommends, whichever comes
    /// first. A text larger than the recommended tokens goes alone.
    fn groups(&self, inputs: &[String]) -> Vec<Range<usize>> {
        let budget = self.batch_tokens.unwrap_or(u64::MAX);
        let mut groups = Vec::new();
        let (mut start, mut tokens) = (0, 0_u64);
        for (index, input) in inputs.iter().enumerate() {
            let more = crate::tokens::bytes(input.len() as u64);
            if index > start && (index - start == self.batch || tokens + more > budget) {
                groups.push(start..index);
                (start, tokens) = (index, 0);
            }
            tokens += more;
        }
        groups.push(start..inputs.len());
        groups
    }

    /// How long one group may take; `usual` on a graphics card.
    fn group_time(&self, usual: Duration) -> Duration {
        if self.processor {
            usual.max(PROCESSOR_GROUP_TIME)
        } else {
            usual
        }
    }

    /// Name the lane, its fingerprint and its table epoch in a request.
    fn constrain(&self, params: &mut Value) {
        params["model"] = json!(self.id);
        params["required_fingerprint"] = json!(self.fingerprint);
        if let Some(epoch) = self.table_epoch {
            params["required_epoch"] = json!(epoch);
        }
        params["allow_equivalent"] = json!(false);
    }

    /// Whether `reply` comes from this lane: every fingerprint and table
    /// epoch it names, at the top or on a vector row, is the lane's, and
    /// every vector row is covered by a fingerprint.
    fn made(&self, reply: &Value) -> bool {
        fn named(value: &Value) -> Option<&str> {
            value
                .get("fingerprint")
                .or_else(|| value.get("served_fingerprint"))
                .and_then(Value::as_str)
        }
        let epoch = |value: &Value| match (
            value.get("table_epoch").and_then(Value::as_i64),
            self.table_epoch,
        ) {
            (Some(served), Some(pinned)) => served == pinned,
            _ => true,
        };
        let envelope = named(reply);
        if envelope.is_some_and(|served| served != self.fingerprint) || !epoch(reply) {
            return false;
        }
        rows(reply).is_none_or(|rows| {
            rows.iter()
                .all(|row| named(row).or(envelope) == Some(self.fingerprint.as_str()) && epoch(row))
        })
    }
}

/// A lane's vector identity, by 0.49's formula: `synapse:v1:` and the
/// SHA-256 of the stable JSON (keys sorted) of `{model, fingerprint}`.
fn identity(model: &str, fingerprint: &str) -> String {
    let stable = format!(
        "{{\"fingerprint\":{},\"model\":{}}}",
        json!(fingerprint),
        json!(model)
    );
    format!("synapse:v1:{:x}", Sha256::digest(stable.as_bytes()))
}

#[derive(Debug, PartialEq, Eq)]
enum Missing<'a> {
    Configured,
    Default,
    Unadmitted(&'a str),
}

fn choose<'a>(
    rows: &'a [Value],
    epoch: Option<i64>,
    configured: &'a str,
) -> Result<Lane, Missing<'a>> {
    fn id(row: &Value) -> &str {
        row.get("model_id")
            .or_else(|| row.get("model"))
            .and_then(Value::as_str)
            .unwrap_or_default()
    }
    if configured.is_empty() {
        let row = catalog_diagnostics::default_row(rows, "embed").ok_or(Missing::Default)?;
        let lane = id(row);
        if lane.is_empty() {
            return Err(Missing::Default);
        }
        let family = catalog_diagnostics::model_family(lane, &LANE_ORDER);
        return Lane::admitted(row, lane, family, epoch).ok_or(Missing::Unadmitted(family));
    }
    // An explicit model keeps its backend preference, independent of marks.
    let mut found = false;
    for suffix in LANE_ORDER {
        let lane = format!("{configured}-{suffix}");
        for row in rows.iter().filter(|row| id(row) == lane) {
            found = true;
            if let Some(admitted) = Lane::admitted(row, &lane, configured, epoch) {
                return Ok(admitted);
            }
        }
    }
    Err(if found {
        Missing::Unadmitted(configured)
    } else {
        Missing::Configured
    })
}

/// A reply's body: its `result` member when it has one, with any `payload`
/// object's members added. A body carrying an `error` is that refusal.
fn body(reply: Value) -> Result<Value, Refusal> {
    let mut reply = reply;
    let mut body = match reply.get_mut("result") {
        Some(result) => result.take(),
        None => reply,
    };
    if let Some(error) = body.get("error") {
        let code = error["code"].as_str().unwrap_or("synapse_error");
        return Err(Refusal {
            code: code.to_owned(),
            retry_after: retry_after(error).or_else(|| error.get("detail").and_then(retry_after)),
            item: error.get("details").and_then(item),
        });
    }
    let Value::Object(members) = &mut body else {
        return Err(Refusal::new("validation"));
    };
    if let Some(Value::Object(payload)) = members.remove("payload") {
        members.extend(payload);
    }
    Ok(body)
}

/// A reply's vector rows: `vectors`, `items` or `results`.
fn rows(reply: &Value) -> Option<&Vec<Value>> {
    ["vectors", "items", "results"]
        .iter()
        .find_map(|key| reply.get(*key).and_then(Value::as_array))
}

/// A row's vector, when it is a non-empty list of finite numbers.
fn vector(row: &Value) -> Option<Vec<f32>> {
    let values = row
        .get("vector")
        .or_else(|| row.get("embedding"))?
        .as_array()?;
    let vector: Vec<f32> = values
        .iter()
        .map(|value| value.as_f64().map(|value| value as f32))
        .collect::<Option<_>>()?;
    (!vector.is_empty() && vector.iter().all(|value| value.is_finite())).then_some(vector)
}

fn sha256_hex(text: &str) -> String {
    format!("{:x}", Sha256::digest(text.as_bytes()))
}

/// JSON with every object's keys in sorted order, as 0.49's `stableJson`.
fn stable(value: &Value) -> String {
    match value {
        Value::Object(members) => {
            let mut keys: Vec<&String> = members.keys().collect();
            keys.sort();
            let members: Vec<String> = keys
                .into_iter()
                .map(|key| format!("{}:{}", json!(key), stable(&members[key])))
                .collect();
            format!("{{{}}}", members.join(","))
        }
        Value::Array(items) => format!(
            "[{}]",
            items.iter().map(stable).collect::<Vec<_>>().join(",")
        ),
        other => other.to_string(),
    }
}

/// The idempotency key of one `embed.batch` page, as 0.49 derived it.
fn request_key(lane: &Lane, ids: &[String], hashes: &[String]) -> String {
    let mut request = json!({
        "op": "embed.batch",
        "ids": ids,
        "content_sha256": hashes,
    });
    lane.constrain(&mut request);
    sha256_hex(&stable(&request))
}

/// How an embedding request ended without vectors.
enum Failure {
    /// No lane was obtained. Timing still says `unavailable`; the reason is for the answer.
    Unavailable(SearchFailure),
    TimedOut,
    Failed,
    /// The lane won't take one of the texts ([`TEXT_REFUSED`]): the item, when
    /// the refusal names it.
    Refused(Option<String>),
    /// An answer with no usable vector.
    Unusable,
}

impl Failure {
    fn word(&self) -> &'static str {
        match self {
            Self::Unavailable(_) => "unavailable",
            Self::TimedOut => "timeout",
            Self::Failed | Self::Refused(_) => "failed",
            Self::Unusable => "unusable",
        }
    }

    fn reason(self) -> SearchFailure {
        match self {
            Self::Unavailable(reason) => reason,
            Self::TimedOut => SearchFailure::TimedOut,
            Self::Failed | Self::Refused(_) | Self::Unusable => SearchFailure::Failed,
        }
    }
}

/// A Synapse embedding provider, as the settings name it.
#[derive(Clone)]
pub struct Synapse {
    /// The Synapse module id: `synapse`, or the user's `embedding.module`.
    module: String,
    /// The model `embedding.model` names; empty uses the catalog's task default.
    model: String,
    /// `embedding.max_input_tokens`: the size history is chunked to.
    max_input_tokens: Option<u64>,
    /// `None` outside the module, where nothing is embedded.
    link: Option<Arc<Link>>,
    /// The lane this provider uses for its life, set the first time it
    /// learns of one; `Some(None)` when no lane served then, so it embeds
    /// nothing.
    bound: Arc<OnceLock<Option<Lane>>>,
    fetch_timeout: Duration,
    query_timeout: Duration,
}

impl std::fmt::Debug for Synapse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Synapse")
            .field("module", &self.module)
            .field("model", &self.model)
            .finish_non_exhaustive()
    }
}

impl Synapse {
    pub(crate) fn new(
        module: String,
        model: String,
        max_input_tokens: Option<u64>,
        fetch_timeout: Duration,
        query_timeout: Duration,
    ) -> Self {
        Self {
            module,
            model,
            max_input_tokens,
            link: None,
            bound: Arc::default(),
            fetch_timeout,
            query_timeout,
        }
    }

    pub fn module(&self) -> &str {
        &self.module
    }

    pub fn model(&self) -> &str {
        &self.model
    }

    /// This provider, calling Synapse through `link`.
    pub(crate) fn with_link(mut self, link: Arc<Link>) -> Self {
        self.link = Some(link);
        self.bound = Arc::default();
        self
    }

    /// A copy that learns its lane afresh.
    pub(crate) fn unbound(&self) -> Self {
        Self {
            bound: Arc::default(),
            ..self.clone()
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn with_timeouts(mut self, fetch: Duration, query: Duration) -> Self {
        self.fetch_timeout = fetch;
        self.query_timeout = query;
        self
    }

    /// The bound lane, binding this provider now to the lane pinned now when
    /// it has none.
    fn bound_now(&self) -> Option<&Lane> {
        self.bound
            .get_or_init(|| {
                self.link
                    .as_ref()
                    .and_then(|link| link.pinned(&self.module, &self.model))
            })
            .as_ref()
    }

    /// The bound lane, listing the catalog first when this provider has none.
    async fn bound_lane(&self) -> Result<(Arc<Link>, Lane), SearchFailure> {
        let link = self.link.as_ref().ok_or(SearchFailure::Unavailable)?;
        if let Some(Some(lane)) = self.bound.get() {
            return Ok((Arc::clone(link), lane.clone()));
        }
        // Even a provider already bound to no lane refreshes the catalog for
        // future providers, but does not adopt a newly discovered lane.
        let lane = link.lane(&self.module, &self.model).await;
        let reason = lane
            .as_ref()
            .err()
            .copied()
            .unwrap_or(SearchFailure::Unavailable);
        self.bound
            .get_or_init(|| lane.ok())
            .clone()
            .map(|lane| (Arc::clone(link), lane))
            .ok_or(reason)
    }

    /// Learn the lane before the first id is read, so a run that reads ids
    /// before it embeds uses one lane throughout. `false` when no lane serves.
    pub async fn prepare(&self) -> bool {
        self.bound_lane().await.is_ok()
    }

    /// The id this provider's vectors are stored under.
    pub fn model_id(&self) -> String {
        self.bound_now()
            .map_or_else(|| PENDING.to_owned(), Lane::identity)
    }

    /// [`Self::model_id`], or `None` while no lane serves.
    pub(crate) fn serving_model_id(&self) -> Option<String> {
        self.bound_now().map(Lane::identity)
    }

    /// The size history is chunked to: `embedding.max_input_tokens` or the
    /// default, at most what fits the lane. Chunks are sized at about four
    /// bytes a token and must stay within [`Lane::input_limit`].
    pub fn chunk_max_input_tokens(&self) -> u64 {
        let limit = self
            .bound_now()
            .map_or(DEFAULT_MAX_TOKENS, |lane| lane.max_tokens);
        let fits = (limit.saturating_sub(SPECIAL_TOKENS) / 4).max(1);
        self.max_input_tokens
            .unwrap_or(super::DEFAULT_CHUNK_MAX_INPUT_TOKENS)
            .min(fits)
    }

    pub fn fetch_timeout(&self) -> Duration {
        self.fetch_timeout
    }

    pub fn query_timeout(&self) -> Duration {
        self.query_timeout
    }

    /// Embed a search query, in the form the lane's model wants, within
    /// `timeout`, and a word on how it ended (as
    /// [`super::Provider::embed_search_query_traced`]).
    pub async fn query(&self, query: &str, timeout: Duration) -> (Option<Vec<f32>>, &'static str) {
        let (vector, timing) = self.query_outcome(query, timeout).await;
        (vector.ok(), timing)
    }

    pub(crate) async fn query_outcome(
        &self,
        query: &str,
        timeout: Duration,
    ) -> (Result<Vec<f32>, SearchFailure>, &'static str) {
        let deadline = Instant::now() + timeout;
        let work = async {
            let (link, lane) = self.bound_lane().await.map_err(Failure::Unavailable)?;
            if lane.question.broken {
                link.note_broken_template(&self.module, &lane);
            }
            let mut params = json!({
                "id": "query",
                "text": lane.asked(query),
                "purpose": "query",
                "deadline_ms": timeout.as_millis() as u64,
            });
            lane.constrain(&mut params);
            let reply = link
                .send(
                    &self.module,
                    &self.model,
                    &lane,
                    "embed.query",
                    &params,
                    deadline,
                )
                .await?;
            let rows = rows(&reply).ok_or(Failure::Unusable)?;
            let row = match rows.as_slice() {
                [only] => only,
                _ => rows
                    .iter()
                    .find(|row| row["id"] == "query")
                    .ok_or(Failure::Unusable)?,
            };
            vector(row).ok_or(Failure::Unusable)
        };
        match tokio::time::timeout(timeout, work).await {
            Ok(Ok(vector)) => (Ok(vector), "ok"),
            Ok(Err(failure)) => {
                let timing = failure.word();
                (Err(failure.reason()), timing)
            }
            Err(_) => (Err(SearchFailure::TimedOut), "timeout"),
        }
    }

    /// Embed stored texts as they are, one slot per text in order.
    ///
    /// The texts go in groups ([`Lane::groups`]), each with a time limit of
    /// its own, so a slow lane loses at most the group it is working on. The
    /// first group that fails or runs out of time ends the call, and no group
    /// starts once `until` has passed. The vectors made by then are returned;
    /// a `None` slot is a text to embed on a later run. A text the lane
    /// refuses costs only itself its vector when the refusal names it, and
    /// its group otherwise.
    ///
    /// When not one text got a vector, a failure is an error, and so is a
    /// refusal: the caller can then send the texts one by one.
    pub(crate) async fn documents(
        &self,
        texts: &[String],
        until: Option<Instant>,
        can_wait: bool,
    ) -> Result<Vec<Option<Vec<f32>>>, DocumentsFailure> {
        if texts.is_empty() {
            return Ok(Vec::new());
        }
        let Ok(Ok((link, lane))) =
            tokio::time::timeout(self.fetch_timeout, self.bound_lane()).await
        else {
            return Err(DocumentsFailure::Failed);
        };
        let inputs: Vec<String> = texts
            .iter()
            .map(|text| {
                let mut input = if text.trim().is_empty() { " " } else { text }.to_owned();
                lane.cut(&mut input, lane.input_limit());
                input
            })
            .collect();
        let mut slots: Vec<Option<Vec<f32>>> = vec![None; inputs.len()];
        let (mut refused, mut failed) = (false, false);
        'groups: for group in lane.groups(&inputs) {
            if group.start > 0 && until.is_some_and(|until| Instant::now() >= until) {
                break;
            }
            let deadline = Instant::now() + lane.group_time(self.fetch_timeout);
            let mut sent: Vec<usize> = group.collect();
            loop {
                let batch = self.batch(&link, &lane, (&inputs, &sent), can_wait, deadline);
                let (found, ended) = match tokio::time::timeout_at(deadline, batch).await {
                    Ok(Ok(answer)) => answer,
                    Ok(Err(failure)) => (Vec::new(), Some(failure)),
                    Err(_) => (Vec::new(), Some(Failure::TimedOut)),
                };
                for (index, vector) in found {
                    slots[index] = vector;
                }
                match ended {
                    None => break,
                    Some(Failure::Refused(item)) => {
                        refused = true;
                        let named = item
                            .and_then(|item| sent.iter().position(|index| item_id(*index) == item));
                        match named {
                            Some(at) if sent.len() > 1 => sent.remove(at),
                            _ => break,
                        };
                    }
                    Some(_) => {
                        failed = true;
                        break 'groups;
                    }
                }
            }
        }
        // One lane gives one width; a reply mixing widths is not used.
        let mut widths = slots.iter().flatten().map(Vec::len);
        let first = widths.next();
        if widths.any(|width| Some(width) != first) {
            return Err(DocumentsFailure::Failed);
        }
        match first {
            None if failed => Err(DocumentsFailure::Failed),
            None if refused => Err(DocumentsFailure::Refused),
            _ => Ok(slots),
        }
    }

    /// One `embed.batch` call with the texts of `inputs` that `sent` counts
    /// up, and its job's pages when Synapse makes it a job: each text's
    /// vector, `None` when it was unusable, and how the batch ended when that
    /// was early.
    async fn batch(
        &self,
        link: &Link,
        lane: &Lane,
        (inputs, sent): (&[String], &[usize]),
        can_wait: bool,
        deadline: Instant,
    ) -> Result<(Vec<Embedded>, Option<Failure>), Failure> {
        let ids: Vec<String> = sent.iter().map(|index| item_id(*index)).collect();
        let hashes: Vec<String> = sent
            .iter()
            .map(|index| sha256_hex(&inputs[*index]))
            .collect();
        let key = request_key(lane, &ids, &hashes);
        let items: Vec<Value> = ids
            .iter()
            .zip(sent)
            .zip(&hashes)
            .map(|((id, index), hash)| {
                json!({"id": id, "text": inputs[*index], "content_sha256": hash})
            })
            .collect();
        let mut params = json!({"items": items, "request_key": key, "purpose": "passage"});
        if can_wait {
            params["can_wait"] = true.into();
        }
        lane.constrain(&mut params);
        let reply = link
            .send(
                &self.module,
                &self.model,
                lane,
                "embed.batch",
                &params,
                deadline,
            )
            .await?;
        let (rows, end) = match reply["job_id"].as_str() {
            Some(job) => {
                let pages = link
                    .results(&self.module, &self.model, lane, job, deadline)
                    .await?;
                (pages.rows, pages.end)
            }
            None => (rows(&reply).cloned().ok_or(Failure::Unusable)?, End::Done),
        };
        let found = rows
            .iter()
            .map(|row| {
                let id = row["id"].as_str()?;
                let at = ids.iter().position(|known| known == id)?;
                Some((sent[at], vector(row)))
            })
            .collect::<Option<_>>()
            .ok_or(Failure::Unusable)?;
        // A job Synapse no longer knows ends only itself.
        let ended = match end {
            End::Done | End::Gone => None,
            End::OutOfTime => Some(Failure::TimedOut),
            End::Failed(failure) => Some(failure),
        };
        Ok((found, ended))
    }
}

/// A text's place in a call, and its vector when that was usable.
type Embedded = (usize, Option<Vec<f32>>);

/// The name a text goes by in a batch: its place in the call.
fn item_id(index: usize) -> String {
    format!("item:{index}")
}
