//! Enumerate project-owned rows. A chat belongs to the project its last Setup
//! named, saved in `sessions.db`; a chat without that belongs to the project
//! `session_projects` names, which is written only with a summary and can be
//! older ([`chat_projects`]). A session's folder, suffix or last recorded
//! runner never decides.

use rusqlite::types::ValueRef;
use rusqlite::{params, Connection, Row};
use std::collections::{BTreeMap, BTreeSet, HashSet};

use super::{json, Chat, Digest, Group, Item, Scope, Sha256, Value};
use crate::retire::tables::{self, Scope as ChatScope};
use crate::storage_name;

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
    memories_shared.counts.insert("not_synced", 0);
    answers_shared.counts.insert("not_synced", 0);
    for (table, selection, count) in REPLICATED {
        let (shared, local) = if table == "primers" {
            (&mut answers_shared, &mut answers_local)
        } else {
            (&mut memories_shared, &mut memories_local)
        };
        let mut stmt = context.prepare(&format!(
            "SELECT id, revision, global_id, r.* FROM {table} r WHERE {selection}"
        ))?;
        let columns = local_revision_columns(table, &stmt, 3);
        let mut rows = stmt.query([project])?;
        while let Some(row) = rows.next()? {
            let global_id: Option<String> = row.get(2)?;
            let (group, revision) = match (global_id.is_some(), sharing) {
                (true, false) => {
                    *local.counts.entry("not_synced").or_default() += 1;
                    continue;
                }
                (true, true) => {
                    let replica = crate::replica::removal::table_for_store(table)
                        .expect("reviewed replica table");
                    let Some(digest) = crate::replica::removal::settled_digest(
                        context,
                        replica.kind,
                        row.get(0)?,
                        global_id.as_deref().expect("shared row"),
                    )?
                    else {
                        *shared.counts.entry("not_synced").or_default() += 1;
                        continue;
                    };
                    (&mut *shared, json!(digest))
                }
                (false, _) => (
                    &mut *local,
                    json!(local_row_revision(table, row, columns.iter().copied())?),
                ),
            };
            group.push(
                Item {
                    kind: table,
                    id: json!(row.get::<_, i64>(0)?),
                    revision,
                    global_id,
                },
                Some(count),
            );
        }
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

pub(super) const REPLICATED: [(&str, &str, &str); 3] = [
    (
        "memories",
        "level = 'project' AND owner_id = ?1",
        "memories",
    ),
    ("memory_observations", "project_id = ?1", "observations"),
    ("primers", "project_path = ?1", "answers"),
];

pub(super) fn local_revision_columns(
    table: &str,
    stmt: &rusqlite::Statement<'_>,
    offset: usize,
) -> Vec<usize> {
    stmt.column_names()
        .enumerate()
        .skip(offset)
        .filter_map(|(column, name)| {
            let derived = match table {
                // Memory observation/promotion and search retrieval write these
                // counters and times without changing the remembered text.
                "memories" => matches!(
                    name,
                    "seen_count"
                        | "retrieval_count"
                        | "last_seen_at"
                        | "last_retrieved_at"
                        | "updated_at"
                ),
                // refresh_primers::promote derives the question vector, candidate
                // ids and provenance, and bumps updated_at when it stores them.
                "primers" => matches!(
                    name,
                    "question_embedding"
                        | "question_embedding_model_id"
                        | "source_candidate_ids"
                        | "source_candidate_provenance"
                        | "updated_at"
                ),
                _ => false,
            };
            let replicated_bookkeeping = crate::replica::removal::table_for_store(table)
                .is_some_and(|table| crate::replica::removal::bookkeeping(table.kind, name));
            // Identity and sharing are checked separately from content.
            (!derived
                && !replicated_bookkeeping
                && !matches!(name, "id" | "global_id" | "revision"))
            .then_some(column)
        })
        .collect()
}

pub(super) fn stored_revision_columns(
    table: &str,
    stmt: &rusqlite::Statement<'_>,
    offset: usize,
) -> Vec<usize> {
    stmt.column_names()
        .enumerate()
        .skip(offset)
        .filter_map(|(column, name)| {
            let derived = match table {
                // The plugin's markNoteReady/markNoteChecked write the check and
                // readiness timestamps; smart-notes/storage writes the compiled
                // check, its manifest/hash/cron/version, failure counts, backoff,
                // false-since and liveness state, policy version, and ready_reason.
                // Keep status: dismissNotes lets the person edit it.
                "notes" | "smart_notes" => {
                    matches!(
                        name,
                        "updated_at"
                            | "last_checked_at"
                            | "ready_at"
                            | "ready_reason"
                            | "compiled_check"
                            | "manifest_json"
                            | "policy_version"
                    ) || name.starts_with("check_")
                }
                // dreamer::store::settle_slot writes the run state; reflect_events,
                // maintain_docs and curate also advance watermark_json. Rebuilds
                // and restart advance next_due_at without changing the schedule.
                "dream_schedules" => matches!(
                    name,
                    "next_due_at"
                        | "last_run_at"
                        | "last_status"
                        | "last_error"
                        | "failures"
                        | "watermark_json"
                ),
                // The dreamer records which version of its lease each batch
                // ran under without changing the run's decisions or outcome.
                "dream_task_runs" => name == "leases_json",
                // refresh_primers::promote fills in missing question vectors.
                "primer_candidates" => {
                    matches!(name, "question_embedding" | "question_embedding_model_id")
                }
                // upkeep's commit indexer stamps when it wrote the index row.
                "git_commits" => name == "indexed_at",
                // A tool call of the chat forgets the old numbers it has shown
                // the new meaning of.
                crate::moved_numbers::TABLE => matches!(name, "memories" | "notes"),
                // Upkeep can regenerate a vector without changing its commit.
                "git_commit_embeddings" => matches!(name, "embedding" | "created_at"),
                _ => false,
            };
            (!derived).then_some(column)
        })
        .collect()
}

fn read_records(conn: &Connection, project: &str, records: &mut Group) -> rusqlite::Result<()> {
    for (table, selection, count) in record_tables() {
        scan(conn, table, selection, project, records, count)?;
    }
    Ok(())
}

pub(super) fn record_tables() -> Vec<(&'static str, &'static str, Option<&'static str>)> {
    let mut tables = Vec::new();
    // The dreamer and Git sweep leases coordinate current work. Reviews omit
    // them because they do not belong to the project's stored content.
    for table in ["dream_task_runs", "dream_schedules"] {
        tables.push((
            table,
            "r.level = 'project' AND r.owner_id = ?1",
            (table == "dream_task_runs").then_some("task_runs"),
        ));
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
        tables.push((table, selection, Some("keeper_rows")));
    }
    tables.push(("docs_proposals", "r.project = ?1", Some("docs_proposals")));
    for (table, count) in [
        ("primer_candidates", Some("answer_candidates")),
        ("git_commit_embeddings", None),
        ("git_commits", Some("indexed_commits")),
        ("retrospective_processed_windows", None),
    ] {
        tables.push((table, "r.project_path = ?1", count));
    }
    tables
}

pub(super) fn record_order(kind: &str) -> usize {
    record_tables()
        .iter()
        .position(|(table, ..)| *table == kind)
        .unwrap_or(usize::MAX)
}

/// The project each chat belongs to now, by harness and session id; `None`
/// when it has no project or its saved states disagree. With `session`, only
/// the chats that have this id.
///
/// The project saved by the chat's last Setup wins over `session_projects`,
/// whose row is written with a chat's summaries: a chat that went on in
/// another project or left projects entirely keeps its old row until the
/// next summary. Only a chat without a saved Setup uses that row.
fn chat_projects(
    context: &Connection,
    sessions: Option<&Connection>,
    session: Option<&str>,
) -> rusqlite::Result<BTreeMap<(String, String), Option<String>>> {
    let mut projects: BTreeMap<(String, String), Option<String>> = context
        .prepare(
            "SELECT harness, session_id, project_path FROM session_projects
              WHERE ?1 IS NULL OR session_id = ?1",
        )?
        .query_map([session], |row| {
            Ok(((row.get(0)?, row.get(1)?), row.get(2)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let Some(sessions) = sessions else {
        return Ok(projects);
    };
    // A fleet join gives a project a new id in `mc.db` only.
    let joined = crate::legacy_projects::joins::project_aliases(context).unwrap_or_default();
    let mut saved = BTreeMap::<(String, String), BTreeSet<Option<String>>>::new();
    let mut states = sessions.prepare(
        "SELECT harness, session, json_extract(state, '$.setup_scope.project.id')
           FROM sessions WHERE (?1 IS NULL OR session = ?1)
            AND CASE WHEN json_valid(state) THEN json_type(state, '$.setup_scope') = 'object' END",
    )?;
    let mut rows = states.query([session])?;
    while let Some(row) = rows.next()? {
        let id: Option<String> = row.get(2)?;
        let id = id.map(|id| joined.get(&id).cloned().unwrap_or(id));
        saved
            .entry((row.get(0)?, row.get(1)?))
            .or_default()
            .insert(id);
    }
    for ((harness, session), named) in saved {
        // The state a chat left under the name it had before a move is no
        // chat of its own; it goes with the chat that has the name now.
        if crate::retire::move_records::name_left(context, &harness, &session)? {
            continue;
        }
        let mut named = named.into_iter();
        let only = named.next().filter(|_| named.next().is_none()).flatten();
        projects.insert((harness, session), only);
    }
    Ok(projects)
}

/// The project's chats that a removal offers, and the session ids another
/// chat has too: one left out here, or one of another project. Tables that
/// know a chat by its id alone can't tell those chats apart.
pub(super) fn eligible_chats(
    context: &Connection,
    sessions: Option<&Connection>,
    project: &str,
) -> rusqlite::Result<(Vec<Chat>, HashSet<String>)> {
    let clean_slate = crate::preset::HistorySource::is_clean_slate("p");
    let mut clean_slate = context.prepare(&format!(
        "SELECT {clean_slate} FROM (SELECT ?1 AS harness, ?2 AS session_id) p"
    ))?;
    let mut chats = Vec::new();
    let mut shared_ids = HashSet::new();
    let mut state = sessions
        .map(|sessions| {
            let states = crate::store::chat_rows::Table::Sessions
                .select("r.runner, json_extract(state, '$.preset') <> 'head' AS non_head");
            let contexts = crate::store::chat_rows::Table::MemoryContexts.select("r.runner, 0");
            sessions.prepare(&format!(
                "SELECT CASE WHEN COUNT(DISTINCT runner) = 1 THEN NULLIF(MIN(runner), '') END,
                        COALESCE(MAX(non_head), 0)
                 FROM (SELECT * FROM ({states}) UNION ALL SELECT * FROM ({contexts}))"
            ))
        })
        .transpose()?;
    for ((harness, session_id), belongs) in chat_projects(context, sessions, None)? {
        if belongs.as_deref() != Some(project) {
            shared_ids.insert(session_id);
            continue;
        }
        let clean_slate: bool =
            clean_slate.query_row(params![harness, session_id], |row| row.get(0))?;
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
            shared_ids.insert(session_id);
        } else {
            chats.push(Chat {
                harness,
                session_id,
                runner,
                items: Vec::new(),
            });
        }
    }
    Ok((chats, shared_ids))
}

fn read_chats(
    context: &Connection,
    sessions: Option<&Connection>,
    project: &str,
    group: &mut Group,
) -> rusqlite::Result<()> {
    let (mut chats, shared_ids) = eligible_chats(context, sessions, project)?;
    if chats.is_empty() {
        return Ok(());
    }
    group.counts.insert("chats", chats.len());
    for chat in &mut chats {
        let keys = chat_keys(
            context,
            &chat.harness,
            &chat.session_id,
            !shared_ids.contains(&chat.session_id),
        )?;
        let start = group.items.len();
        read_chat_rows(
            context,
            sessions,
            [&chat.harness, &chat.session_id],
            &keys,
            group,
        )?;
        chat.items = group.items[start..].to_vec();
    }
    group.chats = Some(chats);
    Ok(())
}

/// What [`read_chat_rows`] selects one chat's rows by: its current name, and
/// the name its rows of the message tables are stored under. `by_id` is
/// false when another chat shares the id, which leaves out the tables that
/// know a chat by its id alone.
fn chat_keys(
    context: &Connection,
    harness: &str,
    session: &str,
    by_id: bool,
) -> rusqlite::Result<String> {
    let stored = storage_name::storage_of(context, harness, session)?;
    let ids: Vec<&str> = by_id.then_some(session).into_iter().collect();
    let stored_ids: Vec<&str> = stored
        .iter()
        .filter(|_| by_id)
        .map(|name| name.session())
        .collect();
    let stored_pairs: Vec<[&str; 2]> = stored
        .iter()
        .map(|name| [name.harness(), name.session()])
        .collect();
    Ok(json!({
        "pairs": [[harness, session]],
        "ids": ids,
        "stored_pairs": stored_pairs,
        "stored_ids": stored_ids,
    })
    .to_string())
}

fn read_chat_rows(
    context: &Connection,
    sessions: Option<&Connection>,
    chat: [&str; 2],
    keys: &str,
    group: &mut Group,
) -> rusqlite::Result<()> {
    for table in tables::DELETED {
        let count = match table.name {
            // These have their own groups even when they name a source chat.
            "primer_candidates" | "memory_observations" => continue,
            "session_notes" | "notes" => Some("notes_in_chats"),
            "compartments" | "recomp_compartments" => Some("summaries"),
            _ => None,
        };
        let stored = storage_name::TABLES.contains(&table.name);
        let selection = match table.scope {
            ChatScope::Harness(filter) => {
                let belongs = if stored {
                    stored_pair("r.harness", "r.session_id")
                } else {
                    chat_pair("r.harness", "r.session_id")
                };
                if filter.is_empty() {
                    belongs
                } else {
                    format!("({filter}) AND {belongs}")
                }
            }
            ChatScope::Session if stored => stored_id("r.session_id"),
            ChatScope::Session => chat_id("r.session_id"),
            ChatScope::SourceSession | ChatScope::Publication => chat_id("r.source_session_id"),
            ChatScope::MessageText => format!(
                "r.rowid IN (SELECT m.fts_rowid FROM message_fts_rowid_map m WHERE {})",
                stored_id("m.session_id")
            ),
            ChatScope::OfPublication => in_publication(),
            ChatScope::FactLink => format!(
                "r.fact_id IN (SELECT r.id FROM memory_pending_facts r WHERE {0}) OR
                 r.block_id IN (SELECT r.id FROM memory_fact_blocks r WHERE {0})",
                in_publication()
            ),
        };
        scan(context, table.name, &selection, keys, group, count)?;
    }
    for (table, selection) in chat_record_tables() {
        scan(context, table, &selection, keys, group, None)?;
    }

    if let Some(sessions) = sessions {
        use crate::store::chat_rows::Table;

        // A chat that moved to another harness left saved state under its
        // earlier names. The erase clears that too, so list it with the chat.
        let [harness, session] = chat.map(str::to_owned);
        let mut names = crate::retire::move_records::earlier_names(context, &harness, &session)?;
        names.push((harness, session));
        let keys = &json!({ "pairs": names }).to_string();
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
                scan(sessions, table, &selection, keys, group, None)?;
            } else if let Some(chat_table) = match table {
                "sessions" => Some(Table::Sessions),
                "memory_contexts" => Some(Table::MemoryContexts),
                "view_decisions" => Some(Table::ViewDecisions),
                _ => None,
            } {
                for (harness, session) in &names {
                    scan_query(
                        sessions,
                        table,
                        |select| chat_table.select(select),
                        [harness, session],
                        group,
                        None,
                    )?;
                }
            } else {
                scan(sessions, table, &belongs, keys, group, None)?;
            }
        }
    }
    Ok(())
}

/// The chat's rows in the stamp, import and rescore tables, which name the
/// chat in their own columns.
fn chat_record_tables() -> [(&'static str, String); 4] {
    [
        (tables::STAMP_TABLE, chat_pair("r.harness", "r.session")),
        ("mc_import_replies", chat_id("r.destination_session")),
        (
            "mc_import_records",
            chat_pair("r.destination_harness", "r.destination_session"),
        ),
        ("rescore_items", chat_id("r.target_session_id")),
    ]
}

/// What a reviewed chat holds now.
pub(super) enum CurrentChat {
    /// Another project or harness claims the chat id, or rows remain
    /// without the ownership that would authorize erasing them.
    Unowned,
    /// No chat content remains in either store. Identity evidence that a
    /// finished retire keeps on purpose (`tables::identity_evidence`) may.
    Gone,
    /// The chat's rows, identity evidence included, as a review lists them.
    Rows(Vec<Item>),
}

pub(super) fn read_chat(
    context: &Connection,
    sessions: Option<&Connection>,
    project: &str,
    harness: &str,
    session: &str,
) -> rusqlite::Result<CurrentChat> {
    let owners = chat_projects(context, sessions, Some(session))?;
    let owned = owners.len() == 1
        && owners
            .iter()
            .all(|((held, _), belongs)| held == harness && belongs.as_deref() == Some(project));
    if !owners.is_empty() && !owned {
        return Ok(CurrentChat::Unowned);
    }
    let keys = chat_keys(context, harness, session, true)?;
    let mut group = Group::new("chats", Scope::ThisComputer, &[]);
    read_chat_rows(context, sessions, [harness, session], &keys, &mut group)?;
    let mut evidence = Group::new("chats", Scope::ThisComputer, &[]);
    for (table, condition) in tables::identity_evidence("r.") {
        let (_, selection) = chat_record_tables()
            .into_iter()
            .find(|(name, _)| *name == table)
            .ok_or(rusqlite::Error::InvalidQuery)?;
        let selection = format!("({selection}) AND ({condition})");
        scan(context, table, &selection, &keys, &mut evidence, None)?;
    }
    let evidence: HashSet<_> = evidence
        .items
        .iter()
        .map(|item| (item.kind, item.id.to_string()))
        .collect();
    if group
        .items
        .iter()
        .all(|item| evidence.contains(&(item.kind, item.id.to_string())))
    {
        return Ok(CurrentChat::Gone);
    }
    // Missing ownership cannot authorize an erase of leftover rows.
    Ok(if owned {
        CurrentChat::Rows(group.items)
    } else {
        CurrentChat::Unowned
    })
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
    // Older tables key by session id alone. The ids already leave out the
    // ones another chat has too.
    format!("{id} IN (SELECT value FROM json_each(?1, '$.ids'))")
}

/// [`chat_pair`] for a message table, whose rows carry the storage name.
fn stored_pair(harness: &str, id: &str) -> String {
    format!(
        "({harness}, {id}) IN (SELECT value ->> 0, value ->> 1 FROM json_each(?1, '$.stored_pairs'))"
    )
}

/// [`chat_id`] for a message table: the rows carry the storage id.
fn stored_id(id: &str) -> String {
    format!("{id} IN (SELECT value FROM json_each(?1, '$.stored_ids'))")
}

fn scan(
    conn: &Connection,
    table: &'static str,
    condition: &str,
    param: &str,
    group: &mut Group,
    count: Option<&'static str>,
) -> rusqlite::Result<()> {
    scan_query(
        conn,
        table,
        |select| format!("SELECT {select} FROM {table} r WHERE {condition}"),
        [param],
        group,
        count,
    )
}

fn scan_query(
    conn: &Connection,
    table: &'static str,
    sql: impl FnOnce(&str) -> String,
    params: impl rusqlite::Params,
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
    let mut statement = conn.prepare(&sql(select))?;
    let columns = stored_revision_columns(table, &statement, row_start);
    let mut rows = statement.query(params)?;
    while let Some(row) = rows.next()? {
        group.push(
            Item {
                kind: table,
                id: row_id(row, &identity_columns)?,
                revision: json!(row_revision(row, columns.iter().copied())?),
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

/// Hash the selected columns in schema order. The SQLite type tag and
/// length keep equal-looking values (such as text and blob) distinct.
pub(super) fn row_revision(
    row: &Row<'_>,
    columns: impl IntoIterator<Item = usize>,
) -> rusqlite::Result<String> {
    revision(row, columns, None)
}

pub(super) fn local_row_revision(
    table: &str,
    row: &Row<'_>,
    columns: impl IntoIterator<Item = usize>,
) -> rusqlite::Result<String> {
    let metadata = (table == "memories")
        .then(|| row.as_ref().column_index("metadata_json"))
        .transpose()?;
    revision(row, columns, metadata)
}

fn revision(
    row: &Row<'_>,
    columns: impl IntoIterator<Item = usize>,
    metadata: Option<usize>,
) -> rusqlite::Result<String> {
    let mut hash = Sha256::new();
    for column in columns {
        let value = row.get_ref(column)?;
        let normalized;
        let value = match value {
            ValueRef::Text(bytes) if metadata == Some(column) => {
                match serde_json::from_slice::<Value>(bytes) {
                    Ok(mut metadata @ Value::Object(_)) => {
                        crate::replica::removal::strip_metadata_bookkeeping(&mut metadata);
                        if metadata.is_null() {
                            ValueRef::Null
                        } else {
                            normalized =
                                serde_jcs::to_vec(&metadata).expect("memory metadata is JSON");
                            ValueRef::Text(&normalized)
                        }
                    }
                    _ => value,
                }
            }
            _ => value,
        };
        match value {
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
                hash.update([if matches!(value, ValueRef::Text(_)) {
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

#[cfg(test)]
#[path = "inventory_tests.rs"]
mod tests;
