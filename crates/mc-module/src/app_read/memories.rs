//! Memory reads for the apps: an owner's counts, a page of its memories, one
//! memory with its history, the summarizer's pending observations about the
//! person, and a project's candidate facts waiting for their second turn.
//!
//! Every query is bound to one owner and walks an index of it
//! (`idx_memories_owner_status`, the observation and backlog indexes); the
//! reads sort only that owner's rows.

use std::cmp::Reverse;

use rusqlite::functions::FunctionFlags;
use rusqlite::types::{Type, Value as Sql};
use rusqlite::OptionalExtension;

use super::pages::{self, Keyset, Page};
use super::*;
use crate::memory_dates;

const COLUMNS: &str = "m.id, m.content, m.category, m.level, m.owner_id,
    COALESCE(m.status, 'active'), m.importance, m.shareable, m.safety_critical, m.sensitive,
    m.source_type, m.source_session_id, m.source_project_id, COALESCE(m.seen_count, 1),
    COALESCE(m.retrieval_count, 0), m.first_seen_at, m.last_seen_at, m.created_at,
    m.updated_at, m.expires_at, m.revision, m.mural_cue, m.merged_from,
    m.superseded_by_memory_id";

// The published first turn names the harness that produced the facts. A
// second turn can handle facts from other chats, so it cannot name their source.
const FACT_HARNESS: &str = "SELECT CASE WHEN count(DISTINCT s.harness) = 1 THEN min(s.harness) END
    FROM memory_stage_attempts s
    WHERE s.project_path = p.project_path AND s.publication_id = p.publication_id
      AND s.session_id = p.source_session_id AND s.stage = 'turn_one' AND s.state = 'published'";

pub(super) fn facts_sql(filtered: bool) -> String {
    facts_sql_for(filtered, false)
}

/// The page query. With `without_retired`, the project-wide page takes a
/// fourth bind, a JSON array of the chat ids a retire holds, and leaves
/// their facts out. The page of one chat has no such form: a held chat's
/// page is answered empty before any query. The exclusion is a form of its
/// own so that the common query, with nobody retired, keeps its plan.
fn facts_sql_for(filtered: bool, without_retired: bool) -> String {
    let waiting = "f.state IN ('retryable', 'in_flight', 'decided_pending')";
    let kept = if without_retired {
        " AND f.publication_id NOT IN (
                             SELECT publication_id FROM memory_publications
                              WHERE source_session_id IN (SELECT value FROM json_each(?4)))"
    } else {
        ""
    };
    if filtered {
        // Find the chat's publications first, then seek their waiting facts
        // using all four columns of the backlog index. Letting SQLite drive
        // from the facts instead can walk the project's entire queue.
        format!(
            "WITH matched AS MATERIALIZED (
                 SELECT p.publication_id, p.source_session_id, ({FACT_HARNESS}) AS harness
                   FROM memory_publications p WHERE p.project_path = ?1 AND p.source_session_id = ?4
             )
             SELECT f.id, f.content, f.category, f.state, f.fact_attempts, f.reason,
                    p.source_session_id, p.harness
               FROM matched p CROSS JOIN memory_pending_facts f INDEXED BY idx_memory_pending_backlog
              WHERE p.harness = ?5 AND f.project_path = ?1 AND {waiting}
                AND f.publication_id = p.publication_id AND f.id > ?2
              ORDER BY f.id LIMIT ?3"
        )
    } else {
        // Look up origins only for the rows the project-wide page selected.
        // A missing publication or first turn must not hide an existing fact.
        format!(
            "SELECT f.id, f.content, f.category, f.state, f.fact_attempts, f.reason,
                    p.source_session_id, ({FACT_HARNESS})
               FROM (SELECT * FROM memory_pending_facts f
                      WHERE f.project_path = ?1 AND {waiting} AND f.id > ?2{kept}
                      ORDER BY f.id LIMIT ?3) f
               LEFT JOIN memory_publications p ON p.publication_id = f.publication_id
                                               AND p.project_path = f.project_path
              ORDER BY f.id"
        )
    }
}

struct MemoryRow {
    id: i64,
    value: Value,
    key: Vec<Sql>,
}

impl MemoryRow {
    fn encode(
        mut self,
        dates: &HashMap<i64, memory_dates::Dates>,
    ) -> rusqlite::Result<(Value, Vec<Sql>)> {
        let dates = dates
            .get(&self.id)
            .ok_or(rusqlite::Error::QueryReturnedNoRows)?;
        self.value["text_changed_at"] = json!(dates.text_changed_at);
        Ok((self.value, self.key))
    }
}

/// One memory as the pages show it, before the batched lookup of its text-change date.
fn memory_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<MemoryRow> {
    let id: i64 = row.get(0)?;
    let category: String = row.get(2)?;
    let level: String = row.get(3)?;
    let importance: Option<i64> = row.get(6)?;
    let updated_at: i64 = row.get(18)?;
    let mut source = json!({});
    pages::put(
        &mut source,
        "type",
        row.get::<_, Option<String>>(10)?.map(Value::from),
    );
    pages::put(
        &mut source,
        "session",
        row.get::<_, Option<String>>(11)?
            .filter(|session| !session.is_empty())
            .map(Value::from),
    );
    // A project memory's source project is the project itself; for other
    // levels it names where the memory came from.
    if level != "project" {
        pages::put(
            &mut source,
            "project",
            row.get::<_, Option<String>>(12)?
                .filter(|project| !project.is_empty())
                .map(Value::from),
        );
    }
    let mut value = json!({
        "id": id,
        "content": row.get::<_, String>(1)?,
        "category": category,
        "level": level,
        "owner": row.get::<_, String>(4)?,
        "status": row.get::<_, String>(5)?,
        "shareable": row.get::<_, i64>(7)? != 0,
        "sensitive": row.get::<_, i64>(9)? != 0,
        "source": source,
        "seen_count": row.get::<_, i64>(13)?,
        "retrieval_count": row.get::<_, i64>(14)?,
        "first_seen_at": row.get::<_, i64>(15)?,
        "last_seen_at": row.get::<_, i64>(16)?,
        "created_at": row.get::<_, i64>(17)?,
        "updated_at": updated_at,
        "revision": row.get::<_, i64>(20)?,
    });
    if crate::memory_profile::visibility::pack_not_checked(&category) {
        value["hidden_from_agents"] = json!("pack_not_installed");
    }
    pages::put(&mut value, "importance", importance.map(Value::from));
    pages::put(
        &mut value,
        "safety_critical",
        row.get::<_, Option<i64>>(8)?
            .map(|flag| Value::from(flag != 0)),
    );
    pages::put(
        &mut value,
        "expires_at",
        row.get::<_, Option<i64>>(19)?.map(Value::from),
    );
    pages::put(
        &mut value,
        "cue",
        row.get::<_, Option<String>>(21)?.map(Value::from),
    );
    let key = vec![
        Sql::Text(category),
        Sql::Integer(importance.unwrap_or(-1)),
        Sql::Integer(updated_at),
        Sql::Integer(id),
    ];
    Ok(MemoryRow { id, value, key })
}

// SQLite's lower() only handles ASCII. Fold each character independently so
// a word folds the same way on its own and inside a longer piece of text.
fn search_fold(text: &str) -> String {
    if text.is_ascii() {
        text.to_ascii_lowercase()
    } else {
        // Lowercase İ produces i followed by a combining dot above. Drop the
        // dot and fold dotless ı too, without removing other accents.
        text.chars()
            .flat_map(char::to_lowercase)
            .filter(|&ch| ch != '\u{0307}')
            .map(|ch| if ch == 'ı' { 'i' } else { ch })
            .collect()
    }
}

fn register_search_fold(conn: &Connection) -> rusqlite::Result<()> {
    conn.create_scalar_function(
        "mc_memory_fold",
        1,
        FunctionFlags::SQLITE_UTF8
            | FunctionFlags::SQLITE_DETERMINISTIC
            | FunctionFlags::SQLITE_DIRECTONLY,
        |ctx| {
            let text = ctx.get_raw(0).as_str().map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(0, Type::Text, Box::new(error))
            })?;
            Ok(search_fold(text))
        },
    )
}

fn search_predicate(words: &[&str], indexed: bool, sql: &mut String, binds: &mut Vec<Sql>) {
    match words {
        [] => (),
        [word] => {
            // instr has no wildcard syntax. The full-text index alternative matches
            // each quoted phrase with stemming, restricted to content.
            sql.push_str("(instr(mc_memory_fold(m.content), ?) > 0");
            binds.push(Sql::Text(search_fold(word)));
            if indexed {
                sql.push_str(
                    " OR m.id IN (SELECT rowid FROM memories_fts WHERE memories_fts MATCH ?)",
                );
                binds.push(Sql::Text(format!(
                    "content : {}",
                    crate::search::text::quote_fts_term(word)
                )));
            }
            sql.push(')');
        }
        _ => {
            // Group ANDs so even a long list of short words stays below
            // SQLite's expression-depth limit.
            let (left, right) = words.split_at(words.len() / 2);
            sql.push('(');
            search_predicate(left, indexed, sql, binds);
            sql.push_str(" AND ");
            search_predicate(right, indexed, sql, binds);
            sql.push(')');
        }
    }
}

pub(super) fn memory_counts(
    conn: &Connection,
    level: &str,
    owner: &str,
) -> Result<Vec<(String, String, i64)>, Refusal> {
    conn.prepare(
        "SELECT category, COALESCE(status, 'active'), COUNT(*) FROM memories
          WHERE level = ?1 AND owner_id = ?2 GROUP BY 1, 2",
    )
    .and_then(|mut statement| {
        statement
            .query_map(params![level, owner], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })?
            .collect()
    })
    .map_err(pages::memory_store_error)
}

pub(super) fn memory_total(counts: &[(String, String, i64)]) -> i64 {
    counts.iter().map(|(_, _, count)| count).sum()
}

impl Replica {
    pub(super) fn context(&self) -> Result<&Connection, Refusal> {
        self.context
            .as_ref()
            .ok_or_else(pages::memory_store_unavailable)
    }

    fn memory_owner(&self, p: &Map<String, Value>) -> Result<(String, String), Refusal> {
        pages::owner(p, |project| self.knows_or_holds(project))
    }

    /// Whether a read of a project's memories or notes knows the project:
    /// without a session here, it can still have some
    /// ([`crate::memory_levels::holds_project`]). The apps show an unknown
    /// project as one without any, so a store that can't be read is an error
    /// and never "unknown".
    pub(super) fn knows_or_holds(&self, project: &str) -> Result<bool, Refusal> {
        if self.apps.knows(project) {
            return Ok(true);
        }
        crate::memory_levels::holds_project(self.context()?, project)
            .map_err(pages::memory_store_error)
    }

    /// `memories.stats {level, owner?}`: counts over the whole owner.
    pub(super) fn memories_stats(&self, p: &Map<String, Value>) -> Result<Value, Refusal> {
        let (level, owner) = self.memory_owner(p)?;
        let conn = self
            .context()?
            .unchecked_transaction()
            .map_err(pages::memory_store_error)?;
        let counts = memory_counts(&conn, &level, &owner)?;
        let mut by_category = Map::new();
        let total = memory_total(&counts);
        for (category, status, count) in counts {
            let entry = by_category
                .entry(category)
                .or_insert_with(|| json!({"active": 0, "permanent": 0, "archived": 0}));
            if let Some(slot) = entry.get_mut(&status) {
                *slot = json!(slot.as_i64().unwrap_or(0) + count);
            }
        }
        let mut reply = json!({
            "level": level,
            "owner": owner,
            "by_category": by_category,
            "total": total,
        });
        if level == "project" {
            let packs = self.store.as_ref().and_then(|conn| {
                let project = self.apps.projects.get(&owner)?;
                let key =
                    crate::store::Store::latest_memory_context_in(conn, project.sessions.iter())?;
                if let Some(packs) = self
                    .snapshots
                    .get(&key)
                    .and_then(|snapshot| snapshot.meta.get("memory_packs"))
                    .filter(|packs| packs["project"]["state"] == "loading")
                {
                    return Some(packs.clone());
                }
                let mut context = crate::store::Store::memory_context_in(conn, &key)?;
                crate::memory_profile::project::attach_loaded(&mut context, &self.packs);
                Some(super::memory_packs(Some(&context)))
            });
            reply["memory_packs"] = packs.unwrap_or_else(|| super::memory_packs(None));
        }
        if level == "global" {
            let pending: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM memory_observations WHERE consumed_at IS NULL",
                    [],
                    |row| row.get(0),
                )
                .map_err(pages::store_error)?;
            reply["pending_observations"] = json!(pending);
        }
        // This describes sharing on the computer, not the owner named by the read.
        // Both words are open, so a later module may add a state or a reason.
        // A reader treats an unknown state as waiting; an unknown reason under
        // a known state keeps that state's meaning with no specific cause.
        // waiting_changes is always present and is 0 when nothing waits.
        #[cfg(feature = "memory-replica")]
        if let Some(sharing) = self.sharing.live_app() {
            reply["memory_sharing"] = sharing;
            return Ok(reply);
        }
        let (waiting, _) = crate::replica::sharing::backlog(&conn).map_err(pages::store_error)?;
        reply["memory_sharing"] = self.sharing.get().app(waiting);
        Ok(reply)
    }

    /// `memories.page {level, owner?, status?, category?, text?, cursor?,
    /// limit?}`: by category, then importance (highest first), then newest
    /// update.
    pub(super) fn memories_page(&self, p: &Map<String, Value>) -> Result<Value, Refusal> {
        let (level, owner) = self.memory_owner(p)?;
        let status = pages::optional(p, "status")?.unwrap_or("live");
        let statuses: &[&str] = match status {
            "live" => &["active", "permanent"],
            "all" => &[],
            "active" => &["active"],
            "permanent" => &["permanent"],
            "archived" => &["archived"],
            _ => return Err(invalid("status")),
        };
        let category = pages::optional(p, "category")?;
        let text = pages::optional(p, "text")?;
        let mut words: Vec<_> = text
            .into_iter()
            .flat_map(str::split_whitespace)
            .filter(|word| word.chars().any(char::is_alphanumeric))
            .collect();
        if text.is_some() && words.is_empty() {
            return Err(invalid("text"));
        }
        let limit = pages::limit(p, 200)?;
        let keyset = Keyset::new(
            "memories.page",
            &json!([level, owner, status, category, text]),
        );
        let after = keyset.after(p, "siii")?;
        let model = (level == "project")
            .then(|| self.apps.embedding_model(&owner))
            .flatten();
        // Keep the text, paging keys and history on one read snapshot.
        let conn = self
            .context()?
            .unchecked_transaction()
            .map_err(pages::memory_store_error)?;
        let mut binds: Vec<Sql> = Vec::new();
        let embedded = match &model {
            Some(model) => {
                binds.push(Sql::Text(model.clone()));
                "EXISTS(SELECT 1 FROM memory_embeddings e WHERE e.memory_id = m.id AND e.model_id = ?)"
            }
            None => "NULL",
        };
        let mut sql = format!(
            "SELECT {COLUMNS}, {embedded} FROM memories m WHERE m.level = ? AND m.owner_id = ?"
        );
        binds.push(Sql::Text(level.clone()));
        binds.push(Sql::Text(owner.clone()));
        if !statuses.is_empty() {
            sql.push_str(&format!(
                " AND COALESCE(m.status, 'active') IN ({})",
                vec!["?"; statuses.len()].join(", ")
            ));
            binds.extend(statuses.iter().map(|status| Sql::Text((*status).into())));
        }
        if let Some(category) = category {
            sql.push_str(" AND m.category = ?");
            binds.push(Sql::Text(category.into()));
        }
        if !words.is_empty() {
            // Longer words are more likely to rule out a row before another
            // content fold is needed. Keep typed order among equal lengths.
            words.sort_by_cached_key(|word| Reverse(word.chars().count()));
            register_search_fold(&conn).map_err(pages::memory_store_error)?;
            sql.push_str(" AND ");
            search_predicate(&words, level != "global", &mut sql, &mut binds);
        }
        if let Some(after) = after {
            sql.push_str(
                " AND (m.category > ? OR (m.category = ? AND (COALESCE(m.importance, -1) < ?
                   OR (COALESCE(m.importance, -1) = ? AND (m.updated_at < ?
                   OR (m.updated_at = ? AND m.id < ?))))))",
            );
            binds.extend([
                after[0].clone(),
                after[0].clone(),
                after[1].clone(),
                after[1].clone(),
                after[2].clone(),
                after[2].clone(),
                after[3].clone(),
            ]);
        }
        sql.push_str(
            " ORDER BY m.category ASC, COALESCE(m.importance, -1) DESC, m.updated_at DESC,
               m.id DESC LIMIT ?",
        );
        binds.push(Sql::Integer(limit as i64 + 1));
        let rows: Vec<MemoryRow> = conn
            .prepare(&sql)
            .and_then(|mut statement| {
                statement
                    .query_map(rusqlite::params_from_iter(binds), |row| {
                        let mut memory = memory_row(row)?;
                        pages::put(
                            &mut memory.value,
                            "embedded",
                            row.get::<_, Option<i64>>(24)?
                                .map(|flag| Value::from(flag != 0)),
                        );
                        Ok(memory)
                    })?
                    .collect()
            })
            .map_err(pages::memory_store_error)?;
        let dates = memory_dates::read(&conn, rows.iter().map(|row| row.id))
            .map_err(pages::memory_store_error)?;
        conn.commit().map_err(pages::memory_store_error)?;
        let mut page = Page::new(limit);
        for memory in rows {
            let (row, key) = memory.encode(&dates).map_err(pages::memory_store_error)?;
            if !page.push(row, key)? {
                break;
            }
        }
        let mut reply = page.finish(&keyset, "memories");
        reply["level"] = json!(level);
        reply["owner"] = json!(owner);
        Ok(reply)
    }

    /// `memories.get {id}`: one memory, with its history newest first.
    pub(super) fn memories_get(&self, p: &Map<String, Value>) -> Result<Value, Refusal> {
        let id = pages::id(p, "id")?;
        let conn = self
            .context()?
            .unchecked_transaction()
            .map_err(pages::memory_store_error)?;
        let found = conn
            .query_row(
                &format!("SELECT {COLUMNS} FROM memories m WHERE m.id = ?1"),
                params![id],
                |row| {
                    let memory = memory_row(row)?;
                    let merged: Option<String> = row.get(22)?;
                    let superseded: Option<i64> = row.get(23)?;
                    Ok((memory, merged, superseded))
                },
            )
            .optional()
            .map_err(pages::memory_store_error)?;
        let Some((row, merged, superseded)) = found else {
            return Err(refuse(
                "memory_not_found",
                "No memory matches the id.",
                causes::memory_gone(),
            ));
        };
        let dates =
            memory_dates::read(&conn, [id].into_iter()).map_err(pages::memory_store_error)?;
        let (mut memory, _) = row.encode(&dates).map_err(pages::memory_store_error)?;
        if memory["level"] == "project" {
            let owner = memory["owner"].as_str().unwrap_or_default().to_owned();
            if let Some(model) = self.apps.embedding_model(&owner) {
                let embedded: bool = conn
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM memory_embeddings WHERE memory_id = ?1 AND model_id = ?2)",
                        params![id, model],
                        |row| row.get(0),
                    ).map_err(pages::memory_store_error)?;
                memory["embedded"] = json!(embedded);
            }
        }
        memory["merged_from"] = json!(merged
            .as_deref()
            .and_then(|json| serde_json::from_str::<Vec<Value>>(json).ok())
            .unwrap_or_default()
            .into_iter()
            .filter_map(|id| id.as_i64())
            .collect::<Vec<_>>());
        pages::put(&mut memory, "superseded_by", superseded.map(Value::from));
        memory["history"] = Value::Array(self.history(&conn, id)?);
        conn.commit().map_err(pages::memory_store_error)?;
        Ok(json!({"memory": memory}))
    }

    /// The memory's undo history, newest first, each entry with the writer
    /// that made it when the store records it.
    fn history(&self, conn: &Connection, id: i64) -> Result<Vec<Value>, Refusal> {
        type HistoryRow = (
            String,
            Option<String>,
            Option<String>,
            Option<String>,
            i64,
            String,
            String,
            Option<String>,
        );
        let rows: Vec<HistoryRow> = conn
            .prepare(
                "SELECT h.previous_text, h.after_text, h.before_json, h.after_json, h.applied_at,
                        h.reason, h.decision_key, j.before_json
                   FROM memory_history h
                   LEFT JOIN memory_journal j ON j.decision_key = h.decision_key
                  WHERE h.memory_id = ?1
                  ORDER BY h.applied_at DESC, h.id DESC",
            )
            .and_then(|mut statement| {
                statement
                    .query_map(params![id], |row| {
                        Ok((
                            row.get(0)?,
                            row.get(1)?,
                            row.get(2)?,
                            row.get(3)?,
                            row.get(4)?,
                            row.get(5)?,
                            row.get(6)?,
                            row.get(7)?,
                        ))
                    })?
                    .collect()
            })
            .map_err(pages::memory_store_error)?;
        let snapshot = |json: &Option<String>| -> Option<Value> {
            json.as_deref()
                .and_then(|json| serde_json::from_str::<Value>(json).ok())
                .map(|value| value["snapshot"].clone())
        };
        let mut entries = Vec::new();
        for (previous, after_text, before_json, after_json, at, reason, key, decision) in rows {
            let before = snapshot(&before_json);
            let after = snapshot(&after_json);
            let mut entry = json!({"at": at, "reason": reason});
            pages::put(
                &mut entry,
                "revision",
                after
                    .as_ref()
                    .and_then(|after| after["revision"].as_i64())
                    .map(Value::from),
            );
            // Rows written before history kept snapshots have only the text.
            let before_text = match &before {
                Some(snapshot) => snapshot["content"].as_str().map(str::to_owned),
                None => Some(previous),
            };
            let after_text = match &after {
                Some(snapshot) => snapshot["content"].as_str().map(str::to_owned),
                None => after_text,
            };
            pages::put(&mut entry, "before", before_text.map(Value::from));
            pages::put(&mut entry, "after", after_text.map(Value::from));
            for (field, value) in writer(conn, &key, decision.as_deref())? {
                entry[field] = value;
            }
            entries.push(entry);
        }
        Ok(entries)
    }

    /// `observations.page {cursor?, limit?}`: what summaries noticed about
    /// the person that no review has taken yet, newest first.
    pub(super) fn observations_page(&self, p: &Map<String, Value>) -> Result<Value, Refusal> {
        let limit = pages::limit(p, 200)?;
        let keyset = Keyset::new("observations.page", &json!([]));
        let after = keyset.after(p, "ii")?;
        let conn = self.context()?;
        let mut sql = String::from(
            "SELECT id, content, proposed_category, session_id, project_id, created_at
               FROM memory_observations WHERE consumed_at IS NULL",
        );
        let mut binds: Vec<Sql> = Vec::new();
        // A chat a retire holds is left out from the moment its delete is
        // decided: its rows are still there until the delete reaches them.
        let retired = self.retired_sessions();
        if !retired.is_empty() {
            sql.push_str(" AND session_id NOT IN (SELECT value FROM json_each(?))");
            binds.push(Sql::Text(json!(retired).to_string()));
        }
        if let Some(after) = after {
            sql.push_str(" AND (created_at < ? OR (created_at = ? AND id < ?))");
            binds.extend([after[0].clone(), after[0].clone(), after[1].clone()]);
        }
        sql.push_str(" ORDER BY created_at DESC, id DESC LIMIT ?");
        binds.push(Sql::Integer(limit as i64 + 1));
        type ObservationRow = (i64, String, Option<String>, String, Option<String>, i64);
        let rows: Vec<ObservationRow> = conn
            .prepare(&sql)
            .and_then(|mut statement| {
                statement
                    .query_map(rusqlite::params_from_iter(binds), |row| {
                        Ok((
                            row.get(0)?,
                            row.get(1)?,
                            row.get(2)?,
                            row.get(3)?,
                            row.get(4)?,
                            row.get(5)?,
                        ))
                    })?
                    .collect()
            })
            .map_err(pages::memory_store_error)?;
        let mut page = Page::new(limit);
        for (id, content, category, session, project, created_at) in rows {
            let mut row =
                json!({"id": id, "content": content, "session": session, "created_at": created_at});
            pages::put(&mut row, "proposed_category", category.map(Value::from));
            pages::put(&mut row, "project", project.map(Value::from));
            if !page.push(row, vec![Sql::Integer(created_at), Sql::Integer(id)])? {
                break;
            }
        }
        Ok(page.finish(&keyset, "observations"))
    }

    /// `facts.page {project, session?, cursor?, limit?}`: the project's
    /// candidate facts still waiting for the summarizer's second turn, in
    /// queue order. A fact names its chat only when the origin is known.
    pub(super) fn facts_page(&self, p: &Map<String, Value>) -> Result<Value, Refusal> {
        let project = string(p, "project")?;
        if crate::memory_levels::is_reserved_project_key(project) {
            return Err(pages::project_unknown(project));
        }
        let sessions = &self
            .apps
            .projects
            .get(project)
            .ok_or_else(|| pages::project_unknown(project))?
            .sessions;
        let session = p
            .get("session")
            .filter(|value| !value.is_null())
            .map(super::session)
            .transpose()?;
        let limit = pages::limit(p, 200)?;
        let filters = match &session {
            Some(session) => json!([project, session]),
            // Older unfiltered cursors must still name this queue.
            None => json!([project]),
        };
        let keyset = Keyset::new("facts.page", &filters);
        let after = match keyset.after(p, "i")?.as_deref() {
            Some([Sql::Integer(id)]) => *id,
            _ => 0,
        };
        let mut binds = vec![
            Sql::Text(project.into()),
            Sql::Integer(after),
            Sql::Integer(limit as i64 + 1),
        ];
        let mut page = Page::new(limit);
        // The publish record names the harness and id, not the current
        // runner. Its sender can still be the old runner after a move.
        let mut origins = HashMap::new();
        for key in sessions.iter() {
            if !key.session.is_empty() && !key.harness.is_empty() && !key.runner.is_empty() {
                origins
                    .entry((key.harness.as_str(), key.session.as_str()))
                    .and_modify(|origin| *origin = None)
                    .or_insert(Some(key));
            }
        }
        let origin = |harness: &str, id: &str| {
            origins
                .get(&(harness, id))
                .copied()
                .flatten()
                .filter(|key| self.apps.served(key))
        };
        // A one-chat page needs no SQL exclusion: `origin` goes through
        // `Apps::served`, whose gate refuses held chats. The project-wide
        // page reads the queue by project and must exclude held chats in SQL.
        let query = if let Some(session) = &session {
            if origin(&session.harness, &session.session) != Some(session) {
                return Ok(page.finish(&keyset, "facts"));
            }
            binds.extend([
                Sql::Text(session.session.clone()),
                Sql::Text(session.harness.clone()),
            ]);
            facts_sql(true)
        } else {
            let retired = self.retired_sessions();
            if retired.is_empty() {
                facts_sql(false)
            } else {
                binds.push(Sql::Text(json!(retired).to_string()));
                facts_sql_for(false, true)
            }
        };
        let conn = self.context()?;
        let mut statement = conn.prepare(&query).map_err(pages::memory_store_error)?;
        let rows = statement
            .query_map(rusqlite::params_from_iter(binds), |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, i64>(4)?,
                    row.get::<_, Option<String>>(5)?,
                    row.get::<_, Option<String>>(6)?,
                    row.get::<_, Option<String>>(7)?,
                ))
            })
            .map_err(pages::memory_store_error)?;
        for result in rows {
            let (id, content, category, state, attempts, reason, source, harness) =
                result.map_err(pages::memory_store_error)?;
            let mut row = json!({"id": id, "content": content, "category": category, "state": state, "attempts": attempts});
            pages::put(&mut row, "reason", reason.map(Value::from));
            if let Some(key) = harness
                .as_deref()
                .zip(source.as_deref())
                .and_then(|(harness, source)| origin(harness, source))
            {
                row["session"] = json!(key);
            }
            if !page.push(row, vec![Sql::Integer(id)])? {
                break;
            }
        }
        Ok(page.finish(&keyset, "facts"))
    }
}

impl Replica {
    /// The chat ids a retire holds, as the move Gate knows them; none
    /// without the Gate.
    fn retired_sessions(&self) -> Vec<String> {
        self.apps
            .attached
            .as_ref()
            .map(|attached| attached.gate.retired_sessions())
            .unwrap_or_default()
    }
}

/// Which writer made a history row, from what it recorded: the dreamer's
/// key names its run, and every other writer records itself in the
/// decision its journal row keeps. Rows that record neither get no writer.
fn writer(
    conn: &Connection,
    key: &str,
    decision: Option<&str>,
) -> Result<Vec<(&'static str, Value)>, Refusal> {
    if let Some(run) = key
        .strip_prefix("dream-run:")
        .and_then(|rest| rest.split(':').next())
        .and_then(|run| run.parse::<i64>().ok())
    {
        let task: Option<String> = conn
            .query_row(
                "SELECT task FROM dream_task_runs WHERE id = ?1",
                params![run],
                |row| row.get(0),
            )
            .optional()
            .map_err(pages::memory_store_error)?;
        let mut fields = vec![("writer", json!("dreamer")), ("run_id", json!(run))];
        fields.extend(task.map(|task| ("task", json!(task))));
        return Ok(fields);
    }
    let recorded = decision
        .and_then(|decision| serde_json::from_str::<Value>(decision).ok())
        .and_then(|decision| decision["writer"].as_str().map(str::to_owned));
    Ok(match recorded.as_deref() {
        Some("ctx_memory") => vec![("writer", json!("agent"))],
        Some("historian") => vec![("writer", json!("summary"))],
        // The person's commands from the apps record `person`; the
        // dashboard's edits and restores (0.49) recorded these two.
        Some("person" | "dashboard_edit" | "dashboard_restore") => {
            vec![("writer", json!("person"))]
        }
        // Rows the plugin's dreamer wrote (Magic Context 0.49 and earlier),
        // before dreamer runs were recorded: the task is the plugin's task
        // name and there is no run to name.
        Some(task @ ("curate" | "verify" | "expire")) => {
            vec![("writer", json!("dreamer")), ("task", json!(task))]
        }
        _ => Vec::new(),
    })
}
