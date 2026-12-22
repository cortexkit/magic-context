//! Indexed lookups of sessions.db rows when the caller does not know the runner.

#[derive(Clone, Copy)]
pub(crate) enum Table {
    Sessions,
    MemoryContexts,
    ViewDecisions,
}

impl Table {
    /// Select `columns` from the row alias `r` for harness `?1` and session `?2`.
    /// Seek to the next distinct runner using the primary key, then seek to
    /// the chat's full key. `CROSS JOIN` keeps the runner list on the outer side
    /// of the loop, so SQLite does not scan all the stored payloads instead.
    pub(crate) fn select(self, columns: &str) -> String {
        let table = match self {
            Self::Sessions => "sessions",
            Self::MemoryContexts => "memory_contexts",
            Self::ViewDecisions => "view_decisions",
        };
        format!(
            "WITH RECURSIVE chat_runners(runner) AS (
                 SELECT MIN(runner) FROM {table}
                 UNION ALL
                 SELECT (SELECT MIN(runner) FROM {table} WHERE runner > chat_runners.runner)
                 FROM chat_runners WHERE runner IS NOT NULL
             )
             SELECT {columns} FROM chat_runners CROSS JOIN {table} AS r
             ON r.runner=chat_runners.runner AND r.harness=?1 AND r.session=?2"
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chat_rows_seek_to_the_full_primary_key_without_scanning_payload_tables() {
        let dir = tempfile::tempdir().unwrap();
        let store = super::super::Store::open(&dir.path().join("sessions.db")).unwrap();
        let conn = store.lock();
        conn.execute_batch(
            "INSERT INTO sessions VALUES
                ('z','opencode','chat','later runner'),
                ('a','opencode','chat','earlier runner'),
                ('a','pi','chat','other harness'),
                ('a','opencode','other','other session');
             INSERT INTO memory_contexts VALUES
                ('','opencode','chat','empty runner'),
                ('m','opencode','chat','only in memory_contexts');
             INSERT INTO view_decisions VALUES
                ('d','opencode','chat',2,0,'second decision'),
                ('d','opencode','chat',1,0,'first decision');",
        )
        .unwrap();

        for (table, name, projection, order, expected) in [
            (
                Table::Sessions,
                "sessions",
                "r.state",
                "r.runner",
                ["earlier runner", "later runner"],
            ),
            (
                Table::MemoryContexts,
                "memory_contexts",
                "r.context",
                "r.runner",
                ["empty runner", "only in memory_contexts"],
            ),
            (
                Table::ViewDecisions,
                "view_decisions",
                "r.record",
                "r.runner, r.view_version",
                ["first decision", "second decision"],
            ),
        ] {
            let sql = table.select(projection) + &format!(" ORDER BY {order}");
            let plan = conn
                .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
                .unwrap()
                .query_map(["opencode", "chat"], |row| row.get::<_, String>(3))
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap();
            assert!(
                !plan.iter().any(|line| {
                    let mut words = line.split_whitespace();
                    words.next() == Some("SCAN")
                        && matches!(words.next(), Some(source) if source == name || source == "r")
                }),
                "{name} scanned payload rows: {plan:?}"
            );
            assert!(
                plan.iter().any(|line| line.starts_with("SEARCH r ")
                    && line.contains("(runner=? AND harness=? AND session=?)")),
                "{name} did not seek to the full chat key: {plan:?}"
            );
            let rows = |session| {
                conn.prepare(&sql)
                    .unwrap()
                    .query_map(["opencode", session], |row| row.get::<_, String>(0))
                    .unwrap()
                    .collect::<Result<Vec<_>, _>>()
                    .unwrap()
            };
            assert_eq!(rows("chat"), expected);
            assert!(rows("absent").is_empty());
        }
    }
}
