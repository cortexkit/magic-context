use super::{quoted, storage_name, Connection, Scope, DELETED};
use rusqlite::params;
use std::collections::BTreeSet;

/// Candidate ids of chat-owned rows. Use the retire deletion inventory so
/// a chat whose only surviving content is in an old table can still be found.
/// Tables without a harness contribute candidates but cannot prove ownership.
pub(crate) fn chat_ids(
    conn: &Connection,
    harness: &str,
    after: &str,
    exact: Option<&str>,
) -> rusqlite::Result<BTreeSet<String>> {
    use super::super::tables::{identity_evidence, ImportAction, IMPORT_SCRUB};

    let evidence = identity_evidence("r.");
    let mut ids = BTreeSet::new();
    let comparison = if exact.is_some() { "=" } else { ">" };
    let mut read = |table, session, held, filter| {
        read_ids(
            conn,
            (table, session, held, filter),
            harness,
            comparison,
            exact.unwrap_or(after),
            &mut ids,
        )
    };
    for table in DELETED {
        let (session, held, filter) = match table.scope {
            Scope::Harness(filter) => ("session_id", Some("harness"), filter),
            Scope::Session => ("session_id", None, ""),
            Scope::Publication | Scope::SourceSession => ("source_session_id", None, ""),
            // These have no chat id of their own; the map or publication
            // that makes them part of the chat is itself a candidate source.
            Scope::MessageText | Scope::OfPublication | Scope::FactLink => continue,
        };
        // The current name is also an entry in this inventory. The underlying
        // message tables contribute only names that weren't switched away.
        read(table.name, session, held, filter)?;
    }
    for import in IMPORT_SCRUB {
        let condition = evidence
            .iter()
            .find(|(table, _)| *table == import.table)
            .map(|(_, predicate)| format!("NOT ({predicate})"))
            .unwrap_or_default();
        let held = matches!(import.action, ImportAction::Tombstone { .. })
            .then_some("destination_harness");
        read_ids(
            conn,
            (import.table, "destination_session", held, &condition),
            harness,
            comparison,
            exact.unwrap_or(after),
            &mut ids,
        )?;
    }
    read_ids(
        conn,
        ("rescore_items", "target_session_id", None, ""),
        harness,
        comparison,
        exact.unwrap_or(after),
        &mut ids,
    )?;
    Ok(ids)
}

fn read_ids(
    conn: &Connection,
    (table, session, held, filter): (&str, &str, Option<&str>, &str),
    harness: &str,
    comparison: &str,
    position: &str,
    ids: &mut BTreeSet<String>,
) -> rusqlite::Result<()> {
    let present: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info(?1) WHERE name=?2)
            AND (?3 IS NULL OR EXISTS(SELECT 1 FROM pragma_table_info(?1) WHERE name=?3))",
        params![table, session, held],
        |r| r.get(0),
    )?;
    if !present {
        return Ok(());
    }
    let source = quoted(table);
    let harness_filter = held.map_or_else(
        || "?2 IS NOT NULL".into(),
        |column| format!("r.{column}=?2"),
    );
    let mut sql = format!("SELECT DISTINCT r.{session} FROM {source} r WHERE r.{session}{comparison}?1 AND {harness_filter}");
    if !filter.is_empty() {
        sql.push_str(&format!(" AND ({filter})"));
    }
    if storage_name::TABLES.contains(&table) {
        sql.push_str(&format!(
            " AND NOT EXISTS (SELECT 1 FROM {} s WHERE s.storage_session_id=r.{session})",
            storage_name::STORAGE_NAMES
        ));
    }
    for id in conn
        .prepare_cached(&sql)?
        .query_map(params![position, harness], |row| row.get::<_, String>(0))?
    {
        ids.insert(id?);
    }
    Ok(())
}
