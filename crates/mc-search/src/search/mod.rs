//! `ctx_search`: one query over the session's earlier messages, the
//! memories of its project and of its workspace, git commits and primers, and the session's notes.
//! Argument rules, scoring, ordering and the reply follow the TypeScript
//! tool (`tools/ctx-search` and `features/magic-context/search.ts`), so an
//! agent reads the same in both.
//!
//! A search runs in steps: [`by_ids`] answers a query of memory ids without
//! embedding anything; otherwise the caller embeds the query once (when
//! [`needs_embedding`]), [`prepare`] scores every lane with it and, for a
//! rerank, also keeps the candidates [`rerank`] scores, and [`finish`]
//! writes the reply. The caller makes the reranker's call between
//! [`prepare`] and [`finish`], without holding the store.

pub mod background;
pub mod lab;
pub mod messages;
pub mod rerank;
pub mod retired_text;
pub mod sources;
pub mod stop;
mod stretches;
mod summary_words;
pub mod text;

#[cfg(any(test, feature = "test-support"))]
pub mod held_rows;
#[cfg(test)]
mod hint_tests;
#[cfg(any(test, feature = "test-support"))]
#[path = "memory_level_tests/test_support.rs"]
pub mod memory_level_test_support;
#[cfg(test)]
mod memory_level_tests;
#[cfg(test)]
mod message_words_tests;
#[cfg(test)]
mod stop_tests;

use std::collections::{BTreeMap, BTreeSet};

use rusqlite::Connection;
use serde_json::Value;

use crate::moved_numbers;
use crate::storage_name::{storage_of, StorageName};
use messages::{DateRange, MessageHit};
use sources::{ChunkHit, CommitHit, MemoryHit, MemoryLevel, MemoryOwners, NoteHit, PrimerHit};

pub use crate::memory_profile::visibility::Reader as MemoryReader;

const DEFAULT_LIMIT: usize = 10;
const MAX_LIMIT: usize = 25;
/// A query of at most this many id-shaped tokens looks memories up by id.
const ID_QUERY_MAX_TOKENS: usize = 5;
const MEMORY_BOOST: f64 = 1.3;
const MESSAGE_BOOST: f64 = 1.275;
const GIT_COMMIT_BOOST: f64 = 1.2;
const PRIMER_BOOST: f64 = 1.25;
pub use crate::tool_timing::SOURCES;
/// Reciprocal-rank constant for fusing message and summary hits.
const RRF_K: f64 = 60.0;
/// How deep a reranked search reads the message lane for its candidates.
const RERANK_MESSAGE_DEPTH: usize = 75;

/// What a search may read for one session.
pub struct Scope<'a> {
    pub harness: &'a str,
    pub session: &'a str,
    /// The project whose memories, commits and primers are searched; `None`
    /// when the session has no project.
    pub project: Option<&'a str>,
    /// The workspace whose workspace-level memories are searched besides
    /// the project's: the session's current one, from its memory context.
    /// `None` when the session is in no workspace.
    pub workspace: Option<&'a str>,
    pub agent: Option<&'a str>,
    pub memory_reader: MemoryReader,
    /// Optional upper bound for reading history. Session tools use the
    /// applied view below, not the last published summary, for visibility.
    pub cutoff: i64,
    pub visible_messages: Option<messages::Visibility>,
    /// The summaries that the applied view shows in full, by sequence; not
    /// those of an unconfirmed view.
    pub visible_summaries: Vec<i64>,
    /// The memory text the model's view shows in full, by memory id. A
    /// memory whose current text it shows is left out of the results.
    pub seen: &'a BTreeMap<i64, String>,
    pub memory_enabled: bool,
    pub git_commits_enabled: bool,
    /// Whether the project folder holds a git repository.
    pub git_repository: Option<bool>,
    /// The query's embedding, when the session has an embedding provider and
    /// the endpoint answered.
    pub semantic: Option<sources::Semantic<'a>>,
}

impl<'a> Scope<'a> {
    /// Whose memories the search reads: the project's and the workspace's.
    fn memory_owners(&self) -> MemoryOwners<'_> {
        MemoryOwners {
            project: self
                .project
                .filter(|id| !crate::memory_levels::is_reserved_project_key(id)),
            workspace: self.workspace,
            agent: self.agent,
            reader: &self.memory_reader,
        }
    }
}

/// What a [`Scope`] names, owned, so a search can run on a blocking thread.
/// The query's embedding is kept apart and lent to [`OwnedScope::scope`].
#[derive(Clone, Debug)]
pub struct OwnedScope {
    pub harness: String,
    pub session: String,
    pub project: Option<String>,
    pub workspace: Option<String>,
    pub agent: Option<String>,
    memory_reader: MemoryReader,
    pub cutoff: i64,
    pub visible_messages: Option<messages::Visibility>,
    /// The summaries that the applied view shows in full, by sequence.
    pub visible_summaries: Vec<i64>,
    pub seen: BTreeMap<i64, String>,
    pub memory_enabled: bool,
    pub git_commits_enabled: bool,
    pub git_repository: Option<bool>,
}

impl OwnedScope {
    /// A copy of everything `scope` names but its embedding.
    pub fn of(scope: &Scope) -> Self {
        Self {
            harness: scope.harness.to_owned(),
            session: scope.session.to_owned(),
            project: scope.project.map(str::to_owned),
            workspace: scope.workspace.map(str::to_owned),
            agent: scope.agent.map(str::to_owned),
            memory_reader: scope.memory_reader.clone(),
            cutoff: scope.cutoff,
            visible_messages: scope.visible_messages.clone(),
            visible_summaries: scope.visible_summaries.clone(),
            seen: scope.seen.clone(),
            memory_enabled: scope.memory_enabled,
            git_commits_enabled: scope.git_commits_enabled,
            git_repository: scope.git_repository,
        }
    }

    /// The scope this names, with `semantic` as its query embedding.
    pub fn scope<'a>(&'a self, semantic: Option<sources::Semantic<'a>>) -> Scope<'a> {
        Scope {
            harness: &self.harness,
            session: &self.session,
            project: self.project.as_deref(),
            workspace: self.workspace.as_deref(),
            agent: self.agent.as_deref(),
            memory_reader: self.memory_reader.clone(),
            cutoff: self.cutoff,
            visible_messages: self.visible_messages.clone(),
            visible_summaries: self.visible_summaries.clone(),
            seen: &self.seen,
            memory_enabled: self.memory_enabled,
            git_commits_enabled: self.git_commits_enabled,
            git_repository: self.git_repository,
            semantic,
        }
    }
}

/// One search result, from whichever lane found it.
#[derive(Clone, Debug, PartialEq)]
pub enum Hit {
    Memory(MemoryHit),
    Message(MessageHit),
    Chunk(ChunkHit),
    Commit(CommitHit),
    Primer(PrimerHit),
    Note(NoteHit),
}

impl Hit {
    pub fn score(&self) -> f64 {
        match self {
            Hit::Memory(hit) => hit.score,
            Hit::Message(hit) => hit.score,
            Hit::Chunk(hit) => hit.score,
            Hit::Commit(hit) => hit.score,
            Hit::Primer(hit) => hit.score,
            Hit::Note(hit) => hit.score,
        }
    }

    fn boosted(&self) -> f64 {
        self.score()
            * match self {
                Hit::Memory(_) => MEMORY_BOOST,
                Hit::Message(_) | Hit::Chunk(_) => MESSAGE_BOOST,
                Hit::Commit(_) => GIT_COMMIT_BOOST,
                Hit::Primer(_) => PRIMER_BOOST,
                Hit::Note(_) => 1.0,
            }
    }
}

/// Best boosted score first. Hits with the same score are ordered by source
/// (memories, messages, summaries, commits, primers, notes) and then by that
/// source's own order.
///
/// This must be a total order: every pair of different hits compares the same
/// way from both sides, and "equal" only ever means the same position. The
/// standard sort panics when it notices a comparison that is not one, and an
/// earlier version, which called hits of different sources equal while
/// ordering each source inside itself, could contradict itself on three hits
/// with one score.
fn compare(left: &Hit, right: &Hit) -> std::cmp::Ordering {
    use std::cmp::Ordering::Equal;
    fn source(hit: &Hit) -> u8 {
        match hit {
            Hit::Memory(_) => 0,
            Hit::Message(_) => 1,
            Hit::Chunk(_) => 2,
            Hit::Commit(_) => 3,
            Hit::Primer(_) => 4,
            Hit::Note(_) => 5,
        }
    }
    let by_score = right.boosted().total_cmp(&left.boosted());
    if by_score != Equal {
        return by_score;
    }
    match (left, right) {
        (Hit::Memory(left), Hit::Memory(right)) => left.id.cmp(&right.id),
        (Hit::Message(left), Hit::Message(right)) => left.number.cmp(&right.number),
        (Hit::Chunk(left), Hit::Chunk(right)) => left.start.cmp(&right.start),
        (Hit::Commit(left), Hit::Commit(right)) => right.committed_at.cmp(&left.committed_at),
        (Hit::Primer(left), Hit::Primer(right)) => right
            .support
            .cmp(&left.support)
            .then(left.id.cmp(&right.id)),
        (Hit::Note(left), Hit::Note(right)) => right
            .created_at
            .cmp(&left.created_at)
            .then(left.id.cmp(&right.id)),
        _ => source(left).cmp(&source(right)),
    }
}

#[derive(Default)]
struct Diagnostics {
    history_window_full: bool,
    message_index_ambiguous: bool,
    unreadable_messages: Option<String>,
    /// Memories the search found that the head already shows, by id, with
    /// the level whose block shows each.
    suppressed_visible: Vec<(i64, MemoryLevel)>,
    visible_history: Vec<ChunkHit>,
    live_message_matches: u64,
    visibility_from_view: bool,
    no_git_repository: bool,
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as i64)
}

fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let yoe = year.rem_euclid(400);
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn days_in_month(year: i64, month: i64) -> i64 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        _ if (year % 4 == 0 && year % 100 != 0) || year % 400 == 0 => 29,
        _ => 28,
    }
}

/// A `from` or `to` bound: `YYYY-MM-DD` (the whole UTC day) or a full ISO
/// datetime with a zone.
fn parse_date(value: &str, field: &str) -> Result<i64, String> {
    let invalid =
        || format!("Error: Invalid '{field}' date; use YYYY-MM-DD or a full ISO datetime.");
    let trimmed = value.trim();
    let bytes = trimmed.as_bytes();
    let digits = |range: std::ops::Range<usize>| -> Option<i64> {
        let slice = trimmed.get(range)?;
        slice
            .bytes()
            .all(|byte| byte.is_ascii_digit())
            .then(|| slice.parse().ok())?
    };
    let date = (bytes.len() >= 10 && bytes[4] == b'-' && bytes[7] == b'-')
        .then(|| Some((digits(0..4)?, digits(5..7)?, digits(8..10)?)))
        .flatten();
    let Some((year, month, day)) = date else {
        return Err(invalid());
    };
    if !(1..=12).contains(&month) || day < 1 || day > days_in_month(year, month) {
        return Err(invalid());
    }
    let start = days_from_civil(year, month, day) * 86_400_000;
    if bytes.len() == 10 {
        return Ok(if field == "to" {
            start + 86_400_000 - 1
        } else {
            start
        });
    }
    // A full datetime: `THH:MM[:SS[.fff]]` then `Z` or `±HH:MM`.
    let rest = &trimmed[10..];
    let Some(time) = rest.strip_prefix('T') else {
        return Err(invalid());
    };
    let (clock, offset_ms) = if let Some(clock) = time.strip_suffix('Z') {
        (clock, 0)
    } else if time.len() > 6 && matches!(time.as_bytes()[time.len() - 6], b'+' | b'-') {
        let (clock, zone) = time.split_at(time.len() - 6);
        let sign = if zone.starts_with('-') { -1 } else { 1 };
        // The zone is cut by bytes, and text that isn't a zone can have a
        // character across a cut.
        let part = |range: std::ops::Range<usize>| -> Option<i64> { zone.get(range)?.parse().ok() };
        let (Some(hours), Some(":"), Some(minutes)) = (part(1..3), zone.get(3..4), part(4..6))
        else {
            return Err(invalid());
        };
        (clock, sign * (hours * 3_600_000 + minutes * 60_000))
    } else {
        return Err(invalid());
    };
    let mut fields = clock.splitn(3, ':');
    let hours: i64 = fields
        .next()
        .and_then(|v| v.parse().ok())
        .ok_or_else(invalid)?;
    let minutes: i64 = fields
        .next()
        .and_then(|v| v.parse().ok())
        .ok_or_else(invalid)?;
    let seconds: f64 = fields
        .next()
        .map_or(Ok(0.0), |v| v.parse())
        .map_err(|_| invalid())?;
    if hours > 23 || minutes > 59 || !(0.0..60.0).contains(&seconds) {
        return Err(invalid());
    }
    Ok(start + hours * 3_600_000 + minutes * 60_000 + (seconds * 1000.0) as i64 - offset_ms)
}

fn date_range(input: &Value) -> Result<Option<DateRange>, String> {
    let from = input.get("from").and_then(Value::as_str);
    let to = input.get("to").and_then(Value::as_str);
    if from.is_none() && to.is_none() {
        return Ok(None);
    }
    let from = from.map(|value| parse_date(value, "from")).transpose()?;
    let to = to.map(|value| parse_date(value, "to")).transpose()?;
    if let (Some(from), Some(to)) = (from, to) {
        if from > to {
            return Err("Error: Invalid date range; 'from' must be on or before 'to'.".into());
        }
    }
    Ok(Some(DateRange {
        from: from.unwrap_or(i64::MIN),
        to: to.unwrap_or(i64::MAX),
    }))
}

/// A query that is only memory ids: one to five tokens of digits, each
/// optionally after `#`.
fn id_query(query: &str) -> Option<Vec<i64>> {
    let tokens: Vec<&str> = query
        .split(|ch: char| ch.is_whitespace() || ch == ',')
        .filter(|token| !token.is_empty())
        .collect();
    if tokens.is_empty() || tokens.len() > ID_QUERY_MAX_TOKENS {
        return None;
    }
    tokens
        .iter()
        .map(|token| {
            let digits = token.strip_prefix('#').unwrap_or(token);
            if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
                return None;
            }
            digits.parse::<i64>().ok().filter(|id| *id > 0)
        })
        .collect()
}

fn age(at: i64, now: i64) -> String {
    let elapsed = now - at;
    if elapsed < 0 {
        return "future".into();
    }
    let days = elapsed / 86_400_000;
    match days {
        0 => "today".into(),
        1 => "1d ago".into(),
        2..=29 => format!("{days}d ago"),
        _ if days / 30 == 1 => "1mo ago".into(),
        _ if days / 30 < 12 => format!("{}mo ago", days / 30),
        _ if days / 365 == 1 => "1y ago".into(),
        _ => format!("{}y ago", days / 365),
    }
}

fn format_hit(hit: &Hit, index: usize, session: &str, now: i64) -> String {
    match hit {
        Hit::Memory(hit) => format!(
            "[{index}] [memory] score={:.2} id={} category={}{} match={}\n{}",
            hit.score,
            hit.id,
            hit.category,
            // A project hit has no level part, so its line reads as it did
            // before workspace memories were searched.
            match hit.level {
                MemoryLevel::Project => "",
                MemoryLevel::Workspace => " level=workspace",
                MemoryLevel::Agent => " level=agent",
            },
            hit.match_type,
            hit.content
        ),
        Hit::Commit(hit) => format!(
            "[{index}] [git_commit] score={:.2} sha={} {} match={}\n{}",
            hit.score,
            hit.short_sha,
            age(hit.committed_at, now),
            hit.match_type,
            hit.content
        ),
        Hit::Primer(hit) => format!(
            "[{index}] [primer] score={:.2} id={} support={} match={}\n{}",
            hit.score, hit.id, hit.support, hit.match_type, hit.content
        ),
        Hit::Note(hit) => {
            let anchor = match (hit.anchor_ordinal, hit.session_id.as_deref()) {
                (Some(anchor), Some(owner)) if owner == session => format!(" @msg {anchor}"),
                _ => String::new(),
            };
            format!(
                "[{index}] [note] score={:.2} id=#{} status={} {}{anchor}\n{}",
                hit.score,
                hit.id,
                hit.status,
                age(hit.created_at, now),
                hit.content
            )
        }
        Hit::Chunk(hit) if hit.detached() => format!(
            "[{index}] [message] score={:.2} compartment_id={} match={} title={}\n{}\nIts messages aren't in this chat.",
            hit.score,
            hit.compartment_id,
            hit.match_type,
            hit.title,
            hit.snippet.as_deref().unwrap_or(&hit.title),
        ),
        Hit::Chunk(hit) => format!(
            "[{index}] [message] score={:.2} compartment_id={} range={}-{} match={} title={}\n{}",
            hit.score,
            hit.compartment_id,
            hit.start,
            hit.end,
            hit.match_type,
            hit.title,
            match &hit.snippet {
                Some(snippet) => format!("Snippet: {snippet}"),
                None => text::preview(&hit.title),
            }
        ),
        Hit::Message(hit) => format!(
            "[{index}] [message] score={:.2} ordinal={} range={}-{} role={}\n{}",
            hit.score,
            hit.number,
            (hit.number - 3).max(1),
            hit.number + 3,
            hit.role,
            hit.content
        ),
    }
}

fn diagnostic_lines(hits: &[Hit], diagnostics: &Diagnostics) -> Vec<String> {
    let mut lines = Vec::new();
    if diagnostics.message_index_ambiguous {
        lines.push("Message history: older messages can't be searched for this chat because the index has another harness's rows under the same chat id.".into());
    }
    let visible = &diagnostics.suppressed_visible;
    if !visible.is_empty() {
        let count = visible.len();
        let noun = if count == 1 { "match" } else { "matches" };
        let ids = visible
            .iter()
            .map(|(id, _)| id.to_string())
            .collect::<Vec<_>>()
            .join(", ");
        // The head shows each level's memories in its own block.
        let shown_in = |level: MemoryLevel| visible.iter().any(|(_, shown)| *shown == level);
        let block = match (
            shown_in(MemoryLevel::Project),
            shown_in(MemoryLevel::Workspace),
            shown_in(MemoryLevel::Agent),
        ) {
            (_, true, true) => "workspace-memory and agent-memory blocks",
            (_, false, true) => "agent-memory block",
            (true, true, false) => "project-memory and workspace-memory blocks",
            (false, true, false) => "workspace-memory block",
            _ => "project-memory block",
        };
        if hits.iter().any(|hit| matches!(hit, Hit::Memory(_))) {
            lines.push(format!(
                "Memories: {count} additional {noun} suppressed because {} already visible in your {block} (ids {ids}).",
                if count == 1 { "it is" } else { "they are" }
            ));
        } else {
            lines.push(format!(
                "Memories: {count} {noun} found, all already visible in your {block} (ids {ids})."
            ));
        }
    }
    if diagnostics.live_message_matches > 0 {
        let count = diagnostics.live_message_matches;
        lines.push(format!(
            "Message history: {count} raw-message {} {} (already in your context).",
            if count == 1 {
                "match is"
            } else {
                "matches are"
            },
            if diagnostics.visibility_from_view {
                "visible in the applied view"
            } else {
                "newer than the last compartment boundary"
            }
        ));
    }
    if diagnostics.no_git_repository {
        lines.push(
            "Git commits: no git repository — commit search unavailable for this project.".into(),
        );
    }
    lines
}

/// The line that tells the agent which messages a search can't reach.
fn unreadable_messages(gaps: &[mc_db::search_gaps::Gap]) -> Option<String> {
    use mc_base::number_text::with_commas;

    let mut ranges: Vec<(u64, u64)> = Vec::new();
    for gap in gaps {
        match ranges.last_mut() {
            Some((_, through)) if through.checked_add(1) == Some(gap.first) => {
                *through = gap.through;
            }
            _ => ranges.push((gap.first, gap.through)),
        }
    }
    let noun = match ranges.as_slice() {
        [(first, through)] if first == through => "Message",
        _ => "Messages",
    };
    let names = ranges
        .into_iter()
        .map(|(first, through)| {
            if first == through {
                with_commas(first)
            } else {
                format!("{} to {}", with_commas(first), with_commas(through))
            }
        })
        .collect::<Vec<_>>();
    (!names.is_empty()).then(|| format!(
        "{noun} {} of this chat can't be searched on this computer, because their stored copy can't be read.",
        names.join("; ")
    ))
}

fn format_results(
    query: &str,
    hits: &[Hit],
    session: &str,
    diagnostics: &Diagnostics,
    notices: &str,
) -> (String, usize) {
    let lines = diagnostic_lines(hits, diagnostics);
    let unreadable = diagnostics.unreadable_messages.as_deref();
    let history = |shown: &[Hit]| {
        use std::fmt::Write as _;
        let mut lines = String::new();
        for summary in &diagnostics.visible_history {
            if shown.iter().any(|hit| match hit {
                Hit::Message(message) => (summary.start..=summary.end).contains(&message.number),
                Hit::Chunk(chunk) => chunk.compartment_id == summary.compartment_id,
                _ => false,
            }) {
                continue;
            }
            let title = text::preview_within(&text::collapse_whitespace(&summary.title), 160);
            if summary.detached() {
                let _ = write!(lines, "\n\nAlready in your history above: \"{title}\".");
            } else {
                let (start, end) = (summary.start, summary.end);
                let _ = write!(lines, "\n\nAlready in your history above: {start}-{end} \"{title}\"; ctx_expand(start={start}, end={end}) opens the messages behind it.");
            }
        }
        lines
    };
    if hits.is_empty() {
        if !lines.is_empty() || unreadable.is_some() || !diagnostics.visible_history.is_empty() {
            let history = history(&[]);
            let render = |query: &str| {
                let remarks = unreadable
                    .into_iter()
                    .chain(lines.iter().map(String::as_str))
                    .collect::<Vec<_>>()
                    .join("\n");
                let details = if remarks.is_empty() {
                    String::new()
                } else {
                    format!("\n\n{remarks}")
                };
                format!("No hidden results found for \"{query}\".{details}{notices}{history}")
            };
            let page = render(query);
            let page = if (unreadable.is_some() || !history.is_empty())
                && !crate::tool_output::fits(&page)
            {
                render(&text::preview(query))
            } else {
                page
            };
            return (crate::tool_output::bounded(page), 0);
        }
        return (crate::tool_output::bounded(format!(
            "No results found for \"{query}\" across notes, memories, primers, git commits, or message history.{notices}"
        )), 0);
    }
    let now = now_ms();
    let rows: Vec<String> = hits
        .iter()
        .enumerate()
        .map(|(index, hit)| format_hit(hit, index + 1, session, now))
        .collect();
    let render = |count: usize, query: &str, diagnostics: bool| {
        let mut parts: Vec<&str> = rows[..count].iter().map(String::as_str).collect();
        parts.extend(unreadable);
        let diagnostic = lines.join("\n");
        if diagnostics && !lines.is_empty() {
            parts.push(&diagnostic);
        }
        let shown = &hits[..count];
        if shown.iter().any(|hit| matches!(hit, Hit::Message(_))) {
            parts.push("Use ctx_expand(start, end) with the range from any message result above to read the conversation context.");
        }
        if shown.iter().any(|hit| {
            matches!(hit, Hit::Note(note) if note.anchor_ordinal.is_some() && note.session_id.as_deref() == Some(session))
        }) {
            parts.push("Use ctx_expand(start=N-10, end=N) around any note @msg anchor above to read the surrounding conversation context.");
        }
        let remaining = hits.len() - count;
        let continuation = format!("{remaining} result(s) left out to fit the reply. Narrow the query, set from/to, or lower limit.");
        if remaining > 0 {
            parts.push(&continuation);
        }
        format!(
            "Found {} result{} for \"{query}\":\n\n{}{notices}{}",
            hits.len(),
            if hits.len() == 1 { "" } else { "s" },
            parts.join("\n\n"),
            history(shown),
        )
    };
    for count in (1..=hits.len()).rev() {
        let page = render(count, query, true);
        if crate::tool_output::fits(&page) {
            return (page, count);
        }
    }
    // The query echo or suppressed-hit diagnostics can themselves be large.
    let page = render(0, query, true);
    if crate::tool_output::fits(&page) {
        return (page, 0);
    }
    let brief = text::preview(query);
    for count in (0..=hits.len()).rev() {
        let page = render(count, &brief, false);
        if crate::tool_output::fits(&page) {
            return (page, count);
        }
    }
    // Notices are normally short, but may quote a remote rerank failure.
    (crate::tool_output::bounded(render(0, &brief, false)), 0)
}

/// Memories by id, in the order asked, leaving out ones the model sees.
/// `None` when no id names a current memory `owners` own.
fn memories_by_id(
    conn: &Connection,
    owners: MemoryOwners<'_>,
    ids: &[i64],
    limit: usize,
    seen: &BTreeMap<i64, String>,
    dates: Option<DateRange>,
    diagnostics: &mut Diagnostics,
) -> Option<Vec<Hit>> {
    let memories = sources::searchable_memories_named(conn, owners, ids).unwrap_or_default();
    let mut hits = Vec::new();
    let mut suppressed = BTreeMap::new();
    for id in ids {
        let Some(memory) = memories
            .get(id)
            .filter(|memory| dates.is_none_or(|dates| dates.contains(memory.created_at)))
        else {
            continue;
        };
        if memory.shown_in(seen) {
            suppressed.insert(*id, memory.level);
            continue;
        }
        let rank = hits.len();
        hits.push(Hit::Memory(MemoryHit {
            id: memory.id,
            level: memory.level,
            category: memory.category.clone(),
            content: memory.preview(),
            hint_content: memory.content.clone(),
            score: 1.0 - rank as f64 * 0.01,
            match_type: "fts",
        }));
        if hits.len() >= limit {
            break;
        }
    }
    diagnostics.suppressed_visible = suppressed.into_iter().collect();
    (!hits.is_empty()).then_some(hits)
}

/// A call's arguments, checked.
struct Request<'a> {
    query: &'a str,
    dates: Option<DateRange>,
    tool_limit: usize,
    history_depth: Option<usize>,
    /// The sources asked for; `None` means all.
    requested: Option<Vec<String>>,
}

impl Request<'_> {
    fn active(&self, source: &str) -> bool {
        self.requested
            .as_ref()
            .is_none_or(|list| list.iter().any(|known| known == source))
    }

    fn limit(&self) -> usize {
        self.tool_limit.clamp(1, MAX_LIMIT)
    }

    fn tier(&self) -> usize {
        (self.limit() * 3).max(DEFAULT_LIMIT)
    }

    fn history_tier(&self) -> usize {
        self.history_depth.unwrap_or_else(|| self.tier())
    }
}

fn parse(input: &Value) -> Result<Request<'_>, String> {
    let query = input
        .get("query")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if query.is_empty() {
        return Err("Error: 'query' is required.".into());
    }
    let dates = date_range(input)?;
    let tool_limit = match input.get("limit").and_then(Value::as_f64) {
        Some(limit) if limit.is_finite() && limit != 0.0 => (limit.floor() as i64).max(1) as usize,
        _ => DEFAULT_LIMIT,
    };
    let requested = input
        .get("sources")
        .and_then(Value::as_array)
        .and_then(|list| {
            if list.is_empty() {
                return None;
            }
            let mut seen: Vec<String> = Vec::new();
            for source in list.iter().filter_map(Value::as_str) {
                if SOURCES.contains(&source) && !seen.iter().any(|known| known == source) {
                    seen.push(source.to_owned());
                }
            }
            Some(seen)
        });
    Ok(Request {
        history_depth: None,
        query,
        dates,
        tool_limit,
        requested,
    })
}

/// Whether [`by_ids`] has anything to say to this call: its query is made only
/// of memory ids, or its arguments are refused.
pub fn may_answer_by_ids(input: &Value) -> bool {
    !parse(input).is_ok_and(|request| id_query(request.query).is_none())
}

/// The answer to a query made only of memory ids, or `None` when the query
/// is not one or names no current memory; then the full search runs.
pub fn by_ids(conn: &Connection, scope: &Scope, input: &Value) -> Option<Result<String, String>> {
    by_ids_shown(conn, scope, input).map(|answer| answer.map(|(text, _)| text))
}

/// [`by_ids`], with the memories the answer shows when their numbers meant
/// something else before the chat moved here. Such a number is answered with
/// every memory it can mean. The caller forgets the old meaning of what was
/// shown ([`moved_numbers::shown`]), because this only reads.
pub fn by_ids_shown(
    conn: &Connection,
    scope: &Scope,
    input: &Value,
) -> Option<Result<(String, Vec<i64>), String>> {
    let request = match parse(input) {
        Ok(request) => request,
        Err(error) => return Some(Err(error)),
    };
    if !scope.memory_enabled {
        return None;
    }
    let asked = id_query(request.query)?;
    let owners = Some(scope.memory_owners()).filter(MemoryOwners::any)?;
    let old = match moved_numbers::load(conn, scope.harness, scope.session) {
        Ok(old) => old,
        Err(error) => return Some(Err(error.to_string())),
    };
    let (ids, before) = match &old {
        None => (asked, Vec::new()),
        Some(old) => {
            let known = |ids: &[i64]| {
                sources::searchable_memories_named(conn, owners, ids)
                    .unwrap_or_default()
                    .into_keys()
                    .collect()
            };
            match moved_numbers::searched(conn, old, &asked, known) {
                Ok(named) => named,
                Err(error) => return Some(Err(error.to_string())),
            }
        }
    };
    let mut diagnostics = Diagnostics::default();
    let limit = request.tool_limit.max(ids.len());
    let found = memories_by_id(
        conn,
        owners,
        &ids,
        limit,
        scope.seen,
        request.dates,
        &mut diagnostics,
    );
    let before = before.join("\n");
    if found.is_none() && diagnostics.suppressed_visible.is_empty() {
        return (!before.is_empty()).then(|| Ok((before, Vec::new())));
    }
    let hits = found.unwrap_or_default();
    let notices = if before.is_empty() {
        before
    } else {
        format!("\n\n{before}")
    };
    let (text, count) = format_results(request.query, &hits, scope.session, &diagnostics, &notices);
    let shown = if old.is_some() {
        shown_memories(&hits[..count])
    } else {
        Vec::new()
    };
    Some(Ok((text, shown)))
}

fn shown_memories(hits: &[Hit]) -> Vec<i64> {
    hits.iter()
        .filter_map(|hit| match hit {
            Hit::Memory(memory) => Some(memory.id),
            _ => None,
        })
        .collect()
}

/// Whether a lane the call runs scores by meaning, so the query is worth
/// embedding. Invalid arguments need none: [`run`] refuses them.
pub fn needs_embedding(input: &Value, memory_enabled: bool, git_commits_enabled: bool) -> bool {
    parse(input).is_ok_and(|request| {
        request.active("message")
            || (memory_enabled && (request.active("memory") || request.active("primer")))
            || (git_commits_enabled && request.active("git_commit"))
    })
}

/// Whether this explicit search asks for messages as a source.
pub fn searches_messages(input: &Value) -> bool {
    parse(input).is_ok_and(|request| request.active("message"))
}

/// A failed embedding matters only when a requested meaning lane could read
/// this scope. The message lane needs a project to search summary chunks.
pub fn wants_meaning(input: &Value, scope: &OwnedScope) -> bool {
    parse(input).is_ok_and(|request| {
        id_query(request.query).is_none()
            && ((scope.project.is_some()
                && (request.active("message")
                    || (scope.memory_enabled && request.active("primer"))
                    || (scope.git_commits_enabled && request.active("git_commit"))))
                || (scope.memory_enabled
                    && (scope.project.is_some()
                        || scope.workspace.is_some()
                        || scope.agent.is_some())
                    && request.active("memory")))
    })
}

/// Fuse the message lane with the summary lane by reciprocal rank, as the
/// plugin does: a message inside a summary's range adds its rank to that
/// summary and lends it its text as the snippet, instead of being listed on
/// its own. Fusion only orders and trims; each hit keeps its own score.
fn fuse_history(
    messages: Vec<MessageHit>,
    words: &[ChunkHit],
    chunks: Vec<ChunkHit>,
    limit: usize,
) -> Vec<Hit> {
    if chunks.is_empty() && words.is_empty() {
        return messages.into_iter().map(Hit::Message).collect();
    }
    if messages.is_empty() && words.is_empty() {
        return chunks.into_iter().map(Hit::Chunk).collect();
    }
    struct Fused {
        hit: Hit,
        score: f64,
        tie: i64,
        snippet_score: f64,
    }
    let mut fused: Vec<(String, Fused)> = Vec::new();
    fn add(fused: &mut Vec<(String, Fused)>, key: String, hit: Hit, score: f64, tie: i64) -> usize {
        if let Some(at) = fused.iter().position(|(known, _)| *known == key) {
            fused[at].1.score += score;
            return at;
        }
        fused.push((
            key,
            Fused {
                hit,
                score,
                tie,
                snippet_score: -1.0,
            },
        ));
        fused.len() - 1
    }
    for lane in [words, &chunks] {
        for (rank, chunk) in lane.iter().enumerate() {
            add(
                &mut fused,
                format!("compartment:{}", chunk.compartment_id),
                Hit::Chunk(chunk.clone()),
                1.0 / (RRF_K + rank as f64),
                chunk.start,
            );
        }
    }
    let mut counted = BTreeSet::new();
    for (rank, message) in messages.into_iter().enumerate() {
        let contribution = 1.0 / (RRF_K + rank as f64);
        let containing = words.iter().chain(&chunks).find(|chunk| {
            !chunk.detached() && message.number >= chunk.start && message.number <= chunk.end
        });
        let Some(chunk) = containing else {
            let (key, tie) = (format!("message:{}", message.message_id), message.number);
            add(&mut fused, key, Hit::Message(message), contribution, tie);
            continue;
        };
        let at = add(
            &mut fused,
            format!("compartment:{}", chunk.compartment_id),
            Hit::Chunk(chunk.clone()),
            if words.is_empty() || counted.insert(chunk.compartment_id) {
                contribution
            } else {
                0.0
            },
            chunk.start,
        );
        let entry = &mut fused[at].1;
        if message.score > entry.snippet_score {
            if let Hit::Chunk(hit) = &mut entry.hit {
                entry.snippet_score = message.score;
                hit.match_type = "hybrid";
                hit.snippet = Some(message.content);
            }
        }
    }
    let mut ranked: Vec<Fused> = fused.into_iter().map(|(_, entry)| entry).collect();
    ranked.sort_by(|left, right| {
        right
            .score
            .partial_cmp(&left.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(left.tie.cmp(&right.tie))
    });
    ranked.truncate(limit);
    ranked.into_iter().map(|entry| entry.hit).collect()
}

/// How the message lane reached the session's rows, for a slow call's log
/// line ([`crate::tool_timing`]). `partly` means the session's rows the
/// rowid map lacks were screened in by their rowids; `scan` means proving
/// which rows are mapped read the whole store's rowid map first.
fn reach_detail(reach: &messages::Reach, scanned: bool) -> &'static str {
    match (reach, scanned) {
        (messages::Reach::Nothing, _) => "nothing",
        (messages::Reach::Mapped | messages::Reach::Paired, false) => "mapped",
        (messages::Reach::Mapped | messages::Reach::Paired, true) => "mapped,scan",
        (messages::Reach::Partly(_), false) => "partly",
        (messages::Reach::Partly(_), true) => "partly,scan",
        (messages::Reach::Unmapped, false) => "unmapped",
        (messages::Reach::Unmapped, true) => "unmapped,scan",
    }
}

/// How many literal probes the message lane read besides the query, each a
/// full-text read of its own, for a slow call's log line.
fn probes_detail(count: usize) -> &'static str {
    match count {
        0 => "",
        1 => "probes:1",
        2 => "probes:2",
        3 => "probes:3",
        4 => "probes:4",
        _ => "probes:5+",
    }
}

/// The word half of the message lane, read without the query vector.
pub struct MessageWords {
    name: MessageName,
    reranked: bool,
    live_message_matches: u64,
    found: Vec<MessageHit>,
    deeper: Vec<MessageHit>,
    summaries: summary_words::SummaryRanks,
}

/// Resolve the optional word read after the other lanes have run. `None`
/// means it couldn't finish and the ordinary read must supply the words.
pub type AwaitMessageWords =
    Box<dyn FnOnce(&mut crate::tool_timing::Stamps) -> Option<MessageWords> + Send>;

/// Read the word half of an explicit search on its own snapshot. Pass it
/// only to the same search (same scope and input) in [`prepare_stamped`].
pub fn read_message_words(
    conn: &Connection,
    coverage: &mut messages::Coverage,
    scope: &Scope,
    input: &Value,
    reranked: bool,
    stamps: &mut crate::tool_timing::Stamps,
) -> Result<MessageWords, String> {
    let request = parse(input)?;
    let probes = text::literal_probes(request.query);
    let wanted = messages::Query {
        text: request.query,
        limit: request.history_tier(),
        probes: &probes,
        dates: request.dates,
        visible: None,
    };
    let name = message_name(conn, coverage, scope)?;
    read_words(
        conn,
        coverage,
        scope,
        &wanted,
        name,
        true,
        reranked,
        stamps,
        &|| Ok(()),
    )
}

#[derive(Clone, PartialEq, Eq)]
enum MessageName {
    Stored(StorageName),
    LeftBehind,
    Ambiguous,
}

impl MessageName {
    fn storage(&self) -> Option<&StorageName> {
        match self {
            Self::Stored(name) => Some(name),
            _ => None,
        }
    }
}

fn message_name(
    conn: &Connection,
    coverage: &messages::Coverage,
    scope: &Scope,
) -> Result<MessageName, String> {
    // The chat's messages may be stored under an earlier name of it. A
    // name the chat left has no messages of its own.
    let read = || -> rusqlite::Result<_> {
        let Some(name) = storage_of(conn, scope.harness, scope.session)? else {
            return Ok(MessageName::LeftBehind);
        };
        let owner = messages::index_owner(conn, name.chat())?;
        if messages::other_owner(conn, scope.harness, &name, owner.as_deref())?
            || coverage.mixed_owners(&name, || messages::mixed_sources(conn, &name))?
        {
            return Ok(MessageName::Ambiguous);
        }
        Ok(MessageName::Stored(name))
    };
    read().map_err(|error| format!("Error: could not read the message index: {error}"))
}

fn lane_tier(tier: usize, reranked: bool) -> usize {
    if reranked {
        tier.max(rerank::LANE_LIMIT)
    } else {
        tier
    }
}

#[allow(clippy::too_many_arguments)]
fn read_words(
    conn: &Connection,
    coverage: &mut messages::Coverage,
    scope: &Scope,
    wanted: &messages::Query,
    name: MessageName,
    explicit: bool,
    reranked: bool,
    stamps: &mut crate::tool_timing::Stamps,
    go_on: &impl Fn() -> Result<(), String>,
) -> Result<MessageWords, String> {
    let scans = coverage.scans();
    let reach = name.storage().map_or(messages::Reach::Nothing, |name| {
        messages::reach(conn, coverage, name, wanted.dates)
    });
    stamps.mark_detail(
        "message_reach",
        reach_detail(&reach, coverage.scans() > scans),
    );
    go_on()?;
    let live_message_matches = if explicit {
        let count = name.storage().map_or(0, |name| {
            if let Some(view) = &scope.visible_messages {
                return messages::count_visible_matches(
                    conn,
                    name.id(),
                    wanted.text,
                    wanted.dates,
                    &reach,
                    view,
                );
            }
            messages::count_live_matches(
                conn,
                name.id(),
                wanted.text,
                scope.cutoff,
                wanted.dates,
                wanted.visible,
                &reach,
            )
        });
        stamps.mark("message_count");
        count
    } else {
        0
    };
    // The baseline keeps its own ranking: the rerank gathers both depths
    // from the same reads, rather than replacing the baseline with its pool.
    let depths: &[usize] = if reranked {
        &[wanted.limit, RERANK_MESSAGE_DEPTH]
    } else {
        &[wanted.limit]
    };
    let mut hits = name
        .storage()
        .map(|name| {
            messages::search_with_visibility(
                conn,
                name,
                wanted,
                depths,
                scope.cutoff,
                explicit,
                &reach,
                None,
                scope.visible_messages.as_ref(),
            )
        })
        .unwrap_or_default()
        .into_iter();
    stamps.mark_detail("message_fts", probes_detail(wanted.probes.len()));
    go_on()?;
    let summaries = if explicit {
        let hits = summary_words::search(
            conn,
            scope,
            name.storage(),
            wanted.text,
            wanted.dates,
            lane_tier(wanted.limit, reranked),
        );
        stamps.mark("summary_fts");
        go_on()?;
        hits
    } else {
        summary_words::SummaryRanks::default()
    };
    Ok(MessageWords {
        name,
        reranked,
        live_message_matches,
        found: hits.next().unwrap_or_default(),
        deeper: hits.next().unwrap_or_default(),
        summaries,
    })
}

/// Every lane the request asks for, scored, ranked and cut to the request's
/// limit. An explicit search also uses literal probes and a relaxed query
/// for messages, and counts live matches for the reply; an automatic one
/// does neither. Each lane that runs stamps its end in `stamps`. Once `cut`
/// says that the search was cut short, no further lane starts and the lanes
/// read so far are dropped with an error.
#[allow(clippy::too_many_arguments)]
fn collect(
    conn: &Connection,
    coverage: &mut messages::Coverage,
    scope: &Scope,
    request: &Request,
    explicit: bool,
    diagnostics: &mut Diagnostics,
    mut lanes: Option<&mut rerank::Lanes>,
    ahead: Option<AwaitMessageWords>,
    stamps: &mut crate::tool_timing::Stamps,
    cut: &dyn Fn() -> bool,
) -> Result<Vec<Hit>, String> {
    // A lane skips a read that fails, an interrupted one too, so the end of
    // a lane doesn't tell whether it is complete.
    let go_on = || {
        if cut() {
            Err("Error: the search was cut short.".to_owned())
        } else {
            Ok(())
        }
    };
    let (query, dates) = (request.query, request.dates);
    let active = |source: &str| request.active(source);
    let project = scope.project;
    let owners = scope.memory_owners();
    go_on()?;
    let limit = request.limit();
    let tier = request.tier();
    let history_tier = request.history_tier();
    let probes = if explicit {
        text::literal_probes(query)
    } else {
        Vec::new()
    };
    let wanted = messages::Query {
        text: query,
        limit: history_tier,
        probes: &probes,
        dates,
        visible: None,
    };
    if active("git_commit") && scope.git_repository == Some(false) {
        diagnostics.no_git_repository = true;
    }
    // A rerank fuses at least the plugin's lane depth from each source.
    let reranked = lanes.is_some();
    let lane_tier = lane_tier(tier, reranked);
    let mut hits: Vec<Hit> = Vec::new();
    if owners.any() && active("memory") && scope.memory_enabled {
        let mut halves = lanes.is_some().then(sources::Halves::default);
        let (found, suppressed) = sources::search_memories_with_suppression(
            conn,
            owners,
            query,
            tier,
            if explicit { limit } else { 0 },
            scope.seen,
            dates,
            scope.semantic,
            halves.as_mut(),
        );
        diagnostics.suppressed_visible = suppressed;
        hits.extend(found.into_iter().map(Hit::Memory));
        if let (Some(lanes), Some(halves)) = (lanes.as_deref_mut(), halves) {
            lanes.memory_fts = halves.words.into_iter().map(Hit::Memory).collect();
            lanes.memory_vector = halves.meaning.into_iter().map(Hit::Memory).collect();
        }
        stamps.mark("memory");
        go_on()?;
    }
    if let Some(project) = project.filter(|_| active("primer") && scope.memory_enabled) {
        let mut halves = lanes.is_some().then(sources::Halves::default);
        hits.extend(
            sources::search_primers(
                conn,
                project,
                query,
                tier,
                dates,
                scope.semantic,
                halves.as_mut(),
            )
            .into_iter()
            .map(Hit::Primer),
        );
        if let (Some(lanes), Some(halves)) = (lanes.as_deref_mut(), halves) {
            lanes.primer_fts = halves.words.into_iter().map(Hit::Primer).collect();
            lanes.primer_vector = halves.meaning.into_iter().map(Hit::Primer).collect();
        }
        stamps.mark("primer");
    }
    let load_words = |coverage: &mut messages::Coverage, name, stamps: &mut _| {
        read_words(
            conn, coverage, scope, &wanted, name, explicit, reranked, stamps, &go_on,
        )
    };
    let mut history = HistoryRanking::default();
    let mut deferred = None;
    if active("message") {
        let name = message_name(conn, coverage, scope)?;
        diagnostics.message_index_ambiguous = explicit && name == MessageName::Ambiguous;
        if explicit && name.storage().is_some() {
            let gaps = mc_db::search_gaps::read(conn, scope.session)
                .map_err(|error| format!("Error: could not read the message index: {error}"))?;
            diagnostics.unreadable_messages = unreadable_messages(&gaps);
        }
        let words = if ahead.is_none() {
            Some(load_words(coverage, name.clone(), stamps)?)
        } else {
            None
        };
        let chunks = match (scope.semantic, project) {
            (Some(semantic), Some(project)) => {
                let chunks = sources::search_chunks_in_chat(
                    conn,
                    scope,
                    name.storage(),
                    project,
                    self::lane_tier(history_tier, reranked),
                    dates,
                    semantic,
                    explicit,
                );
                stamps.mark("message_vector");
                chunks
            }
            _ => summary_words::SummaryRanks::default(),
        };
        go_on()?;
        if let Some(words) = words {
            history = add_history(
                &mut hits,
                diagnostics,
                lanes.as_deref_mut(),
                words,
                chunks,
                scope,
                explicit,
                history_tier,
            );
        } else {
            deferred = Some((name, chunks));
        }
    }
    if let Some(project) = project.filter(|_| active("git_commit") && scope.git_commits_enabled) {
        let mut halves = lanes.is_some().then(sources::Halves::default);
        hits.extend(
            sources::search_commits(
                conn,
                project,
                query,
                tier,
                dates,
                scope.semantic,
                halves.as_mut(),
            )
            .into_iter()
            .map(Hit::Commit),
        );
        if let (Some(lanes), Some(halves)) = (lanes.as_deref_mut(), halves) {
            lanes.git_fts = halves.words.into_iter().map(Hit::Commit).collect();
            lanes.git_vector = halves.meaning.into_iter().map(Hit::Commit).collect();
        }
        stamps.mark("git_commit");
    }
    if active("note") {
        let notes_wanted = messages::Query {
            limit: lane_tier,
            ..wanted
        };
        let found =
            sources::search_notes(conn, scope.harness, scope.session, project, &notes_wanted);
        if let Some(lanes) = lanes.as_deref_mut() {
            lanes.notes = found
                .iter()
                .take(rerank::LANE_LIMIT)
                .cloned()
                .map(Hit::Note)
                .collect();
        }
        hits.extend(found.into_iter().map(Hit::Note));
        stamps.mark("note");
    }
    if let Some((name, chunks)) = deferred {
        // A refused embedding can change the depth; a rename can change
        // which rows belong to the chat. Trust the main snapshot and depth.
        let words = match ahead.and_then(|await_words| await_words(stamps)) {
            Some(words) if words.reranked == reranked && words.name == name => words,
            _ => load_words(coverage, name, stamps)?,
        };
        history = add_history(
            &mut hits,
            diagnostics,
            lanes,
            words,
            chunks,
            scope,
            explicit,
            history_tier,
        );
    }

    if let Some(ShadowHistory {
        hits: with_visible,
        visible,
        ordered,
    }) = history.with_visible
    {
        let mut shadow: Vec<_> = hits
            .iter()
            .filter(|hit| !history_hit(hit))
            .cloned()
            .collect();
        if ordered {
            shadow.extend(with_visible.iter().cloned());
            rank_local(&mut shadow, with_visible);
        } else {
            shadow.extend(with_visible);
            rank_local(&mut shadow, Vec::new());
        }
        diagnostics.visible_history = shadow
            .into_iter()
            .take(3)
            .filter_map(|hit| match hit {
                Hit::Chunk(chunk) if visible.contains(&chunk.compartment_id) => Some(chunk),
                _ => None,
            })
            .collect();
    }
    rank_local(&mut hits, history.ordered);
    if !explicit {
        hits.truncate(limit);
    }
    Ok(hits)
}

fn history_hit(hit: &Hit) -> bool {
    matches!(hit, Hit::Message(_) | Hit::Chunk(_))
}

fn rank_local(hits: &mut [Hit], fused_history: Vec<Hit>) {
    hits.sort_by(compare);
    // Keep the cross-source slots chosen by the boosted scores, but rank the
    // history results in those slots by their three lanes' reciprocal ranks.
    if !fused_history.is_empty() {
        let mut history = fused_history.into_iter();
        for hit in hits {
            if history_hit(hit) {
                *hit = history.next().expect("one ranked hit per history slot");
            }
        }
    }
}

#[derive(Default)]
struct HistoryRanking {
    ordered: Vec<Hit>,
    with_visible: Option<ShadowHistory>,
}

struct ShadowHistory {
    hits: Vec<Hit>,
    visible: BTreeSet<i64>,
    ordered: bool,
}

#[allow(clippy::too_many_arguments)]
fn add_history(
    hits: &mut Vec<Hit>,
    diagnostics: &mut Diagnostics,
    lanes: Option<&mut rerank::Lanes>,
    words: MessageWords,
    chunks: summary_words::SummaryRanks,
    scope: &Scope,
    explicit: bool,
    tier: usize,
) -> HistoryRanking {
    if explicit {
        diagnostics.live_message_matches = words.live_message_matches;
        diagnostics.visibility_from_view = scope.visible_messages.is_some();
        let depth = lane_tier(tier, lanes.is_some());
        diagnostics.history_window_full = words.found.len() >= tier
            || words.summaries.hits.len() >= depth
            || chunks.hits.len() >= depth;
    }
    if let Some(lanes) = lanes {
        lanes.message_fts = words
            .deeper
            .into_iter()
            .take(rerank::LANE_LIMIT)
            .map(Hit::Message)
            .collect();
        lanes.chunk_vector = chunks
            .hits
            .iter()
            .take(rerank::LANE_LIMIT)
            .cloned()
            .map(Hit::Chunk)
            .collect();
        lanes.chunk_fts = words
            .summaries
            .hits
            .iter()
            .take(rerank::LANE_LIMIT)
            .cloned()
            .map(Hit::Chunk)
            .collect();
    }
    let with_visible =
        (words.summaries.unfiltered.is_some() || chunks.unfiltered.is_some()).then(|| {
            let ranked = fuse_history(
                words.found.clone(),
                words.summaries.all(),
                chunks.all().to_vec(),
                tier,
            );
            let visible = words
                .summaries
                .visible
                .union(&chunks.visible)
                .copied()
                .collect();
            ShadowHistory {
                hits: ranked,
                visible,
                ordered: !words.summaries.all().is_empty(),
            }
        });
    let history = fuse_history(words.found, &words.summaries.hits, chunks.hits, tier);
    let ordered = if words.summaries.hits.is_empty() {
        hits.extend(history);
        Vec::new()
    } else {
        hits.extend(history.iter().cloned());
        history
    };
    HistoryRanking {
        ordered,
        with_visible,
    }
}

/// A `ctx_search` call scored but not yet answered: its results, and for a
/// rerank the fused candidates with their documents.
pub struct Prepared {
    query: String,
    hits: Vec<Hit>,
    pool: Vec<Hit>,
    texts: Vec<String>,
    limit: usize,
    diagnostics: Diagnostics,
    stretches: stretches::Stretches,
    local_tail: Vec<Hit>,
}

impl Prepared {
    /// The trimmed query.
    pub fn query(&self) -> &str {
        &self.query
    }

    /// The documents a reranker scores, one per candidate; empty when this
    /// search is not reranked or found nothing to rerank.
    pub fn candidates(&self) -> &[String] {
        &self.texts
    }

    /// Replace the results with the scored prefix in score order, then the
    /// unscored tail in fused order, cut to the search's limit.
    pub fn reorder(&mut self, scores: &[f64]) {
        if !scores.is_empty() && scores.len() <= self.pool.len() {
            let depth = self.pool.len();
            let ranked = rerank::order(std::mem::take(&mut self.pool), scores, depth);
            let mut seen: BTreeSet<_> = ranked.iter().map(rerank::key).collect();
            let ranked = ranked.into_iter().chain(
                std::mem::take(&mut self.local_tail)
                    .into_iter()
                    .filter(|hit| seen.insert(rerank::key(hit))),
            );
            self.hits = self.stretches.select(ranked, self.limit);
        }
    }

    /// How many results the reply will list.
    pub fn results(&self) -> usize {
        self.hits.len()
    }
}

/// Score one `ctx_search` call over every lane. With `pool`, a reranker
/// will score up to that many fused candidates (see [`rerank`]). `coverage`
/// belongs to `conn` (see [`messages::Coverage`]).
pub fn prepare(
    conn: &Connection,
    coverage: &mut messages::Coverage,
    scope: &Scope,
    input: &Value,
    pool: Option<usize>,
) -> Result<Prepared, String> {
    prepare_stamped(
        conn,
        coverage,
        scope,
        input,
        pool,
        None,
        &mut crate::tool_timing::Stamps::default(),
    )
}

/// [`prepare`], stamping in `stamps` the end of each lane it reads and of
/// the reranker's candidates, for a slow call's log line
/// ([`crate::tool_timing`]).
pub fn prepare_stamped(
    conn: &Connection,
    coverage: &mut messages::Coverage,
    scope: &Scope,
    input: &Value,
    pool: Option<usize>,
    ahead: Option<AwaitMessageWords>,
    stamps: &mut crate::tool_timing::Stamps,
) -> Result<Prepared, String> {
    let mut request = parse(input)?;
    let mut diagnostics = Diagnostics::default();
    let mut lanes = pool.map(|_| rerank::Lanes::default());
    let mut hits = collect(
        conn,
        coverage,
        scope,
        &request,
        true,
        &mut diagnostics,
        lanes.as_mut(),
        ahead,
        stamps,
        &|| false,
    )?;
    let mut candidates: Vec<Hit> = match (&lanes, pool) {
        (Some(lanes), Some(size)) => rerank::fuse(lanes).into_iter().take(size).collect(),
        _ => Vec::new(),
    };
    let texts = match scope.project {
        Some(project) if !candidates.is_empty() => {
            let name = if diagnostics.message_index_ambiguous {
                None
            } else {
                storage_of(conn, scope.harness, scope.session)
                    .map_err(|error| format!("Error: could not read the message index: {error}"))?
            };
            let texts = rerank::candidate_texts_with_view(
                conn,
                scope.session,
                name.as_ref().map(StorageName::id),
                project,
                &scope.memory_reader,
                &candidates,
                scope.visible_messages.as_ref(),
            );
            let mut docs = texts.iter();
            candidates.retain(|_| docs.next().is_some_and(Option::is_some));
            texts.into_iter().flatten().collect()
        }
        _ => Vec::new(),
    };
    if pool.is_some() {
        stamps.mark("candidates");
    }
    let mut stretches =
        stretches::Stretches::for_results(conn, scope, &request, &hits, &candidates);
    let limit = request.limit();
    let mut retry_lanes = pool.map(|_| rerank::Lanes::default());
    for _ in 0..2 {
        if !diagnostics.history_window_full || !stretches.underfills(&hits, limit) {
            break;
        }
        request.history_depth = Some(request.history_tier() * 4);
        // Widen the local history only. The remote reranker still sees the
        // original pool, and its reply is ordered before the local backfill.
        hits = collect(
            conn,
            coverage,
            scope,
            &request,
            true,
            &mut diagnostics,
            retry_lanes.as_mut(),
            None,
            stamps,
            &|| false,
        )?;
        stretches = stretches::Stretches::for_results(conn, scope, &request, &hits, &candidates);
    }
    let mut local_tail = if stretches.active() && !candidates.is_empty() {
        hits.clone()
    } else {
        Vec::new()
    };
    let mut hits = stretches.select(hits, limit);
    for found in [&mut hits, &mut candidates, &mut local_tail] {
        summary_words::add_passages(conn, scope.session, request.query, found);
    }
    Ok(Prepared {
        query: request.query.to_owned(),
        hits,
        pool: candidates,
        texts,
        limit,
        diagnostics,
        stretches,
        local_tail,
    })
}

/// Count the memories the reply returns as retrieved, and write the reply.
pub fn finish(conn: &mut Connection, scope: &Scope, prepared: Prepared) -> String {
    render_reply(Some(conn), scope, prepared, "")
}

/// A fork passes no writer, so rendering its read never changes retrieval counts.
pub fn render_reply(
    conn: Option<&mut Connection>,
    scope: &Scope,
    prepared: Prepared,
    notices: &str,
) -> String {
    let (page, shown) = format_results(
        &prepared.query,
        &prepared.hits,
        scope.session,
        &prepared.diagnostics,
        notices,
    );
    let Some(conn) = conn else { return page };
    let returned = shown_memories(&prepared.hits[..shown]);
    let notes: Vec<i64> = prepared.hits[..shown]
        .iter()
        .filter_map(|hit| match hit {
            Hit::Note(note) => Some(note.id),
            _ => None,
        })
        .collect();
    moved_numbers::shown_in_answer(conn, scope.harness, scope.session, &returned, &notes);
    tracing::info!(target: "mc_module::search",
        session = %scope.session,
        shown = %kinds(&prepared.hits[..shown]),
        "ck-mc: session: search answered"
    );
    if let Err(error) = sources::count_retrievals(conn, &returned) {
        tracing::warn!(target: "mc_module::search",
            session = %scope.session,
            %error,
            "ck-mc: session: counting memory retrievals failed"
        );
    }
    page
}

/// How many results of each kind an answer shows, such as `memory=2
/// message=5`. The log is the only record of how often the kinds without a
/// counter of their own (recurring answers, notes, summaries, commits) reach
/// an agent.
fn kinds(shown: &[Hit]) -> String {
    let mut counts = std::collections::BTreeMap::<&str, usize>::new();
    for hit in shown {
        *counts.entry(rerank::source_name(hit)).or_default() += 1;
    }
    counts
        .iter()
        .map(|(kind, count)| format!("{kind}={count}"))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Write the reply without counting any retrieval, for a call that must
/// leave memories as it found them: retrieval counts feed memory ranking and
/// the dreamer's memory curation, so a call on a fork of a session counts none.
#[cfg(any(test, feature = "test-support"))]
pub fn reply(scope: &Scope, prepared: Prepared) -> String {
    render_reply(None, scope, prepared, "")
}

/// Run one `ctx_search` call over every lane without a rerank; a query of
/// memory ids is answered by [`by_ids`] first.
pub fn run(conn: &mut Connection, scope: &Scope, input: &Value) -> Result<String, String> {
    let prepared = prepare(conn, &mut messages::Coverage::default(), scope, input, None)?;
    Ok(finish(conn, scope, prepared))
}

/// The sources an automatic hint searches: memories, messages and git
/// commits, as the plugin's auto-search does; primers and notes are left to
/// an explicit `ctx_search`.
pub const AUTO_SOURCES: [&str; 3] = ["memory", "message", "git_commit"];

/// The hits an automatic memory hint is built from, for a person's prompt:
/// the plugin's auto-search, ten results over [`AUTO_SOURCES`], no literal
/// probes, and retrievals not counted. Each comes with the relevance the
/// hint threshold applies to: word overlap with the prompt for hits found
/// by words, the hit's own score for hits found by meaning.
pub fn auto_hits(
    conn: &Connection,
    coverage: &mut messages::Coverage,
    scope: &Scope,
    prompt: &str,
) -> Vec<(Hit, f64)> {
    auto_hits_until(conn, coverage, scope, prompt, &|| false).unwrap_or_default()
}

/// [`auto_hits`] for a hint whose search can be cut short: once `cut` says
/// so, no further lane starts and the answer is an error. `cut` can also
/// become true in the last lane; the caller then has to drop the answer, as
/// [`crate::context_db::ContextDb::with_search_reader_until`] does.
pub fn auto_hits_until(
    conn: &Connection,
    coverage: &mut messages::Coverage,
    scope: &Scope,
    prompt: &str,
    cut: &dyn Fn() -> bool,
) -> Result<Vec<(Hit, f64)>, String> {
    let request = Request {
        history_depth: None,
        query: prompt,
        dates: None,
        tool_limit: DEFAULT_LIMIT,
        requested: Some(
            AUTO_SOURCES
                .iter()
                .map(|source| (*source).to_owned())
                .collect(),
        ),
    };
    let mut diagnostics = Diagnostics::default();
    let hits = collect(
        conn,
        coverage,
        scope,
        &request,
        false,
        &mut diagnostics,
        None,
        None,
        &mut crate::tool_timing::Stamps::default(),
        cut,
    )?;
    Ok(hits
        .into_iter()
        .map(|hit| {
            let relevance = hint_relevance(&hit, prompt);
            (hit, relevance)
        })
        .collect())
}

fn hint_relevance(hit: &Hit, prompt: &str) -> f64 {
    let (content, by_words) = match hit {
        Hit::Memory(hit) => (hit.hint_content.as_str(), hit.match_type != "semantic"),
        Hit::Message(hit) => (hit.content.as_str(), true),
        Hit::Chunk(hit) => (hit.title.as_str(), false),
        Hit::Commit(hit) => (hit.content.as_str(), hit.match_type != "semantic"),
        Hit::Primer(hit) => (hit.content.as_str(), hit.match_type != "semantic"),
        Hit::Note(hit) => (hit.content.as_str(), true),
    };
    if text::clean_search_text(content).is_empty() {
        0.0
    } else if by_words {
        text::hint_keyword_relevance(prompt, content)
    } else {
        hit.score()
    }
}

/// The `<ctx-search-hint>` block for the hits that reach `threshold`, most
/// relevant first, at most three fragments of about 80 characters, each
/// compressed to its gist so it reads as a vague recall that invites a
/// `ctx_search` rather than an answer. `None` when nothing qualifies.
pub fn build_hint(hits: Vec<(Hit, f64)>, threshold: f64, prompt: &str, now: i64) -> Option<String> {
    const MAX_FRAGMENTS: usize = 3;
    const FRAGMENT_CHARS: usize = 80;
    const MAX_HINT_CHARS: usize = 800;
    let mut chosen: Vec<(Hit, f64)> = hits
        .into_iter()
        .filter(|(_, relevance)| *relevance >= threshold)
        .collect();
    // Stable, so fragments of equal relevance keep the search's order.
    chosen.sort_by(|left, right| {
        right
            .1
            .partial_cmp(&left.1)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    let ultra = |text: &str| {
        crate::caveman::compress(
            &text::clean_search_text(text),
            crate::caveman::CavemanLevel::Ultra,
        )
    };
    let lines: Vec<String> = chosen
        .iter()
        .take(MAX_FRAGMENTS)
        .map(|(hit, _)| match hit {
            Hit::Commit(hit) => {
                let subject = text::clean_search_text(hit.content.lines().next().unwrap_or(""));
                format!(
                    "commit {} {}: {}",
                    hit.short_sha,
                    age(hit.committed_at, now),
                    truncate(&subject, FRAGMENT_CHARS.saturating_sub(20).max(10))
                )
            }
            Hit::Message(hit) => truncate(
                &crate::caveman::compress(
                    &text::matched_snippet(&hit.content, prompt, FRAGMENT_CHARS),
                    crate::caveman::CavemanLevel::Ultra,
                ),
                FRAGMENT_CHARS,
            ),
            Hit::Chunk(hit) => truncate(&ultra(&hit.title), FRAGMENT_CHARS),
            Hit::Memory(hit) => truncate(&ultra(&hit.content), FRAGMENT_CHARS),
            Hit::Primer(hit) => truncate(&ultra(&hit.content), FRAGMENT_CHARS),
            Hit::Note(hit) => truncate(&ultra(&hit.content), FRAGMENT_CHARS),
        })
        .filter(|fragment| !fragment.is_empty())
        .map(|fragment| format!("- {fragment}"))
        .collect();
    if lines.is_empty() {
        return None;
    }
    let header = if lines.len() == 1 {
        "Your memory may contain 1 related fragment:".to_owned()
    } else {
        format!("Your memory may contain {} related fragments:", lines.len())
    };
    let body = std::iter::once(header)
        .chain(lines)
        .chain(std::iter::once(mc_base::hint_text::HINT_FOOTER.to_owned()))
        .collect::<Vec<_>>()
        .join("\n");
    let wrapped = format!("<ctx-search-hint>\n{body}\n</ctx-search-hint>");
    let length = text::utf16_len(&wrapped);
    if length <= MAX_HINT_CHARS {
        return Some(wrapped);
    }
    // Cut the body's tail, keeping the wrapper.
    let keep = text::utf16_len(&body).saturating_sub(length - MAX_HINT_CHARS + 1);
    let trimmed = text::utf16_prefix(&body, keep);
    Some(format!(
        "<ctx-search-hint>\n{}…\n</ctx-search-hint>",
        trimmed.trim_end()
    ))
}

/// Collapse whitespace and cut to `limit` UTF-16 units with an ellipsis.
fn truncate(text: &str, limit: usize) -> String {
    let normalized = text::collapse_whitespace(text);
    if text::utf16_len(&normalized) <= limit {
        return normalized;
    }
    format!(
        "{}…",
        text::utf16_prefix(&normalized, limit.saturating_sub(1)).trim_end()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(number: i64, score: f64) -> Hit {
        Hit::Message(MessageHit {
            number,
            message_id: format!("m{number}"),
            role: "user".into(),
            content: String::new(),
            score,
        })
    }

    fn summary(start: i64, score: f64) -> Hit {
        Hit::Chunk(ChunkHit {
            compartment_id: start,
            title: String::new(),
            start,
            end: start,
            window: (start, start),
            message_window: false,
            score,
            match_type: "lexical",
            snippet: None,
        })
    }

    #[test]
    fn detached_summary_hit_has_text_without_changing_normal_summary_bytes() {
        let db = rusqlite::Connection::open_in_memory().unwrap();
        db.execute_batch(&crate::context_db::FRESH_SCHEMA.replace(":applied_at", "0"))
            .unwrap();
        db.execute_batch("INSERT INTO compartments(id,session_id,harness,sequence,start_message,end_message,
          start_message_id,end_message_id,title,content,p1,created_at) VALUES
          (1,'chat','oh-my-pi',1,0,0,'','','Before reset','Full text','The detached summary text',1),
          (2,'chat','oh-my-pi',2,1,2,'a','b','Regular summary','Normal text',NULL,2);").unwrap();
        for (id, first, last) in [(1, 0, 0), (2, 1, 2)] {
            db.execute("INSERT INTO compartment_chunk_embeddings(compartment_id,session_id,harness,project_path,
                  window_index,start_ordinal,end_ordinal,chunk_hash,model_id,dims,vector,created_at)
                  VALUES (?1,'chat','oh-my-pi','project',0,?2,?3,'hash','model',1,?4,1)",
                rusqlite::params![id, first, last, crate::embedding::encode(&[1.0])]).unwrap();
        }
        let chunks = sources::search_chunks(
            &db,
            "chat",
            Some(&crate::storage_name::StorageId::own("chat")),
            "project",
            10,
            i64::MAX,
            None,
            sources::Semantic {
                vector: &[1.0],
                model_id: "model",
                chunk_model_id: "model",
            },
        );
        assert_eq!(chunks.len(), 2);
        let mut chunks = chunks.into_iter();
        assert_eq!(format_hit(&Hit::Chunk(chunks.next().unwrap()), 1, "chat", 0),
            "[1] [message] score=0.80 compartment_id=1 match=semantic title=Before reset\nThe detached summary text\nIts messages aren't in this chat.");
        assert_eq!(format_hit(&Hit::Chunk(chunks.next().unwrap()), 2, "chat", 0),
            "[2] [message] score=0.80 compartment_id=2 range=1-2 match=semantic title=Regular summary\nRegular summary");
    }

    /// Two summaries and a message share one score. The order must not
    /// contradict itself: whatever is first of each pair, the three pairs
    /// must agree on one line-up. The old comparison called a summary and a
    /// message equal while ordering the two summaries, which the standard
    /// sort may refuse with a panic.
    #[test]
    fn compare_orders_hits_of_one_score_without_contradiction() {
        use std::cmp::Ordering::{Equal, Greater, Less};
        let hits = [summary(1, 0.5), message(9, 0.5), summary(5, 0.5)];
        for a in &hits {
            for b in &hits {
                let forward = compare(a, b);
                assert_eq!(forward, compare(b, a).reverse());
                if std::ptr::eq(a, b) {
                    assert_eq!(forward, Equal);
                } else {
                    assert_ne!(forward, Equal);
                }
                for c in &hits {
                    if forward == Less && compare(b, c) == Less {
                        assert_eq!(compare(a, c), Less);
                    }
                    if forward == Greater && compare(b, c) == Greater {
                        assert_eq!(compare(a, c), Greater);
                    }
                }
            }
        }
        let mut sorted = hits.to_vec();
        sorted.sort_by(compare);
        assert!(matches!(sorted[0], Hit::Message(_)));
    }

    #[test]
    fn dates_take_whole_days_or_full_datetimes() {
        assert_eq!(parse_date("2026-10-01", "from"), Ok(1_790_812_800_000));
        assert_eq!(parse_date("2026-10-01", "to"), Ok(1_790_899_199_999));
        assert_eq!(
            parse_date("2026-10-01T02:00:00+02:00", "from"),
            Ok(1_790_812_800_000)
        );
        assert!(parse_date("2026-02-30", "from").is_err());
        assert!(parse_date("2026-10-01T02:00:00", "from").is_err());
        // A zone with a character across each place it is cut, and one with
        // the wrong separator.
        for zone in ["+1é:0", "+01é0", "+1:é0", "+01.00"] {
            assert_eq!(
                parse_date(&format!("2026-01-01T10:00{zone}"), "from"),
                Err("Error: Invalid 'from' date; use YYYY-MM-DD or a full ISO datetime.".into()),
                "{zone}"
            );
        }
        assert!(
            date_range(&serde_json::json!({"from": "2026-10-02", "to": "2026-10-01"})).is_err()
        );
    }

    /// A chat that owns only its agent's memories is told when the search
    /// couldn't use their meaning.
    #[test]
    fn a_failed_embedding_matters_to_a_chat_with_only_its_agents_memories() {
        let seen = BTreeMap::new();
        let wants = |agent, memory_enabled| {
            let scope = OwnedScope::of(&Scope {
                harness: "mock",
                session: "s",
                project: None,
                workspace: None,
                agent,
                memory_reader: Default::default(),
                cutoff: 0,
                visible_messages: None,
                visible_summaries: Vec::new(),
                seen: &seen,
                memory_enabled,
                git_commits_enabled: false,
                git_repository: None,
                semantic: None,
            });
            wants_meaning(&serde_json::json!({"query": "routing shipments"}), &scope)
        };
        assert!(wants(Some("agent_1"), true));
        assert!(!wants(Some("agent_1"), false));
        assert!(!wants(None, true));
    }

    #[test]
    fn id_queries_are_only_ids() {
        assert_eq!(id_query("#12, 34"), Some(vec![12, 34]));
        assert_eq!(id_query("fix bug 1234"), None);
        assert_eq!(id_query("1 2 3 4 5 6"), None);
        assert_eq!(id_query("#"), None);
    }
}
