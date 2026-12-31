use std::collections::BTreeSet;

use rusqlite::{params, Connection, OptionalExtension, Transaction};

use crate::agent_data::{install, snapshot};
use crate::moved_numbers;

use super::memories::Numbers;
use super::plan::{self, Chat, Plan};
use super::records::{self, NumbersReceipt};
use super::{sharing, Progress, Result};

pub(super) const IMPORT_RECORDS: &str = "mc_import_records";
pub(super) const IMPORT_REPLIES: &str = "mc_import_replies";

/// The backup may not know that a project holds only this person's own chats.
/// Mark it before its rows arrive, or they would be sent to other computers.
/// The registry that owns the project confirms or lifts the mark later.
pub(super) fn personal_projects(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT OR IGNORE INTO main.context_store_meta (key, value)
         SELECT key, 'unchecked' FROM import_source.context_store_meta WHERE key GLOB ?1",
        [format!("{}*", crate::personal::projects::PREFIX)],
    )?;
    Ok(())
}

pub(super) fn project_notes(
    conn: &mut Connection,
    undo: Option<&Connection>,
    key: &str,
    plan: &Plan,
    progress: &Progress<'_>,
) -> Result<NumbersReceipt> {
    let key = format!("{key}:notes");
    if let Some(notes) = plan::read(conn, &key)? {
        return Ok(notes);
    }
    let mut tx = conn.transaction()?;
    let copy = sharing::ProjectCopy {
        undo,
        now: plan.now,
        progress,
    };
    let mut notes = project_rows(&mut tx, "notes", &plan.notes,
        "d.type = 'smart' AND s.type = 'smart' AND d.project_path IS s.project_path AND d.created_at = s.created_at
         AND ((d.id = s.id AND d.id <= ?2) OR d.content = s.content)", &copy)?;
    if !plan.primers.is_empty() {
        notes.skipped += project_rows(&mut tx, "primers", &plan.primers,
            "d.global_id = s.global_id OR (d.project_path IS s.project_path AND d.question IS s.question AND d.answer IS s.answer AND d.created_at = s.created_at)", &copy)?.skipped;
    }
    plan::write(&tx, &key, &notes)?;
    tx.commit()?;
    Ok(notes)
}

pub(super) fn project_rows(
    conn: &mut Transaction<'_>,
    table: &str,
    ids: &[i64],
    equal: &str,
    copy: &sharing::ProjectCopy<'_>,
) -> Result<NumbersReceipt> {
    let sharing::ProjectCopy {
        undo,
        now,
        progress,
    } = *copy;
    let mut numbers = NumbersReceipt::default();
    if ids.is_empty() {
        return Ok(numbers);
    }
    use crate::context_migrations::replica_schema::{OBSERVATIONS, PRIMERS};
    let replicable = match table {
        "memory_observations" => Some(&OBSERVATIONS),
        "primers" => Some(&PRIMERS),
        _ => None,
    };
    let mut fresh_rows = Vec::new();
    if replicable.is_some() {
        conn.execute("INSERT INTO replica_applying (applying) VALUES (1)", [])?;
    }
    // A note just copied can get the id of the next source note. Only
    // notes that were already in the backup can match by id and date.
    let backup_note_max: Option<i64> = if table == "notes" {
        conn.query_row("SELECT max(id) FROM main.notes", [], |row| row.get(0))?
    } else {
        None
    };
    let columns = conn
        .prepare_cached("SELECT name FROM pragma_table_info(?1) WHERE name <> 'id' ORDER BY cid")?
        .query_map([table], |row| row.get::<_, String>(0))?
        .map(|column| column.map(|column| snapshot::quoted(&column)))
        .collect::<rusqlite::Result<Vec<_>>>()?
        .join(", ");
    let order = if table == "notes" {
        "(d.id = s.id AND d.id <= ?2) DESC, d.id"
    } else {
        "d.id"
    };
    let existing = format!(
        "SELECT d.id FROM main.{table} d JOIN import_source.{table} s ON ({equal})
         WHERE s.id = ?1 ORDER BY {order} LIMIT 1",
    );
    let insert = format!(
        "INSERT INTO main.{table} ({columns}) SELECT {columns} FROM import_source.{table}
         WHERE id = ?1 RETURNING id",
    );
    for (index, &old) in ids.iter().enumerate() {
        let tx = conn.savepoint()?;
        let copied = (|| -> Result<Option<(i64, bool)>> {
            let mut matching = tx.prepare_cached(&existing)?;
            let matched = if table == "notes" {
                matching.query_row(params![old, backup_note_max], |row| row.get(0))
            } else {
                matching.query_row([old], |row| row.get(0))
            };
            let (id, fresh) = match matched.optional()? {
                Some(id) => (id, false),
                None if matches!(table, "memory_observations" | "primers")
                    && sharing::deleted(&tx, table, old)? =>
                {
                    return Ok(None)
                }
                None => {
                    records::validate_row(&tx, table, old)?;
                    let id = tx
                        .prepare_cached(&insert)?
                        .query_row([old], |row| row.get(0))?;
                    if table == "primers" {
                        sharing::primer(&tx, old, id, now)?;
                    } else if table == "memory_observations" {
                        sharing::observation(&tx, old, id, now)?;
                    }
                    (id, true)
                }
            };
            if table != "memory_observations" {
                origins(&tx, table, old, id)?;
            }
            Ok(Some((id, fresh)))
        })();
        match copied {
            Ok(id) => {
                tx.commit()?;
                if let Some((id, fresh)) = id {
                    numbers.map.insert(old, id);
                    if fresh && replicable.is_some() {
                        fresh_rows.push(id);
                    }
                }
            }
            Err(error) if records::bad_record(error.as_ref()) => {
                tx.finish()?;
                records::skipped(table, old, &error);
                numbers.skipped += 1;
            }
            Err(error) => return Err(error),
        }
        progress.worked(
            index as u64 + 1,
            Some(ids.len() as u64),
            if table == "memory_observations" {
                cortexkit_restore::What::MEMORIES
            } else {
                cortexkit_restore::What::NOTES
            },
        );
    }
    if let Some(table) = replicable {
        conn.execute("DELETE FROM replica_applying", [])?;
        sharing::finish_rows(conn, undo, table, fresh_rows.into_iter(), now)?;
    }
    Ok(numbers)
}

pub(super) fn origins(conn: &Connection, table: &str, old: i64, here: i64) -> rusqlite::Result<()> {
    conn.prepare_cached(
        "INSERT INTO main.mc_import_origins (namespace, source_table, source_key, destination_key, import_id)
         SELECT namespace, source_table, source_key, CAST(?3 AS TEXT), import_id
         FROM import_source.mc_import_origins WHERE destination_key = CAST(?2 AS TEXT)
           AND (source_table = ?1 OR (?1 = 'memories' AND source_table = 'user_memories'))
         ON CONFLICT(namespace, source_table, source_key) DO NOTHING",
    )?.execute(params![table, old, here])?;
    Ok(())
}

pub(super) fn chat(
    conn: &Connection,
    source: &Connection,
    chat: &Chat,
    numbers: &Numbers,
    notes: &Numbers,
    projects: &BTreeSet<String>,
    backup_publications: &[String],
) -> Result<()> {
    // A harness switch may rename the chat without renaming its publications.
    // Those publications and their fact rows already belong to the backup.
    let backup_publications = serde_json::to_string(backup_publications)?;
    let rows =
        snapshot::read_for_restore(source, &chat.harness, &chat.session, &backup_publications)?;
    install::restore_rows(conn, &rows, &chat.harness, &chat.session)?;
    let args = [&chat.harness, &chat.session];
    for (table, session) in [
        ("session_agent", "session"),
        ("chat_storage_names", "session_id"),
    ] {
        let scope = format!("harness = ?1 AND {session} = ?2");
        records::validate_scope(conn, "import_source", table, &scope, args)?;
        let columns = snapshot::columns_of(conn, table)?;
        conn.prepare_cached(&format!(
            "INSERT INTO main.{table} ({columns}) SELECT {columns} FROM import_source.{table}
              WHERE {scope}"
        ))?
        .execute(args)?;
    }
    // A completed import remains complete, but an interrupted import has
    // runner-side work this store cannot safely resume from a restore.
    let columns = snapshot::columns_of(conn, IMPORT_RECORDS)?;
    conn.prepare_cached(&format!(
        "INSERT INTO main.mc_import_records ({columns})
         SELECT {columns} FROM import_source.mc_import_records
            WHERE destination_harness = ?1 AND destination_session = ?2 AND state = 'done'",
    ))?
    .execute(args)?;
    let columns = snapshot::columns_of(conn, IMPORT_REPLIES)?;
    conn.prepare_cached(&format!(
        "INSERT INTO main.mc_import_replies ({columns})
         SELECT {columns} FROM import_source.mc_import_replies p
         WHERE op = 'import.run' AND EXISTS (SELECT 1 FROM main.mc_import_records r
            WHERE p.import_id = r.import_id AND p.key_scope = r.source_harness
              AND p.key_session = r.source_session AND r.state = 'done'
               AND r.destination_harness = ?1 AND r.destination_session = ?2)",
    ))?
    .execute(args)?;
    moved_numbers::restore(
        conn,
        source,
        &chat.harness,
        &chat.session,
        numbers,
        notes,
        projects,
    )?;
    Ok(())
}
