//! The memory, note, git-commit and primer lanes. Each reads `mc.db`
//! the way the TypeScript plugin's lane does and scores the same way.
//!
//! Memories, commits and primers each have a full-text half and, when the
//! query was embedded, a semantic half over the vectors stored for the same
//! provider. A hit found by both halves scores 0.7 × meaning + 0.3 ×
//! full-text rank; a hit found by one scores that half alone, discounted.
//! Notes match by words only.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::time::Instant;

use rusqlite::{params, Connection};

use super::lab::HistorySearchTiming;
use super::messages::{DateRange, Query};
use super::text::{preview, relaxed_fts_query, sanitize_fts_query};
use crate::embedding;
use crate::storage_name::StorageId;

/// A lane's score when only one of its full-text and semantic halves matched.
const SINGLE_SOURCE_PENALTY: f64 = 0.8;
const SEMANTIC_WEIGHT: f64 = 0.7;
const FTS_WEIGHT: f64 = 0.3;

/// The query's embedding, and the model ids stored vectors must carry to be
/// compared with it: one for memories, commits and primers, one for history
/// chunks, whose id also names how history was cut into chunks.
#[derive(Clone, Copy)]
pub struct Semantic<'a> {
    pub vector: &'a [f32],
    pub model_id: &'a str,
    pub chunk_model_id: &'a str,
}

/// How many hits each half keeps for reranking (`RERANK_LANE_LIMIT`).
pub const HALF_LIMIT: usize = 25;

/// A source's two rankings before they are combined: by words alone and by
/// meaning alone, best first, at most [`HALF_LIMIT`] each. An explicit
/// search that reranks fuses these instead of the combined scores, as the
/// plugin's rerank lanes do.
#[derive(Debug)]
pub struct Halves<T> {
    pub words: Vec<T>,
    pub meaning: Vec<T>,
}

impl<T> Default for Halves<T> {
    fn default() -> Self {
        Self {
            words: Vec::new(),
            meaning: Vec::new(),
        }
    }
}

/// Best score first, ties by `tie`; then cut to [`HALF_LIMIT`].
fn rank_half<T>(
    mut hits: Vec<T>,
    score: impl Fn(&T) -> f64,
    tie: impl Fn(&T, &T) -> std::cmp::Ordering,
) -> Vec<T> {
    hits.sort_by(|left, right| {
        score(right)
            .partial_cmp(&score(left))
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| tie(left, right))
    });
    hits.truncate(HALF_LIMIT);
    hits
}

/// One hit's score from its two halves, and which halves matched.
fn hybrid(semantic: Option<f64>, fts: Option<f64>) -> Option<(f64, &'static str)> {
    let (score, kind) = match (semantic, fts) {
        (Some(semantic), Some(fts)) => (SEMANTIC_WEIGHT * semantic + FTS_WEIGHT * fts, "hybrid"),
        (Some(semantic), None) => (semantic * SINGLE_SOURCE_PENALTY, "semantic"),
        (None, Some(fts)) => (fts * SINGLE_SOURCE_PENALTY, "fts"),
        (None, None) => return None,
    };
    (score > 0.0).then_some((score, kind))
}

/// Stored vectors for `model_id`, keyed by the row they belong to.
fn vectors<K: Ord + rusqlite::types::FromSql>(
    conn: &Connection,
    sql: &str,
    bindings: impl rusqlite::Params,
) -> BTreeMap<K, Vec<f32>> {
    let read = || -> rusqlite::Result<BTreeMap<K, Vec<f32>>> {
        let mut statement = conn.prepare_cached(sql)?;
        let rows = statement.query_map(bindings, |row| {
            Ok((row.get::<_, K>(0)?, row.get::<_, Vec<u8>>(1)?))
        })?;
        let mut found = BTreeMap::new();
        for row in rows {
            let (key, blob) = row?;
            if let Some(vector) = embedding::decode(&blob) {
                found.insert(key, vector);
            }
        }
        Ok(found)
    };
    read().unwrap_or_default()
}

/// How close each vector `sql` selects is to `query`, with what `key` reads
/// of its row. `sql` selects the vector as its first column. Vectors are
/// scored as SQLite reads them, so one is held at a time, and a search that
/// is cut short stops between two of them. `go_on` can end the read early;
/// a failed read gives nothing, even if earlier rows scored.
fn scores<K>(
    conn: &Connection,
    sql: &str,
    bindings: impl rusqlite::Params,
    query: &[f32],
    key: impl Fn(&rusqlite::Row<'_>) -> rusqlite::Result<K>,
    go_on: impl Fn() -> bool,
) -> Vec<(K, f64)> {
    let read = || -> rusqlite::Result<Vec<(K, f64)>> {
        let mut statement = conn.prepare_cached(sql)?;
        let mut rows = statement.query(bindings)?;
        let mut scored = Vec::new();
        let mut read = 0_usize;
        while let Some(row) = rows.next()? {
            if read.is_multiple_of(128) && !go_on() {
                break;
            }
            read += 1;
            let blob: VectorBlob = row.get(0)?;
            if let Some(vector) = embedding::decode(blob.as_ref()) {
                scored.push((key(row)?, embedding::similarity(query, &vector)));
            }
        }
        Ok(scored)
    };
    read().unwrap_or_default()
}

/// Memory full-text candidates read before ranking.
const MEMORY_FTS_CANDIDATES: usize = 50;
const MAX_NOTE_KEYWORD_SCORE: f64 = 3.5;
const RRF_IDF_FALLOFF: f64 = 100.0;

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as i64)
}

fn linear_decay(rank: usize, total: usize) -> f64 {
    if total == 0 {
        return 0.0;
    }
    (1.0 - rank as f64 / total as f64).max(0.0)
}

/// The level of a memory `ctx_search` reads: the session's project's own,
/// or its workspace's.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum MemoryLevel {
    Project,
    Workspace,
    Agent,
}

/// Whose memories `ctx_search` reads for one session: the project-level
/// memories its project owns and, when the session is in a workspace, the
/// workspace-level memories that workspace owns. These are the levels the
/// history head draws from (`head_memories::read_rows`), apart from global
/// memories: the full-text index leaves those out, and the head shows the
/// person's profile in full already.
#[derive(Clone, Copy, Debug)]
pub struct MemoryOwners<'a> {
    /// The session's project; `None` when it has none.
    pub project: Option<&'a str>,
    /// The session's current workspace, from its memory context; `None`
    /// when it is in none.
    pub workspace: Option<&'a str>,
    pub agent: Option<&'a str>,
    pub reader: &'a super::MemoryReader,
}

impl MemoryOwners<'_> {
    /// Whether these owners could own any memory.
    pub fn any(&self) -> bool {
        self.project.is_some() || self.workspace.is_some() || self.agent.is_some()
    }
}

/// The condition a `memories` row aliased `m` meets when one of
/// [`MemoryOwners`] owns it, with the project bound to `?1` and the
/// workspace to `?2` and agent to `?3`. NULL matches no owner.
const OWNED_BY: &str = "((m.level = 'project' AND m.owner_id = ?1)
    OR (m.level = 'workspace' AND m.owner_id = ?2)
    OR (m.level = 'agent' AND m.owner_id = ?3))";

#[derive(Clone, Debug, PartialEq)]
pub struct MemoryHit {
    pub id: i64,
    pub level: MemoryLevel,
    pub category: String,
    pub content: String,
    /// Keep full text internal for hint scoring; tool replies use only `content`.
    pub(super) hint_content: String,
    pub score: f64,
    pub match_type: &'static str,
}

#[derive(Clone, Debug)]
pub struct SearchMemory {
    pub id: i64,
    pub level: MemoryLevel,
    pub category: String,
    pub content: String,
    until: Option<String>,
    pub created_at: i64,
}

impl SearchMemory {
    /// Whether the prompt shows this memory with its current text.
    pub(super) fn shown_in(&self, seen: &BTreeMap<i64, String>) -> bool {
        seen.get(&self.id) == Some(&self.content)
    }

    pub(super) fn preview(&self) -> String {
        mc_db::memory_until::append(preview(&self.content), self.until.as_deref()).into_owned()
    }
}

/// Every current memory `owners` own: active or permanent, not expired.
pub fn searchable_memories(
    conn: &Connection,
    owners: MemoryOwners<'_>,
) -> rusqlite::Result<Vec<SearchMemory>> {
    searchable_memories_inner(conn, owners, Some(owners.reader), None)
}

/// The memories of `ids` that [`searchable_memories`] would list, by id.
pub(super) fn searchable_memories_named(
    conn: &Connection,
    owners: MemoryOwners<'_>,
    ids: &[i64],
) -> rusqlite::Result<BTreeMap<i64, SearchMemory>> {
    let memories = searchable_memories_inner(conn, owners, Some(owners.reader), Some(ids))?;
    Ok(memories
        .into_iter()
        .map(|memory| (memory.id, memory))
        .collect())
}

fn searchable_memories_inner(
    conn: &Connection,
    owners: MemoryOwners<'_>,
    reader: Option<&super::MemoryReader>,
    ids: Option<&[i64]>,
) -> rusqlite::Result<Vec<SearchMemory>> {
    // The `CROSS JOIN` looks each named memory up by its key; left to choose,
    // SQLite can list everything the owners have and pick the ids from it.
    let from = match ids {
        Some(_) => "json_each(?6) AS wanted CROSS JOIN memories m ON m.id = wanted.value",
        None => "memories m",
    };
    let visibility = reader.map_or("", |_| "AND mc_memory_visible(m.category, m.sensitive, ?5)");
    let condition_sql = mc_db::memory_until::condition_sql!();
    let mut statement = conn.prepare_cached(&format!(
        "SELECT m.id, m.origin_category, m.content, m.created_at, m.level, {condition_sql}
           FROM {from}
          WHERE {OWNED_BY} AND m.status IN ('active', 'permanent')
            AND (m.expires_at IS NULL OR m.expires_at > ?4)
            {visibility}"
    ))?;
    let chain = reader.map(super::MemoryReader::sql_arg);
    let wanted = ids.map(|ids| serde_json::to_string(ids).expect("ids serialize"));
    let binds: [&dyn rusqlite::ToSql; 6] = [
        &owners.project,
        &owners.workspace,
        &owners.agent,
        &now_ms(),
        &chain,
        &wanted,
    ];
    let used = match (&chain, &wanted) {
        (_, Some(_)) => 6,
        (Some(_), None) => 5,
        (None, None) => 4,
    };
    let rows = statement.query_map(&binds[..used], |row| {
        Ok(SearchMemory {
            id: row.get(0)?,
            level: match row.get::<_, String>(4)?.as_str() {
                "workspace" => MemoryLevel::Workspace,
                "agent" => MemoryLevel::Agent,
                _ => MemoryLevel::Project,
            },
            category: row.get(1)?,
            content: row.get(2)?,
            created_at: row.get(3)?,
            until: row.get(5)?,
        })
    })?;
    rows.collect()
}

/// Up to `limit` of the project's current memories matching `query` by
/// words, best first, with the relaxed query when the strict one finds
/// nothing (`searchMemoriesFTS`).
pub fn memory_words(
    conn: &Connection,
    project: &str,
    query: &str,
    limit: usize,
    reader: &crate::memory_profile::visibility::Reader,
) -> Vec<i64> {
    let trimmed = query.trim();
    if trimmed.is_empty() || limit == 0 {
        return Vec::new();
    }
    let mut ids = memory_fts_ids_limited(
        conn,
        project,
        &sanitize_fts_query(trimmed),
        None,
        limit,
        reader,
    );
    if ids.is_empty() {
        ids = memory_fts_ids_limited(
            conn,
            project,
            &relaxed_fts_query(trimmed),
            None,
            limit,
            reader,
        );
    }
    ids
}

/// Vectors of the project's current memories under `model_id`.
pub fn memory_vectors(
    conn: &Connection,
    project: &str,
    model_id: &str,
    reader: &crate::memory_profile::visibility::Reader,
) -> BTreeMap<i64, Vec<f32>> {
    vectors(
        conn,
        "SELECT e.memory_id, e.embedding FROM memory_embeddings e
           JOIN memories m ON m.id = e.memory_id
          WHERE m.level = 'project' AND m.owner_id = ?1 AND e.model_id = ?2
            AND m.status IN ('active', 'permanent')
            AND (m.expires_at IS NULL OR m.expires_at > ?3)
            AND mc_memory_visible(m.category, m.sensitive, ?4)",
        params![project, model_id, now_ms(), reader.sql_arg()],
    )
}

fn memory_fts_ids(
    conn: &Connection,
    owners: MemoryOwners<'_>,
    fts: &str,
    dates: Option<DateRange>,
    limit: usize,
    reader: Option<&super::MemoryReader>,
) -> Vec<i64> {
    let read = || -> rusqlite::Result<Vec<i64>> {
        let visibility =
            reader.map_or("", |_| "AND mc_memory_visible(m.category, m.sensitive, ?9)");
        let mut statement = conn.prepare_cached(&format!(
            "SELECT m.id FROM memories_fts JOIN memories m ON m.id = memories_fts.rowid
              WHERE {OWNED_BY} AND m.status IN ('active','permanent')
                 AND (m.expires_at IS NULL OR m.expires_at > ?4)
                 AND m.created_at BETWEEN ?5 AND ?6 AND memories_fts MATCH ?7
                {visibility}
               ORDER BY bm25(memories_fts), m.updated_at DESC, m.id ASC LIMIT ?8"
        ))?;
        let (from, to) = dates.map_or((i64::MIN, i64::MAX), |dates| (dates.from, dates.to));
        let chain = reader.map(super::MemoryReader::sql_arg);
        let binds: [&dyn rusqlite::ToSql; 9] = [
            &owners.project,
            &owners.workspace,
            &owners.agent,
            &now_ms(),
            &from,
            &to,
            &fts,
            &(limit as i64),
            &chain,
        ];
        let rows = statement.query_map(&binds[..if chain.is_some() { 9 } else { 8 }], |row| {
            row.get(0)
        })?;
        rows.collect()
    };
    if fts.is_empty() {
        Vec::new()
    } else {
        read().unwrap_or_default()
    }
}

fn memory_fts_ids_limited(
    conn: &Connection,
    project: &str,
    fts: &str,
    dates: Option<DateRange>,
    limit: usize,
    reader: &crate::memory_profile::visibility::Reader,
) -> Vec<i64> {
    if fts.is_empty() {
        return Vec::new();
    }
    let (from, to) = dates.map_or((i64::MIN, i64::MAX), |dates| (dates.from, dates.to));
    let read = || -> rusqlite::Result<Vec<i64>> {
        let mut statement = conn.prepare_cached(
            "SELECT memories.id FROM memories_fts INNER JOIN memories ON memories.id = memories_fts.rowid
              WHERE memories.level = 'project' AND memories.owner_id = ?1
                AND memories.status IN ('active', 'permanent')
                AND (memories.expires_at IS NULL OR memories.expires_at > ?2)
                AND memories.created_at BETWEEN ?3 AND ?4 AND memories_fts MATCH ?5
                AND mc_memory_visible(memories.category, memories.sensitive, ?7)
              ORDER BY bm25(memories_fts), memories.updated_at DESC, memories.id ASC LIMIT ?6",
        )?;
        let rows = statement.query_map(
            params![
                project,
                now_ms(),
                from,
                to,
                fts,
                limit as i64,
                reader.sql_arg()
            ],
            |row| row.get(0),
        )?;
        rows.collect()
    };
    read().unwrap_or_default()
}

/// Memories `owners` own, ranked by full-text match and meaning. `visible`
/// memories (whose current text is in a memory block in the prompt) are left
/// out. Visible matches in the first `limit` ranks come back with their levels.
///
/// Vectors are read as stored: a memory without one for this provider is
/// found by words only until the embedding drain gives it one.
#[allow(clippy::too_many_arguments)]
pub fn search_memories(
    conn: &Connection,
    owners: MemoryOwners<'_>,
    query: &str,
    limit: usize,
    visible: &BTreeSet<i64>,
    dates: Option<DateRange>,
    semantic: Option<Semantic<'_>>,
    halves: Option<&mut Halves<MemoryHit>>,
) -> (Vec<MemoryHit>, Vec<(i64, MemoryLevel)>) {
    search_memories_inner(
        conn,
        owners,
        query,
        limit,
        limit,
        |memory| visible.contains(&memory.id),
        dates,
        semantic,
        halves,
        Some(owners.reader),
    )
}

/// Keep the hidden lane deep enough for the final search, but only report
/// visible matches that would have fit the tool's own result limit. A memory is
/// visible when `seen`, the texts the prompt shows by memory id, holds its
/// current text.
#[allow(clippy::too_many_arguments)]
pub(super) fn search_memories_with_suppression(
    conn: &Connection,
    owners: MemoryOwners<'_>,
    query: &str,
    limit: usize,
    suppression_limit: usize,
    seen: &BTreeMap<i64, String>,
    dates: Option<DateRange>,
    semantic: Option<Semantic<'_>>,
    halves: Option<&mut Halves<MemoryHit>>,
) -> (Vec<MemoryHit>, Vec<(i64, MemoryLevel)>) {
    search_memories_inner(
        conn,
        owners,
        query,
        limit,
        suppression_limit,
        |memory| memory.shown_in(seen),
        dates,
        semantic,
        halves,
        Some(owners.reader),
    )
}

/// The lab's operator chose the frozen copy. It uses the same ranking as
/// an agent without changing which of the operator's rows the lab can read.
pub(super) fn search_frozen_memories(
    frozen: super::lab::FrozenMemoryRead<'_>,
    project: &str,
    query: &str,
    limit: usize,
    semantic: Option<Semantic<'_>>,
) -> Vec<MemoryHit> {
    search_memories_inner(
        frozen.connection(),
        MemoryOwners {
            project: Some(project),
            workspace: None,
            agent: None,
            reader: &Default::default(),
        },
        query,
        limit,
        limit,
        |_| false,
        None,
        semantic,
        None,
        None,
    )
    .0
}

#[allow(clippy::too_many_arguments)]
fn search_memories_inner(
    conn: &Connection,
    owners: MemoryOwners<'_>,
    query: &str,
    limit: usize,
    suppression_limit: usize,
    is_visible: impl Fn(&SearchMemory) -> bool,
    dates: Option<DateRange>,
    semantic: Option<Semantic<'_>>,
    halves: Option<&mut Halves<MemoryHit>>,
    reader: Option<&super::MemoryReader>,
) -> (Vec<MemoryHit>, Vec<(i64, MemoryLevel)>) {
    let mut memories = searchable_memories_inner(conn, owners, reader, None).unwrap_or_default();
    memories.retain(|memory| dates.is_none_or(|dates| dates.contains(memory.created_at)));
    if memories.is_empty() {
        return (Vec::new(), Vec::new());
    }
    let visible: BTreeSet<i64> = memories
        .iter()
        .filter(|memory| is_visible(memory))
        .map(|memory| memory.id)
        .collect();
    let trimmed = query.trim();
    // At most `visible.len()` rows can occupy slots meant for hidden hits.
    // Keep the original word ranks for scoring; only hidden candidates can
    // use the extra slots.
    let word_scores = |fts: &str| {
        let mut hidden = 0;
        memory_fts_ids(
            conn,
            owners,
            fts,
            dates,
            MEMORY_FTS_CANDIDATES + visible.len(),
            reader,
        )
        .into_iter()
        .enumerate()
        .filter_map(|(rank, id)| {
            let include = if visible.contains(&id) {
                rank < MEMORY_FTS_CANDIDATES
            } else {
                hidden += 1;
                hidden <= MEMORY_FTS_CANDIDATES
            };
            include.then_some((id, 1.0 / (rank as f64 + 1.0)))
        })
        .collect::<BTreeMap<_, _>>()
    };
    let mut fts = word_scores(&sanitize_fts_query(trimmed));
    if fts.keys().all(|id| visible.contains(id)) {
        let relaxed = word_scores(&relaxed_fts_query(trimmed));
        if fts.is_empty() {
            fts = relaxed;
        } else {
            fts.extend(relaxed.into_iter().filter(|(id, _)| !visible.contains(id)));
        }
    }
    let mut meaning: BTreeMap<i64, f64> = BTreeMap::new();
    if let Some(semantic) = semantic {
        meaning.extend(scores(
            conn,
            "SELECT e.embedding, e.memory_id FROM memory_embeddings e
               JOIN memories m ON m.id = e.memory_id
              WHERE m.id IN (SELECT value FROM json_each(?1)) AND e.model_id = ?2",
            params![
                serde_json::to_string(&memories.iter().map(|memory| memory.id).collect::<Vec<_>>())
                    .unwrap(),
                semantic.model_id
            ],
            semantic.vector,
            |row| row.get::<_, i64>(1),
            || true,
        ));
    }
    if let Some(halves) = halves {
        let half = |scores: &BTreeMap<i64, f64>, factor: f64, match_type: &'static str| {
            let hits = memories
                .iter()
                .filter(|memory| !visible.contains(&memory.id))
                .filter_map(|memory| {
                    let score = scores.get(&memory.id)? * factor;
                    (score > 0.0).then(|| MemoryHit {
                        id: memory.id,
                        level: memory.level,
                        category: memory.category.clone(),
                        content: memory.preview(),
                        hint_content: memory.content.clone(),
                        score,
                        match_type,
                    })
                })
                .collect();
            rank_half(hits, |hit| hit.score, |left, right| left.id.cmp(&right.id))
        };
        // Words alone carry the single-source penalty; meaning alone does not,
        // as in the plugin's lanes.
        halves.words = half(&fts, SINGLE_SOURCE_PENALTY, "fts");
        halves.meaning = half(&meaning, 1.0, "semantic");
    }
    let mut ranked: Vec<_> = memories
        .iter()
        .filter(|memory| suppression_limit > 0 || !visible.contains(&memory.id))
        .filter_map(|memory| {
            let (score, match_type) = hybrid(
                meaning.get(&memory.id).copied(),
                fts.get(&memory.id).copied(),
            )?;
            Some((memory, score, match_type))
        })
        .collect();
    ranked.sort_by(|(left, left_score, _), (right, right_score, _)| {
        right_score
            .partial_cmp(left_score)
            .unwrap_or(Ordering::Equal)
            .then(left.id.cmp(&right.id))
    });
    // The note describes the ranks visibility hid, not every positive score.
    let suppressed = ranked
        .iter()
        .take(suppression_limit)
        .filter(|(memory, _, _)| visible.contains(&memory.id))
        .map(|(memory, _, _)| (memory.id, memory.level))
        .collect();
    // Visible candidates never take a slot from the hidden lane.
    let hits = ranked
        .into_iter()
        .filter(|(memory, _, _)| !visible.contains(&memory.id))
        .take(limit)
        .map(|(memory, score, match_type)| MemoryHit {
            id: memory.id,
            level: memory.level,
            category: memory.category.clone(),
            content: memory.preview(),
            hint_content: memory.content.clone(),
            score,
            match_type,
        })
        .collect();
    (hits, suppressed)
}

#[derive(Clone, Debug, PartialEq)]
pub struct NoteHit {
    pub id: i64,
    pub status: String,
    pub created_at: i64,
    pub anchor_ordinal: Option<i64>,
    pub session_id: Option<String>,
    pub content: String,
    pub score: f64,
}

#[derive(Clone, Debug)]
struct Note {
    id: i64,
    status: String,
    created_at: i64,
    anchor_ordinal: Option<i64>,
    session_id: Option<String>,
    text: String,
}

fn searchable_notes(
    conn: &Connection,
    harness: &str,
    session: &str,
    project: Option<&str>,
) -> rusqlite::Result<Vec<Note>> {
    let mut statement = conn.prepare_cached(
        "SELECT id, status, created_at, anchor_ordinal, session_id, content, ready_reason FROM notes
          WHERE status IN ('active', 'pending', 'ready')
            AND ((type = 'session' AND session_id = ?1 AND harness = ?2)
              OR (type = 'smart' AND project_path = ?3))
          ORDER BY id",
    )?;
    let rows = statement.query_map(params![session, harness, project], |row| {
        let content: String = row.get(5)?;
        let reason: Option<String> = row.get(6)?;
        let text = match reason
            .as_deref()
            .map(str::trim)
            .filter(|reason| !reason.is_empty())
        {
            Some(reason) => format!("{content}\nReason: {reason}"),
            None => content,
        };
        Ok(Note {
            id: row.get(0)?,
            status: row.get(1)?,
            created_at: row.get(2)?,
            anchor_ordinal: row.get(3)?,
            session_id: row.get(4)?,
            text,
        })
    })?;
    rows.collect()
}

/// Lowercase words of letters, digits and `/._:-`, at least two characters
/// with a letter or digit, in first-seen order.
fn keyword_tokens(text: &str) -> Vec<String> {
    static WORD: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let word = WORD.get_or_init(|| regex::Regex::new(r"[a-z0-9/._:-]+").expect("valid regex"));
    let lowered = text.to_lowercase();
    let mut seen = BTreeSet::new();
    word.find_iter(&lowered)
        .map(|found| found.as_str())
        .filter(|token| token.len() > 1 && token.bytes().any(|byte| byte.is_ascii_alphanumeric()))
        .filter(|token| seen.insert(token.to_string()))
        .map(str::to_owned)
        .collect()
}

/// Notes that hold `needle` or its words, best first.
fn rank_notes<'a>(notes: &'a [Note], needle: &str) -> Vec<(&'a Note, f64)> {
    let needle = needle.trim().to_lowercase();
    if needle.is_empty() {
        return Vec::new();
    }
    let needle_tokens = keyword_tokens(&needle);
    let mut ranked = Vec::new();
    for note in notes {
        let text = note.text.to_lowercase();
        let note_tokens: BTreeSet<String> = keyword_tokens(&text).into_iter().collect();
        let exact = text.contains(&needle);
        let matched = needle_tokens
            .iter()
            .filter(|token| note_tokens.contains(*token))
            .count();
        if !exact && matched == 0 {
            continue;
        }
        let coverage = if needle_tokens.is_empty() {
            0.0
        } else {
            matched as f64 / needle_tokens.len() as f64
        };
        let density = if note_tokens.is_empty() {
            0.0
        } else {
            matched as f64 / note_tokens.len() as f64
        };
        let exact_phrase = exact && (needle_tokens.len() > 1 || text.trim() == needle);
        let all_tokens = needle_tokens.len() > 1 && matched == needle_tokens.len();
        let score = if exact_phrase { 2.0 } else { 0.0 }
            + coverage * density
            + if all_tokens { 0.5 * density } else { 0.0 };
        ranked.push((note, score));
    }
    ranked.sort_by(|(left, left_score), (right, right_score)| {
        right_score
            .partial_cmp(left_score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(right.created_at.cmp(&left.created_at))
            .then(left.id.cmp(&right.id))
    });
    ranked
}

fn note_score(score: f64) -> f64 {
    (score / MAX_NOTE_KEYWORD_SCORE).clamp(0.0, 1.0) * SINGLE_SOURCE_PENALTY
}

/// This session's notes and the project's smart notes that match the query
/// or one of its probes.
pub fn search_notes(
    conn: &Connection,
    harness: &str,
    session: &str,
    project: Option<&str>,
    wanted: &Query,
) -> Vec<NoteHit> {
    let Query {
        text: query,
        limit,
        probes,
        dates,
        ..
    } = *wanted;
    let notes: Vec<Note> = searchable_notes(conn, harness, session, project)
        .unwrap_or_default()
        .into_iter()
        .filter(|note| dates.is_none_or(|dates| dates.contains(note.created_at)))
        .collect();
    if notes.is_empty() || limit == 0 {
        return Vec::new();
    }
    let mut lists = Vec::new();
    let base = rank_notes(&notes, query);
    if !base.is_empty() {
        lists.push((base, 1.0));
    }
    for probe in probes {
        let rows = rank_notes(&notes, probe);
        if rows.is_empty() {
            continue;
        }
        let weight = 1.0 / (1.0 + RRF_IDF_FALLOFF * rows.len() as f64 / notes.len() as f64);
        lists.push((rows, weight));
    }
    let mut fused: Vec<(&Note, f64)> = Vec::new();
    for (rows, weight) in &lists {
        for (note, score) in rows {
            let relevance = score * weight;
            match fused
                .iter_mut()
                .find(|(existing, _)| existing.id == note.id)
            {
                Some((_, best)) if relevance > *best => *best = relevance,
                Some(_) => {}
                None => fused.push((note, relevance)),
            }
        }
    }
    fused.sort_by(|(left, left_score), (right, right_score)| {
        right_score
            .partial_cmp(left_score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(right.created_at.cmp(&left.created_at))
            .then(left.id.cmp(&right.id))
    });
    fused
        .into_iter()
        .take(limit)
        .map(|(note, score)| NoteHit {
            id: note.id,
            status: note.status.clone(),
            created_at: note.created_at,
            anchor_ordinal: note.anchor_ordinal,
            session_id: note.session_id.clone(),
            content: preview(&note.text),
            score: note_score(score),
        })
        .collect()
}

#[derive(Clone, Debug, PartialEq)]
pub struct CommitHit {
    pub sha: String,
    pub short_sha: String,
    pub committed_at: i64,
    pub content: String,
    pub score: f64,
    pub match_type: &'static str,
}

/// Commits ranked by full-text match (or, when none matches, by the query as
/// a literal substring) and by meaning.
pub fn search_commits(
    conn: &Connection,
    project: &str,
    query: &str,
    limit: usize,
    dates: Option<DateRange>,
    semantic: Option<Semantic<'_>>,
    halves: Option<&mut Halves<CommitHit>>,
) -> Vec<CommitHit> {
    ranked_commits(
        conn, project, query, limit, limit, dates, semantic, halves, None,
    )
}

/// A commit's sha, its score and which halves matched it.
type RankedCommit<'a> = (&'a str, f64, &'static str);

/// Best score first, then the newest by `times`; then cut to `keep`. The sort
/// is stable, so commits that tie on both stay in the order given.
fn best_commits<'a>(
    mut ranked: Vec<RankedCommit<'a>>,
    times: &BTreeMap<String, i64>,
    keep: usize,
) -> Vec<RankedCommit<'a>> {
    ranked.sort_by(|left, right| {
        right
            .1
            .partial_cmp(&left.1)
            .unwrap_or(Ordering::Equal)
            .then_with(|| times[right.0].cmp(&times[left.0]))
    });
    ranked.truncate(keep);
    ranked
}

/// The best `keep` commits. `limit` sets how many full-text matches are
/// ranked; it can differ from `keep` in a history search (`search/lab.rs`),
/// which orders what it keeps by date afterwards.
#[allow(clippy::too_many_arguments)]
pub(super) fn ranked_commits(
    conn: &Connection,
    project: &str,
    query: &str,
    limit: usize,
    keep: usize,
    dates: Option<DateRange>,
    semantic: Option<Semantic<'_>>,
    halves: Option<&mut Halves<CommitHit>>,
    mut timing: Option<&mut HistorySearchTiming>,
) -> Vec<CommitHit> {
    let trimmed = query.trim();
    if trimmed.is_empty() || limit == 0 {
        return Vec::new();
    }
    let fetch = (limit * 3).max(30) as i64;
    let (from, to) = dates.map_or((i64::MIN, i64::MAX), |dates| (dates.from, dates.to));
    type Row = (String, String, String, i64);
    let words_started = timing.as_ref().map(|_| Instant::now());
    let read = |sql: &str, needle: &str| -> Vec<Row> {
        let run = || -> rusqlite::Result<Vec<Row>> {
            let mut statement = conn.prepare_cached(sql)?;
            let rows = statement.query_map(params![project, from, to, needle, fetch], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })?;
            rows.collect()
        };
        run().unwrap_or_default()
    };
    let fts = sanitize_fts_query(trimmed);
    let mut rows = if fts.is_empty() {
        Vec::new()
    } else {
        read(
            "SELECT c.sha, c.short_sha, c.message, c.committed_at FROM git_commits_fts
              INNER JOIN git_commits c
                 ON c.project_path = git_commits_fts.project_path AND c.sha = git_commits_fts.sha
              WHERE c.project_path = ?1 AND c.committed_at BETWEEN ?2 AND ?3 AND git_commits_fts MATCH ?4
              ORDER BY bm25(git_commits_fts) LIMIT ?5",
            &fts,
        )
    };
    if rows.is_empty() {
        let escaped: String = trimmed
            .chars()
            .flat_map(|ch| match ch {
                '\\' | '%' | '_' => vec!['\\', ch],
                _ => vec![ch],
            })
            .collect();
        rows = read(
            "SELECT sha, short_sha, message, committed_at FROM git_commits
              WHERE project_path = ?1 AND committed_at BETWEEN ?2 AND ?3
                AND lower(message) LIKE '%' || lower(?4) || '%' ESCAPE '\\'
              ORDER BY committed_at DESC LIMIT ?5",
            &escaped,
        );
    }
    let fts_scores: BTreeMap<String, f64> = rows
        .iter()
        .enumerate()
        .map(|(rank, row)| (row.0.clone(), 1.0 / (rank as f64 + 1.0)))
        .collect();
    // When each candidate was committed, and its texts once they are known. A
    // commit found by meaning alone is ranked without them: only a few of the
    // commits whose vectors score above 0 are shown.
    let mut times: BTreeMap<String, i64> = BTreeMap::new();
    let mut texts: BTreeMap<String, (String, String)> = BTreeMap::new();
    for (sha, short_sha, message, committed_at) in rows {
        times.insert(sha.clone(), committed_at);
        texts.insert(sha, (short_sha, message));
    }
    let mut meaning: BTreeMap<String, f64> = BTreeMap::new();
    if let (Some(timing), Some(started)) = (timing.as_deref_mut(), words_started) {
        timing.fts += started.elapsed();
        if timing.check().is_err() {
            return Vec::new();
        }
    }
    let meaning_started = timing.as_ref().map(|_| Instant::now());
    if let Some(semantic) = semantic {
        // The dates choose the commits before any vector is read. The
        // `CROSS JOIN` fixes that order, which SQLite would otherwise pick
        // from the store's statistics.
        let scored = scores(
            conn,
            "SELECT e.embedding, c.sha, c.committed_at FROM git_commits c
               CROSS JOIN git_commit_embeddings e ON e.project_path = c.project_path AND e.sha = c.sha
              WHERE c.project_path = ?1 AND c.committed_at BETWEEN ?3 AND ?4 AND e.model_id = ?2",
            params![project, semantic.model_id, from, to],
            semantic.vector,
            |row| Ok((row.get::<_, String>(1)?, row.get::<_, i64>(2)?)),
            || timing.as_ref().is_none_or(|timing| timing.check().is_ok()),
        );
        for ((sha, committed_at), similarity) in scored {
            if similarity > 0.0 {
                times.insert(sha.clone(), committed_at);
                meaning.insert(sha, similarity);
            }
        }
    }
    let half = |scores: &BTreeMap<String, f64>, factor: f64, match_type: &'static str| {
        let ranked = times
            .keys()
            .filter_map(|sha| {
                let score = scores.get(sha)? * factor;
                (score > 0.0).then_some((sha.as_str(), score, match_type))
            })
            .collect();
        best_commits(ranked, &times, HALF_LIMIT)
    };
    let (words_half, meaning_half) = if halves.is_some() {
        (
            half(&fts_scores, SINGLE_SOURCE_PENALTY, "fts"),
            half(&meaning, 1.0, "semantic"),
        )
    } else {
        Default::default()
    };
    let hits = best_commits(
        times
            .keys()
            .filter_map(|sha| {
                let (score, match_type) =
                    hybrid(meaning.get(sha).copied(), fts_scores.get(sha).copied())?;
                Some((sha.as_str(), score, match_type))
            })
            .collect(),
        &times,
        keep,
    );
    let untold: BTreeSet<&str> = [&words_half, &meaning_half, &hits]
        .into_iter()
        .flatten()
        .map(|(sha, ..)| *sha)
        .filter(|sha| !texts.contains_key(*sha))
        .collect();
    if !untold.is_empty() {
        let read = || -> rusqlite::Result<Vec<(String, (String, String))>> {
            let mut statement = conn.prepare_cached(
                "SELECT c.sha, c.short_sha, c.message FROM json_each(?2) AS wanted
                   CROSS JOIN git_commits c ON c.project_path = ?1 AND c.sha = wanted.value",
            )?;
            let wanted = serde_json::to_string(&untold).expect("shas serialize");
            let rows = statement.query_map(params![project, wanted], |row| {
                Ok((row.get(0)?, (row.get(1)?, row.get(2)?)))
            })?;
            rows.collect()
        };
        texts.extend(read().unwrap_or_default());
    }
    if semantic.is_some() {
        if let (Some(timing), Some(started)) = (timing, meaning_started) {
            timing.vector += started.elapsed();
            if timing.check().is_err() {
                return Vec::new();
            }
        }
    }
    let told = |ranked: Vec<RankedCommit<'_>>| -> Vec<CommitHit> {
        ranked
            .into_iter()
            .filter_map(|(sha, score, match_type)| {
                let (short_sha, message) = texts.get(sha)?;
                Some(CommitHit {
                    sha: sha.to_owned(),
                    short_sha: short_sha.clone(),
                    committed_at: times[sha],
                    content: preview(message),
                    score,
                    match_type,
                })
            })
            .collect()
    };
    if let Some(halves) = halves {
        halves.words = told(words_half);
        halves.meaning = told(meaning_half);
    }
    told(hits)
}

#[derive(Clone, Debug, PartialEq)]
pub struct PrimerHit {
    pub id: i64,
    pub support: i64,
    pub content: String,
    pub score: f64,
    pub match_type: &'static str,
}

/// Active primers ranked by full-text match over question and answer, and by
/// the meaning of their question. Unlike the other lanes, a primer found by
/// one half alone keeps that half's score undiscounted, as in the plugin.
pub fn search_primers(
    conn: &Connection,
    project: &str,
    query: &str,
    limit: usize,
    dates: Option<DateRange>,
    semantic: Option<Semantic<'_>>,
    mut halves: Option<&mut Halves<PrimerHit>>,
) -> Vec<PrimerHit> {
    if limit == 0 {
        return Vec::new();
    }
    let (from, to) = dates.map_or((i64::MIN, i64::MAX), |dates| (dates.from, dates.to));
    type Row = (i64, String, String, i64, Option<Vec<u8>>, Option<String>);
    let read_primers = || -> rusqlite::Result<Vec<Row>> {
        let mut statement = conn.prepare_cached(
            "SELECT id, question, answer, total_support, question_embedding, question_embedding_model_id
               FROM primers WHERE project_path = ?1 AND status = 'active'
                AND created_at BETWEEN ?2 AND ?3",
        )?;
        let rows = statement.query_map(params![project, from, to], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
            ))
        })?;
        rows.collect()
    };
    let primers = read_primers().unwrap_or_default();
    if primers.is_empty() {
        return Vec::new();
    }
    let fts = sanitize_fts_query(query);
    let mut fts_scores: BTreeMap<i64, f64> = BTreeMap::new();
    // The words half lists more candidates than the combined score uses, as
    // the plugin's lane does.
    let mut words_ranked: Vec<i64> = Vec::new();
    if !fts.is_empty() {
        let fetch = if halves.is_some() {
            (limit * 3).max(225)
        } else {
            limit * 3
        };
        let read = || -> rusqlite::Result<Vec<i64>> {
            let mut statement = conn.prepare_cached(
                "SELECT p.id FROM primers_fts
                   JOIN primers p ON p.id = primers_fts.rowid
                  WHERE primers_fts MATCH ?1 AND p.project_path = ?2 AND p.status = 'active'
                    AND p.created_at BETWEEN ?3 AND ?4
                  ORDER BY bm25(primers_fts) ASC LIMIT ?5",
            )?;
            let rows = statement
                .query_map(params![fts, project, from, to, fetch as i64], |row| {
                    row.get(0)
                })?;
            rows.collect()
        };
        words_ranked = read().unwrap_or_default();
        let baseline = &words_ranked[..words_ranked.len().min(limit * 3)];
        for (rank, id) in baseline.iter().enumerate() {
            fts_scores.insert(*id, linear_decay(rank, baseline.len()));
        }
    }
    let text_of = |question: &str, answer: &str| {
        let answer = answer.trim();
        if answer.is_empty() {
            format!("Q: {question}")
        } else {
            format!("Q: {question}\nA: {answer}")
        }
    };
    if let Some(halves) = halves.as_deref_mut() {
        let by_id: BTreeMap<i64, &Row> = primers.iter().map(|row| (row.0, row)).collect();
        halves.words = words_ranked
            .iter()
            .enumerate()
            .filter_map(|(rank, id)| {
                let (id, question, answer, support, ..) = by_id.get(id)?;
                Some(PrimerHit {
                    id: *id,
                    support: *support,
                    content: preview(&text_of(question, answer)),
                    score: linear_decay(rank, words_ranked.len()),
                    match_type: "fts",
                })
            })
            .take(HALF_LIMIT)
            .collect();
    }
    let mut meaning_half: Vec<PrimerHit> = Vec::new();
    let mut hits: Vec<PrimerHit> = primers
        .into_iter()
        .filter_map(|(id, question, answer, support, blob, model_id)| {
            let meaning = match (semantic, blob, model_id) {
                (Some(semantic), Some(blob), Some(model_id)) if model_id == semantic.model_id => {
                    embedding::decode(&blob).map_or(0.0, |vector| {
                        embedding::similarity(semantic.vector, &vector)
                    })
                }
                _ => 0.0,
            };
            let words = fts_scores.get(&id).copied().unwrap_or(0.0);
            if halves.is_some() && meaning > 0.0 {
                meaning_half.push(PrimerHit {
                    id,
                    support,
                    content: preview(&text_of(&question, &answer)),
                    score: meaning,
                    match_type: "semantic",
                });
            }
            if meaning <= 0.0 && words <= 0.0 {
                return None;
            }
            let (score, match_type) = if meaning > 0.0 && words > 0.0 {
                (meaning * SEMANTIC_WEIGHT + words * FTS_WEIGHT, "hybrid")
            } else if meaning > 0.0 {
                (meaning, "semantic")
            } else {
                (words, "fts")
            };
            Some(PrimerHit {
                id,
                support,
                content: preview(&text_of(&question, &answer)),
                score,
                match_type,
            })
        })
        .collect();
    if let Some(halves) = halves {
        halves.meaning = rank_half(
            meaning_half,
            |hit| hit.score,
            |left, right| {
                right
                    .support
                    .cmp(&left.support)
                    .then(left.id.cmp(&right.id))
            },
        );
    }
    hits.sort_by(|left, right| {
        right
            .score
            .partial_cmp(&left.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(right.support.cmp(&left.support))
            .then(left.id.cmp(&right.id))
    });
    hits.truncate(limit);
    hits
}

/// A summary whose text matched the query by meaning: the history lane's
/// semantic half. Each summary's chunks are stored as separate vectors; the
/// best-matching chunk speaks for its summary.
#[derive(Clone, Debug, PartialEq)]
pub struct ChunkHit {
    pub compartment_id: i64,
    pub title: String,
    pub start: i64,
    pub end: i64,
    /// Ordinal bounds of the window whose vector matched, within the summary.
    pub window: (i64, i64),
    /// The matched vector came from raw messages, not the summary's own text.
    pub(super) message_window: bool,
    pub score: f64,
    pub match_type: &'static str,
    /// The best message hit in the covered range. Without one, the passage of
    /// the summary that answers the query best, which only an explicit search
    /// adds (`summary_words::add_passages`). A summary without runner messages
    /// to recover carries its whole text.
    pub snippet: Option<String>,
}

impl ChunkHit {
    pub(super) fn detached(&self) -> bool {
        // See `move_renumber::detached_summary` for the stored encoding.
        (self.start, self.end) == (0, 0)
    }
}

pub(super) type ChunkTie<'a> = &'a dyn Fn(&ChunkHit, &ChunkHit) -> Ordering;

struct ChunkSession<'a> {
    id: &'a str,
    harness: Option<&'a str>,
    visible_summaries: &'a [i64],
    /// Where the session's message times are; `None` when it has none.
    stored: Option<&'a StorageId>,
    stored_harness: Option<&'a str>,
    check_harness: bool,
    tie: Option<ChunkTie<'a>>,
}

/// The session's summaries ranked by how close their best chunk is to the
/// query, up to `cutoff` (later messages are in the model's view). A date
/// range keeps summaries whose messages overlap it, by the times stored
/// under `stored`.
#[allow(clippy::too_many_arguments)]
pub fn search_chunks(
    conn: &Connection,
    session: &str,
    stored: Option<&StorageId>,
    project: &str,
    limit: usize,
    cutoff: i64,
    dates: Option<DateRange>,
    semantic: Semantic<'_>,
) -> Vec<ChunkHit> {
    search_chunks_scoped(
        conn,
        ChunkSession {
            id: session,
            harness: None,
            visible_summaries: &[],
            stored,
            stored_harness: None,
            check_harness: false,
            tie: None,
        },
        project,
        limit,
        cutoff,
        dates,
        semantic,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn search_chunks_in_chat(
    conn: &Connection,
    scope: &super::Scope<'_>,
    stored: Option<&crate::storage_name::StorageName>,
    project: &str,
    limit: usize,
    dates: Option<DateRange>,
    semantic: Semantic<'_>,
    report_visible: bool,
) -> super::summary_words::SummaryRanks {
    search_chunks_ranked(
        conn,
        ChunkSession {
            id: scope.session,
            harness: Some(scope.harness),
            visible_summaries: &scope.visible_summaries,
            stored: stored.map(crate::storage_name::StorageName::id),
            stored_harness: stored.map(crate::storage_name::StorageName::harness),
            check_harness: false,
            tie: None,
        },
        project,
        limit,
        scope.cutoff,
        dates,
        semantic,
        report_visible && !scope.visible_summaries.is_empty(),
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn search_chunks_in_project(
    conn: &Connection,
    session: &str,
    stored: Option<&StorageId>,
    project: &str,
    limit: usize,
    dates: Option<DateRange>,
    semantic: Semantic<'_>,
    tie: Option<ChunkTie<'_>>,
) -> Vec<ChunkHit> {
    search_chunks_scoped(
        conn,
        ChunkSession {
            id: session,
            harness: None,
            visible_summaries: &[],
            stored,
            stored_harness: None,
            check_harness: true,
            tie,
        },
        project,
        limit,
        i64::MAX,
        dates,
        semantic,
    )
}

/// A stored vector as SQLite returns it. Tests count how many are read and
/// how many are held at once.
#[cfg(not(test))]
type VectorBlob = Vec<u8>;
#[cfg(test)]
use chunk_tests::CountedBlob as VectorBlob;

#[cfg(test)]
thread_local! {
    /// The timing check compares the new scorer with the old scorer, not
    /// just the two schema versions both running the new scorer.
    pub(super) static BASELINE_CHUNK_SCORER: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

// Every window uses the same query. Score its stored bytes directly so an
// extra summary window costs neither a decoded vector allocation nor another
// pass over the query to compute its norm.
fn chunk_similarity(query: &[f32], query_norm: f64, blob: &[u8]) -> f64 {
    let (values, remainder) = blob.as_chunks::<4>();
    if values.len() != query.len() || !remainder.is_empty() || query_norm == 0.0 {
        return 0.0;
    }
    let (mut dot, mut norm) = (0.0, 0.0);
    for (&x, &bytes) in query.iter().zip(values) {
        let y = f64::from(f32::from_le_bytes(bytes));
        dot += f64::from(x) * y;
        norm += y * y;
    }
    let score = dot / (query_norm * norm.sqrt());
    if score.is_finite() {
        score.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

fn search_chunks_scoped(
    conn: &Connection,
    session: ChunkSession<'_>,
    project: &str,
    limit: usize,
    cutoff: i64,
    dates: Option<DateRange>,
    semantic: Semantic<'_>,
) -> Vec<ChunkHit> {
    search_chunks_ranked(
        conn, session, project, limit, cutoff, dates, semantic, false,
    )
    .hits
}

#[allow(clippy::too_many_arguments)]
fn search_chunks_ranked(
    conn: &Connection,
    session: ChunkSession<'_>,
    project: &str,
    limit: usize,
    cutoff: i64,
    dates: Option<DateRange>,
    semantic: Semantic<'_>,
    report_visible: bool,
) -> super::summary_words::SummaryRanks {
    use super::summary_words::SummaryRanks;
    if limit == 0 {
        return SummaryRanks::default();
    }
    let mut norm = 0.0;
    for &value in semantic.vector {
        let value = f64::from(value);
        norm += value * value;
    }
    let query_norm = f64::sqrt(norm);
    #[cfg(test)]
    let baseline_scorer = BASELINE_CHUNK_SCORER.get();
    let score_blob = |blob: &[u8]| {
        #[cfg(test)]
        if baseline_scorer {
            return embedding::decode(blob)
                .map_or(0.0, |row| embedding::similarity(semantic.vector, &row));
        }
        chunk_similarity(semantic.vector, query_norm, blob)
    };
    type Row = (
        i64,
        String,
        i64,
        i64,
        VectorBlob,
        (i64, i64),
        Option<String>,
        bool,
        bool,
    );
    let read = || -> rusqlite::Result<_> {
        // A time from a row the indexer has marked out of date can belong to
        // another message, so a dated search ends before the first such row.
        let through = match session.stored.filter(|_| dates.is_some()) {
            Some(stored) => crate::storage_name::rows_through_id(conn, stored)?,
            None => i64::MAX,
        };
        // The unary `+` keeps SQLite on the index by session. Without it, it
        // takes the one by project and model and walks the vectors of every
        // chat of the project, once for each chat a project-wide search reads.
        //
        // SQLite reads a row's vector when it returns the row, so the cutoff
        // and the dates are conditions of the query: a chunk they leave out
        // costs no vector. Nothing stored after `vector` is selected, since
        // SQLite would walk all of the vector's pages to reach it.
        static SQL: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
            let overlap = super::summary_words::date_overlap("?9");
            let summary_window = crate::chunk_embedding::SUMMARY_WINDOW;
            format!(
            "SELECT e.compartment_id, c.title, c.start_message, c.end_message,
                    e.vector, e.start_ordinal, e.end_ordinal,
                    CASE WHEN c.start_message=0 AND c.end_message=0
                               AND COALESCE(c.start_message_id,'')='' AND COALESCE(c.end_message_id,'')=''
                          THEN COALESCE(NULLIF(trim(c.p1),''),c.content) END,
                     e.window_index = {summary_window} AND ?12
                         AND c.sequence IN (SELECT value FROM json_each(?11)),
                     e.window_index <> {summary_window}
               FROM compartment_chunk_embeddings e
               JOIN compartments c ON c.id = e.compartment_id
               WHERE e.session_id = ?1 AND +e.project_path = ?2 AND e.model_id = ?3
                 AND (?10 IS NULL OR (e.harness = ?10 AND c.harness = ?10 AND c.session_id = ?1))
                  AND (e.window_index <> {summary_window} OR ?11 IS NULL OR ?12
                      OR c.sequence NOT IN (SELECT value FROM json_each(?11)))
                 AND (?4 = 0 OR (e.session_id = c.session_id AND e.harness = c.harness AND EXISTS (
                       SELECT 1 FROM session_projects p WHERE p.session_id = c.session_id
                         AND p.harness = c.harness AND p.project_path = ?2)))
                 AND c.end_message <= ?6
                  AND {overlap}
              ORDER BY e.id ASC",
            )
        });
        let mut statement = conn.prepare_cached(&SQL)?;
        let rows = statement.query_map(
            params![
                session.id,
                project,
                semantic.chunk_model_id,
                session.check_harness,
                session.stored,
                cutoff.min(through),
                dates.map(|dates| dates.from),
                dates.map(|dates| dates.to),
                session.stored_harness,
                session.harness,
                (!session.visible_summaries.is_empty())
                    .then(|| serde_json::to_string(session.visible_summaries)
                        .expect("summary sequences serialize")),
                report_visible,
            ],
            |row| -> rusqlite::Result<Row> {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    (row.get(5)?, row.get(6)?),
                    row.get(7)?,
                    row.get(8)?,
                    row.get(9)?,
                ))
            },
        )?;
        // A session's vector blobs can total hundreds of megabytes. Score each
        // row as SQLite reads it and keep only the best hit for each summary.
        let mut best: BTreeMap<i64, ChunkHit> = BTreeMap::new();
        let mut visible: BTreeMap<i64, ChunkHit> = BTreeMap::new();
        for row in rows {
            let (id, title, start, end, blob, window, snippet, shown, message_window) = row?;
            let score = score_blob(blob.as_ref());
            if score <= 0.0 {
                continue;
            }
            let target = if shown { &mut visible } else { &mut best };
            if target
                .get(&id)
                .is_none_or(|existing| score > existing.score)
            {
                target.insert(
                    id,
                    ChunkHit {
                        compartment_id: id,
                        title,
                        start,
                        end,
                        window,
                        message_window,
                        score,
                        match_type: "semantic",
                        snippet,
                    },
                );
            }
        }
        Ok((best, visible))
    };
    // A failed read gives no hits, even if earlier rows scored successfully.
    let (best, visible) = read().unwrap_or_default();
    let compare = |left: &ChunkHit, right: &ChunkHit| {
        right
            .score
            .partial_cmp(&left.score)
            .unwrap_or(Ordering::Equal)
            .then_with(|| session.tie.map_or(Ordering::Equal, |tie| tie(left, right)))
            .then(left.start.cmp(&right.start))
            .then(left.compartment_id.cmp(&right.compartment_id))
    };
    let mut hits: Vec<_> = best.into_values().collect();
    hits.sort_by(compare);
    hits.truncate(limit);
    let unfiltered = (!visible.is_empty()).then(|| {
        let mut all: BTreeMap<_, _> = hits
            .iter()
            .map(|hit| (hit.compartment_id, hit.clone()))
            .collect();
        for (&id, hit) in &visible {
            if all.get(&id).is_none_or(|hidden| hit.score > hidden.score) {
                all.insert(id, hit.clone());
            }
        }
        let mut all: Vec<_> = all.into_values().collect();
        all.sort_by(compare);
        all.truncate(limit);
        for hit in &mut all {
            hit.score *= SINGLE_SOURCE_PENALTY;
        }
        all
    });
    for hit in &mut hits {
        hit.score *= SINGLE_SOURCE_PENALTY;
    }
    SummaryRanks {
        hits,
        unfiltered,
        visible: visible.into_keys().collect(),
    }
}

/// Add one to each memory's retrieval count: a search the agent asked for
/// returned it.
pub fn count_retrievals(conn: &mut Connection, ids: &[i64]) -> rusqlite::Result<()> {
    if ids.is_empty() {
        return Ok(());
    }
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let now = now_ms();
    for id in ids {
        tx.execute(
            "UPDATE memories SET retrieval_count = retrieval_count + 1, last_retrieved_at = ?2, updated_at = ?2
              WHERE id = ?1",
            params![id, now],
        )?;
    }
    tx.commit()
}

#[cfg(test)]
#[path = "sources_chunk_tests.rs"]
mod chunk_tests;
#[cfg(test)]
#[path = "sources_reference_tests.rs"]
mod reference_tests;
