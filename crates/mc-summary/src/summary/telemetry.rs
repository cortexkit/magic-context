//! Historian telemetry keeps only routing identifiers, fixed labels and counts.
//! Publication and the optional second turn carry the same record. Dropping
//! its final reference queues the batch without waiting for SQLite.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use cortexkit_role_compaction::read::SessionRef;
use cortexkit_role_compaction::setup::ModelRef;
use cortexkit_role_llm_runner::usage::RunUsage;
use rusqlite::{params, Connection};
use serde_json::json;

use super::run::{now_ms, ObservedSend, SummaryError};
use super::validate::ValidatedChunk;
use crate::search::background::HistorianWriter;

#[derive(Clone, Debug)]
pub struct Record(Arc<Mutex<Pending>>);

#[derive(Debug)]
struct Pending {
    writer: HistorianWriter,
    started: Instant,
    timing_sealed: bool,
    run: Option<Box<Finished>>,
}

#[derive(Debug)]
pub(crate) struct Finished {
    owner: SessionRef,
    trigger: Option<&'static str>,
    ended_at: i64,
    duration_ms: u64,
    chunk: Option<Chunk>,
    reply: Reply,
    output: Option<Stored>,
    requests: Vec<Invocation>,
    not_sent: usize,
    unconfirmed: usize,
    stretch_chars: Option<[usize; 4]>,
    stretch_index: Option<i64>,
    stretch_rewrite: bool,
    stretch_failures: Vec<StretchFailure>,
    run_kind: &'static str,
    recovered: bool,
    status: &'static str,
    reason: Option<&'static str>,
}

#[derive(Debug, serde::Serialize)]
struct StretchFailure {
    model: String,
    cause: &'static str,
    over_form_chars: [Option<usize>; 4],
}

#[derive(Debug)]
struct Chunk {
    first: u64,
    last: u64,
    chars: usize,
    messages: usize,
}

#[derive(Debug, Default)]
struct Reply {
    next: Option<u64>,
    facts: BTreeMap<String, usize>,
    events: usize,
    discarded_last: bool,
}

#[derive(Debug)]
struct Stored {
    count: usize,
    first_id: Option<i64>,
    last_id: Option<i64>,
    events: usize,
    promoted: usize,
    pack_refused: usize,
    pack_changed: usize,
    importance_min: Option<u64>,
    importance_max: Option<u64>,
    importance_avg: Option<f64>,
    tier_chars: [usize; 4],
    legacy: bool,
    publication_id: Option<String>,
}

#[derive(Debug)]
struct Invocation {
    pass: Pass,
    provider: String,
    model: String,
    started_at: i64,
    ended_at: i64,
    error: Option<&'static str>,
    person_ending: bool,
    usage: Option<RunUsage>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Pass {
    One,
    Two,
    FactCheck,
    #[allow(dead_code)] // Used by the background stretch writer.
    Stretch,
    #[allow(dead_code)]
    StretchShorten,
}

impl Pass {
    fn task(self) -> &'static str {
        match self {
            Self::One => "turn_one",
            Self::Two => "turn_two",
            Self::FactCheck => "fact_check",
            Self::Stretch => "stretch",
            Self::StretchShorten => "stretch-shorten",
        }
    }

    fn starts_child(self) -> bool {
        matches!(self, Self::One | Self::Stretch)
    }
}

impl Record {
    pub fn start(
        writer: HistorianWriter,
        owner: SessionRef,
        trigger: Option<&'static str>,
    ) -> Self {
        Self::start_run(
            writer,
            owner,
            trigger,
            "incremental",
            "publication_abandoned",
            None,
        )
    }

    #[allow(dead_code)] // Used by the background stretch writer.
    pub(crate) fn start_stretch(writer: HistorianWriter, owner: SessionRef, index: i64) -> Self {
        Self::start_run(
            writer,
            owner,
            None,
            "stretch",
            "stretch_abandoned",
            Some(index),
        )
    }

    fn start_run(
        writer: HistorianWriter,
        owner: SessionRef,
        trigger: Option<&'static str>,
        run_kind: &'static str,
        abandoned: &'static str,
        stretch_index: Option<i64>,
    ) -> Self {
        Self(Arc::new(Mutex::new(Pending {
            writer,
            started: Instant::now(),
            timing_sealed: false,
            run: Some(Box::new(Finished {
                owner,
                trigger,
                ended_at: 0,
                duration_ms: 0,
                chunk: None,
                reply: Reply::default(),
                output: None,
                requests: Vec::new(),
                not_sent: 0,
                unconfirmed: 0,
                stretch_chars: None,
                stretch_index,
                stretch_rewrite: false,
                stretch_failures: Vec::new(),
                run_kind,
                recovered: false,
                status: "failed",
                reason: Some(abandoned),
            })),
        })))
    }

    fn update(&self, apply: impl FnOnce(&mut Finished)) {
        let mut pending = self.0.lock().unwrap_or_else(|error| error.into_inner());
        if let Some(run) = &mut pending.run {
            apply(run);
        }
    }

    pub(crate) fn chunk(&self, first: u64, last: u64, messages: usize, rendered: &str) {
        let chars = chars(rendered);
        self.update(|run| {
            run.chunk = Some(Chunk {
                first,
                last,
                chars,
                messages,
            })
        });
    }

    pub(crate) fn observed(
        &self,
        pass: Pass,
        model: &ModelRef,
        observed: ObservedSend,
        spent: bool,
        error: Option<&'static str>,
    ) {
        self.update(|run| {
            run.not_sent += observed.not_sent;
            let Some(started_at) = observed.sent_at else {
                return;
            };
            let stopped = error == Some("stopped");
            // A confirmed run with a stop still has an invocation even if
            // we stopped waiting before the runner reported usage or its end.
            if spent
                || (observed.finished && !observed.never_delivered)
                || (stopped && observed.run_id.is_some())
            {
                run.requests.push(Invocation {
                    pass,
                    provider: model.provider.clone(),
                    model: model.model.clone(),
                    started_at,
                    ended_at: now_ms().max(started_at),
                    error: if stopped {
                        error
                    } else {
                        error.map(|error| observed.error_class.unwrap_or(error))
                    },
                    person_ending: observed.person_ending,
                    usage: observed.usage,
                });
            } else if observed.never_delivered {
                run.not_sent += 1;
            } else {
                run.unconfirmed += 1;
            }
        });
    }

    pub(crate) fn invalid_reply(&self) {
        self.update(|run| {
            if let Some(request) = run.requests.last_mut() {
                request.error = Some("invalid_turn_one_reply");
            }
        });
    }

    #[allow(dead_code)] // Used by the background stretch writer.
    pub(crate) fn stretch_reply_failed(
        &self,
        model: &str,
        cause: &'static str,
        over_form_chars: [Option<usize>; 4],
    ) {
        self.update(|run| {
            run.stretch_failures.push(StretchFailure {
                model: model.to_owned(),
                cause,
                over_form_chars,
            });
            if let Some(request) = run.requests.last_mut() {
                request.error.get_or_insert(cause);
            }
        });
    }

    #[allow(dead_code)] // Used by the background stretch writer.
    pub(crate) fn stretch_succeeded(&self, forms: &[Option<String>; 4], recovered: bool) {
        self.update(|run| {
            run.status = "success";
            run.reason = None;
            run.recovered = recovered;
            run.stretch_chars = Some(
                forms
                    .each_ref()
                    .map(|form| form.as_deref().map_or(0, |body| body.chars().count())),
            );
        });
    }

    /// The run read the answer of a first turn an earlier module process
    /// sent, instead of sending one ([`super::follow`]).
    pub(crate) fn followed(&self) {
        self.update(|run| run.recovered = true);
    }

    #[cfg(test)]
    pub(crate) fn is_recovered(&self) -> bool {
        let pending = self.0.lock().unwrap_or_else(|error| error.into_inner());
        pending.run.as_ref().is_some_and(|run| run.recovered)
    }

    #[allow(dead_code)] // Used by the background stretch writer.
    pub(crate) fn stretch_ended(&self, attempted: bool, reason: &'static str) {
        self.update(|run| {
            run.status = if attempted { "failed" } else { "noop" };
            run.reason = Some(reason);
        });
    }

    pub fn stretch_stopped(&self) {
        self.update(|run| {
            run.status = "stopped";
            run.reason = None;
        });
    }

    /// A stretch may wait for SQLite after its model work is done. Its run
    /// record keeps the model's timing, not the time spent retrying the save.
    pub fn seal_stretch_timing(&self) {
        self.0
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .seal_timing();
    }

    pub fn stretch_rewrite_stored(&self) {
        self.update(|run| run.stretch_rewrite = true);
    }

    pub fn ended_early(&self, error: Option<&SummaryError>) {
        self.update(|run| {
            (run.status, run.reason) = match error {
                None => ("noop", None),
                Some(error) if error.input_deleted() => ("noop", Some("input_deleted")),
                Some(SummaryError::SessionStopped(_)) => ("stopped", None),
                Some(SummaryError::AccountWait(wait)) if wait.person_ending.is_some() => {
                    ("noop", error.map(summary_error_class))
                }
                Some(SummaryError::AccountWait(_) | SummaryError::NeverRan(_))
                    if run.requests.is_empty() =>
                {
                    ("noop", error.map(summary_error_class))
                }
                Some(_) if run.unconfirmed != 0 => ("failed", Some("unconfirmed")),
                Some(error) => (
                    "failed",
                    Some(
                        if matches!(
                            error,
                            SummaryError::Failed(_)
                                | SummaryError::NoModel { .. }
                                | SummaryError::TranscriptReadWait(_)
                                | SummaryError::RetryableSend { .. }
                                | SummaryError::RunFailed(_)
                                | SummaryError::PaidThenWait { .. }
                        ) {
                            run.requests
                                .iter()
                                .rev()
                                .find(|request| !request.person_ending)
                                .and_then(|request| request.error)
                                .unwrap_or_else(|| summary_error_class(error))
                        } else {
                            summary_error_class(error)
                        },
                    ),
                ),
            };
        });
    }

    pub(crate) fn reply(&self, validated: &ValidatedChunk) {
        self.update(|run| {
            run.reply = Reply {
                next: Some(validated.unprocessed_from),
                events: validated.events.len(),
                discarded_last: validated.discarded_last,
                ..Reply::default()
            };
            for fact in &validated.facts {
                // The key is a tag of the session's profile: validation
                // admits a fact under no other tag.
                *run.reply.facts.entry(fact.category.clone()).or_default() += 1;
            }
        });
    }

    pub fn stale(&self) {
        self.update(|run| run.reason = Some("transcript_changed"));
    }

    pub fn published(
        &self,
        validated: &ValidatedChunk,
        ids: &[i64],
        events: usize,
        publication_id: Option<&str>,
    ) {
        let mut tier_chars = [0; 4];
        let mut legacy = false;
        for c in &validated.compartments {
            legacy |= c.p1.as_deref().is_none_or(str::is_empty);
            for (total, tier) in tier_chars.iter_mut().zip([&c.p1, &c.p2, &c.p3, &c.p4]) {
                *total += tier.as_deref().map_or(0, chars);
            }
        }
        let scores = || {
            validated
                .compartments
                .iter()
                .map(|c| c.importance.unwrap_or(50))
        };
        self.update(|run| {
            run.status = "success";
            run.reason = None;
            run.output = Some(Stored {
                count: ids.len(),
                first_id: ids.iter().min().copied(),
                last_id: ids.iter().max().copied(),
                events,
                promoted: 0,
                pack_refused: 0,
                pack_changed: 0,
                importance_min: scores().min(),
                importance_max: scores().max(),
                importance_avg: (!ids.is_empty())
                    .then(|| scores().sum::<u64>() as f64 / ids.len() as f64),
                tier_chars,
                legacy,
                publication_id: publication_id.map(str::to_owned),
            });
        });
    }

    pub(crate) fn promoted(&self, publication_id: &str) {
        self.update(|run| {
            if let Some(output) = &mut run.output {
                if output.publication_id.as_deref() == Some(publication_id) {
                    output.promoted += 1;
                }
            }
        });
    }

    pub(crate) fn pack_rejected(&self, reason: &str, count: usize) {
        self.update(|run| {
            if let Some(output) = &mut run.output {
                match reason {
                    "memory_pack_refused" => output.pack_refused += count,
                    "memory_pack_changed" => output.pack_changed += count,
                    _ => {}
                }
            }
        });
    }
}

impl Pending {
    fn seal_timing(&mut self) {
        if self.timing_sealed {
            return;
        }
        if let Some(run) = &mut self.run {
            run.ended_at = now_ms();
            run.duration_ms = self.started.elapsed().as_millis().min(u64::MAX as u128) as u64;
        }
        self.timing_sealed = true;
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        self.seal_timing();
        if let Some(run) = self.run.take() {
            self.writer.record(Box::new(move |conn| run.insert(conn)));
        }
    }
}

/// Match the plugin's JavaScript string lengths, including supplementary characters.
fn chars(text: &str) -> usize {
    text.encode_utf16().count()
}

pub fn summary_error_class(error: &SummaryError) -> &'static str {
    match error {
        SummaryError::Payer(_) => "payer_wait",
        SummaryError::AccountWait(_) => "account_wait",
        SummaryError::NeverRan(_) => "never_ran",
        SummaryError::Uncertain(_) | SummaryError::OutcomeUnknown(_) => "unconfirmed",
        SummaryError::SessionStopped(_) if error.input_deleted() => "input_deleted",
        SummaryError::StoppedBeforeSend | SummaryError::SessionStopped(_) => "stopped",
        SummaryError::PackChanged => "pack_changed",
        SummaryError::InputDeleted => "input_deleted",
        SummaryError::NothingToShow { .. } => "nothing_to_show",
        SummaryError::RunFailed(_) | SummaryError::RetryableSend { .. } => "provider_error",
        SummaryError::Failed(message)
        | SummaryError::NoModel { error: message, .. }
        | SummaryError::TranscriptReadWait(message)
        | SummaryError::PaidThenWait { error: message, .. } => {
            if message.starts_with("prompt_over_window:") {
                "prompt_over_window"
            } else if message.starts_with("the run did not finish in time") {
                "timeout"
            } else if message.starts_with("invalid turn-one reply:") {
                "invalid_turn_one_reply"
            } else if message.starts_with("the reply hit its output limit") {
                "output_limit"
            } else {
                "provider_error"
            }
        }
    }
}

fn integer(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

impl Finished {
    pub(crate) fn insert(&self, conn: &mut Connection) -> rusqlite::Result<()> {
        // One short transaction prevents partially linked telemetry if an insert fails.
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let mut turn_one = None;
        for request in &self.requests {
            let usage = request.usage.as_ref();
            let count = |value: Option<u64>| integer(value.unwrap_or_default());
            // The dashboard draws an error icon for any nonempty error
            // column, even on an aborted invocation.
            let display_error = request.error.filter(|error| *error != "stopped");
            tx.execute(
                "INSERT INTO subagent_invocations (session_id, harness, subagent, task, provider_id, model_id,
                    started_at, ended_at, status, input_tokens, output_tokens, cache_read_tokens,
                    cache_write_tokens, error, parent_invocation_id)
                 VALUES (?1, ?2, 'historian', ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
                params![self.owner.session, self.owner.harness, request.pass.task(), request.provider,
                    request.model, request.started_at, request.ended_at,
                     match request.error { None => "completed", Some("stopped") => "aborted", Some(_) => "failed" },
                    count(usage.and_then(|u| u.input_tokens)), count(usage.and_then(|u| u.output_tokens)),
                    count(usage.and_then(|u| u.cached_input_tokens)), count(usage.and_then(|u| u.cache_write_tokens)),
                     display_error, (!request.pass.starts_child()).then_some(turn_one).flatten()],
            )?;
            if request.pass.starts_child() {
                turn_one = Some(tx.last_insert_rowid());
            }
        }
        let chunk = self.chunk.as_ref();
        let output = self.output.as_ref();
        let mut counters = serde_json::to_value(&self.reply.facts).expect("numeric fact counts");
        counters["facts_promoted"] = json!(output.map_or(0, |o| o.promoted));
        if let Some(output) = output {
            if output.pack_refused > 0 {
                counters["facts_pack_refused"] = json!(output.pack_refused);
            }
            if output.pack_changed > 0 {
                counters["facts_pack_changed"] = json!(output.pack_changed);
            }
        }
        counters["events_published"] = json!(output.map_or(0, |o| o.events));
        counters["chunk_chars"] = json!(chunk.map_or(0, |c| c.chars));
        counters["chunk_messages"] = json!(chunk.map_or(0, |c| c.messages));
        counters["tier_chars"] = json!(self
            .stretch_chars
            .unwrap_or_else(|| output.map_or([0; 4], |o| o.tier_chars)));
        counters["duration_ms"] = json!(self.duration_ms);
        counters["requests"] = json!(self.requests.len());
        if let Some(trigger) = self.trigger {
            counters["trigger"] = json!(trigger);
        }
        if self.not_sent != 0 {
            counters["not_sent"] = json!(self.not_sent);
        }
        if self.unconfirmed != 0 {
            counters["unconfirmed"] = json!(self.unconfirmed);
        }
        if self.recovered {
            counters["recovered"] = json!(true);
        }
        if let Some(index) = self.stretch_index {
            counters["stretch_index"] = json!(index);
        }
        if self.stretch_rewrite {
            counters["rewrite"] = json!(true);
        }
        if !self.stretch_failures.is_empty() {
            counters["model_failures"] = json!(self.stretch_failures);
        }
        // Match the TypeScript historian's 512-character cap. These labels
        // are fixed ASCII classes, not runner or provider error text.
        let reason = self.reason.map(|text| &text[..text.len().min(512)]);
        tx.execute(
            "INSERT INTO historian_runs (session_id, harness, subagent_invocation_id, run_kind, status,
                failure_reason, chunk_start_ordinal, chunk_end_ordinal, unprocessed_from,
                compartments_produced, compartment_id_min, compartment_id_max, facts_emitted,
                facts_by_category_json, events_emitted, importance_min, importance_max, importance_avg,
                discarded_last, legacy, created_at)
             VALUES (?1, ?2, ?3, ?21, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14,
                 ?15, ?16, ?17, ?18, ?19, ?20)",
            params![self.owner.session, self.owner.harness, turn_one, self.status, reason,
                chunk.map(|c| integer(c.first)), chunk.map(|c| integer(c.last)), self.reply.next.map(integer),
                mc_base::storage_values::bind_unsigned(output.map_or(0, |o| o.count))?, output.and_then(|o| o.first_id), output.and_then(|o| o.last_id),
                mc_base::storage_values::bind_unsigned(self.reply.facts.values().sum::<usize>())?, counters.to_string(), mc_base::storage_values::bind_unsigned(self.reply.events)?,
                output.and_then(|o| o.importance_min).map(mc_base::storage_values::bind_unsigned).transpose()?,
                output.and_then(|o| o.importance_max).map(mc_base::storage_values::bind_unsigned).transpose()?,
                output.and_then(|o| o.importance_avg), self.reply.discarded_last, output.is_some_and(|o| o.legacy),
                self.ended_at, self.run_kind],
        )?;
        tx.commit()
    }
}

/// Keep all invocation fields except the row's own id and its clocks.
#[cfg(any(test, feature = "test-support"))]
pub fn first_invocation(
    db: &crate::context_db::ContextDb,
    owner: &SessionRef,
) -> serde_json::Value {
    let query =
        "SELECT json_object('session_id', session_id, 'harness', harness, 'subagent', subagent,
           'task', task, 'provider_id', provider_id, 'model_id', model_id, 'status', status,
           'input_tokens', input_tokens, 'output_tokens', output_tokens,
           'cache_read_tokens', cache_read_tokens, 'cache_write_tokens', cache_write_tokens,
           'error', error, 'parent_invocation_id', parent_invocation_id)
         FROM subagent_invocations WHERE session_id = ?1 AND harness = ?2 ORDER BY id LIMIT 1";
    let row: String = db
        .with_connection(|conn| {
            conn.query_row(query, [&owner.session, &owner.harness], |row| row.get(0))
        })
        .unwrap();
    serde_json::from_str(&row).unwrap()
}
