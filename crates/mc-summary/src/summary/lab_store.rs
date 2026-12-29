//! Read the recorded run and isolate the second turn's working set.

use std::collections::BTreeMap;
use std::path::Path;

use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use serde::{Deserialize, Serialize};

use crate::context_db::{ContextDb, CONTEXT_BUSY_TIMEOUT};

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Case {
    pub session: String,
    pub harness: String,
    pub from: u64,
    pub until: u64,
}

#[derive(Serialize)]
pub struct Recorded {
    id: i64,
    provider: Option<String>,
    model: Option<String>,
    at_ms: i64,
    first_summary: Option<i64>,
    last_summary: Option<i64>,
}

pub fn open(path: &Path) -> Result<Connection, String> {
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|error| error.to_string())?;
    conn.busy_timeout(CONTEXT_BUSY_TIMEOUT)
        .map_err(|error| error.to_string())?;
    crate::memory_profile::visibility::install_sql(&conn).map_err(|error| error.to_string())?;
    Ok(conn)
}

const RUNS: &str = "SELECT h.id,h.session_id,h.harness,h.chunk_start_ordinal,h.chunk_end_ordinal,
    s.provider_id,s.model_id,h.created_at,h.compartment_id_min,h.compartment_id_max
    FROM historian_runs h JOIN subagent_invocations s ON s.id=h.subagent_invocation_id
    WHERE h.status='success' AND h.run_kind='incremental' AND s.task='turn_one'
    AND h.chunk_start_ordinal IS NOT NULL AND h.chunk_end_ordinal IS NOT NULL";

fn row(row: &rusqlite::Row<'_>) -> rusqlite::Result<(Case, Recorded)> {
    let end: u64 = mc_base::storage_values::read_unsigned(row, 4)?;
    Ok((
        Case {
            session: row.get(1)?,
            harness: row.get(2)?,
            from: mc_base::storage_values::read_unsigned(row, 3)?,
            until: end.saturating_add(1),
        },
        Recorded {
            id: row.get(0)?,
            provider: row.get(5)?,
            model: row.get(6)?,
            at_ms: row.get(7)?,
            first_summary: row.get(8)?,
            last_summary: row.get(9)?,
        },
    ))
}

pub fn cases(conn: &Connection, count: usize, per_session: usize) -> rusqlite::Result<Vec<Case>> {
    let mut statement = conn.prepare(&format!("{RUNS} ORDER BY h.created_at DESC, h.id DESC"))?;
    let mut rows = statement.query_map([], row)?;
    let mut counts = BTreeMap::new();
    let mut selected = Vec::new();
    while selected.len() < count {
        let Some((case, _)) = rows.next().transpose()? else {
            break;
        };
        let seen = counts
            .entry((case.session.clone(), case.harness.clone()))
            .or_insert(0);
        if *seen < per_session {
            *seen += 1;
            selected.push(case);
        }
    }
    Ok(selected)
}

pub fn recorded(conn: &Connection, case: &Case) -> rusqlite::Result<Option<Recorded>> {
    conn.query_row(
        &format!(
            "{RUNS} AND h.session_id=?1 AND h.harness=?2 AND h.chunk_start_ordinal=?3
                   AND h.chunk_end_ordinal=?4 ORDER BY h.created_at DESC, h.id DESC LIMIT 1"
        ),
        params![
            case.session,
            case.harness,
            mc_base::storage_values::bind_unsigned(case.from)?,
            mc_base::storage_values::bind_unsigned(case.until - 1)?
        ],
        row,
    )
    .optional()
    .map(|value| value.map(|(_, run)| run))
}

pub fn published(
    conn: &Connection,
    case: &Case,
    run: Option<&Recorded>,
) -> rusqlite::Result<Vec<serde_json::Value>> {
    let bounds = run.map_or((Some(0), Some(i64::MAX)), |run| {
        (run.first_summary, run.last_summary)
    });
    conn.prepare("SELECT title,content FROM compartments WHERE session_id=?1 AND harness=?2
        AND start_message>=?3 AND end_message<?4 AND id BETWEEN ?5 AND ?6 ORDER BY sequence")?
        .query_map(params![case.session, case.harness, mc_base::storage_values::bind_unsigned(case.from)?, mc_base::storage_values::bind_unsigned(case.until)?, bounds.0, bounds.1], |row| {
            Ok(serde_json::json!({"title":row.get::<_, String>(0)?,"text":row.get::<_, String>(1)?}))
        })?.collect()
}

pub const SNAPSHOT_MAX: u64 = 256 << 20;

/// Copy a project's runnable backlog, classification inputs and memory rows.
/// The SQLite page cap includes indexes and full-text search shadow tables.
pub fn snapshot(
    path: &Path,
    project: &str,
    workspace: Option<&str>,
    max: u64,
) -> Result<(ContextDb, u64), String> {
    if project == crate::memory_levels::SUMMARY_ONLY_STAGE_KEY {
        return Err("summary-only sends have no project backlog".into());
    }
    let db = ContextDb::in_memory_lab()?;
    let size = with_source(&db, path, max, |tx| {
        for (table, filter) in [
            ("memory_publications", "project_path=?1 AND (EXISTS (SELECT 1 FROM source.memory_pending_facts f WHERE f.project_path=r.project_path AND f.publication_id=r.publication_id AND f.state='retryable') OR (commit_order IS NULL AND EXISTS (SELECT 1 FROM source.memory_stage_attempts s WHERE s.project_path=r.project_path AND s.publication_id=r.publication_id AND s.stage='turn_one')))") ,
            ("memory_pending_facts", "project_path=?1 AND state='retryable' AND publication_id IN (SELECT publication_id FROM main.memory_publications)"),
            ("memory_fact_blocks", "EXISTS (SELECT 1 FROM source.memory_fact_block_links l JOIN main.memory_pending_facts f ON f.id=l.fact_id WHERE l.block_id=r.id)"),
            ("memory_fact_block_links", "fact_id IN (SELECT id FROM main.memory_pending_facts)"),
            ("memory_decision_receipts", "project_path=?1 AND fact_id IN (SELECT id FROM main.memory_pending_facts)"),
            ("memory_classification_items", "project_path=?1 AND state='pending' AND excerpt IS NOT NULL AND EXISTS (SELECT 1 FROM source.memories m WHERE m.id=r.memory_id AND m.level='project' AND m.owner_id=?1)"),
            ("memories", "level='project' AND owner_id=?1"),
            ("memory_embeddings", "memory_id IN (SELECT id FROM main.memories)"),
        ] {
            let bindings = [&project as &dyn rusqlite::ToSql];
            copy_rows(tx, table, filter, &bindings)?;
        }
        if let Some(workspace) = workspace {
            copy_workspace(tx, workspace)?;
        }
        // Old turn-one rows only determine whether an uncommitted publication
        // can be reused. Old turn-two rows only count classification sends.
        tx.execute("INSERT INTO main.memory_stage_attempts
            (stage_key,project_path,publication_id,run_attempt,stage,session_id,harness,carrier,state,request_json,started_at)
            SELECT s.stage_key,s.project_path,s.publication_id,s.run_attempt,s.stage,s.session_id,s.harness,s.carrier,s.state,
                   CASE WHEN s.stage='turn_two' THEN json_object('items',json_extract(s.request_json,'$.items')) ELSE '{}' END,
                   s.started_at
            FROM source.memory_stage_attempts s WHERE s.project_path=?1 AND (
                (s.stage='turn_one' AND EXISTS (SELECT 1 FROM main.memory_publications p WHERE p.publication_id=s.publication_id AND p.commit_order IS NULL))
                OR (s.stage='turn_two' AND EXISTS (
                    SELECT 1 FROM json_each(CASE WHEN typeof(s.request_json)='text' AND json_valid(s.request_json) THEN s.request_json ELSE '{}' END,'$.items') j
                    JOIN main.memory_classification_items i ON i.enqueue_sequence=j.value)))", [project])?;
        // IDs enter the prompt. Preserve the ID sequence values even when the
        // most recently inserted rows are outside this project's scope.
        tx.execute_batch("DELETE FROM main.sqlite_sequence WHERE name IN ('memory_pending_facts','memory_fact_blocks');
            INSERT INTO main.sqlite_sequence SELECT * FROM source.sqlite_sequence WHERE name IN ('memory_pending_facts','memory_fact_blocks');")
    })?;
    Ok((db, size))
}

/// Add only the workspace the second turn will show, once there are facts.
pub fn add_workspace(db: &ContextDb, path: &Path, workspace: &str) -> Result<u64, String> {
    with_source(db, path, SNAPSHOT_MAX, |tx| copy_workspace(tx, workspace))
}

fn copy_workspace(conn: &Connection, workspace: &str) -> rusqlite::Result<()> {
    let bindings = [&workspace as &dyn rusqlite::ToSql];
    copy_rows(
        conn,
        "memories",
        "level='workspace' AND owner_id=?1 AND id NOT IN (SELECT id FROM main.memories)",
        &bindings,
    )?;
    copy_rows(
        conn,
        "memory_embeddings",
        "memory_id IN (SELECT id FROM main.memories WHERE level='workspace' AND owner_id=?1)",
        &bindings,
    )
}

fn copy_rows(
    conn: &Connection,
    table: &str,
    filter: &str,
    bindings: &[&dyn rusqlite::ToSql],
) -> rusqlite::Result<()> {
    // A fresh table and a table migrated through several builds may have
    // their columns in different orders.
    let columns = conn
        .prepare(&format!("PRAGMA main.table_info({table})"))?
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<rusqlite::Result<Vec<_>>>()?
        .join(",");
    let mut statement = conn.prepare(&format!("INSERT INTO main.{table} ({columns}) SELECT {columns} FROM source.{table} AS r WHERE {filter}"))?;
    let count = statement.parameter_count();
    statement.execute(&bindings[..count])?;
    Ok(())
}

fn with_source(
    db: &ContextDb,
    path: &Path,
    max: u64,
    copy: impl FnOnce(&Connection) -> rusqlite::Result<()>,
) -> Result<u64, String> {
    let path = path.canonicalize().map_err(|error| error.to_string())?;
    let mut uri = String::from("file:");
    for byte in path.as_os_str().as_encoded_bytes() {
        use std::fmt::Write as _;
        if byte.is_ascii_alphanumeric() || b"/-._~:".contains(byte) {
            uri.push(*byte as char);
        } else {
            write!(uri, "%{byte:02X}").expect("string write");
        }
    }
    uri.push_str("?mode=ro");
    let size = db
        .with_connection(|conn| -> rusqlite::Result<u64> {
            conn.busy_timeout(CONTEXT_BUSY_TIMEOUT)?;
            let page_size: i64 = conn.query_row("PRAGMA page_size", [], |row| row.get(0))?;
            conn.pragma_update(None, "max_page_count", (max / page_size as u64) as i64)?;
            conn.execute("ATTACH DATABASE ?1 AS source", [uri])?;
            let filled = (|| {
                let tx = conn.transaction()?;
                copy(&tx)?;
                tx.commit()
            })();
            let detached = conn.execute_batch("DETACH DATABASE source");
            filled?;
            detached?;
            let pages: i64 = conn.query_row("PRAGMA page_count", [], |row| row.get(0))?;
            Ok((page_size * pages) as u64)
        })
        .map_err(|error| format!("turn-two snapshot (limit {max} bytes): {error}"))?;
    if size > max {
        return Err(format!(
            "turn-two snapshot needs {size} bytes, above the {max}-byte limit"
        ));
    }
    Ok(size)
}
