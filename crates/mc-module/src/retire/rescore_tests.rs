//! A retired chat's rows in the summary rescore's records, from the
//! independent review's probe (which asserted that they all survived).

use rusqlite::{params, Connection};

use super::fixture_tests::{everything, seed_row, store, HARNESS, PROJECT};
use crate::retire::delete::delete_session;

const GONE: &str = "ses_refs_gone";
const OTHER: &str = "ses_refs_live";

fn count(conn: &Connection, table: &str) -> i64 {
    conn.query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
        row.get(0)
    })
    .unwrap()
}

/// A snapshot over `sessions` with one job, and per chat one item, batch and
/// attempt; a job has at most one admitted attempt, so the first chat's is
/// admitted (with its reasons) and the others' were abandoned.
fn rescore(conn: &Connection, name: &str, sessions: &[&str]) {
    let mut items = Vec::new();
    for session in sessions {
        seed_row(conn, "compartments", session, HARNESS, 1).unwrap();
        let compartment: i64 = conn
            .query_row(
                "SELECT MAX(id) FROM compartments WHERE session_id = ?1",
                [session],
                |row| row.get(0),
            )
            .unwrap();
        items.push((session.to_string(), compartment));
    }
    let targets = serde_json::to_string(sessions).unwrap();
    let listed = serde_json::to_string(
        &items
            .iter()
            .map(|(session, id)| serde_json::json!({"sessionId": session, "compartmentId": id}))
            .collect::<Vec<_>>(),
    )
    .unwrap();
    let scope = if sessions.len() == 1 {
        "session"
    } else {
        "project"
    };
    conn.execute(
        "INSERT INTO rescore_snapshots
            (id, scope, scope_key, project_path, target_sessions, items, cutoff,
             rubric_version, model_profile, seed_policy, cost_estimate, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, 1, 1, '{}', 'policy', '{}', 1)",
        params![
            format!("snap-{name}"),
            scope,
            sessions[0],
            PROJECT,
            targets,
            listed
        ],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO rescore_jobs
            (id, snapshot_id, originating_harness, project_path, model_profile,
             cutoff, rubric_version, heartbeat_at, state, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, '{}', 1, 1, 1, 'running', 1, 1)",
        params![
            format!("job-{name}"),
            format!("snap-{name}"),
            HARNESS,
            PROJECT
        ],
    )
    .unwrap();
    for (index, (session, compartment)) in items.iter().enumerate() {
        let batch = format!("batch-{name}-{index}");
        let attempt = format!("attempt-{name}-{index}");
        conn.execute(
            "INSERT INTO rescore_batches (id, job_id, sequence, state, current_attempt_id, created_at)
             VALUES (?1, ?2, ?3, 'running', ?4, 1)",
            params![batch, format!("job-{name}"), index as i64 + 1, attempt],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO rescore_attempts
                (id, job_id, batch_id, state, outcome, handle_map, prompt_hash, seed_ids,
                 model, owner_generation, admitted_at, payload, settled_at)
             VALUES (?1, ?2, ?3, ?4, NULL, '{}', 'hash', '[]', 'model', 1, 1, ?5, NULL)",
            params![
                attempt,
                format!("job-{name}"),
                batch,
                if index == 0 { "admitted" } else { "abandoned" },
                (index == 0).then(|| {
                    format!("[{{\"handle\":\"h\",\"importance\":70,\"reason\":\"rationale about {session}\"}}]")
                })
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO rescore_items
                (id, job_id, target_session_id, compartment_id, source_identity, state, batch_id, attempt_id)
             VALUES (?1, ?2, ?3, ?4, 'source', 'running', ?5, ?6)",
            params![format!("item-{name}-{index}"), format!("job-{name}"), session, compartment, batch, attempt],
        )
        .unwrap();
    }
}

#[test]
fn a_rescore_of_only_the_retired_chat_goes_whole_and_attribution_facts_stay() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = store(dir.path());
    rescore(&conn, "solo", &[GONE]);
    conn.execute(
        "INSERT INTO attribution_facts (fact_id, body, recorded_at_ms)
         VALUES ('fact', ?1, 1)",
        [format!("{{\"subject\":{{\"session\":\"{GONE}\"}}}}")],
    )
    .unwrap();
    delete_session(&mut conn, everything(HARNESS, GONE)).unwrap();
    for table in [
        "rescore_snapshots",
        "rescore_jobs",
        "rescore_batches",
        "rescore_attempts",
        "rescore_items",
    ] {
        assert_eq!(count(&conn, table), 0, "{table}");
    }
    // Ids only, kept for the spend record.
    assert_eq!(count(&conn, "attribution_facts"), 1);
}

#[test]
fn a_rescore_of_several_chats_loses_only_the_retired_chats_entries_and_reasons() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = store(dir.path());
    rescore(&conn, "both", &[GONE, OTHER]);
    rescore(&conn, "live-first", &[OTHER, GONE]);
    delete_session(&mut conn, everything(HARNESS, GONE)).unwrap();
    let (targets, items): (String, String) = conn
        .query_row(
            "SELECT group_concat(target_sessions), group_concat(items) FROM rescore_snapshots",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert!(
        !targets.contains(GONE) && targets.contains(OTHER),
        "{targets}"
    );
    assert!(!items.contains(GONE) && items.contains(OTHER), "{items}");
    assert_eq!(count(&conn, "rescore_snapshots"), 2);
    let left: Vec<String> = conn
        .prepare("SELECT target_session_id FROM rescore_items")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(left, [OTHER, OTHER]);
    let payload = |id: &str| -> Option<String> {
        conn.query_row(
            "SELECT payload FROM rescore_attempts WHERE id = ?1",
            [id],
            |row| row.get(0),
        )
        .unwrap()
    };
    assert_eq!(
        payload("attempt-both-0"),
        None,
        "the retired chat's reasons stayed"
    );
    assert!(payload("attempt-live-first-0").unwrap().contains(OTHER));
    assert_eq!(count(&conn, "rescore_jobs"), 2);
    // Safe to repeat.
    let again = delete_session(&mut conn, everything(HARNESS, GONE)).unwrap();
    assert_eq!(again.rows, 0);
}
