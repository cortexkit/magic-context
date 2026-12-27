use super::*;

const NOW: i64 = 48;

fn seed(path: &std::path::Path, epoch: Option<&str>) -> ContextDb {
    let db = ContextDb::create_for_tests(path).unwrap();
    db.with_connection(|conn| {
        conn.execute_batch(
            "INSERT INTO context_store_meta VALUES ('store_uuid', 'test-uuid');
             INSERT INTO history_stretches (session_id, harness, stretch_index,
               first_sequence, last_sequence, first_message, last_message, members,
               input_tokens, input_fingerprint, created_at, p1, p2, p3, p4, written_at,
               attempts, next_attempt_at)
             VALUES ('first', 'h', 1, 1, 2, 1, 10, 2, 42, '1', 1,
                       'Old long', NULL, NULL, 'Old line', 2, 4, NULL),
                    ('second', 'other', 1, 1, 2, 1, 10, 2, 42, '2', 1,
                       NULL, NULL, 'Other short', 'Other line', 3, 2, 100),
                    ('first', 'h', 2, 3, 4, 11, 20, 2, 42, '3', 1,
                       NULL, NULL, NULL, NULL, NULL, 3, 200),
                    ('first', 'h', 3, 5, 6, 21, 30, 2, 42, '4', 1,
                       NULL, NULL, NULL, 'Only a title', 2, 1, 300),
                    ('first', 'h', 4, 7, 8, 31, 40, 2, 42, '5', 1,
                       NULL, 'Only a longer form', NULL, NULL, 2, 1, 400);",
        )
        .unwrap();
        if let Some(epoch) = epoch {
            conn.execute(
                "INSERT INTO context_store_meta VALUES ('stretch_prompt_epoch', ?1)",
                [epoch],
            )
            .unwrap();
        }
    });
    db
}

fn stored_epoch(db: &ContextDb) -> Option<String> {
    use rusqlite::OptionalExtension;

    db.with_connection(|conn| {
        conn.query_row(
            "SELECT value FROM context_store_meta WHERE key='stretch_prompt_epoch'",
            [],
            |row| row.get(0),
        )
        .optional()
        .unwrap()
    })
}

fn stretches(db: &ContextDb) -> Vec<super::super::HistoryStretch> {
    let mut rows = crate::summary::stretch::history_stretches(db, "h", "first").unwrap();
    rows.extend(crate::summary::stretch::history_stretches(db, "other", "second").unwrap());
    rows
}

#[test]
fn a_new_epoch_marks_only_texts_once_across_starts_and_logs_the_count() {
    for old in [None, Some("1")] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("context.db");
        let db = seed(&path, old);
        let mut expected = stretches(&db);
        assert_eq!(expected.len(), 5);
        for index in [0, 4] {
            expected[index].attempts = 0;
            expected[index].next_attempt_at = Some(NOW);
        }
        let log = crate::test_log::capture();
        assert_eq!(crate::summary::mark_stretch_rewrites(&db, NOW).unwrap(), 2);
        assert_eq!(stretches(&db), expected);
        assert_eq!(stored_epoch(&db).as_deref(), Some("2"));
        drop(db);

        let reopened = ContextDb::open(&path).unwrap();
        assert_eq!(
            crate::summary::mark_stretch_rewrites(&reopened, NOW + 1).unwrap(),
            0
        );
        assert_eq!(stretches(&reopened), expected);
        let line = "ck-mc: marked history stretches for prompt rewrite";
        assert_eq!(log.count(line), 1, "{}", log.text());
        assert!(
            log.text().contains(&format!("{line} count=2")),
            "{}",
            log.text()
        );
        let uuid: String = reopened.with_connection(|conn| {
            conn.query_row(
                "SELECT value FROM context_store_meta WHERE key='store_uuid'",
                [],
                |row| row.get(0),
            )
            .unwrap()
        });
        assert_eq!(uuid, "test-uuid");
    }
}

#[test]
fn equal_and_higher_epochs_do_not_mark_any_text_twice() {
    for epoch in ["2", "12"] {
        let dir = tempfile::tempdir().unwrap();
        let db = seed(&dir.path().join("context.db"), Some(epoch));
        let before = stretches(&db);
        assert_eq!(crate::summary::mark_stretch_rewrites(&db, NOW).unwrap(), 0);
        assert_eq!(stretches(&db), before);
        assert_eq!(stored_epoch(&db).as_deref(), Some(epoch));
    }
}

#[test]
fn a_non_numeric_epoch_is_warned_about_once_per_start_and_left_alone() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("context.db");
    let preview = "é".repeat(64);
    let invalid = format!("{preview} unlogged tail");
    let db = seed(&path, Some(&invalid));
    let before = stretches(&db);
    for db in [db, ContextDb::open(&path).unwrap()] {
        let log = crate::test_log::capture();
        assert_eq!(crate::summary::mark_stretch_rewrites(&db, NOW).unwrap(), 0);
        assert_eq!(
            crate::summary::mark_stretch_rewrites(&db, NOW + 1).unwrap(),
            0
        );
        assert_eq!(stretches(&db), before);
        assert_eq!(stored_epoch(&db).as_deref(), Some(invalid.as_str()));
        let warning = "ck-mc: invalid history stretch prompt epoch";
        let logs = log.text();
        assert_eq!(log.count(warning), 1, "{logs}");
        let line = logs.lines().find(|line| line.contains(warning)).unwrap();
        for field in ["WARN", "stretch_prompt_epoch", &preview, "rewriting is off"] {
            assert!(line.contains(field), "missing {field:?}: {line}");
        }
        assert!(!line.contains("unlogged tail"), "{line}");
        assert_eq!(
            log.count("ck-mc: marked history stretches for prompt rewrite"),
            0
        );
    }
}

#[test]
fn the_startup_mark_uses_two_seconds_then_restores_the_normal_busy_wait() {
    let dir = tempfile::tempdir().unwrap();
    let db = seed(&dir.path().join("context.db"), Some("1"));
    db.with_connection(|conn| {
        conn.execute_batch(
            "CREATE TRIGGER expect_startup_busy_wait BEFORE UPDATE OF value ON context_store_meta
             WHEN NEW.key = 'stretch_prompt_epoch'
               AND (SELECT timeout FROM pragma_busy_timeout) != 2000
             BEGIN SELECT RAISE(ABORT, 'not using the startup busy wait'); END;",
        )
        .unwrap();
    });
    assert_eq!(crate::summary::mark_stretch_rewrites(&db, NOW).unwrap(), 2);
    assert_eq!(busy_wait(&db), 250);
}

fn busy_wait(db: &ContextDb) -> i64 {
    db.with_connection(|conn| {
        conn.pragma_query_value(None, "busy_timeout", |row| row.get(0))
            .unwrap()
    })
}

#[test]
fn the_113_rollback_forgets_only_the_prompt_epoch() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("context.db");
    let db = seed(&path, Some("2"));
    assert_eq!(stretches(&db).len(), 5);
    drop(db);
    crate::context_migrations::tests_114::discard_empty_import_tables(&path);
    crate::context_db::rollback_context_114(&path).unwrap();
    assert_eq!(crate::context_db::rollback_context_113(&path).unwrap(), 5);
    let conn = rusqlite::Connection::open(&path).unwrap();
    let metadata: Vec<(String, String)> = conn
        .prepare("SELECT key, value FROM context_store_meta ORDER BY key")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(metadata, [("store_uuid".into(), "test-uuid".into())]);
}

#[test]
fn failure_writing_the_epoch_rolls_back_all_rewrite_marks() {
    let dir = tempfile::tempdir().unwrap();
    let db = seed(&dir.path().join("context.db"), Some("1"));
    let before = stretches(&db);
    db.with_connection(|conn| {
        conn.execute_batch(
            "CREATE TRIGGER refuse_epoch BEFORE UPDATE OF value ON context_store_meta
             WHEN NEW.key = 'stretch_prompt_epoch'
             BEGIN SELECT RAISE(ABORT, 'epoch write refused'); END;",
        )
        .unwrap();
    });
    let log = crate::test_log::capture();
    let error = crate::summary::mark_stretch_rewrites(&db, NOW).unwrap_err();
    assert!(error.to_string().contains("epoch write refused"), "{error}");
    assert_eq!(busy_wait(&db), 250);
    assert!(!db.stretch_rewrites_allowed());
    assert_eq!(stretches(&db), before);
    assert_eq!(stored_epoch(&db).as_deref(), Some("1"));
    assert_eq!(log.count("marked history stretches"), 0);
    db.with_connection(|conn| conn.execute_batch("DROP TRIGGER refuse_epoch").unwrap());
    assert_eq!(
        crate::summary::mark_stretch_rewrites(&db, NOW + 1).unwrap(),
        0
    );
    assert!(
        !db.stretch_rewrites_allowed(),
        "the same handle cannot change its startup policy"
    );
    let reopened = ContextDb::open(&db.path).unwrap();
    assert_eq!(
        crate::summary::mark_stretch_rewrites(&reopened, NOW + 2).unwrap(),
        2
    );
    assert!(reopened.stretch_rewrites_allowed());
}
