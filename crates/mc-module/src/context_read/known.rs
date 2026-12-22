use rusqlite::{params, Connection};

/// A session is known if any table has a row for its harness and session id.
/// Try indexed probes first so an old or sparse chat need not scan tables
/// with large payloads. An index that filters out rows is not a fast path for
/// this unrestricted lookup, and a harness-only prefix can still span most
/// of the table.
pub(super) fn known(conn: &Connection, harness: &str, session: &str) -> rusqlite::Result<bool> {
    let tables = conn.prepare(
        "SELECT t.name FROM sqlite_schema AS t
          WHERE t.type='table' AND t.name NOT LIKE 'sqlite_%'
            AND 2=(SELECT count(*) FROM pragma_table_info(t.name) WHERE name IN ('harness','session_id'))
          ORDER BY NOT EXISTS (
            SELECT 1 FROM pragma_index_list(t.name) AS i WHERE i.partial=0
              AND EXISTS (
                SELECT 1 FROM pragma_index_info(i.name) AS k WHERE k.seqno=0
                  AND (k.name='session_id' OR (k.name='harness' AND EXISTS (
                    SELECT 1 FROM pragma_index_info(i.name) WHERE seqno=1 AND name='session_id'
                  )))
              )
          ), t.rowid",
    )?.query_map([], |row| row.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    for table in tables {
        #[cfg(test)]
        let started = std::time::Instant::now();
        let quoted = table.replace('"', "\"\"");
        // Even a table with no session index can be the only record of a chat.
        // Check the actual row rather than inferring membership from its other keys.
        let exists: bool = conn.query_row(
            &format!(
                "SELECT EXISTS(SELECT 1 FROM \"{quoted}\" WHERE harness=?1 AND session_id=?2)"
            ),
            params![harness, session],
            |row| row.get(0),
        )?;
        #[cfg(test)]
        super::measurements::known_table(&table, started);
        if exists {
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context_read::measurements::{begin_known_tables, finish_known_tables};

    #[test]
    fn indexed_session_rows_avoid_payload_scans_but_unindexed_evidence_still_counts() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE \"attempts\"\"archive\" (stage_key TEXT PRIMARY KEY, harness TEXT, session_id TEXT, payload TEXT);
             CREATE INDEX by_harness ON \"attempts\"\"archive\" (harness);
             CREATE TABLE partial (harness TEXT, session_id TEXT, live INTEGER);
             CREATE INDEX by_live_session ON partial (session_id) WHERE live=1;
             CREATE TABLE fast (harness TEXT, session_id TEXT, PRIMARY KEY (harness,session_id));
             INSERT INTO \"attempts\"\"archive\" VALUES ('stage','opencode','attempt-only','body');
             INSERT INTO partial VALUES ('opencode','partial-only',0);
             INSERT INTO fast VALUES ('opencode','indexed');",
        ).unwrap();

        begin_known_tables();
        assert!(known(&conn, "opencode", "indexed").unwrap());
        let tables = finish_known_tables();
        let visited: Vec<_> = tables.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(
            visited,
            ["fast"],
            "scanned a payload table before checking the session index"
        );

        assert!(known(&conn, "opencode", "attempt-only").unwrap());
        assert!(known(&conn, "opencode", "partial-only").unwrap());
        assert!(!known(&conn, "pi", "attempt-only").unwrap());
        assert!(!known(&conn, "opencode", "unknown").unwrap());
    }
}
