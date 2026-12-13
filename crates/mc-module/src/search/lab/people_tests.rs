use super::*;

#[test]
fn person_snapshot_uses_role_postings_without_changing_rows() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("context.db");
    let db = crate::context_db::ContextDb::create_for_tests(&path).unwrap();
    let content = "The user's notes: 永遠記憶之門";
    db.with_connection(|conn| {
        // Include ordinary roles and values that FTS can fold, stem, or split.
        let roles = [
            "user", "assistant", "system", "tool", "developer", "unknown", "user-tool", "user 猫",
            "user：猫", "用户", "username", "users", "USER", "",
        ];
        for (i, role) in roles.into_iter().enumerate() {
            let rowid = i as i64 + 1;
            conn.execute(
                "INSERT INTO message_history_fts(rowid, session_id, message_ordinal, message_id, role, content)
                 VALUES (?1, 's', ?1, 'message-' || ?1, ?2, ?3)",
                params![rowid, role, content],
            )
            .unwrap();
        }
        // One exact user row has a time; the other is a legacy unmapped row.
        conn.execute("INSERT INTO message_fts_rowid_map VALUES ('s', 1, 1, 1234)", [])
            .unwrap();
        conn.execute(
            "INSERT INTO message_history_fts VALUES ('s', 15, 'message-15', 'user', ?1),
                ('other', 1, 'outside', 'user', ?1), ('s', 0, 'not-a-message', 'user', ?1)",
            [content],
        )
        .unwrap();
    });

    let check = |expected_content: &str| {
        db.with_connection(|conn| {
            let session_ids = r#"["s"]"#;
            let plan = conn
                .prepare(&format!("EXPLAIN QUERY PLAN {PERSON_ROWS_SQL}"))
                .unwrap()
                .query_map([session_ids], |row| row.get::<_, String>(3))
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap();
            assert!(
                plan.iter()
                    .any(|line| line.contains("VIRTUAL TABLE INDEX") && line.contains(":M")),
                "person rows should come from FTS role postings: {plan:?}"
            );
            let rows = |sql: &str| {
                let mut rows = conn
                    .prepare(sql)
                    .unwrap()
                    .query_map([session_ids], |row| {
                        Ok((
                            row.get::<_, i64>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, i64>(2)?,
                            row.get::<_, String>(3)?,
                            row.get::<_, String>(4)?,
                            row.get::<_, Option<i64>>(5)?,
                        ))
                    })
                    .unwrap()
                    .collect::<Result<Vec<_>, _>>()
                    .unwrap();
                rows.sort_unstable();
                rows
            };
            let with_match = rows(PERSON_ROWS_SQL);
            let equality_only =
                PERSON_ROWS_SQL.replace("AND message_history_fts MATCH 'role : user'", "");
            assert_eq!(with_match, rows(&equality_only));
            assert_eq!(
                with_match,
                [
                    (
                        1,
                        "s".into(),
                        1,
                        "message-1".into(),
                        expected_content.into(),
                        Some(1234)
                    ),
                    (
                        15,
                        "s".into(),
                        15,
                        "message-15".into(),
                        expected_content.into(),
                        None
                    ),
                ]
            );
        });
    };
    check(content);
    // Migration 117 reindexes history content but must leave the role postings usable.
    crate::upkeep::cjk_reindex::run(&path).unwrap();
    let split = crate::cjk::cjk_split(content);
    assert_ne!(split, content);
    check(&split);
}
