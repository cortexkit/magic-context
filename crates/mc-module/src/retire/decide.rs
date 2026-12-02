//! Whether the stores are ones this build fully knows. A chat is deleted
//! only from stores whose every table this build knows, with every column
//! it expects, and no other column except in tables whose rows of a chat
//! go whole: anything else may hold a chat's rows, or a reference to them,
//! that the delete would leave behind, or stop the delete half way.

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

/// The tables of a store that this build does not fully know: a table it
/// does not know by exact name, whatever its columns; a table it knows that
/// lacks a column it expects; and a table it knows with a column it does
/// not expect, unless the table is one whose rows of a chat a retire removes
/// whole ([`removed_whole`]). Such a table may hold a chat's rows, or a
/// reference to them, that the delete would leave behind, or make the
/// delete stop half way, so no chat is deleted from a store that has one
/// ([`STORE_NOT_KNOWN`]). SQLite's own tables (`sqlite_*`) are not the
/// store's.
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
        if missing || (!extra.is_empty() && !whole.contains(table.as_str())) {
            unknown.push(table);
        } else if !extra.is_empty() {
            log_extra_columns(store, &table, &extra);
        }
    }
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
