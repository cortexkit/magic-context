//! Rows and transactions for committing the historian's first turn.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

use rusqlite::{params, Connection, OptionalExtension, Transaction};
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::ContextDb;

/// The send record kept before a first turn goes out.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Send {
    pub publication_id: String,
    pub run_attempt: i64,
    pub stage_key: String,
    /// The chunk's first and last ordinal.
    pub chunk: (u64, u64),
}

/// A fact extracted from the `<facts>` block.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "FactCandidateWire")]
pub struct FactCandidate {
    pub category: String,
    pub content: String,
    /// Optional forward-compatible anchor. Current TypeScript facts are
    /// unanchored; when absent and the last compartment is discarded during
    /// boundary healing, the fact is skipped because its source compartment
    /// cannot be proven.
    #[serde(default)]
    pub origin_compartment_index: Option<u64>,
    /// The printed `[A]`/`[A-B]` ranges of `<new_messages>` lines the fact cites,
    /// written as `messages=A-B,C` in its anchor prefix: one to three, in the
    /// order written. Empty when the historian wrote none; only the two-pass
    /// historian's first turn asks for them. See [`resolve_fact_anchor`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub source_ranges: Vec<FactSourceRange>,
}

/// A [`FactCandidate`] as stored or written by an older parser, which kept
/// a single cited range under `source_range`.
#[derive(Deserialize)]
struct FactCandidateWire {
    category: String,
    content: String,
    #[serde(default)]
    origin_compartment_index: Option<u64>,
    #[serde(default)]
    source_ranges: Vec<FactSourceRange>,
    #[serde(default)]
    source_range: Option<FactSourceRange>,
}

impl From<FactCandidateWire> for FactCandidate {
    fn from(wire: FactCandidateWire) -> Self {
        let mut source_ranges = wire.source_ranges;
        if source_ranges.is_empty() {
            source_ranges.extend(wire.source_range);
        }
        Self {
            category: wire.category,
            content: wire.content,
            origin_compartment_index: wire.origin_compartment_index,
            source_ranges,
        }
    }
}

/// An inclusive raw-ordinal range a fact anchor cites.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FactSourceRange {
    pub start: u64,
    pub end: u64,
}

/// A fact anchor resolved against the compartments of the same reply that are
/// published and the `[N]`/`[N-M]` lines the historian was sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedFactAnchor {
    /// 1-based position of the anchored compartment among the published ones.
    pub compartment_index: u64,
    /// Positions in the printed-line list of the lines that exactly tile the
    /// cited range, in order.
    pub block_indexes: Vec<usize>,
}

/// Resolve a fact's source anchor. Anything that does not resolve exactly is an
/// unknown anchor; nothing is guessed:
/// - one to three ranges, and the index must name a published compartment (a
///   discarded tail does not count);
/// - no range may be the whole `chunk`, which cannot tell this fact's evidence
///   from unrelated lines;
/// - each range must lie inside that compartment, and start at a printed line's
///   start and end at a printed line's end, so the printed lines inside it tile
///   it exactly;
/// - no printed line may serve two ranges.
///
/// `compartments`, `printed_blocks` and `chunk` are inclusive `(start, end)`
/// ordinal ranges, in order. The TypeScript publisher (`resolveTurnOneFactAnchor`
/// in packages/plugin/src/features/magic-context/memory/turn-one-publication.ts)
/// applies the same rules; both are pinned by
/// tests/fixtures/turn-one-anchor-goldens.json and testdata/turn-one-anchor-ranges.json.
pub fn resolve_fact_anchor(
    fact: &FactCandidate,
    compartments: &[(u64, u64)],
    printed_blocks: &[(u64, u64)],
    chunk: (u64, u64),
) -> Option<ResolvedFactAnchor> {
    let index = fact.origin_compartment_index?;
    if fact.source_ranges.is_empty() || fact.source_ranges.len() > 3 {
        return None;
    }
    let slot = usize::try_from(index).ok()?.checked_sub(1)?;
    let &(compartment_start, compartment_end) = compartments.get(slot)?;
    let mut block_indexes = Vec::new();
    for range in &fact.source_ranges {
        if (range.start, range.end) == chunk {
            return None;
        }
        if range.start > range.end || range.start < compartment_start || range.end > compartment_end
        {
            return None;
        }
        let tiling: Vec<usize> = printed_blocks
            .iter()
            .enumerate()
            .filter(|(_, &(start, end))| start >= range.start && end <= range.end)
            .map(|(position, _)| position)
            .collect();
        let first = printed_blocks.get(*tiling.first()?)?;
        let last = printed_blocks.get(*tiling.last()?)?;
        if first.0 != range.start || last.1 != range.end {
            return None;
        }
        block_indexes.extend(tiling);
    }
    let distinct: std::collections::BTreeSet<usize> = block_indexes.iter().copied().collect();
    if distinct.len() != block_indexes.len() {
        return None;
    }
    Some(ResolvedFactAnchor {
        compartment_index: index,
        block_indexes,
    })
}

/// A printed block of the chunk. A host-framed entry can print several lines
/// under the same stored ordinal, but they are admitted as one block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrintedBlock {
    /// `U`, `A`, or `R` for source-labelled relays, never user evidence.
    pub role: String,
    pub start: u64,
    pub end: u64,
    /// The line's message texts, in order.
    pub parts: Vec<String>,
    /// The byte offset in `Chunk::input` where the line ends, so a cut of the
    /// input shows which lines the summarizer saw whole.
    pub text_end: usize,
}

pub fn join_evidence_parts(parts: &[String]) -> String {
    parts.join(" / ")
}

/// A JSON column without the named members. Anything but JSON text is left as
/// it is.
macro_rules! without {
    ($column:literal, $members:literal) => {
        concat!(
            "CASE WHEN typeof(",
            $column,
            ") = 'text' AND json_valid(",
            $column,
            ") THEN json_remove(",
            $column,
            ", ",
            $members,
            ") ELSE ",
            $column,
            " END"
        )
    };
}

/// ck-mc stores only `prompt`; the other members are the plugin's.
pub const STAGE_REQUEST: &str = without!(
    "request_json",
    "'$.prompt', '$.chunk', '$.system', '$.formatInstruction', '$.toolSurface', '$.checkToolSurface'"
);
pub const STAGE_REPLY: &str = without!(
    "reply_json",
    "'$.text', '$.assistantText', '$.reasoning', '$.messages', '$.completedToolCalls',
     '$.curateMemoryToolCalls', '$.meta'"
);

/// The assignments that remove a stage's texts where `when` holds, for the
/// update that settles it.
pub fn clear_stage(when: &str) -> String {
    format!(
        "request_json = CASE WHEN {when} THEN {STAGE_REQUEST} ELSE request_json END,
         reply_json = CASE WHEN {when} THEN {STAGE_REPLY} ELSE reply_json END"
    )
}

/// Give up an open send record whose outcome need not block future sends.
/// Returns whether it was still open.
pub fn supersede(conn: &Connection, stage_key: &str) -> rusqlite::Result<bool> {
    conn.execute(
        &format!(
            "UPDATE memory_stage_attempts SET state = 'superseded', {}
             WHERE stage_key = ?1 AND stage = 'turn_one' AND state IN ('sending', 'dispatched')",
            clear_stage("1")
        ),
        params![stage_key],
    )
    .map(|changed| changed > 0)
}

/// Send records whose answers were recovered after a restart and handed to
/// the session for publication, so [`committed`] can log that recovery.
pub fn validated() -> &'static Mutex<BTreeSet<(PathBuf, String)>> {
    static VALIDATED: OnceLock<Mutex<BTreeSet<(PathBuf, String)>>> = OnceLock::new();
    VALIDATED.get_or_init(Mutex::default)
}

/// The publication of `stage` committed in `db`: when its answer was
/// followed after a restart, say so here, where it is stored.
pub(crate) fn committed(db: &ContextDb, session: &str, stage: &str) {
    if validated()
        .lock()
        .expect("validated follows")
        .remove(&(db.path.clone(), stage.to_owned()))
    {
        tracing::info!(
            target: "mc_module::summary::follow",
            %session,
            %stage,
            "ck-mc: historian: published a first turn followed after a restart"
        );
    }
}

/// What a first turn publishes besides its summaries.
#[derive(Clone, Debug)]
pub struct Publication {
    pub send: Send,
    pub project: String,
    pub session: String,
    /// The printed lines the summarizer saw whole.
    pub blocks: Vec<PrintedBlock>,
    /// The facts of the reply, kept as candidates. Empty with memory off,
    /// when the first turn asks for no facts.
    pub candidates: Vec<FactCandidate>,
}

/// What [`commit`] stored.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Committed {
    pub commit_order: i64,
    pub candidates: usize,
    pub anchored: usize,
    pub blocks: usize,
    dropped_outside_span: usize,
    skipped_unpromotable: usize,
    skipped_existing: usize,
}

impl Committed {
    pub(crate) fn log_facts(&self, publication: &Publication) {
        tracing::info!(
            target: "mc_module::summary::two_pass::turn_one",
            publication_id = publication.send.publication_id.as_str(),
            run_attempt = publication.send.run_attempt,
            candidate_facts = publication.candidates.len(),
            facts_stored = self.candidates,
            facts_stored_unknown_evidence = self.candidates - self.anchored,
            facts_dropped_outside_span = self.dropped_outside_span,
            facts_skipped_unpromotable = self.skipped_unpromotable,
            facts_skipped_existing = self.skipped_existing,
            "ck-mc: [historian] Stored candidate facts"
        );
    }
}

/// Why a publication can never be committed: trying it again changes nothing.
#[derive(Debug)]
pub(crate) struct Unpublishable(String);

impl std::fmt::Display for Unpublishable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Unpublishable {}

/// Commit a first turn's publication inside the transaction that stores its
/// summaries (`compartment_ids` and `ranges`, in reply order): the
/// publication commits exactly once with the next commit order, the send
/// becomes `published`, each new summary is counted once in the activity
/// ledger, and the facts become candidates with the lines they cite. Fails
/// with [`Unpublishable`] when the publication already committed or its send
/// was released, which rolls the summaries back too.
pub fn commit(
    tx: &Transaction<'_>,
    publication: &Publication,
    compartment_ids: &[i64],
    ranges: &[(u64, u64)],
    now_ms: i64,
) -> rusqlite::Result<Committed> {
    let send = &publication.send;
    let state: Option<String> = tx
        .query_row(
            "SELECT state FROM memory_stage_attempts WHERE stage_key = ?1",
            params![send.stage_key],
            |row| row.get(0),
        )
        .optional()?;
    if matches!(state.as_deref(), Some("revoked" | "expired" | "superseded")) {
        return Err(rusqlite::Error::ToSqlConversionFailure(Box::new(
            Unpublishable("the first turn's send was released before publication".into()),
        )));
    }
    let stored_scope: Option<String> = tx
        .query_row(
            "SELECT project_path FROM memory_publications WHERE publication_id = ?1",
            [&send.publication_id],
            |row| row.get(0),
        )
        .optional()?;
    use crate::memory_levels::SUMMARY_ONLY_STAGE_KEY;
    let summary_only = stored_scope.as_deref() == Some(SUMMARY_ONLY_STAGE_KEY);
    if summary_only != (publication.project == SUMMARY_ONLY_STAGE_KEY)
        || (summary_only && !publication.candidates.is_empty())
    {
        return Err(rusqlite::Error::ToSqlConversionFailure(Box::new(
            Unpublishable("a summary-only publication cannot write facts".into()),
        )));
    }
    let changed = tx.execute(
        "UPDATE memory_publications
         SET commit_order = (SELECT COALESCE(MAX(commit_order), 0) + 1 FROM memory_publications),
             committed_at = ?1
         WHERE publication_id = ?2 AND commit_order IS NULL",
        params![now_ms, send.publication_id],
    )?;
    if changed != 1 {
        return Err(rusqlite::Error::ToSqlConversionFailure(Box::new(
            Unpublishable(format!(
                "memory publication {} is already committed",
                send.publication_id
            )),
        )));
    }
    let commit_order: i64 = tx.query_row(
        "SELECT commit_order FROM memory_publications WHERE publication_id = ?1",
        params![send.publication_id],
        |row| row.get(0),
    )?;
    tx.execute(
        "UPDATE memory_stage_attempts SET state = 'published' WHERE stage_key = ?1",
        params![send.stage_key],
    )?;
    tx.execute(
        &format!(
            "UPDATE memory_stage_attempts SET state = 'superseded', {}
             WHERE project_path = ?1 AND publication_id = ?2 AND stage = 'turn_one'
               AND state = 'dispatched' AND stage_key IS NOT ?3",
            clear_stage("1")
        ),
        params![publication.project, send.publication_id, send.stage_key],
    )?;
    if summary_only {
        return Ok(Committed {
            commit_order,
            ..Committed::default()
        });
    }
    for id in compartment_ids {
        tx.execute(
            "INSERT OR IGNORE INTO memory_activity_ledger(project_path, publication_id, compartment_id, committed_at)
             VALUES (?1, ?2, ?3, ?4)",
            params![publication.project, send.publication_id, id, now_ms],
        )?;
    }
    let mut committed = Committed {
        commit_order,
        ..Committed::default()
    };
    if ranges.is_empty() {
        return Ok(committed);
    }
    // Summaries are contiguous: a cited range outside their outer bounds
    // points at an unpublished tail, and its fact is dropped.
    let published = (
        ranges.iter().map(|range| range.0).min().unwrap_or(0),
        ranges.iter().map(|range| range.1).max().unwrap_or(0),
    );
    let printed: Vec<(u64, u64)> = publication
        .blocks
        .iter()
        .map(|block| (block.start, block.end))
        .collect();
    for (index, fact) in publication.candidates.iter().enumerate() {
        // No category check here: validation admitted each fact under a
        // fact category of the session's profile.
        if fact.content.trim().is_empty() {
            committed.skipped_unpromotable += 1;
            continue;
        }
        if fact.source_ranges.iter().any(|range| {
            range.start.min(range.end) < published.0 || range.start.max(range.end) > published.1
        }) {
            committed.dropped_outside_span += 1;
            continue;
        }
        let resolved = resolve_fact_anchor(fact, ranges, &printed, send.chunk);
        let compartment = resolved
            .as_ref()
            .and_then(|resolved| compartment_ids.get(resolved.compartment_index as usize - 1));
        let inserted = tx.execute(
            "INSERT OR IGNORE INTO memory_pending_facts
                (project_path, publication_id, fact_index, compartment_id, category, content,
                 anchor_known, state, fact_attempts, reason)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'retryable', 0, NULL)",
            params![
                publication.project,
                send.publication_id,
                index as i64,
                compartment,
                fact.category,
                fact.content,
                i64::from(resolved.is_some()),
            ],
        )?;
        if inserted != 1 {
            committed.skipped_existing += 1;
            continue;
        }
        committed.candidates += 1;
        let Some(resolved) = resolved else {
            continue;
        };
        committed.anchored += 1;
        let fact_id = tx.last_insert_rowid();
        for range in &fact.source_ranges {
            let selected: Vec<&PrintedBlock> = resolved
                .block_indexes
                .iter()
                .map(|index| &publication.blocks[*index])
                .filter(|block| block.start >= range.start && block.end <= range.end)
                .collect();
            let role = if selected.iter().all(|block| block.role == selected[0].role) {
                selected[0].role.clone()
            } else {
                "mixed".to_owned()
            };
            let parts: Vec<String> = if role == "mixed" {
                selected
                    .iter()
                    .map(|block| {
                        let span = if block.start == block.end {
                            block.start.to_string()
                        } else {
                            format!("{}-{}", block.start, block.end)
                        };
                        format!(
                            "[{span}] {}: {}",
                            block.role,
                            join_evidence_parts(&block.parts)
                        )
                    })
                    .collect()
            } else {
                selected
                    .iter()
                    .flat_map(|block| block.parts.clone())
                    .collect()
            };
            committed.blocks += tx.execute(
                "INSERT OR IGNORE INTO memory_fact_blocks
                    (publication_id, source_session_id, start_ordinal, end_ordinal, role, parts_json, joined_text)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    send.publication_id,
                    publication.session,
                    range.start as i64,
                    range.end as i64,
                    role,
                    serde_json::to_string(&parts).expect("strings serialize"),
                    join_evidence_parts(&parts),
                ],
            )?;
            let block_id: i64 = tx.query_row(
                "SELECT id FROM memory_fact_blocks
                 WHERE publication_id = ?1 AND start_ordinal = ?2 AND end_ordinal = ?3",
                params![send.publication_id, range.start as i64, range.end as i64],
                |row| row.get(0),
            )?;
            tx.execute(
                "INSERT OR IGNORE INTO memory_fact_block_links(fact_id, block_id) VALUES (?1, ?2)",
                params![fact_id, block_id],
            )?;
        }
    }
    Ok(committed)
}

/// Drop the candidate facts of a session's summaries from `sequence` on, with
/// the evidence only they cite, before a revert deletes those summaries: what
/// the person took back must not become a memory of the project. A fact no
/// line anchors to one summary goes when any summary of its publication does.
/// A fact already sent to a second turn, whose reply decides what becomes of
/// it, goes too: the reply can then write nothing for it, because applying a
/// decision checks that the send still holds the fact. A fact already decided
/// stays, as the memory made from it does. Returns
/// the projects that lost candidates.
pub(crate) fn withdraw(
    tx: &Connection,
    harness: &str,
    session: &str,
    sequence: i64,
) -> rusqlite::Result<Vec<String>> {
    let found: Vec<(i64, String)> = tx
        .prepare(
            "SELECT DISTINCT f.id, f.project_path FROM compartments c
               JOIN memory_activity_ledger l ON l.compartment_id = c.id
               JOIN memory_publications p ON p.publication_id = l.publication_id
                AND p.source_session_id = c.session_id
               JOIN memory_pending_facts f ON f.publication_id = p.publication_id
              WHERE c.session_id = ?1 AND c.harness = ?2 AND c.sequence >= ?3
                AND f.state IN ('retryable', 'in_flight')
                AND (f.compartment_id IS NULL OR f.compartment_id = c.id)",
        )?
        .query_map(params![session, harness, sequence], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    if found.is_empty() {
        return Ok(Vec::new());
    }
    let facts = json!(found.iter().map(|(id, _)| id).collect::<Vec<_>>()).to_string();
    let blocks: Vec<i64> = tx
        .prepare(
            "SELECT DISTINCT block_id FROM memory_fact_block_links
              WHERE fact_id IN (SELECT value FROM json_each(?1))",
        )?
        .query_map([&facts], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    tx.execute(
        "DELETE FROM memory_fact_block_links WHERE fact_id IN (SELECT value FROM json_each(?1))",
        [&facts],
    )?;
    tx.execute(
        "DELETE FROM memory_pending_facts WHERE id IN (SELECT value FROM json_each(?1))",
        [&facts],
    )?;
    tx.execute(
        "DELETE FROM memory_fact_blocks WHERE id IN (SELECT value FROM json_each(?1))
          AND NOT EXISTS (SELECT 1 FROM memory_fact_block_links l
                           WHERE l.block_id = memory_fact_blocks.id)",
        [json!(blocks).to_string()],
    )?;
    let mut projects: Vec<String> = found.into_iter().map(|(_, project)| project).collect();
    projects.sort();
    projects.dedup();
    Ok(projects)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fact_links_never_borrow_a_block_from_another_publication() {
        let mut conn = crate::context_db::ContextDb::fresh_in_memory();
        let tx = conn.transaction().unwrap();
        for id in ["first", "second"] {
            tx.execute("INSERT INTO memory_publications(publication_id,project_path,source_session_id) VALUES (?1,'project','session')", [id]).unwrap();
            let publication = Publication {
                send: Send {
                    publication_id: id.into(),
                    run_attempt: 1,
                    stage_key: id.into(),
                    chunk: (1, 3),
                },
                project: "project".into(),
                session: "session".into(),
                blocks: vec![PrintedBlock {
                    role: "U".into(),
                    start: 2,
                    end: 2,
                    parts: vec![id.into()],
                    text_end: 0,
                }],
                candidates: vec![FactCandidate {
                    category: "architecture".into(),
                    content: "An anchored fact".into(),
                    origin_compartment_index: Some(1),
                    source_ranges: vec![FactSourceRange { start: 2, end: 2 }],
                }],
            };
            assert_eq!(
                commit(&tx, &publication, &[], &[(1, 3)], 1)
                    .unwrap()
                    .anchored,
                1
            );
        }
        let pairs = tx.prepare("SELECT f.publication_id,b.publication_id FROM memory_fact_block_links l
            JOIN memory_pending_facts f ON f.id=l.fact_id JOIN memory_fact_blocks b ON b.id=l.block_id ORDER BY f.publication_id")
            .unwrap().query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))).unwrap().collect::<Result<Vec<_>, _>>().unwrap();
        assert_eq!(
            pairs,
            [
                ("first".into(), "first".into()),
                ("second".into(), "second".into())
            ],
            "the mover finds links through the block's own publication"
        );
    }
}

#[cfg(test)]
#[path = "context_db_summary_only_tests.rs"]
mod summary_only_tests;
