//! Whether the stores are ones this build fully knows. A chat is deleted
//! only from stores whose every table and trigger this build knows, with
//! every column it expects, and no other column except in tables whose rows
//! of a chat go whole: anything else may hold a chat's rows, or a reference
//! to them, that the delete would leave behind, or stop the delete half way.

use std::collections::{BTreeMap, BTreeSet};

use rusqlite::Connection;

/// Why a chat was left stored: a store holds a table this build does not
/// fully know. `ck doctor` shows the name to people.
pub(crate) const STORE_NOT_KNOWN: &str = "store_not_known";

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

/// The trigger inventory: every trigger of a fresh store of this build,
/// both stores, with the table it is on. A test keeps it equal to a fresh
/// store, as it does the table inventory.
pub(crate) const TRIGGER_INVENTORY: &str =
    include_str!("../../testdata/retire-trigger-inventory.txt");

/// How an unknown trigger is named among [`unknown_tables_in`]'s entries.
const TRIGGER_ENTRY: &str = "trigger ";

/// A trigger entry of [`unknown_tables_in`]: `(trigger, table)`, or `None`
/// for a table.
pub(crate) fn trigger_entry(entry: &str) -> Option<(&str, &str)> {
    entry.strip_prefix(TRIGGER_ENTRY)?.rsplit_once(" on ")
}

/// The triggers `store` (`context` or `sessions`) may hold, with their
/// tables: the trigger inventory's, and for `context.db` the retire's own
/// fence triggers, which stand from a delete until the next start.
pub(crate) fn known_triggers(store: &str) -> BTreeSet<(String, String)> {
    let mut known: BTreeSet<(String, String)> = TRIGGER_INVENTORY
        .lines()
        .filter(|line| !line.starts_with('#'))
        .filter_map(|line| {
            let mut fields = line.split(' ');
            (fields.next() == Some(store)).then_some(())?;
            Some((fields.next()?.to_owned(), fields.next()?.to_owned()))
        })
        .collect();
    if store == "context" {
        known.extend(crate::context_migrations::retire_114::triggers_with_tables());
    }
    known
}

/// The triggers of a store this build does not know, by name and table,
/// sorted. Such a trigger fires inside the delete and may copy a chat's
/// text into a row that stays, or stop the delete half way. A view is not
/// checked: it holds no rows and the delete writes none.
pub(crate) fn unknown_triggers_in(
    conn: &Connection,
    store: &str,
) -> rusqlite::Result<Vec<(String, String)>> {
    let known = known_triggers(store);
    let found: Vec<(String, String)> = conn
        .prepare(
            "SELECT name, tbl_name FROM main.sqlite_schema WHERE type = 'trigger' ORDER BY name, tbl_name",
        )?
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(found
        .into_iter()
        .filter(|trigger| !known.contains(trigger))
        .collect())
}

/// Every table a store of this product can hold in `store` (`context` or
/// `sessions`), by exact name, with the exact set of its columns: what this
/// build creates, with the full-text indexes' own shadow tables, and the
/// historic leftovers of earlier plugin versions ([`historic_tables`]).
/// Tests keep the inventory equal to a fresh store's tables, and to a store
/// upgraded from the last released plugin schema.
pub(crate) fn known_tables(store: &str) -> BTreeMap<&'static str, BTreeSet<&'static str>> {
    SCHEMA_INVENTORY
        .lines()
        .filter(|line| !line.starts_with('#'))
        .filter_map(|line| {
            let mut fields = line.split(' ');
            if fields.next() != Some(store) {
                return None;
            }
            let table = fields.next()?;
            let _disposition = fields.next()?;
            let columns = fields
                .next()
                .unwrap_or_default()
                .split(',')
                .filter(|column| !column.is_empty())
                .collect();
            Some((table, columns))
        })
        .collect()
}

/// The tables of `store` whose rows of a chat a retire removes whole: the
/// inventory's `deleted` disposition, where the code declares that every
/// row of the chat goes ([`super::tables::all_rows_go`]).
pub(crate) fn removed_whole(store: &str) -> BTreeSet<&'static str> {
    SCHEMA_INVENTORY
        .lines()
        .filter(|line| !line.starts_with('#'))
        .filter_map(|line| {
            let mut fields = line.split(' ');
            (fields.next() == Some(store)).then_some(())?;
            let table = fields.next()?;
            (fields.next() == Some("deleted")).then_some(table)
        })
        .filter(|table| super::tables::all_rows_go(store, table))
        .collect()
}

/// Columns of a table this build does not expect, already logged by this
/// process, as `store.table`: each table's are logged once.
static EXTRA_COLUMNS_LOGGED: std::sync::Mutex<BTreeSet<String>> =
    std::sync::Mutex::new(BTreeSet::new());

/// The parts of a store that this build does not fully know: a table it
/// does not know by exact name, whatever its columns; a table it knows that
/// lacks a column it expects, or has a column named like SQLite's row id;
/// a table it knows with a column it does not expect, unless the table is
/// one whose rows of a chat a retire removes whole ([`removed_whole`]); and
/// a trigger it does not know by name and table ([`unknown_triggers_in`]),
/// named `trigger <name> on <table>` ([`trigger_entry`]). Such a part may
/// hold a chat's rows, or a reference to them, or a copy of its text, that
/// the delete would leave behind, or make the delete stop half way, so no
/// chat is deleted from a store that has one ([`STORE_NOT_KNOWN`]).
/// SQLite's own tables (`sqlite_*`) are not the store's.
///
/// Extra columns are accepted where the chat's rows go whole, because the
/// text such a column holds goes with its row. Earlier plugin versions
/// added columns outside the numbered migrations that later versions no
/// longer create, so old stores carry some (`session_meta` has several).
/// In a table whose rows stay (kept, cleared, the retire's own, unrelated)
/// an unknown column could keep a chat's text in a row that stays, so
/// there the columns must match exactly. Accepted extra columns are logged
/// once per process, by name only, so a store of an unexpected shape can be
/// told apart.
pub(crate) fn unknown_tables_in(conn: &Connection, store: &str) -> rusqlite::Result<Vec<String>> {
    let known = known_tables(store);
    let whole = removed_whole(store);
    let tables: Vec<String> = conn
        .prepare(
            "SELECT name FROM main.sqlite_schema
              WHERE type = 'table' AND name NOT LIKE 'sqlite\\_%' ESCAPE '\\' ORDER BY name",
        )?
        .query_map([], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let mut columns = conn.prepare("SELECT name FROM pragma_table_xinfo(?1)")?;
    let mut unknown = Vec::new();
    for table in tables {
        let Some(expected) = known.get(table.as_str()) else {
            unknown.push(table);
            continue;
        };
        let found: BTreeSet<String> = columns
            .query_map([&table], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        let missing = expected.iter().any(|column| !found.contains(*column));
        let extra: Vec<&str> = found
            .iter()
            .map(String::as_str)
            .filter(|column| !expected.contains(column))
            .collect();
        // A column named like SQLite's row id hides the row id from every
        // statement that names it, so the delete would find other rows than
        // the chat's: never accepted.
        let hides_rowid = extra.iter().any(|column| {
            ["rowid", "oid", "_rowid_"]
                .iter()
                .any(|alias| column.eq_ignore_ascii_case(alias))
        });
        if missing || hides_rowid || (!extra.is_empty() && !whole.contains(table.as_str())) {
            unknown.push(table);
        } else if !extra.is_empty() {
            log_extra_columns(store, &table, &extra);
        }
    }
    unknown.extend(
        unknown_triggers_in(conn, store)?
            .into_iter()
            .map(|(trigger, table)| format!("{TRIGGER_ENTRY}{trigger} on {table}")),
    );
    Ok(unknown)
}

/// Log, once per process for each table, the columns a removed-whole table
/// has that this build does not expect. Names only: never a value.
fn log_extra_columns(store: &str, table: &str, extra: &[&str]) {
    let key = format!("{store}.{table}");
    let first = EXTRA_COLUMNS_LOGGED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(key.clone());
    if first {
        tracing::info!(table = %key, columns = %extra.join(","), "ck-mc: retire: a table whose rows of a chat a retire removes whole has columns this build does not expect; they go with the rows");
    }
}

/// [`unknown_tables_in`] for `context.db`.
pub(crate) fn unknown_tables(conn: &Connection) -> rusqlite::Result<Vec<String>> {
    unknown_tables_in(conn, "context")
}
