//! Durable copies, cursors and evidence for the shared-memory reader.

use rusqlite::Transaction;

pub(crate) const VERSION: i64 = 127;

pub(super) fn upgrade(tx: &Transaction<'_>) -> rusqlite::Result<()> {
    tx.execute_batch(
        "CREATE TABLE shared_rows (
            id TEXT NOT NULL PRIMARY KEY,
            shared_rank BLOB,
            shared_body BLOB,
            credit_number INTEGER,
            credit_file TEXT,
            private_rank BLOB,
            private_body BLOB,
            oversize_rank BLOB,
            received_rank BLOB,
            undisplayed_rank BLOB,
            undisplayed_build TEXT,
            changed INTEGER NOT NULL,
            CHECK ((shared_rank IS NULL) = (shared_body IS NULL)),
            CHECK ((private_rank IS NULL) = (private_body IS NULL)),
            CHECK (credit_number IS NULL OR credit_file IS NULL)
         );
          CREATE INDEX shared_rows_pending ON shared_rows(id, shared_rank)
            WHERE shared_rank IS NOT NULL AND credit_number IS NULL AND credit_file IS NULL;
         CREATE INDEX shared_rows_exportable ON shared_rows(id) WHERE shared_rank IS NOT NULL;
         CREATE INDEX shared_rows_private ON shared_rows(id) WHERE private_rank IS NOT NULL;
          CREATE INDEX shared_rows_undisplayed ON shared_rows(id) WHERE undisplayed_rank IS NOT NULL;

         CREATE TABLE shared_state (
            singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
            body BLOB,
            change_counter INTEGER NOT NULL
         );
         CREATE TABLE shared_receipts (
            sequence INTEGER PRIMARY KEY,
            digest TEXT NOT NULL UNIQUE
         );
         CREATE TABLE shared_carried (
            digest TEXT NOT NULL PRIMARY KEY,
            message_id TEXT NOT NULL,
            number INTEGER NOT NULL,
            body BLOB NOT NULL,
            since INTEGER NOT NULL,
            extra BLOB NOT NULL,
            opened INTEGER NOT NULL,
            credit_number INTEGER,
            credit_file TEXT,
            CHECK (credit_number IS NULL OR credit_file IS NULL)
         );
         CREATE INDEX shared_carried_unopened ON shared_carried(digest) WHERE opened = 0;
         CREATE INDEX shared_carried_pending ON shared_carried(digest)
            WHERE opened = 0 AND credit_number IS NULL AND credit_file IS NULL;
         CREATE INDEX shared_carried_opened_file ON shared_carried(credit_file) WHERE opened = 1;

         CREATE TABLE shared_mailbox_log (
            kind INTEGER NOT NULL CHECK (kind IN (0, 1)),
            number INTEGER NOT NULL,
            bytes INTEGER NOT NULL,
            key_epoch INTEGER,
            PRIMARY KEY (kind, number)
          ) WITHOUT ROWID;

         CREATE TABLE shared_changes (
            sequence INTEGER PRIMARY KEY,
            global_id TEXT NOT NULL,
            row_kind TEXT NOT NULL,
            local_id INTEGER NOT NULL,
            revision INTEGER NOT NULL,
            change TEXT NOT NULL,
            actor TEXT,
            run_id INTEGER,
            lease_created INTEGER,
            lease_number INTEGER,
            noted_at INTEGER NOT NULL
         );
          CREATE INDEX shared_changes_row ON shared_changes(global_id, sequence);

          CREATE TABLE shared_change_over (
             singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
             stage TEXT NOT NULL CHECK (stage IN ('converting', 'done')),
             last_seq INTEGER NOT NULL,
             gap INTEGER NOT NULL,
             phase INTEGER NOT NULL,
             local_after INTEGER,
             global_after TEXT,
             memory_end INTEGER,
             observation_end INTEGER,
             primer_end INTEGER,
             global_end TEXT,
             conversion_id TEXT NOT NULL,
             proof_id TEXT,
             proof_schema INTEGER
          );
          CREATE TABLE shared_conversion_skipped (
             id TEXT NOT NULL PRIMARY KEY,
             reason TEXT NOT NULL
          ) WITHOUT ROWID;",
    )
}

/// Remove the new tables for a fixture that needs to start on an older schema.
/// An actual rollback to an older binary leaves the tables intact.
#[cfg(any(test, feature = "test-support"))]
pub fn rewind_127_for_tests(path: &std::path::Path) {
    let found = super::live_schema_version(&rusqlite::Connection::open(path).unwrap()).unwrap();
    if found == super::summary_words_128::VERSION {
        super::summary_words_128::rollback_context_128(path).unwrap();
    }
    let mut conn = rusqlite::Connection::open(path).unwrap();
    let tx = conn.transaction().unwrap();
    if super::live_schema_version(&tx).unwrap() < VERSION {
        return;
    }
    assert_eq!(super::live_schema_version(&tx).unwrap(), VERSION);
    crate::shared_changes::remove(&tx).unwrap();
    tx.execute_batch(
        "DROP TABLE shared_conversion_skipped;
         DROP TABLE shared_change_over;
         DROP TABLE shared_changes;
         DROP TABLE shared_mailbox_log;
         DROP TABLE shared_carried;
         DROP TABLE shared_receipts;
         DROP TABLE shared_state;
         DROP TABLE shared_rows;
         DELETE FROM schema_migrations WHERE version=127;",
    )
    .unwrap();
    tx.commit().unwrap();
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use rusqlite::{Connection, DropBehavior, TransactionBehavior};

    use super::*;
    use crate::{
        context_db::{FRESH_SCHEMA, PLUGIN_SCHEMA_VERSION},
        context_migrations::{live_schema_version, upgrade_through},
        schema_compat::{self, Compatibility},
    };

    fn seed_126(path: &Path, with_rows: bool) -> Connection {
        let mut old = Connection::open(path).unwrap();
        crate::cjk::register(&old).unwrap();
        old.execute_batch(&FRESH_SCHEMA.replace(":applied_at", "0"))
            .unwrap();
        assert_eq!(
            upgrade_through(&mut old, i64::from(PLUGIN_SCHEMA_VERSION), 126).unwrap(),
            126
        );
        if with_rows {
            old.execute_batch(
                "INSERT INTO attribution_facts(fact_id,body,recorded_at_ms) VALUES ('old','{}',1);
                 INSERT INTO side_chat_releases(runner,harness,session,enqueued_at_ms,next_attempt_at_ms)
                 VALUES ('runner','harness','chat',2,3);",
            ).unwrap();
        }
        old
    }

    fn verify(conn: &Connection, with_rows: bool) {
        assert_eq!(live_schema_version(conn).unwrap(), VERSION);
        assert_eq!(
            conn.query_row(
                "SELECT count(*) FROM schema_migrations WHERE version=127",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            1
        );
        for table in [
            "shared_rows",
            "shared_state",
            "shared_carried",
            "shared_receipts",
            "shared_mailbox_log",
            "shared_changes",
        ] {
            assert_eq!(
                conn.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r
                    .get::<_, i64>(0))
                    .unwrap(),
                0
            );
        }
        for table in ["attribution_facts", "side_chat_releases"] {
            assert_eq!(
                conn.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r
                    .get::<_, i64>(0))
                    .unwrap(),
                i64::from(with_rows)
            );
        }
    }

    #[test]
    fn migration_127_is_additive_on_empty_and_populated_126_after_two_opens() {
        for with_rows in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("mc.db");
            drop(seed_126(&path, with_rows));
            for _ in 0..2 {
                let mut conn = crate::context_db::open_connection(
                    &path,
                    rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE,
                )
                .unwrap();
                let found = live_schema_version(&conn).unwrap();
                upgrade_through(&mut conn, found, VERSION as u32).unwrap();
                verify(&conn, with_rows);
            }
            let old = Connection::open(&path).unwrap();
            assert_eq!(
                schema_compat::compare_for_start(&old, schema_compat::CONTEXT, VERSION, 126)
                    .unwrap(),
                Compatibility::AheadUsable
            );
            old.execute("INSERT INTO attribution_facts(fact_id,body,recorded_at_ms) VALUES ('another','{}',9)", []).unwrap();
        }
    }

    #[test]
    fn migration_127_uncommitted_schema_and_version_disappear_on_close() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mc.db");
        let mut old = seed_126(&path, true);
        let mut tx = old
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .unwrap();
        upgrade(&tx).unwrap();
        tx.execute("INSERT INTO schema_migrations(version,description,applied_at) VALUES (127, 'sharing', 10)", []).unwrap();
        tx.set_drop_behavior(DropBehavior::Ignore);
        drop(tx);
        drop(old);

        let old = Connection::open(&path).unwrap();
        assert_eq!(live_schema_version(&old).unwrap(), 126);
        assert!(!old
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name LIKE 'shared_%')",
                [],
                |r| r.get::<_, bool>(0)
            )
            .unwrap());
        let mut old = old;
        crate::cjk::register(&old).unwrap();
        upgrade_through(&mut old, 126, VERSION as u32).unwrap();
        verify(&old, true);
    }

    #[test]
    #[ignore = "measures the additive step on a realistic synthetic store"]
    fn migration_127_on_63000_memories_leaves_the_store_usable_for_126() {
        use std::{fs, time::Instant};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mc.db");
        let mut old = seed_126(&path, false);
        old.execute_batch(
            "BEGIN IMMEDIATE;
             INSERT INTO replica_applying VALUES(1);
             WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<63000)
               INSERT INTO memories(id,global_id,content,normalized_hash,level,owner_id,category,
                                    origin_category,importance,first_seen_at,last_seen_at,created_at,updated_at,status)
               SELECT i,printf('legacy.m%06d',i), 'An invented rule about a project ' || lower(hex(randomblob(700))),
                      printf('hash:%d',i),'global','global','swe:architecture','ARCHITECTURE',10,1,1,1,1,'active' FROM n;
             INSERT INTO replica_ids(kind,global_id,local_id,revision,seq)
               SELECT 'memory',global_id,id,1,id FROM memories;
             DELETE FROM replica_applying;
             COMMIT;",
        ).unwrap();
        let before = fs::metadata(&path).unwrap().len();
        let start = Instant::now();
        assert_eq!(
            upgrade_through(&mut old, i64::from(PLUGIN_SCHEMA_VERSION), VERSION as u32).unwrap(),
            VERSION
        );
        let elapsed = start.elapsed();
        let after = fs::metadata(&path).unwrap().len();
        verify(&old, false);
        assert_eq!(
            schema_compat::compare_for_start(&old, schema_compat::CONTEXT, VERSION, 126).unwrap(),
            Compatibility::AheadUsable
        );
        old.execute("UPDATE memories SET importance = 55 WHERE id = 63000", [])
            .unwrap();
        assert_eq!(
            old.query_row(
                "SELECT count(*) FROM replica_outbox WHERE kind = 'memory' AND local_id = 63000",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            1
        );
        assert_eq!(
            old.query_row("SELECT count(*) FROM memories", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            63_000
        );
        eprintln!("migration 127: 63,000 synthetic legacy rows, {before} bytes before, {after} bytes after, additive step {elapsed:?}; 126 fence and legacy write succeeded");
    }
}
