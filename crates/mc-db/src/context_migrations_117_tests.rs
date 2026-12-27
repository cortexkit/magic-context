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
            let hits =
                messages::app_page(conn, &crate::storage_name::StorageId::own("s"), word, 0, 20);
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
        messages::app_page(
            &conn,
            &crate::storage_name::StorageId::own("live"),
            "中文",
            0,
            10
        )[0]
        .content,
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
        messages::app_page(
            &conn,
            &crate::storage_name::StorageId::own("live"),
            "학교",
            0,
            10
        )[0]
        .content,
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
    assert_eq!(
        upgrade_through(&mut conn, KEEPER_VERSION, 117).unwrap(),
        117
    );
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
        assert!(planner_stats(conn, true).is_empty());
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
    crate::context_db::rollback_context_123(&copy).unwrap();
    crate::context_db::rollback_context_122(&copy).unwrap();
    crate::context_db::rollback_context_121(&copy).unwrap();
    crate::context_db::rollback_context_120(&copy).unwrap();
    crate::context_db::rollback_context_119(&copy).unwrap();
    crate::context_db::rollback_context_118(&copy).unwrap();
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
    assert!(planner_stats(&restored, true).is_empty());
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

// ---------------------------------------------------------------------------
// Review checks of schema 117. Each test marked `#[ignore]` asserts a property
// schema 117 does not yet have (its ignore reason names it) and fails on
// commit fd13c3e57e; run them with `--ignored` to see the failing case. The
// other tests pass and pin the round trip and the failed-migration rollback.

/// Every posting (term, document, column, token offset) an index holds, read
/// through a temporary `fts5vocab` table so external-content and contentful
/// indexes can be compared on what they actually index.
fn postings(conn: &Connection, index: &str) -> Vec<(String, i64, String, i64)> {
    conn.execute_batch(&format!(
        "DROP TABLE IF EXISTS temp.review_vocab;
         CREATE VIRTUAL TABLE temp.review_vocab USING fts5vocab(main, {index}, instance);"
    ))
    .unwrap();
    let rows = conn
        .prepare(
            "SELECT term, doc, col, offset FROM temp.review_vocab ORDER BY doc, col, offset, term",
        )
        .unwrap()
        .query_map([], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    conn.execute_batch("DROP TABLE temp.review_vocab;").unwrap();
    rows
}

fn all_postings(conn: &Connection) -> Vec<Vec<(String, i64, String, i64)>> {
    INDEXES.iter().map(|index| postings(conn, index)).collect()
}

fn ranked(conn: &Connection, index: &str, query: &str) -> Vec<(i64, f64)> {
    conn.prepare(&format!(
        "SELECT rowid, bm25({index}) FROM {index} WHERE {index} MATCH ?1 ORDER BY rank, rowid"
    ))
    .unwrap()
    .query_map([query], |r| Ok((r.get(0)?, r.get(1)?)))
    .unwrap()
    .collect::<Result<_, _>>()
    .unwrap()
}

fn memory(conn: &Connection, id: i64, level: &str, body: &str) {
    conn.execute(
        "INSERT INTO memories(id, level, owner_id, category, origin_category, content,
           normalized_hash, first_seen_at, created_at, updated_at, last_seen_at, status, revision)
         VALUES (?1, ?2, 'p', 'swe:project-rules', 'PROJECT_RULES', ?3, ?1, 1, 1, 1, 1, 'active', 1)",
        params![id, level, body],
    )
    .unwrap();
}

fn history(conn: &Connection, id: i64, body: &str) {
    conn.execute(
        "INSERT INTO message_history_fts(rowid, session_id, message_ordinal, message_id, role, content)
         VALUES (?1, 's', ?1, CAST(?1 AS TEXT), 'user', ?2)",
        params![id, body],
    )
    .unwrap();
}

/// The same mixed store, written by schema 116's own triggers: project and
/// global memories in both directions of a level change, a content update,
/// CJK and English rows in every index.
fn mixed_116(path: &Path) -> Connection {
    let conn = store_116(path);
    put(&conn, 1, "zebra quiet café");
    put(&conn, 2, "a中文b zebra");
    put(&conn, 3, "全角カタカナ文字");
    put(&conn, 4, "go학교에서now plain");
    memory(&conn, 10, "global", "zebra global");
    memory(&conn, 11, "global", "永遠記憶之門 global");
    memory(&conn, 12, "project", "becomes global 記憶");
    memory(&conn, 13, "global", "becomes project zebra");
    conn.execute_batch(
        "UPDATE memories SET level = 'global' WHERE id = 12;
         UPDATE memories SET level = 'project' WHERE id = 13;
         UPDATE memories SET content = '更新された記憶 zebra' WHERE id = 1;
         UPDATE primers SET answer = 'ひらがなをつかうかなしい話' WHERE id = 1;
         UPDATE git_commits SET message = 'fix 中文 typo' WHERE sha = '4';",
    )
    .unwrap();
    history(&conn, 20, "plain english history zebra");
    history(&conn, 21, "保持中立 history");
    conn
}

/// Writes made while the store is at schema 117, then the same logical writes
/// on a 116 store. History rows carry what each schema's writer would store.
fn later_writes(conn: &Connection, split_history: bool) {
    put(conn, 5, "新しい記憶 zebra");
    memory(conn, 14, "global", "late global 中文");
    conn.execute_batch(
        "UPDATE memories SET content = 'zebra again' WHERE id = 2;
         DELETE FROM memories WHERE id = 3;
         DELETE FROM primers WHERE id = 3;
         UPDATE primers SET question = '学校の質問' WHERE id = 2;",
    )
    .unwrap();
    let body = "late 学校 row";
    let stored = if split_history {
        crate::cjk::cjk_split(body).into_owned()
    } else {
        body.to_owned()
    };
    history(conn, 22, &stored);
}

fn external_integrity(conn: &Connection) {
    // At 116, memories_fts and primers_fts are external-content indexes, and
    // `integrity-check` with rank 1 compares them against their content table.
    // memories_fts deliberately omits global rows, so only check the others.
    for index in ["primers_fts", "git_commits_fts", "message_history_fts"] {
        conn.execute_batch(&format!(
            "INSERT INTO {index}({index}, rank) VALUES ('integrity-check', 1)"
        ))
        .unwrap_or_else(|error| panic!("{index}: {error}"));
    }
    conn.execute_batch("INSERT INTO memories_fts(memories_fts) VALUES ('integrity-check')")
        .unwrap();
}

#[test]
fn review_cjk_117_upgrade_walk_and_rollback_round_trip_exactly() {
    let dir = tempfile::tempdir().unwrap();
    let pristine_path = dir.path().join("pristine.db");
    let pristine = mixed_116(&pristine_path);
    let path = dir.path().join("mc.db");
    let source = mixed_116(&path);
    assert_eq!(all_postings(&source), all_postings(&pristine));
    let english = |conn: &Connection| -> Vec<Vec<(i64, f64)>> {
        INDEXES
            .iter()
            .map(|index| ranked(conn, index, "zebra"))
            .collect()
    };
    let english_116 = english(&source);
    // Non-CJK documents keep byte-identical postings through the upgrade.
    let plain_docs = |rows: Vec<(String, i64, String, i64)>, docs: &[i64]| {
        rows.into_iter()
            .filter(|row| docs.contains(&row.1))
            .collect::<Vec<_>>()
    };
    let plain_116 = plain_docs(postings(&source, "memories_fts"), &[13]);
    drop(source);

    let db = ContextDb::open(&path).unwrap();
    db.with_connection(|conn| {
        integrity(conn);
        assert_eq!(plain_docs(postings(conn, "memories_fts"), &[13]), plain_116);
        // Global memories stay out of the index.
        let docs: std::collections::BTreeSet<i64> = postings(conn, "memories_fts")
            .into_iter()
            .map(|row| row.1)
            .collect();
        assert_eq!(docs, [1, 2, 3, 4, 13].into_iter().collect());
        // The English hit sets are unchanged (their order is checked by
        // review_cjk_117_english_rank_order_unchanged_beside_cjk_documents).
        let sets = |hits: &Vec<Vec<(i64, f64)>>| -> Vec<std::collections::BTreeSet<i64>> {
            hits.iter()
                .map(|hits| hits.iter().map(|h| h.0).collect())
                .collect()
        };
        assert_eq!(sets(&english(conn)), sets(&english_116));
    });
    crate::upkeep::cjk_reindex::run(&path).unwrap();
    db.with_connection(|conn| {
        integrity(conn);
        for (index, id, word) in [
            ("memories_fts", 1, "記憶"),
            ("primers_fts", 1, "かな"),
            ("message_history_fts", 21, "中立"),
        ] {
            assert!(
                ids(conn, index, &text::sanitize_fts_query(word)).contains(&id),
                "{index}: {word}"
            );
        }
        let commits: Vec<String> = conn
            .prepare("SELECT sha FROM git_commits_fts WHERE git_commits_fts MATCH ?1 ORDER BY sha")
            .unwrap()
            .query_map([text::sanitize_fts_query("中文")], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(commits, ["2", "4"]);
        later_writes(conn, true);
        integrity(conn);
    });
    drop(db);
    later_writes(&pristine, false);

    crate::context_db::rollback_context_123(&path).unwrap();
    crate::context_db::rollback_context_122(&path).unwrap();
    crate::context_db::rollback_context_121(&path).unwrap();
    crate::context_db::rollback_context_120(&path).unwrap();
    crate::context_db::rollback_context_119(&path).unwrap();
    crate::context_db::rollback_context_118(&path).unwrap();
    cjk_117::check_rollback_context_117(&path).unwrap();
    cjk_117::rollback_context_117(&path).unwrap();
    let restored = Connection::open(&path).unwrap();
    assert_eq!(
        super::live_schema_version(&restored).unwrap(),
        KEEPER_VERSION
    );
    let differing = |left: Vec<(String, String)>, right: Vec<(String, String)>| {
        let left: std::collections::BTreeSet<_> = left.into_iter().collect();
        let right: std::collections::BTreeSet<_> = right.into_iter().collect();
        (
            left.difference(&right).cloned().collect::<Vec<_>>(),
            right.difference(&left).cloned().collect::<Vec<_>>(),
        )
    };
    assert_eq!(
        differing(schema(&restored), schema(&pristine)),
        (Vec::new(), Vec::new()),
        "schema entries only after rollback, only in the untouched 116 store"
    );
    external_integrity(&restored);
    external_integrity(&pristine);
    assert_eq!(all_postings(&restored), all_postings(&pristine));
    assert_eq!(english(&restored), english(&pristine));
    let meta = |conn: &Connection| -> Vec<(String, String)> {
        conn.prepare("SELECT key, value FROM schema_migrations_meta ORDER BY key")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    };
    assert_eq!(meta(&restored), meta(&pristine));
}

#[test]
fn review_cjk_117_failed_migration_leaves_the_116_store_untouched() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mc.db");
    let mut conn = mixed_116(&path);
    let before_schema = schema(&conn);
    let before = all_postings(&conn);
    // Make the migration's last statement fail, after every index was rebuilt.
    conn.execute(
        "INSERT INTO schema_migrations_meta(key, value) VALUES (?1, 'stale')",
        [cjk_117::CURSOR],
    )
    .unwrap();
    let error = super::upgrade(&mut conn, KEEPER_VERSION).unwrap_err();
    assert!(error.contains("migration 117"), "{error}");
    assert_eq!(super::live_schema_version(&conn).unwrap(), KEEPER_VERSION);
    assert_eq!(schema(&conn), before_schema);
    assert_eq!(all_postings(&conn), before);
    external_integrity(&conn);
}

fn english_results_across_migration(neighbor: &str, check_order: bool) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mc.db");
    let conn = store_116(&path);
    memory(&conn, 1, "project", "zebra");
    memory(
        &conn,
        2,
        "project",
        "zebra zebra alpha beta gamma delta epsilon zeta eta theta",
    );
    memory(&conn, 3, "project", neighbor);
    for id in 4..9 {
        memory(&conn, id, "project", "filler words here");
    }
    history(&conn, 1, "zebra");
    history(
        &conn,
        2,
        "zebra zebra alpha beta gamma delta epsilon zeta eta theta",
    );
    history(&conn, 3, neighbor);
    for id in 4..9 {
        history(&conn, id, "filler words here");
    }
    let indexes = ["memories_fts", "message_history_fts"];
    let before = indexes.map(|index| ids(&conn, index, "zebra"));
    drop(conn);
    let db = ContextDb::open(&path).unwrap();
    crate::upkeep::cjk_reindex::run(&path).unwrap();
    db.with_connection(|conn| {
        for (index, mut expected) in indexes.into_iter().zip(before) {
            let mut actual = ids(conn, index, "zebra");
            assert_eq!(expected.len(), 2, "{index}: expected two English hits");
            // Splitting CJK changes average document length, which can move
            // English hits in relevance order without changing which rows match.
            if !check_order {
                expected.sort_unstable();
                actual.sort_unstable();
            }
            assert_eq!(actual, expected, "{index}");
        }
    });
}

#[test]
fn review_cjk_117_keeps_english_hit_sets_beside_cjk_documents() {
    english_results_across_migration(&"这是一段很长的中文说明".repeat(100), false);
}

#[test]
fn review_cjk_117_keeps_english_hit_order_without_cjk_documents() {
    english_results_across_migration(&"This is a long English description. ".repeat(100), true);
}

/// Run the background walk over `rows` history rows while a foreground
/// connection with the production busy timeout makes a small write every few
/// milliseconds. Returns (walk seconds, writes, busy failures, slowest write).
fn walk_against_foreground(rows: i64, body: impl Fn(i64) -> String) -> (f64, usize, usize, f64) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mc.db");
    let db = ContextDb::create(&path).unwrap();
    db.with_connection(|conn| {
        let tx = conn.transaction().unwrap();
        for id in 1..=rows {
            history(&tx, id, &body(id));
        }
        tx.execute(
            "INSERT OR REPLACE INTO schema_migrations_meta(key, value) VALUES (?1, '0')",
            [cjk_117::CURSOR],
        )
        .unwrap();
        // A scratch table for the probe's writes: schema_migrations_meta
        // refuses keys it doesn't classify.
        tx.execute_batch("CREATE TABLE review_probe(i INTEGER)")
            .unwrap();
        tx.commit().unwrap();
    });
    let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let writer = {
        let done = done.clone();
        let path = path.clone();
        std::thread::spawn(move || {
            let db = ContextDb::open(&path).unwrap();
            let (mut writes, mut busy, mut slowest) = (0usize, 0usize, 0f64);
            while !done.load(std::sync::atomic::Ordering::SeqCst) {
                let started = std::time::Instant::now();
                let result = db.with_connection(|conn| {
                    conn.execute("INSERT INTO review_probe(i) VALUES (?1)", [writes as i64])
                });
                slowest = slowest.max(started.elapsed().as_secs_f64());
                writes += 1;
                if let Err(error) = result {
                    assert_eq!(
                        error.sqlite_error_code(),
                        Some(rusqlite::ErrorCode::DatabaseBusy),
                        "{error}"
                    );
                    busy += 1;
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            (writes, busy, slowest)
        })
    };
    std::thread::sleep(std::time::Duration::from_millis(50));
    let started = std::time::Instant::now();
    crate::upkeep::cjk_reindex::run(&path).unwrap();
    let walked = started.elapsed().as_secs_f64();
    done.store(true, std::sync::atomic::Ordering::SeqCst);
    let (writes, busy, slowest) = writer.join().unwrap();
    db.with_connection(|conn| integrity(conn));
    (walked, writes, busy, slowest)
}

#[test]
#[ignore = "measures foreground writer contention on a large synthetic fixture"]
fn review_cjk_117_walk_never_starves_foreground_writers() {
    let mut report = Vec::new();
    for (name, rows, body) in [
        (
            "non-CJK (Turkish) rows",
            200_000,
            Box::new(|id: i64| {
                format!("{id}: Değişiklikleri gözden geçirdim; testler çalıştı ve sonuçlar kaydedildi. {}", "Ayrıntılar aşağıda. ".repeat(10))
            }) as Box<dyn Fn(i64) -> String>,
        ),
        (
            "CJK-heavy rows",
            5_000,
            Box::new(|id: i64| {
                format!(
                    "{id} {}",
                    "这是一段很长的中文说明，包含很多汉字。".repeat(100)
                )
            }) as Box<dyn Fn(i64) -> String>,
        ),
    ] {
        let (walked, writes, busy, slowest) = walk_against_foreground(rows, body);
        let line = format!(
            "{name}: {rows} rows walked in {walked:.2} s ({:.0} rows/s); foreground writes {writes}, busy failures {busy}, slowest {:.0} ms",
            rows as f64 / walked,
            slowest * 1000.0
        );
        eprintln!("{line}");
        report.push((line, busy));
    }
    assert!(report.iter().all(|(_, busy)| *busy == 0), "{report:#?}");
}

#[test]
fn review_cjk_117_rollback_leaves_no_planner_table_behind() {
    // The base schema creates sqlite_stat1, but a store that has never been
    // analyzed has no sqlite_stat4. Neither migration nor rollback needs it.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mc.db");
    let conn = store_116(&path);
    put(&conn, 1, "zebra café");
    let before = schema(&conn);
    drop(conn);
    let migrated = ContextDb::open(&path).unwrap();
    migrated.with_connection(|conn| {
        assert!(schema(conn).iter().all(|(name, _)| name != "sqlite_stat4"));
    });
    drop(migrated);
    crate::context_db::rollback_context_123(&path).unwrap();
    crate::context_db::rollback_context_122(&path).unwrap();
    crate::context_db::rollback_context_121(&path).unwrap();
    crate::context_db::rollback_context_120(&path).unwrap();
    crate::context_db::rollback_context_119(&path).unwrap();
    crate::context_db::rollback_context_118(&path).unwrap();
    cjk_117::rollback_context_117(&path).unwrap();
    let restored = Connection::open(&path).unwrap();
    let after = schema(&restored);
    let added: Vec<_> = after.iter().filter(|row| !before.contains(row)).collect();
    assert!(
        added.is_empty(),
        "left behind by 117 and its rollback: {added:?}"
    );
}

#[test]
fn cjk_migration_rejects_an_unregistered_connection() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mc.db");
    drop(store_116(&path));
    let mut raw = Connection::open(&path).unwrap();
    let error = super::upgrade(&mut raw, KEEPER_VERSION).unwrap_err();
    assert!(error.contains("no such function: mc_cjk_split"), "{error}");
    assert_eq!(super::live_schema_version(&raw).unwrap(), KEEPER_VERSION);
}
