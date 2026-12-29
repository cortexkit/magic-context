use std::collections::BTreeSet;

use rusqlite::{params, Connection};

use crate::agent_data::snapshot::{columns_of, quoted};
use crate::store::{saved_state, session_tables};

use super::plan::{chat_row, Chat};
use super::{
    records::{self, Inventory, Unusable},
    Result,
};

pub(super) fn tables(conn: &Connection) -> rusqlite::Result<Vec<String>> {
    session_tables(conn)
}

pub(super) fn collect(
    conn: &Connection,
    into: &mut BTreeSet<Chat>,
    inventory: Inventory,
) -> rusqlite::Result<()> {
    for table in tables(conn)? {
        let mut query = conn.prepare(&format!(
            "SELECT DISTINCT harness, session FROM {}",
            quoted(&table)
        ))?;
        for chat in query
            .query_map([], chat_row)?
            .filter_map(|row| inventory.row(row))
        {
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

pub(super) fn chat(conn: &Connection, tables: &[String], chat: &Chat, now: i64) -> Result<()> {
    let args = [&chat.harness, &chat.session];
    // Saving a state also writes the references to its long texts. A text's id
    // is made from its content, so the backup must not hold another text
    // under the same id.
    let (missing, clash): (String, bool) = conn.query_row(
        "SELECT json_group_array(DISTINCT r.runner) FILTER (WHERE t.id IS NULL),
                COALESCE(max(d.id IS NOT NULL AND t.id IS NOT NULL AND d.text IS NOT t.text), 0)
           FROM previous.state_text_refs r LEFT JOIN previous.state_texts t USING (id)
                                           LEFT JOIN main.state_texts d USING (id)
          WHERE r.harness = ?1 AND r.session = ?2",
        args,
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    if clash {
        return Err(Unusable("a saved view's text conflicts with the backup").into());
    }
    // Like a normal load of a view with missing text, leave the chat to
    // rebuild its state instead of installing an unusable view.
    conn.execute(
        "INSERT INTO main.state_texts (id, text) SELECT id, text FROM previous.state_texts
         WHERE id IN (SELECT id FROM previous.state_text_refs WHERE harness = ?1 AND session = ?2
                         AND runner NOT IN (SELECT value FROM json_each(?3)))
         ON CONFLICT(id) DO NOTHING",
        params![chat.harness, chat.session, missing],
    )?;
    for table in tables {
        if table == "unreadable_states" {
            conn.execute_batch(saved_state::SCHEMA)?;
        }
        records::validate_scope(
            conn,
            "previous",
            table,
            "harness = ?1 AND session = ?2",
            args,
        )?;
        let columns = columns_of(conn, table)?;
        let states_only = matches!(table.as_str(), "sessions" | "state_text_refs");
        let table = quoted(table);
        // The carry-over list excludes all chats from either backup store.
        // A retry can only replace rows it copied itself, including rows
        // from tables without a unique constraint.
        conn.execute(
            &format!("DELETE FROM main.{table} WHERE harness = ?1 AND session = ?2"),
            args,
        )?;
        let filter = if states_only {
            "AND runner NOT IN (SELECT value FROM json_each(?3))"
        } else {
            ""
        };
        let mut args = args.to_vec();
        if states_only {
            args.push(&missing);
        }
        conn.execute(
            &format!(
                "INSERT INTO main.{table} ({columns}) SELECT {columns} FROM previous.{table}
                 WHERE harness = ?1 AND session = ?2 {filter}"
            ),
            rusqlite::params_from_iter(args),
        )?;
    }
    super::super::wrapups::stop_in(conn, now, Some((&chat.harness, &chat.session)))?;
    Ok(())
}
