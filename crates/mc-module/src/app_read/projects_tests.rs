use super::fixture_tests::{insert, Fixture, PROJECT, T};
use super::*;

const REMOVED: &str = "pj-removed";
const NOTES_ONLY: &str = "pj-notes-only";

fn note(conn: &Connection, project: &str, at: i64) {
    conn.execute(
        "INSERT INTO notes (type, status, content, project_path, created_at, updated_at)
         VALUES ('session', 'active', 'A note.', ?1, ?2, ?2)",
        params![project, at],
    )
    .unwrap();
}

/// The fixture's project, one that was removed with an active and an
/// archived memory and a note, and one with a note alone. No chat here knows
/// the last two.
fn store() -> Fixture {
    let fixture = Fixture::new();
    let conn = fixture.context();
    let day = 86_400_000;
    insert(
        &conn,
        901,
        "project",
        REMOVED,
        "PROJECT_RULES",
        "Tag releases by hand.",
        T + 9 * day,
    );
    insert(
        &conn,
        902,
        "project",
        REMOVED,
        "PROJECT_RULES",
        "Tag releases by script.",
        T + 8 * day,
    );
    conn.execute("UPDATE memories SET status = 'archived' WHERE id = 902", [])
        .unwrap();
    note(&conn, REMOVED, T + 7 * day);
    note(&conn, NOTES_ONLY, T + 10 * day);
    fixture
}

fn ids(reply: &Value) -> Vec<&str> {
    let rows = reply["projects"].as_array().unwrap();
    rows.iter()
        .map(|row| row["project"].as_str().unwrap())
        .collect()
}

/// The sample set `mc-app-read-projects-v1`.
#[test]
fn every_project_with_memories_or_notes_is_listed_and_can_be_read() {
    let fixture = store();
    let mut replica = fixture.replica();
    let mut reply = replica.read("projects.list", &json!({})).unwrap();
    assert_eq!(ids(&reply), [NOTES_ONLY, REMOVED, PROJECT]);
    // What it counts is what the other reads show, known project or not.
    for row in reply["projects"].as_array().unwrap() {
        let project = &row["project"];
        let stats = replica
            .read(
                "memories.stats",
                &json!({"level": "project", "owner": project}),
            )
            .unwrap();
        let counted: i64 = row["memories"]
            .as_object()
            .unwrap()
            .values()
            .map(|count| count.as_i64().unwrap())
            .sum();
        assert_eq!(stats["total"], counted, "{project}");
        let notes = replica
            .read("notes.page", &json!({"project": project}))
            .unwrap();
        assert_eq!(
            notes["notes"].as_array().unwrap().len() as u64,
            row["notes"],
            "{project}"
        );
    }
    assert_eq!(
        reply["projects"][1]["memories"],
        json!({"active": 1, "permanent": 0, "archived": 1})
    );

    reply["as_of_ms"] = json!(T);
    let sample = json!({
        "name": "projects-list",
        "request": {"method": "projects.list", "params": {}},
        "response": reply,
    });
    let text = format!("{}\n", serde_json::to_string_pretty(&sample).unwrap());
    let testdata = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata");
    super::tests::check_samples(
        &testdata.join("mc-app-read-projects-v1"),
        BTreeMap::from([("projects-list.json".into(), text.into_bytes())]),
    );
}

#[test]
fn the_newest_change_of_a_memory_or_a_note_orders_the_list() {
    let fixture = store();
    let conn = fixture.context();
    let first = |fixture: &Fixture| {
        let reply = fixture.replica().read("projects.list", &json!({})).unwrap();
        (
            ids(&reply)[0].to_owned(),
            reply["projects"][0]["changed_at"].clone(),
        )
    };
    let later = T + 20 * 86_400_000;
    note(&conn, REMOVED, later);
    assert_eq!(first(&fixture), (REMOVED.into(), json!(later)));
    conn.execute(
        "UPDATE memories SET updated_at = ?1 WHERE owner_id = ?2 AND level = 'project'",
        params![later + 1, PROJECT],
    )
    .unwrap();
    assert_eq!(first(&fixture), (PROJECT.into(), json!(later + 1)));
}

#[test]
fn rows_that_belong_to_no_project_are_not_listed() {
    let fixture = store();
    let conn = fixture.context();
    let staged = crate::memory_levels::agent_staging_key("agent_1");
    for (id, level, owner) in [
        (911, "project", "git:0123"),
        (912, "project", staged.as_str()),
        (913, "workspace", "pj-named-like-a-project"),
    ] {
        insert(
            &conn,
            id,
            level,
            owner,
            "PROJECT_RULES",
            "Something else.",
            T,
        );
    }
    note(&conn, "dir:0123", T);
    let reply = fixture.replica().read("projects.list", &json!({})).unwrap();
    assert_eq!(ids(&reply), [NOTES_ONLY, REMOVED, PROJECT]);
}

#[test]
fn the_summary_only_key_cannot_give_a_chat_a_project_in_the_apps() {
    use crate::memory_levels::SUMMARY_ONLY_STAGE_KEY as KEY;
    let fixture = store();
    fixture.context().execute(
        "INSERT INTO memory_publications(publication_id,project_path,source_session_id) VALUES ('send',?1,'chat')",
        [KEY],
    ).unwrap();
    let mut replica = fixture.replica();
    replica.session_seen(
        SessionRef::new("runner", "pi", "chat"),
        KEY.into(),
        "/chat".into(),
        "head".into(),
    );
    assert!(!replica.apps.knows(KEY));
    assert_eq!(
        ids(&replica.read("projects.list", &json!({})).unwrap()),
        [NOTES_ONLY, REMOVED, PROJECT]
    );
    assert_eq!(
        replica
            .read("notes.page", &json!({"project": KEY}))
            .unwrap_err()
            .code,
        "project_unknown"
    );
}

#[test]
fn the_facts_page_refuses_summary_only_even_if_the_app_catalog_contains_it() {
    use crate::memory_levels::SUMMARY_ONLY_STAGE_KEY as KEY;
    let fixture = store();
    let mut replica = fixture.replica();
    replica.apps.projects.entry(KEY.into()).or_default();
    let refused = replica
        .read("facts.page", &json!({"project": KEY}))
        .unwrap_err();
    assert_eq!(refused.code, "project_unknown");
    assert!(
        refused.detail.is_none(),
        "a staging key gets no project setup advice"
    );
    assert!(replica
        .read("facts.page", &json!({"project": PROJECT}))
        .is_ok());
}

/// An empty list would say that nothing is left.
#[test]
fn a_store_that_cannot_be_read_is_an_error() {
    let fixture = store();
    let mut closed = fixture.replica();
    closed.context = None;
    let mut without_memories = fixture.replica();
    let mut without_notes = fixture.replica();
    for (replica, table) in [
        (&mut without_memories, "memories"),
        (&mut without_notes, "notes"),
    ] {
        let conn = replica.context.as_ref().unwrap();
        conn.execute_batch(&format!("CREATE TEMP TABLE {table} (id INTEGER)"))
            .unwrap();
    }
    for replica in [&mut closed, &mut without_memories, &mut without_notes] {
        let refused = replica.read("projects.list", &json!({})).unwrap_err();
        assert_eq!(refused.code, "store_unavailable");
    }
}

#[test]
fn a_parameter_is_refused() {
    let refused = store()
        .replica()
        .read("projects.list", &json!({"project": PROJECT}))
        .unwrap_err();
    assert_eq!(refused.code, "invalid_params");
}
