//! What one dreamer task kind implements, and how its prompts come from the
//! memory profile.
//!
//! A task kind reads the store for one owner and splits its work into
//! batches. Each batch is one message to a model ([`super::run`]); when its
//! reply is accepted, the batch checks what the reply proposes and writes
//! what passes, in one transaction that names the run in every history row.
//!
//! The prompts are the profile's documents `dreamer/<task id>/system` and
//! `dreamer/<task id>/<user document>`. The profile owns their wording;
//! Magic Context owns the frames they splice in (`⟦mc:…⟧`), and a task fills
//! its input frame with the rows it read, so the input's shape stays the
//! module's while its guidance is the profile's.

use std::future::Future;
use std::pin::Pin;

use serde_json::Value;

use super::run::{TaskInput, TaskReply};
use crate::context_db::ContextDb;
use crate::embedding::Provider;
use crate::memory_profile::{render, Profile, FRAMES};
use crate::workspace_members::WorkspaceMembers;

/// A run's batches, once planning them (which may wait on the network) ends.
pub(crate) type Planning<'a> =
    Pin<Box<dyn Future<Output = Result<Vec<Box<dyn Batch>>, String>> + Send + 'a>>;

/// Deterministic changes found while planning, to be written by the engine
/// under the run's locks and role generations, even if there are no batches.
/// Planning itself never writes ([`ReadStore`]): the engine commits this
/// through its write gate, which refuses it once the project the run runs
/// with may no longer run nightly tasks.
pub(crate) type PlanningWrite =
    Box<dyn FnOnce(&rusqlite::Transaction<'_>) -> Result<usize, String> + Send>;

/// What follows a committed planning write outside the store (a file the
/// write's rows describe, the readers it tells).
pub(crate) type AfterWrite = Box<dyn FnOnce(&ContextDb) + Send>;

#[derive(Default)]
pub(crate) struct RunPlan {
    pub batches: Vec<Box<dyn Batch>>,
    pub write: Option<PlanningWrite>,
    /// Run once `write` is committed, and never when it isn't.
    pub after_write: Option<AfterWrite>,
}

pub(crate) type RunPlanning<'a> =
    Pin<Box<dyn Future<Output = Result<RunPlan, String>> + Send + 'a>>;

/// Whose memories a run reads and may change.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Owner {
    /// A project's memories; `root` is its folder, where the run's child
    /// session works.
    Project { id: String, root: String },
    /// The person's own memories, at the global level, and the summarizer's
    /// observations about them. One owner per machine, not per project.
    Global,
    /// The memories a workspace shares, shown in every session of every
    /// project in it; `id` is Entorhinal's id for the workspace.
    Workspace { id: String },
}

/// What a task kind reads its work from.
pub(crate) struct TaskContext<'a> {
    pub db: ReadStore<'a>,
    pub owner: &'a Owner,
    pub profile: &'a Profile,
    /// The profile's declaration of this task: its `id`, `actions`,
    /// `categories` and `settings`.
    pub declaration: &'a Value,
    /// The workspace and its projects, as Entorhinal listed them, for a run
    /// that needs them: a task that works across a workspace
    /// ([`Task::once`]), a task of a workspace's own memories
    /// ([`Task::workspace`]), and a project's run of a task that also reads
    /// the project's workspace ([`Task::sees_workspace`]), when that
    /// workspace holds two or more projects. `None` for every other run.
    pub workspace: Option<&'a WorkspaceMembers>,
    /// The workspace guidance the run's messages show, as core serves it to
    /// head agents ([`super::guidance`]). Read only for a task that shows
    /// it ([`Task::reads_guidance`]), and `None` whenever core serves no
    /// guidance for head agents of the run's workspace.
    pub guidance: Option<&'a str>,
    /// The project's live branches besides its default branch, as the
    /// person's `branches` setting for the project lists them; empty for every
    /// other owner and for a project with one line.
    pub branches: &'a [String],
}

impl TaskContext<'_> {
    pub(crate) fn memory_reader(&self) -> crate::memory_profile::visibility::Reader {
        crate::memory_profile::visibility::Reader::for_profile(self.profile)
    }

    /// The task's id in the profile (`swe:classify-memories`).
    pub fn task_id(&self) -> &str {
        self.declaration["id"].as_str().unwrap_or_default()
    }
}

/// The store as a run's planning sees it: for reading only. Whatever a run
/// changes is either a planning write it returns ([`RunPlan::write`]) or a
/// batch's write, and the engine commits both through its one write gate,
/// which first checks that the project the run runs with may still run
/// nightly tasks. Each read runs with SQLite's `query_only` set on the
/// shared connection, and cleared again before the connection is let go, so
/// a planner that tries to write fails instead of changing the store behind
/// that gate.
#[derive(Clone, Copy)]
pub(crate) struct ReadStore<'a>(&'a ContextDb);

impl<'a> ReadStore<'a> {
    pub(crate) fn new(db: &'a ContextDb) -> Self {
        Self(db)
    }

    /// Run `read` on the store's connection with writing switched off.
    pub(crate) fn with_connection<T, E: From<rusqlite::Error>>(
        &self,
        read: impl FnOnce(&rusqlite::Connection) -> Result<T, E>,
    ) -> Result<T, E> {
        self.0.with_connection(|conn| {
            conn.pragma_update(None, "query_only", true)?;
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| read(conn)));
            let cleared = conn.pragma_update(None, "query_only", false);
            let value = result.unwrap_or_else(|panic| std::panic::resume_unwind(panic));
            cleared?;
            value
        })
    }
}

impl<'a> From<&'a ContextDb> for ReadStore<'a> {
    fn from(db: &'a ContextDb) -> Self {
        Self(db)
    }
}

/// One kind of dreamer task.
pub(crate) trait Task: Send + Sync {
    /// The kind memory profiles name (`classify-memories`).
    fn kind(&self) -> &'static str;
    /// Whether the task works on the person's global memories rather than a
    /// project's. The engine then schedules it once per machine, under
    /// [`Owner::Global`], instead of once for each project whose profile
    /// declares it.
    fn global(&self) -> bool {
        false
    }
    /// Whether the task runs once for each project and the workspace the
    /// project is in, instead of on a schedule. The engine never schedules
    /// such a task: it starts it for a project whose workspace holds two or
    /// more projects, gives it that workspace, and records the workspace it
    /// ran for.
    fn once(&self) -> bool {
        false
    }
    /// Kinds of task that must have run on the project once before this
    /// one-time task starts for it ([`Self::once`]). A run counts when it
    /// ended without failing: it applied changes, found nothing to do,
    /// stopped at its budget, or was skipped because this machine can't run
    /// it.
    fn after(&self) -> &'static [&'static str] {
        &[]
    }
    /// Whether the task works on the memories a workspace shares rather
    /// than a project's. The engine then schedules it once for each
    /// workspace of two or more projects, under [`Owner::Workspace`], and
    /// gives each run the workspace and its projects.
    fn workspace(&self) -> bool {
        false
    }
    /// Whether a project's run of the task also reads the memories of the
    /// project's workspace. The engine then gives the run its workspace
    /// when Entorhinal lists two or more projects in it.
    fn sees_workspace(&self) -> bool {
        false
    }
    /// Whether the task's messages show the workspace guidance core serves
    /// ([`super::guidance`]). The engine then asks core for it once before
    /// planning the run, for the workspace the run is given, and passes it
    /// in [`TaskContext::guidance`].
    fn reads_guidance(&self) -> bool {
        false
    }
    /// The batches one run sends for the context's owner, in order. Empty
    /// when there is nothing to do; the run then sends nothing.
    fn batches(&self, context: &TaskContext<'_>) -> Result<Vec<Box<dyn Batch>>, String>;
    /// The run's batches, for a task whose planning embeds text with the
    /// project's embedding provider (`embedding`, when one is configured)
    /// and so waits on the network. The default is [`Task::batches`], which
    /// needs neither.
    fn plan<'a>(
        &'a self,
        context: &'a TaskContext<'a>,
        embedding: Option<&'a Provider>,
    ) -> Planning<'a> {
        let _ = embedding;
        Box::pin(std::future::ready(self.batches(context)))
    }
    /// The engine plans every run here. Verify returns its no-model rechecks
    /// with the batches, so the engine can write them under the run's role.
    fn plan_run<'a>(
        &'a self,
        context: &'a TaskContext<'a>,
        embedding: Option<&'a Provider>,
    ) -> RunPlanning<'a> {
        Box::pin(async move {
            Ok(RunPlan {
                batches: self.plan(context, embedding).await?,
                write: None,
                after_write: None,
            })
        })
    }
    /// More batches, planned once the run's planning write is committed, or
    /// right after planning when it has none: for a task whose messages
    /// read what that write stores (the primers a promotion just made). Not
    /// asked when the write is refused or fails. The default plans none.
    fn plan_after_write(&self, context: &TaskContext<'_>) -> Result<Vec<Box<dyn Batch>>, String> {
        let _ = context;
        Ok(Vec::new())
    }
    /// The failure class a run records when its planning write
    /// ([`RunPlan::write`]) fails in the store. The default is `input`, the
    /// class of every other failure while planning: such a write stores what
    /// planning found (a watermark, a primer promotion, a docs proposal's
    /// status, the observations that waited too long), and these tasks
    /// wrote it while planning before it went through the engine's gate.
    fn planning_write_failure_class(&self) -> Option<&'static str> {
        Some("input")
    }
    /// Why the run that just planned for `owner` sends nothing, when its
    /// planning ended on a reason worth recording with the run (a gate that
    /// held the model back), with the outcome to record. Taking it clears
    /// it. The default has none.
    fn without_batch(&self, owner: &Owner) -> Option<WithoutBatch> {
        let _ = owner;
        None
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum WithoutBatch {
    NoWork(String),
    Skipped(super::skip::Reason),
}

/// One message of a run, and how its accepted reply is written.
pub(crate) trait Batch: TaskInput + Send {
    /// Check what `reply` proposes and write what passes, inside `tx`. Every
    /// history row it writes names `run`, so the run can be undone as one.
    /// A proposal that fails its check is dropped with its reason; it never
    /// fails the batch.
    fn apply(
        &self,
        tx: &rusqlite::Transaction<'_>,
        reply: &TaskReply,
        run: i64,
    ) -> Result<Applied, String>;
    /// Apply a batch and collect display-only cue writes for the run record.
    fn apply_with_cue_writes(
        &self,
        tx: &rusqlite::Transaction<'_>,
        reply: &TaskReply,
        run: i64,
    ) -> Result<(Applied, Vec<CueWrite>), String> {
        self.apply(tx, reply, run)
            .map(|applied| (applied, Vec::new()))
    }
    /// The folder the batch's child session works in, when it is not the
    /// folder of the session the run's project was learned from: the code
    /// reading tasks read the repository's main checkout, or a copy of one
    /// branch, instead of whatever worktree that session was in.
    fn folder(&self) -> Option<&str> {
        None
    }
    /// Whether what the batch writes is memories, so an applied change tells
    /// the memory pages. A batch that writes something else tells its own
    /// readers in [`Batch::after_commit`].
    fn changes_memories(&self) -> bool {
        true
    }
    /// What follows a committed [`Batch::apply`] outside the store: files the
    /// batch keeps next to its rows, and the readers it tells. The default
    /// does nothing.
    fn after_commit(&self, db: &ContextDb) {
        let _ = db;
    }
    /// Whether to record unusable answers after model fallback fails. A
    /// step-cap skip, like an accepted answer, commits only while this
    /// computer still holds the project's maintenance lease from Entorhinal,
    /// with enough time left on it to finish the write.
    fn records_unusable_reply(&self) -> bool {
        false
    }
    /// Record what an unusable answer leaves behind, naming `run` as
    /// [`Batch::apply`] does. The default leaves each memory as it was.
    fn skip(&self, tx: &rusqlite::Transaction<'_>, run: i64) -> Result<Applied, String> {
        let _ = (tx, run);
        Ok(Applied::default())
    }
    /// [`Batch::skip`], with the cues it wrote.
    fn skip_with_cue_writes(
        &self,
        tx: &rusqlite::Transaction<'_>,
        run: i64,
    ) -> Result<(Applied, Vec<CueWrite>), String> {
        self.skip(tx, run).map(|applied| (applied, Vec::new()))
    }
    /// The ids of the memories the batch's message asks about, for the line
    /// the engine logs when the batch is skipped and for sending a batch that
    /// was put aside last in the next run. The default names none.
    fn memory_ids(&self) -> Vec<i64> {
        Vec::new()
    }
    /// Whether the run goes on when this batch fails for a reason of its
    /// own: the provider refused its message, the message fits no model, no
    /// answer to it can be read, or writing the answer panicked. The run's other batches don't build on
    /// its answer then. The engine puts it aside ([`Batch::pass_over`]), and
    /// a later run that still holds its memories ([`Batch::memory_ids`])
    /// sends it after the others. The default ends the run.
    fn stands_alone(&self) -> bool {
        false
    }
    /// Record that the run goes on without this batch, for a task that keeps
    /// where its runs stopped. The default keeps nothing.
    fn pass_over(&self, tx: &rusqlite::Transaction<'_>) -> Result<(), String> {
        let _ = tx;
        Ok(())
    }
    /// Whether the same run sends a batch it put aside once more, after all
    /// the others: for a task whose next run starts after it.
    fn tried_again(&self) -> bool {
        false
    }
    /// [`Batch::apply_with_cue_writes`] for that second try, when the run is
    /// already past the batch.
    fn apply_again(
        &self,
        tx: &rusqlite::Transaction<'_>,
        reply: &TaskReply,
        run: i64,
    ) -> Result<(Applied, Vec<CueWrite>), String> {
        self.apply_with_cue_writes(tx, reply, run)
    }
    /// What the run's record keeps of a batch that was applied, by name, for
    /// a task that reads there which of its batches are done, or which of its
    /// memories got no answer.
    fn done_record(&self) -> Option<(&'static str, Value)> {
        None
    }
    /// The project and the workspace that must still belong together when the
    /// batch's answer is written, for a batch that shares the project's
    /// memories with that workspace. The engine asks Entorhinal just before
    /// the write and discards the answer without a yes. The default names
    /// none.
    fn needs_member(&self) -> Option<(&str, &str)> {
        None
    }
    /// The primer the batch answers. A primer's question stands alone, so
    /// when its child fails the engine records that and goes on to the run's
    /// other primers instead of ending the run. The run's record also names
    /// each primer that got no new answer, which puts it behind the others
    /// next time. The default names none.
    fn primer_id(&self) -> Option<i64> {
        None
    }
}

/// A cue write belongs in the run's change list, but not its undo journal.
#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct CueWrite {
    pub id: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// What applying a batch did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Applied {
    /// Changes the reply proposed.
    pub proposed: usize,
    /// Changes written.
    pub applied: usize,
    /// Each dropped proposal, with why.
    pub dropped: Vec<super::dropped::Dropped>,
}

impl Applied {
    /// Count what a batch's reply could not be used for, so its run doesn't
    /// read as if every memory it sent had been answered.
    pub(crate) fn leave_out(&mut self, left_out: Vec<super::dropped::Dropped>) {
        self.proposed += left_out.len();
        self.dropped.extend(left_out);
    }
}

#[cfg(test)]
impl Applied {
    pub(crate) fn dropped_texts(&self) -> Vec<String> {
        self.dropped
            .iter()
            .map(|entry| entry.text().to_owned())
            .collect()
    }
}

/// A task's system prompt and message, rendered from `profile`: the
/// documents [`run_document`] names for the system role and for prompt role
/// `user`. `inputs` fills Magic Context's frames by name
/// (`dreamer/classify-memories.input`) in place of their sample shape:
/// exactly the one frame task kind `kind` lists for role `user`
/// ([`crate::memory_profile::task_input`]). `values` fills the documents'
/// runtime markers (`projectIdentity`): exactly the names the kind lists
/// ([`crate::memory_profile::task_fills`]). A pack's check renders its
/// documents with the same frame and names filled. Text that still holds a
/// marker afterwards is refused: a model is never sent an unfilled slot.
/// The check runs before the inputs go in, so a memory whose own text
/// contains `⟦` is sent as written.
pub(crate) fn task_prompts(
    profile: &Profile,
    kind: &str,
    task_id: &str,
    user: &str,
    inputs: &[(&str, &str)],
    values: &[(&str, &str)],
) -> Result<(String, String), String> {
    let document = |role: &str| {
        run_document(kind, task_id, &Value::Null, role)
            .ok_or_else(|| format!("a {kind} run reads the documents its task declares"))
    };
    document_prompts(
        profile,
        kind,
        user,
        &document("system")?,
        &document(user)?,
        inputs,
        values,
    )
}

/// The prompt document a run of task `task_id`, of kind `kind`, reads for
/// prompt role `role` (`system`, `user`, `user_without_diff`), when its
/// declaration names `prompts`. The verify kinds read the documents their
/// declaration names; every other kind reads the documents named after its
/// task id (`dreamer/<task id>/system`, `dreamer/<task id>/user`), whatever
/// its declaration names. `None` for a role a verify task does not declare.
/// A memory pack's check asks this same lookup which documents a task
/// reads.
pub(crate) fn run_document(
    kind: &str,
    task_id: &str,
    prompts: &Value,
    role: &str,
) -> Option<String> {
    use super::tasks::verify::{VERIFY, VERIFY_BROAD};
    if kind == VERIFY || kind == VERIFY_BROAD {
        prompts[role].as_str().map(str::to_owned)
    } else {
        Some(format!("dreamer/{task_id}/{role}"))
    }
}

/// [`task_prompts`] for documents named in full, for a task whose
/// declaration names prompt documents of another task (`swe:verify-broad`
/// runs under `dreamer/swe:verify/system`). `role` is the prompt role of
/// `user`.
pub(crate) fn document_prompts(
    profile: &Profile,
    kind: &str,
    role: &str,
    system: &str,
    user: &str,
    inputs: &[(&str, &str)],
    values: &[(&str, &str)],
) -> Result<(String, String), String> {
    // A run fills exactly the frame and the names its kind lists, so a
    // document that renders when a pack is checked renders when the task
    // runs.
    let listed = crate::memory_profile::task_fills(kind)
        .ok_or_else(|| format!("{kind} is not a task kind a memory pack may declare"))?;
    let frames: Vec<&str> = inputs.iter().map(|(name, _)| *name).collect();
    let frame = crate::memory_profile::task_input(kind, role);
    if frame.is_none_or(|frame| frames != [frame]) {
        return Err(format!(
            "a {kind} run fills the frames {frames:?} for its {role} document, but its kind lists {:?}",
            frame.into_iter().collect::<Vec<_>>()
        ));
    }
    let mut filled: Vec<&str> = values.iter().map(|(name, _)| *name).collect();
    filled.sort_unstable();
    let mut expected = listed.to_vec();
    expected.sort_unstable();
    if filled != expected {
        return Err(format!(
            "a {kind} run fills the markers {filled:?}, but its kind lists {expected:?}"
        ));
    }
    // Each frame first holds a placeholder no profile text or frame can
    // contain (a private-use character), replaced by the real input once
    // the markers are checked. A frame's text ends with one newline that is
    // not part of its text; a frame that ends with a blank line keeps it
    // after the input, so the next section stays apart from it.
    let placeholders: Vec<String> = (0..inputs.len())
        .map(|index| format!("\u{E000}input {index}\u{E000}"))
        .collect();
    let slots: Vec<String> = inputs
        .iter()
        .zip(&placeholders)
        .map(|((name, _), placeholder)| {
            let frame = FRAMES
                .iter()
                .find(|(frame, _)| frame == name)
                .map_or("\n", |(_, text)| text);
            let ending = &frame[frame.trim_end_matches('\n').len()..];
            let ending = if ending.is_empty() { "\n" } else { ending };
            format!("{placeholder}{ending}")
        })
        .collect();
    // Every frame the run may place: its own input frame and output
    // contract, but no other run's input frame or other kind's contract,
    // which would be sent as unfilled sample text or ask the model for a
    // reply this run's parser does not read. Rendering a document that
    // places one is refused ("MC frame … not found").
    let mut frames: Vec<(&str, &str)> = crate::memory_profile::run_frames(kind, role)
        .ok_or_else(|| format!("a {kind} run renders no {role} document"))?;
    for ((name, _), slot_text) in inputs.iter().zip(&slots) {
        let slot = frames
            .iter_mut()
            .find(|(frame, _)| frame == name)
            .ok_or_else(|| format!("no frame {name}"))?;
        slot.1 = slot_text;
    }
    let fill = |document: &str| -> Result<String, String> {
        let mut text =
            render(profile, document, &frames).map_err(|refusal| format!("{refusal:?}"))?;
        for (name, value) in values {
            text = text.replace(&format!("⟦{name}⟧"), value);
        }
        if let Some(at) = text.find('⟦') {
            let marker: String = text[at..].chars().take_while(|c| *c != '⟧').collect();
            return Err(format!("{document}: {marker}⟧ is not filled"));
        }
        for ((_, input), placeholder) in inputs.iter().zip(&placeholders) {
            text = text.replace(
                placeholder.as_str(),
                input.strip_suffix('\n').unwrap_or(input),
            );
        }
        Ok(text)
    };
    Ok((fill(system)?, fill(user)?))
}

#[cfg(test)]
#[path = "task_tests.rs"]
mod tests;

/// Commit `write` in one transaction and run `after_write` once it is
/// committed, as the engine does for a run whose project may still run
/// nightly tasks, for tests that plan a task without the engine. Returns
/// what the write recorded; 0 without one.
#[cfg(test)]
pub(crate) fn write_planned_for_tests(
    db: &ContextDb,
    write: Option<PlanningWrite>,
    after_write: Option<AfterWrite>,
) -> usize {
    let Some(write) = write else {
        return 0;
    };
    let recorded = db.with_connection(|conn| {
        let tx = conn.transaction().unwrap();
        let recorded = write(&tx).unwrap();
        tx.commit().unwrap();
        recorded
    });
    if let Some(after_write) = after_write {
        after_write(db);
    }
    recorded
}
