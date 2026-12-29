//! Who holds a chat id on this computer, and whether Entorhinal's list
//! covers every one of them.
//!
//! A retire deletes everything stored under a chat id, on every harness,
//! but Entorhinal attests one binding at a time: a harness and chat id, or,
//! for a chat moved here and never opened, the ref of its move with no chat
//! id at all. Another agent holding the same id under another harness is
//! then invisible to the list. So before a chat id is deleted, every holder
//! of it found here must be covered by the list, in both reads:
//!
//! - a harness under which `mc.db` or `sessions.db` holds rows of the id
//!   is covered by an opened entry naming that harness and the id, or by an
//!   activated import of the id under that harness that is itself covered;
//! - an activated import of the id in the move journal is covered by an
//!   unopened entry with its ref, or by an opened entry with its ref, the
//!   id and the import's own harness.
//!
//! One holder not covered leaves the whole chat stored. The module still
//! does not decide whose a chat is: it only refuses to delete more than the
//! list attests. Rows in tables with no harness column belong to the id and
//! add no holder: nothing here can tell a second holder apart in them.

use std::collections::BTreeSet;

use rusqlite::Connection;

use super::listing::RetiredChat;
use super::tables::{Scope, DELETED};
use crate::agent_data::journal::Import;
use crate::move_batches::quoted;
use crate::storage_name;

#[path = "holders_inventory.rs"]
mod inventory;
pub(crate) use inventory::chat_ids as context_chat_ids;

/// Every holder of one chat id found on this computer.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Holders {
    /// Harness values of the id's rows in `mc.db` tables that carry
    /// one.
    pub context: BTreeSet<String>,
    /// `(runner, harness)` holders of the id in `sessions.db`.
    pub sessions: Vec<(String, String)>,
    /// Activated imports of the id in the move journal.
    pub imports: Vec<Import>,
}

impl Holders {
    pub(crate) fn harnesses(&self) -> BTreeSet<String> {
        self.context
            .iter()
            .cloned()
            .chain(self.sessions.iter().map(|(_, harness)| harness.clone()))
            .chain(self.imports.iter().map(|one| one.harness.clone()))
            .collect()
    }
}

/// How many rows one page of a scan reads.
const PAGE: i64 = 512;

/// The `mc.db` tables a retire deletes from that carry a harness.
pub(crate) fn harness_tables(conn: &Connection) -> rusqlite::Result<Vec<String>> {
    let mut tables = Vec::new();
    for table in DELETED {
        if !matches!(table.scope, Scope::Harness(_)) {
            continue;
        }
        let present: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info(?1) WHERE name = 'harness')
                AND EXISTS(SELECT 1 FROM pragma_table_info(?1) WHERE name = 'session_id')",
            [table.name],
            |row| row.get(0),
        )?;
        if present {
            tables.push(table.name.to_owned());
        }
    }
    Ok(tables)
}

/// The harness values of chat id `session`'s rows in `table`: through an
/// index on `session_id` when there is one, else by bounded rowid pages, so
/// no single read holds a snapshot of a large table for long. Plain reads:
/// never run inside a write transaction.
///
/// A message table's rows are looked up under the names they are stored
/// under and count for the chat they belong to now, under its current
/// harness: a chat id left behind by a switch holds none of them. Rows of
/// another harness under the same storage id can't be told apart in the
/// full-text index, so that harness counts as a holder of its own.
pub(crate) fn table_harnesses(
    conn: &Connection,
    table: &str,
    session: &str,
) -> rusqlite::Result<BTreeSet<String>> {
    if !storage_name::TABLES.contains(&table) {
        return harnesses_under(conn, table, session);
    }
    let mut found = BTreeSet::new();
    for id in storage_name::ids_of_chat(conn, session)? {
        for harness in harnesses_under(conn, table, id.as_str())? {
            found.insert(storage_name::current_of(conn, &harness, id.as_str())?.0);
        }
    }
    Ok(found)
}

fn harnesses_under(
    conn: &Connection,
    table: &str,
    session: &str,
) -> rusqlite::Result<BTreeSet<String>> {
    let name = quoted(table);
    let indexed: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_index_list(?1) l
            JOIN pragma_index_info(l.name) i WHERE i.seqno = 0 AND i.name = 'session_id' AND l.partial = 0)",
        [table],
        |row| row.get(0),
    )?;
    if indexed {
        return conn
            .prepare(&format!(
                "SELECT DISTINCT harness FROM {name} WHERE session_id = ?1 AND harness IS NOT NULL"
            ))?
            .query_map([session], |row| row.get(0))?
            .collect();
    }
    let mut found = BTreeSet::new();
    let mut cursor = i64::MIN;
    loop {
        let rows: Vec<(i64, Option<String>, Option<String>)> = conn
            .prepare(&format!(
                "SELECT rowid, session_id, harness FROM {name} WHERE rowid > ?1 ORDER BY rowid LIMIT {PAGE}"
            ))?
            .query_map([cursor], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
            .collect::<rusqlite::Result<_>>()?;
        let Some(last) = rows.last() else { break };
        cursor = last.0;
        found.extend(
            rows.into_iter()
                .filter(|(_, owner, _)| owner.as_deref() == Some(session))
                .filter_map(|(_, _, harness)| harness),
        );
    }
    Ok(found)
}

/// Read each table in its own writer job, so a holder check across the
/// whole store doesn't hold up other writers for the entire scan.
pub(crate) async fn context_harnesses<H: super::Host>(
    host: &H,
    session: &str,
) -> Result<BTreeSet<String>, String> {
    let tables =
        super::on_writer(host, |conn| harness_tables(conn).map_err(|e| e.to_string())).await?;
    let mut context = BTreeSet::new();
    for table in tables {
        let session = session.to_owned();
        context.extend(
            super::on_writer(host, move |conn| {
                table_harnesses(conn, &table, &session).map_err(|e| e.to_string())
            })
            .await?,
        );
    }
    Ok(context)
}

/// Whether `import` is covered by `entries`: an unopened entry with its
/// ref, or an opened entry with its ref, the id and its own harness. An
/// opened entry naming the ref under another harness does not cover it:
/// the list then attests another binding than the one installed here.
fn import_covered(session: &str, import: &Import, entries: &[RetiredChat]) -> bool {
    entries.iter().any(|entry| {
        entry.ref_kind == import.ref_kind
            && entry.reference == import.reference
            && (!entry.opened_here
                || (entry.harness.as_deref() == Some(import.harness.as_str())
                    && entry.session.as_deref() == Some(session)))
    })
}

/// The holders of chat id `session` that `entries` (one read's entries for
/// it) do not cover, described for the log; empty when every one is
/// covered. A runner is not attested by Entorhinal, which keeps one binding
/// per harness and chat id, so a `sessions.db` holder is covered by its
/// harness.
pub(crate) fn uncovered(session: &str, holders: &Holders, entries: &[RetiredChat]) -> Vec<String> {
    let mut missing = Vec::new();
    let mut covered: BTreeSet<&str> = entries
        .iter()
        .filter(|entry| entry.opened_here && entry.session.as_deref() == Some(session))
        .filter_map(|entry| entry.harness.as_deref())
        .collect();
    for import in &holders.imports {
        if import_covered(session, import, entries) {
            covered.insert(import.harness.as_str());
        } else {
            missing.push(format!(
                "an activated import of ref {}:{} under {}",
                import.ref_kind, import.reference, import.harness
            ));
        }
    }
    let harnesses: BTreeSet<&str> = holders
        .context
        .iter()
        .map(String::as_str)
        .chain(holders.sessions.iter().map(|(_, harness)| harness.as_str()))
        .collect();
    for harness in harnesses {
        if !covered.contains(harness) {
            missing.push(format!("rows under harness {harness}"));
        }
    }
    missing
}
