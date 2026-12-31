use super::*;
use crate::context_db::ContextDb;
use serde_json::json;

const NOW: i64 = 10 * DAY_MS;

fn fact(
    conn: &Connection,
    child: &str,
    project: Option<&str>,
    parent: Option<(&str, &str)>,
    at: i64,
) {
    let attribution = json!({
        "workload": if parent.is_some() { "summary" } else { "dreamer" },
        "subject": {"kind":"session", "runner":"runner", "harness":"side", "session":child},
        "parent": parent.map(|(harness, session)| json!({"kind":"session", "harness":harness, "session":session})),
        "project_id": project,
    });
    conn.execute(
        "INSERT INTO attribution_facts(fact_id,body,recorded_at_ms) VALUES (?1,?2,?3)",
        params![child, attribution.to_string(), at],
    )
    .unwrap();
}

fn fixture() -> (tempfile::TempDir, ContextDb) {
    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    db.with_connection(|conn| {
        fact(
            conn,
            "a:mc-summary:turn",
            Some("p1"),
            Some(("human", "a")),
            NOW,
        );
        fact(
            conn,
            "b:mc-check:fact",
            Some("p1"),
            Some(("human", "b")),
            NOW,
        );
        fact(
            conn,
            "c:mc-summary:turn",
            Some("p2"),
            Some(("persona", "c")),
            NOW,
        );
        fact(conn, "mc-dream:1-1.0:0.0", Some("p1"), None, NOW);
        fact(conn, "mc-dream:2-1.0:0.0", Some("p2"), None, NOW);
        fact(
            conn,
            "a:mc-summary:expired",
            Some("p1"),
            Some(("human", "a")),
            NOW - RECENT_MS - 1,
        );
        // Even a malformed self-attribution must never pass the release guard.
        fact(conn, "b", Some("p1"), Some(("human", "b")), NOW);
        fact(conn, "ordinary-chat", Some("p1"), None, NOW);
        fact(conn, "mc-dream:human:0.0", Some("p1"), None, NOW);
        conn.execute(
            "INSERT INTO session_meta(session_id,harness) VALUES ('mc-dream:human:0.0','side')",
            [],
        )
        .unwrap();
    });
    (dir, db)
}

fn release_for(conn: &mut Connection, scopes: &[Scope<'_>]) -> Vec<String> {
    let tx = conn.transaction().unwrap();
    deleted(&tx, scopes, NOW).unwrap();
    tx.commit().unwrap();
    let mut found = due(conn, NOW, 100)
        .unwrap()
        .into_iter()
        .map(|row| row.chat.session)
        .collect::<Vec<_>>();
    found.sort_unstable();
    found
}

#[test]
fn project_removal_selects_all_recent_children_of_only_that_project() {
    let (_dir, db) = fixture();
    db.with_connection(|conn| {
        assert_eq!(
            release_for(conn, &[Scope::Project("p1")]),
            ["a:mc-summary:turn", "b:mc-check:fact", "mc-dream:1-1.0:0.0"]
        )
    });
}

#[test]
fn memory_delete_selects_nightly_only_at_each_owner_level() {
    let (_dir, db) = fixture();
    db.with_connection(|conn| {
        for (id, level, owner, session) in [
            (3, "workspace", "w1", "mc-dream:3-a.0:0.0"),
            (4, "workspace", "w2", "mc-dream:4-a.0:0.0"),
            (5, "global", "self", "mc-dream:5-a.0:0.0"),
        ] {
            conn.execute(
                "INSERT INTO dream_task_runs(id,task,kind,level,owner_id,profile,started_at)
                VALUES (?1,'task','kind',?2,?3,'profile',10)",
                params![id, level, owner],
            )
            .unwrap();
            fact(conn, session, None, None, NOW);
        }
        fact(conn, "mc-dream:3-b.0:0.0", None, None, NOW);
        for (level, id, only) in [
            ("project", "p1", "mc-dream:1-1.0:0.0"),
            ("workspace", "w1", "mc-dream:3-a.0:0.0"),
            ("global", "self", "mc-dream:5-a.0:0.0"),
        ] {
            assert_eq!(
                release_for(conn, &[Scope::MemoryOwner { level, id }]),
                [only]
            );
            for row in due(conn, NOW, 100).unwrap() {
                settled(conn, &row).unwrap();
            }
        }
    });
}

#[test]
fn erased_chat_selects_its_children_and_its_projects_nightly_chats() {
    let (_dir, db) = fixture();
    db.with_connection(|conn| {
        assert_eq!(
            release_for(
                conn,
                &[
                    Scope::Chat {
                        harness: "human",
                        session: "a"
                    },
                    Scope::ProjectNightly("p1"),
                ]
            ),
            ["a:mc-summary:turn", "mc-dream:1-1.0:0.0"]
        )
    });
}

#[test]
fn chat_own_session_cannot_be_requeued_as_its_side_chat() {
    let (_dir, db) = fixture();
    db.with_connection(|conn| {
        requeue(conn, &SessionRef::new("runner", "side", "b"), NOW).unwrap();
        assert!(due(conn, NOW, 100).unwrap().is_empty());
    });
}

#[test]
fn independent_memory_results_ignore_only_the_memory_owner_generation() {
    let (_dir, db) = fixture();
    db.with_connection(|conn| {
        let owner = Scope::MemoryOwner {
            level: "project",
            id: "p1",
        };
        let project = Scope::Project("p1");
        let selected = Fence::capture(conn, &[owner, project]).unwrap();
        release_for(conn, &[owner]);
        assert!(selected.permits(conn, true).unwrap());
        assert!(!selected.permits(conn, false).unwrap());
        release_for(conn, &[project]);
        assert!(!selected.permits(conn, true).unwrap());
    });
}

#[test]
fn deletion_invalidates_a_legacy_send_even_after_its_release_has_settled() {
    let (_dir, db) = fixture();
    db.with_connection(|conn| {
        let child = "a:mc-summary:turn";
        assert!(Fence::stored(conn, child).unwrap().is_none());
        assert_eq!(
            release_for(
                conn,
                &[Scope::Chat {
                    harness: "human",
                    session: "a"
                }]
            ),
            [child]
        );
        let release = due(conn, NOW, 1).unwrap().pop().unwrap();
        assert!(settled(conn, &release).unwrap());
        let recovered = Fence::stored(conn, child)
            .unwrap()
            .expect("the old send must be marked stale");
        assert!(!recovered.permits(conn, false).unwrap());
        assert!(Fence::stored(conn, "b:mc-check:fact").unwrap().is_none());
    });
}

#[test]
fn erasing_a_chat_does_not_release_the_children_of_same_named_chat_on_another_harness() {
    let (_dir, db) = fixture();
    db.with_connection(|conn| {
        fact(
            conn,
            "a:mc-summary:other-harness",
            Some("p1"),
            Some(("other-harness", "a")),
            NOW,
        );
        assert_eq!(
            release_for(
                conn,
                &[Scope::Chat {
                    harness: "human",
                    session: "a"
                }]
            ),
            ["a:mc-summary:turn"]
        );
        assert!(Fence::stored(conn, "a:mc-summary:other-harness")
            .unwrap()
            .is_none());
    });
}

#[test]
fn a_late_send_outlives_an_earlier_release_attempt() {
    let (_dir, db) = fixture();
    db.with_connection(|conn| {
        let scope = Scope::Chat {
            harness: "human",
            session: "a",
        };
        let submitted = Fence::capture(conn, &[scope]).unwrap();
        assert!(submitted.permits(conn, false).unwrap());
        release_for(conn, &[scope]);
        let old = due(conn, NOW, 1).unwrap().remove(0);
        assert!(!submitted.permits(conn, false).unwrap());
        requeue(conn, &old.chat, NOW + 1).unwrap();
        assert!(!settled(conn, &old).unwrap());
        assert_eq!(due(conn, NOW + 1, 1).unwrap()[0].chat, old.chat);
    });
}
