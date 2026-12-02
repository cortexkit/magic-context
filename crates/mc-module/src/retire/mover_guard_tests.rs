//! A re-keying plan (the offline mover, a move's install, a rekey, a
//! renumbering) and a retire exclude each other through the store: a plan
//! never moves rows out of a closed chat id or into one, and a retire never
//! decides a chat id an unfinished plan names.

use rusqlite::{params, Connection};

use super::fixture_tests::{seed_session, store, AGENT};
use crate::move_batches::{self, Plan};
use crate::retire::rows;

const S: &str = "ses_source";
const T: &str = "ses_target";

fn tags(conn: &Connection, session: &str) -> i64 {
    conn.query_row(
        "SELECT count(*) FROM tags WHERE session_id = ?1",
        [session],
        |row| row.get(0),
    )
    .unwrap()
}

/// A plan that re-keys every tag of `S` to `T` under another harness.
fn rekey_plan(conn: &Connection, guarded: &[&str]) -> Plan {
    let plan = Plan::default();
    plan.guard(guarded);
    plan.phase("rekey/tags");
    let rows: Vec<i64> = conn
        .prepare("SELECT rowid FROM tags WHERE session_id = ?1")
        .unwrap()
        .query_map([S], |row| row.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    for rowid in rows {
        plan.execute(
            "UPDATE tags SET session_id = ?1, harness = 'opencode' WHERE rowid = ?2",
            params![T, rowid],
        )
        .unwrap();
    }
    plan
}

fn seeded(dir: &std::path::Path) -> Connection {
    let conn = store(dir);
    assert!(seed_session(&conn, S, "pi", 3).is_empty());
    assert!(tags(&conn, S) > 0);
    conn
}

#[test]
fn a_plan_naming_a_closed_chat_id_is_refused_before_it_writes() {
    for closed in [S, T] {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = seeded(dir.path());
        let before = tags(&conn, S);
        assert!(rows::begin_delete(&conn, closed, AGENT, 1).unwrap());
        let plan = rekey_plan(&conn, &[S, T]);
        let refused = plan.stage(&mut conn, "plan_rekey:test", serde_json::json!({}));
        assert!(
            refused
                .as_ref()
                .is_err_and(|error| error.starts_with("session_retired")),
            "{closed}: {refused:?}"
        );
        assert_eq!(tags(&conn, S), before, "{closed}");
        assert_eq!(tags(&conn, T), 0, "{closed}");
        assert!(move_batches::record(&conn, "plan_rekey:test")
            .unwrap()
            .is_none());
        assert!(rows::unfinished_plans(&conn, S).unwrap().is_empty());
    }
}

/// A plan that staged before the chat was closed and resumes after it is
/// refused at its next batch, which rolls back: nothing is half re-keyed.
/// A plan staged by an earlier build names no chat ids; the fence's update
/// triggers refuse it in the same way while the fence stands.
#[test]
fn a_plan_resumed_after_its_chat_was_closed_moves_nothing() {
    for legacy in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = seeded(dir.path());
        let before = tags(&conn, S);
        let plan = rekey_plan(&conn, &[S, T]);
        crate::move_in::tests::exit_after_phase("stage/ready");
        let stopped = plan.stage(&mut conn, "plan_rekey:test", serde_json::json!({}));
        assert!(
            stopped.is_err(),
            "the staging pass stops after it is durable"
        );
        assert_eq!(
            rows::unfinished_plans(&conn, S).unwrap(),
            ["plan_rekey:test"]
        );
        if legacy {
            let mut record = move_batches::record(&conn, "plan_rekey:test")
                .unwrap()
                .unwrap();
            record.as_object_mut().unwrap().remove("retire_guard");
            conn.execute(
                "UPDATE schema_migrations_meta SET value = ?2 WHERE key = ?1",
                params!["plan_rekey:test", record.to_string()],
            )
            .unwrap();
        }
        assert!(rows::begin_delete(&conn, S, AGENT, 1).unwrap());
        let refused = move_batches::resume(&mut conn, "plan_rekey:test");
        assert!(
            refused
                .as_ref()
                .is_err_and(|error| error.contains("session_retired")),
            "legacy={legacy}: {refused:?}"
        );
        assert_eq!(tags(&conn, S), before, "legacy={legacy}");
        assert_eq!(tags(&conn, T), 0, "legacy={legacy}");
        let record = move_batches::record(&conn, "plan_rekey:test")
            .unwrap()
            .unwrap();
        assert_eq!(record["next"], 0, "legacy={legacy}");
    }
}

/// A plan that finished takes itself off the record of unfinished plans,
/// so it keeps no chat stored.
#[test]
fn a_finished_plan_names_no_chat_id() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = seeded(dir.path());
    let epoch = rows::plan_epoch(&conn).unwrap();
    rekey_plan(&conn, &[S, T])
        .stage(&mut conn, "plan_rekey:test", serde_json::json!({}))
        .unwrap();
    assert_eq!(tags(&conn, S), 0);
    assert!(rows::unfinished_plans(&conn, S).unwrap().is_empty());
    assert!(rows::unfinished_plans(&conn, T).unwrap().is_empty());
    assert!(rows::plan_epoch(&conn).unwrap() > epoch);
}

/// Every place that stages a re-keying plan names the chat ids it moves
/// rows out of or into before staging it.
#[test]
fn every_plan_names_its_chat_ids() {
    for (path, needle) in [
        (
            "move_in/runner.rs",
            "plan.guard(&[session_id, &target.session]);",
        ),
        ("move_in.rs", "plan.guard(&[session]);"),
        (
            "agent_data/install.rs",
            "plan.guard(&[&incoming.header.session]);",
        ),
        ("move_renumber.rs", "plan.guard(&[session]);"),
    ] {
        let text = crate::embedded_text_tests::source_text(std::path::Path::new(&format!(
            "{}/src/{path}",
            env!("CARGO_MANIFEST_DIR")
        )));
        let staged = text.matches("Plan::default()").count();
        assert!(staged > 0, "{path}");
        assert_eq!(text.matches(needle).count(), staged, "{path}");
    }
}

/// After the start that follows a delete the fence is gone, but the chat id
/// stays closed: a plan that staged before and resumes then, re-keying rows
/// into the closed id, is refused by its own check in the batch's
/// transaction, which the fence no longer backs up.
#[test]
fn a_plan_resumed_into_a_closed_id_after_the_fence_came_down_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = seeded(dir.path());
    let before = tags(&conn, S);
    let plan = rekey_plan(&conn, &[S, T]);
    crate::move_in::tests::exit_after_phase("stage/ready");
    assert!(plan
        .stage(&mut conn, "plan_rekey:test", serde_json::json!({}))
        .is_err());
    conn.execute(
        "INSERT INTO retire_chats (session, agent_id, state, state_at) VALUES (?1, 'agent-1', 'deleted', 1)",
        [T],
    )
    .unwrap();
    crate::context_migrations::retire_114::drop_fence(&conn).unwrap();
    let refused = move_batches::resume(&mut conn, "plan_rekey:test");
    assert!(
        refused
            .as_ref()
            .is_err_and(|error| error.starts_with("session_retired")),
        "{refused:?}"
    );
    assert_eq!(tags(&conn, S), before);
    assert_eq!(tags(&conn, T), 0);
}
