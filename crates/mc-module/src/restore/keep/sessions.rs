use std::collections::BTreeSet;

use rusqlite::Connection;

use crate::agent_data::snapshot::{columns_of, quoted};
use crate::store::{saved_state, session_tables};

use super::plan::{chat_row, Chat};
use super::Result;

pub(super) fn tables(conn: &Connection) -> rusqlite::Result<Vec<String>> {
    session_tables(conn)
}

pub(super) fn collect(conn: &Connection, into: &mut BTreeSet<Chat>) -> rusqlite::Result<()> {
    for table in tables(conn)? {
        let mut query = conn.prepare(&format!(
            "SELECT DISTINCT harness, session FROM {}",
            quoted(&table)
        ))?;
        for chat in query.query_map([], chat_row)? {
            into.insert(chat?);
        }
    }
    Ok(())
}

pub(super) fn projects(conn: &Connection, chat: &Chat) -> rusqlite::Result<BTreeSet<String>> {
    conn.prepare_cached(
        "SELECT json_extract(context, '$.project_id') FROM memory_contexts
                         WHERE harness = ?1 AND session = ?2 AND json_valid(context)",
    )?
    .query_map([&chat.harness, &chat.session], |row| {
        row.get::<_, Option<String>>(0)
    })?
    .filter_map(|row| row.transpose())
    .collect()
}

pub(super) fn chat(conn: &mut Connection, tables: &[String], chat: &Chat, now: i64) -> Result<()> {
    let tx = conn.transaction()?;
    let args = [&chat.harness, &chat.session];
    // Text ids are content addresses. Keep a single copy, but do not use a
    // different text at the same address for the chat's applied view.
    let damaged: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM previous.state_text_refs r
             LEFT JOIN previous.state_texts t USING (id)
             LEFT JOIN main.state_texts d USING (id)
             WHERE r.harness = ?1 AND r.session = ?2
                AND (t.id IS NULL OR (d.id IS NOT NULL AND d.text IS NOT t.text)))",
        args,
        |r| r.get(0),
    )?;
    if damaged {
        return Err("a saved view refers to a missing or different state text".into());
    }
    tx.execute(
        "INSERT INTO main.state_texts (id, text) SELECT id, text FROM previous.state_texts
         WHERE id IN (SELECT id FROM previous.state_text_refs WHERE harness = ?1 AND session = ?2)
         ON CONFLICT(id) DO NOTHING",
        args,
    )?;
    for table in tables {
        if table == "unreadable_states" {
            tx.execute_batch(saved_state::SCHEMA)?;
        }
        let columns = columns_of(&tx, table)?;
        let table = quoted(table);
        // The carry-over list excludes all chats from either backup store.
        // A retry can only replace rows it copied itself, including rows
        // from tables without a unique constraint.
        tx.execute(
            &format!("DELETE FROM main.{table} WHERE harness = ?1 AND session = ?2"),
            args,
        )?;
        tx.execute(
            &format!(
                "INSERT INTO main.{table} ({columns}) SELECT {columns} FROM previous.{table}
                 WHERE harness = ?1 AND session = ?2"
            ),
            args,
        )?;
    }
    super::super::wrapups::stop_in(&tx, now, Some((&chat.harness, &chat.session)))?;
    tx.commit()?;
    Ok(())
}
