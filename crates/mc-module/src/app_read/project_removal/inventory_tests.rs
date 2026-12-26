use super::*;

const PROJECT: &str = "pj-removal";

/// The chat `chat` on harness `pi` under two runners, one of them known only
/// from its memory context, among rows of other chats and harnesses.
fn stores(dir: &std::path::Path) -> (Connection, Connection) {
    let context_path = dir.join("mc.db");
    crate::context_db::ContextDb::create_for_tests(&context_path).unwrap();
    let context = Connection::open(context_path).unwrap();
    let sessions_path = dir.join("sessions.db");
    crate::store::Store::open(&sessions_path).unwrap();
    let sessions = Connection::open(sessions_path).unwrap();
    for (harness, session) in [("pi", "chat"), ("pi", "one"), ("pi", "unknown")] {
        context
            .execute(
                "INSERT INTO session_projects(session_id, harness, project_path, updated_at)
                 VALUES (?1, ?2, ?3, 1)",
                params![session, harness, PROJECT],
            )
            .unwrap();
    }
    for (runner, harness, session) in [
        ("b", "pi", "chat"),
        ("b", "opencode2", "chat"),
        ("a", "pi", "other"),
    ] {
        sessions
            .execute(
                "INSERT INTO sessions(runner, harness, session, state) VALUES (?1, ?2, ?3, '{}')",
                params![runner, harness, session],
            )
            .unwrap();
    }
    for (runner, harness, session) in [
        ("a", "pi", "chat"),
        ("c", "pi", "one"),
        ("c", "opencode2", "one"),
    ] {
        sessions
            .execute(
                "INSERT INTO memory_contexts(runner, harness, session, context)
                 VALUES (?1, ?2, ?3, '{}')",
                params![runner, harness, session],
            )
            .unwrap();
    }
    for (runner, harness, session, version) in [
        ("b", "pi", "chat", 1),
        ("b", "pi", "chat", 2),
        ("a", "pi", "chat", 1),
        ("b", "pi", "other", 1),
        ("b", "opencode2", "chat", 1),
    ] {
        sessions
            .execute(
                "INSERT INTO view_decisions(runner, harness, session, view_version, at_ms, record)
                 VALUES (?1, ?2, ?3, ?4, 1, '{}')",
                params![runner, harness, session, version],
            )
            .unwrap();
    }
    (context, sessions)
}

/// A removal deletes what the inventory lists, so each saved row of the chat
/// is listed once, whichever runner saved it, and no other chat's.
#[test]
fn a_chats_saved_rows_are_listed_for_every_runner_and_no_other_chat() {
    let dir = tempfile::tempdir().unwrap();
    let (context, sessions) = stores(dir.path());
    let CurrentChat::Rows(rows) =
        read_chat(&context, Some(&sessions), PROJECT, "pi", "chat").unwrap()
    else {
        panic!("the project owns the chat");
    };
    let mut listed: Vec<_> = rows
        .into_iter()
        .filter(|item| matches!(item.kind, "sessions" | "memory_contexts" | "view_decisions"))
        .map(|item| (item.kind, item.id))
        .collect();
    listed.sort_by_key(|(kind, id)| (*kind, id.to_string()));
    assert_eq!(
        listed,
        [
            ("memory_contexts", json!(["a", "pi", "chat"])),
            ("sessions", json!(["b", "pi", "chat"])),
            ("view_decisions", json!(["a", "pi", "chat", 1])),
            ("view_decisions", json!(["b", "pi", "chat", 1])),
            ("view_decisions", json!(["b", "pi", "chat", 2])),
        ]
    );
}

/// A runner is named only when every saved row of the chat names the same.
#[test]
fn a_chat_names_its_runner_only_when_its_saved_rows_agree() {
    let dir = tempfile::tempdir().unwrap();
    let (context, sessions) = stores(dir.path());
    let (chats, excluded) = eligible_chats(&context, Some(&sessions), PROJECT).unwrap();
    assert!(excluded.is_empty());
    let runners: Vec<_> = chats
        .iter()
        .map(|chat| (chat.session_id.as_str(), chat.runner.as_deref()))
        .collect();
    assert_eq!(
        runners,
        [("chat", None), ("one", Some("c")), ("unknown", None)]
    );
}

fn set_up(sessions: &Connection, runner: &str, harness: &str, session: &str, project: &str) {
    let state = json!({"preset": "head", "setup_scope": {"project": {"id": project, "root": "/"}}});
    sessions
        .execute(
            "INSERT OR REPLACE INTO sessions(runner, harness, session, state)
             VALUES (?1, ?2, ?3, ?4)",
            params![runner, harness, session, state.to_string()],
        )
        .unwrap();
}

fn listed(context: &Connection, sessions: &Connection) -> Vec<String> {
    let (chats, _) = eligible_chats(context, Some(sessions), PROJECT).unwrap();
    chats
        .into_iter()
        .map(|chat| format!("{}/{}", chat.harness, chat.session_id))
        .collect()
}

/// A chat that two runners set up in different projects can't be placed, so
/// it stays; and the state left under the name a chat had before it moved to
/// another harness is no second chat.
#[test]
fn only_a_chat_whose_saved_states_agree_is_listed_and_only_under_its_present_name() {
    let dir = tempfile::tempdir().unwrap();
    let (context, sessions) = stores(dir.path());
    set_up(&sessions, "c", "pi", "one", PROJECT);
    set_up(&sessions, "d", "pi", "one", "pj-other");
    set_up(&sessions, "c", "pi", "before", PROJECT);
    set_up(&sessions, "c", "opencode", "after", PROJECT);
    assert_eq!(
        listed(&context, &sessions),
        ["opencode/after", "pi/before", "pi/chat", "pi/unknown"]
    );
    let moved = json!({
        "version": 3, "state": "moved", "source_runner_entries": true,
        "source_harness": "pi", "source_session": "before",
        "runner": "c", "harness": "opencode", "session": "after",
    })
    .to_string();
    for (harness, session) in [("pi", "before"), ("opencode", "after")] {
        context
            .execute(
                "INSERT INTO schema_migrations_meta(key, value) VALUES (?1, ?2)",
                [crate::move_in::fence_key(harness, session), moved.clone()],
            )
            .unwrap();
    }
    assert_eq!(
        listed(&context, &sessions),
        ["opencode/after", "pi/chat", "pi/unknown"]
    );
    for session in ["one", "before"] {
        assert!(matches!(
            read_chat(&context, Some(&sessions), PROJECT, "pi", session).unwrap(),
            CurrentChat::Unowned
        ));
    }
}

/// Saved states that disagree name no project, whichever name sorts first.
#[test]
fn a_chat_whose_saved_states_disagree_belongs_to_neither_project() {
    let dir = tempfile::tempdir().unwrap();
    let (context, sessions) = stores(dir.path());
    set_up(&sessions, "c", "pi", "one", PROJECT);
    assert!(listed(&context, &sessions).contains(&"pi/one".to_owned()));
    for other in ["pj-a", "pj-z"] {
        set_up(&sessions, "d", "pi", "one", other);
        for project in [PROJECT, other] {
            let (chats, shared) = eligible_chats(&context, Some(&sessions), project).unwrap();
            assert!(chats.iter().all(|chat| chat.session_id != "one"), "{other}");
            assert!(shared.contains("one"), "{other}");
        }
    }
}

/// Tables that know a chat by its id alone can't tell it from the chat of
/// another project that has the same id on another harness.
#[test]
fn an_id_that_a_chat_of_another_project_has_too_is_marked_as_shared() {
    let dir = tempfile::tempdir().unwrap();
    let (context, sessions) = stores(dir.path());
    let shared = || {
        eligible_chats(&context, Some(&sessions), PROJECT)
            .unwrap()
            .1
    };
    assert!(shared().is_empty());
    set_up(&sessions, "b", "opencode2", "chat", "pj-other");
    assert_eq!(shared(), HashSet::from(["chat".to_owned()]));
}

/// A fleet join gives a project a new id in `mc.db`. The saved states keep
/// the old one, and still name the same project.
#[test]
fn a_saved_state_from_before_a_fleet_join_names_the_joined_project() {
    use crate::replica::join_history::FinishedJoin;
    use crate::replica::join_status::{IdChange, Kind};

    const OLD: &str = "pj-0000000000000001";
    const NEW: &str = "pj-0000000000000002";
    let dir = tempfile::tempdir().unwrap();
    let (context, sessions) = stores(dir.path());
    set_up(&sessions, "c", "pi", "joined", OLD);
    let join = FinishedJoin {
        seq: 1,
        hub_id: "cd".repeat(32),
        done_at_ms: 1,
        id_changes: vec![IdChange {
            kind: Kind::Project,
            old_id: OLD.into(),
            new_id: NEW.into(),
        }],
    };
    context
        .execute(
            "INSERT INTO context_store_meta(key, value) VALUES ('hub_join_applied_seq:1', ?1)",
            [serde_json::to_string(&join).unwrap()],
        )
        .unwrap();
    let of = |project: &str| {
        eligible_chats(&context, Some(&sessions), project)
            .unwrap()
            .0
    };
    assert_eq!(of(NEW).len(), 1);
    assert!(of(OLD).is_empty());
}
