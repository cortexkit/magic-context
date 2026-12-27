use super::*;
use crate::context_db::ContextDb;
use crate::memory_writes::{get_memory, save, Writer};
use rusqlite::Transaction;

pub const WRITER: Writer<'static> = Writer {
    harness: "broca",
    session: "restore-session",
    project: "dir:restore-project",
    authority: None,
    line: None,
};

pub fn owner() -> person::OwnerRef {
    person::OwnerRef {
        level: "project".into(),
        owner_id: WRITER.project.into(),
    }
}

pub fn memory(conn: &mut Connection, content: &str) -> i64 {
    save(conn, &WRITER, "CONSTRAINTS", content)
        .unwrap()
        .memory_id
        .unwrap()
}

pub fn target(conn: &Connection, id: i64) -> person::Target {
    person::Target {
        id,
        revision: get_memory(conn, id).unwrap().unwrap().revision,
    }
}

pub fn test_store(dir: &tempfile::TempDir) -> Connection {
    let path = dir.path().join("context.db");
    drop(ContextDb::create_for_tests(&path).unwrap());
    open_test_connection(path)
}

pub fn reopen(conn: Connection, dir: &tempfile::TempDir) -> Connection {
    conn.close().unwrap();
    open_test_connection(dir.path().join("context.db"))
}

fn open_test_connection(path: std::path::PathBuf) -> Connection {
    let conn =
        crate::sqlite_checkpoint::open_context(&path, rusqlite::OpenFlags::default()).unwrap();
    crate::memory_profile::visibility::install_sql(&conn).unwrap();
    conn
}

pub const KEEPER_RUN: i64 = 123;

// The keeper's writer is not needed to exercise undo: give the apps the
// same history and journal shape that the existing dreamer writers use.
pub fn keeper_change(
    conn: &mut Connection,
    ids: &[i64],
    operation: &str,
    survivor: Option<i64>,
    change: impl FnOnce(&Transaction, &str),
) -> String {
    let tx = crate::memory_writes::immediate(conn).unwrap();
    let snapshots = || {
        ids.iter()
            .map(|&id| Some(history_snapshot(&tx, id).unwrap().unwrap()))
            .collect::<Vec<_>>()
    };
    let key = format!("dream-run:{KEEPER_RUN}:keeper:0:{}", ids[0]);
    let before = snapshots();
    change(&tx, &key);
    for id in ids {
        tx.execute(
            "UPDATE memories SET revision = revision + 1 WHERE id = ?1",
            [id],
        )
        .unwrap();
    }
    let decision = record_history(
        &tx,
        &History {
            key: &key,
            project: WRITER.project,
            writer: "dreamer:keeper",
            operation,
            reason: "keeper test decision",
            now: now_ms(),
            before: &before,
            after: &snapshots(),
            source_ids: &ids[..1],
            survivor_id: survivor,
            evidence: json!({"kind": operation, "confidence": 95}),
        },
    )
    .unwrap();
    tx.execute(
        "INSERT INTO memory_journal(project_path, decision_key, operation, receipt_json,
                                    applied_at, before_json, after_json)
         VALUES (?1, ?2, ?3, '{}', ?4, ?5, ?5)",
        params![
            WRITER.project,
            key,
            format!("keeper_{operation}"),
            now_ms(),
            history_json(&decision)
        ],
    )
    .unwrap();
    tx.commit().unwrap();
    key
}

pub fn keeper_merge(conn: &mut Connection, source: i64, survivor: i64) {
    keeper_change(
        conn,
        &[source, survivor],
        "merge",
        Some(survivor),
        |tx, key| {
            tx.execute(
            "UPDATE memories SET status = 'archived', superseded_by_memory_id = ?2 WHERE id = ?1",
            [source, survivor],
        )
        .unwrap();
            tx.execute(
                "UPDATE memories SET merged_from = ?2 WHERE id = ?1",
                params![survivor, json!([source]).to_string()],
            )
            .unwrap();
            tx.execute(
                "INSERT INTO memory_successor_links VALUES (?1, ?2, ?3)",
                params![source, survivor, key],
            )
            .unwrap();
        },
    );
}
