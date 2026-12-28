//! A project-history scope for frozen lab databases. Ordinary search still
//! reads only its own session and hides messages already in the model's view.

use std::borrow::Cow;
use std::cmp::{Ordering, Reverse};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;
use serde_json::Value;

use super::messages::LabRole;
use super::{messages, rerank, sources, text, Hit};
use crate::storage_name::{storage_of, StorageId, StorageName};

#[cfg(test)]
mod direct_search;
#[cfg(test)]
mod generated_history;
#[path = "lab/copy.rs"]
mod history_copy;
#[cfg(test)]
mod history_copy_tests;
#[cfg(test)]
mod history_cost_tests;
#[cfg(test)]
mod history_read_tests;
mod people;
mod words;
pub(crate) use history_copy::{HistoryCopy, Prepared, SharedCopy, Stop};

// Bound the relevance ranking before sorting by date so newest stays about the subject.
const NEWEST_RANK_LIMIT: usize = 30;
pub(crate) const DEFAULT_HISTORY_EXCERPT_CHARS: usize = 400;
pub(crate) const MEMORY_SEARCH_DEFAULT_LIMIT: usize = 10;
pub(crate) const ORDER_REMOVED: &str = "order was removed; every result now lists the most relevant hits and, under them, the newest hits that are about the subject";

/// Only the lab can authorize searching the operator's frozen store without
/// excluding rows that a memory pack keeps private from other packs.
#[derive(Clone, Copy)]
pub(crate) struct FrozenMemoryRead<'a>(&'a Connection);

impl<'a> FrozenMemoryRead<'a> {
    /// The lab must have opened the connection on a frozen copy of the store.
    pub(crate) fn from_frozen_memory_copy(conn: &'a Connection) -> Self {
        Self(conn)
    }

    pub(super) fn connection(self) -> &'a Connection {
        self.0
    }
}

pub(crate) fn search_until<T>(
    conn: &mut Connection,
    deadline: Instant,
    timed_out: &str,
    work: impl FnOnce(&Connection) -> Result<T, String>,
) -> Result<T, String> {
    // Some of the memory and history searches skip a failing database read.
    // A deadline is a tool error even if the interrupted search returned no hits.
    crate::context_db::interrupt_when(conn, move || Instant::now() >= deadline, work)
        .map_err(|error| error.to_string())?
        .unwrap_or_else(|| Err(timed_out.into()))
}

pub(crate) struct HistorySearchTiming {
    deadline: Instant,
    pub(crate) fts: Duration,
    pub(crate) vector: Duration,
}

impl HistorySearchTiming {
    pub(crate) fn new(deadline: Instant) -> Self {
        Self {
            deadline,
            fts: Duration::ZERO,
            vector: Duration::ZERO,
        }
    }

    pub(super) fn check(&self) -> Result<(), String> {
        if Instant::now() >= self.deadline {
            Err("history_search timed out".into())
        } else {
            Ok(())
        }
    }

    fn measure<T>(
        timing: Option<&mut Self>,
        step: impl FnOnce(&mut Self) -> &mut Duration,
        work: impl FnOnce() -> T,
    ) -> T {
        match timing {
            Some(timing) => {
                let start = Instant::now();
                let result = work();
                *step(timing) += start.elapsed();
                result
            }
            None => work(),
        }
    }
}

pub(crate) fn memory_search(
    frozen: FrozenMemoryRead<'_>,
    project: &str,
    input: &Value,
    semantic: Option<sources::Semantic<'_>>,
) -> Result<String, String> {
    memory_search_inner(frozen.connection(), project, input, None, |query, limit| {
        ranked_memory_ids(frozen, project, query, limit, semantic)
    })
    .map(|(text, _)| text)
}

pub(crate) fn memory_search_served(
    conn: &Connection,
    project: &str,
    input: &Value,
    semantic: Option<sources::Semantic<'_>>,
    reader: &super::MemoryReader,
) -> Result<(String, Vec<i64>), String> {
    memory_search_inner(conn, project, input, Some(reader), |query, limit| {
        sources::search_memories(
            conn,
            sources::MemoryOwners {
                project: Some(project),
                workspace: None,
                agent: None,
                reader,
            },
            query,
            limit,
            &BTreeSet::new(),
            None,
            semantic,
            None,
        )
        .0
        .into_iter()
        .map(|hit| hit.id)
    })
}

fn memory_search_inner<I: Iterator<Item = i64>>(
    conn: &Connection,
    project: &str,
    input: &Value,
    reader: Option<&super::MemoryReader>,
    rank: impl FnOnce(&str, usize) -> I,
) -> Result<(String, Vec<i64>), String> {
    let query = checked_query("memory_search", input, &[])?;
    let limit = limit(input, MEMORY_SEARCH_DEFAULT_LIMIT, 20);
    let mut by_id = conn
        .prepare_cached(&format!(
            "SELECT id, category, status = 'archived', created_at, importance, content
           FROM memories WHERE level = 'project' AND owner_id = ?1 AND id = ?2
            AND (status = 'archived' OR (status IN ('active','permanent')
                 AND (expires_at IS NULL OR expires_at > ?3))){}",
            visibility(reader, "", 4)
        ))
        .map_err(show)?;
    let now = crate::memory_writes::now_ms();
    let chain = reader.map(super::MemoryReader::sql_arg);
    let mut lookup = |id: i64| {
        let values: [&dyn rusqlite::ToSql; 4] = [&project, &id, &now, &chain];
        by_id
            .query_row(&values[..if chain.is_some() { 4 } else { 3 }], Memory::read)
            .optional()
            .map_err(show)
    };
    if let Some(ids) = super::id_query(query) {
        let mut hits = Vec::new();
        for id in ids {
            hits.extend(lookup(id)?);
        }
        if !hits.is_empty() {
            hits.sort_by_key(|hit| hit.archived);
            hits.truncate(limit);
            return Ok(render_memories(&hits, query));
        }
    }

    let mut hits = Vec::new();
    for id in rank(query, limit) {
        hits.extend(lookup(id)?);
    }
    let remaining = limit - hits.len();
    if remaining > 0 {
        hits.extend(archived_matches(conn, project, query, remaining, reader)?);
    }
    Ok(render_memories(&hits, query))
}

fn visibility(reader: Option<&super::MemoryReader>, alias: &str, parameter: u8) -> String {
    reader.map_or_else(String::new, |_| {
        format!(" AND mc_memory_visible({alias}category, {alias}sensitive, ?{parameter})")
    })
}

/// The live relevance-ranked lane shared with the lab's memory_search tool.
/// The tool additionally formats records and fills spare slots with archived hits.
pub(crate) fn ranked_memory_ids(
    frozen: FrozenMemoryRead<'_>,
    project: &str,
    query: &str,
    limit: usize,
    semantic: Option<sources::Semantic<'_>>,
) -> impl Iterator<Item = i64> {
    sources::search_frozen_memories(frozen, project, query, limit, semantic)
        .into_iter()
        .map(|hit| hit.id)
}

struct Memory {
    id: i64,
    category: String,
    archived: bool,
    created: i64,
    importance: Option<i64>,
    content: String,
}

impl Memory {
    fn read(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: row.get(0)?,
            category: row.get(1)?,
            archived: row.get(2)?,
            created: row.get(3)?,
            importance: row.get(4)?,
            content: row.get(5)?,
        })
    }
}

fn archived_matches(
    conn: &Connection,
    project: &str,
    query: &str,
    limit: usize,
    reader: Option<&super::MemoryReader>,
) -> Result<Vec<Memory>, String> {
    // Archiving can remove embeddings, but the full-text index retains the
    // retired text. Keep its full-text ranking behind the current memories.
    let mut statement = conn.prepare_cached(&format!(
        "SELECT m.id, m.category, 1, m.created_at, m.importance, m.content
           FROM memories_fts JOIN memories m ON m.id = memories_fts.rowid
          WHERE m.level = 'project' AND m.owner_id = ?1 AND m.status = 'archived' AND memories_fts MATCH ?2{}
           ORDER BY bm25(memories_fts), m.updated_at DESC, m.id ASC LIMIT ?3",
        visibility(reader, "m.", 4),
    )).map_err(show)?;
    let chain = reader.map(super::MemoryReader::sql_arg);
    let limit = limit as i64;
    let mut read = |fts: String| {
        if fts.is_empty() {
            return Ok(Vec::new());
        }
        let values: [&dyn rusqlite::ToSql; 4] = [&project, &fts, &limit, &chain];
        let rows =
            statement.query_map(&values[..if chain.is_some() { 4 } else { 3 }], Memory::read)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
    };
    let strict = read(text::sanitize_fts_query(query)).map_err(show)?;
    if strict.is_empty() {
        read(text::relaxed_fts_query(query)).map_err(show)
    } else {
        Ok(strict)
    }
}

fn render_memories(hits: &[Memory], query: &str) -> (String, Vec<i64>) {
    if hits.is_empty() {
        let answer = format!("No results for {query:?}.");
        let answer = if search_fits(&answer, "") {
            answer
        } else {
            format!(
                "No results for {:?} (query shortened).",
                text::preview(query)
            )
        };
        return (answer, Vec::new());
    }
    let rows = hits.iter().enumerate().map(|(index, hit)| {
        let status = if hit.archived { "archived" } else { "active" };
        let importance = hit.importance.map_or_else(|| "unset".into(), |n| n.to_string());
        let date = format_date(Some(hit.created));
        let content = hit.content.char_indices().nth(600).map_or_else(
            || hit.content.clone(),
            |(end, _)| format!("{}…", &hit.content[..end]),
        );
        format!("[{}] [memory] id={} category={} status={status} date={date} importance={importance}\n{content}",
            index + 1, hit.id, hit.category)
    }).collect::<Vec<_>>();
    for shown in (0..=rows.len()).rev() {
        let mut reply = rows[..shown].join("\n\n");
        if let Some(next) = hits.get(shown) {
            reply.push_str(&format!("\n\n{} more memories match. Narrow the query or read the next one with memory_search(query=\"#{}\").", hits.len() - shown, next.id));
        }
        if search_fits(&reply, "") {
            return (reply, hits[..shown].iter().map(|hit| hit.id).collect());
        }
    }
    unreachable!("a memory search continuation fits without rows")
}

fn search_fits(reply: &str, footer: &str) -> bool {
    // Leave room for the caller's notice when a spending limit stopped the
    // embedding, whichever limit it was.
    crate::spend::Limit::ALL
        .iter()
        .all(|limit| crate::tool_output::fits(&format!("{reply}{footer}\n{}", limit.notice())))
}

fn checked_query<'a>(tool: &str, input: &'a Value, extra: &[&str]) -> Result<&'a str, String> {
    let object = input
        .as_object()
        .ok_or_else(|| format!("{tool} expects an object"))?;
    if let Some(key) = object
        .keys()
        .find(|key| !matches!(key.as_str(), "query" | "limit") && !extra.contains(&key.as_str()))
    {
        return Err(format!("{tool} does not accept {key:?}"));
    }
    input["query"]
        .as_str()
        .map(str::trim)
        .filter(|query| !query.is_empty())
        .ok_or_else(|| "Error: 'query' is required.".into())
}

fn limit(input: &Value, default: usize, max: usize) -> usize {
    input["limit"]
        .as_f64()
        .filter(|limit| limit.is_finite() && *limit != 0.0)
        .map_or(default, |limit| (limit as usize).clamp(1, max))
}

pub(crate) struct History {
    excerpt_chars: usize,
    project: String,
    /// The chats a search reads. `scope` can hold more: it resolves references.
    sessions: Vec<HistorySession>,
    pub(crate) scope: HistoryScope,
    coverage: Mutex<messages::Coverage>,
}

pub(crate) struct HistoryScope {
    sessions: BTreeMap<String, ScopeEntry>,
    labelled: bool,
    whole_project: bool,
    skipped: usize,
}

struct ScopeEntry {
    number: usize,
    harness: String,
    /// A worker's chat that nobody selected by name. Its own label still
    /// opens it, but looking for a summary in every chat passes over it.
    worker: bool,
}

impl HistoryScope {
    fn load(
        conn: &Connection,
        project: &str,
        selected: Option<&[String]>,
        whole_project: bool,
    ) -> Result<Self, String> {
        let mut query = conn
            .prepare(&format!(
                "SELECT p.session_id, COUNT(DISTINCT p.harness), MIN(p.harness), MIN(c.created_at)
                   FROM session_projects p LEFT JOIN compartments c
                     ON c.session_id = p.session_id AND c.harness = p.harness
                  WHERE p.project_path = ?1 GROUP BY p.session_id HAVING NOT MAX({})",
                crate::preset::HistorySource::is_clean_slate("p"),
            ))
            .map_err(show)?;
        let all = query
            .query_map([project], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    (
                        row.get::<_, i64>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, Option<i64>>(3)?,
                    ),
                ))
            })
            .map_err(show)?
            .collect::<rusqlite::Result<BTreeMap<_, _>>>()
            .map_err(show)?;
        let ordered = if let Some(selected) = selected {
            let mut seen = BTreeSet::new();
            for id in selected {
                if !all.contains_key(id) {
                    return Err(format!(
                        "history session {id:?} does not belong to project {project:?}"
                    ));
                }
                if !seen.insert(id) {
                    return Err(format!("history_sessions lists {id:?} more than once"));
                }
            }
            selected.iter().collect::<Vec<_>>()
        } else if whole_project {
            let mut sessions = all
                .iter()
                .map(|(id, (_, _, first))| (first.is_none(), first, id))
                .collect::<Vec<_>>();
            sessions.sort_unstable();
            sessions.into_iter().map(|(_, _, id)| id).collect()
        } else {
            let mut summarised = all
                .iter()
                .filter_map(|(id, (_, _, first))| Some((first.as_ref()?, id)))
                .collect::<Vec<_>>();
            summarised.sort_unstable();
            summarised.into_iter().map(|(_, id)| id).collect()
        };
        let workers = if selected.is_none() {
            worker_sessions(conn, project)?
        } else {
            BTreeSet::new()
        };
        let mut skipped = 0;
        let mut sessions = BTreeMap::new();
        for (index, id) in ordered.iter().enumerate() {
            let (count, harness, _) = &all[*id];
            // A bare stored ID can name two histories in this project. Neither
            // one gets a reference because the date and range would not disambiguate them.
            if *count != 1 {
                skipped += 1;
                continue;
            }
            let number = if selected.is_some() {
                index + 1
            } else {
                sessions.len() + 1
            };
            sessions.insert(
                (*id).clone(),
                ScopeEntry {
                    number,
                    harness: harness.clone(),
                    worker: workers.contains(*id),
                },
            );
        }
        let labelled = selected.map_or(sessions.len(), <[String]>::len) > 1;
        Ok(Self {
            sessions,
            labelled,
            whole_project,
            skipped,
        })
    }

    fn ordered(&self) -> Vec<(&String, &ScopeEntry)> {
        let mut sessions: Vec<_> = self.sessions.iter().collect();
        sessions.sort_unstable_by_key(|(_, entry)| entry.number);
        sessions
    }

    pub(crate) fn report(&self) -> BTreeMap<String, &str> {
        self.sessions
            .iter()
            .map(|(id, entry)| {
                let label = if self.labelled {
                    format!("s{}", entry.number)
                } else {
                    String::new()
                };
                (label, id.as_str())
            })
            .collect()
    }

    pub(crate) fn labels(&self) -> Option<Vec<String>> {
        self.has_session_field().then(|| {
            self.ordered()
                .iter()
                .map(|(_, entry)| format!("s{}", entry.number))
                .collect()
        })
    }

    pub(crate) fn legend(&self) -> Option<String> {
        (self.has_session_field() && !self.sessions.is_empty()).then(|| {
            let mut legend = vec!["History session labels:".to_owned()];
            for (_, entry) in self.ordered() {
                let label = format!("s{}", entry.number);
                if entry.harness.is_empty() {
                    legend.push(label);
                } else {
                    legend.push(format!("{label}: {}", entry.harness));
                }
            }
            legend.join("\n")
        })
    }

    pub(crate) fn reference_form(&self) -> &'static str {
        if self.labelled {
            if self.whole_project {
                "<search ref>"
            } else {
                "<label>:<start>-<end>"
            }
        } else {
            "<start>-<end>"
        }
    }

    fn has_session_field(&self) -> bool {
        self.labelled && !self.whole_project
    }

    fn lookup(&self, label: Option<&str>) -> Option<&str> {
        if !self.labelled {
            return if label.is_none() {
                self.sessions.keys().next().map(String::as_str)
            } else {
                None
            };
        }
        let label = label?;
        let number = label.strip_prefix('s')?.parse::<usize>().ok()?;
        if label != format!("s{number}") {
            return None;
        }
        self.sessions
            .iter()
            .find(|(_, entry)| entry.number == number)
            .map(|(id, _)| id.as_str())
    }

    fn label_error(&self) -> String {
        if self.whole_project {
            return String::new();
        }
        match self.labels() {
            Some(labels) if !labels.is_empty() => format!("; valid labels: {}", labels.join(", ")),
            Some(_) => "; no history session labels are available".into(),
            None if self.sessions.is_empty() => "; no history session is available".into(),
            None => "; no session label is used".into(),
        }
    }

    fn reference(&self, session: &str, position: impl std::fmt::Display) -> Option<String> {
        let entry = self.sessions.get(session)?;
        Some(if self.labelled {
            format!("s{}:{position}", entry.number)
        } else {
            position.to_string()
        })
    }

    pub(crate) fn contains(&self, session: &str) -> bool {
        self.sessions.contains_key(session)
    }

    /// Where the raw messages of `session`, a chat in the scope, are.
    fn raw(&self, conn: &Connection, project: &str, session: &str) -> Result<RawChat, String> {
        let harness = self
            .sessions
            .get(session)
            .map_or("", |entry| entry.harness.as_str());
        RawChat::read(conn, project, harness, session)
    }
}

struct HistorySession {
    /// The chat's current id, which hits and references name.
    id: String,
    /// Where its raw messages are; `None` when the store has none of it.
    stored: Option<StorageName>,
    ambiguous: bool,
    times: IndexedTimes,
}

impl HistorySession {
    fn load(conn: &Connection, project: &str, harness: &str, id: String) -> Result<Self, String> {
        let raw = RawChat::read(conn, project, harness, &id)?;
        // Two hosts (OpenCode and Pi, say) can each have a session with this
        // ID. The message-time map is keyed by session ID alone, so it cannot
        // say which host's message a timestamp belongs to.
        let times = IndexedTimes::of(conn, &raw)?;
        Ok(Self {
            id,
            stored: raw.stored,
            ambiguous: raw.ambiguous,
            times,
        })
    }
}

impl History {
    #[cfg(test)]
    pub(crate) fn load(
        conn: &Connection,
        project: &str,
        selected: Option<&[String]>,
    ) -> Result<Self, String> {
        Self::for_lab(conn, project, selected, true)
    }

    pub(crate) fn for_lab(
        conn: &Connection,
        project: &str,
        selected: Option<&[String]>,
        searchable: bool,
    ) -> Result<Self, String> {
        let scope = HistoryScope::load(conn, project, selected, false)?;
        Self::with_scope(conn, project, searchable, scope)
    }

    pub(crate) fn for_keeper(conn: &Connection, project: &str) -> Result<Self, String> {
        let scope = HistoryScope::load(conn, project, None, true)?;
        Self::with_scope(conn, project, true, scope)
    }

    pub(crate) fn with_excerpt_chars(mut self, excerpt_chars: usize) -> Self {
        self.excerpt_chars = excerpt_chars;
        self
    }

    fn with_scope(
        conn: &Connection,
        project: &str,
        searchable: bool,
        scope: HistoryScope,
    ) -> Result<Self, String> {
        let mut coverage = messages::Coverage::default();
        let sessions = if searchable {
            // A lab run reads a copy of the store that nothing writes to, so
            // its message index cannot change. One coverage scan serves
            // every query of the run.
            coverage.for_snapshot(0);
            scope
                .sessions
                .iter()
                .filter(|(_, entry)| !(scope.whole_project && entry.worker))
                .map(|(id, entry)| HistorySession::load(conn, project, &entry.harness, id.clone()))
                .collect::<Result<_, _>>()?
        } else {
            Vec::new()
        };
        Ok(Self {
            excerpt_chars: DEFAULT_HISTORY_EXCERPT_CHARS,
            project: project.to_owned(),
            scope,
            sessions,
            coverage: Mutex::new(coverage),
        })
    }

    pub(crate) fn skipped_session_ids(&self) -> usize {
        self.scope.skipped
    }

    #[cfg(test)]
    pub(crate) fn search(
        &self,
        conn: &Connection,
        input: &Value,
        semantic: Option<sources::Semantic<'_>>,
    ) -> Result<String, String> {
        let stop = Stop {
            deadline: Instant::now() + Duration::from_secs(600),
            message: "history_search timed out",
        };
        let mut copy = HistoryCopy::default();
        copy.sync(conn, self, stop)?;
        copy.search(stop, |copy| {
            self.prepare(conn, input, semantic, None, false, copy)
        })
        .map(|prepared| {
            prepared
                .render(&self.scope, None, false, None, |_| "", "unavailable")
                .text
        })
    }

    pub(crate) fn prepare(
        &self,
        conn: &Connection,
        input: &Value,
        semantic: Option<sources::Semantic<'_>>,
        rerank_pool: Option<usize>,
        summaries_only: bool,
        copy: Prepared<'_>,
    ) -> Result<PreparedHistory, String> {
        self.prepare_inner(
            conn,
            input,
            semantic,
            rerank_pool,
            summaries_only,
            copy,
            None,
            None,
        )
    }

    pub(crate) fn prepare_for_keeper(
        &self,
        conn: &Connection,
        input: &Value,
        semantic: Option<sources::Semantic<'_>>,
        copy: Prepared<'_>,
        coverage: &mut messages::Coverage,
        timing: &mut HistorySearchTiming,
    ) -> Result<PreparedHistory, String> {
        self.prepare_inner(
            conn,
            input,
            semantic,
            None,
            false,
            copy,
            Some(coverage),
            Some(timing),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn prepare_inner(
        &self,
        conn: &Connection,
        input: &Value,
        semantic: Option<sources::Semantic<'_>>,
        rerank_pool: Option<usize>,
        summaries_only: bool,
        copy: Prepared<'_>,
        coverage: Option<&mut messages::Coverage>,
        mut timing: Option<&mut HistorySearchTiming>,
    ) -> Result<PreparedHistory, String> {
        if input.get("order").is_some() {
            return Err(ORDER_REMOVED.into());
        }
        let query = checked_query(
            "history_search",
            input,
            &["from", "to", "include_agent", "about_memory"],
        )?;
        let dates = super::date_range(input)?;
        let multiplier = limit(input, 1, 3);
        let limit = 4 * multiplier;
        let depth = (limit * 3).max(super::DEFAULT_LIMIT).max(NEWEST_RANK_LIMIT);
        let depth = depth.max(rerank_pool.map_or(0, |pool| pool.max(rerank::LANE_LIMIT)));
        let include_agent = input["include_agent"].as_bool().unwrap_or(false);
        let project = &self.project;
        let mut lab_coverage = coverage
            .is_none()
            .then(|| self.coverage.lock().expect("lab history coverage"));
        let coverage =
            coverage.unwrap_or_else(|| lab_coverage.as_deref_mut().expect("lab coverage"));
        let probes = text::literal_probes(query);
        let mut found = self.find(
            conn,
            copy,
            &Search {
                messages: messages::Query {
                    text: query,
                    limit: depth,
                    probes: &probes,
                    dates,
                    visible: None,
                },
                semantic,
                summaries_only,
                include_agent,
            },
            coverage,
            timing.as_deref_mut(),
        )?;
        drop(lab_coverage);
        if let Some(timing) = timing.as_ref() {
            timing.check()?;
        }
        let commit_limit = 3 * multiplier;
        let keep = NEWEST_RANK_LIMIT.max(rerank_pool.unwrap_or(0));
        let mut halves = rerank_pool.is_some().then(sources::Halves::default);
        let commits = if summaries_only {
            Vec::new()
        } else {
            sources::ranked_commits(
                conn,
                project,
                query,
                depth,
                keep,
                dates,
                semantic,
                halves.as_mut(),
                timing,
            )
        };
        for (group, source) in [
            (&mut found.summaries, conn),
            (&mut found.people, copy.people),
            (&mut found.agents, conn),
        ] {
            rank_across_sessions(group);
            group.truncate(keep);
            for hit in group {
                hit.complete(source, query, self.excerpt_chars)?;
            }
        }
        let Found {
            summaries,
            people,
            agents,
            skipped,
        } = found;
        let mut groups = vec![Group::new("summaries", "Summaries", limit, summaries)];
        if !summaries_only {
            groups.push(Group::new("people", "The person's messages", limit, people));
            groups.push(Group::new(
                "commits",
                "Commits",
                commit_limit,
                commits.into_iter().map(Evidence::commit).collect(),
            ));
            if let Some(halves) = halves {
                groups[2].rerank_candidates = rerank::fuse(&rerank::Lanes {
                    git_fts: halves.words.into_iter().map(Hit::Commit).collect(),
                    git_vector: halves.meaning.into_iter().map(Hit::Commit).collect(),
                    ..Default::default()
                })
                .into_iter()
                .map(|hit| match hit {
                    Hit::Commit(hit) => Evidence::commit(hit),
                    _ => unreachable!("only commits were fused"),
                })
                .collect();
            }
            if include_agent {
                groups.push(Group::new("agents", "Agent messages", limit, agents));
            }
        }
        if let Some(pool) = rerank_pool {
            for group in &mut groups {
                let source = if group.key == "people" {
                    copy.people
                } else {
                    conn
                };
                if group.rerank_candidates.is_empty() {
                    group.rerank_candidates = group.hits.iter().take(pool).cloned().collect();
                } else {
                    group.rerank_candidates.truncate(pool);
                }
                group.documents = group
                    .rerank_candidates
                    .iter()
                    .map(|hit| hit.document(source, project, &self.scope))
                    .collect::<Result<_, String>>()?;
            }
        }
        Ok(PreparedHistory {
            skipped,
            groups,
            excerpt_chars: self.excerpt_chars,
        })
    }

    /// The ranked hits of each kind, best of each chat, not yet completed.
    fn find(
        &self,
        conn: &Connection,
        copy: Prepared<'_>,
        wanted: &Search<'_>,
        coverage: &mut messages::Coverage,
        mut timing: Option<&mut HistorySearchTiming>,
    ) -> Result<Found, String> {
        #[cfg(test)]
        if copy.direct {
            return direct_search::find(self, conn, copy.people, wanted, coverage);
        }
        let mut found = Found {
            skipped: self.scope.skipped,
            ..Found::default()
        };
        let query = &wanted.messages;
        if !wanted.summaries_only {
            let chats: Vec<_> = self
                .sessions
                .iter()
                .filter(|session| !session.ambiguous)
                .filter_map(|session| Some((session, session.stored.as_ref()?)))
                .collect();
            HistorySearchTiming::measure(
                timing.as_deref_mut(),
                |t| &mut t.fts,
                || {
                    found.people = chat_messages(copy.people, &chats, query, LabRole::Person);
                    if !wanted.include_agent {
                        return;
                    }
                    // A chat whose rows the map lacks is read on its own.
                    let (mapped, others): (Vec<_>, Vec<_>) = chats
                        .iter()
                        .map(|&(session, name)| {
                            let reach = messages::reach(conn, coverage, name, query.dates);
                            (session, name, reach)
                        })
                        .partition(|(_, _, reach)| {
                            matches!(reach, messages::Reach::Mapped | messages::Reach::Paired)
                        });
                    let mapped: Vec<_> = mapped
                        .into_iter()
                        .map(|(session, name, _)| (session, name))
                        .collect();
                    found.agents = chat_messages(conn, &mapped, query, LabRole::Agent);
                    for (session, name, reach) in &others {
                        found.agents.extend(messages_found(
                            session,
                            name,
                            messages::rank_chat(conn, name, query, reach, LabRole::Agent),
                        ));
                    }
                },
            );
        }
        let words = copy.words.wanted(query.text);
        for session in &self.sessions {
            if let Some(timing) = timing.as_ref() {
                timing.check()?;
            }
            if session.ambiguous {
                found.skipped += 1;
            }
            found.summaries.extend(summary_hits(
                conn,
                &self.project,
                session,
                (copy.words.of(&session.id), &words),
                wanted,
                timing.as_deref_mut(),
            ));
        }
        Ok(found)
    }
}

/// What a history search looks for.
struct Search<'a> {
    /// The query, how many hits of each kind to take from a chat, and the
    /// dates.
    messages: messages::Query<'a>,
    semantic: Option<sources::Semantic<'a>>,
    summaries_only: bool,
    include_agent: bool,
}

#[derive(Default)]
struct Found {
    summaries: Vec<Evidence>,
    people: Vec<Evidence>,
    agents: Vec<Evidence>,
    skipped: usize,
}

pub(crate) struct PreparedHistory {
    excerpt_chars: usize,
    skipped: usize,
    pub(crate) groups: Vec<Group>,
}

pub(crate) struct SearchResult {
    pub(crate) text: String,
    pub(crate) shown: Vec<String>,
    pub(crate) log: SearchLog,
}

#[derive(Serialize)]
pub(crate) struct SearchLog {
    reranked: BTreeMap<&'static str, bool>,
    not_reranked: BTreeMap<&'static str, String>,
    hits: Vec<LoggedHit>,
}

#[derive(Serialize)]
struct LoggedHit {
    group: &'static str,
    #[serde(rename = "ref")]
    reference: String,
    date: String,
    score: Option<f64>,
    rank: Option<usize>,
    passed: bool,
    section: Option<&'static str>,
}

impl PreparedHistory {
    pub(crate) fn scoring_order(&mut self) -> impl Iterator<Item = &mut Group> {
        let mut groups: Vec<_> = self.groups.iter_mut().collect();
        // Keep the model's display and the pooled tie order unchanged.
        groups.sort_by_key(|group| match group.key {
            "people" => 0,
            "summaries" => 1,
            "commits" => 2,
            _ => 3,
        });
        groups.into_iter()
    }

    pub(crate) fn render(
        self,
        scope: &HistoryScope,
        floor: Option<f64>,
        summaries_only: bool,
        created: Option<i64>,
        status: impl Fn(&str) -> &'static str,
        unscored_reason: &str,
    ) -> SearchResult {
        const MOST: &str = "Most relevant";
        const NEWEST: &str = "Newest about this";
        let omitted = |count| {
            format!("\n\n{count} history hits left out to fit the reply. Narrow the query or date range.")
        };
        let reserve = omitted(usize::MAX);
        let mut hidden = 0;
        let mut text = Vec::new();
        let mut shown = Vec::new();
        let mut log = SearchLog {
            reranked: BTreeMap::new(),
            not_reranked: BTreeMap::new(),
            hits: Vec::new(),
        };
        if self.skipped != 0 {
            text.push(format!("{} sessions skipped: ambiguous id", self.skipped));
        }
        let (floor, ranks) = pooled_floor(&self.groups, floor);
        let now = crate::memory_writes::now_ms();
        for (group_index, group) in self.groups.iter().enumerate() {
            let first_log = log.hits.len();
            let first_shown = shown.len();
            let reranked = group.hits.iter().any(|hit| hit.rerank_score.is_some());
            log.reranked.insert(group.key, reranked);
            if !reranked {
                log.not_reranked.insert(
                    group.key,
                    group
                        .rerank_skip
                        .as_deref()
                        .unwrap_or(unscored_reason)
                        .to_owned(),
                );
            }
            let passes = |hit: &Evidence| {
                hit.rerank_score
                    .zip(floor)
                    .is_some_and(|(score, floor)| score >= floor)
            };
            let omit = group.key == "commits"
                && (reranked || (group.hits.is_empty() && !ranks.is_empty()))
                && !group.hits.iter().any(passes);
            let limit = if summaries_only { 2 } else { group.limit };
            let most: Vec<_> = (0..group.hits.len())
                .take(if omit { 0 } else { limit })
                .collect();
            let mut newest: Vec<_> = group
                .hits
                .iter()
                .enumerate()
                .skip(limit)
                .filter(|(i, hit)| {
                    if reranked {
                        passes(hit)
                    } else {
                        *i < NEWEST_RANK_LIMIT
                    }
                })
                .collect();
            newest.sort_by_key(|(_, hit)| Reverse(hit.date.newest_key()));
            newest.truncate(3);
            let newest: Vec<_> = newest.into_iter().map(|(index, _)| index).collect();
            for (index, hit) in group.hits.iter().enumerate() {
                let section = if most.contains(&index) {
                    Some(MOST)
                } else if newest.contains(&index) {
                    Some(NEWEST)
                } else {
                    None
                };
                log.hits.push(LoggedHit {
                    group: group.key,
                    reference: hit.reference(scope),
                    date: hit.date.render(),
                    score: hit.rerank_score,
                    rank: ranks.get(&(group_index, index)).copied(),
                    passed: passes(hit),
                    section,
                });
            }
            if omit {
                text.push("Commits: none relevant".into());
                continue;
            }
            let mut section = |indices: Vec<usize>, empty: &str| {
                if indices.is_empty() {
                    return empty.to_owned();
                }
                indices
                    .into_iter()
                    .enumerate()
                    .map(|(index, hit_index)| {
                        let hit = &group.hits[hit_index];
                        let mut marks = String::new();
                        if matches!(hit.hit, Hit::Chunk(_)) {
                            let reference = hit.reference(scope);
                            marks.push_str(status(&reference));
                            shown.push(reference);
                        }
                        if hit
                            .date
                            .end()
                            .zip(created)
                            .is_some_and(|(hit, created)| hit < created)
                        {
                            marks.push_str(" (older than the memory)");
                        }
                        hit.render(index + 1, now, scope, &marks, self.excerpt_chars)
                    })
                    .collect::<Vec<_>>()
                    .join("\n\n")
            };
            text.push(format!(
                "## {}\n### {MOST}\n{}\n\n### {NEWEST}\n{}",
                group.title,
                section(most, "none"),
                section(newest, "none newer than the hits above")
            ));
            if !search_fits(&text.join("\n\n"), &reserve) {
                text.pop();
                shown.truncate(first_shown);
                for hit in &mut log.hits[first_log..] {
                    hidden += usize::from(hit.section.take().is_some());
                }
            }
        }
        let mut text = text.join("\n\n");
        if hidden > 0 {
            text.push_str(&omitted(hidden));
        }
        SearchResult { text, shown, log }
    }
}

fn pooled_floor(
    groups: &[Group],
    explicit: Option<f64>,
) -> (Option<f64>, BTreeMap<(usize, usize), usize>) {
    let mut pool: Vec<_> = groups
        .iter()
        .enumerate()
        .flat_map(|(g, group)| {
            group
                .hits
                .iter()
                .enumerate()
                .filter_map(move |(h, hit)| hit.rerank_score.map(|score| ((g, h), score)))
        })
        .collect();
    pool.sort_by(|(_, first), (_, second)| second.total_cmp(first));
    // The rank cutoff gives small searches a useful floor without comparing
    // scores to a fixed value on a scale that depends on the reranker.
    let positions = pool.len().div_ceil(3).max(5).min(pool.len());
    let floor = explicit.or_else(|| positions.checked_sub(1).map(|i| pool[i].1));
    let ranks = pool
        .into_iter()
        .enumerate()
        .map(|(i, (key, _))| (key, i + 1))
        .collect();
    (floor, ranks)
}

pub(crate) struct Group {
    key: &'static str,
    title: &'static str,
    limit: usize,
    hits: Vec<Evidence>,
    rerank_candidates: Vec<Evidence>,
    pub(crate) documents: Vec<String>,
    pub(crate) rerank_skip: Option<String>,
}

impl Group {
    fn new(key: &'static str, title: &'static str, limit: usize, hits: Vec<Evidence>) -> Self {
        Self {
            key,
            title,
            limit,
            hits,
            rerank_candidates: Vec::new(),
            documents: Vec::new(),
            rerank_skip: None,
        }
    }

    pub(crate) fn reorder(&mut self, scores: &[f64]) {
        if scores.is_empty() || scores.len() > self.rerank_candidates.len() {
            return;
        }
        let mut candidates = std::mem::take(&mut self.rerank_candidates).into_iter();
        let mut ranked: Vec<_> = scores.iter().copied().zip(&mut candidates).collect();
        // Equal scores retain the candidates' existing order. A small configured pool only
        // reorders its candidates, never removes the group's other results.
        ranked.sort_by(|(left, _), (right, _)| right.partial_cmp(left).unwrap_or(Ordering::Equal));
        let keys: BTreeSet<_> = ranked
            .iter()
            .map(|(_, hit)| hit.identity())
            .chain(candidates.as_slice().iter().map(Evidence::identity))
            .collect();
        self.hits.retain(|hit| !keys.contains(&hit.identity()));
        self.hits.splice(
            ..0,
            ranked
                .into_iter()
                .map(|(score, mut hit)| {
                    hit.rerank_score = Some(score);
                    hit
                })
                .chain(candidates),
        );
    }
}

/// The project's worker chats. What stands in one as the user's message is the
/// task an agent wrote, not the person's words. A project can have thousands
/// of them, each search query runs once per chat, and ties between chats go to
/// the lower message number, so their first messages would hide the person's.
fn worker_sessions(conn: &Connection, project: &str) -> Result<BTreeSet<String>, String> {
    conn.prepare(
        "SELECT p.session_id FROM session_projects p
           JOIN session_meta m ON m.session_id = p.session_id AND m.harness = p.harness
          WHERE p.project_path = ?1 AND m.is_subagent = ?2",
    )
    .map_err(show)?
    .query_map(
        params![
            project,
            crate::preset::HistorySource::Subagent.column_value()
        ],
        |row| row.get(0),
    )
    .map_err(show)?
    .collect::<rusqlite::Result<_>>()
    .map_err(show)
}

/// Where one chat's raw messages are, and whether another chat's may be
/// mixed with them.
struct RawChat {
    stored: Option<StorageName>,
    ambiguous: bool,
}

impl RawChat {
    fn read(
        conn: &Connection,
        project: &str,
        harness: &str,
        session: &str,
    ) -> Result<Self, String> {
        let stored = storage_of(conn, harness, session).map_err(show)?;
        // Raw message indexes cannot separate harnesses. Inspect the indexed
        // records for this id once per frozen copy, even when a second harness has
        // its own evidence but has not been entered in the project map. The
        // records of the messages themselves carry the storage name.
        let ambiguous = conn.query_row(
            "WITH mapped AS (SELECT harness FROM session_projects WHERE session_id=?1 AND project_path=?2)
             SELECT EXISTS(SELECT 1 FROM session_projects WHERE session_id=?1 AND project_path<>?2)
                 OR EXISTS(SELECT 1 FROM compartments WHERE session_id=?1 AND harness NOT IN mapped)
                 OR EXISTS(SELECT 1 FROM message_history_index WHERE session_id=?1 AND harness NOT IN mapped)
                 OR EXISTS(SELECT 1 FROM message_history_source WHERE session_id=?3 AND harness<>?4)",
            params![
                session,
                project,
                stored.as_ref().map(StorageName::session),
                stored.as_ref().map(StorageName::harness)
            ],
            |row| row.get(0),
        ).map_err(show)?;
        Ok(Self { stored, ambiguous })
    }

    /// The chat's own messages, when they can be told from another chat's.
    fn own(&self) -> Option<&StorageName> {
        self.stored.as_ref().filter(|_| !self.ambiguous)
    }
}

fn chat_messages(
    conn: &Connection,
    chats: &[(&HistorySession, &StorageName)],
    query: &messages::Query<'_>,
    role: LabRole,
) -> Vec<Evidence> {
    let names: Vec<_> = chats.iter().map(|(_, name)| *name).collect();
    messages::rank_each_chat(conn, &names, query, role)
        .into_iter()
        .zip(chats)
        .flat_map(|(ranked, (session, name))| messages_found(session, name, ranked))
        .collect()
}

fn messages_found(
    session: &HistorySession,
    name: &StorageName,
    ranked: Vec<messages::RankedMessage>,
) -> Vec<Evidence> {
    ranked
        .into_iter()
        .enumerate()
        .map(|(rank, message)| {
            let hit = message.into_uncut_hit();
            Evidence {
                date: EvidenceDate::Instant(None),
                headline: None,
                order: hit.number,
                rank: contribution(rank),
                rerank_score: None,
                session: Some(session.id.clone()),
                stored: Some(name.id().clone()),
                hit: Hit::Message(hit),
                missing: Some(Missing::Excerpt),
            }
        })
        .collect()
}

#[derive(Clone, Copy)]
struct SummaryRange {
    start: DateTime<Utc>,
    end: DateTime<Utc>,
}

impl SummaryRange {
    fn render(self) -> String {
        let start = self.start.date_naive();
        let end = self.end.date_naive();
        if start == end {
            start.to_string()
        } else {
            format!("{start}..{end}")
        }
    }
}

#[derive(Default)]
struct IndexedTimes(Vec<(i64, DateTime<Utc>)>);

impl IndexedTimes {
    /// The times of the chat's own messages. The message-time map is keyed by
    /// session ID alone, so a mixed ID gives none.
    fn of(conn: &Connection, raw: &RawChat) -> Result<Self, String> {
        raw.own()
            .map_or_else(|| Ok(Self::default()), |name| Self::load(conn, name.id()))
    }

    fn load(conn: &Connection, stored: &StorageId) -> Result<Self, String> {
        // The frozen store never changes during the run. Read the usable times
        // once, in ordinal order, for all later summary searches in this session.
        let mut statement = conn
            .prepare_cached(
                "SELECT message_ordinal, message_time_ms FROM message_fts_rowid_map
                  WHERE session_id = ?1 AND message_time_ms > 0 ORDER BY message_ordinal",
            )
            .map_err(show)?;
        let through = crate::storage_name::rows_through_id(conn, stored).map_err(show)?;
        let mut rows = statement.query([stored]).map_err(show)?;
        let mut times = Vec::new();
        while let Some(row) = rows.next().map_err(show)? {
            if row.get::<_, i64>(0).map_err(show)? > through {
                break;
            }
            if let Some(time) = DateTime::from_timestamp_millis(row.get(1).map_err(show)?) {
                times.push((row.get(0).map_err(show)?, time));
            }
        }
        Ok(Self(times))
    }

    fn inside(&self, start: i64, end: i64) -> (usize, &[(i64, DateTime<Utc>)]) {
        let first = self.0.partition_point(|(ordinal, _)| *ordinal < start);
        let rest = &self.0[first..];
        let inside = rest.partition_point(|(ordinal, _)| *ordinal <= end);
        (first, &rest[..inside])
    }

    /// The dates of a summary of messages `start..=end`, by the rule history
    /// headings use ([`crate::summary::dates::summary_times`]).
    fn range(&self, start: i64, end: i64) -> Option<SummaryRange> {
        let (start, end) = crate::summary::dates::summary_times(self, start, end)?;
        Some(SummaryRange { start, end })
    }

    fn matches(&self, start: i64, end: i64, bounds: Option<messages::DateRange>) -> bool {
        bounds.is_none_or(|bounds| {
            self.range(start, end).is_some_and(|range| {
                range.start.timestamp_millis() <= bounds.to
                    && range.end.timestamp_millis() >= bounds.from
            })
        })
    }
}

impl crate::summary::dates::TimedMessages for IndexedTimes {
    type Time = DateTime<Utc>;
    fn first_in(&self, start: i64, end: i64) -> Option<DateTime<Utc>> {
        self.inside(start, end).1.first().map(|(_, time)| *time)
    }
    fn last_in(&self, start: i64, end: i64) -> Option<DateTime<Utc>> {
        self.inside(start, end).1.last().map(|(_, time)| *time)
    }
    fn last_before(&self, number: i64) -> Option<DateTime<Utc>> {
        let first = self.0.partition_point(|(ordinal, _)| *ordinal < number);
        first.checked_sub(1).map(|index| self.0[index].1)
    }
    fn first_after(&self, number: i64) -> Option<DateTime<Utc>> {
        let after = self.0.partition_point(|(ordinal, _)| *ordinal <= number);
        self.0.get(after).map(|(_, time)| *time)
    }
}

pub(crate) struct Timeline {
    summaries: Vec<Summary>,
}

#[derive(Clone)]
pub(crate) struct Summary {
    id: i64,
    start: i64,
    end: i64,
    title: String,
    days: Option<SummaryRange>,
    message_times: Option<(i64, i64)>,
}

impl Timeline {
    /// The summaries of one session, for a reference a memory or a search hit
    /// gives. A reference names a session and message numbers but not the host
    /// program (OpenCode, Pi, a runner) the session ran under, and two hosts
    /// can use the same session id. When the project has that id under more
    /// than one host, nothing is returned: reading one host's history for
    /// another's reference would be a wrong answer that looks right.
    pub(crate) fn load(
        conn: &Connection,
        project: &str,
        session: &str,
    ) -> Result<Option<Self>, String> {
        Self::load_mapped(conn, project, session, true)
    }

    fn load_mapped(
        conn: &Connection,
        project: &str,
        session: &str,
        for_origin: bool,
    ) -> Result<Option<Self>, String> {
        let (mapped, harness): (i64, Option<String>) = conn
            .query_row(
                &format!(
                    "SELECT CASE WHEN MAX({}) THEN 0 ELSE COUNT(DISTINCT p.harness) END, MIN(p.harness)
                     FROM session_projects p WHERE p.project_path = ?1 AND p.session_id = ?2",
                    crate::preset::HistorySource::is_clean_slate("p"),
                ),
                params![project, session],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .map_err(show)?;
        let Some(harness) = harness.filter(|_| mapped == 1) else {
            return Ok(None);
        };
        let raw = RawChat::read(conn, project, &harness, session)?;
        if raw.ambiguous && for_origin {
            return Ok(None);
        }
        let times = IndexedTimes::of(conn, &raw)?;
        let mut statement = conn
            .prepare_cached(
                "SELECT c.id, c.start_message, c.end_message, c.title FROM compartments c
              JOIN session_projects p ON p.session_id = c.session_id AND p.harness = c.harness
              WHERE c.session_id = ?1 AND p.project_path = ?2
              ORDER BY c.start_message, c.end_message, c.id",
            )
            .map_err(show)?;
        let summaries = statement
            .query_map(params![session, project], |row| {
                let (start, end) = (row.get(1)?, row.get(2)?);
                let (_, inside) = times.inside(start, end);
                let message_times = inside.iter().map(|(_, time)| time.timestamp_millis()).fold(
                    None::<(i64, i64)>,
                    |range, time| {
                        Some(range.map_or((time, time), |(first, last)| {
                            (first.min(time), last.max(time))
                        }))
                    },
                );
                Ok(Summary {
                    id: row.get(0)?,
                    start,
                    end,
                    title: row.get(3)?,
                    days: times.range(start, end),
                    message_times,
                })
            })
            .map_err(show)?
            .collect::<rusqlite::Result<_>>()
            .map_err(show)?;
        Ok(Some(Self { summaries }))
    }

    pub(crate) fn origin(&self, spans: &[(i64, i64)], created: i64) -> Option<Origin> {
        let valid = || {
            spans
                .iter()
                .copied()
                .filter(|&(start, end)| start >= 0 && end >= start)
        };
        let covers = |start, end| {
            self.summaries
                .iter()
                .find(|s| s.start <= start && end <= s.end)
        };
        let all = valid()
            .map(|(start, _)| start)
            .min()
            .zip(valid().map(|(_, end)| end).max());
        let (summary, later) =
            if let Some(summary) = all.and_then(|(start, end)| covers(start, end)) {
                (summary, false)
            } else if let Some(summary) = valid().find_map(|(start, end)| covers(start, end)) {
                (summary, true)
            } else if let Some(summary) = self.summaries.iter().find(|s| {
                s.message_times
                    .is_some_and(|(start, end)| start <= created && created <= end)
            }) {
                (summary, false)
            } else {
                let earlier = self
                    .summaries
                    .iter()
                    .filter_map(|s| {
                        let (_, end) = s.message_times?;
                        (end < created).then_some((end, s))
                    })
                    .max_by_key(|&(end, s)| (end, s.start, s.id))?
                    .1;
                (earlier, false)
            };
        Some(Origin {
            summary: summary.clone(),
            later,
        })
    }
}

pub(crate) struct Origin {
    summary: Summary,
    later: bool,
}

impl Origin {
    pub(crate) fn reference(&self, scope: &HistoryScope, session: &str) -> String {
        self.summary.reference(scope, session)
    }

    pub(crate) fn label(&self, scope: &HistoryScope, session: &str) -> String {
        format!(
            "{}{}",
            self.summary.label(scope, session),
            if self.later { " and later" } else { "" }
        )
    }

    pub(crate) fn render(
        &self,
        conn: &Connection,
        scope: &HistoryScope,
        session: &str,
    ) -> Result<String, String> {
        let body = summary_body(conn, self.summary.id)?;
        let (body, cut) = char_prefix(&body, 4_000);
        Ok(format!(
            "{}\n{body}{}",
            self.label(scope, session),
            if cut {
                "\n[origin text cut at 4,000 characters; use history_read for the rest]"
            } else {
                ""
            }
        ))
    }
}

impl Summary {
    fn reference(&self, scope: &HistoryScope, session: &str) -> String {
        scope
            .reference(session, format_args!("{}-{}", self.start, self.end))
            .expect("summary is in the history scope")
    }

    fn label(&self, scope: &HistoryScope, session: &str) -> String {
        let days = self
            .days
            .map_or_else(|| "unknown".to_owned(), SummaryRange::render);
        format!(
            "ref={} date={days} title={}",
            self.reference(scope, session),
            self.title.replace(['\r', '\n'], " ")
        )
    }

    fn dates_match(&self, dates: messages::DateRange) -> bool {
        self.days.is_some_and(|range| {
            range.start.timestamp_millis() <= dates.to && range.end.timestamp_millis() >= dates.from
        })
    }
}

fn summary_body(conn: &Connection, id: i64) -> Result<String, String> {
    conn.query_row(
        "SELECT COALESCE(NULLIF(p1, ''), content) FROM compartments WHERE id = ?1",
        [id],
        |row| row.get(0),
    )
    .map_err(show)
}

fn char_prefix(text: &str, limit: usize) -> (&str, bool) {
    match text.char_indices().nth(limit) {
        Some((end, _)) => (&text[..end], true),
        None => (text, false),
    }
}

#[derive(Clone, Copy)]
enum Position {
    Summary(i64, i64),
    Person(i64),
}

/// A reference as written: an optional chat label, then a summary's range or
/// a message's number. A `history:` prefix is not a label.
fn parse_ref(reference: &str) -> Option<(Option<&str>, Position)> {
    let reference = reference.trim();
    let reference = reference
        .strip_prefix("history:")
        .map_or(reference, str::trim_start);
    let (label, position) = reference
        .split_once(':')
        .map_or((None, reference), |(label, position)| {
            (Some(label), position)
        });
    let number = |s: &str| {
        s.bytes()
            .all(|b| b.is_ascii_digit())
            .then(|| s.parse::<i64>().ok())
            .flatten()
    };
    let position = if let Some((start, end)) = position.split_once('-') {
        let (start, end) = (number(start)?, number(end)?);
        (start <= end).then_some(Position::Summary(start, end))?
    } else {
        Position::Person(number(position).filter(|n| *n > 0)?)
    };
    Some((label, position))
}

/// A reference to look up, and how its caller words a refusal.
struct Asked<'a> {
    /// What the caller calls the reference, such as `history_read ref`.
    what: &'static str,
    reference: &'a str,
    /// Whether a refusal gives the date and title of each summary it offers.
    titles: bool,
    /// The refusal of a reference that is not written as one.
    invalid: &'a dyn Fn() -> String,
}

struct StoredRange<'a> {
    session: &'a str,
    id: i64,
    start: i64,
    end: i64,
}

impl HistoryScope {
    fn ref_error(&self, reference: &str) -> String {
        format!(
            "history_read ref must name a stored summary as {}{}; got {reference:?}",
            self.reference_form(),
            self.label_error()
        )
    }

    pub(crate) fn citation(
        &self,
        conn: &Connection,
        project: &str,
        reference: &str,
    ) -> Result<String, String> {
        let invalid = || self.ref_error(reference);
        self.resolve_citation(
            conn,
            project,
            &Asked {
                what: "history ref",
                reference,
                titles: false,
                invalid: &invalid,
            },
        )
    }

    pub(crate) fn verdict_citation(
        &self,
        conn: &Connection,
        project: &str,
        reference: &str,
    ) -> Result<String, String> {
        let invalid = || {
            let label = if self.labelled { "<label>:" } else { "" };
            format!(
                "history evidence ref must name an existing summary ({label}<start>-<end>) or person's message ({label}<number>), with an optional history: prefix{}; got {reference:?}",
                self.label_error()
            )
        };
        self.resolve_citation(
            conn,
            project,
            &Asked {
                what: "history evidence ref",
                reference,
                titles: false,
                invalid: &invalid,
            },
        )
    }

    pub(crate) fn shown_summaries(
        conn: &Connection,
        project: &str,
        selected: Option<&[String]>,
        references: &[String],
    ) -> Result<BTreeSet<String>, String> {
        let scope = Self::load(conn, project, selected, false)?;
        references
            .iter()
            .map(|reference| {
                let invalid = || {
                    format!(
                        "history_shown ref must name a stored summary as {}{}; got {reference:?}",
                        scope.reference_form(),
                        scope.label_error()
                    )
                };
                if !matches!(parse_ref(reference), Some((_, Position::Summary(..)))) {
                    return Err(invalid());
                }
                scope.resolve_citation(
                    conn,
                    project,
                    &Asked {
                        what: "history_shown ref",
                        reference,
                        titles: false,
                        invalid: &invalid,
                    },
                )
            })
            .collect()
    }

    /// The proper reference of the summary or message that `asked` names.
    fn resolve_citation(
        &self,
        conn: &Connection,
        project: &str,
        asked: &Asked<'_>,
    ) -> Result<String, String> {
        let (session, position) = self.resolve(conn, project, asked)?;
        match position {
            Position::Summary(start, end) => self.reference(session, format_args!("{start}-{end}")),
            Position::Person(number) => {
                let raw = self.raw(conn, project, session)?;
                let message = raw
                    .own()
                    .map(|name| people::message(conn, name.id(), number))
                    .transpose()?
                    .flatten();
                message.and_then(|_| self.reference(session, number))
            }
        }
        .ok_or_else(asked.invalid)
    }

    /// The chat that `asked` points into. A range is looked up under its label
    /// first, then in every chat of the scope, where it must be the only one.
    /// A message number repeats in every chat, so only its label finds it; the
    /// caller checks that the message exists.
    fn resolve(
        &self,
        conn: &Connection,
        project: &str,
        asked: &Asked<'_>,
    ) -> Result<(&str, Position), String> {
        let Asked {
            what, reference, ..
        } = asked;
        let (label, position) = parse_ref(reference).ok_or_else(asked.invalid)?;
        let named = self.lookup(label);
        let (start, end) = match position {
            Position::Summary(start, end) => (start, end),
            Position::Person(number) => {
                return match named {
                    Some(session) => Ok((session, position)),
                    None if self.labelled => Err(format!(
                        "{what} {reference:?} needs the label of its chat, as <label>:{number}, because message numbers repeat in every chat{}",
                        self.label_error()
                    )),
                    None => Err((asked.invalid)()),
                }
            }
        };
        if let Some(session) = named {
            let stored: bool = conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM compartments c
                 JOIN session_projects p ON p.session_id=c.session_id AND p.harness=c.harness
                 WHERE c.session_id=?1 AND p.project_path=?2 AND c.start_message=?3 AND c.end_message=?4)",
                params![session, project, start, end],
                |row| row.get(0),
            ).map_err(show)?;
            if stored {
                return Ok((session, position));
            }
        }
        let overlapping = self.overlapping(conn, project, named, (start, end))?;
        let exact: Vec<_> = overlapping
            .iter()
            .filter(|summary| (summary.start, summary.end) == (start, end))
            .collect();
        match exact[..] {
            [first, ref others @ ..]
                if others.iter().all(|other| other.session == first.session) =>
            {
                Ok((first.session, position))
            }
            [] => Err(self.not_stored(conn, project, asked, &overlapping)?),
            _ => Err(format!(
                "{what} {reference:?} matches a stored summary in several chats; use one of these refs: {}",
                self.references(exact)
            )),
        }
    }

    /// The scope's stored summaries that share a message with `start..=end`,
    /// those of the chat `first` before the others.
    fn overlapping(
        &self,
        conn: &Connection,
        project: &str,
        first: Option<&str>,
        (start, end): (i64, i64),
    ) -> Result<Vec<StoredRange<'_>>, String> {
        let mut statement = conn
            .prepare_cached(
                "SELECT c.session_id, c.id, c.start_message, c.end_message
                   FROM session_projects p
                   JOIN compartments c ON c.session_id = p.session_id AND c.harness = p.harness
                  WHERE p.project_path = ?1 AND c.start_message <= ?3 AND c.end_message >= ?2",
            )
            .map_err(show)?;
        let mut rows = statement
            .query(params![project, start, end])
            .map_err(show)?;
        let mut found = Vec::new();
        while let Some(row) = rows.next().map_err(show)? {
            let session: String = row.get(0).map_err(show)?;
            let Some((session, entry)) = self
                .sessions
                .get_key_value(&session)
                .filter(|(_, entry)| !entry.worker)
            else {
                continue;
            };
            let summary = StoredRange {
                session,
                id: row.get(1).map_err(show)?,
                start: row.get(2).map_err(show)?,
                end: row.get(3).map_err(show)?,
            };
            found.push((entry.number, summary));
        }
        found.sort_unstable_by_key(|(number, summary)| {
            (
                Some(summary.session) != first,
                *number,
                summary.start,
                summary.end,
                summary.id,
            )
        });
        Ok(found.into_iter().map(|(_, summary)| summary).collect())
    }

    fn references<'a>(&self, summaries: impl IntoIterator<Item = &'a StoredRange<'a>>) -> String {
        summaries
            .into_iter()
            .filter_map(|summary| {
                self.reference(
                    summary.session,
                    format_args!("{}-{}", summary.start, summary.end),
                )
            })
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// The refusal of a range that no single stored summary has.
    fn not_stored(
        &self,
        conn: &Connection,
        project: &str,
        asked: &Asked<'_>,
        overlapping: &[StoredRange<'_>],
    ) -> Result<String, String> {
        const MOST: usize = 8;
        let Asked {
            what, reference, ..
        } = asked;
        if overlapping.is_empty() {
            return Ok(format!(
                "{what} {reference:?}: no stored summary covers any of these messages"
            ));
        }
        let shown = &overlapping[..overlapping.len().min(MOST)];
        let more = match overlapping.len() - shown.len() {
            0 => String::new(),
            more => format!(" and {more} more"),
        };
        let mut answer = format!(
            "{what} {reference:?}: these messages are not stored as one summary. Stored summaries that overlap them:"
        );
        if !asked.titles {
            answer.push_str(&format!(" {}{more}", self.references(shown)));
            return Ok(answer);
        }
        let mut timelines = BTreeMap::new();
        for summary in shown {
            if !timelines.contains_key(summary.session) {
                timelines.insert(
                    summary.session,
                    Timeline::load_mapped(conn, project, summary.session, false)?,
                );
            }
            let stored = timelines[summary.session]
                .iter()
                .flat_map(|timeline| &timeline.summaries)
                .find(|stored| stored.id == summary.id);
            if let Some(stored) = stored {
                answer.push('\n');
                answer.push_str(&stored.label(self, summary.session));
            }
        }
        if !more.is_empty() {
            answer.push('\n');
            answer.push_str(more.trim_start());
        }
        Ok(answer)
    }
}

pub(crate) struct ReadHistory {
    pub(crate) text: String,
    pub(crate) opened: Vec<String>,
    pub(crate) opened_person: Option<String>,
}

pub(crate) fn history_read(
    conn: &Connection,
    project: &str,
    scope: &HistoryScope,
    input: &Value,
) -> Result<ReadHistory, String> {
    let shape_error = || {
        format!(
            "history_read needs ref {} (optionally with offset), or {}from and to{}",
            scope.reference_form(),
            if scope.has_session_field() {
                "session, "
            } else {
                ""
            },
            scope.label_error()
        )
    };
    let object = input.as_object().ok_or_else(shape_error)?;
    let reference = input["ref"].as_str().unwrap_or("");
    let ref_error = || scope.ref_error(reference);
    let (session, exact, offset, dates) = if let Some(reference) = object.get("ref") {
        if object.keys().any(|key| key != "ref" && key != "offset") {
            return Err(shape_error());
        }
        let (session, position) = scope.resolve(
            conn,
            project,
            &Asked {
                what: "history_read ref",
                reference: reference.as_str().unwrap_or(""),
                titles: true,
                invalid: &ref_error,
            },
        )?;
        let offset = match object.get("offset") {
            None => 0,
            Some(value) => value
                .as_u64()
                .and_then(|n| usize::try_from(n).ok())
                .ok_or("history_read offset must be a non-negative integer")?,
        };
        (session, Some(position), offset, None)
    } else {
        if object.len() != 2 + usize::from(scope.has_session_field())
            || !input["from"].is_string()
            || !input["to"].is_string()
        {
            return Err(shape_error());
        }
        let dates = super::date_range(input)?;
        if scope.whole_project {
            let timelines = scope
                .sessions
                .keys()
                .map(|session| {
                    Ok((
                        session,
                        Timeline::load_mapped(conn, project, session, false)?,
                    ))
                })
                .collect::<Result<Vec<_>, String>>()?;
            let mut matches: Vec<_> = timelines
                .iter()
                .flat_map(|(session, timeline)| {
                    timeline
                        .iter()
                        .flat_map(|timeline| &timeline.summaries)
                        .filter(|s| dates.is_none_or(|range| s.dates_match(range)))
                        .map(|summary| (session.as_str(), summary))
                })
                .collect();
            matches.sort_by_key(|(session, summary)| {
                (
                    summary.message_times.map(|(start, _)| start),
                    *session,
                    summary.start,
                )
            });
            return render_read(conn, scope, &matches, None, String::new());
        }
        let session = scope
            .lookup(input["session"].as_str())
            .ok_or_else(shape_error)?;
        (session, None, 0, dates)
    };
    let timeline = Timeline::load_mapped(conn, project, session, false)?
        .ok_or("history_read could not resolve the session in the frozen store")?;
    let mut prefix = String::new();
    let mut opened_person = None;
    if let Some(Position::Person(number)) = exact {
        let raw = scope.raw(conn, project, session)?;
        let Some(name) = raw.own() else {
            return Err(ref_error());
        };
        let Some((body, date)) = people::message(conn, name.id(), number)? else {
            return Err(ref_error());
        };
        if offset == 0 {
            let reference = scope
                .reference(session, number)
                .expect("message session is in scope");
            let date = format_date(date);
            let (body, cut) = char_prefix(&body, 1_500);
            let body = if cut {
                format!("{}…", char_prefix(body, 1_499).0.trim_end())
            } else {
                body.to_owned()
            };
            prefix = format!("The person's message {reference} ({date}):\n{body}\n\n");
            opened_person = Some(reference);
        }
    }
    let matches = timeline
        .summaries
        .iter()
        .filter(|s| {
            exact.is_none_or(|position| match position {
                Position::Summary(start, end) => (s.start, s.end) == (start, end),
                Position::Person(number) => s.start <= number && number <= s.end,
            }) && dates.is_none_or(|range| s.dates_match(range))
        })
        .map(|summary| (session, summary))
        .collect::<Vec<_>>();
    if exact.is_some() {
        match matches.len() {
            0 if matches!(exact, Some(Position::Person(_))) && offset == 0 => {
                return Ok(ReadHistory {
                    text: prefix + "No summary covers this message yet.",
                    opened: Vec::new(),
                    opened_person,
                });
            }
            0 => return Err(ref_error()),
            _ => {}
        }
    }
    if !prefix.is_empty() {
        prefix.push_str(if matches.len() == 1 {
            "The summary of the work it belongs to follows.\n"
        } else {
            "The summaries of the work it belongs to follow.\n"
        });
    }
    let place = exact.map(|_| offset);
    let mut result = render_read(conn, scope, &matches, place, prefix)?;
    result.opened_person = opened_person;
    Ok(result)
}

/// Print the summaries in `matches`. `place` is set when they are those that
/// cover one place, and is the character to start at; several can, because
/// neighbours share a message and a switched chat can have more than one
/// ending at the same message. A place gets all of them, as far as the answer
/// has room. A range of dates gets the first three, and names the next one.
fn render_read(
    conn: &Connection,
    scope: &HistoryScope,
    matches: &[(&str, &Summary)],
    place: Option<usize>,
    mut answer: String,
) -> Result<ReadHistory, String> {
    const CAP: usize = 16_000;
    let refer = |index: usize| {
        let (session, summary) = matches[index];
        summary.reference(scope, session)
    };
    let mut lengths = Vec::new();
    // Summaries with the same range have the same reference, which reads them
    // one after the other as one text. This is where a summary starts in it.
    let starts_at = |index: usize, lengths: &[usize]| -> usize {
        lengths
            .iter()
            .enumerate()
            .filter(|&(earlier, _)| earlier < index && refer(earlier) == refer(index))
            .map(|(_, length)| length)
            .sum()
    };
    let call = |reference: &str, offset: usize| {
        if offset == 0 {
            serde_json::json!({ "ref": reference })
        } else {
            serde_json::json!({ "ref": reference, "offset": offset })
        }
    };
    let more = |shown: usize, lengths: &[usize]| {
        let left = matches.len() - shown;
        if left == 0 {
            return String::new();
        }
        if place.is_none() {
            return format!(
                "\n\n{left} more summaries match. Next: history_read {}",
                call(&refer(shown), 0)
            );
        }
        const NAMED: usize = 8;
        let mut named = Vec::new();
        for index in shown..matches.len() {
            let reference = refer(index);
            if (shown..index).all(|earlier| refer(earlier) != reference) {
                named.push(call(&reference, starts_at(index, lengths)).to_string());
            }
        }
        let rest = named.len().saturating_sub(NAMED);
        named.truncate(NAMED);
        format!(
            "\n\n{left} more of these summaries: history_read {}{}",
            named.join(", "),
            if rest == 0 {
                String::new()
            } else {
                format!(" and {rest} more refs")
            }
        )
    };
    let limit = place.map_or(3, |_| matches.len());
    let mut skip = place.unwrap_or(0);
    let mut opened = Vec::new();
    let mut shown = 0;
    for (index, &(session, summary)) in matches.iter().take(limit).enumerate() {
        let whole = summary_body(conn, summary.id)?;
        let from = starts_at(index, &lengths);
        lengths.push(whole.chars().count());
        if skip >= lengths[index] && index + 1 < matches.len() && skip > 0 {
            skip -= lengths[index];
            continue;
        }
        let offset = std::mem::take(&mut skip);
        let header = format!(
            "{}{}\n",
            if shown == 0 { "" } else { "\n\n" },
            summary.label(scope, session)
        );
        let start = if offset == 0 {
            0
        } else {
            whole
                .char_indices()
                .nth(offset)
                .ok_or("history_read offset is past the end of the summary")?
                .0
        };
        let body = &whole[start..];
        let tail = more(index + 1, &lengths);
        let room = CAP
            .saturating_sub(answer.chars().count() + header.chars().count() + tail.chars().count());
        let (_, too_long) = char_prefix(body, room);
        if !too_long
            && room != 0
            && crate::tool_output::fits(&format!("{answer}{header}{body}{tail}"))
        {
            answer.push_str(&header);
            answer.push_str(body);
            shown += 1;
            if offset == 0 {
                opened.push(summary.reference(scope, session));
            }
        } else if shown != 0 {
            answer.push_str(&more(index, &lengths));
            return Ok(ReadHistory {
                text: answer,
                opened,
                opened_person: None,
            });
        } else {
            let next = |at| {
                format!(
                    "\n\nContinue this summary: history_read {}",
                    serde_json::json!({"ref":summary.reference(scope, session), "offset":at})
                )
            };
            let room = room.saturating_sub(next(offset.saturating_add(CAP)).chars().count());
            if room == 0 {
                return Err("history_read reference or title is too long to fit".into());
            }
            let (prefix, _) = char_prefix(body, room);
            let end = crate::tool_output::prefix_end(
                &format!("{answer}{header}"),
                prefix,
                &format!("{}{tail}", next(offset.saturating_add(CAP))),
            );
            if end == 0 {
                return Err("history_read reference or title is too long to fit".into());
            }
            let prefix = &prefix[..end];
            let cut = prefix
                .char_indices()
                .rev()
                .take(200)
                .find_map(|(i, c)| matches!(c, '\n' | '.' | '!' | '?').then_some(i + c.len_utf8()))
                .unwrap_or(prefix.len());
            let prefix = &prefix[..cut];
            answer.push_str(&format!(
                "{header}{prefix}{}{tail}",
                next(from + offset + prefix.chars().count())
            ));
            if offset == 0 {
                opened.push(summary.reference(scope, session));
            }
            return Ok(ReadHistory {
                text: answer,
                opened,
                opened_person: None,
            });
        }
    }
    if answer.is_empty() {
        answer.push_str("No summaries match.");
    } else {
        answer.push_str(&more(matches.len().min(limit), &lengths));
    }
    Ok(ReadHistory {
        text: answer,
        opened,
        opened_person: None,
    })
}

fn summary_hits(
    conn: &Connection,
    project: &str,
    session: &HistorySession,
    (summaries, words): (&[words::Summary], &[Option<u32>]),
    wanted: &Search<'_>,
    mut timing: Option<&mut HistorySearchTiming>,
) -> Vec<Evidence> {
    let messages::Query { limit, dates, .. } = wanted.messages;
    if dates.is_some() && session.times.0.is_empty() {
        return Vec::new();
    }
    let (words, excluded) = HistorySearchTiming::measure(
        timing.as_deref_mut(),
        |t| &mut t.fts,
        || lexical_summaries(session, summaries, words, limit, dates),
    );
    let meaning = wanted.semantic.map_or_else(Vec::new, |semantic| {
        HistorySearchTiming::measure(
            timing,
            |t| &mut t.vector,
            || {
                // The standard chunk search filters by exact boundary times.
                // Use the history ranges instead, with one extra slot per excluded summary.
                sources::search_chunks_in_project(
                    conn,
                    &session.id,
                    session.stored.as_ref().map(StorageName::id),
                    project,
                    limit + excluded,
                    None,
                    semantic,
                    None,
                )
                .into_iter()
                .filter(|hit| session.times.matches(hit.start, hit.end, dates))
                .take(limit)
                .collect()
            },
        )
    });
    let meaning = meaning.into_iter().map(|hit| (hit, None));
    let words = words.into_iter().map(|(hit, field)| (hit, Some(field)));
    let mut fused = BTreeMap::<_, (sources::ChunkHit, Option<words::Field>, f64)>::new();
    for lane in [meaning.collect::<Vec<_>>(), words.collect()] {
        for (rank, (hit, field)) in lane.into_iter().enumerate() {
            let weight = contribution(rank);
            let slot = fused.entry(hit.compartment_id);
            match slot {
                std::collections::btree_map::Entry::Occupied(mut slot) => {
                    let (prior, matched, score) = slot.get_mut();
                    *score += weight;
                    *matched = field;
                    prior.match_type = "lexical+semantic";
                }
                std::collections::btree_map::Entry::Vacant(slot) => {
                    slot.insert((hit, field, weight));
                }
            }
        }
    }
    fused
        .into_values()
        .map(|(hit, field, rank)| Evidence {
            date: EvidenceDate::Range(session.times.range(hit.start, hit.end)),
            headline: None,
            order: hit.start,
            rank,
            rerank_score: None,
            missing: field
                .map(Missing::Snippet)
                .or_else(|| hit.snippet.is_none().then_some(Missing::Opening)),
            hit: Hit::Chunk(hit),
            session: Some(session.id.clone()),
            stored: None,
        })
        .collect()
}

/// The chat's best summaries by words, with the text that matched, and how
/// many the dates leave out. Their titles and snippets are read later, for
/// those the search keeps.
fn lexical_summaries(
    session: &HistorySession,
    summaries: &[words::Summary],
    words: &[Option<u32>],
    limit: usize,
    dates: Option<messages::DateRange>,
) -> (Vec<(sources::ChunkHit, words::Field)>, usize) {
    let mut hits = Vec::new();
    let mut excluded = 0;
    for summary in summaries {
        if !session.times.matches(summary.start, summary.end, dates) {
            excluded += 1;
        } else if let Some((score, field)) = summary.best(words) {
            hits.push((summary, score, field));
        }
    }
    hits.sort_unstable_by(|(a, a_score, _), (b, b_score, _)| {
        b_score
            .total_cmp(a_score)
            .then(a.start.cmp(&b.start))
            .then(a.id.cmp(&b.id))
    });
    hits.truncate(limit);
    let hits = hits
        .into_iter()
        .map(|(summary, score, field)| {
            let hit = sources::ChunkHit {
                compartment_id: summary.id,
                title: String::new(),
                start: summary.start,
                end: summary.end,
                window: (summary.start, summary.end),
                score,
                match_type: "lexical",
                snippet: None,
            };
            (hit, field)
        })
        .collect();
    (hits, excluded)
}

/// What a hit still lacks when it is ranked. A search ranks thousands of
/// them and shows thirty, and cutting a passage out of a text is slow.
#[derive(Clone, Copy)]
enum Missing {
    /// A message's excerpt, first line and time. The hit has its whole text.
    Excerpt,
    /// A summary's title and the passage of this text that matched.
    Snippet(words::Field),
    /// The passage of a summary found by meaning, or its first lines.
    Opening,
}

#[derive(Clone)]
struct Evidence {
    hit: Hit,
    /// The hit's chat by its current id, the only one a reply names.
    session: Option<String>,
    /// Where a message hit's text is.
    stored: Option<StorageId>,
    date: EvidenceDate,
    headline: Option<String>,
    order: i64,
    rank: f64,
    rerank_score: Option<f64>,
    missing: Option<Missing>,
}

#[derive(Clone, Copy)]
enum EvidenceDate {
    Instant(Option<i64>),
    Range(Option<SummaryRange>),
}

impl EvidenceDate {
    fn newest_key(&self) -> Option<i64> {
        match self {
            Self::Range(range) => range
                .and_then(|range| range.end.date_naive().and_hms_opt(0, 0, 0))
                .map(|day| day.and_utc().timestamp_millis()),
            Self::Instant(at) => *at,
        }
    }

    fn end(&self) -> Option<i64> {
        match self {
            Self::Instant(at) => *at,
            Self::Range(range) => range.map(|range| range.end.timestamp_millis()),
        }
    }

    fn render(&self) -> String {
        match self {
            Self::Instant(at) => format_date(*at),
            Self::Range(range) => range.map_or_else(|| "unknown".to_owned(), SummaryRange::render),
        }
    }
}

impl Evidence {
    fn commit(hit: sources::CommitHit) -> Self {
        Self {
            date: EvidenceDate::Instant(Some(hit.committed_at)),
            headline: Some(text::preview(hit.content.lines().next().unwrap_or(""))),
            hit: Hit::Commit(hit),
            session: None,
            stored: None,
            order: 0,
            rank: 0.0,
            rerank_score: None,
            missing: None,
        }
    }

    /// Read what the hit still lacks. `conn` is where its text is.
    fn complete(
        &mut self,
        conn: &Connection,
        query: &str,
        excerpt_chars: usize,
    ) -> Result<(), String> {
        match (self.missing.take(), &mut self.hit) {
            (Some(Missing::Excerpt), Hit::Message(hit)) => {
                let text = std::mem::take(&mut hit.content);
                hit.content = messages::excerpt_of(&text, query);
                let stored: Option<(Option<i64>, String)> = conn
                    .prepare_cached(
                        "SELECT m.message_time_ms, f.content FROM message_fts_rowid_map m
                           JOIN message_history_fts f ON f.rowid = m.fts_rowid
                          WHERE m.session_id = ?1 AND m.message_ordinal = ?2 AND f.session_id = ?1 AND f.message_id = ?3",
                    )
                    .map_err(show)?
                    .query_row(params![self.stored, hit.number, hit.message_id], |row| {
                        Ok((row.get(0)?, row.get(1)?))
                    })
                    .optional()
                    .map_err(show)?;
                let (time, text) = stored.unwrap_or_else(|| (None, hit.content.clone()));
                let text = crate::cjk::original(&text);
                self.date = EvidenceDate::Instant(time);
                self.headline = Some(text::preview(text.lines().next().unwrap_or("")));
            }
            (Some(Missing::Snippet(field)), Hit::Chunk(hit)) => {
                let (title, text): (String, Option<String>) = conn
                    .prepare_cached(&format!(
                        "SELECT title, {} FROM compartments WHERE id = ?1",
                        field.column()
                    ))
                    .map_err(show)?
                    .query_row([hit.compartment_id], |row| Ok((row.get(0)?, row.get(1)?)))
                    .map_err(show)?;
                hit.title = title;
                hit.snippet = Some(text::matched_snippet(
                    text.as_deref().unwrap_or(""),
                    query,
                    excerpt_chars,
                ));
            }
            (Some(Missing::Opening), Hit::Chunk(hit)) => {
                let body = summary_body(conn, hit.compartment_id)?;
                let snippet = text::matched_snippet(&body, query, excerpt_chars);
                hit.snippet = Some(if snippet.is_empty() {
                    char_prefix(&body, excerpt_chars).0.to_owned()
                } else {
                    snippet
                });
            }
            _ => {}
        }
        Ok(())
    }

    fn identity(&self) -> (Option<String>, String) {
        let key = match &self.hit {
            Hit::Message(hit) => format!("message:{}", hit.number),
            _ => rerank::key(&self.hit),
        };
        (self.session.clone(), key)
    }

    fn reference(&self, scope: &HistoryScope) -> String {
        let session = || {
            self.session
                .as_deref()
                .expect("a history hit has a session")
        };
        match &self.hit {
            Hit::Commit(hit) => return hit.sha.clone(),
            Hit::Message(hit) => scope.reference(session(), hit.number),
            Hit::Chunk(hit) => {
                scope.reference(session(), format_args!("{}-{}", hit.start, hit.end))
            }
            _ => unreachable!("only history sources were collected"),
        }
        .expect("a history hit is in scope")
    }

    fn document(
        &self,
        conn: &Connection,
        project: &str,
        scope: &HistoryScope,
    ) -> Result<String, String> {
        match &self.hit {
            Hit::Chunk(hit) => Ok(rerank::candidate_text(
                &format!("compartment {}", self.reference(scope)),
                &hit.title,
                &summary_body(conn, hit.compartment_id)?,
            )),
            Hit::Message(hit) => {
                let body: Option<String> = conn
                    .query_row(
                        "SELECT f.content FROM message_fts_rowid_map m
                       JOIN message_history_fts f ON f.rowid = m.fts_rowid
                      WHERE m.session_id = ?1 AND m.message_ordinal = ?2 AND f.message_id = ?3",
                        params![self.stored, hit.number, hit.message_id],
                        |row| row.get(0),
                    )
                    .optional()
                    .ok()
                    .flatten();
                let body = crate::cjk::original(body.as_deref().unwrap_or(&hit.content));
                let first_line = body.split('\n').next().unwrap_or("");
                Ok(rerank::candidate_text(
                    &format!("message {}", self.reference(scope)),
                    &format!("{}: {first_line}", hit.role),
                    &body,
                ))
            }
            Hit::Commit(_) => Ok(rerank::candidate_texts(
                conn,
                "",
                None,
                project,
                &Default::default(),
                std::slice::from_ref(&self.hit),
            )
            .pop()
            .flatten()
            .expect("one hit yields one document")),
            _ => unreachable!("only history sources were collected"),
        }
    }

    fn render(
        &self,
        index: usize,
        now: i64,
        scope: &HistoryScope,
        marks: &str,
        excerpt_chars: usize,
    ) -> String {
        let reference = self.reference(scope);
        let date = self.date.render();
        if let Hit::Chunk(hit) = &self.hit {
            let snippet = hit.snippet.as_deref().map_or_else(
                || shorten_excerpt(&text::preview(&hit.title), excerpt_chars).into_owned(),
                |s| format!("Snippet: {}", shorten_excerpt(s, excerpt_chars)),
            );
            return format!("[{index}] [message] score={:.2} match={} title={} date={date} ref={reference}{marks}\n{snippet}",
                hit.score, hit.match_type, hit.title);
        }
        let block = super::format_hit(&self.hit, index, "", now);
        let (head, text) = block.split_once('\n').unwrap_or((&block, ""));
        let text = shorten_excerpt(text, excerpt_chars);
        let headline = self
            .headline
            .as_ref()
            .map_or_else(String::new, |title| format!(" title={title}"));
        format!("{head}{headline} date={date} ref={reference}{marks}\n{text}")
    }
}

fn shorten_excerpt(text: &str, chars: usize) -> Cow<'_, str> {
    // At the default size keep each source's original formatting, including
    // the ellipsis a summary adds outside its matching window.
    if chars < DEFAULT_HISTORY_EXCERPT_CHARS && char_prefix(text, chars).1 {
        Cow::Owned(format!("{}…", char_prefix(text, chars - 1).0.trim_end()))
    } else {
        Cow::Borrowed(text)
    }
}

fn contribution(rank: usize) -> f64 {
    1.0 / (super::RRF_K + rank as f64)
}

fn rank_across_sessions(hits: &mut Vec<Evidence>) {
    hits.sort_by(|a, b| b.rank.total_cmp(&a.rank)
        // A meaning hit wins a tie with a word-only hit at the same rank.
        .then_with(|| {
            let semantic = |hit: &Evidence| matches!(&hit.hit, Hit::Chunk(chunk) if chunk.match_type != "lexical");
            semantic(b).cmp(&semantic(a))
        })
        .then_with(|| a.order.cmp(&b.order))
        .then_with(|| a.session.cmp(&b.session)));
    let mut seen = BTreeSet::new();
    hits.retain(|hit| seen.insert(hit.identity()));
}

fn format_date(at: Option<i64>) -> String {
    at.and_then(chrono::DateTime::from_timestamp_millis)
        .map_or_else(|| "unknown".into(), |date| date.to_rfc3339())
}

fn show(error: rusqlite::Error) -> String {
    format!("searching frozen store: {error}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_history_is_outside_keeper_and_lab_scope() {
        let conn = crate::context_db::ContextDb::fresh_in_memory();
        for (session, kind) in [
            ("ordinary-worker", crate::preset::HistorySource::Subagent),
            ("quick-chat", crate::preset::HistorySource::CleanSlate),
        ] {
            conn.execute("INSERT INTO session_projects(session_id,harness,project_path,updated_at) VALUES (?1,'mock','p',1)", [session]).unwrap();
            conn.execute(
                "INSERT INTO session_meta(session_id,harness,is_subagent) VALUES (?1,'mock',?2)",
                params![session, kind.column_value()],
            )
            .unwrap();
            conn.execute("INSERT INTO message_history_fts(session_id,message_ordinal,message_id,role,content) VALUES (?1,1,'m1','user',?1)", [session]).unwrap();
        }
        let keeper = History::for_keeper(&conn, "p").unwrap();
        assert_eq!(
            keeper
                .scope
                .sessions
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            ["ordinary-worker"]
        );
        assert!(History::for_lab(&conn, "p", Some(&["quick-chat".into()]), true).is_err());
        assert!(Timeline::load_mapped(&conn, "p", "quick-chat", true)
            .unwrap()
            .is_none());
    }

    #[test]
    fn keeper_search_reads_the_person_and_not_the_tasks_agents_gave_to_workers() {
        let conn = crate::context_db::ContextDb::fresh_in_memory();
        for (session, kind) in [
            ("main", crate::preset::HistorySource::Primary),
            ("ordinary-worker", crate::preset::HistorySource::Subagent),
        ] {
            conn.execute("INSERT INTO session_projects(session_id,harness,project_path,updated_at) VALUES (?1,'mock','p',1)", [session]).unwrap();
            conn.execute(
                "INSERT INTO session_meta(session_id,harness,is_subagent) VALUES (?1,'mock',?2)",
                params![session, kind.column_value()],
            )
            .unwrap();
        }
        for (session, number, role, content) in [
            ("main", 900, "user", "The release gate stays strict."),
            ("main", 901, "assistant", "The release gate is strict now."),
            (
                "ordinary-worker",
                1,
                "user",
                "Check the release gate and report.",
            ),
            (
                "ordinary-worker",
                2,
                "assistant",
                "The release gate has two holes.",
            ),
        ] {
            conn.execute("INSERT INTO message_history_fts(session_id,message_ordinal,message_id,role,content) VALUES (?1,?2,?3,?4,?5)", params![session, number, format!("{session}-{number}"), role, content]).unwrap();
            conn.execute("INSERT INTO message_fts_rowid_map(session_id,message_ordinal,fts_rowid,message_time_ms) VALUES (?1,?2,?3,1000)", params![session, number, conn.last_insert_rowid()]).unwrap();
        }
        let history = History::for_keeper(&conn, "p").unwrap();
        let found = history
            .search(
                &conn,
                &serde_json::json!({"query":"release gate","include_agent":true}),
                None,
            )
            .unwrap();
        assert!(found.contains("The release gate stays strict."), "{found}");
        assert!(found.contains("The release gate is strict now."), "{found}");
        assert!(!found.contains("Check the release gate"), "{found}");
        assert!(!found.contains("has two holes"), "{found}");
        // A stored reference into a worker's chat still resolves.
        assert!(history.scope.contains("ordinary-worker"));
    }

    #[test]
    fn person_copy_preserves_shared_fts_order_on_clean_text() {
        let conn = crate::context_db::ContextDb::fresh_in_memory();
        conn.execute("INSERT INTO session_projects (session_id,harness,project_path,updated_at) VALUES ('lab','mock','p',1)", []).unwrap();
        for (ordinal, body) in [
            (1, "The parser retries a transient read."),
            (2, "Retrying a parser read is valid."),
            (3, "A parser reads without retrying on EOF."),
            (4, "The renderer is a separate layer."),
        ] {
            conn.execute("INSERT INTO message_history_fts (session_id,message_ordinal,message_id,role,content) VALUES ('lab',?1,?2,'user',?3)", params![ordinal, ordinal.to_string(), body]).unwrap();
        }
        let history = History::load(&conn, "p", Some(&["lab".into()])).unwrap();
        let stop = Stop {
            deadline: Instant::now() + Duration::from_secs(60),
            message: "timed out",
        };
        let mut people = people::PersonCopy::new().unwrap();
        people.sync(&conn, &history, stop).unwrap();
        let query = "why does the parser retry a read?";
        let wanted = messages::Query {
            text: query,
            limit: 4,
            probes: &text::literal_probes(query),
            dates: None,
            visible: None,
        };
        let search = |conn, reach| {
            messages::search_at_with_role(
                conn,
                &StorageName::own("mock", "lab"),
                &wanted,
                &[4],
                i64::MAX,
                true,
                reach,
                Some(LabRole::Person),
            )
            .pop()
            .unwrap()
            .into_iter()
            .map(|hit| (hit.number, hit.score, hit.content))
            .collect::<Vec<_>>()
        };
        let original = search(&conn, &messages::Reach::Unmapped);
        assert!(original.len() > 1);
        assert_eq!(search(&people.index, &messages::Reach::Mapped), original);
    }

    #[test]
    fn pooled_floor_rounds_up_to_the_first_third_of_a_large_pool() {
        let mut commits = Group::new(
            "commits",
            "Commits",
            3,
            (1..=16)
                .map(|n| {
                    Evidence::commit(sources::CommitHit {
                        sha: n.to_string(),
                        short_sha: n.to_string(),
                        content: "Relevant commit".into(),
                        committed_at: n,
                        score: 0.8,
                        match_type: "fts",
                    })
                })
                .collect(),
        );
        commits.rerank_candidates = commits.hits.clone();
        commits.reorder(&(1..=16).map(f64::from).collect::<Vec<_>>());
        let (floor, ranks) = pooled_floor(&[commits], None);
        assert_eq!(floor, Some(11.));
        assert_eq!(ranks.len(), 16);
    }

    #[test]
    fn search_floor_applies_across_groups_and_keeps_boundary_ties() {
        let conn = crate::context_db::ContextDb::fresh_in_memory();
        conn.execute("INSERT INTO session_projects (session_id,harness,project_path,updated_at) VALUES ('lab','mock','p',1)", []).unwrap();
        let scope = HistoryScope::load(&conn, "p", Some(&["lab".into()]), false).unwrap();
        let search = |commit: f64, floor: Option<f64>, count: usize| {
            let mut summaries = Group::new(
                "summaries",
                "Summaries",
                4,
                (1..=count)
                    .map(|i| {
                        let ordinal = i as i64;
                        Evidence {
                            hit: Hit::Chunk(sources::ChunkHit {
                                compartment_id: ordinal,
                                title: format!("Summary {i}"),
                                start: ordinal,
                                end: ordinal,
                                window: (ordinal, ordinal),
                                score: 0.8,
                                match_type: "lexical",
                                snippet: Some("Matches the query.".into()),
                            }),
                            session: Some("lab".into()),
                            stored: None,
                            date: EvidenceDate::Instant(Some(ordinal * 1000)),
                            headline: None,
                            order: ordinal,
                            rank: 0.0,
                            rerank_score: None,
                            missing: None,
                        }
                    })
                    .collect(),
            );
            summaries.rerank_candidates = summaries.hits.iter().take(7).cloned().collect();
            let scores: Vec<_> = [10., 9., 8., 6., 6., 6., 1.]
                .into_iter()
                .take(count)
                .collect();
            summaries.reorder(&scores);
            let mut commits = Group::new(
                "commits",
                "Commits",
                3,
                vec![Evidence::commit(sources::CommitHit {
                    sha: "abc123".into(),
                    short_sha: "abc123".into(),
                    content: "Matches the query.".into(),
                    committed_at: 9000,
                    score: 0.8,
                    match_type: "fts",
                })],
            );
            commits.rerank_candidates = commits.hits.clone();
            commits.reorder(&[commit]);
            PreparedHistory {
                excerpt_chars: DEFAULT_HISTORY_EXCERPT_CHARS,
                groups: vec![summaries, commits],
                skipped: 0,
            }
            .render(&scope, floor, false, None, |_| "", "unavailable")
        };
        let tie = search(11., None, 8);
        assert!(tie.text.contains("ref=abc123"), "{}", tie.text);
        let row = |reference| {
            tie.log
                .hits
                .iter()
                .find(|hit| hit.reference == reference)
                .unwrap()
        };
        assert_eq!(row("abc123").rank, Some(1));
        assert_eq!(row("5-5").rank, Some(6));
        assert!(row("5-5").passed && row("6-6").passed);
        assert_eq!(row("6-6").section, Some("Newest about this"));
        assert!(!row("7-7").passed && row("7-7").section.is_none());
        assert!(row("8-8").score.is_none() && !row("8-8").passed && row("8-8").section.is_none());
        let hidden = search(-100., None, 8);
        assert!(hidden.text.ends_with("Commits: none relevant"));
        assert_eq!(hidden.log.hits.last().unwrap().section, None);
        let small = search(-100., None, 3);
        assert!(small.text.contains("ref=abc123"), "{}", small.text);
        let explicit = search(11., Some(12.), 8);
        assert!(explicit.text.ends_with("Commits: none relevant"));
        assert!(
            explicit.text.contains("ref=1-1"),
            "the floor must not remove Most relevant summaries"
        );
        assert!(!explicit.text.contains("ref=6-6"));
    }

    #[test]
    fn newest_fallback_dates_only_the_bound_relevance_pool_for_summaries() {
        let start = DateTime::parse_from_rfc3339("2026-10-25T01:00:00Z")
            .unwrap()
            .timestamp_millis();
        let vector = [1.0, 0.0];
        for split_sessions in [false, true] {
            let conn = crate::context_db::ContextDb::fresh_in_memory();
            for n in 1..=40 {
                let session = if split_sessions {
                    format!("session-{n:02}")
                } else {
                    "one-session".into()
                };
                if split_sessions || n == 1 {
                    conn.execute(
                        "INSERT INTO session_projects (session_id, harness, project_path, updated_at)
                         VALUES (?1, 'mock', 'p', 1)",
                        [&session],
                    )
                    .unwrap();
                }
                conn.execute(
                    "INSERT INTO compartments (id, session_id, harness, sequence, start_message, end_message, title, content, created_at)
                     VALUES (?1, ?2, 'mock', ?1, ?1, ?1, 'Monthly review', 'reviewterm', 1)",
                    params![n, session],
                ).unwrap();
                conn.execute(
                    "INSERT INTO message_fts_rowid_map (session_id, message_ordinal, fts_rowid, message_time_ms)
                     VALUES (?1, ?2, ?2, ?3)",
                    params![session, n, start + (n - 1) * 30 / 39 * 86_400_000],
                ).unwrap();
                conn.execute(
                    "INSERT INTO compartment_chunk_embeddings (compartment_id, session_id, project_path, harness,
                         window_index, start_ordinal, end_ordinal, chunk_hash, model_id, dims, vector, created_at)
                     VALUES (?1, ?2, 'p', 'mock', 0, ?1, ?1, 'hash', 'model', 2, ?3, 1)",
                    params![n, session, crate::embedding::encode(&vector)],
                ).unwrap();
            }
            let history = History::load(&conn, "p", None).unwrap();
            let semantic = sources::Semantic {
                vector: &vector,
                model_id: "model",
                chunk_model_id: "model",
            };
            for (query, semantic, kind) in [
                ("reviewterm", None, "lexical"),
                ("anotherterm", Some(semantic), "semantic"),
            ] {
                let reply = history
                    .search(
                        &conn,
                        &serde_json::json!({"query":query,"from":"2026-10-25","to":"2026-11-24"}),
                        semantic,
                    )
                    .unwrap();
                let ids = |answer: &str| {
                    answer
                        .lines()
                        .filter_map(|line| {
                            let (_, fields) = line.split_once(" ref=")?;
                            assert!(line.contains("score=0.80"), "{line}");
                            assert!(line.contains(&format!("match={kind}")), "{line}");
                            let range = fields.rsplit_once(':').map_or(fields, |(_, range)| range);
                            Some(range.split_once('-').unwrap().0.parse::<i64>().unwrap())
                        })
                        .collect::<Vec<_>>()
                };
                let (relevant, newest) = reply.split_once("### Newest about this\n").unwrap();
                assert_eq!(ids(relevant), [1, 2, 3, 4], "{relevant}");
                assert_eq!(ids(newest), [30, 29, 27], "{newest}");
            }
        }
    }

    #[test]
    fn summary_dates_filter_semantic_hits_before_the_result_limit() {
        let conn = crate::context_db::ContextDb::fresh_in_memory();
        conn.execute(
            "INSERT INTO session_projects (session_id, harness, project_path, updated_at)
             VALUES ('s', 'mock', 'p', 1)",
            [],
        )
        .unwrap();
        let vector = [1.0, 0.0];
        for sequence in 1..=5 {
            let start = sequence * 3;
            let end = start + 2;
            conn.execute(
                "INSERT INTO compartments (id, session_id, harness, sequence, start_message, end_message, title, content, created_at)
                 VALUES (?1, 's', 'mock', ?1, ?2, ?3, 'Routine debugging', 'Summary.', 2000000000000)",
                params![sequence, start, end],
            ).unwrap();
            conn.execute(
                "INSERT INTO message_fts_rowid_map (session_id, message_ordinal, fts_rowid, message_time_ms)
                 VALUES ('s', ?1, ?1, ?2)",
                params![start + 1, if sequence <= 4 { 1000 } else { 86_401_000 }],
            ).unwrap();
            conn.execute(
                "INSERT INTO compartment_chunk_embeddings (compartment_id, session_id, project_path, harness,
                     window_index, start_ordinal, end_ordinal, chunk_hash, model_id, dims, vector, created_at)
                 VALUES (?1, 's', 'p', 'mock', 0, ?2, ?3, 'hash', 'model', 2, ?4, 1)",
                params![sequence, start, end, crate::embedding::encode(&vector)],
            ).unwrap();
        }
        let history = History::load(&conn, "p", None).unwrap();
        let semantic = sources::Semantic {
            vector: &vector,
            model_id: "model",
            chunk_model_id: "model",
        };
        let expected = [1, 2, 3, 4].map(|id| sources::ChunkHit {
            compartment_id: id,
            title: "Routine debugging".into(),
            start: id * 3,
            end: id * 3 + 2,
            window: (id * 3, id * 3 + 2),
            score: 0.8,
            match_type: "semantic",
            snippet: None,
        });
        assert_eq!(
            sources::search_chunks(
                &conn,
                "s",
                Some(&StorageId::own("s")),
                "p",
                4,
                i64::MAX,
                None,
                semantic
            ),
            expected,
            "ordinary summary search must still prefer lower ordinals on a score tie"
        );
        assert_eq!(
            sources::search_chunks_in_project(
                &conn,
                "s",
                Some(&StorageId::own("s")),
                "p",
                4,
                None,
                semantic,
                None
            ),
            expected,
            "lab summary search with no date tie-break must also keep its original rank"
        );
        let answer = history
            .search(
                &conn,
                &serde_json::json!({"query":"unrelatedterm", "from":"1970-01-02"}),
                Some(semantic),
            )
            .unwrap();
        assert_eq!(answer.matches(" ref=").count(), 1, "{answer}");
        assert!(answer.contains("match=semantic"), "{answer}");
        assert!(answer.contains("date=1970-01-02 ref=15-17"), "{answer}");
    }

    #[test]
    fn raw_history_can_find_an_unmapped_legacy_index_row_without_a_date_bound() {
        let temp = tempfile::tempdir().unwrap();
        let db = crate::context_db::ContextDb::create_for_tests(&temp.path().join("context.db"))
            .unwrap();
        db.with_connection(|conn| {
            conn.execute_batch(
                "INSERT INTO session_projects (session_id, harness, project_path, updated_at)
                     VALUES ('legacy', 'opencode', 'p', 1);
                 INSERT INTO message_history_index (session_id, harness, last_indexed_ordinal, updated_at)
                     VALUES ('legacy', 'opencode', 9, 1);
                 INSERT INTO message_history_fts (session_id, message_ordinal, message_id, role, content)
                     VALUES ('legacy', 9, 'legacy-id', 'user', 'unmappedterm legacy text');",
            ).unwrap();
             let history = History::load(conn, "p", Some(&["legacy".into()])).unwrap();
            let undated = history.search(conn, &serde_json::json!({"query":"unmappedterm"}), None).unwrap();
             assert!(undated.contains("date=unknown ref=9"), "{undated}");
            let dated = history.search(conn, &serde_json::json!({"query":"unmappedterm", "from":"1970-01-01"}), None).unwrap();
             assert!(dated.contains("## The person's messages\n### Most relevant\nnone"), "{dated}");
        });
    }
}
