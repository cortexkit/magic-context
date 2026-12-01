//! The table list covers the schema this build migrates to.

use std::collections::BTreeSet;

use rusqlite::Connection;

use crate::context_db::ContextDb;
use crate::retire::tables::{Scope, DELETED, KEPT};

fn columns(conn: &Connection, table: &str) -> BTreeSet<String> {
    conn.prepare("SELECT name FROM pragma_table_info(?1)")
        .unwrap()
        .query_map([table], |row| row.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

fn tables(conn: &Connection) -> Vec<String> {
    conn.prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

fn references(conn: &Connection, table: &str) -> BTreeSet<String> {
    conn.prepare("SELECT \"table\" FROM pragma_foreign_key_list(?1)")
        .unwrap()
        .query_map([table], |row| row.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

/// The tables of the summarizer's publication chain: every table found by
/// a publication, and every table that refers to one of them.
fn publication_chain(conn: &Connection) -> BTreeSet<String> {
    let all = tables(conn);
    let mut chain: BTreeSet<String> = ["memory_publications".to_owned()].into();
    loop {
        let before = chain.len();
        for table in &all {
            if columns(conn, table).contains("publication_id")
                || references(conn, table).iter().any(|to| chain.contains(to))
            {
                chain.insert(table.clone());
            }
        }
        if chain.len() == before {
            return chain;
        }
    }
}

/// Fails when a table that holds a session's rows, or rows found through
/// the session's publications, is neither deleted by a retire nor named as
/// kept with its reason. Add the new table to `DELETED` or `KEPT` in
/// `retire/tables.rs`.
#[test]
fn every_session_keyed_table_is_deleted_or_named_as_kept() {
    let conn = ContextDb::fresh_in_memory();
    let chain = publication_chain(&conn);
    let named: BTreeSet<&str> = DELETED
        .iter()
        .map(|table| table.name)
        .chain(KEPT.iter().map(|table| table.name))
        .collect();
    let mut unnamed = Vec::new();
    let mut session_keyed = 0;
    for table in tables(&conn) {
        let columns = columns(&conn, &table);
        let keyed = columns.contains("session_id")
            || columns.contains("source_session_id")
            || chain.contains(&table);
        if columns.contains("session_id") {
            session_keyed += 1;
        }
        if keyed && !named.contains(table.as_str()) {
            unnamed.push(table);
        }
    }
    assert!(
        unnamed.is_empty(),
        "tables that hold a session's rows but are neither deleted nor kept by a retire: {unnamed:?}"
    );
    eprintln!("context.db tables with a session_id column: {session_keyed}");
}

#[test]
fn every_listed_table_exists_and_its_scope_fits_its_columns() {
    let conn = ContextDb::fresh_in_memory();
    let present: BTreeSet<String> = tables(&conn).into_iter().collect();
    let mut seen = BTreeSet::new();
    for table in DELETED {
        assert!(seen.insert(table.name), "{} is listed twice", table.name);
        assert!(
            present.contains(table.name),
            "{} is not in the schema",
            table.name
        );
        assert!(!table.reason.is_empty(), "{} has no reason", table.name);
        let columns = columns(&conn, table.name);
        let has = |name: &str| columns.contains(name);
        let fits = match table.scope {
            Scope::Harness(_) => has("session_id") && has("harness"),
            Scope::Session => has("session_id") && !has("harness"),
            Scope::SessionAndAgent => has("session_id") && has("agent_id") && !has("harness"),
            Scope::MessageText => table.name == "message_history_fts",
            Scope::Publication => table.name == "memory_publications",
            Scope::OfPublication => has("publication_id"),
            Scope::FactLink => has("fact_id") && has("block_id"),
            Scope::SourceSession => has("source_session_id"),
        };
        assert!(
            fits,
            "{}'s scope {:?} does not fit its columns",
            table.name, table.scope
        );
    }
    for table in KEPT {
        assert!(seen.insert(table.name), "{} is listed twice", table.name);
        assert!(
            present.contains(table.name),
            "{} is not in the schema",
            table.name
        );
        assert!(!table.reason.is_empty(), "{} has no reason", table.name);
    }
}

/// Every column that names an agent is read by the attribution pass, so an
/// agent retired before the pass ran is still found through the module's
/// own rows. A new such column fails here until it is added there or named.
#[test]
fn every_agent_id_column_is_read_by_the_attribution_pass() {
    let conn = ContextDb::fresh_in_memory();
    let read = crate::retire::attribution::AGENT_IDS;
    let mut missing = Vec::new();
    for table in tables(&conn) {
        if table == "session_agent" {
            continue;
        }
        for column in columns(&conn, &table) {
            if column.ends_with("agent_id") && !read.contains(&format!("{column} FROM {table}")) {
                missing.push(format!("{table}.{column}"));
            }
        }
    }
    assert!(
        missing.is_empty(),
        "agent id columns the attribution pass does not read: {missing:?}"
    );
    // And the query itself runs on the current schema.
    conn.prepare(read).unwrap();
}
