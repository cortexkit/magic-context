//! The `compress-cues` task: write each live project memory its mural cue, a
//! few characters of mnemonic shorthand that the memory mural shows for a
//! memory the memory block had no room for ([`crate::mural`]).
//!
//! Ported from the 0.49 plugin (`features/magic-context/mural/`:
//! `compress-cues.ts`, `compress-cues-prompt.ts`, `cue-validation.ts` and
//! `storage-mural-cues.ts`). A memory needs a cue when it has none, or when
//! its cue was written from other text: a cue carries the SHA-256 of the text
//! it was made from, the hash the mural checks before it shows the cue. A
//! stored "memory" placeholder also needs replacing. The memories go to the
//! model forty at a time.
//!
//! A reply must hold a complete `<cues>` manifest with a cue for at least one
//! memory the batch sent. Each cue is checked on its own, and only refused
//! cues go back to the same child for correction, which is then asked for the
//! memories it left out too. A memory still without a cue is sent again by a
//! later run. The row counts the runs that end without a cue that can be
//! stored: refused, left out, or not readable at all. From the third such run
//! on, the task makes a fallback cue itself, by shortening the model's last
//! try or the memory's text. If that cannot make a valid cue either, any
//! previous cue is left alone, and the memory isn't sent again until its text
//! changes.
//!
//! A cue is display data derived from the memory, not part of what the
//! memory says. Writing one records no undo history and no journal row, and
//! leaves the memory's revision and `updated_at` alone: a summarizer edit
//! that read the memory before the cue was written must still apply.

use std::fmt::Write as _;

use regex::Regex;
use rusqlite::{named_params, params, Connection, OptionalExtension, Transaction};
use serde_json::Value;

use super::LIVE_MEMORY;
use crate::dreamer::dropped::{Dropped, Kind};
use crate::dreamer::run::{Repair, TaskInput, TaskReply};
use crate::dreamer::task::{task_prompts, Applied, Batch, CueWrite, Owner, Task, TaskContext};
use crate::memory_writes::now_ms;
use crate::mural::content_hash;
use crate::summary::fit::Window;

/// The kind memory profiles name.
pub(crate) const KIND: &str = "compress-cues";
/// Magic Context's frame that the task's message fills with the memories.
const INPUT_FRAME: &str = "dreamer/compress-cues.input";
/// At most this many memories go in one message: few enough that a model's
/// context stays small and a failed batch leaves little to redo.
pub(crate) const BATCH_SIZE: usize = 40;
/// At this many runs without a usable cue for the same text, try writing a
/// fallback cue.
pub(crate) const REJECTION_LATCH: i64 = 3;
/// The importance a memory without one is shown and budgeted at.
const DEFAULT_IMPORTANCE: i64 = 50;
/// Older runs wrote this placeholder when they couldn't make a valid cue.
const LEGACY_PLACEHOLDER: &str = "memory";

/// The whitespace of a JavaScript regular expression's `\s` and of
/// `String.prototype.trim`, which the 0.49 checks used. It differs from
/// Rust's: it includes U+FEFF and leaves out U+0085.
const JS_SPACE: &str = r"[\t\n\x0B\x0C\r \x{A0}\x{1680}\x{2000}-\x{200A}\x{2028}\x{2029}\x{202F}\x{205F}\x{3000}\x{FEFF}]";

fn js_space(c: char) -> bool {
    matches!(
        c,
        '\t' | '\n' | '\u{B}' | '\u{C}' | '\r' | ' ' | '\u{A0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200A}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202F}'
                | '\u{205F}'
                | '\u{3000}'
                | '\u{FEFF}'
    )
}

/// `text` without leading and trailing whitespace, as JavaScript trims it.
fn js_trim(text: &str) -> &str {
    text.trim_matches(js_space)
}

fn re(pattern: &str) -> Regex {
    Regex::new(pattern).expect("a fixed compress-cues pattern")
}

/// The words that make a cue read as a prohibition. Word boundaries and case
/// folding are ASCII-only (`-u`), as in the JavaScript pattern without the
/// `u` flag that 0.49 used: `éwithout` holds the word, `withouté` too.
fn prohibition() -> Regex {
    re(r"(?i-u)\b(?:must not|never|without|instead of|exclude|excludes)\b")
}

/// The memory's own id as a cue would leak it: `#12`, but not `#123`.
fn own_id(id: i64) -> Regex {
    re(&format!(r"#{id}(?-u:\b)"))
}

/// The per-cue character budgets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Budget {
    /// The budget of a memory at `high_from` importance or above.
    pub high: usize,
    pub low: usize,
    pub high_from: i64,
}

impl Default for Budget {
    /// The budgets 0.49 used.
    fn default() -> Self {
        Self {
            high: 90,
            low: 50,
            high_from: 70,
        }
    }
}

impl Budget {
    /// The budgets in a task declaration's `settings`. The profile's system
    /// prompt states these same settings to the model, so the checks hold a
    /// cue to the budget the model was given. A setting the declaration
    /// leaves out keeps 0.49's value.
    pub(crate) fn of(declaration: &Value) -> Result<Self, String> {
        let settings = &declaration["settings"];
        let read = |key: &str, default: u64, least: u64| -> Result<u64, String> {
            match &settings[key] {
                Value::Null => Ok(default),
                value => value.as_u64().filter(|number| *number >= least).ok_or_else(|| {
                    format!("the {KIND} setting {key} must be a whole number of at least {least}, not {value}")
                }),
            }
        };
        let defaults = Self::default();
        Ok(Self {
            high: read("cue_chars_high", defaults.high as u64, 1)? as usize,
            low: read("cue_chars_low", defaults.low as u64, 1)? as usize,
            high_from: read("cue_high_from", defaults.high_from as u64, 0)? as i64,
        })
    }

    /// The most characters a cue for a memory of `importance` may hold.
    pub(crate) fn chars(self, importance: i64) -> usize {
        if importance >= self.high_from {
            self.high
        } else {
            self.low
        }
    }
}

/// Why `cue` can't be a cue for memory `id` of `importance`, in 0.49's words,
/// or `Ok` when it can. Each rule reads the cue alone.
fn validate_cue(cue: &str, importance: i64, id: i64, budget: Budget) -> Result<(), Dropped> {
    let cue = js_trim(cue);
    if cue.is_empty() {
        return Err(Kind::UnsuitableText.reason("empty"));
    }
    if cue == LEGACY_PLACEHOLDER {
        return Err(Kind::UnsuitableText.reason("generic-placeholder"));
    }
    let chars = budget.chars(importance);
    let length = cue.chars().count();
    if length > chars {
        return Err(Kind::UnsuitableText.reason(format!("over-budget {length}>{chars}")));
    }
    // Other numbers are real content (pull requests, issues); only the id
    // the prompt showed next to this memory is a leak.
    if own_id(id).is_match(cue) {
        return Err(Kind::UnsuitableText.reason("leaked-id"));
    }
    let mut depth = 0_i64;
    for character in cue.chars() {
        match character {
            '(' => depth += 1,
            ')' => depth -= 1,
            _ => {}
        }
        if depth < 0 {
            return Err(Kind::UnsuitableText.reason("unbalanced-parens"));
        }
    }
    if depth != 0 {
        return Err(Kind::UnsuitableText.reason("unbalanced-parens"));
    }
    // The mural draws a prohibition in red from its `⊘` marker, and the
    // parenthesized mechanism after the marker says why.
    let markers = cue.matches('⊘').count();
    let mechanisms = re(r"\([^()]+\)").find_iter(cue).count();
    if markers == 0 && prohibition().is_match(cue) {
        return Err(Kind::LosesMeaning.reason("prohibition-missing-marker"));
    }
    if markers > mechanisms {
        return Err(Kind::LosesMeaning.reason("polarity-missing-mechanism"));
    }
    Ok(())
}

/// `value` trimmed and cut to `chars` characters without splitting a word.
fn truncate(value: &str, chars: usize) -> String {
    let trimmed = js_trim(value);
    let Some((end, next)) = trimmed.char_indices().nth(chars) else {
        return trimmed.to_owned();
    };
    let prefix = &trimmed[..end];
    let kept = if js_space(next) {
        prefix
    } else {
        prefix.trim_end_matches(|c: char| !js_space(c))
    };
    js_trim(kept).to_owned()
}

/// The cue written in place of one refused for the third time: the model's
/// last try made to fit, else the start of the memory's text. A prohibition
/// needs its negative marker and the reason in parentheses; if the fallback
/// can't hold both, don't draw the rule as a positive instruction.
fn fallback_cue(memory: &Sent, last_try: &str, budget: Budget) -> Option<String> {
    let importance = memory.importance.unwrap_or(DEFAULT_IMPORTANCE);
    let chars = budget.chars(importance);
    let negative = memory.content.contains('⊘')
        || prohibition().is_match(&memory.content)
        || re(r"(?i-u)\b(?:do not|don't|should not|shall not|cannot|can't)\b")
            .is_match(&memory.content);
    let passes = |cue: &str| {
        (!negative || cue.contains('⊘')) && validate_cue(cue, importance, memory.id, budget).is_ok()
    };
    let fit = |text: &str| truncate(&own_id(memory.id).replace_all(text, ""), chars);
    let model = fit(last_try);
    if passes(&model) {
        return Some(model);
    }
    let slice = fit(&memory.content);
    if passes(&slice) {
        return Some(slice);
    }
    if !negative {
        let unmarked = slice.replace(['(', ')'], "");
        let unmarked = re(&format!("{JS_SPACE}+")).replace_all(&unmarked, " ");
        let unmarked = truncate(&unmarked, chars);
        if passes(&unmarked) {
            return Some(unmarked);
        }
    }
    None
}

/// One live project memory as the task reads it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Memory {
    pub id: i64,
    pub revision: i64,
    /// The tag it was written under (`origin_category`).
    pub category: String,
    pub content: String,
    pub importance: Option<i64>,
    pub cue: Option<String>,
    /// The hash of the text the stored cue was written from, or of the text
    /// whose cues were refused while there is no cue.
    pub cue_hash: Option<String>,
    /// How many runs ended without a usable cue for the text.
    pub rejections: i64,
}

impl Memory {
    /// Whether the memory has no useful cue written from its current text.
    pub(crate) fn needs_cue(&self) -> bool {
        // At the last refusal not even a fallback cut from this text could
        // pass, so another paid try of the same text would end the same way.
        // The count is this text's under the condition it is raised by, and a
        // change of the text clears it.
        if self.rejections >= REJECTION_LATCH
            && (self.cue.is_some()
                || self.cue_hash.as_deref() == Some(content_hash(&self.content).as_str()))
        {
            return false;
        }
        match (&self.cue, &self.cue_hash) {
            (Some(cue), Some(hash)) => {
                cue == LEGACY_PLACEHOLDER || *hash != content_hash(&self.content)
            }
            _ => true,
        }
    }
}

/// `project`'s live memories at `now`, in the order 0.49 sent them: by tag,
/// then most recently updated first, then by id.
fn pack_memories(
    conn: &Connection,
    project: &str,
    now: i64,
    categories: &str,
    reader: &crate::memory_profile::visibility::Reader,
) -> rusqlite::Result<Vec<Memory>> {
    conn.prepare(&format!(
        "SELECT id, origin_category, content, importance, mural_cue, mural_cue_hash,
                mural_cue_rejection_count, revision
           FROM memories
           WHERE level = 'project' AND owner_id = :project AND {LIVE_MEMORY}
              AND category IN (SELECT value FROM json_each(:categories))
              AND mc_memory_visible(category, sensitive, :reader)
          ORDER BY origin_category ASC, updated_at DESC, id ASC"
    ))?
    .query_map(
         named_params! {":project": project, ":now": now, ":categories": categories, ":reader": reader.sql_arg()},
        |row| {
            Ok(Memory {
                id: row.get(0)?,
                category: row.get(1)?,
                content: row.get(2)?,
                importance: row.get(3)?,
                cue: row.get(4)?,
                cue_hash: row.get(5)?,
                rejections: row.get(6)?,
                revision: row.get(7)?,
            })
        },
    )?
    .collect()
}

/// The text that fills the task's input frame, in the frame's own shape: each
/// memory with its importance and the budget its cue must keep to.
pub(crate) fn input(pool: &[Memory], budget: Budget) -> String {
    let entries: Vec<String> = pool
        .iter()
        .map(|memory| {
            let importance = memory.importance.unwrap_or(DEFAULT_IMPORTANCE);
            format!(
                "[{}] {} importance={importance} (budget {})\n{}",
                memory.id,
                memory.category,
                budget.chars(importance),
                memory.content
            )
        })
        .collect();
    format!("### Memory pool to compress\n{}", entries.join("\n\n"))
}

/// One cue as a reply proposes it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ProposedCue {
    pub id: i64,
    /// Unescaped and trimmed.
    pub cue: String,
}

fn unescape(text: &str) -> String {
    text.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&amp;", "&")
}

/// Read a reply's `<cues>` manifest. A reply without a complete root element
/// is refused whole, so a reply cut off by its output limit writes nothing.
/// The cues themselves are not checked here.
pub(crate) fn parse_manifest(text: &str) -> Result<Vec<ProposedCue>, String> {
    let Some(root) = re(r"(?s)(?i-u:<cues\b)[^>]*>(.*?)(?i-u:</cues>)").captures(text) else {
        let open = re(r"(?i-u)<cues\b").is_match(text);
        let closed = re(r"(?i-u)</cues>").is_match(text);
        return Err(if open && !closed {
            "cues manifest missing closing root tag"
        } else {
            "cues manifest missing complete root element"
        }
        .into());
    };
    let body = root.get(1).map_or("", |found| found.as_str());
    let found = re(&format!(
        r#"<cue{JS_SPACE}+id="([0-9]+)"{JS_SPACE}*>((?s:.)*?)</cue>"#
    ))
    .captures_iter(body)
    .map(|entry| ProposedCue {
        // An id too long to be a memory's is no memory's id.
        id: entry[1].parse().unwrap_or(i64::MAX),
        cue: js_trim(&unescape(&entry[2])).to_owned(),
    })
    .collect();
    Ok(found)
}

/// What a reply's manifest holds for the memories a batch asked about.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Answers {
    /// The cue of each memory that got one.
    pub usable: Vec<ProposedCue>,
    /// The cues of memories the batch didn't ask about.
    pub strays: Vec<ProposedCue>,
    /// The memories without a cue, or with two different ones.
    pub unanswered: Vec<i64>,
}

impl Answers {
    /// Why each part of the reply is left out, for the run's record.
    fn left_out(&self) -> Vec<Dropped> {
        let strays = self.strays.iter().map(|stray| {
            Kind::Unreadable.reason(format!("memory {} is not one this batch sent", stray.id))
        });
        let unanswered = self.unanswered.iter().map(|id| {
            Kind::Unreadable.reason(format!("memory {id}: the reply gives no one cue for it"))
        });
        strays.chain(unanswered).collect()
    }
}

/// What a reply's manifest answers of the memories in `expected`. A stray or
/// missing id doesn't cost the batch its other cues; a reply without a single
/// usable one is refused.
pub(crate) fn validate_manifest(text: &str, expected: &[i64]) -> Result<Answers, String> {
    let (found, strays): (Vec<ProposedCue>, Vec<ProposedCue>) = parse_manifest(text)?
        .into_iter()
        .partition(|entry| expected.contains(&entry.id));
    let mut answers = Answers {
        usable: Vec::new(),
        strays,
        unanswered: Vec::new(),
    };
    for id in expected {
        let mut cues = found.iter().filter(|entry| entry.id == *id);
        match cues.next() {
            Some(first) if cues.all(|other| other == first) => answers.usable.push(first.clone()),
            _ => answers.unanswered.push(*id),
        }
    }
    if let (true, Some(reason)) = (answers.usable.is_empty(), answers.left_out().first()) {
        return Err(format!(
            "cues manifest has no usable cue: {}",
            reason.text()
        ));
    }
    Ok(answers)
}

/// The task kind.
pub(crate) struct CompressCues;

impl CompressCues {
    /// The run's batches for the context's owner, in order.
    pub(crate) fn plan_batches(
        &self,
        context: &TaskContext<'_>,
    ) -> Result<Vec<CompressCuesBatch>, String> {
        let Owner::Project { id: project, .. } = context.owner else {
            return Err(format!("{KIND} works on a project's memories only"));
        };
        let budget = Budget::of(context.declaration)?;
        // A pack may let its agents read a category without sending any of
        // its memories to the model that writes cues.
        let categories = context.declaration["categories"].to_string();
        let needing: Vec<Memory> = context
            .db
            .with_connection(|conn| {
                pack_memories(
                    conn,
                    project,
                    now_ms(),
                    &categories,
                    &context.memory_reader(),
                )
            })
            .map_err(|error| format!("reading the memories of {project}: {error}"))?
            .into_iter()
            .filter(Memory::needs_cue)
            .collect();
        needing
            .chunks(BATCH_SIZE)
            .map(|pool| {
                let text = input(pool, budget);
                let (system, message) = task_prompts(
                    context.profile,
                    KIND,
                    context.task_id(),
                    "user",
                    &[(INPUT_FRAME, text.as_str())],
                    &[("projectIdentity", project.as_str())],
                )?;
                Ok(CompressCuesBatch {
                    project: project.clone(),
                    system,
                    message,
                    budget,
                    sent: pool
                        .iter()
                        .map(|memory| Sent {
                            id: memory.id,
                            revision: memory.revision,
                            importance: memory.importance,
                            hash: content_hash(&memory.content),
                            content: memory.content.clone(),
                        })
                        .collect(),
                })
            })
            .collect()
    }
}

impl Task for CompressCues {
    fn kind(&self) -> &'static str {
        KIND
    }

    fn batches(&self, context: &TaskContext<'_>) -> Result<Vec<Box<dyn Batch>>, String> {
        Ok(self
            .plan_batches(context)?
            .into_iter()
            .map(|batch| Box::new(batch) as Box<dyn Batch>)
            .collect())
    }
}

/// A memory as a batch sent it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Sent {
    pub id: i64,
    pub revision: i64,
    /// The importance the model was shown, which sets the cue's budget.
    pub importance: Option<i64>,
    pub content: String,
    /// The hash of `content`: the text a cue from this batch is made from.
    pub hash: String,
}

/// One message of a compress-cues run.
pub(crate) struct CompressCuesBatch {
    project: String,
    system: String,
    message: String,
    budget: Budget,
    sent: Vec<Sent>,
}

impl CompressCuesBatch {
    fn ids(&self) -> Vec<i64> {
        self.sent.iter().map(|memory| memory.id).collect()
    }

    fn validate(&self, memory: &Sent, cue: &str) -> Result<(), Dropped> {
        validate_cue(
            cue,
            memory.importance.unwrap_or(DEFAULT_IMPORTANCE),
            memory.id,
            self.budget,
        )
    }
}

struct CueRepair {
    prompt: String,
    /// The first reply's cues, strays included, so the run still records
    /// those after the repair.
    proposals: Vec<ProposedCue>,
    /// The memories asked for again.
    asked: Vec<i64>,
}

impl Repair for CueRepair {
    fn prompt(&self) -> &str {
        &self.prompt
    }

    fn merge(&self, reply: &str) -> Option<String> {
        let corrected = validate_manifest(reply, &self.asked).ok()?.usable;
        let mut manifest = String::from("<cues>");
        let kept = self
            .proposals
            .iter()
            .filter(|proposal| !corrected.iter().any(|cue| cue.id == proposal.id));
        for cue in kept.chain(&corrected) {
            let escaped = cue
                .cue
                .replace('&', "&amp;")
                .replace('<', "&lt;")
                .replace('>', "&gt;");
            let _ = write!(manifest, "<cue id=\"{}\">{escaped}</cue>", cue.id);
        }
        manifest.push_str("</cues>");
        Some(manifest)
    }
}

impl TaskInput for CompressCuesBatch {
    fn system(&self) -> &str {
        &self.system
    }

    fn prompt(&self, window: Window, output_tokens: u64) -> Option<String> {
        window
            .admits(output_tokens, &self.system, &self.message)
            .then(|| self.message.clone())
    }

    fn accepts(&self, reply: &str) -> Result<(), String> {
        validate_manifest(reply, &self.ids()).map(|_| ())
    }

    fn repair(&self, reply: &str) -> Option<Box<dyn Repair>> {
        let Answers {
            usable,
            strays,
            unanswered,
        } = validate_manifest(reply, &self.ids()).ok()?;
        let mut asked = Vec::new();
        let mut prompt = String::from(
            "Correct only the refused cues listed below, using the original memory pool for their content. Reply with one <cues> manifest containing exactly one corrected <cue> per listed id. Omit all other ids. For a length refusal, the numbers are the measured characters and the maximum.\n\n",
        );
        for memory in &self.sent {
            let Some(proposal) = usable.iter().find(|proposal| proposal.id == memory.id) else {
                continue;
            };
            if let Err(reason) = self.validate(memory, &proposal.cue) {
                asked.push(memory.id);
                let _ = writeln!(prompt, "memory {}: {}", memory.id, reason.text());
            }
        }
        // A memory that only got no cue is due again anyway, so it isn't
        // worth a turn of its own; one that is needed asks for it too.
        if asked.is_empty() {
            return None;
        }
        for id in unanswered {
            asked.push(id);
            let _ = writeln!(prompt, "memory {id}: your reply gave no one cue for it");
        }
        Some(Box::new(CueRepair {
            prompt,
            proposals: usable.into_iter().chain(strays).collect(),
            asked,
        }))
    }
}

impl Batch for CompressCuesBatch {
    fn apply(&self, tx: &Transaction<'_>, reply: &TaskReply, run: i64) -> Result<Applied, String> {
        self.apply_with_cue_writes(tx, reply, run)
            .map(|(applied, _)| applied)
    }

    fn apply_with_cue_writes(
        &self,
        tx: &Transaction<'_>,
        reply: &TaskReply,
        _run: i64,
    ) -> Result<(Applied, Vec<CueWrite>), String> {
        let mut answers = validate_manifest(&reply.text, &self.ids())?;
        let (mut applied, cue_writes) = self
            .write(tx, &answers.usable, &answers.unanswered)
            .map_err(|error| format!("writing mural cues: {error}"))?;
        // One that got a fallback cue was written, not left out.
        let missing = answers.unanswered.len();
        answers
            .unanswered
            .retain(|id| !cue_writes.iter().any(|write| write.id == *id));
        applied.proposed += missing - answers.unanswered.len();
        applied.leave_out(answers.left_out());
        Ok((applied, cue_writes))
    }

    fn records_unusable_reply(&self) -> bool {
        true
    }

    fn skip_with_cue_writes(
        &self,
        tx: &Transaction<'_>,
        _run: i64,
    ) -> Result<(Applied, Vec<CueWrite>), String> {
        let (mut applied, cue_writes) = self
            .write(tx, &[], &self.ids())
            .map_err(|error| format!("counting memories without a cue: {error}"))?;
        applied.proposed = cue_writes.len();
        Ok((applied, cue_writes))
    }

    fn stands_alone(&self) -> bool {
        true
    }

    fn memory_ids(&self) -> Vec<i64> {
        self.ids()
    }
}

/// A memory row as a batch finds it when it writes.
struct Current {
    live: bool,
    revision: i64,
    content: String,
    cue: Option<String>,
    cue_hash: Option<String>,
    rejections: i64,
}

fn current(
    tx: &Transaction<'_>,
    id: i64,
    project: &str,
    now: i64,
) -> rusqlite::Result<Option<Current>> {
    tx.query_row(
        &format!(
            "SELECT level = 'project' AND owner_id = :project AND {LIVE_MEMORY},
                    content, mural_cue, mural_cue_hash, mural_cue_rejection_count, revision
               FROM memories WHERE id = :id"
        ),
        named_params! {":id": id, ":project": project, ":now": now},
        |row| {
            Ok(Current {
                live: row.get::<_, Option<bool>>(0)?.unwrap_or(false),
                content: row.get(1)?,
                cue: row.get(2)?,
                cue_hash: row.get(3)?,
                rejections: row.get(4)?,
                revision: row.get(5)?,
            })
        },
    )
    .optional()
}

/// Store a successful cue for memory `id`, with the hash of its source text.
fn store_cue(
    tx: &Transaction<'_>,
    id: i64,
    cue: &str,
    hash: &str,
    now: i64,
) -> rusqlite::Result<()> {
    tx.execute(
        "UPDATE memories
            SET mural_cue = ?2, mural_cue_hash = ?3, mural_cue_at = ?4, mural_cue_rejection_count = 0
          WHERE id = ?1",
        params![id, cue, hash, now],
    )?;
    Ok(())
}

impl CompressCuesBatch {
    /// Write what `proposals` hold, in `tx`, and count the run against each
    /// memory of `unanswered`, which got no cue. A memory that already has a
    /// cue for its current text is left alone; when that cue is the
    /// proposal's, it counts as neither applied nor dropped.
    fn write(
        &self,
        tx: &Transaction<'_>,
        proposals: &[ProposedCue],
        unanswered: &[i64],
    ) -> rusqlite::Result<(Applied, Vec<CueWrite>)> {
        let now = now_ms();
        let shared = mc_db::shared_changes::installed(tx)?;
        let mut applied = Applied {
            proposed: proposals.len(),
            ..Applied::default()
        };
        let mut cue_writes = Vec::new();
        for proposal in proposals {
            let id = proposal.id;
            let Some(sent) = self.sent.iter().find(|memory| memory.id == id) else {
                continue;
            };
            let Some(current) = current(tx, id, &self.project, now)?.filter(|current| current.live)
            else {
                applied.dropped.push(Kind::Gone.reason(format!(
                    "memory {id} is no longer a live memory of the project"
                )));
                continue;
            };
            // A cue made from older text would describe a memory that no
            // longer says it.
            if (shared && current.revision != sent.revision)
                || content_hash(&current.content) != sent.hash
            {
                applied.dropped.push(
                    Kind::Changed.reason(format!("memory {id} changed after the batch read it")),
                );
                continue;
            }
            let same_hash = current.cue_hash.as_deref() == Some(sent.hash.as_str());
            if current
                .cue
                .as_deref()
                .is_some_and(|cue| cue != LEGACY_PLACEHOLDER)
                && same_hash
            {
                if current.cue.as_deref() != Some(proposal.cue.as_str()) {
                    applied.dropped.push(Kind::NothingToDo.reason(format!(
                        "memory {id} already has a cue for its current text"
                    )));
                }
                continue;
            }
            let Err(reason) = self.validate(sent, &proposal.cue) else {
                store_cue(tx, id, &proposal.cue, &sent.hash, now)?;
                cue_writes.push(CueWrite { id, note: None });
                continue;
            };
            let (rejections, written) = self.count_try(tx, sent, &current, &proposal.cue, now)?;
            if written {
                cue_writes.push(CueWrite {
                    id,
                    note: Some(format!(
                        "Wrote a fallback cue after {rejections} refused runs; the last cue failed: {}",
                        reason.text()
                    )),
                });
                continue;
            }
            let note = if rejections >= REJECTION_LATCH {
                "; no valid fallback cue"
            } else {
                ""
            };
            applied.dropped.push(reason.map_text(|reason| format!(
                "memory {id}: cue refused ({reason}), rejection {rejections} of {REJECTION_LATCH}{note}"
            )));
        }
        // A model that leaves a memory out may do so every time. Counted like
        // a refused cue, it is not paid for without end.
        for id in unanswered {
            let Some(sent) = self.sent.iter().find(|memory| memory.id == *id) else {
                continue;
            };
            let Some(current) =
                current(tx, *id, &self.project, now)?.filter(|current| current.live)
            else {
                continue;
            };
            let has_cue = current
                .cue
                .as_deref()
                .is_some_and(|cue| cue != LEGACY_PLACEHOLDER)
                && current.cue_hash.as_deref() == Some(sent.hash.as_str());
            if has_cue
                || (shared && current.revision != sent.revision)
                || content_hash(&current.content) != sent.hash
            {
                continue;
            }
            let (tries, written) = self.count_try(tx, sent, &current, "", now)?;
            if written {
                cue_writes.push(CueWrite {
                    id: *id,
                    note: Some(format!(
                        "Wrote a fallback cue after {tries} runs without a usable cue; the last one gave none"
                    )),
                });
            }
        }
        applied.applied = cue_writes.len();
        Ok((applied, cue_writes))
    }

    /// Count a run that ended without a usable cue for `sent`. Once there were
    /// [`REJECTION_LATCH`] of them, try to make a fallback cue by shortening
    /// `last_try` or the memory's text. Returns the count and whether a fallback was stored.
    fn count_try(
        &self,
        tx: &Transaction<'_>,
        sent: &Sent,
        current: &Current,
        last_try: &str,
        now: i64,
    ) -> rusqlite::Result<(i64, bool)> {
        // Text edits clear the counter. If an old cue is still stored,
        // leave its hash alone so the mural won't draw it as current.
        let same_hash = current.cue_hash.as_deref() == Some(sent.hash.as_str());
        let tries = if same_hash || current.cue.is_some() {
            current.rejections.saturating_add(1).min(REJECTION_LATCH)
        } else {
            1
        };
        if tries >= REJECTION_LATCH {
            if let Some(fallback) = fallback_cue(sent, last_try, self.budget) {
                store_cue(tx, sent.id, &fallback, &sent.hash, now)?;
                return Ok((tries, true));
            }
        }
        tx.execute(
            "UPDATE memories SET mural_cue_rejection_count = ?2,
                    mural_cue_hash = CASE WHEN mural_cue IS NULL THEN ?3 ELSE mural_cue_hash END
              WHERE id = ?1",
            params![sent.id, tries, &sent.hash],
        )?;
        Ok((tries, false))
    }
}

#[cfg(any(test, feature = "test-support"))]
#[cfg_attr(not(test), allow(dead_code, unused_imports))]
#[path = "compress_cues_tests.rs"]
pub mod tests;
