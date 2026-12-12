use std::path::Path;

use super::{cjk_117, upgrade_through, Connection, KEEPER_VERSION, PLUGIN_SCHEMA_VERSION};
use crate::{
    context_db::{ContextDb, FRESH_SCHEMA},
    search::{messages, sources, text, MemoryReader},
};
use rusqlite::params;

const INDEXES: [&str; 4] = [
    "memories_fts",
    "primers_fts",
    "git_commits_fts",
    "message_history_fts",
];
const SAMPLES: [(&str, &str); 7] = [
    ("中文", "a中文b"),
    ("記憶", "永遠記憶之門"),
    ("かな", "ひらがなをつかうかなしい話"),
    ("カタカナ", "全角カタカナ文字"),
    ("학교", "go학교에서now"),
    ("中文", "甲中，文乙"),
    ("中", "保持中立"),
];

fn store_116(path: &Path) -> Connection {
    let mut conn =
        crate::sqlite_checkpoint::open_context(path, rusqlite::OpenFlags::default()).unwrap();
    conn.execute_batch(&FRESH_SCHEMA.replace(":applied_at", "0"))
        .unwrap();
    assert_eq!(
        upgrade_through(
            &mut conn,
            i64::from(PLUGIN_SCHEMA_VERSION),
            KEEPER_VERSION as u32
        )
        .unwrap(),
        KEEPER_VERSION
    );
    conn
}

fn put(conn: &Connection, id: i64, body: &str) {
    conn.execute(
        "INSERT INTO memories(id, level, owner_id, category, origin_category, content,
           normalized_hash, first_seen_at, created_at, updated_at, last_seen_at, status, revision)
         VALUES (?1, 'project', 'p', 'swe:project-rules', 'PROJECT_RULES', ?2, ?1, 1, 1, 1, 1, 'active', 1)",
        params![id, body],
    ).unwrap();
    conn.execute(
        "INSERT INTO primers(id, project_path, question, answer, created_at, updated_at)
         VALUES (?1, 'p', ?2, ?2, 1, 1)",
        params![id, body],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO git_commits(sha, project_path, short_sha, message, author, committed_at, indexed_at)
         VALUES (?1, 'p', ?1, ?2, 'Ada', 1, 1)", params![id.to_string(), body],
    ).unwrap();
    conn.execute(
        "INSERT INTO message_history_fts(rowid, session_id, message_ordinal, message_id, role, content)
         VALUES (?1, 's', ?1, CAST(?1 AS TEXT), 'user', ?2)", params![id, body],
    ).unwrap();
}

fn ids(conn: &Connection, index: &str, query: &str) -> Vec<i64> {
    conn.prepare(&format!(
        "SELECT rowid FROM {index} WHERE {index} MATCH ?1 ORDER BY rank, rowid"
    ))
    .unwrap()
    .query_map([query], |r| r.get(0))
    .unwrap()
    .collect::<Result<_, _>>()
    .unwrap()
}

fn integrity(conn: &Connection) {
    for index in INDEXES {
        // Every index now owns its content, so FTS5 can compare postings
        // against the same text the writer indexed.
        conn.execute_batch(&format!(
            "INSERT INTO {index}({index}, rank) VALUES ('integrity-check', 1)"
        ))
        .unwrap_or_else(|error| panic!("{index}: {error}"));
    }
}

#[test]
fn cjk_triggers_reject_writers_without_the_split_function() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mc.db");
    drop(ContextDb::create(&path).unwrap());
    let raw = Connection::open(&path).unwrap();
    let writer = crate::context_db::open_connection(&path, Default::default()).unwrap();

    for (index, insert) in [
        (
            "memories_fts",
            "INSERT INTO memories(id, level, owner_id, category, origin_category, content,
                 normalized_hash, first_seen_at, created_at, updated_at, last_seen_at)
             VALUES (1, 'project', 'p', 'swe:project-rules', 'PROJECT_RULES', ?1, 'hash', 1, 1, 1, 1)",
        ),
        (
            "primers_fts",
            "INSERT INTO primers(id, project_path, question, answer, created_at, updated_at)
             VALUES (1, 'p', ?1, ?1, 1, 1)",
        ),
        (
            "git_commits_fts",
            "INSERT INTO git_commits(sha, project_path, short_sha, message, author, committed_at, indexed_at)
             VALUES ('commit', 'p', 'commit', ?1, 'Ada', 1, 1)",
        ),
    ] {
        let error = raw.execute(insert, ["a中文b"]).unwrap_err();
        assert!(
            matches!(&error, rusqlite::Error::SqliteFailure(_, Some(message)) if message == "no such function: mc_cjk_split"),
            "{index}: {error}"
        );
        writer.execute(insert, ["a中文b"]).unwrap();
        assert_eq!(ids(&writer, index, &text::sanitize_fts_query("中文")), [1]);
    }
}

#[test]
fn cjk_token_phrases_match_in_all_four_indexes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mc.db");
    let conn = store_116(&path);
    for (n, &(word, body)) in SAMPLES.iter().enumerate() {
        let id = (n + 1) as i64;
        put(&conn, id, body);
        for index in INDEXES {
            assert!(!ids(&conn, index, &text::sanitize_fts_query(word)).contains(&id));
        }
    }
    // Both characters occur, but not at consecutive token positions.
    put(&conn, 20, "甲中甲文乙");
    drop(conn);
    let db = ContextDb::open(&path).unwrap();
    db.with_connection(|conn| {
        integrity(conn);
        assert!(ids(
            conn,
            "message_history_fts",
            &text::sanitize_fts_query("中文")
        )
        .is_empty());
    });
    crate::upkeep::cjk_reindex::run(&path).unwrap();
    db.with_connection(|conn| {
        integrity(conn);
        for (n, &(word, body)) in SAMPLES.iter().enumerate() {
            let id = (n + 1) as i64;
            let query = text::sanitize_fts_query(word);
            for index in INDEXES {
                assert!(
                    ids(conn, index, &query).contains(&id),
                    "{index}: {word} in {body}"
                );
                if word == "中文" {
                    assert!(
                        !ids(conn, index, &query).contains(&20),
                        "{index}: nonconsecutive tokens"
                    );
                }
            }
            let hits = messages::app_page(conn, "s", word, 0, 20);
            assert!(!format!("{hits:?}").contains('\u{2063}'));
            assert!(
                hits.iter().any(|hit| hit.content == body),
                "{word}: {hits:?}"
            );
            let (memories, _) = sources::search_memories(
                conn,
                sources::MemoryOwners {
                    project: Some("p"),
                    workspace: None,
                    agent: None,
                    reader: &MemoryReader::default(),
                },
                word,
                20,
                &Default::default(),
                None,
                None,
                None,
            );
            let primers = sources::search_primers(conn, "p", word, 20, None, None, None);
            let commits = sources::search_commits(conn, "p", word, 20, None, None, None);
            assert!(memories
                .iter()
                .any(|hit| hit.id == id && hit.content == body));
            assert!(primers
                .iter()
                .any(|hit| hit.id == id && hit.content.contains(body)));
            assert!(commits.iter().any(|hit| hit.content.contains(body)));
            assert!(!format!("{memories:?}{primers:?}{commits:?}").contains('\u{2063}'));
        }
        for word in ["中文", "かな", "학교"] {
            assert!(!text::relaxed_fts_query(&format!("is it {word}")).is_empty());
            assert_eq!(
                text::relaxed_fts_query(word),
                text::sanitize_fts_query(word)
            );
        }
    });
}

#[test]
fn cjk_live_writers_insert_update_and_remove_postings() {
    use cortexkit_role_compaction::{
        part::{Part, PartBody},
        read::{Entry, Role},
    };

    let mut conn = ContextDb::fresh_in_memory();
    put(&conn, 1, "x中文b");
    let entry = |body: &str| {
        Entry::new(
            1,
            "m",
            Role::User,
            1,
            vec![Part::new(
                "p",
                PartBody::Text {
                    text: body.to_owned().into(),
                },
            )],
        )
    };
    messages::index(&mut conn, "pi", "live", &[entry("x中文b")]).unwrap();
    for index in &INDEXES[..3] {
        assert_eq!(ids(&conn, index, &text::sanitize_fts_query("中文")), [1]);
    }
    assert_eq!(
        messages::app_page(&conn, "live", "中文", 0, 10)[0].content,
        "x中文b"
    );
    conn.execute_batch(
        "UPDATE memories SET content='x학교b' WHERE id=1;
         UPDATE primers SET question='x학교b', answer='x학교b' WHERE id=1;
         UPDATE git_commits SET message='x학교b' WHERE sha='1';",
    )
    .unwrap();
    messages::index(&mut conn, "pi", "live", &[entry("x학교b")]).unwrap();
    for index in &INDEXES[..3] {
        assert_eq!(
            ids(&conn, index, &text::sanitize_fts_query("학교")).len(),
            1,
            "{index} did not index the update"
        );
        assert!(ids(&conn, index, &text::sanitize_fts_query("中文")).is_empty());
    }
    assert_eq!(
        messages::app_page(&conn, "live", "학교", 0, 10)[0].content,
        "x학교b"
    );
    conn.execute_batch("DELETE FROM memories; DELETE FROM primers; DELETE FROM git_commits;")
        .unwrap();
    for index in &INDEXES[..3] {
        assert!(ids(&conn, index, &text::sanitize_fts_query("학교")).is_empty());
    }
    integrity(&conn);
}

fn english_rows(conn: &Connection) -> Vec<Vec<Vec<rusqlite::types::Value>>> {
    INDEXES
        .into_iter()
        .map(|index| {
            let mut query = conn.prepare(&format!(
                "SELECT rowid, *, bm25({index}) FROM {index} WHERE {index} MATCH 'zebra' ORDER BY rank, rowid"
            )).unwrap();
            let columns = query.column_count();
            let rows = query.query_map([], |row| {
                (0..columns).map(|column| row.get(column)).collect()
            }).unwrap();
            rows.collect::<Result<_, _>>().unwrap()
        })
        .collect()
}

#[test]
fn cjk_upgrade_preserves_english_bytes_and_bm25_order_with_global_memories() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mc.db");
    let mut conn = store_116(&path);
    put(&conn, 1, "zebra quiet punctuation; café λ");
    put(&conn, 2, "zebra zebra");
    conn.execute_batch(
        "INSERT INTO memories(id, level, owner_id, category, origin_category, content,
           normalized_hash, first_seen_at, created_at, updated_at, last_seen_at, status, revision)
         VALUES (3, 'global', 'user', 'swe:project-rules', 'PROJECT_RULES', 'zebra',
                 'global', 1, 1, 1, 1, 'active', 1);",
    )
    .unwrap();
    let before = english_rows(&conn);
    assert_eq!(ids(&conn, "memories_fts", "zebra"), [2, 1]);
    assert_eq!(text::sanitize_fts_query("zebra café"), "\"zebra\" \"café\"");
    assert_eq!(super::upgrade(&mut conn, KEEPER_VERSION).unwrap(), 117);
    assert_eq!(english_rows(&conn), before);
    let db = ContextDb::open(&path).unwrap();
    crate::upkeep::cjk_reindex::run(&path).unwrap();
    db.with_connection(|conn| assert_eq!(english_rows(conn), before));
}

fn schema(conn: &Connection) -> Vec<(String, String)> {
    conn.prepare("SELECT name, sql FROM sqlite_schema WHERE sql IS NOT NULL ORDER BY name")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

fn planner_stats(conn: &Connection, shadow: bool) -> Vec<(String, Option<String>, String)> {
    conn.prepare(
        "SELECT tbl, idx, stat FROM sqlite_stat1
                  WHERE (tbl IN ('primers_fts_config', 'primers_fts_data')) = ?1
                  ORDER BY tbl, idx, stat",
    )
    .unwrap()
    .query_map([shadow], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
    .unwrap()
    .collect::<Result<_, _>>()
    .unwrap()
}

#[test]
fn cjk_rollback_restores_116_schema_and_rows_on_a_copy() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("source.db");
    let conn = store_116(&source);
    put(&conn, 1, "zebra café");
    put(&conn, 2, "a中文b");
    conn.execute("UPDATE memories SET level = 'global' WHERE id = 2", [])
        .unwrap();
    conn.execute_batch("ANALYZE memories;").unwrap();
    let ordinary_stats = planner_stats(&conn, false);
    assert!(ordinary_stats
        .iter()
        .any(|(table, _, _)| table == "memories"));
    let before = english_rows(&conn);
    let old_schema = schema(&conn);
    let copy = dir.path().join("mc.db");
    conn.execute("VACUUM INTO ?1", [copy.to_str().unwrap()])
        .unwrap();
    let migrated = ContextDb::open(&copy).unwrap();
    migrated.with_connection(|conn| {
        assert_eq!(planner_stats(conn, false), ordinary_stats);
        assert_eq!(planner_stats(conn, true).len(), 2);
    });
    crate::upkeep::cjk_reindex::run(&copy).unwrap();
    migrated.with_connection(|conn| {
        assert!(ids(
            conn,
            "message_history_fts",
            &text::sanitize_fts_query("中文")
        )
        .contains(&2))
    });
    drop(migrated);
    cjk_117::check_rollback_context_117(&copy).unwrap();
    cjk_117::rollback_context_117(&copy).unwrap();
    let restored = Connection::open(&copy).unwrap();
    assert_eq!(
        super::live_schema_version(&restored).unwrap(),
        KEEPER_VERSION
    );
    assert_eq!(schema(&restored), old_schema);
    assert_eq!(
        restored
            .query_row(
                "SELECT content FROM message_history_fts WHERE rowid = 2",
                [],
                |row| row.get::<_, String>(0)
            )
            .unwrap(),
        "a中文b"
    );
    assert_eq!(
        restored
            .query_row(
                "SELECT message FROM git_commits_fts WHERE rowid = 2",
                [],
                |row| row.get::<_, String>(0)
            )
            .unwrap(),
        "a中文b"
    );
    assert_eq!(
        restored
            .query_row(
                "SELECT COUNT(*) FROM schema_migrations_meta WHERE key = 'cjk_reindex'",
                [],
                |row| row.get::<_, i64>(0)
            )
            .unwrap(),
        0
    );
    assert_eq!(english_rows(&restored), before);
    assert_eq!(planner_stats(&restored, false), ordinary_stats);
    assert_eq!(planner_stats(&restored, true).len(), 2);
    // Schema 116 can write and index original text without the new function.
    put(&restored, 3, "plain zebra");
    assert!(ids(&restored, "memories_fts", "zebra").contains(&3));
    assert_eq!(super::live_schema_version(&conn).unwrap(), KEEPER_VERSION);
}

#[test]
#[ignore = "migration timing on a large synthetic fixture"]
fn cjk_migration_time_on_50000_memories_200000_history_rows() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mc.db");
    let conn = store_116(&path);
    conn.execute_batch(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i < 50000)
         INSERT INTO memories(id, level, owner_id, category, origin_category, content,
            normalized_hash, first_seen_at, created_at, updated_at, last_seen_at, status, revision)
         SELECT i, 'project', 'p', 'swe:project-rules', 'PROJECT_RULES',
            'Keep settings documented and shared with the rest of the team. ' ||
            CASE WHEN i % 100 = 0 THEN 'この記憶は長く残る。' ELSE 'Preserve the historical record.' END,
            i, 1, 1, 1, 1, 'active', 1 FROM n;
         WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i < 200000)
         INSERT INTO message_history_fts(rowid, session_id, message_ordinal, message_id, role, content)
         SELECT i, 'fixture', i, 'fixture-' || i, 'assistant',
            'The test run confirmed that all of the fixture rows were available for verification. ' ||
            CASE WHEN i % 100 = 0 THEN 'この記憶は長く残る。' ELSE 'The result stays in history.' END
         FROM n;",
    ).unwrap();
    drop(conn);
    let started = std::time::Instant::now();
    let db = ContextDb::open(&path).unwrap();
    eprintln!(
        "cjk migration (50,000 memories / 200,000 history rows): {:.3} s",
        started.elapsed().as_secs_f64()
    );
    db.with_connection(|conn| {
        for (table, count) in [("memories_fts", 50_000), ("message_history_fts", 200_000)] {
            assert_eq!(
                conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| row
                    .get::<_, i64>(0))
                    .unwrap(),
                count
            );
        }
        assert!(ids(
            conn,
            "message_history_fts",
            &text::sanitize_fts_query("記憶")
        )
        .is_empty());
    });
}
