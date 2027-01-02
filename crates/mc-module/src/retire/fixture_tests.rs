//! A store filled for retire tests: rows of every session-keyed table for
//! several sessions, and the project's own rows that name them.

use std::collections::BTreeMap;

use rusqlite::{params, types::Value as Sql, Connection};

use crate::context_db::ContextDb;
use crate::retire::delete::Target;

/// The session a test retires, and its harness.
pub(crate) const GONE: &str = "ses_retired";
pub(crate) const HARNESS: &str = "pi";
/// A session of another agent in the same store.
pub(crate) const OTHER: &str = "ses_other";
pub(crate) const PROJECT: &str = "proj-1";
/// The agent the seeded observations name.
pub(crate) const AGENT: &str = "agent-1";

/// A delete of chat id `session` of [`AGENT`]. The chat goes whole, under
/// every harness; `_harness` names the one the test seeded.
pub(crate) fn everything<'a>(_harness: &'a str, session: &'a str) -> Target<'a> {
    Target {
        session,
        agent: AGENT,
    }
}

/// A fresh store at this build's schema, in a file under `dir`.
pub(crate) fn store(dir: &std::path::Path) -> Connection {
    let path = dir.join("context.db");
    drop(ContextDb::create_for_tests(&path).unwrap());
    let conn = crate::retire::metadata::test_guard::open(&path).unwrap();
    conn.busy_timeout(std::time::Duration::from_secs(120))
        .unwrap();
    conn
}

pub(crate) fn seed_pi_settled_at(conn: &Connection, session: &str) -> BTreeMap<String, String> {
    let rows = BTreeMap::from([
        (session.to_owned(), "1760000000000".into()),
        (format!("{session}:other"), "1760000000001".into()),
    ]);
    for (id, value) in &rows {
        conn.execute(
            "INSERT INTO schema_migrations_meta VALUES ('pi_rich_text_rows_settled_at:' || ?1, ?2)",
            params![id, value],
        )
        .unwrap();
    }
    rows
}

pub(crate) fn pi_settled_at_rows(conn: &Connection) -> BTreeMap<String, String> {
    conn.prepare(
        "SELECT substr(key, length('pi_rich_text_rows_settled_at:') + 1), value
         FROM schema_migrations_meta WHERE key GLOB 'pi_rich_text_rows_settled_at:*'",
    )
    .unwrap()
    .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
    .unwrap()
    .collect::<rusqlite::Result<_>>()
    .unwrap()
}

/// Every table with a `session_id` column, and whether it has `harness`.
pub(crate) fn session_tables(conn: &Connection) -> Vec<(String, bool)> {
    conn.prepare(
        "SELECT m.name, EXISTS(SELECT 1 FROM pragma_table_info(m.name) WHERE name = 'harness')
           FROM sqlite_master m WHERE m.type = 'table'
            AND EXISTS(SELECT 1 FROM pragma_table_info(m.name) WHERE name = 'session_id')
          ORDER BY m.name",
    )
    .unwrap()
    .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
    .unwrap()
    .collect::<rusqlite::Result<_>>()
    .unwrap()
}

struct Column {
    name: String,
    kind: String,
    not_null: bool,
    default: bool,
    pk: bool,
}

fn columns(conn: &Connection, table: &str) -> Vec<Column> {
    conn.prepare(
        "SELECT name, type, \"notnull\", dflt_value IS NOT NULL, pk FROM pragma_table_info(?1)",
    )
    .unwrap()
    .query_map([table], |row| {
        Ok(Column {
            name: row.get(0)?,
            kind: row.get::<_, String>(1)?.to_ascii_uppercase(),
            not_null: row.get(2)?,
            default: row.get(3)?,
            pk: row.get::<_, i64>(4)? > 0,
        })
    })
    .unwrap()
    .collect::<rusqlite::Result<_>>()
    .unwrap()
}

/// Values a column's CHECK accepts, where a plain value would not do.
fn known(conn: &Connection, table: &str, column: &str, session: &str, n: i64) -> Option<Sql> {
    let text = |value: &str| Some(Sql::Text(value.into()));
    match (table, column) {
        ("embedding_measurement_corpus", "dedup_key") => text(&format!("{session}-{n}")),
        // Rows found through a publication name the chat's own one.
        (
            "memory_pending_facts" | "memory_fact_blocks" | "memory_activity_ledger",
            "publication_id",
        ) => text(&format!("pub-{session}")),
        (_, "source_session_id") => text(session),
        // An undo selection names its summary and no revision.
        ("compartment_score_selections", "compartment_id") => conn
            .query_row(
                "SELECT id FROM compartments WHERE session_id = ?1 ORDER BY id LIMIT 1",
                [session],
                |row| row.get(0),
            )
            .ok()
            .map(Sql::Integer),
        ("compartment_score_selections", "revision_id") => Some(Sql::Null),
        ("notes", "type") => text("session"),
        ("compartment_score_selections", "origin") => text("undo"),
        ("memory_stage_attempts", "state") => text("published"),
        ("memory_stage_attempts", "stage") => text("turn_one"),
        ("memory_stage_attempts", "request_json") => text("{}"),
        ("memory_check_attempts", "state") => text("resolved"),
        ("memory_check_attempts", "decision_key") => text("[\"p\",0]"),
        ("memory_check_attempts", "request_json") => text("{}"),
        ("m0_mutation_log", "mutation_type") => text("compartment_delete"),
        ("tool_owner_backfill_state", "status") => text("pending"),
        ("host_runner_views", "state") => text("applied"),
        _ => None,
    }
}

/// One row of `table` for (`session`, `harness`), with every required
/// column filled. `n` makes values unique between rows; a column a foreign
/// key names takes a row of the referenced table, the session's when it has
/// one. Integers are tried as `n`, then 1, then 0, for CHECKs that allow
/// only a few values. Returns the error when the table refuses every try.
pub(crate) fn seed_row(
    conn: &Connection,
    table: &str,
    session: &str,
    harness: &str,
    n: i64,
) -> Result<(), String> {
    let columns = columns(conn, table);
    let rowid_alias = columns.iter().filter(|column| column.pk).count() == 1;
    let foreign: Vec<(String, String)> = conn
        .prepare("SELECT \"from\", \"table\" FROM pragma_foreign_key_list(?1)")
        .unwrap()
        .query_map([table], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    let mut last = String::new();
    for integer in [n, 1, 0] {
        let mut names = Vec::new();
        let mut values = Vec::new();
        for column in &columns {
            let value = match column.name.as_str() {
                "session_id" => Sql::Text(session.into()),
                "harness" => Sql::Text(harness.into()),
                "project_path" => Sql::Text(PROJECT.into()),
                name => {
                    if let Some(value) = known(conn, table, name, session, n) {
                        value
                    } else if let Some((_, target)) = foreign.iter().find(|(from, _)| from == name)
                    {
                        let has_session = conn
                            .query_row(
                                "SELECT EXISTS(SELECT 1 FROM pragma_table_info(?1) WHERE name = 'session_id')",
                                [target],
                                |row| row.get::<_, bool>(0),
                            )
                            .unwrap();
                        let sql = if has_session {
                            format!("SELECT rowid FROM \"{target}\" WHERE session_id = ?1 ORDER BY rowid LIMIT 1")
                        } else {
                            format!("SELECT rowid FROM \"{target}\" WHERE ?1 IS NOT NULL ORDER BY rowid LIMIT 1")
                        };
                        match conn.query_row(&sql, [session], |row| row.get::<_, i64>(0)) {
                            Ok(id) => Sql::Integer(id),
                            Err(_) => continue,
                        }
                    } else {
                        match None::<Sql> {
                            Some(value) => value,
                            None if column.pk && rowid_alias && column.kind == "INTEGER" => {
                                continue
                            }
                            None if !column.not_null || column.default => continue,
                            None if column.kind.contains("INT") => Sql::Integer(integer),
                            None if column.kind.contains("REAL") => Sql::Real(integer as f64),
                            None if column.kind.contains("BLOB") => Sql::Blob(vec![n as u8]),
                            None => Sql::Text(format!("{table}-{name}-{session}-{n}")),
                        }
                    }
                }
            };
            names.push(format!("\"{}\"", column.name));
            values.push(value);
        }
        let placeholders = (1..=values.len())
            .map(|index| format!("?{index}"))
            .collect::<Vec<_>>()
            .join(", ");
        match conn.execute(
            &format!(
                "INSERT INTO \"{table}\" ({}) VALUES ({placeholders})",
                names.join(", ")
            ),
            rusqlite::params_from_iter(values),
        ) {
            Ok(_) => return Ok(()),
            Err(error) => last = format!("{table}: {error}"),
        }
        // A trigger may have written the session's row already (a summary
        // bumps its history counter).
        let present: bool = conn
            .query_row(
                &format!("SELECT EXISTS(SELECT 1 FROM \"{table}\" WHERE session_id = ?1)"),
                [session],
                |row| row.get(0),
            )
            .unwrap_or(false);
        if present && n == 1 {
            return Ok(());
        }
    }
    Err(last)
}

/// Fill every session-keyed table with `rows` rows for the session, then
/// the publication chain, the message index and the project's own rows
/// that name it. Returns the tables whose constraints refused a plain row.
pub(crate) fn seed_session(
    conn: &Connection,
    session: &str,
    harness: &str,
    rows: i64,
) -> Vec<String> {
    let mut refused = Vec::new();
    // Summaries first: rows of other tables refer to them.
    let mut tables = session_tables(conn);
    tables.sort_by_key(|(table, _)| table != "compartments");
    for (table, _) in tables {
        if table == "message_history_fts" || table == "message_fts_rowid_map" {
            continue;
        }
        for n in 0..rows {
            if let Err(error) = seed_row(conn, &table, session, harness, n + 1) {
                // A table that keeps one row per session refuses the
                // second; only a refused first row is a gap.
                if n == 0 {
                    refused.push(error);
                }
                break;
            }
        }
    }
    seed_messages(conn, session, harness, rows);
    if harness == HARNESS {
        seed_publication(conn, session, harness, &format!("pub-{session}"));
        seed_project_rows(conn, session);
    }
    refused
}

/// Searchable messages of the session, with their rowid map.
pub(crate) fn seed_messages(conn: &Connection, session: &str, harness: &str, count: i64) {
    // Ordinals of the same session id under another harness don't collide.
    let first = if harness == HARNESS { 0 } else { 1_000_000 };
    for ordinal in first..first + count {
        conn.execute(
            "INSERT INTO message_history_fts (session_id, message_ordinal, message_id, role, content)
             VALUES (?1, ?2, ?3, 'user', ?4)",
            params![session, ordinal, format!("msg-{ordinal}"), format!("text {session} {ordinal}")],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO message_fts_rowid_map (session_id, message_ordinal, fts_rowid)
             VALUES (?1, ?2, last_insert_rowid())",
            params![session, ordinal],
        )
        .unwrap();
    }
}

/// A committed publication of the session, with a fact in each state, a
/// block, a link and a ledger row.
pub(crate) fn seed_publication(conn: &Connection, session: &str, harness: &str, publication: &str) {
    conn.execute(
        "INSERT INTO memory_publications (publication_id, project_path, source_session_id, commit_order, committed_at)
         VALUES (?1, ?2, ?3, (SELECT COALESCE(MAX(commit_order), 0) + 1 FROM memory_publications), 5)",
        params![publication, PROJECT, session],
    )
    .unwrap();
    for (index, state) in ["retryable", "applied", "covered", "decided_pending"]
        .iter()
        .enumerate()
    {
        conn.execute(
            "INSERT INTO memory_pending_facts (project_path, publication_id, fact_index, category, content, state)
             VALUES (?1, ?2, ?3, 'naming', ?4, ?5)",
            params![PROJECT, publication, index as i64, format!("fact {index} of {session}"), state],
        )
        .unwrap();
    }
    conn.execute(
        "INSERT INTO memory_fact_blocks (publication_id, source_session_id, start_ordinal, end_ordinal, role, parts_json, joined_text)
         VALUES (?1, ?2, 1, 2, 'user', '[]', ?3)",
        params![publication, session, format!("chat text of {session}")],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO memory_fact_block_links (fact_id, block_id)
         SELECT f.id, b.id FROM memory_pending_facts f, memory_fact_blocks b
          WHERE f.publication_id = ?1 AND b.publication_id = ?1",
        params![publication],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO memory_activity_ledger (project_path, publication_id, compartment_id, committed_at)
         VALUES (?1, ?2, 1, 5)",
        params![PROJECT, publication],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO memory_stage_attempts (stage_key, project_path, publication_id, run_attempt, stage,
             session_id, harness, carrier, state, request_json, started_at)
         VALUES (?1, ?2, ?3, 1, 'turn_one', ?4, ?5, 'ck-mc', 'published', '{}', 5)",
        params![format!("stage-{publication}"), PROJECT, publication, session, harness],
    )
    .unwrap();
}

/// What the project keeps that names the session: a memory written in it,
/// a smart note, a promoted primer, a classification item with its
/// excerpt, a decision receipt, a plugin move journal row, observations
/// (one read by the review, one not) and a tool proposal.
pub(crate) fn seed_project_rows(conn: &Connection, session: &str) {
    conn.execute(
        "INSERT INTO memories (level, owner_id, category, origin_category, content, normalized_hash,
             source_session_id, source_agent_id, first_seen_at, created_at, updated_at, last_seen_at)
         VALUES ('project', ?1, 'naming', 'naming', ?2, ?3, ?4, 'agent-1', 1, 1, 1, 1)",
        params![PROJECT, format!("memory from {session}"), format!("hash-{session}"), session],
    )
    .unwrap();
    let memory: i64 = conn.last_insert_rowid();
    conn.execute(
        "INSERT INTO notes (type, status, content, session_id, project_path, created_at, updated_at, harness)
         VALUES ('smart', 'pending', ?1, ?2, ?3, 1, 1, ?4)",
        params![format!("smart note from {session}"), session, PROJECT, HARNESS],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO primers (project_path, question, answer, source_candidate_ids, created_at, updated_at)
         VALUES (?1, ?2, 'an answer', '[1]', 1, 1)",
        params![PROJECT, format!("primer from {session}")],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO memory_classification_items (project_path, memory_id, saved_revision,
             source_session_id, tool_call_part_id, save_ordinal, excerpt)
         VALUES (?1, ?2, 1, ?3, ?4, 1, ?5)",
        params![
            PROJECT,
            memory,
            session,
            format!("part-{session}"),
            format!("excerpt of {session}")
        ],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO memory_decision_receipts (decision_key, project_path, fact_id, receipt_json, resolved_at)
         VALUES (?1, ?2, (SELECT MIN(id) FROM memory_pending_facts WHERE content LIKE ?3), '{}', 1)",
        params![format!("receipt-{session}"), PROJECT, format!("% of {session}")],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO migration_pending (migration_key, source_session_id, target_harness, pi_session_id,
             final_path, stage_path, content_sha256, phase, created_at)
         VALUES (?1, ?2, 'pi', 'p', '/f', '/s', 'h', 'staged', 1)",
        params![format!("move-{session}"), session],
    )
    .unwrap();
    for consumed in [None, Some(9)] {
        conn.execute(
            "INSERT INTO memory_observations (content, session_id, agent_id, created_at, consumed_at)
             VALUES (?1, ?2, 'agent-1', 1, ?3)",
            params![format!("observed in {session}"), session, consumed],
        )
        .unwrap();
    }
    conn.execute(
        "INSERT INTO memory_tool_proposals (project_path, source_session_id, proposal_key, writer, operation,
             target_ids_json, expected_revisions_json, proposal_json, reason, created_at)
         VALUES (?1, ?2, ?3, 'w', 'update', '[]', '[]', '{}', 'r', 1)",
        params![PROJECT, session, format!("proposal-{session}")],
    )
    .unwrap();
}

/// Every row of every table as JSON text, by table.
pub(crate) fn dump(conn: &Connection) -> BTreeMap<String, Vec<String>> {
    let tables: Vec<String> = conn
        .prepare("SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    // Full-text indexes keep their own shadow tables, whose layout depends on
    // how the writes were grouped; the virtual table's rows are compared.
    let virtual_tables: Vec<String> = conn
        .prepare(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND sql LIKE 'CREATE VIRTUAL%'",
        )
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    let mut all = BTreeMap::new();
    for table in tables {
        if virtual_tables
            .iter()
            .any(|name| table.starts_with(&format!("{name}_")))
        {
            continue;
        }
        let names: Vec<String> = conn
            .prepare("SELECT name FROM pragma_table_info(?1)")
            .unwrap()
            .query_map([&table], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        if names.is_empty() {
            continue;
        }
        let columns = names
            .iter()
            .map(|name| format!("quote(\"{name}\")"))
            .collect::<Vec<_>>()
            .join(", ");
        let Ok(mut statement) = conn.prepare(&format!(
            "SELECT json_array({columns}) FROM \"{table}\" ORDER BY 1"
        )) else {
            continue;
        };
        let rows: Vec<String> = statement
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        all.insert(table, rows);
    }
    all
}

/// The retire's own records, which a decision writes.
const RETIRE_TABLES: &[&str] = &["retire_chats"];

/// [`dump`] without the retire's own records.
pub(crate) fn dump_without_retire(conn: &Connection) -> BTreeMap<String, Vec<String>> {
    without_retire(&dump(conn))
}

/// `dump` without the retire's own records.
pub(crate) fn without_retire(
    dump: &BTreeMap<String, Vec<String>>,
) -> BTreeMap<String, Vec<String>> {
    dump.iter()
        .filter(|(table, _)| !RETIRE_TABLES.contains(&table.as_str()))
        .map(|(table, rows)| (table.clone(), rows.clone()))
        .collect()
}

/// The historic leftover tables real stores carry from earlier plugin
/// versions, as those versions created them (the shapes the upgrade
/// rehearsal's legacy profiles pin, `scripts/lib/upgrade-schema.ts`).
pub(crate) const LEGACY_TABLES_SQL: &str = "
    CREATE TABLE recalls(tag_id INTEGER,session_id TEXT,original_content TEXT,created_at INTEGER,PRIMARY KEY(session_id,tag_id));
    CREATE INDEX idx_recalls_session ON recalls(session_id);
    CREATE TABLE session_notes(id INTEGER PRIMARY KEY AUTOINCREMENT,session_id TEXT NOT NULL,content TEXT NOT NULL,created_at INTEGER NOT NULL);
    CREATE INDEX idx_session_notes_session ON session_notes(session_id);
    CREATE TABLE session_project_backfill_state(harness TEXT PRIMARY KEY,status TEXT NOT NULL CHECK (status IN ('running','completed')),started_at INTEGER,lease_expires_at INTEGER,completed_at INTEGER,holder_id TEXT);
    CREATE TABLE mirror_memory_repair_state(id INTEGER PRIMARY KEY CHECK(id = 1),dirty INTEGER NOT NULL DEFAULT 0 CHECK(dirty IN (0,1)),updated_at INTEGER NOT NULL DEFAULT 0);
    CREATE TABLE smart_notes(id INTEGER PRIMARY KEY AUTOINCREMENT,project_path TEXT NOT NULL,content TEXT NOT NULL,surface_condition TEXT NOT NULL,status TEXT NOT NULL DEFAULT 'pending',created_session_id TEXT,created_at INTEGER NOT NULL,updated_at INTEGER NOT NULL,last_checked_at INTEGER,ready_at INTEGER,ready_reason TEXT);
    CREATE INDEX idx_smart_notes_project_status ON smart_notes(project_path, status);
";

/// Give a store every historic leftover table.
pub(crate) fn add_legacy_tables(conn: &Connection) {
    conn.execute_batch(LEGACY_TABLES_SQL).unwrap();
}
