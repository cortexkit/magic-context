//! Each writer of the replicated tables produces exactly one outbox row per
//! changed row, and raises a sent row's revision once. Rows are first
//! marked sent ([`super::test_support::mark_sent`]) so a change has to
//! raise the revision, as it does on a computer that follows the hub.
//!
//! The writers here are the ones callable from outside their modules: the
//! memory tool, the person's commands and undo, the summary's recall
//! (`store_recall`, observations) and the read counters. The dreamer's
//! tasks, the summarizer's second turn and provisional scores, the primer
//! tasks, the legacy move and the agent-data import are covered next to
//! their own tests, with the same assertion.

use rusqlite::Connection;
use serde_json::json;

use super::test_support::{assert_captured, mark_sent, queued, revisions};
use crate::context_db::ContextDb;
use crate::memory_writes::person::{self, Edit, Status, Target};
use crate::memory_writes::Writer;

fn store() -> (tempfile::TempDir, ContextDb) {
    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    (dir, db)
}

fn writer() -> Writer<'static> {
    Writer {
        harness: "opencode",
        session: "s1",
        project: "pj-a",
        authority: None,
        line: None,
    }
}

fn tool(conn: &mut Connection, input: serde_json::Value) {
    crate::memory_tool::call(conn, &writer(), &input, Some(3)).unwrap();
}

fn id_of(conn: &Connection, content: &str) -> i64 {
    conn.query_row(
        "SELECT id FROM memories WHERE content = ?1",
        [content],
        |row| row.get(0),
    )
    .unwrap()
}

fn revision(conn: &Connection, id: i64) -> i64 {
    conn.query_row("SELECT revision FROM memories WHERE id = ?1", [id], |row| {
        row.get(0)
    })
    .unwrap()
}

fn assert_person_capture(conn: &Connection, id: i64, change: &str, base: i64, after: i64) {
    assert_eq!(queued(conn), [format!("memory:{id} {change}")]);
    assert_eq!(revision(conn, id), after);
    let captured = conn.query_row(
        "SELECT base_revision, revision FROM replica_outbox WHERE kind = 'memory' AND local_id = ?1 AND state = 'pending'",
        [id],
        |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
    ).unwrap();
    assert_eq!(captured, (base, after));
}

#[test]
fn the_memory_tool_queues_one_row_per_memory_it_writes() {
    let (_dir, db) = store();
    db.with_connection(|conn| {
        tool(conn, json!({"action": "write", "category": "NAMING", "content": "Call it the head."}));
        assert_eq!(queued(conn), ["memory:1 create"]);
        // Saving the same text again only counts a sighting: nothing to send.
        mark_sent(conn);
        tool(conn, json!({"action": "write", "category": "NAMING", "content": "Call it the head."}));
        assert!(queued(conn).is_empty());

        let before = revisions(conn);
        tool(conn, json!({"action": "update", "ids": [1], "content": "Call it the history head."}));
        assert_captured(conn, &before, &["memory:1 update"]);

        tool(conn, json!({"action": "write", "category": "NAMING", "content": "Call it the delta."}));
        tool(conn, json!({"action": "write", "category": "NAMING", "content": "Call it the tail."}));
        mark_sent(conn);
        let before = revisions(conn);
        tool(conn, json!({"action": "archive", "ids": [3], "reason": "gone"}));
        assert_captured(conn, &before, &["memory:3 archive"]);

        mark_sent(conn);
        let before = revisions(conn);
        tool(conn, json!({"action": "merge", "ids": [1, 2], "content": "Call it the history head and the delta."}));
        let survivor = id_of(conn, "Call it the history head and the delta.");
        assert_captured(
            conn,
            &before,
            &["memory:1 archive", "memory:2 archive", &format!("memory:{survivor} create")],
        );
        // A global write is an observation for the review.
        mark_sent(conn);
        tool(conn, json!({"action": "write", "level": "global", "category": "PREFERENCES", "content": "Prefers short answers."}));
        assert_eq!(queued(conn), ["observation:1 create"]);
    });
}

fn global_memory(conn: &Connection, content: &str) -> i64 {
    conn.execute(
        "INSERT INTO memories (level, owner_id, category, origin_category, content, normalized_hash,
             first_seen_at, created_at, updated_at, last_seen_at)
         VALUES ('global', 'self', 'mc:user-unsorted', 'USER_MEMORY', ?1, ?2, 1, 1, 1, 1)",
        rusqlite::params![content, crate::memory_writes::normalized_hash(content)],
    )
    .unwrap();
    conn.last_insert_rowid()
}

#[tokio::test]
async fn the_persons_commands_and_undo_queue_one_row_per_memory() {
    let (_dir, db) = store();
    let (owner, id, target) = db.with_connection(|conn| {
        let owner = person::global();
        let id = global_memory(conn, "Likes tea.");
        let target = |conn: &Connection| Target {
            id,
            revision: revision(conn, id),
        };

        mark_sent(conn);
        assert_eq!(revision(conn, id), 1);
        conn.execute(
            "INSERT INTO memory_clause_evidence(memory_id, revision, clause_ordinal, text_hash, evidence_json)
             VALUES (?1, 1, 0, 'old', '[]')",
            [id],
        ).unwrap();
        person::edit(
            conn,
            &owner,
            target(conn),
            &Edit {
                content: Some("Likes green tea.".into()),
                category: None,
                importance: Some(70),
            },
        )
        .unwrap();
        assert_person_capture(conn, id, "update", 1, 65_538);

        mark_sent(conn);
        let entry = person::entry(conn, id, revision(conn, id))
            .unwrap()
            .unwrap();
        person::undo(conn, &owner, target(conn), &entry).unwrap();
        assert_eq!(entry.before.unwrap()["revision"], 1);
        assert_person_capture(conn, id, "update", 65_538, 131_075);

        mark_sent(conn);
        person::set_status(conn, &owner, &[target(conn)], Status::Archive).unwrap();
        assert_person_capture(conn, id, "archive", 131_075, 196_612);

        mark_sent(conn);
        person::set_status(conn, &owner, &[target(conn)], Status::Restore).unwrap();
        assert_person_capture(conn, id, "restore", 196_612, 262_149);
        let carried: String = conn.query_row(
            "SELECT text_hash FROM memory_clause_evidence WHERE memory_id = ?1 AND revision = 262149",
            [id],
            |r| r.get(0),
        ).unwrap();
        assert_eq!(carried, "old");

        let row = crate::memory_writes::get_memory(conn, id).unwrap().unwrap();
        (owner, id, person::DeleteTarget::from(&row))
    });
    let rows = [target];
    let approval = crate::user_commands::delete_approval::approve_memories_for_test(
        &owner,
        &rows,
        "capture-delete",
    )
    .await;
    db.with_connection(|conn| {
        mark_sent(conn);
        let before = revisions(conn);
        person::delete(conn, &owner, &rows, approval, "capture-delete").unwrap();
        assert_captured(conn, &before, &[&format!("memory:{id} delete")]);
    });
}

#[test]
fn promoting_or_dismissing_an_observation_queues_the_memory_and_the_observation() {
    let (_dir, db) = store();
    db.with_connection(|conn| {
        conn.execute_batch(
            "INSERT INTO memory_observations (content, session_id, created_at) VALUES ('Likes tea.', 's1', 1);
             INSERT INTO memory_observations (content, session_id, created_at) VALUES ('Likes rain.', 's1', 1);",
        )
        .unwrap();
        mark_sent(conn);
        let before = revisions(conn);
        let memory = person::promote(conn, 1, ("mc:user-unsorted", "USER_MEMORY")).unwrap();
        assert_eq!(revision(conn, memory), 65_537);
        assert_captured(
            conn,
            &before,
            &[&format!("memory:{memory} create"), "observation:1 metadata"],
        );
        mark_sent(conn);
        let before = revisions(conn);
        assert_eq!(person::dismiss_observations(conn, &[2]).unwrap(), 1);
        assert_captured(conn, &before, &["observation:2 metadata"]);
        mark_sent(conn);
        let before = revisions(conn);
        assert!(matches!(person::promote(conn, 1, ("mc:user-unsorted", "USER_MEMORY")), Err(person::PersonError::Stale)));
        assert_eq!(person::dismiss_observations(conn, &[2]).unwrap(), 0);
        assert_eq!(revisions(conn), before);
        let pending: i64 = conn.query_row("SELECT count(*) FROM replica_outbox", [], |r| r.get(0)).unwrap();
        assert_eq!(pending, 0);
    });
}

#[test]
fn a_persons_metadata_edit_keeps_its_exact_revision_and_evidence_in_every_outbox_state() {
    let (_dir, db) = store();
    db.with_connection(|conn| {
        for state in ["unshared", "pending", "sending", "published", "settled"] {
            let id = global_memory(conn, state);
            conn.execute("UPDATE memories SET revision = 6 WHERE id = ?1", [id]).unwrap();
            if state != "unshared" {
                mark_sent(conn);
            }
            conn.execute(
                "UPDATE memories SET revision = 7, importance = 65 WHERE id = ?1",
                [id],
            ).unwrap();
            match state {
                "settled" => mark_sent(conn),
                "sending" | "published" => {
                    conn.execute("UPDATE replica_outbox SET state = ?1, frozen = '{}' WHERE local_id = ?2", rusqlite::params![state, id]).unwrap();
                }
                _ => {}
            }
            conn.execute(
                "INSERT INTO memory_clause_evidence(memory_id, revision, clause_ordinal, text_hash, evidence_json)
                 VALUES (?1, 7, 0, 'old', '[]')",
                [id],
            ).unwrap();
            person::edit(conn, &person::global(), Target { id, revision: 7 }, &Edit {
                category: Some(("swe:constraints".into(), "CONSTRAINTS".into())),
                importance: Some(98),
                ..Edit::default()
            }).unwrap();
            assert_eq!(revision(conn, id), 65_544, "{state}");
            let captured = conn.query_row(
                "SELECT base_revision, revision FROM replica_outbox WHERE local_id = ?1 AND state = 'pending'",
                [id],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
            ).unwrap();
            assert_eq!(captured, (match state { "unshared" => 0, "pending" => 6, _ => 7 }, 65_544), "{state}");
            let evidence: String = conn.query_row(
                "SELECT text_hash FROM memory_clause_evidence WHERE memory_id = ?1 AND revision = 65544",
                [id],
                |row| row.get(0),
            ).unwrap();
            assert_eq!(evidence, "old");
            mark_sent(conn);
        }
    });
}

#[test]
fn a_person_command_that_changes_nothing_leaves_no_revision_for_the_nightly_writer_to_inherit() {
    let (_dir, db) = store();
    db.with_connection(|conn| {
        let owner = person::global();
        for case in ["text", "category", "importance", "clamped importance", "archive", "restore", "undo", "undo a creation", "undo run"] {
            let id = global_memory(conn, case);
            conn.execute(
                "UPDATE memories SET revision = 7, importance = ?2, safety_critical = 1, metadata_json = '{}',
                        status = CASE WHEN ?3 IN ('archive', 'undo a creation') THEN 'archived' ELSE 'active' END
                  WHERE id = ?1",
                rusqlite::params![id, crate::memory_writes::SAFETY_CRITICAL_MIN_IMPORTANCE, case],
            ).unwrap();
            mark_sent(conn);
            let target = Target { id, revision: 7 };
            let result = match case {
                "archive" | "restore" => {
                    let status = if case == "archive" { Status::Archive } else { Status::Restore };
                    assert!(matches!(person::set_status(conn, &owner, &[target], status), Err(person::PersonError::Stale)));
                    serde_json::Value::Null
                }
                "undo" | "undo a creation" | "undo run" => {
                    let mut before = crate::memory_writes::history_snapshot(conn, id).unwrap().unwrap();
                    // The ID from this computer's old user-memory table stays local.
                    before["metadataJson"] = json!(r#"{"user_memory_id":51}"#);
                    if case == "undo run" {
                        person::undo_run(conn, &owner, 12, &person::RunUndo {
                            restore: vec![(target, Some(before))],
                            mappings: vec![person::MappingUndo { id, from: vec![], to: vec![] }],
                            ..Default::default()
                        }).unwrap()
                    } else {
                        person::undo(conn, &owner, target, &person::Entry {
                            before: (case != "undo a creation").then_some(before),
                            after: json!({"revision": 4}),
                            key: "old-decision".into(),
                        }).unwrap()
                    }
                }
                _ => {
                    let edit = match case {
                        "text" => Edit { content: Some(case.to_owned()), ..Edit::default() },
                        "category" => Edit { category: Some(("mc:user-unsorted".into(), "USER_MEMORY".into())), ..Edit::default() },
                        "importance" => Edit { importance: Some(crate::memory_writes::SAFETY_CRITICAL_MIN_IMPORTANCE), ..Edit::default() },
                        _ => Edit { importance: Some(1), ..Edit::default() },
                    };
                    person::edit(conn, &owner, target, &edit).unwrap()
                }
            };
            assert!(result.is_null(), "{case}");
            assert_eq!(revision(conn, id), 7, "{case}");
            let count = |table| conn.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get::<_, i64>(0)).unwrap();
            assert_eq!(count("replica_outbox"), 0, "{case} left a pending or raised row");
            assert_eq!(count("memory_history"), 0, "{case} left history");

            let tx = conn.transaction().unwrap();
            super::name_writer(&tx, "dreamer", Some(1), &[("dreamer.global".to_owned(), 1)]).unwrap();
            tx.execute("UPDATE memories SET verified_at = 99 WHERE id = ?1", [id]).unwrap();
            super::unname_writer(&tx).unwrap();
            tx.commit().unwrap();
            assert_person_capture(conn, id, "metadata", 7, 8);
        }
    });
}

#[test]
fn undo_leaves_a_memory_alone_when_only_its_local_source_session_differs() {
    let (_dir, db) = store();
    db.with_connection(|conn| {
        let id = global_memory(conn, "Keep the source session here.");
        conn.execute(
            "UPDATE memories SET source_session_id = 'local-session', revision = 7 WHERE id = ?1",
            [id],
        )
        .unwrap();
        mark_sent(conn);
        let mut before = crate::memory_writes::history_snapshot(conn, id)
            .unwrap()
            .unwrap();
        before["sourceSessionId"] = json!("older-local-session");
        before["revision"] = json!(6);
        let entry = person::Entry {
            before: Some(before),
            after: crate::memory_writes::history_snapshot(conn, id)
                .unwrap()
                .unwrap(),
            key: "old-decision".into(),
        };

        let decision =
            person::undo(conn, &person::global(), Target { id, revision: 7 }, &entry).unwrap();

        assert!(decision.is_null());
        assert_eq!(
            crate::memory_writes::history_snapshot(conn, id).unwrap(),
            Some(entry.after)
        );
        let writes: (i64, i64, i64) = conn
            .query_row(
                "SELECT (SELECT count(*) FROM replica_outbox),
                    (SELECT count(*) FROM memory_history),
                    (SELECT count(*) FROM memory_journal)",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(writes, (0, 0, 0));
    });
}

#[test]
fn run_undo_refuses_a_mapping_that_changed_after_the_plan_was_read() {
    use crate::memory_writes::mapping::{mapping_rows, put_mapping, MappingRow};

    let (_dir, db) = store();
    db.with_connection(|conn| {
        let id = global_memory(conn, "Map this to the file that owns it.");
        let mapping = |path: &str| MappingRow {
            file_path: path.into(),
            mapping_origin: "mapper".into(),
            verified_at: 0,
            mapped_at: 20,
        };
        put_mapping(conn, id, &[mapping("src/nightly.rs")]).unwrap();
        let plan = person::RunUndo {
            mappings: vec![person::MappingUndo {
                id,
                from: mapping_rows(conn, id).unwrap(),
                to: vec![mapping("src/before.rs")],
            }],
            ..Default::default()
        };
        let later = [mapping("src/later.rs")];
        put_mapping(conn, id, &later).unwrap();
        mark_sent(conn);
        let before = revisions(conn);

        let result = person::undo_run(conn, &person::global(), 12, &plan);

        assert!(
            matches!(result, Err(person::PersonError::Stale)),
            "{result:?}"
        );
        assert_eq!(mapping_rows(conn, id).unwrap(), later);
        assert_captured(conn, &before, &[]);
    });
}

#[test]
fn a_summarys_observations_are_queued_once_each() {
    let (_dir, db) = store();
    let compartment = crate::summary::validate::ValidatedCompartment {
        sequence: 1,
        start_message: 1,
        end_message: 4,
        start_message_id: "m1".into(),
        end_message_id: "m4".into(),
        title: "Work".into(),
        content: "Worked.".into(),
        p1: Some("Worked.".into()),
        p2: None,
        p3: None,
        p4: None,
        importance: Some(60),
        episode_type: None,
    };
    let observation = |content: &str| crate::context_db::ObservationSource {
        category: "USER_PREFERENCES".into(),
        content: content.into(),
        start_ordinal: 1,
        end_ordinal: 4,
        profile: None,
        project_id: Some("pj-a".into()),
        workspace_id: None,
    };
    let recall = crate::context_db::Recall {
        observations: vec![observation("Prefers tabs."), observation("Works late.")],
        project: Some("pj-a".into()),
        ..Default::default()
    };
    db.publish_summaries("opencode", "s1", &[compartment], None, &recall, 9)
        .unwrap();
    db.with_connection(|conn| {
        assert_eq!(
            queued(conn),
            ["observation:1 create", "observation:2 create"]
        );
    });
}

#[test]
fn a_read_counter_queues_nothing() {
    let (_dir, db) = store();
    db.with_connection(|conn| {
        tool(
            conn,
            json!({"action": "write", "category": "NAMING", "content": "Call it the head."}),
        );
        mark_sent(conn);
        let before = revisions(conn);
        crate::search::sources::count_retrievals(conn, &[1]).unwrap();
        assert_captured(conn, &before, &[]);
    });
}

/// A writer that names itself is recorded in its outbox rows; any other
/// change names the row's source type for a create and `ck-mc` otherwise.
#[test]
fn outbox_rows_name_the_writer_that_named_itself_and_fall_back_otherwise() {
    let (_dir, db) = store();
    db.with_connection(|conn| {
        tool(conn, json!({"action": "write", "category": "NAMING", "content": "Call it the head."}));
        mark_sent(conn);
        tool(conn, json!({"action": "update", "ids": [1], "content": "Call it the history head."}));
        let tx = conn.transaction().unwrap();
        super::name_writer(&tx, "dreamer", Some(41), &[]).unwrap();
        tx.execute_batch(
            "INSERT INTO memories (level, owner_id, category, origin_category, content, normalized_hash,
                 first_seen_at, created_at, updated_at, last_seen_at, source_type)
             VALUES ('project', 'pj-a', 'swe:naming', 'NAMING', 'Dreamed.', 'h', 1, 1, 1, 1, 'dreamer');",
        )
        .unwrap();
        super::unname_writer(&tx).unwrap();
        tx.commit().unwrap();
        let named: Vec<String> = conn
            .prepare(
                "SELECT local_id || ' ' || actor || ' ' || COALESCE(run_id, '-') || ' ' || COALESCE(epoch, '-')
                   FROM replica_outbox ORDER BY local_id",
            )
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(named, ["1 ck-mc - -", "2 dreamer 41 -"]);
        let left: i64 = conn
            .query_row("SELECT COUNT(*) FROM replica_writer", [], |row| row.get(0))
            .unwrap();
        assert_eq!(left, 0, "the naming ends with its transaction");
        // A new memory names its own source type.
        tool(conn, json!({"action": "write", "category": "NAMING", "content": "Call it the tail."}));
        let actor: String = conn
            .query_row("SELECT actor FROM replica_outbox WHERE local_id = 3", [], |row| row.get(0))
            .unwrap();
        assert_eq!(actor, "agent");
    });
}

/// A dreamer run that holds several roles (the lift holds its workspace's
/// and its project's) names each with its generation, and each captured
/// change carries the generation of its own row's role: a row moved from
/// the project to the workspace carries the workspace's. A row of a role
/// the run doesn't hold, such as an observation a project's run records,
/// carries none.
#[test]
fn each_dreamer_change_carries_the_generation_of_its_own_rows_role() {
    let (_dir, db) = store();
    db.with_connection(|conn| {
        let tx = conn.transaction().unwrap();
        let epochs = [("dreamer.ws-a".to_owned(), 5), ("dreamer.pj-a".to_owned(), 3)];
        super::name_writer(&tx, "dreamer", Some(7), &epochs).unwrap();
        tx.execute_batch(
            "INSERT INTO memories (level, owner_id, category, origin_category, content, normalized_hash,
                 first_seen_at, created_at, updated_at, last_seen_at, source_type)
             VALUES ('project', 'pj-a', 'swe:naming', 'NAMING', 'Stays here.', 'h1', 1, 1, 1, 1, 'dreamer'),
                    ('project', 'pj-a', 'swe:naming', 'NAMING', 'Moves up.', 'h2', 1, 1, 1, 1, 'dreamer'),
                    ('global', 'self', 'swe:naming', 'NAMING', 'The person''s.', 'h3', 1, 1, 1, 1, 'dreamer');
             UPDATE memories SET level = 'workspace', owner_id = 'ws-a' WHERE content = 'Moves up.';
             INSERT INTO memory_observations (content, session_id, created_at) VALUES ('Likes tea.', 's1', 1);",
        )
        .unwrap();
        super::unname_writer(&tx).unwrap();
        tx.commit().unwrap();
        let epochs: Vec<String> = conn
            .prepare(
                "SELECT kind || ' ' || local_id || ' ' || COALESCE(epoch, '-')
                   FROM replica_outbox ORDER BY kind, local_id",
            )
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(
            epochs,
            ["memory 1 3", "memory 2 5", "memory 3 -", "observation 1 -"]
        );
    });
}
