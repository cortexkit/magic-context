use std::path::Path;

use rusqlite::{Connection, OpenFlags, Transaction, TransactionBehavior};

use super::{live_schema_version, open_rollback_store, KEEPER_VERSION};

pub(crate) const VERSION: i64 = 117;
pub(crate) const CURSOR: &str = "cjk_reindex";

const DROP_SMALL_INDEXES: &str = "DROP TRIGGER memories_ai;
    DROP TRIGGER memories_ad;
    DROP TRIGGER memories_au;
    DROP TRIGGER primers_ai;
    DROP TRIGGER primers_ad;
    DROP TRIGGER primers_au;
    DROP TABLE memories_fts;
    DROP TABLE primers_fts;";

// Recreating the FTS tables drops these two shadow-table statistics. Refresh
// them without changing the planner's statistics for any ordinary table.
const FTS_ANALYZE: &str = "ANALYZE primers_fts_config; ANALYZE primers_fts_data;";

pub(super) fn upgrade(tx: &Transaction<'_>) -> rusqlite::Result<()> {
    tx.execute_batch(DROP_SMALL_INDEXES)?;
    tx.execute_batch(
        "CREATE VIRTUAL TABLE memories_fts USING fts5(
             content, origin_category, tokenize='porter unicode61');
         INSERT INTO memories_fts(rowid, content, origin_category)
             SELECT id, mc_cjk_split(content), origin_category FROM memories WHERE level <> 'global';
         CREATE TRIGGER memories_ai AFTER INSERT ON memories WHEN new.level <> 'global' BEGIN
             INSERT INTO memories_fts(rowid, content, origin_category)
             VALUES (new.id, mc_cjk_split(new.content), new.origin_category);
         END;
         CREATE TRIGGER memories_ad AFTER DELETE ON memories WHEN old.level <> 'global' BEGIN
             DELETE FROM memories_fts WHERE rowid = old.id;
         END;
         CREATE TRIGGER memories_au AFTER UPDATE OF content, origin_category, level ON memories BEGIN
             DELETE FROM memories_fts WHERE rowid = old.id AND old.level <> 'global';
             INSERT INTO memories_fts(rowid, content, origin_category)
             SELECT new.id, mc_cjk_split(new.content), new.origin_category WHERE new.level <> 'global';
         END;

         CREATE VIRTUAL TABLE primers_fts USING fts5(
             question, answer, project_path UNINDEXED, tokenize='porter unicode61');
         INSERT INTO primers_fts(rowid, question, answer, project_path)
             SELECT id, mc_cjk_split(question), mc_cjk_split(answer), project_path FROM primers;
         CREATE TRIGGER primers_ai AFTER INSERT ON primers BEGIN
             INSERT INTO primers_fts(rowid, question, answer, project_path)
             VALUES (new.id, mc_cjk_split(new.question), mc_cjk_split(new.answer), new.project_path);
         END;
         CREATE TRIGGER primers_ad AFTER DELETE ON primers BEGIN
             DELETE FROM primers_fts WHERE rowid = old.id;
         END;
         CREATE TRIGGER primers_au AFTER UPDATE OF question, answer, project_path ON primers BEGIN
             DELETE FROM primers_fts WHERE rowid = old.id;
             INSERT INTO primers_fts(rowid, question, answer, project_path)
             VALUES (new.id, mc_cjk_split(new.question), mc_cjk_split(new.answer), new.project_path);
         END;

         UPDATE git_commits_fts SET message = mc_cjk_split(message)
             WHERE message <> mc_cjk_split(message);",
    )?;
    tx.execute_batch(FTS_ANALYZE)?;
    replace_commit_write_triggers(tx, "mc_cjk_split(NEW.message)")?;
    tx.execute(
        "INSERT INTO schema_migrations_meta(key, value) VALUES (?1, '0')",
        [CURSOR],
    )?;
    Ok(())
}

fn replace_commit_write_triggers(conn: &Connection, message: &str) -> rusqlite::Result<()> {
    conn.execute_batch(&format!(
        "DROP TRIGGER git_commits_fts_insert;
         DROP TRIGGER git_commits_fts_update;
         CREATE TRIGGER git_commits_fts_insert AFTER INSERT ON git_commits BEGIN
             DELETE FROM git_commits_fts WHERE rowid IN (
                 SELECT fts_rowid FROM git_commit_fts_rowid_map
                  WHERE project_path = NEW.project_path AND sha = NEW.sha
             );
             DELETE FROM git_commit_fts_rowid_map
              WHERE project_path = NEW.project_path AND sha = NEW.sha;
             INSERT INTO git_commits_fts (sha, project_path, message)
             VALUES (NEW.sha, NEW.project_path, {message});
             INSERT INTO git_commit_fts_rowid_map (fts_rowid, project_path, sha)
             VALUES (last_insert_rowid(), NEW.project_path, NEW.sha);
         END;
         CREATE TRIGGER git_commits_fts_update
             AFTER UPDATE OF message, project_path, sha ON git_commits BEGIN
             DELETE FROM git_commits_fts WHERE rowid IN (
                 SELECT fts_rowid FROM git_commit_fts_rowid_map
                  WHERE project_path = OLD.project_path AND sha = OLD.sha
             );
             DELETE FROM git_commit_fts_rowid_map
              WHERE project_path = OLD.project_path AND sha = OLD.sha;
             INSERT INTO git_commits_fts (sha, project_path, message)
             VALUES (NEW.sha, NEW.project_path, {message});
             INSERT INTO git_commit_fts_rowid_map (fts_rowid, project_path, sha)
             VALUES (last_insert_rowid(), NEW.project_path, NEW.sha);
         END;"
    ))
}

/// Verify that the selected store is ready for an offline downgrade.
pub fn check_rollback_context_117(path: &Path) -> Result<(), String> {
    let mut conn = open_rollback_store(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let tx = conn.transaction().map_err(|error| error.to_string())?;
    check_rollback(&tx)
}

fn check_rollback(conn: &Connection) -> Result<(), String> {
    let found = live_schema_version(conn).map_err(|error| error.to_string())?;
    if found != VERSION {
        return Err(format!("expected schema version {VERSION}, found {found}"));
    }
    let has_parent: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM schema_migrations WHERE version = ?1)",
            [KEEPER_VERSION],
            |row| row.get(0),
        )
        .map_err(|error| error.to_string())?;
    if !has_parent {
        return Err("schema migration 116 is missing".into());
    }
    Ok(())
}

/// Downgrade to schema 116. Stop every program using the store first.
pub fn rollback_context_117(path: &Path) -> Result<(), String> {
    let _serving = crate::serving_lock::try_acquire(path)?;
    let mut conn = open_rollback_store(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|error| error.to_string())?;
    check_rollback(&tx)?;
    restore_indexes(&tx).map_err(|error| error.to_string())?;
    tx.commit().map_err(|error| error.to_string())
}

fn restore_indexes(tx: &Transaction<'_>) -> rusqlite::Result<()> {
    tx.execute_batch(DROP_SMALL_INDEXES)?;
    tx.execute_batch(
        "CREATE VIRTUAL TABLE memories_fts USING fts5(
             content,
             origin_category,
             content='memories',
             content_rowid='id',
             tokenize='porter unicode61'
         );
         INSERT INTO memories_fts(memories_fts) VALUES ('rebuild');
         -- Schema 116 indexed only non-global memories. FTS5 rebuild reads
         -- every row of the external table, so remove global postings again.
         INSERT INTO memories_fts(memories_fts, rowid, content, origin_category)
             SELECT 'delete', id, content, origin_category FROM memories WHERE level = 'global';
         CREATE TRIGGER memories_ai AFTER INSERT ON memories WHEN new.level <> 'global' BEGIN
             INSERT INTO memories_fts(rowid, content, origin_category)
             VALUES (new.id, new.content, new.origin_category);
         END;
         CREATE TRIGGER memories_ad AFTER DELETE ON memories WHEN old.level <> 'global' BEGIN
             INSERT INTO memories_fts(memories_fts, rowid, content, origin_category)
             VALUES ('delete', old.id, old.content, old.origin_category);
         END;
         CREATE TRIGGER memories_au AFTER UPDATE OF content, origin_category, level ON memories BEGIN
             INSERT INTO memories_fts(memories_fts, rowid, content, origin_category)
             SELECT 'delete', old.id, old.content, old.origin_category WHERE old.level <> 'global';
             INSERT INTO memories_fts(rowid, content, origin_category)
             SELECT new.id, new.content, new.origin_category WHERE new.level <> 'global';
         END;

         CREATE VIRTUAL TABLE primers_fts USING fts5(
      question,
      answer,
      project_path UNINDEXED,
      content='primers',
      content_rowid='id',
      tokenize='porter unicode61'
    );
         INSERT INTO primers_fts(primers_fts) VALUES ('rebuild');
         CREATE TRIGGER primers_ai AFTER INSERT ON primers BEGIN
      INSERT INTO primers_fts(rowid, question, answer, project_path)
      VALUES (new.id, new.question, new.answer, new.project_path);
    END;
         CREATE TRIGGER primers_ad AFTER DELETE ON primers BEGIN
      INSERT INTO primers_fts(primers_fts, rowid, question, answer, project_path)
      VALUES ('delete', old.id, old.question, old.answer, old.project_path);
    END;
         CREATE TRIGGER primers_au AFTER UPDATE OF question, answer, project_path ON primers BEGIN
           INSERT INTO primers_fts(primers_fts, rowid, question, answer, project_path)
           VALUES ('delete', old.id, old.question, old.answer, old.project_path);
           INSERT INTO primers_fts(rowid, question, answer, project_path)
           VALUES (new.id, new.question, new.answer, new.project_path);
         END;

         UPDATE git_commits_fts SET message = mc_cjk_original(message) WHERE instr(message, char(8291)) > 0;
         UPDATE message_history_fts SET content = mc_cjk_original(content) WHERE instr(content, char(8291)) > 0;",
    )?;
    tx.execute_batch(FTS_ANALYZE)?;
    replace_commit_write_triggers(tx, "NEW.message")?;
    tx.execute(
        "DELETE FROM schema_migrations_meta WHERE key = ?1",
        [CURSOR],
    )?;
    tx.execute(
        "DELETE FROM schema_migrations WHERE version = ?1",
        [VERSION],
    )?;
    Ok(())
}
