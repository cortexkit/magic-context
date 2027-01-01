//! Copy only the durable, shared part of a transcript. Batches release the
//! writer between commits; the marker bridges the two SQLite stores.

use super::*;
use rusqlite::{params, Connection};
use std::collections::BTreeMap;

const BATCH: i64 = 32;
const TABLES: &[&str] = &[
    "compartments",
    "compartment_chunk_embeddings",
    "history_stretches",
    "notes",
];

fn marker(key: &SessionRef) -> String {
    format!("{}{}", crate::metadata_keys::fork_copy::PREFIX, key.session)
}

fn owner(key: &SessionRef) -> String {
    serde_json::json!([key.runner, key.harness]).to_string()
}

pub(super) fn clean(db: &ContextDb, key: &SessionRef, state_saved: bool) -> Result<bool, String> {
    let marker = marker(key);
    let staged = db
        .with_connection(|conn| {
            conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM schema_migrations_meta WHERE key = ?1 AND value = ?2)",
                params![marker, owner(key)],
                |r| r.get::<_, bool>(0),
            )
        })
        .map_err(|e| e.to_string())?;
    if !staged {
        return Ok(false);
    }
    if !state_saved {
        for table in TABLES.iter().rev() {
            let session_note = if *table == "notes" {
                " AND type='session'"
            } else {
                ""
            };
            let sql = format!(
                "DELETE FROM {table} WHERE rowid IN (
                SELECT rowid FROM {table} WHERE session_id=?1 AND harness=?2{session_note} LIMIT ?3)"
            );
            while db
                .with_connection(|conn| {
                    conn.execute(&sql, params![key.session, key.harness, BATCH])
                })
                .map_err(|e| e.to_string())?
                != 0
            {}
        }
    }
    db.with_connection(|conn| {
        conn.execute(
            "DELETE FROM schema_migrations_meta WHERE key = ?1",
            [&marker],
        )
    })
    .map_err(|e| e.to_string())?;
    Ok(true)
}

pub(super) fn owns_rows(conn: &Connection, key: &SessionRef) -> Result<bool, String> {
    for (table, column, harness) in crate::move_in::runner::tables(conn)? {
        let table = table.replace('"', "\"\"");
        let scope = if harness { " AND harness=?2" } else { "" };
        let sql = format!("SELECT EXISTS(SELECT 1 FROM \"{table}\" WHERE {column}=?1{scope})");
        let args = [&key.session, &key.harness];
        if conn
            .query_row(
                &sql,
                rusqlite::params_from_iter(&args[..if harness { 2 } else { 1 }]),
                |r| r.get::<_, bool>(0),
            )
            .map_err(|e| e.to_string())?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// A read snapshot of the shared rows, excluding every table whose entries
/// are tied to a publication or in-progress run. Reading and mapping happen
/// before any destination write lock is taken.
pub(super) struct Rows(Vec<Table>);

struct Table {
    name: &'static str,
    columns: Vec<String>,
    values: Vec<Vec<rusqlite::types::Value>>,
}

impl Rows {
    pub(super) fn write(self, db: &ContextDb, key: &SessionRef) -> Result<Duration, String> {
        use rusqlite::types::Value;
        db.with_connection(|conn| {
            conn.execute(
                "INSERT INTO schema_migrations_meta (key, value) VALUES (?1, ?2)",
                params![marker(key), owner(key)],
            )
        })
        .map_err(|e| e.to_string())?;
        let mut ids = BTreeMap::new();
        let mut longest = Duration::ZERO;
        for table in self.0 {
            let source_id = table.columns.iter().position(|name| name == "id");
            let parent = table
                .columns
                .iter()
                .position(|name| name == "compartment_id");
            let columns = table
                .columns
                .iter()
                .filter(|name| name.as_str() != "id")
                .map(|name| format!("\"{name}\""))
                .collect::<Vec<_>>();
            let slots = vec!["?"; columns.len()].join(", ");
            let sql = format!(
                "INSERT INTO {} ({}) VALUES ({slots})",
                table.name,
                columns.join(", ")
            );
            for batch in table.values.chunks(BATCH as usize) {
                let held = db
                    .with_connection(|conn| {
                        let start = std::time::Instant::now();
                        let tx = conn.transaction()?;
                        {
                            let mut insert = tx.prepare_cached(&sql)?;
                            for row in batch {
                                let mapped_parent = parent
                                    .and_then(|i| match &row[i] {
                                        Value::Integer(id) => {
                                            ids.get(id).copied().map(Value::Integer)
                                        }
                                        _ => None,
                                    })
                                    .unwrap_or(Value::Null);
                                let args = row
                                    .iter()
                                    .enumerate()
                                    .filter(|(i, _)| Some(*i) != source_id)
                                    .map(|(i, value)| {
                                        if Some(i) == parent {
                                            &mapped_parent
                                        } else {
                                            value
                                        }
                                    });
                                insert.execute(rusqlite::params_from_iter(args))?;
                                if let Some(id) = source_id.and_then(|i| match row[i] {
                                    Value::Integer(id) => Some(id),
                                    _ => None,
                                }) {
                                    ids.insert(id, tx.last_insert_rowid());
                                }
                            }
                        }
                        tx.commit()?;
                        Ok::<_, rusqlite::Error>(start.elapsed())
                    })
                    .map_err(|e| e.to_string())?;
                longest = longest.max(held);
            }
        }
        Ok(longest)
    }

    pub(super) fn summary_sequences(&self) -> std::collections::BTreeSet<i64> {
        self.0
            .iter()
            .find(|table| table.name == "compartments")
            .and_then(|table| {
                let column = table.columns.iter().position(|name| name == "sequence")?;
                Some(
                    table
                        .values
                        .iter()
                        .filter_map(|row| match row[column] {
                            rusqlite::types::Value::Integer(seq) => Some(seq),
                            _ => None,
                        })
                        .collect(),
                )
            })
            .unwrap_or_default()
    }

    pub(super) fn summarized_through(&self) -> Option<u64> {
        use rusqlite::types::Value;
        let summaries = self.0.iter().find(|table| table.name == "compartments")?;
        let column = summaries
            .columns
            .iter()
            .position(|name| name == "end_message")?;
        summaries
            .values
            .iter()
            .filter_map(|row| match row[column] {
                Value::Integer(end) => u64::try_from(end).ok(),
                _ => None,
            })
            .max()
    }

    pub(super) fn read(
        conn: &mut Connection,
        origin: &SessionRef,
        destination: &SessionRef,
        through: u64,
        mids: &BTreeMap<u64, (String, String)>,
        same_project: bool,
    ) -> Result<Self, String> {
        use rusqlite::types::Value;
        let tx = conn.transaction().map_err(|e| e.to_string())?;
        let mut tables = Vec::new();
        for &name in TABLES {
            // Embeddings are searched under the project that indexed them.
            // The destination can index its copied summaries in its own project.
            if name == "compartment_chunk_embeddings" && !same_project {
                continue;
            }
            let mut columns = tx
                .prepare("SELECT name FROM pragma_table_info(?1) ORDER BY cid")
                .and_then(|mut s| {
                    s.query_map([name], |r| r.get::<_, String>(0))?
                        .collect::<rusqlite::Result<Vec<_>>>()
                })
                .map_err(|e| e.to_string())?;
            if name == "compartments" {
                // The copy's words are filed under the fork, not its parent.
                columns.retain(|col| col != "words_key");
            } else {
                columns.retain(|col| col != "id");
            }
            let cols = columns
                .iter()
                .map(|name| format!("row.\"{name}\""))
                .collect::<Vec<_>>()
                .join(", ");
            let eligible = match name {
                "compartments" => "row.end_message <= ?3",
                "compartment_chunk_embeddings" => "row.compartment_id IN (SELECT id FROM compartments WHERE session_id=?1 AND harness=?2 AND end_message <= ?3)",
                "history_stretches" => "row.last_message <= ?3 AND row.written_at IS NOT NULL AND NOT EXISTS (
                    SELECT 1 FROM compartments c WHERE c.session_id=?1 AND c.harness=?2
                    AND c.sequence BETWEEN row.first_sequence AND row.last_sequence AND c.end_message > ?3)",
                "notes" => "row.type='session' AND row.anchor_ordinal <= ?3",
                _ => unreachable!(),
            };
            let sql = format!("SELECT {cols} FROM {name} row WHERE row.session_id=?1 AND row.harness=?2 AND {eligible} ORDER BY row.rowid");
            let mut values = tx
                .prepare(&sql)
                .and_then(|mut s| {
                    s.query_map(
                        params![
                            origin.session,
                            origin.harness,
                            i64::try_from(through).unwrap_or(i64::MAX)
                        ],
                        |row| {
                            (0..columns.len())
                                .map(|i| row.get::<_, Value>(i))
                                .collect::<rusqlite::Result<Vec<_>>>()
                        },
                    )?
                    .collect::<rusqlite::Result<Vec<_>>>()
                })
                .map_err(|e| e.to_string())?;
            for value in &mut values {
                for (i, col) in columns.iter().enumerate() {
                    match col.as_str() {
                        "session_id" => value[i] = Value::Text(destination.session.clone()),
                        "harness" => value[i] = Value::Text(destination.harness.clone()),
                        "next_attempt_at" => value[i] = Value::Null,
                        // These notes are the chat's own, so they follow it.
                        // Under the old project's name, that project's
                        // clean-up would take them away again.
                        "project_path" if name == "notes" && !same_project => {
                            value[i] = Value::Null;
                        }
                        "attempts" => value[i] = Value::Integer(0),
                        "start_message_id" | "end_message_id" if name == "compartments" => {
                            let ord = if col == "start_message_id" {
                                "start_message"
                            } else {
                                "end_message"
                            };
                            let coordinate = &value[columns
                                .iter()
                                .position(|name| name == ord)
                                .expect("summary endpoint column")];
                            let Value::Integer(ordinal) = coordinate else {
                                return Err("non-integer summary endpoint".into());
                            };
                            // Positions place a summary. Its stored ids can be empty (an
                            // imported chat) or older than a move to another harness.
                            let Some((_, dest)) = mids.get(&(*ordinal as u64)) else {
                                return Err("shared summary endpoint not in transcript".into());
                            };
                            value[i] = Value::Text(dest.clone());
                        }
                        _ => {}
                    }
                }
            }
            tables.push(Table {
                name,
                columns,
                values,
            });
        }
        Ok(Self(tables))
    }
}

#[cfg(test)]
#[path = "fork_rows_tests.rs"]
mod tests;
