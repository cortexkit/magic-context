use std::path::Path;

#[cfg(test)]
use super::cjk_117;
use super::{upgrade_through, Connection, KEEPER_VERSION, PLUGIN_SCHEMA_VERSION};
use crate::context_db::FRESH_SCHEMA;
use rusqlite::params;

pub const INDEXES: [&str; 4] = [
    "memories_fts",
    "primers_fts",
    "git_commits_fts",
    "message_history_fts",
];
pub const SAMPLES: [(&str, &str); 7] = [
    ("中文", "a中文b"),
    ("記憶", "永遠記憶之門"),
    ("かな", "ひらがなをつかうかなしい話"),
    ("カタカナ", "全角カタカナ文字"),
    ("학교", "go학교에서now"),
    ("中文", "甲中，文乙"),
    ("中", "保持中立"),
];

pub fn store_116(path: &Path) -> Connection {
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

pub fn put(conn: &Connection, id: i64, body: &str) {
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

pub fn ids(conn: &Connection, index: &str, query: &str) -> Vec<i64> {
    conn.prepare(&format!(
        "SELECT rowid FROM {index} WHERE {index} MATCH ?1 ORDER BY rank, rowid"
    ))
    .unwrap()
    .query_map([query], |r| r.get(0))
    .unwrap()
    .collect::<Result<_, _>>()
    .unwrap()
}

pub fn integrity(conn: &Connection) {
    for index in INDEXES {
        // Every index now owns its content, so FTS5 can compare postings
        // against the same text the writer indexed.
        conn.execute_batch(&format!(
            "INSERT INTO {index}({index}, rank) VALUES ('integrity-check', 1)"
        ))
        .unwrap_or_else(|error| panic!("{index}: {error}"));
    }
}

pub fn schema(conn: &Connection) -> Vec<(String, String)> {
    conn.prepare("SELECT name, sql FROM sqlite_schema WHERE sql IS NOT NULL ORDER BY name")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

// ---------------------------------------------------------------------------
// Review checks of schema 117. Each test marked `#[ignore]` asserts a property
// schema 117 does not yet have (its ignore reason names it) and fails on
// commit fd13c3e57e; run them with `--ignored` to see the failing case. The
// other tests pass and pin the round trip and the failed-migration rollback.

/// Every posting (term, document, column, token offset) an index holds, read
/// through a temporary `fts5vocab` table so external-content and contentful
/// indexes can be compared on what they actually index.
pub fn postings(conn: &Connection, index: &str) -> Vec<(String, i64, String, i64)> {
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

pub fn all_postings(conn: &Connection) -> Vec<Vec<(String, i64, String, i64)>> {
    INDEXES.iter().map(|index| postings(conn, index)).collect()
}

pub fn ranked(conn: &Connection, index: &str, query: &str) -> Vec<(i64, f64)> {
    conn.prepare(&format!(
        "SELECT rowid, bm25({index}) FROM {index} WHERE {index} MATCH ?1 ORDER BY rank, rowid"
    ))
    .unwrap()
    .query_map([query], |r| Ok((r.get(0)?, r.get(1)?)))
    .unwrap()
    .collect::<Result<_, _>>()
    .unwrap()
}

pub fn memory(conn: &Connection, id: i64, level: &str, body: &str) {
    conn.execute(
        "INSERT INTO memories(id, level, owner_id, category, origin_category, content,
           normalized_hash, first_seen_at, created_at, updated_at, last_seen_at, status, revision)
         VALUES (?1, ?2, 'p', 'swe:project-rules', 'PROJECT_RULES', ?3, ?1, 1, 1, 1, 1, 'active', 1)",
        params![id, level, body],
    )
    .unwrap();
}

pub fn history(conn: &Connection, id: i64, body: &str) {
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
pub fn mixed_116(path: &Path) -> Connection {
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

pub fn external_integrity(conn: &Connection) {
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

#[cfg(test)]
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

#[cfg(test)]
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
    let mut migrated = Connection::open(&path).unwrap();
    crate::cjk::register(&migrated).unwrap();
    super::upgrade_through(&mut migrated, KEEPER_VERSION, 125).unwrap();
    assert!(schema(&migrated)
        .iter()
        .all(|(name, _)| name != "sqlite_stat4"));
    drop(migrated);
    crate::context_db::rollback_context_125(&path).unwrap();
    crate::context_db::rollback_context_124(&path).unwrap();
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

#[cfg(test)]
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
