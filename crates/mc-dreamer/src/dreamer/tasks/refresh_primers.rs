//! The `refresh-primers` task: keep the answers to a project's standing
//! questions true to its code.
//!
//! A primer is a question agents asked in several sessions; its answer
//! reaches agents only through `ctx_search`. Each run first promotes
//! ([`promote`]): it prunes old candidates, embeds the questions that have
//! no vector yet when an embedding provider is configured, and clusters the
//! candidates into primers. Planning only reads; that promotion is the
//! run's planning write, committed through the engine's write gate before
//! the primers to refresh are chosen. It then refreshes at most [`PER_RUN`] stale
//! primers (an empty answer, never refreshed, or asked again since the last
//! refresh), the least recently refreshed first and those whose latest try
//! saved nothing last ([`select`]), one child each. A child
//! reads the project's code with the read-only reader tools the run's plan
//! gives it ([`crate::dreamer::run`]), oriented by the summary of the work in
//! which the question last came up, and answers `{"answer": "..."}`.
//!
//! The stored answer stays when the runner reports no successful tool result
//! (the answer has no new evidence beyond the orientation), when the answer is
//! empty, or when it is longer than [`MAX_ANSWER`]. A written answer is
//! guarded by the primer's state as the run read it, so a primer changed
//! meanwhile is not overwritten. A primer whose child fails counts for itself
//! alone, and the run goes on with the others ([`Batch::primer_id`]).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use rusqlite::{params, Connection, OptionalExtension, Transaction};
use serde_json::Value;

use crate::context_db::ContextDb;
use crate::dreamer::dropped::{Dropped, Kind};
use crate::dreamer::run::{TaskInput, TaskReply};
use crate::dreamer::store::{self, UnsavedTry};
use crate::dreamer::task::{
    task_prompts, AfterWrite, Applied, Batch, Owner, PlanningWrite, RunPlan, RunPlanning, Task,
    TaskContext,
};
use crate::embedding::Provider;
use crate::memory_profile::FRAMES;
use crate::memory_writes::now_ms;
use crate::summary::fit::Window;

pub mod promote;

use promote::Primer;

/// The kind memory profiles name.
pub(crate) const KIND: &str = "refresh-primers";
/// Magic Context's frame the task's message fills.
pub(crate) const INPUT_FRAME: &str = "dreamer/refresh-primers.input";
/// At most this many primers are refreshed in one run.
pub(crate) const PER_RUN: usize = 5;
/// The longest answer written, in UTF-16 units as the plugin counted.
pub(crate) const MAX_ANSWER: usize = 20_000;
/// What the message shows for a primer with no answer yet.
const NO_ANSWER: &str = "none yet";
/// What it shows when the summary the question last came up in is gone.
const NO_ORIENTATION: &str = "none";
/// What a child whose completed reply holds no usable answer is told, once,
/// after why the reply can't be read ([`TaskInput::reformat`]).
pub(crate) const REFORMAT: &str = "Reply with only the JSON object `{\"answer\": \"...\"}`, `{\"answer\": \"\"}` when you could not find the code, and nothing else.";
/// How long a run goes on starting groups of questions to embed. The ones left
/// cluster by their text, and get their vectors on a later run.
const EMBED_TIME: std::time::Duration = std::time::Duration::from_secs(30);
/// The action a task declaration names writing an answer by.
const ACTION: &str = "set-primer-answer";

/// Whether `primer` needs a refresh: its answer is empty, it was never
/// refreshed, or it was asked again since its last refresh.
pub(crate) fn stale(primer: &Primer) -> bool {
    primer.answer.trim().is_empty()
        || primer
            .answer_refreshed_at
            .is_none_or(|refreshed| primer.last_observed_at.unwrap_or(0) > refreshed)
}

/// The stale primers of `primers` a run refreshes, at most `limit` (a run
/// takes [`PER_RUN`]), in order: the least recently refreshed first (never
/// refreshed before all), then the least recently observed (or created),
/// then by id. A primer asked often is observed again on every recurrence,
/// so ordering by observation first would keep it ahead of the quiet ones
/// for good.
///
/// A primer whose latest try saved nothing (`unsaved`) keeps its old refresh
/// time, so by that alone it would come first in every run, and a few that
/// never succeed would keep all the others out. Those primers go behind the
/// rest instead, in the order of their tries, so they take turns too.
pub(super) fn select(
    primers: &[Primer],
    unsaved: &HashMap<i64, UnsavedTry>,
    limit: usize,
) -> Vec<Primer> {
    let mut chosen: Vec<Primer> = primers
        .iter()
        .filter(|primer| stale(primer))
        .cloned()
        .collect();
    chosen.sort_by_key(|primer| {
        (
            // `None`, no such try since the last saved answer, sorts first.
            unsaved
                .get(&primer.id)
                .filter(|tried| {
                    primer
                        .answer_refreshed_at
                        .is_none_or(|saved| saved < tried.ended_at)
                })
                .map(|tried| tried.place),
            primer.answer_refreshed_at.unwrap_or(0),
            primer.last_observed_at.unwrap_or(primer.created_at),
            primer.id,
        )
    });
    chosen.truncate(limit);
    chosen
}

/// The summary of the work in which `primer` last came up: the title and
/// text of the summary its newest source candidate of the project names.
/// `None` when that candidate or summary no longer exists.
pub(crate) fn orientation(conn: &Connection, primer: &Primer) -> rusqlite::Result<Option<String>> {
    let newest = promote::candidates_by_ids(conn, &primer.sources)?
        .into_iter()
        .filter(|candidate| candidate.project == primer.project)
        .max_by_key(|candidate| (candidate.source_time, candidate.id));
    let Some(candidate) = newest else {
        return Ok(None);
    };
    let Some(start) = candidate.compartment_start else {
        return Ok(None);
    };
    let found: Option<(String, Option<String>, String)> = conn
        .query_row(
            // A summary of a chat a retire closed is never shown.
            &format!(
                "SELECT title, p1, content FROM compartments
                  WHERE session_id = ?1 AND harness = ?2 AND start_message = ?3 AND NOT {} AND NOT {}{}
                  ORDER BY sequence LIMIT 1",
                mc_db::closed_chats::closed_sql("compartments.session_id"),
                crate::preset::HistorySource::is_clean_slate("compartments"),
                crate::dreamer::chat_filter::excluding("compartments.harness", "compartments.session_id"),
            ),
            params![candidate.session, candidate.harness, start],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    Ok(found.map(|(title, p1, content)| {
        let text = p1.filter(|p1| !p1.trim().is_empty()).unwrap_or(content);
        format!("{}\n{}", title.trim(), text.trim())
    }))
}

/// The line of the input frame right after the line `open`: a block's
/// standing instruction.
fn frame_line_after(open: &str) -> &'static str {
    let (_, text) = FRAMES
        .iter()
        .find(|(name, _)| *name == INPUT_FRAME)
        .expect("the refresh-primers input frame is bundled");
    text.lines()
        .skip_while(|line| *line != open)
        .nth(1)
        .unwrap_or_default()
}

/// The text that fills the task's input frame, in the frame's own layout.
pub(crate) fn input(primer: &Primer, orientation: Option<&str>) -> String {
    let answer = primer.answer.trim();
    format!(
        "<question>\n{}\n</question>\n\n<current-answer>\n{}\n</current-answer>\n\n<orientation>\n{}\n{}\n</orientation>",
        primer.question.trim(),
        if answer.is_empty() { NO_ANSWER } else { answer },
        frame_line_after("<orientation>"),
        orientation.unwrap_or(NO_ORIENTATION)
    )
}

/// The answer a reply gives: its JSON object's `answer`, trimmed. The
/// object is read from the reply's first `{` to its last `}`, or else from
/// inside its first code fence. A missing or non-text `answer` is an empty
/// one. A reply with no readable object is refused.
pub(crate) fn parse_answer(reply: &str) -> Result<String, String> {
    let braces = match (reply.find('{'), reply.rfind('}')) {
        (Some(start), Some(end)) if start <= end => Some(&reply[start..=end]),
        _ => None,
    };
    let fenced = reply.find("```").and_then(|open| {
        let after = &reply[open + 3..];
        let body = after.strip_prefix("json").unwrap_or(after);
        body.find("```").map(|close| &body[..close])
    });
    let value = [braces, fenced]
        .into_iter()
        .flatten()
        .find_map(|text| {
            serde_json::from_str::<Value>(text.trim())
                .ok()
                .filter(Value::is_object)
        })
        .ok_or("the reply holds no JSON object")?;
    Ok(value["answer"]
        .as_str()
        .unwrap_or_default()
        .trim()
        .to_owned())
}

/// The task kind.
pub(crate) struct RefreshPrimers;

impl RefreshPrimers {
    /// The planning write of a run at `now` for `project`: prune its old
    /// candidates, store the question vectors just made (each candidate's
    /// id with its vector) under `model`, and promote its candidates, in
    /// that order and in one transaction; and its derivative, which logs
    /// what was done once the write is committed. Planning only reads, so
    /// the engine commits this through its write gate before the primers
    /// to refresh are chosen ([`Task::plan_after_write`]). No write when
    /// there is nothing to prune, store or promote.
    pub(crate) fn promotion(
        &self,
        context: &TaskContext<'_>,
        project: &str,
        vectors: Vec<(i64, Vec<f32>)>,
        model: Option<String>,
        now: i64,
    ) -> Result<(Option<PlanningWrite>, Option<AfterWrite>), String> {
        let (expired, candidates) = crate::dreamer::chat_filter::verified(|| {
            context
                .db
                .with_connection(|conn| {
                    Ok::<_, rusqlite::Error>((
                        promote::has_expired(conn, project, now)?,
                        promote::candidates_for_promotion(conn, project, now)?
                            .into_iter()
                            .map(|candidate| candidate.id)
                            .collect::<std::collections::HashSet<_>>(),
                    ))
                })
                .map_err(|error| format!("promoting the primers of {project}: {error}"))
        })?;
        if !expired && candidates.is_empty() && vectors.is_empty() {
            log_promotion(project, &promote::Promoted::default());
            return Ok((None, None));
        }
        let done = Arc::new(Mutex::new(None));
        let written = Arc::clone(&done);
        let owner = project.to_owned();
        let write = Box::new(move |tx: &Transaction<'_>| {
            let pruned = promote::prune_in(tx, &owner, now)
                .map_err(|error| format!("pruning the primer candidates of {owner}: {error}"))?;
            if let Some(model) = &model {
                for (id, vector) in &vectors {
                    promote::set_embedding(tx, *id, vector, model)
                        .map_err(|error| format!("promoting the primers of {owner}: {error}"))?;
                }
            }
            let promoted = promote::promote_read(tx, &owner, now, Some(&candidates))
                .map_err(|error| format!("promoting the primers of {owner}: {error}"))?;
            let recorded = pruned + vectors.len() + promoted.promoted + promoted.updated;
            *written.lock().expect("primer promotion") = Some((pruned, promoted));
            Ok(recorded)
        }) as PlanningWrite;
        let project = project.to_owned();
        let after_write = Box::new(move |_: &ContextDb| {
            let Some((pruned, promoted)) = done.lock().expect("primer promotion").take() else {
                return;
            };
            if pruned > 0 {
                tracing::info!(
                    target: "mc_module::dreamer::tasks::refresh_primers",
                    %project,
                    pruned_count = %pruned,
                    "ck-mc: dreamer: pruned expired primer candidates"
                );
            }
            log_promotion(&project, &promoted);
        }) as AfterWrite;
        Ok((Some(write), Some(after_write)))
    }

    /// The questions of the candidates promotion clusters at `now` that have
    /// no vector yet. The candidates pruning removes are older than those
    /// promotion clusters, so this reads the same before pruning as after.
    fn missing(
        &self,
        context: &TaskContext<'_>,
        project: &str,
        now: i64,
    ) -> Result<Vec<(i64, String)>, String> {
        crate::dreamer::chat_filter::verified(|| {
            context
                .db
                .with_connection(|conn| {
                    Ok::<_, rusqlite::Error>(
                        promote::candidates_for_promotion(conn, project, now)?
                            .into_iter()
                            .filter(|candidate| {
                                candidate.embedding.is_none() || candidate.model.is_none()
                            })
                            .map(|candidate| (candidate.id, candidate.question))
                            .collect(),
                    )
                })
                .map_err(|error| format!("pruning the primer candidates of {project}: {error}"))
        })
    }

    /// The run's messages once promotion is done: one per primer it
    /// refreshes.
    pub(crate) fn refresh_batches(
        &self,
        context: &TaskContext<'_>,
    ) -> Result<Vec<RefreshBatch>, String> {
        self.refresh_up_to(context, PER_RUN)
    }

    /// [`Self::refresh_batches`] with room for `limit` primers: the replay
    /// harness may ask for more than one run refreshes.
    pub(crate) fn refresh_up_to(
        &self,
        context: &TaskContext<'_>,
        limit: usize,
    ) -> Result<Vec<RefreshBatch>, String> {
        let Owner::Project { id: project, .. } = context.owner else {
            return Err(format!("{KIND} works on a project's primers only"));
        };
        let chosen = crate::dreamer::chat_filter::verified(|| {
            context
                .db
                .with_connection(|conn| {
                    let mut primers = promote::active_primers(conn, project)?;
                    // A stored question or answer can carry the words of its
                    // sources even if we omit the orientation summary.
                    if crate::dreamer::chat_filter::restricted() {
                        let mut visible = Vec::new();
                        for primer in primers {
                            if !primer.sources.is_empty()
                                && promote::candidates_by_ids(conn, &primer.sources)?.len()
                                    == primer.sources.len()
                            {
                                visible.push(primer);
                            }
                        }
                        primers = visible;
                    }
                    let chosen = select(
                        &primers,
                        &store::unsaved_primer_tries(conn, project, KIND)?,
                        limit,
                    );
                    chosen
                        .into_iter()
                        .map(|primer| Ok((orientation(conn, &primer)?, primer)))
                        .collect::<rusqlite::Result<Vec<_>>>()
                })
                .map_err(|error| format!("reading the primers of {project}: {error}"))
        })?;
        let allowed = context.declaration["actions"]
            .as_array()
            .is_some_and(|actions| actions.iter().any(|action| action == ACTION));
        chosen
            .into_iter()
            .map(|(orientation, primer)| {
                let text = input(&primer, orientation.as_deref());
                let (system, message) = task_prompts(
                    context.profile,
                    KIND,
                    context.task_id(),
                    "user",
                    &[(INPUT_FRAME, text.as_str())],
                    &[("projectIdentity", project.as_str())],
                )?;
                Ok(RefreshBatch {
                    primer,
                    system,
                    message,
                    allowed,
                })
            })
            .collect()
    }

    /// The planning write of a run without an embedding provider
    /// ([`Self::promotion`]): questions without a vector cluster by their
    /// text.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn promote_by_text(&self, context: &TaskContext<'_>) -> Result<RunPlan, String> {
        let Owner::Project { id: project, .. } = context.owner else {
            return Err(format!("{KIND} works on a project's primers only"));
        };
        let (write, after_write) = self.promotion(context, project, Vec::new(), None, now_ms())?;
        Ok(RunPlan {
            batches: Vec::new(),
            write,
            after_write,
        })
    }
}

fn log_promotion(project: &str, promoted: &promote::Promoted) {
    tracing::info!(
        target: "mc_module::dreamer::tasks::refresh_primers",
        %project,
        candidate_count = %promoted.candidates,
        promoted_count = %promoted.promoted,
        updated_count = %promoted.updated,
        "ck-mc: dreamer: reviewed primer candidates for promotion and updates"
    );
}

fn boxed(batches: Vec<RefreshBatch>) -> Vec<Box<dyn Batch>> {
    batches
        .into_iter()
        .map(|batch| Box::new(batch) as Box<dyn Batch>)
        .collect()
}

impl Task for RefreshPrimers {
    fn kind(&self) -> &'static str {
        KIND
    }

    /// The run's refresh messages alone; the promotion before them is the
    /// planning write [`Task::plan_run`] returns.
    fn batches(&self, context: &TaskContext<'_>) -> Result<Vec<Box<dyn Batch>>, String> {
        self.refresh_batches(context).map(boxed)
    }

    /// With an embedding provider, the candidates without a question vector
    /// get one before they are clustered; when the provider fails they
    /// cluster by their text. The run's messages are chosen after the
    /// promotion is written ([`Task::plan_after_write`]).
    fn plan_run<'a>(
        &'a self,
        context: &'a TaskContext<'a>,
        embedding: Option<&'a Provider>,
    ) -> RunPlanning<'a> {
        Box::pin(async move {
            let Owner::Project { id: project, .. } = context.owner else {
                return Err(format!("{KIND} works on a project's primers only"));
            };
            let now = now_ms();
            let missing = self.missing(context, project, now)?;
            let mut vectors = Vec::new();
            if let Some(provider) = embedding.filter(|_| !missing.is_empty()) {
                let questions: Vec<String> = missing
                    .iter()
                    .map(|(_, question)| question.clone())
                    .collect();
                let until = tokio::time::Instant::now() + EMBED_TIME;
                match provider.embed_documents_until(&questions, until).await.ok() {
                    Some(made) => {
                        vectors = missing
                            .iter()
                            .zip(made)
                            .filter_map(|((id, _), vector)| Some((*id, vector?)))
                            .collect();
                    }
                    None => tracing::info!(
                        target: "mc_module::dreamer::tasks::refresh_primers",
                        %project,
                        "ck-mc: dreamer: embedding unavailable; primer questions without a vector cluster by their text"
                    ),
                }
            }
            let model = embedding.map(Provider::model_id);
            let (write, after_write) = self.promotion(context, project, vectors, model, now)?;
            Ok::<_, String>(RunPlan {
                batches: Vec::new(),
                write,
                after_write,
            })
        })
    }

    /// The primers a run refreshes are chosen once its promotion is
    /// committed, so a primer the run just promoted is refreshed in the
    /// same run.
    fn plan_after_write(&self, context: &TaskContext<'_>) -> Result<Vec<Box<dyn Batch>>, String> {
        self.refresh_batches(context).map(boxed)
    }
}

/// One message of a refresh run: one primer.
pub(crate) struct RefreshBatch {
    /// The primer as the run read it.
    pub(crate) primer: Primer,
    system: String,
    message: String,
    /// Whether the task's declaration allows writing an answer.
    allowed: bool,
}

impl RefreshBatch {
    /// The message the batch sends.
    #[cfg(test)]
    pub(crate) fn message(&self) -> &str {
        &self.message
    }

    /// Why the stored answer stays for `reply`'s `answer`, or `None` when
    /// the answer is written.
    fn refusal(&self, answer: &str, has_tool_result: bool) -> Option<Dropped> {
        if !self.allowed {
            return Some(
                Kind::NotCovered.reason(format!("the task's declaration does not allow {ACTION}")),
            );
        }
        if !has_tool_result {
            return Some(
                Kind::Unproven.reason("the run returned no confirmed successful tool result"),
            );
        }
        if answer.is_empty() {
            return Some(Kind::UnsuitableText.reason("the answer is empty"));
        }
        let length = answer.encode_utf16().count();
        if length > MAX_ANSWER {
            return Some(Kind::UnsuitableText.reason(format!(
                "the answer is longer than {MAX_ANSWER} characters ({length})"
            )));
        }
        None
    }

    /// Write the grounded answer, guarded by the primer's state as the run read it.
    pub(crate) fn write(
        &self,
        tx: &Transaction<'_>,
        answer: &str,
        has_tool_result: bool,
        now: i64,
    ) -> rusqlite::Result<Applied> {
        let mut applied = Applied {
            proposed: 1,
            ..Applied::default()
        };
        let label = format!("primer {}", self.primer.id);
        if let Some(reason) = self.refusal(answer, has_tool_result) {
            applied.dropped.push(
                reason.map_text(|reason| format!("{label}: {reason}; the stored answer stays")),
            );
            return Ok(applied);
        }
        let shared = mc_db::shared_changes::installed(tx)?;
        let changed = tx.execute(
            "UPDATE primers SET answer = ?2, answer_refreshed_at = ?3, updated_at = ?3
              WHERE id = ?1 AND status = 'active' AND updated_at = ?4 AND answer = ?5
                AND (NOT ?7 OR revision = ?6)",
            params![
                self.primer.id,
                answer,
                now,
                self.primer.updated_at,
                self.primer.answer,
                self.primer.revision,
                shared,
            ],
        )?;
        if changed == 1 {
            applied.applied = 1;
        } else {
            applied
                .dropped
                .push(Kind::Changed.reason(format!("{label}: it changed after the run read it")));
        }
        Ok(applied)
    }
}

impl TaskInput for RefreshBatch {
    fn system(&self) -> &str {
        &self.system
    }

    fn prompt(&self, window: Window, output_tokens: u64) -> Option<String> {
        window
            .admits(output_tokens, &self.system, &self.message)
            .then(|| self.message.clone())
    }

    fn accepts(&self, reply: &str) -> Result<(), String> {
        parse_answer(reply).map(drop)
    }

    fn reformat(&self) -> Option<&'static str> {
        Some(REFORMAT)
    }
}

impl Batch for RefreshBatch {
    fn primer_id(&self) -> Option<i64> {
        Some(self.primer.id)
    }

    fn apply(&self, tx: &Transaction<'_>, reply: &TaskReply, _run: i64) -> Result<Applied, String> {
        let answer = parse_answer(&reply.text)?;
        self.write(tx, &answer, reply.has_tool_result, now_ms())
            .map_err(|error| format!("writing primer {}'s answer: {error}", self.primer.id))
    }
}

#[cfg(any(test, feature = "test-support"))]
#[cfg_attr(not(test), allow(dead_code, unused_imports))]
#[path = "refresh_primers_tests.rs"]
pub mod tests;
