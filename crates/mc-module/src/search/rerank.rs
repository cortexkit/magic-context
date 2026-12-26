//! `ctx_search`'s rerank, as the plugin's `search-rerank.ts`. An explicit
//! search whose query reads as prose (a question or a descriptive phrase,
//! not an identifier or an error line) has a reranker score its best
//! candidates and returns them in that order:
//!
//! 1. Each source keeps its separate rankings ([`Lanes`]): memories, primers
//!    and commits by words and by meaning, messages, summaries and notes.
//! 2. The lanes are fused by equal-weight reciprocal rank into at most 20
//!    candidates; a message inside a summary that a lane found votes for that
//!    summary.
//! 3. Each candidate becomes a short document (where it is, a title, then its
//!    body, at most 1 KiB) and the reranker scores them against the query.
//! 4. Scored candidates are returned best score first, followed by any
//!    unscored candidates in fused order, cut to the search's limit.
//!
//! Any failure keeps the ordinary ranking. The reranker is a Synapse module
//! by default (`models.list` pins the lane marked for reranking, `rerank.score`
//! scores), a hosted endpoint when the user configures one, or off. The
//! Synapse module is the local `synapse` unless the user's `rerank.module`
//! names another, such as one that Callosum re-exports from another paired
//! computer as `fed:<fingerprint>:synapse`. ck-mc calls only the module the
//! settings name: it never picks a remote one itself, and never falls back
//! from one module to another.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::future::Future;
use std::sync::Mutex;
use std::time::Duration;

use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use tokio::time::Instant;

use super::Hit;
use crate::storage_name::StorageId;
use crate::synapse_catalog::{self as catalog_diagnostics, Cause as DiagnosticCause};
use crate::vault::{Keyed, Sent};

/// The Synapse module a search reranks with when `rerank.module` names none.
pub const SYNAPSE_MODULE: &str = "synapse";
/// Order backend diagnostics consistently, independent of lane selection.
const DIAGNOSTIC_BACKENDS: [&str; 4] = ["metal", "cuda", "vulkan", "ane"];
/// How many hits of each lane are fused.
pub const LANE_LIMIT: usize = 25;
/// The most candidates one rerank scores.
pub const POOL: usize = 20;
/// How long Synapse may take to score a search, including any budget retry.
pub const SYNAPSE_DEADLINE: Duration = Duration::from_millis(1500);
pub(crate) const SYNAPSE_QUEUE: Duration = Duration::from_millis(100);
/// One candidate document's size, so twenty send at most 20 KiB.
const DOCUMENT_BYTES: usize = 1024;
const RRF_K: f64 = 60.0;

/// Which reranker an explicit search uses (`rerank.*`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Reranker {
    Off,
    /// A Synapse module over subc, by its module id: [`SYNAPSE_MODULE`]
    /// unless the user's `rerank.module` names another.
    Synapse(String),
    /// A hosted `/rerank` endpoint; user configuration only.
    Remote(Remote),
}

impl Default for Reranker {
    fn default() -> Self {
        Self::local_synapse()
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct Remote {
    /// The API base; a `tei+` prefix selects the Hugging Face TEI shape.
    pub endpoint: Option<String>,
    pub model: Option<String>,
    /// The user's text, or a vault credential the user's file names as
    /// `{vault:<credential id>}`.
    pub api_key: Option<crate::vault::ApiKey>,
    /// Clamped to 50..=15000 ms; default 1500.
    pub timeout_ms: u64,
    /// The most candidates sent, 1..=20; default 20.
    pub top_n: usize,
    pub(crate) spend: crate::spend::Context,
}

impl std::fmt::Debug for Remote {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Remote")
            .field("endpoint", &self.endpoint)
            .field("model", &self.model)
            .finish_non_exhaustive()
    }
}

pub(crate) fn remote_selected(rerank: &Value) -> bool {
    rerank["provider"].as_str() == Some("remote")
}

impl Reranker {
    /// The local Synapse module, the default reranker.
    pub fn local_synapse() -> Self {
        Self::Synapse(SYNAPSE_MODULE.to_owned())
    }

    /// The reranker from the configuration tiers. Only the user picks a
    /// reranker or where text is sent, the Synapse module included; a
    /// project may only switch it off.
    /// A `{vault:}` key here is never read (no vault); the configuration
    /// loader resolves settings with [`Reranker::from_tiers_in`].
    pub fn from_tiers(user: &Value, project: &Value) -> Self {
        Self::from_tiers_in(user, project, &crate::vault::Vault::none())
    }

    /// [`Reranker::from_tiers`], reading a `{vault:}` key from `vault`.
    pub(crate) fn from_tiers_in(
        user: &Value,
        project: &Value,
        vault: &crate::vault::Vault,
    ) -> Self {
        Self::from_layers_in(user, &[project], vault)
    }

    pub(crate) fn from_layers_in(
        user: &Value,
        overlays: &[&Value],
        vault: &crate::vault::Vault,
    ) -> Self {
        if overlays
            .iter()
            .any(|layer| layer.pointer("/rerank/provider").and_then(Value::as_str) == Some("off"))
        {
            return Self::Off;
        }
        let rerank = &user["rerank"];
        match rerank["provider"].as_str() {
            Some("off") => Self::Off,
            _ if remote_selected(rerank) => Self::Remote(Remote {
                endpoint: text(rerank, "endpoint"),
                model: text(rerank, "model"),
                api_key: rerank["api_key"]
                    .as_str()
                    .filter(|key| !key.is_empty())
                    .map(|key| crate::config::user_secret(key, vault)),
                timeout_ms: rerank["timeout_ms"]
                    .as_f64()
                    .filter(|ms| ms.is_finite() && ms.fract() == 0.0)
                    .map_or(1500, |ms| ms.clamp(50.0, 15_000.0) as u64),
                top_n: crate::config::integer(&rerank["top_n"])
                    .filter(|n| (1..=20).contains(n))
                    .map_or(POOL, |n| n as usize),
                spend: Default::default(),
            }),
            _ => Self::Synapse(
                rerank["module"]
                    .as_str()
                    .and_then(module_id)
                    .unwrap_or(SYNAPSE_MODULE)
                    .to_owned(),
            ),
        }
    }

    /// The pool size this reranker scores.
    pub fn pool(&self) -> usize {
        match self {
            Self::Remote(remote) => remote.top_n,
            _ => POOL,
        }
    }
}

fn text(value: &Value, key: &str) -> Option<String> {
    value[key]
        .as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

/// `rerank.module` as a module id ck-mc may call, surrounding whitespace
/// aside: a plain subc module id such as `synapse`, or the id Callosum gives
/// a module it re-exports from another paired computer,
/// `fed:<fingerprint>:<module id>`, where the fingerprint is that
/// computer's 32 lowercase hex characters. Anything else is `None`.
pub fn module_id(value: &str) -> Option<&str> {
    let id = value.trim();
    let valid = match id.strip_prefix("fed:") {
        Some(federated) => federated
            .split_once(':')
            .is_some_and(|(fingerprint, module)| {
                fingerprint.len() == 32
                    && fingerprint
                        .bytes()
                        .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
                    && plain_module_id(module)
            }),
        None => plain_module_id(id),
    };
    valid.then_some(id)
}

/// A module id the daemon registers, without the `:` that separates a
/// federated id's parts and without whitespace.
fn plain_module_id(id: &str) -> bool {
    subc_protocol::manifest::validate_module_id(id).is_ok()
        && !id.contains(':')
        && !id.chars().any(char::is_whitespace)
}

/// The log line for a user file whose `<setting>.module` (`rerank.module`
/// or `embedding.module`) names no module ck-mc may call, so the default
/// applies; `None` when it is absent or usable.
/// A value with `{env:}` or `{file:}` in it is checked only once expanded,
/// by the setting's reader, and is not named here.
pub(crate) fn module_note(user: &Value, setting: &str) -> Option<String> {
    let value = user.get(setting)?.get("module")?;
    let usable = match value {
        Value::Null => true,
        Value::String(text) => {
            module_id(text).is_some() || text.contains("{env:") || text.contains("{file:")
        }
        _ => false,
    };
    (!usable).then(|| {
        format!(
            "{setting}.module must be a module id such as \"{SYNAPSE_MODULE}\" or fed:<fingerprint>:<module id> with a fingerprint of 32 lowercase hex characters, not {value}; the default of {SYNAPSE_MODULE} applies"
        )
    })
}

/// Same rule as the 0.49 plugin's `isProseQuery`, extended to yes/no
/// questions: questions, including yes/no questions, are reranked with
/// at least three plain words even when they cite a path or symbol. Descriptive
/// phrases need four words, at least three plain, and no path or code symbols.
/// Quoted strings and error lines keep their ordinary ranking.
pub fn is_prose_query(query: &str) -> bool {
    use std::sync::OnceLock;
    static PATTERNS: OnceLock<[regex::Regex; 6]> = OnceLock::new();
    let [special, error_start, error_line, plain_word, question, symbols] =
        PATTERNS.get_or_init(|| {
            [
                regex::Regex::new(r#"[\n;]|^["'`]|["'`]$"#),
                regex::Regex::new(
                    r"(?i)^(?:error\b|cannot\b|failed\b|panic\b|traceback\b|assertion\b|SQLITE_|TypeError\b|ReferenceError\b|SyntaxError\b)",
                ),
                regex::Regex::new(r"\b(?:[A-Z][A-Z_]+:|\w*(?:Error|Exception):)|\bat\s+\S+\s*\("),
                regex::Regex::new(r"^[a-zA-Z]+(?:['’-][a-zA-Z]+)*$"),
                regex::Regex::new(r"(?i)^(?:how|why|what|where|when|which|who|is|are|was|were|do|does|did|has|have|had|can|could|should|will|would)\b"),
                regex::Regex::new(r"[\\/]|::|="),
            ]
            .map(|pattern| pattern.expect("rerank patterns"))
        });
    let text = query.trim();
    if text.is_empty()
        || special.is_match(text)
        || error_start.is_match(text)
        || error_line.is_match(text)
    {
        return false;
    }
    let stripped = text.strip_suffix(['?', '!', '.']).unwrap_or(text);
    let words: Vec<&str> = stripped.split_whitespace().collect();
    if words.len() < 3 {
        return false;
    }
    let plain = words
        .iter()
        .filter(|word| plain_word.is_match(word))
        .count();
    if text.ends_with('?') || question.is_match(text) {
        return plain >= 3;
    }
    words.len() >= 4 && plain >= 3 && !symbols.is_match(text)
}

/// Each source's own ranking, best first, at most [`LANE_LIMIT`] each, in
/// the order the plugin fuses them.
#[derive(Debug, Default)]
pub struct Lanes {
    pub memory_fts: Vec<Hit>,
    pub memory_vector: Vec<Hit>,
    pub primer_fts: Vec<Hit>,
    pub primer_vector: Vec<Hit>,
    pub message_fts: Vec<Hit>,
    pub chunk_vector: Vec<Hit>,
    pub chunk_fts: Vec<Hit>,
    pub git_fts: Vec<Hit>,
    pub git_vector: Vec<Hit>,
    pub notes: Vec<Hit>,
}

/// A hit's identity across lanes.
pub fn key(hit: &Hit) -> String {
    match hit {
        Hit::Memory(hit) => format!("memory:{}", hit.id),
        Hit::Primer(hit) => format!("primer:{}", hit.id),
        Hit::Message(hit) => format!("message:{}", hit.message_id),
        Hit::Chunk(hit) => format!("compartment:{}", hit.compartment_id),
        Hit::Commit(hit) => format!("git_commit:{}", hit.sha),
        Hit::Note(hit) => format!("note:{}", hit.id),
    }
}

/// `fuseSearchLanes`: equal-weight reciprocal rank over every lane; a
/// message inside a summary the summary lane found counts for that summary.
/// At most [`POOL`] hits, best fused score first, ties in first-seen order.
pub fn fuse(lanes: &Lanes) -> Vec<Hit> {
    let chunks: Vec<&super::sources::ChunkHit> = lanes
        .chunk_fts
        .iter()
        .take(LANE_LIMIT)
        .chain(lanes.chunk_vector.iter().take(LANE_LIMIT))
        .filter_map(|hit| match hit {
            Hit::Chunk(chunk) => Some(chunk),
            _ => None,
        })
        .collect();
    let ordered: [(&str, &Vec<Hit>); 10] = [
        ("memory_fts", &lanes.memory_fts),
        ("memory_vector", &lanes.memory_vector),
        ("primer_fts", &lanes.primer_fts),
        ("primer_vector", &lanes.primer_vector),
        ("message_fts", &lanes.message_fts),
        ("chunk_fts", &lanes.chunk_fts),
        ("chunk_vector", &lanes.chunk_vector),
        ("git_fts", &lanes.git_fts),
        ("git_vector", &lanes.git_vector),
        ("notes", &lanes.notes),
    ];
    let mut fused: Vec<(String, Hit, f64)> = Vec::new();
    let mut at: HashMap<String, usize> = HashMap::new();
    for (name, lane) in ordered {
        let mut seen = BTreeSet::new();
        for (index, original) in lane.iter().take(LANE_LIMIT).enumerate() {
            let hit = match original {
                Hit::Message(message) if name == "message_fts" => chunks
                    .iter()
                    .find(|chunk| {
                        !chunk.detached()
                            && message.number >= chunk.start
                            && message.number <= chunk.end
                    })
                    .map_or_else(|| original.clone(), |chunk| Hit::Chunk((*chunk).clone())),
                _ => original.clone(),
            };
            let id = key(&hit);
            if !seen.insert(id.clone()) {
                continue;
            }
            let score = 1.0 / (RRF_K + index as f64 + 1.0);
            match at.get(&id) {
                Some(&position) => fused[position].2 += score,
                None => {
                    at.insert(id.clone(), fused.len());
                    fused.push((id, hit, score));
                }
            }
        }
    }
    let mut order: Vec<usize> = (0..fused.len()).collect();
    order.sort_by(|left, right| {
        fused[*right]
            .2
            .partial_cmp(&fused[*left].2)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(left.cmp(right))
    });
    order
        .into_iter()
        .take(POOL)
        .map(|index| fused[index].1.clone())
        .collect()
}

/// `text` cut to at most `bytes` bytes at a character boundary.
pub fn truncate_utf8(text: &str, bytes: usize) -> &str {
    if text.len() <= bytes {
        return text;
    }
    let mut end = bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// `candidateText`: a one-line location and title, then as much body as
/// fits in [`DOCUMENT_BYTES`].
pub fn candidate_text(location: &str, title: &str, body: &str) -> String {
    let header = format!(
        "{}\n{}\n",
        truncate_utf8(&location.replace('\n', " "), 200),
        truncate_utf8(&title.replace('\n', " "), 120)
    );
    let room = DOCUMENT_BYTES.saturating_sub(header.len());
    format!("{header}{}", truncate_utf8(body, room))
}

fn first_line(text: &str) -> &str {
    text.split('\n').next().unwrap_or("")
}

/// `candidateTexts`: each candidate's document, from its stored text rather
/// than the shortened preview the hit carries. The document names the chat
/// by its current id `session`; `stored` is where its messages are, `None`
/// when the chat has none.
pub(super) fn candidate_texts(
    conn: &Connection,
    session: &str,
    stored: Option<&StorageId>,
    project: &str,
    reader: &super::MemoryReader,
    pool: &[Hit],
) -> Vec<Option<String>> {
    pool.iter()
        .map(|hit| {
            let id = key(hit);
            let id = id.split_once(':').map_or("", |(_, id)| id);
            let mut location = format!("{} {id} {project}", source_name(hit));
            let (title, body) = match hit {
                Hit::Memory(memory) => {
                    // A missing or restricted row contributes no document,
                    // including when a candidate still holds its old preview.
                    let body: String = conn.query_row(
                        "SELECT content FROM memories WHERE id = ?1
                           AND mc_memory_visible(category, sensitive, ?2)",
                        params![memory.id, reader.sql_arg()],
                        |row| row.get(0),
                    ).ok()?;
                    (first_line(&body).to_owned(), body)
                }
                Hit::Primer(primer) => {
                    let row: Option<(String, String)> = conn
                        .query_row(
                            "SELECT question, answer FROM primers WHERE id = ?1",
                            params![primer.id],
                            |row| Ok((row.get(0)?, row.get(1)?)),
                        )
                        .optional()
                        .ok()
                        .flatten();
                    match row {
                        Some((question, answer)) => {
                            let body = format!("Q: {question}\nA: {answer}");
                            (question, body)
                        }
                        None => (first_line(&primer.content).to_owned(), primer.content.clone()),
                    }
                }
                Hit::Commit(commit) => {
                    // Every project that indexed a commit holds its own row.
                    let body: Option<String> = conn
                        .query_row(
                            "SELECT message FROM git_commits WHERE project_path = ?1 AND sha = ?2",
                            params![project, commit.sha],
                            |row| row.get(0),
                        )
                        .optional()
                        .ok()
                        .flatten();
                    let body = body.unwrap_or_else(|| commit.content.clone());
                    (format!("{} {}", commit.short_sha, first_line(&body)), body)
                }
                Hit::Note(note) => {
                    let row: Option<(String, Option<String>)> = conn
                        .query_row(
                            "SELECT content, ready_reason FROM notes WHERE id = ?1",
                            params![note.id],
                            |row| Ok((row.get(0)?, row.get(1)?)),
                        )
                        .optional()
                        .ok()
                        .flatten();
                    let body = match row {
                        Some((content, Some(reason))) if !reason.is_empty() => {
                            format!("{content}\nReason: {reason}")
                        }
                        Some((content, _)) => content,
                        None => note.content.clone(),
                    };
                    (first_line(&body).to_owned(), body)
                }
                Hit::Message(message) => {
                    let body: Option<String> = conn
                        .query_row(
                            "SELECT f.content FROM message_fts_rowid_map m
                               JOIN message_history_fts f ON f.rowid = m.fts_rowid
                              WHERE m.session_id = ?1 AND m.message_ordinal = ?2 AND f.message_id = ?3",
                            params![stored, message.number, message.message_id],
                            |row| row.get(0),
                        )
                        .optional()
                        .ok()
                        .flatten();
                    let body = body.map(crate::cjk::restore).unwrap_or_else(|| message.content.clone());
                    let body = if message.role == "user" {
                        crate::pre_user::without_normalized_hint(&body).into_owned()
                    } else {
                        body
                    };
                    location = format!(
                        "message {} {session} @{}",
                        message.message_id, message.number
                    );
                    (format!("{}: {}", message.role, first_line(&body)), body)
                }
                Hit::Chunk(chunk) => {
                    location = format!(
                        "compartment {} {session} @{}-{}",
                        chunk.compartment_id, chunk.start, chunk.end
                    );
                    if chunk.match_type == "fts" {
                        super::summary_words::candidate_summary(conn, chunk.compartment_id, session)?
                    } else {
                        (
                            chunk.title.clone(),
                            chunk_text(conn, stored, chunk.window.0.max(chunk.start), chunk.window.1.min(chunk.end)),
                        )
                    }
                }
            };
            Some(candidate_text(&location, &title, &body))
        })
        .collect()
}

fn source_name(hit: &Hit) -> &'static str {
    match hit {
        Hit::Memory(_) => "memory",
        Hit::Primer(_) => "primer",
        Hit::Message(_) => "message",
        Hit::Chunk(_) => "compartment",
        Hit::Commit(_) => "git_commit",
        Hit::Note(_) => "note",
    }
}

/// `buildCanonicalChunkTextFromFts`: the summarized messages as lines of
/// `[ordinals] U:` or `A:`, consecutive messages of one role joined with
/// ` / `.
fn chunk_text(conn: &Connection, stored: Option<&StorageId>, start: i64, end: i64) -> String {
    if end < start {
        return String::new();
    }
    let read = || -> rusqlite::Result<Vec<(i64, String, String)>> {
        let end = match stored {
            Some(stored) => end.min(crate::storage_name::rows_through_id(conn, stored)?),
            None => end,
        };
        let mut statement = conn.prepare_cached(
            "SELECT map.message_ordinal, fts.role, fts.content
               FROM message_fts_rowid_map AS map
              CROSS JOIN message_history_fts AS fts ON fts.rowid = map.fts_rowid
              WHERE map.session_id = ?1 AND map.message_ordinal BETWEEN ?2 AND ?3
                 AND fts.session_id = ?1 AND fts.role IN ('user', 'assistant')
              ORDER BY map.message_ordinal ASC",
        )?;
        let rows = statement.query_map(params![stored, start, end], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })?;
        rows.collect()
    };
    let mut lines: Vec<String> = Vec::new();
    let mut current: Option<(char, i64, i64, Vec<String>)> = None;
    let flush = |current: &mut Option<(char, i64, i64, Vec<String>)>, lines: &mut Vec<String>| {
        if let Some((role, first, last, parts)) = current.take() {
            if !parts.is_empty() {
                let range = if first == last {
                    format!("[{first}]")
                } else {
                    format!("[{first}-{last}]")
                };
                lines.push(format!("{range} {role}: {}", parts.join(" / ")));
            }
        }
    };
    for (ordinal, role, content) in read().unwrap_or_default() {
        let prefix = match role.as_str() {
            "user" => 'U',
            "assistant" => 'A',
            _ => continue,
        };
        let content = crate::cjk::original(&content);
        let content = content.split_whitespace().collect::<Vec<_>>().join(" ");
        if ordinal <= 0 || content.is_empty() {
            continue;
        }
        if let Some((role, _, last, parts)) = current.as_mut() {
            if *role == prefix {
                *last = ordinal;
                parts.push(content);
                continue;
            }
        }
        flush(&mut current, &mut lines);
        current = Some((prefix, ordinal, ordinal, vec![content]));
    }
    flush(&mut current, &mut lines);
    lines.join("\n")
}

/// Sort the scored prefix (best first, ties in pool order), then return it
/// and as much of the untouched tail as fits `limit`.
pub fn order(pool: Vec<Hit>, scores: &[f64], limit: usize) -> Vec<Hit> {
    let mut ranked: Vec<(usize, Hit)> = pool.into_iter().enumerate().collect();
    ranked[..scores.len()].sort_by(|(left, _), (right, _)| {
        scores[*right]
            .partial_cmp(&scores[*left])
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(left.cmp(right))
    });
    ranked.into_iter().take(limit).map(|(_, hit)| hit).collect()
}

/// Synapse's reranker lane, as `models.list` names it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pinned {
    lane: String,
    pub fingerprint: String,
    pub table_epoch: i64,
    inline_budget: InlineBudget,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct InlineBudget {
    max_items: usize,
    max_tokens: u64,
}

impl InlineBudget {
    fn from_row(row: &Value) -> Self {
        // Older engines enforce the same limits but do not publish them.
        let budget = &row["inline_budget"];
        Self {
            max_items: positive(&budget["max_items"])
                .and_then(|n| usize::try_from(n).ok())
                .unwrap_or(64),
            max_tokens: positive(&budget["max_tokens"]).unwrap_or(8192),
        }
    }
}

fn positive(value: &Value) -> Option<u64> {
    value.as_u64().filter(|n| *n > 0)
}

/// A rerank that did not happen, by a fixed reason. A Synapse module's
/// reason is logged when the module starts falling back
/// ([`SynapseCatalog::fell_back`]); a hosted reranker's is logged once per reason
/// ([`log_fallback`]). Both show a redacted reason under the results.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Skipped(pub String);

impl Skipped {
    pub(crate) fn local_line(&self) -> String {
        reranking_skipped(match self.0.as_str() {
            "deadline_exceeded" => "timeout",
            _ => "engine_error",
        })
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum PinFailure {
    /// An answered listing has no admitted lane to use, or its one-minute
    /// hold is still in effect. `SynapseCatalog` logs the cause of a hold.
    Unadmitted,
    Failed(Skipped),
}

impl PinFailure {
    pub(crate) fn log(&self, module: &str) {
        if let Self::Failed(Skipped(reason)) = self {
            SYNAPSE_CATALOGS.module(module).fell_back(module, reason);
        }
    }

    pub(crate) fn line(&self) -> String {
        match self {
            Self::Unadmitted => reranking_skipped("no_model"),
            Self::Failed(skip) => skip.local_line(),
        }
    }
}

/// Pin a lane from the configured Synapse module. Sessions reuse a pin for a
/// minute, wait a minute to retry a listing with no admitted lane, and back
/// off when `models.list` returns `unknown_module`.
/// `deadline` bounds only the cause lookup; `call` must bound `models.list`.
pub(crate) async fn pin_synapse<F: Future<Output = Result<Value, String>>>(
    module: &str,
    deadline: Instant,
    call: impl Fn(&'static str) -> F,
) -> Result<Pinned, PinFailure> {
    SYNAPSE_CATALOGS
        .module(module)
        .pin_from(
            module,
            async { call("models.list").await },
            async { call("models.catalog").await },
            deadline,
        )
        .await
}

static SYNAPSE_CATALOGS: SynapseCatalogs = SynapseCatalogs::new();

/// How long a pin is reused or a catalog with no admitted lane is held.
const PIN_REUSE: Duration = Duration::from_secs(60);

/// Each Synapse module's catalog, by module id. Only the user's file names
/// a module, so the map holds the few modules it has named.
struct SynapseCatalogs {
    modules: Mutex<BTreeMap<String, std::sync::Arc<SynapseCatalog>>>,
}

impl SynapseCatalogs {
    const fn new() -> Self {
        Self {
            modules: Mutex::new(BTreeMap::new()),
        }
    }

    fn module(&self, module: &str) -> std::sync::Arc<SynapseCatalog> {
        let mut modules = self.modules.lock().expect("Synapse catalogs");
        match modules.get(module) {
            Some(catalog) => std::sync::Arc::clone(catalog),
            None => {
                let catalog = std::sync::Arc::new(SynapseCatalog::new());
                modules.insert(module.to_owned(), std::sync::Arc::clone(&catalog));
                catalog
            }
        }
    }
}

struct SynapseCatalog {
    state: Mutex<CatalogState>,
    fallback: Mutex<Fallback>,
    cut_logged: Mutex<bool>,
}

struct CatalogState {
    retry_at: Option<Instant>,
    /// The last pin and when the catalog gave it.
    pinned: Option<(Pinned, Instant)>,
    /// Changes on each successful pin, even when the clock has not ticked.
    /// Forgetting a pin does not make older listings current again.
    pin_generation: u64,
    /// When a listing that found no admitted lane may be retried.
    unavailable: Option<NoLaneRetry>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct NoLaneRetry {
    at: Instant,
    /// A refresh has started but has yet to answer.
    listing: bool,
}

#[derive(PartialEq, Eq)]
enum Fallback {
    None,
    Generic,
    NoDefault,
    Unmarked,
    NoLane(String, DiagnosticCause),
}

impl SynapseCatalog {
    const fn new() -> Self {
        Self {
            state: Mutex::new(CatalogState {
                retry_at: None,
                pinned: None,
                pin_generation: 0,
                unavailable: None,
            }),
            fallback: Mutex::new(Fallback::None),
            cut_logged: Mutex::new(false),
        }
    }

    fn forget(&self) {
        self.state.lock().expect("Synapse catalog state").pinned = None;
    }

    fn scored(&self, module: &str) {
        *self.cut_logged.lock().expect("Synapse cut log") = false;
        self.recovered(module);
    }

    fn recovered(&self, module: &str) {
        let mut fallback = self.fallback.lock().expect("Synapse state");
        if std::mem::replace(&mut *fallback, Fallback::None) != Fallback::None {
            tracing::info!(%module, "ck-mc: ctx_search rerank: Synapse module scores again");
        }
    }

    fn scored_cut(&self, module: &str, total: usize, cut: &BudgetCut) {
        self.recovered(module);
        let mut logged = self.cut_logged.lock().expect("Synapse cut log");
        if !std::mem::replace(&mut *logged, true) {
            tracing::info!(
                %module,
                kept = cut.kept,
                total,
                tokens = cut.tokens,
                max_tokens = cut.max_tokens,
                "ck-mc: ctx_search rerank cut its candidate list to fit the Synapse inline budget"
            );
        }
    }

    fn fell_back(&self, module: &str, reason: &str) {
        let mut fallback = self.fallback.lock().expect("Synapse state");
        if *fallback == Fallback::None {
            *fallback = Fallback::Generic;
            tracing::info!(
                %reason,
                %module,
                "ck-mc: ctx_search rerank fallback from a Synapse module; keeping the original ranking until it scores again"
            );
        }
    }

    async fn pin_from(
        &self,
        module: &str,
        listing: impl Future<Output = Result<Value, String>>,
        diagnostic: impl Future<Output = Result<Value, String>>,
        deadline: Instant,
    ) -> Result<Pinned, PinFailure> {
        let (generation, previous_retry) = {
            let mut state = self.state.lock().expect("Synapse catalog state");
            let now = Instant::now();
            if let Some((pin, at)) = &state.pinned {
                if now < *at + PIN_REUSE {
                    return Ok(pin.clone());
                }
            }
            if state.retry_at.is_some_and(|retry_at| now < retry_at) {
                return Err(PinFailure::Failed(Skipped("unknown_module".into())));
            }
            if let Some(retry) = &mut state.unavailable {
                if now < retry.at {
                    return Err(PinFailure::Unadmitted);
                }
                // Reserve the next probe before awaiting it: searches arriving
                // together must not all re-list a catalog known to have no lane.
                *retry = NoLaneRetry {
                    at: now + PIN_REUSE,
                    listing: true,
                };
            }
            (state.pin_generation, state.retry_at)
        };
        let reply = listing.await.map_err(Skipped);
        let (retry, absent) = {
            let mut state = self.state.lock().expect("Synapse catalog state");
            match reply.and_then(select) {
                Ok(Selection::Pinned(pin)) => {
                    state.pinned = Some((pin.clone(), Instant::now()));
                    state.pin_generation += 1;
                    state.unavailable = None;
                    state.retry_at = None;
                    return Ok(pin);
                }
                Ok(Selection::Unavailable(absent)) => {
                    // A pin published during the list wins over an empty
                    // snapshot, even if scoring has already forgotten it.
                    if state.pin_generation != generation {
                        return state
                            .pinned
                            .as_ref()
                            .map(|(pin, _)| pin.clone())
                            .ok_or(PinFailure::Unadmitted);
                    }
                    // Initial lists can overlap before we know that no lane
                    // serves. Only one of their answers starts a diagnostic.
                    let now = Instant::now();
                    if state
                        .unavailable
                        .is_some_and(|known| !known.listing && now < known.at)
                    {
                        return Err(PinFailure::Unadmitted);
                    }
                    let retry = NoLaneRetry {
                        at: now + PIN_REUSE,
                        listing: false,
                    };
                    state.pinned = None;
                    state.unavailable = Some(retry);
                    (retry, absent)
                }
                Err(Skipped(code)) => {
                    state.pinned = None;
                    state.unavailable = None;
                    if code == "unknown_module" && state.retry_at == previous_retry {
                        // A restart can look like an absent module for a few seconds.
                        // Probe after 30 seconds; a refusal within 10 minutes of that
                        // retry time backs off for 10 minutes. An older refusal starts
                        // over at 30 seconds so separate restarts do not escalate.
                        // Concurrent refusals from the same probe window count only once.
                        let now = Instant::now();
                        let delay = if previous_retry.is_some_and(|retry_at| {
                            now.saturating_duration_since(retry_at) < Duration::from_secs(600)
                        }) {
                            600
                        } else {
                            30
                        };
                        state.retry_at = Some(now + Duration::from_secs(delay));
                    }
                    return Err(PinFailure::Failed(Skipped(code)));
                }
            }
        };
        let next = match absent {
            NoPin::NoDefault => Fallback::NoDefault,
            NoPin::Unmarked => Fallback::Unmarked,
            NoPin::Unadmitted(model) => {
                // Only a known model can be diagnosed, and only before the
                // caller's deadline.
                let cause = catalog_diagnostics::diagnose(
                    diagnostic,
                    deadline,
                    &model,
                    &DIAGNOSTIC_BACKENDS,
                )
                .await;
                Fallback::NoLane(model, cause)
            }
        };
        if self
            .state
            .lock()
            .expect("Synapse catalog state")
            .unavailable
            == Some(retry)
        {
            let mut fallback = self.fallback.lock().expect("Synapse state");
            if *fallback != next {
                match &next {
                    Fallback::NoLane(model, cause) => log_no_lane(module, model, cause),
                    Fallback::NoDefault => tracing::info!(
                        %module,
                        "ck-mc: the Synapse module lists no default reranker, so search keeps its ordinary ranking"
                    ),
                    Fallback::Unmarked => catalog_diagnostics::report_unmarked(module),
                    _ => {}
                }
                *fallback = next;
            }
        }
        Err(PinFailure::Unadmitted)
    }
}

fn log_no_lane(module: &str, model: &str, cause: &DiagnosticCause) {
    match cause {
        DiagnosticCause::NoBackend(reasons) => tracing::info!(
            %module,
            backends = catalog_diagnostics::log_backends(reasons),
            "ck-mc: reranker is off: the Synapse module has no supported GPU on this machine, so search keeps its ordinary ranking. To rerank without Synapse, set an HTTP endpoint in `rerank_backend` (provider \"remote\")"
        ),
        DiagnosticCause::NotInstalled => tracing::info!(
            %module,
            %model,
            "ck-mc: reranker is off: the Synapse module has not downloaded the model, so search keeps its ordinary ranking. Download the model with `ck synapse models download <model>`"
        ),
        DiagnosticCause::General(state) => tracing::info!(
            %module,
            %model,
            self_check = state.as_deref(),
            "ck-mc: reranker is off: the Synapse module lists no lane for the model that admits requests, so search keeps its ordinary ranking. Download the model with `ck synapse models download <model>`, or set an HTTP endpoint in `rerank_backend` (provider \"remote\")"
        ),
    }
}

const TOO_LARGE: &str = "request_too_large";

#[derive(Debug, PartialEq, Eq)]
struct SizeRefusal {
    tokens: Option<u64>,
    max_tokens: Option<u64>,
    count_limit: Option<usize>,
}

impl SizeRefusal {
    fn from_details(details: &Value) -> Self {
        let count_limit = positive(&details["max_candidates"])
            .filter(|&max| {
                details["candidates"]
                    .as_u64()
                    .is_some_and(|count| count > max)
            })
            .and_then(|max| usize::try_from(max).ok());
        Self {
            tokens: positive(&details["tokens"]),
            max_tokens: positive(&details["max_tokens"]),
            count_limit,
        }
    }

    fn cut(&self, query: &str, sent: &[String], budget: &InlineBudget) -> Option<BudgetCut> {
        let mut kept = self.count_limit.unwrap_or(sent.len()).min(sent.len());
        if let Some((tokens, max_tokens)) = self.tokens.zip(self.max_tokens) {
            kept = kept.min(prefix_for_tokens(query, sent, tokens, max_tokens));
        }
        // A refusal is measurement for a smaller request, not permission to
        // resend the same candidate list (including a lone oversized item).
        (kept < sent.len()).then_some(BudgetCut {
            kept,
            tokens: self.tokens,
            max_tokens: self.max_tokens.unwrap_or(budget.max_tokens),
        })
    }
}

struct BudgetCut {
    kept: usize,
    tokens: Option<u64>,
    max_tokens: u64,
}

fn prefix_for_tokens(query: &str, sent: &[String], tokens: u64, max_tokens: u64) -> usize {
    // The engine composes the query into every pair. Use the refused call's
    // bytes as weights and leave 10% headroom for uneven token density.
    let pairs = || {
        sent.iter()
            .map(|text| text.len() as u128 + query.len() as u128)
    };
    let bound = pairs().sum::<u128>() * u128::from(max_tokens) * 9;
    let divisor = u128::from(tokens) * 10;
    let mut bytes = 0;
    pairs()
        .take_while(|pair| {
            bytes += pair;
            bytes * divisor <= bound
        })
        .count()
        .max(1)
}

#[derive(Debug, PartialEq, Eq)]
struct ReplyError {
    skip: Skipped,
    size: Option<SizeRefusal>,
}

impl From<Skipped> for ReplyError {
    fn from(skip: Skipped) -> Self {
        Self { skip, size: None }
    }
}

/// The body of a Synapse reply: the `result` member, refused when it carries
/// an error. Only size refusals carry details needed by the caller.
fn unwrap_reply(value: Value) -> Result<Value, ReplyError> {
    let mut value = value;
    let body = match value.get_mut("result") {
        Some(result) => result.take(),
        None => value,
    };
    if !body.is_object() {
        return Err(Skipped("validation".into()).into());
    }
    if let Some(error) = body.get("error") {
        let code = error["code"].as_str().unwrap_or("synapse_error");
        return Err(ReplyError {
            skip: Skipped(code.to_owned()),
            size: (code == TOO_LARGE).then(|| SizeRefusal::from_details(&error["details"])),
        });
    }
    Ok(body)
}

/// `pinReranker`: the reranker lane's single fingerprint and the table epoch
/// from a `models.list` answer. The gate is `serving_admission: "enabled"`,
/// not `certified`: a catalog lane reads `certified: false` until its
/// self-check runs on its first request, so waiting for `certified` would
/// never send that request. A lane whose check failed stops being
/// `enabled`, and its calls answer a typed refusal.
/// `Ok(None)` means no lane is admitted. A malformed catalog (missing or
/// invalid epoch or model array), or malformed pin data on the selected
/// admitted row, gives `Err(catalog_validation)` instead.
pub fn pin(reply: Value) -> Result<Option<Pinned>, Skipped> {
    select(reply).map(|selection| match selection {
        Selection::Pinned(pinned) => Some(pinned),
        Selection::Unavailable(_) => None,
    })
}

enum Selection {
    Pinned(Pinned),
    Unavailable(NoPin),
}

enum NoPin {
    NoDefault,
    Unmarked,
    Unadmitted(String),
}

fn select(reply: Value) -> Result<Selection, Skipped> {
    let body = unwrap_reply(reply).map_err(|error| error.skip)?;
    let invalid = || Skipped("catalog_validation".into());
    let table_epoch = body["table_epoch"]
        .as_i64()
        .filter(|epoch| epoch.unsigned_abs() < (1u64 << 53))
        .ok_or_else(invalid)?;
    let models = body["models"].as_array().ok_or_else(invalid)?;
    let Some(model) = catalog_diagnostics::default_row(models, "rerank") else {
        return Ok(Selection::Unavailable(
            if catalog_diagnostics::unmarked(models) {
                NoPin::Unmarked
            } else {
                NoPin::NoDefault
            },
        ));
    };
    let lane = model["model_id"]
        .as_str()
        .filter(|lane| !lane.is_empty())
        .ok_or_else(invalid)?;
    if model["serving_admission"].as_str() != Some("enabled") {
        let family = catalog_diagnostics::model_family(lane, &DIAGNOSTIC_BACKENDS);
        return Ok(Selection::Unavailable(NoPin::Unadmitted(family.to_owned())));
    }
    let fingerprints = model["fingerprints"].as_array().ok_or_else(invalid)?;
    let fingerprint = match fingerprints.as_slice() {
        [only] => only.as_str().ok_or_else(invalid)?,
        _ => return Err(invalid()),
    };
    if fingerprint.len() != 64
        || !fingerprint
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err(invalid());
    }
    Ok(Selection::Pinned(Pinned {
        lane: lane.to_owned(),
        fingerprint: fingerprint.to_owned(),
        table_epoch,
        inline_budget: InlineBudget::from_row(model),
    }))
}

/// The `rerank.score` request for `texts`.
pub fn score_request(pinned: &Pinned, query: &str, texts: &[String]) -> Value {
    json!({
        "model": pinned.lane,
        "query": query,
        "candidates": texts,
        "required_fingerprint": pinned.fingerprint,
        "allow_equivalent": false,
        "max_queue_ms": SYNAPSE_QUEUE.as_millis() as u64,
        "deadline_ms": SYNAPSE_DEADLINE.as_millis() as u64,
    })
}

/// The scores in a `rerank.score` answer, checked against the pin and the
/// candidate count.
fn scores(reply: Value, pinned: &Pinned, count: usize) -> Result<Vec<f64>, ReplyError> {
    let body = unwrap_reply(reply)?;
    if body["fingerprint"].as_str() != Some(pinned.fingerprint.as_str()) {
        return Err(Skipped("fingerprint_mismatch".into()).into());
    }
    if body["table_epoch"].as_i64() != Some(pinned.table_epoch) {
        return Err(Skipped("epoch_mismatch".into()).into());
    }
    let scores: Option<Vec<f64>> = body["scores"].as_array().and_then(|scores| {
        scores
            .iter()
            .map(|score| score.as_f64().filter(|score| score.is_finite()))
            .collect()
    });
    match scores {
        Some(scores) if scores.len() == count => Ok(scores),
        _ => Err(Skipped("validation".into()).into()),
    }
}

pub(crate) struct ScoreWindow {
    pub(crate) deadline: Instant,
    pub(crate) first_budget: Duration,
    pub(crate) max_queue: Duration,
    pub(crate) timeout_reason: &'static str,
}

/// Score once and, only on an inline size refusal, retry a smaller prefix
/// within the caller's original deadline. Scores always refer to a prefix
/// of `texts`; callers keep the rest of their pool in ordinary order.
pub(crate) async fn synapse_scores<F: Future<Output = Result<Value, String>>>(
    module: &str,
    pin: &Pinned,
    query: &str,
    texts: &[String],
    window: ScoreWindow,
    call: impl Fn(Value, Duration) -> F,
) -> Result<Vec<f64>, Skipped> {
    let budget = &pin.inline_budget;
    let first = texts.len().min(budget.max_items);
    let mut cut = (first < texts.len()).then_some(BudgetCut {
        kept: first,
        tokens: None,
        max_tokens: budget.max_tokens,
    });
    let sent = &texts[..first];
    let request = |sent: &[String], deadline: Duration| {
        let mut request = score_request(pin, query, sent);
        request["deadline_ms"] = json!(deadline.as_millis() as u64);
        request["max_queue_ms"] = json!(window.max_queue.min(deadline).as_millis() as u64);
        request
    };
    let scored = async {
        let reply = call(request(sent, window.first_budget), window.first_budget)
            .await
            .map_err(Skipped)?;
        match scores(reply, pin, first) {
            Ok(scores) => Ok(scores),
            Err(error) => {
                let retry = error.size.and_then(|size| size.cut(query, sent, budget));
                let left = window.deadline.saturating_duration_since(Instant::now());
                let Some(retry) = retry.filter(|_| left >= SYNAPSE_QUEUE) else {
                    return Err(error.skip);
                };
                let reply = tokio::time::timeout_at(
                    window.deadline,
                    call(request(&sent[..retry.kept], left), left),
                )
                .await
                .map_err(|_| Skipped(window.timeout_reason.into()))?
                .map_err(Skipped)?;
                let scores = scores(reply, pin, retry.kept).map_err(|error| error.skip)?;
                cut = Some(retry);
                Ok(scores)
            }
        }
    }
    .await;
    let catalog = SYNAPSE_CATALOGS.module(module);
    match &scored {
        Ok(_) => match &cut {
            Some(cut) => catalog.scored_cut(module, texts.len(), cut),
            None => catalog.scored(module),
        },
        Err(Skipped(reason)) => {
            catalog.fell_back(module, reason);
            // A size refusal says nothing about whether the pin still serves.
            if reason != TOO_LARGE {
                catalog.forget();
            }
        }
    }
    scored
}

/// Score `texts` on a hosted reranker. TEI endpoints take `{query, texts}`
/// and answer a list; others take `{model, query, documents}` and answer
/// their rows under `results` (Cohere, Jina, OpenRouter) or `data` (Voyage).
/// No `top_n` is sent: the others score every document without it, and
/// Voyage refuses it. Every document must come back scored exactly once.
pub async fn remote_scores(
    remote: &Remote,
    query: &str,
    texts: &[String],
) -> Result<Vec<f64>, Skipped> {
    let skipped = |reason: &str| Skipped(reason.to_owned());
    let configured = remote.endpoint.as_deref().unwrap_or("");
    let tei = configured.starts_with("tei+");
    let endpoint = configured
        .strip_prefix("tei+")
        .unwrap_or(configured)
        .trim_end_matches('/');
    if !(endpoint.starts_with("http://") || endpoint.starts_with("https://")) {
        return Err(skipped("invalid_endpoint"));
    }
    let body = if tei {
        json!({"query": query, "texts": texts})
    } else {
        json!({"model": remote.model, "query": query, "documents": texts})
    };
    let client = crate::embedding::client_for(endpoint).ok_or_else(|| skipped("remote_error"))?;
    let url = format!("{endpoint}/rerank");
    let body = body.to_string();
    // A vault key the endpoint refuses with 401 is read again and the
    // request sent once more (`crate::vault::send_with_key`).
    let sent = crate::vault::send_with_key(remote.api_key.as_ref(), |key| {
        let (client, url, body) = (&client, &url, &body);
        async move {
            let mut request = client
                .post(url)
                .timeout(Duration::from_millis(remote.timeout_ms))
                .header("content-type", "application/json");
            if let Some(key) = key {
                let Some(authorization) = key.authorization() else {
                    return Sent::Answered(Err(skipped("remote_error")));
                };
                request = request.header(reqwest::header::AUTHORIZATION, authorization);
            }
            let response = match remote
                .spend
                .send(
                    endpoint,
                    remote.model.as_deref(),
                    remote.api_key.as_ref(),
                    crate::spend::Retrieval::Rerank {
                        query,
                        documents: texts,
                    },
                    request.body(body.clone()),
                )
                .await
            {
                Ok(response) => response,
                Err(crate::spend::SendError::Budget(blocked)) => {
                    return Sent::Answered(Err(skipped(blocked.reason())))
                }
                Err(crate::spend::SendError::Http(error)) if error.is_timeout() => {
                    return Sent::Answered(Err(skipped("timeout")))
                }
                Err(crate::spend::SendError::Http(_)) => {
                    return Sent::Answered(Err(skipped("remote_error")))
                }
            };
            let status = response.status();
            if status == 401 {
                response.discard();
                return Sent::Unauthorized;
            }
            if !(200..300).contains(&status) {
                response.discard();
                return Sent::Answered(Err(Skipped(format!("http_{status}"))));
            }
            Sent::Answered(
                response
                    .json()
                    .await
                    .ok()
                    .flatten()
                    .ok_or_else(|| skipped("invalid_reply")),
            )
        }
    })
    .await;
    let raw = match sent {
        Keyed::Answered(raw) => raw?,
        // A vault key ck-mc holds no value for yet: nothing was sent.
        Keyed::NoKey => return Err(skipped("key_unavailable")),
        Keyed::Unauthorized => return Err(skipped("http_401")),
    };
    let rows = if tei {
        &raw
    } else if raw["results"].is_null() {
        &raw["data"]
    } else {
        &raw["results"]
    };
    let rows = rows.as_array().ok_or_else(|| skipped("invalid_reply"))?;
    if rows.len() != texts.len() {
        return Err(skipped("invalid_reply"));
    }
    let mut scores: Vec<Option<f64>> = vec![None; texts.len()];
    for row in rows {
        let index = row["index"].as_u64().map(|index| index as usize);
        let score = if tei {
            &row["score"]
        } else {
            &row["relevance_score"]
        };
        match (index, score.as_f64().filter(|score| score.is_finite())) {
            (Some(index), Some(score)) if index < texts.len() && scores[index].is_none() => {
                scores[index] = Some(score);
            }
            _ => return Err(skipped("invalid_reply")),
        }
    }
    Ok(scores
        .into_iter()
        .map(|score| score.unwrap_or(0.0))
        .collect())
}

/// The line a skipped hosted rerank adds under the results. Only fixed
/// reasons are shown; anything else reads as `remote_error`.
pub fn skipped_line(reason: &str) -> String {
    let known = matches!(
        reason,
        "invalid_reply"
            | "invalid_endpoint"
            | "validation"
            | "timeout"
            | "aborted"
            | "candidate_validation"
    ) || (reason.len() == 8
        && reason.starts_with("http_")
        && reason[5..].bytes().all(|byte| byte.is_ascii_digit()));
    reranking_skipped(if known { reason } else { "remote_error" })
}

fn reranking_skipped(reason: &str) -> String {
    format!("Reranking skipped: {reason}")
}

/// Log a hosted reranker's fallback to the ordinary ranking once per
/// reason, as the plugin does, so it does not repeat itself on every search.
pub fn log_fallback(reason: &str) {
    static LOGGED: Mutex<BTreeMap<String, ()>> = Mutex::new(BTreeMap::new());
    let mut logged = LOGGED.lock().expect("rerank log");
    if logged.insert(reason.to_owned(), ()).is_none() {
        tracing::info!(
            %reason,
            "ck-mc: ctx_search rerank fallback; keeping the original ranking"
        );
    }
}

#[cfg(test)]
#[path = "rerank/synapse_tests.rs"]
mod synapse_tests;

#[cfg(test)]
#[path = "rerank/module_tests.rs"]
mod module_tests;

#[cfg(test)]
#[path = "rerank/budget_tests.rs"]
mod budget_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::search::messages::MessageHit;
    use crate::search::sources::{ChunkHit, MemoryHit, MemoryLevel};

    fn memory(id: i64) -> Hit {
        Hit::Memory(MemoryHit {
            id,
            level: MemoryLevel::Project,
            category: "ARCHITECTURE".into(),
            content: format!("memory {id}"),
            hint_content: format!("memory {id}"),
            score: 0.5,
            match_type: "fts",
        })
    }

    fn message(number: i64) -> Hit {
        Hit::Message(MessageHit {
            number,
            message_id: format!("m{number}"),
            role: "user".into(),
            content: "text".into(),
            score: 0.5,
        })
    }

    fn chunk(id: i64, start: i64, end: i64) -> Hit {
        Hit::Chunk(ChunkHit {
            compartment_id: id,
            title: format!("summary {id}"),
            start,
            end,
            window: (start, end),
            score: 0.5,
            match_type: "semantic",
            snippet: None,
        })
    }

    #[test]
    fn a_compartment_reranks_on_the_window_that_matched() {
        let conn = crate::context_db::ContextDb::fresh_in_memory();
        conn.execute_batch(
            "INSERT INTO compartments (id, session_id, sequence, start_message, end_message, title, content, p1, created_at, harness)
                VALUES (7, 's', 0, 1, 2, 'Routine debugging', 'Summary.', 'Body.', 1, 'mock');",
        ).unwrap();
        for (ordinal, content, vector) in [
            (1, "boilerplate ".repeat(200), [0.5, 0.5]),
            (
                2,
                "The uniquemariner command enables offline indexing.".into(),
                [1.0, 0.0],
            ),
        ] {
            conn.execute(
                "INSERT INTO message_history_fts (session_id, message_ordinal, message_id, role, content)
                  VALUES ('s', ?1, ?1, 'user', ?2)", params![ordinal, content],
            ).unwrap();
            conn.execute(
                "INSERT INTO message_fts_rowid_map (session_id, message_ordinal, fts_rowid, message_time_ms)
                  VALUES ('s', ?1, ?2, 1)", params![ordinal, conn.last_insert_rowid()],
            ).unwrap();
            conn.execute(
                "INSERT INTO compartment_chunk_embeddings (compartment_id, session_id, project_path, harness,
                     window_index, start_ordinal, end_ordinal, chunk_hash, model_id, dims, vector, created_at)
                  VALUES (7, 's', 'p', 'mock', ?1 - 1, ?1, ?1, 'hash', 'model', 2, ?2, 1)",
                params![ordinal, crate::embedding::encode(&vector)],
            ).unwrap();
        }
        let semantic = super::super::sources::Semantic {
            vector: &[1.0, 0.0],
            model_id: "model",
            chunk_model_id: "model",
        };
        let chunks = super::super::sources::search_chunks(
            &conn,
            "s",
            Some(&StorageId::own("s")),
            "p",
            1,
            2,
            None,
            semantic,
        )
        .into_iter()
        .map(Hit::Chunk)
        .collect::<Vec<_>>();
        let docs = candidate_texts(
            &conn,
            "s",
            Some(&StorageId::own("s")),
            "p",
            &Default::default(),
            &chunks,
        );
        assert_eq!(docs.len(), 1);
        let doc = docs[0].as_deref().unwrap();
        assert!(doc.contains("uniquemariner"), "{doc}");
        assert!(!doc.contains("boilerplate"), "{doc}");
    }

    #[test]
    fn rerank_text_fetch_does_not_send_a_candidate_that_is_now_hidden() {
        use super::super::sources::{MemoryHit, MemoryLevel};
        let conn = crate::context_db::ContextDb::fresh_in_memory();
        conn.execute_batch("INSERT INTO memories(id, level, owner_id, category, origin_category, content,
              normalized_hash, first_seen_at, created_at, updated_at, last_seen_at) VALUES
              (1, 'project', 'p', 'mc:unmapped', 'ARCHITECTURE', 'Original lantern text.', 'rerank', 1, 1, 1, 1)").unwrap();
        let hit = Hit::Memory(MemoryHit {
            id: 1,
            level: MemoryLevel::Project,
            category: "ARCHITECTURE".into(),
            content: "Old preview".into(),
            hint_content: "Old preview".into(),
            score: 1.0,
            match_type: "fts",
        });
        let docs = || {
            candidate_texts(
                &conn,
                "s",
                None,
                "p",
                &Default::default(),
                std::slice::from_ref(&hit),
            )
        };
        assert!(docs()[0]
            .as_ref()
            .unwrap()
            .contains("Original lantern text"));
        conn.execute_batch("UPDATE memories SET sensitive=1 WHERE id=1")
            .unwrap();
        assert_eq!(docs(), [None]);
    }

    #[test]
    fn prose_questions_and_phrases_are_reranked_and_symbols_are_not() {
        for prose in [
            "how does the summarizer pick its model",
            "where is the commit sweep lease taken?",
            "summary boundary snaps back to the prompt",
            "Are release notes PRs still held in queue-hold.txt before running TRUST_CI=1?",
            "Has work(action=\"restamp\") or unintegrated: true changed since 2026-10?",
            "Did merge queue or pre-queue testing on rented Mac / Mac mini / narli change since Nov 10?",
            "COULD this target/ be renamed",
            "The queue still uses target/?",
        ] {
            assert!(is_prose_query(prose), "{prose}");
        }
        for not in [
            "Session::apply_cut",
            "two words",
            "error: database is locked",
            "TypeError: x is undefined in foo",
            "\"quoted phrase here please\"",
            "src/search/mod.rs rank lanes now",
            "a; b; c; d",
            "at foo (bar.rs:12) failed to read",
            "restamp unintegrated work(action=\"restamp\")",
            "tree_hash_mismatch target/ ck-motor remote job snapshot",
            "Error: did the merge queue stop?",
            "Isolate tests in target/",
            "Is work(action=\"restamp\") ready?",
        ] {
            assert!(!is_prose_query(not), "{not}");
        }
    }

    #[test]
    fn lanes_fuse_by_reciprocal_rank_and_messages_vote_for_their_summary() {
        let lanes = Lanes {
            memory_fts: vec![memory(1), memory(2)],
            memory_vector: vec![memory(2), memory(3)],
            message_fts: vec![message(5), message(40)],
            chunk_vector: vec![chunk(9, 1, 10)],
            ..Lanes::default()
        };
        let fused: Vec<String> = fuse(&lanes).iter().map(key).collect();
        // Message 5 lies in summary 9's range, so it votes for the summary,
        // which then leads with two first places; memory 2 has a first and a
        // second place. Ties keep first-seen order.
        assert_eq!(
            fused,
            [
                "compartment:9",
                "memory:2",
                "memory:1",
                "memory:3",
                "message:m40"
            ]
        );
    }

    #[test]
    fn documents_stay_within_a_kilobyte_and_cut_at_characters() {
        let body = "é".repeat(2000);
        let text = candidate_text("memory 1 pj", "Title", &body);
        assert!(text.len() <= DOCUMENT_BYTES);
        assert!(text.starts_with("memory 1 pj\nTitle\n"));
        assert_eq!(truncate_utf8("aé", 2), "a");
    }

    #[test]
    fn a_pin_needs_an_enabled_lane_with_one_fingerprint_and_scores_must_match_it() {
        let fingerprint = "a".repeat(64);
        let catalog = json!({"result": {"table_epoch": 7, "models": [
            {"model_id": "gte-reranker-modernbert-base-metal", "default_for_task": "rerank", "certified": false, "serving_admission": "enabled",
             "self_check": {"state": "pending"}, "fingerprints": [fingerprint]}
        ]}});
        let pinned = pin(catalog).unwrap().unwrap();
        assert_eq!(pinned.table_epoch, 7);
        let refused = json!({"result": {"table_epoch": 7, "models": [
            {"model_id": "gte-reranker-modernbert-base-metal", "default_for_task": "rerank", "certified": true, "serving_admission": "disabled",
             "fingerprints": [fingerprint]}
        ]}});
        assert_eq!(pin(refused), Ok(None));
        let two = json!({"result": {"table_epoch": 7, "models": [
            {"model_id": "gte-reranker-modernbert-base-metal", "default_for_task": "rerank", "serving_admission": "enabled",
             "fingerprints": [fingerprint, "b".repeat(64)]},
            {"model_id": "gte-reranker-modernbert-base-cuda", "serving_admission": "enabled",
             "fingerprints": ["c".repeat(64)]}
        ]}});
        assert_eq!(pin(two), Err(Skipped("catalog_validation".into())));
        let good =
            json!({"result": {"fingerprint": fingerprint, "table_epoch": 7, "scores": [0.1, 2.0]}});
        assert_eq!(scores(good, &pinned, 2), Ok(vec![0.1, 2.0]));
        let other_epoch =
            json!({"result": {"fingerprint": fingerprint, "table_epoch": 8, "scores": [0.1, 2.0]}});
        assert_eq!(
            scores(other_epoch, &pinned, 2).map_err(|error| error.skip),
            Err(Skipped("epoch_mismatch".into()))
        );
        let short =
            json!({"result": {"fingerprint": fingerprint, "table_epoch": 7, "scores": [0.1]}});
        assert_eq!(
            scores(short, &pinned, 2).map_err(|error| error.skip),
            Err(Skipped("validation".into()))
        );
        let loading = json!({"result": {"error": {"code": "model_loading"}}});
        assert_eq!(
            scores(loading, &pinned, 2).map_err(|error| error.skip),
            Err(Skipped("model_loading".into()))
        );
    }

    #[test]
    fn the_reranked_order_is_best_score_first_cut_to_the_limit() {
        let pool = vec![memory(1), memory(2), memory(3)];
        let ordered: Vec<String> = order(pool, &[0.1, 3.0, 1.0], 2).iter().map(key).collect();
        assert_eq!(ordered, ["memory:2", "memory:3"]);
    }

    #[test]
    fn only_the_user_picks_a_reranker_and_a_project_may_only_turn_it_off() {
        let none = json!({});
        assert_eq!(
            Reranker::from_tiers(&none, &none),
            Reranker::local_synapse()
        );
        let remote_in_project = json!({"rerank": {"provider": "remote", "endpoint": "https://x"}});
        assert_eq!(
            Reranker::from_tiers(&none, &remote_in_project),
            Reranker::local_synapse()
        );
        let off = json!({"rerank": {"provider": "off"}});
        assert_eq!(Reranker::from_tiers(&none, &off), Reranker::Off);
        let user = json!({"rerank": {"provider": "remote", "endpoint": "tei+https://r", "timeout_ms": 1, "top_n": 50}});
        match Reranker::from_tiers(&user, &none) {
            Reranker::Remote(remote) => {
                assert_eq!(remote.timeout_ms, 50);
                assert_eq!(remote.top_n, POOL);
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn only_fixed_reasons_reach_the_skip_line() {
        assert_eq!(skipped_line("http_503"), "Reranking skipped: http_503");
        assert_eq!(
            skipped_line("secret detail"),
            "Reranking skipped: remote_error"
        );
    }

    /// A `/rerank` endpoint shaped like Voyage's: it refuses a request that
    /// carries `top_n` with 400, and answers its rows under `data`.
    async fn voyage_endpoint() -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let connections = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = connections.clone();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                tokio::spawn(async move {
                    loop {
                        let mut raw = Vec::new();
                        let mut chunk = [0u8; 8192];
                        let body = loop {
                            let read = socket.read(&mut chunk).await.unwrap_or(0);
                            if read == 0 {
                                break None;
                            }
                            raw.extend_from_slice(&chunk[..read]);
                            let text = String::from_utf8_lossy(&raw).into_owned();
                            let Some(end) = text.find("\r\n\r\n") else {
                                continue;
                            };
                            let length = text[..end]
                                .lines()
                                .find_map(|line| {
                                    line.to_lowercase()
                                        .strip_prefix("content-length:")
                                        .map(str::to_owned)
                                })
                                .and_then(|value| value.trim().parse::<usize>().ok())
                                .unwrap_or(0);
                            if raw.len() >= end + 4 + length {
                                break Some(text[end + 4..].to_owned());
                            }
                        };
                        let Some(body) = body else { break };
                        let request: Value = serde_json::from_str(&body).unwrap();
                        let (status, reply) = if request.get("top_n").is_some() {
                            (
                                "400 Bad Request",
                                json!({"detail": "Argument 'top_n' is not supported"}),
                            )
                        } else {
                            let rows: Vec<_> = (0..request["documents"].as_array().map_or(0, Vec::len))
                        .rev()
                        .map(|index| json!({"relevance_score": index as f64, "index": index}))
                        .collect();
                            (
                                "200 OK",
                                json!({"object": "list", "data": rows, "model": "rerank-3-lite"}),
                            )
                        };
                        let reply = reply.to_string();
                        let response = format!(
                    "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{reply}",
                    reply.len()
                );
                        if socket.write_all(response.as_bytes()).await.is_err() {
                            break;
                        }
                    }
                });
            }
        });
        (format!("http://{address}"), connections)
    }

    #[tokio::test]
    async fn a_voyage_endpoint_scores_without_top_n_and_answers_under_data() {
        let remote = Remote {
            endpoint: Some(voyage_endpoint().await.0),
            model: Some("rerank-3-lite".into()),
            api_key: None,
            timeout_ms: 5_000,
            top_n: POOL,
            spend: Default::default(),
        };
        let texts = vec!["a".to_owned(), "b".to_owned(), "c".to_owned()];
        let scores = remote_scores(&remote, "q", &texts).await.unwrap();
        assert_eq!(scores, [0.0, 1.0, 2.0]);
    }

    #[tokio::test]
    async fn hosted_reranking_reuses_the_endpoint_connection() {
        let (endpoint, connections) = voyage_endpoint().await;
        let remote = Remote {
            endpoint: Some(endpoint),
            model: Some("rerank-3-lite".into()),
            api_key: None,
            timeout_ms: 5_000,
            top_n: POOL,
            spend: Default::default(),
        };
        let texts = ["one result".to_owned()];
        for query in ["first search", "second search"] {
            assert_eq!(remote_scores(&remote, query, &texts).await.unwrap(), [0.0]);
        }
        assert_eq!(connections.load(std::sync::atomic::Ordering::Relaxed), 1);
    }
}

#[cfg(test)]
mod config_regression_tests {
    use super::*;

    #[test]
    fn integral_timeout_is_clamped() {
        for (timeout, expected) in [
            (json!(-5), 50),
            (json!(75.0), 75),
            (json!(20000.0), 15000),
            (json!(75.5), 1500),
        ] {
            let Reranker::Remote(remote) = Reranker::from_tiers(
                &json!({"rerank": {"provider": "remote", "timeout_ms": timeout, "top_n": 3.0}}),
                &json!({}),
            ) else {
                panic!("not remote")
            };
            assert_eq!(remote.timeout_ms, expected);
            assert_eq!(remote.top_n, 3);
        }
    }
}
