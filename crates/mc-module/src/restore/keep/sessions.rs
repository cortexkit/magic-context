use std::collections::BTreeSet;

use rusqlite::{params, Connection};
use serde_json::Value;

use crate::agent_data::snapshot::{columns_of, quoted};
use crate::store::{saved_state, session_tables};

use super::plan::{chat_row, Chat};
use super::{
    records::{self, Unusable},
    Result,
};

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

pub(super) fn chat(conn: &Connection, tables: &[String], chat: &Chat, now: i64) -> Result<()> {
    let args = [&chat.harness, &chat.session];
    let refs = state_refs(conn, chat)?;
    let (missing, clash): (String, bool) = conn.query_row(
        "WITH refs AS (
           SELECT runner, id FROM previous.state_text_refs WHERE harness = ?1 AND session = ?2
           UNION SELECT value ->> 0, value ->> 1 FROM json_each(?3)
         )
         SELECT json_group_array(DISTINCT r.runner) FILTER (WHERE t.id IS NULL),
                COALESCE(max(d.id IS NOT NULL AND t.id IS NOT NULL AND d.text IS NOT t.text), 0)
           FROM refs r LEFT JOIN previous.state_texts t USING (id)
                       LEFT JOIN main.state_texts d USING (id)",
        params![chat.harness, chat.session, refs],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    if clash {
        return Err(Unusable("a saved view's text conflicts with the backup").into());
    }
    // Like a normal load of a view with missing text, leave the chat to
    // rebuild its state instead of installing an unusable view.
    conn.execute(
        "WITH refs AS (
           SELECT runner, id FROM previous.state_text_refs WHERE harness = ?1 AND session = ?2
           UNION SELECT value ->> 0, value ->> 1 FROM json_each(?4)
         )
         INSERT INTO main.state_texts (id, text) SELECT id, text FROM previous.state_texts
         WHERE id IN (SELECT id FROM refs WHERE runner NOT IN (SELECT value FROM json_each(?3)))
         ON CONFLICT(id) DO NOTHING",
        params![chat.harness, chat.session, missing, refs],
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
    conn.execute(
        "INSERT INTO main.state_text_refs (runner, harness, session, id)
         SELECT value ->> 0, ?1, ?2, value ->> 1 FROM json_each(?4)
         WHERE (value ->> 0) NOT IN (SELECT value FROM json_each(?3))
         ON CONFLICT DO NOTHING",
        params![chat.harness, chat.session, missing, refs],
    )?;
    super::super::wrapups::stop_in(conn, now, Some((&chat.harness, &chat.session)))?;
    Ok(())
}

fn state_refs(conn: &Connection, chat: &Chat) -> Result<String> {
    let mut query = conn.prepare_cached(
        "SELECT runner, state FROM previous.sessions WHERE harness = ?1 AND session = ?2",
    )?;
    let rows = query.query_map([&chat.harness, &chat.session], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    let mut refs = BTreeSet::new();
    for row in rows {
        let (runner, state) = row?;
        let state: Value = serde_json::from_str(&state)?;
        let mut reference = |value: &Value| {
            if let Some(id) = value["mode3_text"].as_str() {
                refs.insert((runner.clone(), id.to_owned()));
            }
        };
        // Only the saved-state reader's text locations are addresses. An
        // inserted tool result can contain arbitrary look-alike JSON keys.
        reference(&state["baseline"]["m0"]);
        for pending in state["unconfirmed"].as_array().into_iter().flatten() {
            reference(&pending["before"]["baseline"]["m0"]);
            for view in [&pending["view"], &pending["before"]["latest"]] {
                for edit in view["edits"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|e| e["op"] == "insert")
                {
                    for text in edit["message"]["texts"].as_array().into_iter().flatten() {
                        reference(text);
                    }
                }
            }
        }
    }
    Ok(serde_json::to_string(&refs)?)
}
