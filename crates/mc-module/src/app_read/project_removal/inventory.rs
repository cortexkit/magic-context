//! Enumerate project-owned rows. Chat ownership starts at `session_projects`,
//! never at a session's folder, suffix, or last recorded runner.

use rusqlite::types::ValueRef;
use rusqlite::{params, Connection, Row};
use std::collections::HashSet;

use super::{json, Chat, Digest, Group, Item, Scope, Sha256, Value};
use crate::retire::tables::{self, Scope as ChatScope};

pub(super) fn read(
    context: &Connection,
    sessions: Option<&Connection>,
    project: &str,
    sharing: bool,
) -> rusqlite::Result<Vec<Group>> {
    use Scope::{AllComputers as All, ThisComputer as Local};
    let mut memories_shared = Group::new("memories_shared", All, &["memories", "observations"]);
    let mut memories_local = Group::new("memories_local", Local, &["memories", "observations"]);
    let mut answers_shared = Group::new("answers_shared", All, &["answers"]);
    let mut answers_local = Group::new("answers_local", Local, &["answers"]);
    for (table, selection, count) in [
        (
            "memories",
            "level = 'project' AND owner_id = ?1",
            "memories",
        ),
        ("memory_observations", "project_id = ?1", "observations"),
        ("primers", "project_path = ?1", "answers"),
    ] {
        let (shared, local) = if table == "primers" {
            (&mut answers_shared, &mut answers_local)
        } else {
            (&mut memories_shared, &mut memories_local)
        };
        context
            .prepare(&format!(
                "SELECT id, revision, global_id FROM {table} WHERE {selection}"
            ))?
            .query_and_then([project], |row| {
                Ok::<_, rusqlite::Error>(Item {
                    kind: table,
                    id: json!(row.get::<_, i64>(0)?),
                    revision: json!(row.get::<_, i64>(1)?),
                    global_id: row.get(2)?,
                })
            })?
            .try_for_each(|item| {
                let mut item = item?;
                if sharing && item.global_id.is_some() {
                    shared.push(item, Some(count));
                } else {
                    item.global_id = None;
                    local.push(item, Some(count));
                }
                Ok::<(), rusqlite::Error>(())
            })?;
    }
    let mut chats = Group::new("chats", Local, &["chats", "summaries", "notes_in_chats"]);
    read_chats(context, sessions, project, &mut chats)?;

    let mut notes = Group::new("notes", Local, &["notes"]);
    scan(
        context,
        "notes",
        "r.project_path = ?1 AND r.type <> 'session'",
        project,
        &mut notes,
        Some("notes"),
    )?;
    scan(
        context,
        "smart_notes",
        "r.project_path = ?1",
        project,
        &mut notes,
        Some("notes"),
    )?;

    let mut records = Group::new(
        "records",
        Local,
        &[
            "task_runs",
            "keeper_rows",
            "docs_proposals",
            "indexed_commits",
            "answer_candidates",
        ],
    );
    read_records(context, project, &mut records)?;

    let mut groups = Vec::new();
    if sharing {
        groups.push(memories_shared);
    }
    groups.push(memories_local);
    if sharing {
        groups.push(answers_shared);
    }
    groups.extend([answers_local, chats, notes, records]);
    Ok(groups)
}

fn read_records(conn: &Connection, project: &str, records: &mut Group) -> rusqlite::Result<()> {
    for table in ["dream_task_runs", "dream_schedules", "dream_locks"] {
        scan(
            conn,
            table,
            "r.level = 'project' AND r.owner_id = ?1",
            project,
            records,
            (table == "dream_task_runs").then_some("task_runs"),
        )?;
    }
    for table in crate::context_migrations::KEEPER_TABLES {
        let selection = match table {
            "keeper_list_item_memories" => {
                "r.item_id IN (SELECT item_id FROM keeper_list_items WHERE project_id = ?1)"
            }
            "keeper_sessions"
            | "keeper_session_memories"
            | "keeper_verdicts"
            | "keeper_receipts" => {
                "r.run_id IN (SELECT run_id FROM keeper_passes WHERE project_id = ?1)"
            }
            _ => "r.project_id = ?1",
        };
        scan(
            conn,
            table,
            selection,
            project,
            records,
            Some("keeper_rows"),
        )?;
    }
    scan(
        conn,
        "docs_proposals",
        "r.project = ?1",
        project,
        records,
        Some("docs_proposals"),
    )?;
    for (table, count) in [
        ("primer_candidates", Some("answer_candidates")),
        ("git_commits", Some("indexed_commits")),
        ("git_commit_embeddings", None),
        ("git_commit_fts_rowid_map", None),
        ("git_sweep_coordinator", None),
        ("retrospective_processed_windows", None),
    ] {
        scan(conn, table, "r.project_path = ?1", project, records, count)?;
    }
    Ok(())
}

fn read_chats(
    context: &Connection,
    sessions: Option<&Connection>,
    project: &str,
    group: &mut Group,
) -> rusqlite::Result<()> {
    let clean_slate = crate::preset::HistorySource::is_clean_slate("p");
    let mut project_chats = context.prepare(&format!(
        "SELECT p.harness, p.session_id, {clean_slate}
           FROM session_projects p WHERE p.project_path = ?1 ORDER BY p.harness, p.session_id"
    ))?;
    let mut candidates = project_chats.query([project])?;
    let mut chats = Vec::new();
    let mut excluded_ids = HashSet::new();
    let mut state = sessions
        .map(|sessions| {
            sessions.prepare(
                "SELECT CASE WHEN COUNT(DISTINCT runner) = 1 THEN NULLIF(MIN(runner), '') END,
                COALESCE(MAX(non_head), 0)
           FROM (
               SELECT runner, json_extract(state, '$.preset') <> 'head' AS non_head
                 FROM sessions WHERE harness = ?1 AND session = ?2
               UNION ALL
               SELECT runner, 0 FROM memory_contexts WHERE harness = ?1 AND session = ?2
           )",
            )
        })
        .transpose()?;
    while let Some(row) = candidates.next()? {
        let (harness, session_id, clean_slate) = (row.get(0)?, row.get(1)?, row.get::<_, bool>(2)?);
        let (runner, non_head) = match &mut state {
            Some(state) => state.query_row(params![harness, session_id], |row| {
                Ok((row.get(0)?, row.get::<_, bool>(1)?))
            })?,
            None => (None, false),
        };
        // Desktop gets quick sessions from Prefrontal, which owns runner chat
        // deletion, even if ck-mc only has their clean-slate marker. A saved
        // non-head preset also excludes the chat; a missing preset alone doesn't.
        if clean_slate || non_head {
            excluded_ids.insert(session_id);
        } else {
            chats.push(Chat {
                harness,
                session_id,
                runner,
            });
        }
    }
    if chats.is_empty() {
        return Ok(());
    }
    group.counts.insert("chats", chats.len());
    let keys = json!({
        "project": project,
        "pairs": chats.iter().map(|chat| (&chat.harness, &chat.session_id)).collect::<Vec<_>>(),
        "ids": chats.iter().map(|chat| &chat.session_id)
            .filter(|&id| !excluded_ids.contains(id)).collect::<Vec<_>>(),
    })
    .to_string();

    for table in tables::DELETED {
        let count = match table.name {
            // These have their own groups even when they name a source chat.
            "primer_candidates" | "memory_observations" => continue,
            "session_notes" | "notes" => Some("notes_in_chats"),
            "compartments" | "recomp_compartments" => Some("summaries"),
            _ => None,
        };
        let selection = match table.scope {
            ChatScope::Harness(filter) => {
                let belongs = chat_pair("r.harness", "r.session_id");
                if filter.is_empty() {
                    belongs
                } else {
                    format!("({filter}) AND {belongs}")
                }
            }
            ChatScope::Session => chat_id("r.session_id"),
            ChatScope::SourceSession | ChatScope::Publication => chat_id("r.source_session_id"),
            ChatScope::MessageText => format!(
                "r.rowid IN (SELECT m.fts_rowid FROM message_fts_rowid_map m WHERE {})",
                chat_id("m.session_id")
            ),
            ChatScope::OfPublication => in_publication(),
            ChatScope::FactLink => format!(
                "r.fact_id IN (SELECT r.id FROM memory_pending_facts r WHERE {0}) OR
                 r.block_id IN (SELECT r.id FROM memory_fact_blocks r WHERE {0})",
                in_publication()
            ),
        };
        scan(context, table.name, &selection, &keys, group, count)?;
    }
    for (table, selection) in [
        ("session_agent", chat_pair("r.harness", "r.session")),
        ("mc_import_replies", chat_id("r.destination_session")),
        (
            "mc_import_records",
            chat_pair("r.destination_harness", "r.destination_session"),
        ),
        ("rescore_items", chat_id("r.target_session_id")),
    ] {
        scan(context, table, &selection, &keys, group, None)?;
    }

    if let Some(sessions) = sessions {
        let belongs = chat_pair("r.harness", "r.session");
        for &(_, table, _) in tables::DELETED_ELSEWHERE
            .iter()
            .filter(|(store, _, _)| *store == "sessions")
        {
            if table == "state_texts" {
                let selection = format!(
                    "r.id IN (SELECT r.id FROM state_text_refs r WHERE {belongs})
                     AND r.id NOT IN (SELECT r.id FROM state_text_refs r WHERE NOT ({belongs}))"
                );
                scan(sessions, table, &selection, &keys, group, None)?;
            } else {
                scan(sessions, table, &belongs, &keys, group, None)?;
            }
        }
    }
    group.chats = Some(chats);
    Ok(())
}

fn in_publication() -> String {
    format!(
        "r.publication_id IN (SELECT p.publication_id FROM memory_publications p WHERE {})",
        chat_id("p.source_session_id")
    )
}

fn chat_pair(harness: &str, id: &str) -> String {
    format!("({harness}, {id}) IN (SELECT value ->> 0, value ->> 1 FROM json_each(?1, '$.pairs'))")
}

fn chat_id(id: &str) -> String {
    // Older tables key by session id alone. The ids already omit collisions
    // with excluded chats; a collision with another project is ambiguous too.
    format!(
        "{id} IN (SELECT value FROM json_each(?1, '$.ids'))
          AND {id} NOT IN (SELECT p.session_id FROM session_projects p WHERE p.project_path <> (?1 ->> 'project'))"
    )
}

fn scan(
    conn: &Connection,
    table: &'static str,
    condition: &str,
    param: &str,
    group: &mut Group,
    count: Option<&'static str>,
) -> rusqlite::Result<()> {
    // The retirement inventory also lists historic tables that may not exist.
    let columns = conn
        .prepare("SELECT cid, pk FROM pragma_table_info(?1) ORDER BY cid")?
        .query_map([table], |row| {
            Ok((row.get::<_, u32>(0)? as usize, row.get::<_, u32>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if columns.is_empty() {
        return Ok(());
    }
    let mut keys = columns
        .iter()
        .copied()
        .filter(|(_, pk)| *pk > 0)
        .collect::<Vec<_>>();
    keys.sort_unstable_by_key(|(_, pk)| *pk);
    let (select, identity_columns, row_start) = if keys.is_empty() {
        ("r.rowid, r.*", vec![0], 1)
    } else {
        ("r.*", keys.into_iter().map(|(cid, _)| cid).collect(), 0)
    };
    let mut statement =
        conn.prepare(&format!("SELECT {select} FROM {table} r WHERE {condition}"))?;
    let columns = statement.column_count();
    let mut rows = statement.query([param])?;
    while let Some(row) = rows.next()? {
        group.push(
            Item {
                kind: table,
                id: row_id(row, &identity_columns)?,
                revision: json!(row_revision(row, row_start..columns)?),
                global_id: None,
            },
            count,
        );
    }
    Ok(())
}

fn row_id(row: &Row<'_>, columns: &[usize]) -> rusqlite::Result<Value> {
    let mut key = Vec::new();
    for &column in columns {
        let value = match row.get_ref(column)? {
            ValueRef::Null => Value::Null,
            ValueRef::Integer(value) => json!(value),
            ValueRef::Real(value) => json!({"real_bits": format!("{:016x}", value.to_bits())}),
            ValueRef::Text(value) => match std::str::from_utf8(value) {
                Ok(text) => json!(text),
                Err(_) => json!({"text_bytes": value}),
            },
            ValueRef::Blob(value) => json!({"blob": value}),
        };
        key.push(value);
    }
    Ok(if key.len() == 1 {
        key.remove(0)
    } else {
        Value::Array(key)
    })
}

/// Hash every persisted column in schema order. The SQLite type tag and
/// length keep equal-looking values (such as text and blob) distinct.
fn row_revision(row: &Row<'_>, columns: std::ops::Range<usize>) -> rusqlite::Result<String> {
    let mut hash = Sha256::new();
    for column in columns {
        match row.get_ref(column)? {
            ValueRef::Null => hash.update([0]),
            ValueRef::Integer(value) => {
                hash.update([1]);
                hash.update(value.to_be_bytes());
            }
            ValueRef::Real(value) => {
                hash.update([2]);
                hash.update(value.to_bits().to_be_bytes());
            }
            ValueRef::Text(bytes) | ValueRef::Blob(bytes) => {
                hash.update([if matches!(row.get_ref(column)?, ValueRef::Text(_)) {
                    3
                } else {
                    4
                }]);
                hash.update((bytes.len() as u64).to_be_bytes());
                hash.update(bytes);
            }
        }
    }
    Ok(format!("{:x}", hash.finalize()))
}
