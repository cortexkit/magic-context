//! Whether the stores are ones this build fully knows. A chat is deleted
//! only from stores whose every table this build knows, with exactly the
//! columns it expects: anything else may hold a chat's rows, or a reference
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

/// The tables of a store that this build does not fully know: a table it
/// does not know by exact name, whatever its columns, and a table it knows
/// whose columns (hidden and generated ones included) are not exactly the
/// ones it expects. Such a table may hold a chat's rows, or a reference to
/// them, that the delete would leave behind, or make the delete stop half
/// way, so no chat is deleted from a store that has one
/// ([`STORE_NOT_KNOWN`]). SQLite's own tables (`sqlite_*`) are not the
/// store's.
pub(crate) fn unknown_tables_in(conn: &Connection, store: &str) -> rusqlite::Result<Vec<String>> {
    let known = known_tables(store);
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
        if found.len() != expected.len()
            || !found
                .iter()
                .all(|column| expected.contains(column.as_str()))
        {
            unknown.push(table);
        }
    }
    Ok(unknown)
}

/// [`unknown_tables_in`] for `context.db`.
pub(crate) fn unknown_tables(conn: &Connection) -> rusqlite::Result<Vec<String>> {
    unknown_tables_in(conn, "context")
}
