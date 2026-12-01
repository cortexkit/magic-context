//! Whether a chat of a retired agent is deleted whole or left stored.
//!
//! A chat is keyed here by its chat id alone, across every runner and
//! harness. It is deleted only when everything stored under that id is the
//! retired agent's; otherwise it is left stored, whole, with a reason. The
//! decision is made with the chat id held (no Setup, notice or move starts
//! for it) and its running work drained, so what is read here cannot change
//! before the decision is written.
//!
//! Ownership has two exact sources: the stamp a chat's Setup records
//! (`session_agent`) and Entorhinal's list of the agent's chats, read when
//! the retire was proven. Runners are ignored: Entorhinal keys a chat by
//! harness and chat id, and holds each such pair for one agent whatever the
//! runner, so a second runner holding the same pair is the same chat after a
//! runner change, not another agent's.

use std::collections::BTreeSet;

use rusqlite::Connection;

use super::tables::{Scope, DELETED};
use crate::move_batches::quoted;

/// Why a chat was left stored. `ck doctor` shows these names to people, so
/// each says what was found.
pub(crate) const STAMP_OTHER_AGENT: &str = "stamp_other_agent";
pub(crate) const ROW_OTHER_AGENT: &str = "row_other_agent";
pub(crate) const HARNESS_NOT_ATTRIBUTED: &str = "harness_not_attributed";
pub(crate) const UNKNOWN_TABLE: &str = "unknown_table";

/// The columns of tables the delete covers that name the agent a row was
/// written for, keyed by the chat id in `session_id`. A test fails when a
/// covered table gains such a column that is not listed here.
pub(crate) const AGENT_COLUMNS: &[(&str, &str)] = &[("memory_observations", "agent_id")];

/// What a retire does with one chat.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Decision {
    Delete,
    LeaveStored(&'static str),
}

/// Every harness under which `context.db` keeps rows of chat id `session`,
/// in the tables the delete covers. Read before the decision's transaction
/// (some tables have no index by chat id); the chat id is held meanwhile.
pub(crate) fn context_harnesses(
    conn: &Connection,
    session: &str,
) -> rusqlite::Result<BTreeSet<String>> {
    let mut found = BTreeSet::new();
    for table in DELETED {
        let Scope::Harness(filter) = table.scope else {
            continue;
        };
        let present: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = ?1)",
            [table.name],
            |row| row.get(0),
        )?;
        if !present {
            continue;
        }
        let filter = if filter.is_empty() {
            String::new()
        } else {
            format!(" AND ({})", filter.replace("NEW.", ""))
        };
        let mut statement = conn.prepare(&format!(
            "SELECT DISTINCT harness FROM {} WHERE session_id = ?1{filter}",
            quoted(table.name)
        ))?;
        for harness in statement.query_map([session], |row| row.get::<_, String>(0))? {
            found.insert(harness?);
        }
    }
    Ok(found)
}

/// The schema inventory: every table of both stores this build creates,
/// with what a retire does to it. A test keeps it equal to a fresh store.
pub(crate) const SCHEMA_INVENTORY: &str =
    include_str!("../../testdata/retire-schema-inventory.txt");

/// The line that starts the inventory's historic section: tables no current
/// migration creates that real stores carry from earlier plugin versions.
#[cfg(test)]
pub(crate) const HISTORIC_HEADER: &str = "# Historic leftovers";

/// The `context.db` tables of the inventory's historic section: a store may
/// hold any of them or none.
#[cfg(test)]
pub(crate) fn historic_tables() -> BTreeSet<&'static str> {
    SCHEMA_INVENTORY
        .split_once(HISTORIC_HEADER)
        .map_or("", |(_, historic)| historic)
        .lines()
        .filter(|line| !line.starts_with('#'))
        .filter_map(|line| line.strip_prefix("context ")?.split(' ').next())
        .collect()
}

/// Every table a store of this product can hold in `store` (`context` or
/// `sessions`), by exact name: what this build creates, with the full-text
/// indexes' own shadow tables, and the historic leftovers of earlier plugin
/// versions ([`historic_tables`]). Tests keep the inventory equal to a
/// fresh store's tables, and to a store upgraded from the last released
/// plugin schema.
pub(crate) fn known_tables(store: &str) -> BTreeSet<&'static str> {
    SCHEMA_INVENTORY
        .lines()
        .filter(|line| !line.starts_with('#'))
        .filter_map(|line| {
            let mut fields = line.split(' ');
            (fields.next() == Some(store))
                .then(|| fields.next())
                .flatten()
        })
        .collect()
}

/// The tables of a store that this build does not know, by exact name,
/// whatever their columns. A table this build does not know may hold a
/// chat's rows, or a reference to them, that the delete would leave behind,
/// so no chat is deleted from a store that has one ([`UNKNOWN_TABLE`]).
/// SQLite's own tables (`sqlite_*`) are not the store's.
pub(crate) fn unknown_tables_in(conn: &Connection, store: &str) -> rusqlite::Result<Vec<String>> {
    let known = known_tables(store);
    let tables: Vec<String> = conn
        .prepare(
            "SELECT name FROM main.sqlite_schema
              WHERE type = 'table' AND name NOT LIKE 'sqlite\\_%' ESCAPE '\\' ORDER BY name",
        )?
        .query_map([], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(tables
        .into_iter()
        .filter(|table| !known.contains(table.as_str()))
        .collect())
}

/// [`unknown_tables_in`] for `context.db`.
pub(crate) fn unknown_tables(conn: &Connection) -> rusqlite::Result<Vec<String>> {
    unknown_tables_in(conn, "context")
}

/// Every agent other than `agent` that a stamp or row of chat id `session`
/// names (empty ids name no agent).
pub(crate) fn other_agents(
    conn: &Connection,
    session: &str,
    agent: &str,
) -> rusqlite::Result<BTreeSet<String>> {
    let mut found: BTreeSet<String> = super::rows::stamps(conn, session)?
        .into_iter()
        .map(|(_, _, stamped)| stamped)
        .collect();
    for (table, column) in AGENT_COLUMNS {
        let mut statement = conn.prepare(&format!(
            "SELECT DISTINCT {column} FROM {} WHERE session_id = ?1 AND {column} IS NOT NULL",
            quoted(table)
        ))?;
        for named in statement.query_map([session], |row| row.get::<_, String>(0))? {
            found.insert(named?);
        }
    }
    found.retain(|named| named != agent && !named.trim().is_empty());
    Ok(found)
}

/// Decide, in the caller's transaction, what happens to chat id `session`
/// of retired agent `agent`. `same` holds the other agents Entorhinal
/// answered merged into `agent`, which count as `agent`:
///
/// 1. every stamp of the chat id names `agent` (else [`STAMP_OTHER_AGENT`]);
/// 2. no observation of it names another agent (else [`ROW_OTHER_AGENT`]).
///    An observation with an empty agent id is a row of this chat that
///    arrived from another computer without the member, not another agent's;
/// 3. every harness under which the module stores anything of it
///    (`held_harnesses`: `sessions.db`, stamps and `context.db`) is one an
///    agent stamp or the agent's listing (`listed_harnesses`) names for this
///    chat id (else [`HARNESS_NOT_ATTRIBUTED`]);
/// 4. no table names chats that the delete does not know (else
///    [`UNKNOWN_TABLE`]).
pub(crate) fn decide(
    conn: &Connection,
    session: &str,
    agent: &str,
    same: &BTreeSet<String>,
    listed_harnesses: &BTreeSet<String>,
    held_harnesses: &BTreeSet<String>,
) -> rusqlite::Result<Decision> {
    if !unknown_tables(conn)?.is_empty() {
        return Ok(Decision::LeaveStored(UNKNOWN_TABLE));
    }
    let stamps = super::rows::stamps(conn, session)?;
    let is_agent = |named: &str| named == agent || same.contains(named);
    if stamps.iter().any(|(_, _, stamped)| !is_agent(stamped)) {
        return Ok(Decision::LeaveStored(STAMP_OTHER_AGENT));
    }
    for (table, column) in AGENT_COLUMNS {
        let mut statement = conn.prepare(&format!(
            "SELECT DISTINCT {column} FROM {} WHERE session_id = ?1 AND {column} IS NOT NULL
                AND trim({column}) <> ''",
            quoted(table)
        ))?;
        let named: Vec<String> = statement
            .query_map([session], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        if named.iter().any(|named| !is_agent(named)) {
            return Ok(Decision::LeaveStored(ROW_OTHER_AGENT));
        }
    }
    let attributed: BTreeSet<&str> = listed_harnesses
        .iter()
        .map(String::as_str)
        .chain(stamps.iter().map(|(_, harness, _)| harness.as_str()))
        .collect();
    let held = held_harnesses
        .iter()
        .map(String::as_str)
        .chain(stamps.iter().map(|(_, harness, _)| harness.as_str()));
    for harness in held {
        if !attributed.contains(harness) {
            return Ok(Decision::LeaveStored(HARNESS_NOT_ATTRIBUTED));
        }
    }
    Ok(Decision::Delete)
}
