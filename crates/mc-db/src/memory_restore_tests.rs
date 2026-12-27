use super::*;
use crate::app_read::Change;
use crate::context_db::ContextDb;
use crate::memory_tool::{call, run};
use crate::memory_writes::{archive, get_memory, save, Writer};
use rusqlite::Transaction;

pub(crate) const WRITER: Writer<'static> = Writer {
    harness: "broca",
    session: "restore-session",
    project: "dir:restore-project",
    authority: None,
    line: None,
};

pub(crate) fn owner() -> person::OwnerRef {
    person::OwnerRef {
        level: "project".into(),
        owner_id: WRITER.project.into(),
    }
}

pub(crate) fn memory(conn: &mut Connection, content: &str) -> i64 {
    save(conn, &WRITER, "CONSTRAINTS", content)
        .unwrap()
        .memory_id
        .unwrap()
}

pub(crate) fn target(conn: &Connection, id: i64) -> person::Target {
    person::Target {
        id,
        revision: get_memory(conn, id).unwrap().unwrap().revision,
    }
}

pub(crate) fn test_store(dir: &tempfile::TempDir) -> Connection {
    let path = dir.path().join("context.db");
    drop(ContextDb::create_for_tests(&path).unwrap());
    open_test_connection(path)
}

pub(crate) fn reopen(conn: Connection, dir: &tempfile::TempDir) -> Connection {
    conn.close().unwrap();
    open_test_connection(dir.path().join("context.db"))
}

fn open_test_connection(path: std::path::PathBuf) -> Connection {
    let conn =
        crate::sqlite_checkpoint::open_context(&path, rusqlite::OpenFlags::default()).unwrap();
    crate::memory_profile::visibility::install_sql(&conn).unwrap();
    conn
}

pub(crate) const KEEPER_RUN: i64 = 123;

// The keeper's writer is not needed to exercise undo: give the apps the
// same history and journal shape that the existing dreamer writers use.
pub(crate) fn keeper_change(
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

pub(crate) fn keeper_merge(conn: &mut Connection, source: i64, survivor: i64) {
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

fn archive_through_tool(conn: &mut Connection, id: i64) {
    run(conn, &WRITER, &json!({"action": "archive", "ids": [id]})).unwrap();
}

fn restore_through_tool(conn: &mut Connection, ids: Value) -> Result<String, String> {
    run(
        conn,
        &WRITER,
        &json!({"action": "restore", "category": "CONSTRAINTS", "content": "", "ids": ids}),
    )
}

#[test]
fn keeper_archive_at_revision_eight_restores_at_nine_with_evidence_and_history() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = test_store(&dir);
    let id = memory(&mut conn, "Retain the original headers");
    conn.execute(
        "UPDATE memories SET revision = 7, metadata_json = '{\"label\":\"keep\"}' WHERE id = ?1",
        [id],
    )
    .unwrap();
    keeper_change(&mut conn, &[id], "retire", None, |tx, _| {
        archive(
            tx,
            &get_memory(tx, id).unwrap().unwrap(),
            Some("older instruction"),
        )
        .unwrap();
    });
    conn.execute(
        "INSERT INTO memory_clause_evidence VALUES (?1, 8, 0, 'clause-hash', '[\"recorded evidence\"]')",
        [id],
    )
    .unwrap();
    let mut conn = reopen(conn, &dir);
    let before = history_snapshot(&conn, id).unwrap().unwrap();
    assert_eq!(before["revision"], 8);
    let reply = call(
        &mut conn,
        &WRITER,
        &json!({"action":"restore", "content":"", "category":"CONSTRAINTS", "ids":[id, 8]}),
        None,
    )
    .unwrap();
    assert_eq!(reply.text, format!("Restored memory [ID: {id}]."));
    assert_eq!(
        reply.changed,
        vec![Change::project_memories(WRITER.project)]
    );
    let after = history_snapshot(&conn, id).unwrap().unwrap();
    let mut expected = before.clone();
    expected["status"] = json!("active");
    expected["revision"] = json!(9);
    expected["updatedAt"] = after["updatedAt"].clone();
    assert_eq!(after, expected);
    let evidence: (String, String) = conn.query_row(
        "SELECT text_hash, evidence_json FROM memory_clause_evidence WHERE memory_id = ?1 AND revision = 9 AND clause_ordinal = 0",
        [id], |row| Ok((row.get(0)?, row.get(1)?)),
    ).unwrap();
    assert_eq!(
        evidence,
        ("clause-hash".into(), "[\"recorded evidence\"]".into())
    );
    let entry = person::entry(&conn, id, 9).unwrap().unwrap();
    assert_eq!(entry.before, Some(before));
    assert_eq!(entry.after, after);
    let decision: String = conn.query_row(
        "SELECT j.after_json FROM memory_journal j JOIN memory_decision_receipts r USING (decision_key)
          WHERE j.decision_key = ?1 AND j.operation = 'ctx_memory_restore'", [entry.key], |row| row.get(0),
    ).unwrap();
    let decision: Value = serde_json::from_str(&decision).unwrap();
    assert_eq!(decision["writer"], "ctx_memory");
    assert_eq!(decision["operation"], "restore");
}

#[test]
fn agent_archive_can_restore_a_permanent_memory_without_a_revision_argument() {
    let mut conn = ContextDb::fresh_in_memory();
    let id = memory(&mut conn, "A permanent rule");
    conn.execute(
        "UPDATE memories SET status = 'permanent' WHERE id = ?1",
        [id],
    )
    .unwrap();
    archive_through_tool(&mut conn, id);
    restore_through_tool(&mut conn, json!([id])).unwrap();
    let restored = get_memory(&conn, id).unwrap().unwrap();
    assert_eq!(
        (restored.status.as_str(), restored.revision),
        ("permanent", 3)
    );
}

#[test]
fn restoring_a_keeper_merge_source_clears_its_link_without_editing_the_survivor() {
    let mut conn = ContextDb::fresh_in_memory();
    let source = memory(&mut conn, "Source of merge");
    let survivor = memory(&mut conn, "Survivor of merge");
    keeper_merge(&mut conn, source, survivor);
    let before = get_memory(&conn, survivor).unwrap().unwrap();
    assert_eq!(before.merged_from, Some(json!([source]).to_string()));
    restore_through_tool(&mut conn, json!([source, 2])).unwrap();
    let restored = get_memory(&conn, source).unwrap().unwrap();
    assert_eq!(
        (restored.status.as_str(), restored.superseded_by_memory_id),
        ("active", None)
    );
    assert_eq!(get_memory(&conn, survivor).unwrap().unwrap(), before);
    let links: i64 = conn
        .query_row(
            "SELECT count(*) FROM memory_successor_links WHERE source_id = ?1",
            [source],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(links, 0);
}

fn assert_refusal(conn: &mut Connection, id: i64, ids: Value, reason: &str) {
    let before = get_memory(conn, id).unwrap().unwrap();
    let writes =
        |conn: &Connection| {
            conn.query_row(
            "SELECT (SELECT count(*) FROM memory_history), (SELECT count(*) FROM memory_journal),
                    (SELECT count(*) FROM memory_decision_receipts)", [],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?, row.get::<_, i64>(2)?)),
        ).unwrap()
        };
    let counts = writes(conn);
    assert_eq!(
        restore_through_tool(conn, ids).unwrap_err(),
        format!("Error: Cannot restore memory [ID: {id}]: {reason}.")
    );
    assert_eq!(get_memory(conn, id).unwrap().unwrap(), before);
    assert_eq!(writes(conn), counts);
}

#[test]
fn refuses_person_archive_unknown_writer_and_unrecorded_archive_after_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = test_store(&dir);
    let person_id = memory(&mut conn, "Archived through the apps");
    let person_target = target(&conn, person_id);
    person::set_status(
        &mut conn,
        &owner(),
        &[person_target],
        person::Status::Archive,
    )
    .unwrap();

    let unknown = memory(&mut conn, "Archived by an unsupported writer");
    let key = keeper_change(&mut conn, &[unknown], "retire", None, |tx, _| {
        archive(tx, &get_memory(tx, unknown).unwrap().unwrap(), None).unwrap();
    });
    conn.execute("UPDATE memory_journal SET after_json = json_set(after_json, '$.writer', 'historian') WHERE decision_key = ?1", [key]).unwrap();

    let unrecorded = memory(&mut conn, "Archived without any history");
    conn.execute(
        "UPDATE memories SET status = 'archived', revision = 2 WHERE id = ?1",
        [unrecorded],
    )
    .unwrap();
    let check = |conn: &mut Connection| {
        assert_refusal(
            conn,
            person_id,
            json!([person_id]),
            "a person archived this memory",
        );
        assert_refusal(
            conn,
            unknown,
            json!([unknown]),
            "no record of who archived it",
        );
        assert_refusal(
            conn,
            unrecorded,
            json!([unrecorded]),
            "no record of who archived it",
        );
    };
    check(&mut conn);
    check(&mut reopen(conn, &dir));
}

#[test]
fn an_older_keeper_archive_cannot_authorize_a_new_archive_with_no_journal_decision() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = test_store(&dir);
    let id = memory(&mut conn, "A memory with two archives");
    keeper_change(&mut conn, &[id], "retire", None, |tx, _| {
        archive(tx, &get_memory(tx, id).unwrap().unwrap(), None).unwrap();
    });
    restore_through_tool(&mut conn, json!([id, 2])).unwrap();
    archive_through_tool(&mut conn, id);
    let missing = person::entry(&conn, id, 4).unwrap().unwrap();
    conn.execute(
        "DELETE FROM memory_journal WHERE decision_key = ?1",
        [missing.key],
    )
    .unwrap();
    assert_refusal(
        &mut conn,
        id,
        json!([id, 4]),
        "no record of who archived it",
    );
    assert_refusal(
        &mut reopen(conn, &dir),
        id,
        json!([id]),
        "no record of who archived it",
    );
}

#[test]
fn refuses_a_normalized_live_duplicate_and_a_stale_archived_revision() {
    let mut conn = ContextDb::fresh_in_memory();
    let id = memory(&mut conn, "Keep the original headers");
    archive_through_tool(&mut conn, id);
    let duplicate = memory(&mut conn, "A second memory to edit");
    run(
        &mut conn,
        &WRITER,
        &json!({"action":"update", "ids":[duplicate], "content":"KEEP  the original headers"}),
    )
    .unwrap();
    assert_refusal(
        &mut conn,
        id,
        json!([id, 2]),
        &format!("the same text is live as ID {duplicate}"),
    );
    conn.execute("UPDATE memories SET sensitive=1 WHERE id=?1", [duplicate])
        .unwrap();
    assert_refusal(&mut conn, id, json!([id, 2]), "this text is already stored");
    conn.execute("UPDATE memories SET sensitive=0 WHERE id=?1", [duplicate])
        .unwrap();
    archive_through_tool(&mut conn, duplicate);
    restore_through_tool(&mut conn, json!([id, 2])).unwrap();
    run(
        &mut conn,
        &WRITER,
        &json!({"action":"update", "ids":[id], "content":"Keep the updated headers"}),
    )
    .unwrap();
    archive_through_tool(&mut conn, id);
    assert_eq!(target(&conn, id).revision, 5);
    assert_refusal(
        &mut conn,
        id,
        json!([id, 2]),
        "the archived revision differs",
    );
    restore_through_tool(&mut conn, json!([id, 5])).unwrap();
}

/// A memory on a computer that shares memories, archived as a released version
/// did it: the change came before the raise, so the store raised the revision
/// for each. The store has 3, and that version's nightly list says 2. Returns
/// a second, live memory too.
fn archived_counted_twice(conn: &mut Connection, merge: bool) -> (i64, i64) {
    let id = memory(conn, "Archived by an older version");
    let survivor = memory(conn, "The memory it was merged into");
    crate::replica::test_support::mark_sent(conn);
    if merge {
        keeper_merge(conn, id, survivor);
    } else {
        keeper_change(conn, &[id], "retire", None, |tx, _| {
            archive(tx, &get_memory(tx, id).unwrap().unwrap(), None).unwrap();
        });
    }
    let archived = get_memory(conn, id).unwrap().unwrap();
    assert_eq!(
        (archived.status.as_str(), archived.revision),
        ("archived", 3)
    );
    (id, survivor)
}

#[test]
fn the_number_in_an_older_versions_list_restores_a_retired_and_a_merged_memory() {
    for merge in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = test_store(&dir);
        let (id, _) = archived_counted_twice(&mut conn, merge);
        restore_through_tool(&mut conn, json!([id, 2])).unwrap();
        let restored = get_memory(&conn, id).unwrap().unwrap();
        assert_eq!(restored.status, "active", "merge: {merge}");
        assert_eq!(restored.superseded_by_memory_id, None, "merge: {merge}");
    }
}

#[test]
fn an_older_lists_number_is_refused_once_the_memory_has_another_revision() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = test_store(&dir);
    let (id, _) = archived_counted_twice(&mut conn, false);
    // No history row tells of this change.
    conn.execute("UPDATE memories SET revision = 4 WHERE id = ?1", [id])
        .unwrap();
    assert_refusal(
        &mut conn,
        id,
        json!([id, 2]),
        "the archived revision differs",
    );
}

#[test]
fn an_older_lists_number_is_refused_when_the_last_change_did_not_archive_the_memory() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = test_store(&dir);
    let (id, live) = archived_counted_twice(&mut conn, false);
    // This change is counted twice as well, so the number fits it too.
    crate::replica::test_support::mark_sent(&conn);
    keeper_change(&mut conn, &[live, id], "rewrite", None, |tx, _| {
        tx.execute("UPDATE memories SET importance = 10 WHERE id = ?1", [id])
            .unwrap();
    });
    let last = person::entry(&conn, id, 5).unwrap().unwrap();
    assert_eq!(last.before.unwrap()["revision"], 3);
    assert_refusal(
        &mut conn,
        id,
        json!([id, 4]),
        "the archived revision differs",
    );
}

#[test]
fn only_the_number_one_above_the_revision_before_the_archiving_is_taken_from_an_older_list() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = test_store(&dir);
    let (id, _) = archived_counted_twice(&mut conn, false);
    for other in [1, 4] {
        assert_refusal(
            &mut conn,
            id,
            json!([id, other]),
            "the archived revision differs",
        );
    }
}

#[test]
fn restore_is_project_owned_and_rejects_bad_ids_or_live_rows() {
    let mut conn = ContextDb::fresh_in_memory();
    let id = memory(&mut conn, "The live project memory");
    assert_refusal(&mut conn, id, json!([id]), "the memory is not archived");
    archive_through_tool(&mut conn, id);
    let input =
        |ids| json!({"action":"restore", "category":"CONSTRAINTS", "content":"", "ids":ids});
    for bad in [
        json!([]),
        json!([0]),
        json!([id, 0]),
        json!([id, 2, 3]),
        json!([id, 2.5]),
    ] {
        assert!(run(&mut conn, &WRITER, &input(bad))
            .unwrap_err()
            .contains("must contain a positive integer memory ID"));
    }
    let other = Writer {
        project: "dir:other-project",
        ..WRITER
    };
    let refused = |conn: &mut Connection, writer| {
        assert_eq!(
            run(conn, writer, &input(json!([id, 2]))).unwrap_err(),
            format!("Error: Memory with ID {id} was not found.")
        );
    };
    refused(&mut conn, &other);
    conn.execute(
        "UPDATE memories SET level = 'workspace' WHERE id = ?1",
        [id],
    )
    .unwrap();
    refused(&mut conn, &WRITER);
    assert_eq!(get_memory(&conn, id).unwrap().unwrap().status, "archived");
}

/// Whether the session's `ctx_memory` list, which leaves out expired
/// memories, shows the memory.
fn listed(conn: &mut Connection, id: i64) -> bool {
    run(
        conn,
        &WRITER,
        &json!({"action": "list", "content": "", "category": "", "ids": []}),
    )
    .unwrap()
    .lines()
    .any(|line| line.starts_with(&format!("{id} | ")))
}

fn expires_at(conn: &Connection, id: i64) -> Option<i64> {
    conn.query_row(
        "SELECT expires_at FROM memories WHERE id = ?1",
        [id],
        |row| row.get(0),
    )
    .unwrap()
}

/// Archive the memory, then give it an expiry that has already passed.
fn archived_with_past_expiry(
    conn: &mut Connection,
    id: i64,
    archive: impl FnOnce(&mut Connection),
) {
    archive(conn);
    conn.execute("UPDATE memories SET expires_at = 1 WHERE id = ?1", [id])
        .unwrap();
    assert!(!listed(conn, id));
}

/// Undo the history entry that produced the memory's current revision, and
/// check the memory is archived again with its old expiry and hidden.
fn assert_undo_brings_back_the_expiry(conn: &mut Connection, id: i64) {
    let current = target(conn, id);
    let entry = person::entry(conn, id, current.revision).unwrap().unwrap();
    assert_eq!(entry.before.as_ref().unwrap()["expiresAt"], json!(1));
    assert_eq!(entry.after["expiresAt"], Value::Null);
    person::undo(conn, &owner(), current, &entry).unwrap();
    let undone = get_memory(conn, id).unwrap().unwrap();
    assert_eq!(undone.status, "archived");
    assert_eq!(expires_at(conn, id), Some(1));
    assert!(!listed(conn, id));
}

#[test]
fn a_ctx_memory_restore_clears_a_passed_expiry_and_undo_brings_it_back() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = test_store(&dir);
    let id = memory(&mut conn, "A rule whose expiry passed while archived");
    archived_with_past_expiry(&mut conn, id, |conn| archive_through_tool(conn, id));
    restore_through_tool(&mut conn, json!([id])).unwrap();
    let restored = get_memory(&conn, id).unwrap().unwrap();
    assert_eq!(restored.status, "active");
    assert_eq!(expires_at(&conn, id), None);
    assert!(listed(&mut conn, id));
    assert_undo_brings_back_the_expiry(&mut conn, id);
}

#[test]
fn a_person_restore_clears_a_passed_expiry_and_undo_brings_it_back() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = test_store(&dir);
    let id = memory(&mut conn, "A rule the person restores after expiry");
    archived_with_past_expiry(&mut conn, id, |conn| {
        let archived = target(conn, id);
        person::set_status(conn, &owner(), &[archived], person::Status::Archive).unwrap();
    });
    let archived = target(&conn, id);
    person::set_status(&mut conn, &owner(), &[archived], person::Status::Restore).unwrap();
    let restored = get_memory(&conn, id).unwrap().unwrap();
    assert_eq!(restored.status, "active");
    assert_eq!(expires_at(&conn, id), None);
    assert!(listed(&mut conn, id));
    assert_undo_brings_back_the_expiry(&mut conn, id);
}

/// A restore lifts the end the keeper gave a memory, whether it has passed or
/// is still ahead, so the condition that explained it goes too. A condition
/// that never set an end can still be ahead, and stays.
#[test]
fn a_restore_lifts_the_keepers_condition_with_the_end_it_set() {
    use crate::memory_writes::save_ended_tests::{keeper_ends, shown};
    let condition = "The new gateway ships";
    for by_person in [false, true] {
        for (date, named) in [(Some("2020-01-05"), 0), (Some("2090-05-01"), 0), (None, 2)] {
            let mut conn = ContextDb::fresh_in_memory();
            let id = memory(&mut conn, "Uploads are capped at 5 MB.");
            keeper_ends(&mut conn, id, condition, date);
            if by_person {
                for status in [person::Status::Archive, person::Status::Restore] {
                    let current = target(&conn, id);
                    person::set_status(&mut conn, &owner(), &[current], status).unwrap();
                }
            } else {
                archive_through_tool(&mut conn, id);
                restore_through_tool(&mut conn, json!([id])).unwrap();
            }
            assert_eq!(expires_at(&conn, id), None);
            let text = shown(&conn, WRITER.project, "uploads capped");
            assert_eq!(text.matches("Uploads are capped").count(), 2, "{text}");
            assert_eq!(
                text.matches(&format!("until: {condition}")).count(),
                named,
                "by the person: {by_person}, {date:?}: {text}"
            );
        }
    }
}
