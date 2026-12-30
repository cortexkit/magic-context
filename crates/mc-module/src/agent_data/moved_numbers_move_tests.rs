//! What a move does with the numbers a chat knows its memories and notes by,
//! on real modules: which it carries, which the install keeps, and what the
//! tools then do with them. The tools' own cases are in
//! `moved_numbers_tests.rs`.

use super::*;
use crate::memory_writes::{normalized_hash, Writer};
use crate::moved_numbers;

const PORT: &str = "The API listens on port 8080.";
const PUSH: &str = "Ask before every push.";
const RETRY: &str = "Retries are off.";

impl Machine {
    fn numbered(&self, id: i64, global: Option<&str>, content: &str) {
        self.owned(id, global, content, ("project", PROJECT));
    }

    fn owned(&self, id: i64, global: Option<&str>, content: &str, owner: (&str, &str)) {
        self.conn()
            .execute(
                "INSERT INTO memories(id, global_id, level, owner_id, category, origin_category,
                     content, normalized_hash, first_seen_at, created_at, updated_at, last_seen_at)
                 VALUES (?1, ?2, ?3, ?4, 'swe:architecture', 'ARCHITECTURE', ?5, ?6, 1, 1, 1, 1)",
                params![
                    id,
                    global,
                    owner.0,
                    owner.1,
                    content,
                    normalized_hash(content)
                ],
            )
            .unwrap();
    }

    fn note(&self, id: i64, kind: &str, session: &str, content: &str) {
        self.conn()
            .execute(
                "INSERT INTO notes(id, type, status, content, session_id, harness, project_path,
                     created_at, updated_at) VALUES (?1, ?2, 'active', ?3, ?4, ?5, ?6, 1, 1)",
                params![id, kind, content, session, HARNESS, PROJECT],
            )
            .unwrap();
    }

    /// The chat's stored lists: memories, then notes.
    fn old_numbers(&self) -> Option<(Value, Value)> {
        use rusqlite::OptionalExtension;
        self.conn()
            .query_row(
                "SELECT memories, notes FROM session_moved_numbers
                  WHERE session_id = 's1' AND harness = ?1",
                [HARNESS],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            )
            .optional()
            .unwrap()
            .map(|(memories, notes)| {
                (
                    serde_json::from_str(&memories).unwrap(),
                    serde_json::from_str(&notes).unwrap(),
                )
            })
    }

    fn update(&self, id: i64) -> Result<String, String> {
        let who = Writer {
            harness: HARNESS,
            session: "s1",
            project: PROJECT,
            authority: None,
            line: None,
        };
        let mut conn = self.conn();
        crate::memory_profile::visibility::install_sql(&conn).unwrap();
        crate::memory_tool::run(
            &mut conn,
            &who,
            &json!({"action": "update", "ids": [id], "content": format!("{id} corrected")}),
        )
    }

    fn rewrite_note(&self, id: i64) -> Result<String, String> {
        let scope = crate::context_db::NoteScope {
            harness: HARNESS.into(),
            session: "s1".into(),
            project: Some(PROJECT.into()),
        };
        crate::notes::run(
            &ContextDb::open(&self.db).unwrap(),
            &scope,
            &json!({"action": "update", "note_ids": [id], "content": "Rewritten."}),
            None,
            2,
        )
    }

    fn text(&self, id: i64) -> String {
        self.conn()
            .query_row("SELECT content FROM memories WHERE id = ?1", [id], |row| {
                row.get(0)
            })
            .unwrap()
    }

    fn texts(&self) -> Vec<(i64, String)> {
        self.conn()
            .prepare("SELECT id, content FROM memories ORDER BY id")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    /// As a store that has joined the user's other computers.
    fn joined(&self) -> String {
        let conn = self.conn();
        conn.execute("UPDATE replica_state SET box_id = 'box' WHERE id = 1", [])
            .unwrap();
        crate::replica::store_id(&conn).unwrap()
    }
}

/// A chat on `a` with a project, one note 1 of its own and no summaries that
/// matter here.
fn chat(a: &Machine) {
    seed(&a.conn(), "s1", PROJECT);
}

#[tokio::test]
async fn a_moved_chat_never_changes_the_memory_that_took_the_number() {
    let (a, b) = machines(&["s1"]);
    chat(&a);
    a.numbered(57, Some("a.m57"), PORT);
    a.numbered(60, Some("a.m60"), RETRY);
    // The other computer got the port memory as 91, and 57 is its own.
    b.numbered(57, Some("b.m57"), PUSH);
    b.numbered(60, Some("a.m60"), RETRY);
    b.numbered(91, Some("a.m57"), PORT);
    let before = b.texts();
    move_session(&a, &b, CUT, "machine-b").await;
    assert_eq!(
        b.old_numbers(),
        Some((json!([[57, "a.m57"]]), json!([]))),
        "60 means the same memory on both"
    );
    let refused = b.update(57).unwrap_err();
    assert!(
        refused.contains(PUSH) && refused.contains(PORT),
        "{refused}"
    );
    assert_eq!(b.texts(), before);
    b.update(91).unwrap();
    assert_eq!(b.text(91), "91 corrected");
    assert_eq!(b.text(57), PUSH);
    assert_eq!(b.old_numbers(), None);
}

#[tokio::test]
async fn a_move_carries_every_memory_and_note_the_chat_can_name() {
    let (a, b) = machines(&["s1"]);
    chat(&a);
    a.numbered(11, Some("a.m11"), PORT);
    a.numbered(12, None, PUSH);
    a.conn()
        .execute("UPDATE memories SET status = 'archived' WHERE id = 12", [])
        .unwrap();
    a.owned(13, Some("a.m13"), RETRY, ("workspace", "ws-1"));
    a.owned(
        14,
        Some("a.m14"),
        "Prefers short answers.",
        ("global", "self"),
    );
    a.owned(
        15,
        Some("a.m15"),
        "Not this chat's.",
        ("project", "pj-other"),
    );
    a.owned(
        16,
        Some("a.m16"),
        "Not this workspace's.",
        ("workspace", "ws-2"),
    );
    a.note(5, "smart", "s2", "When the build is green.");
    a.note(6, "session", "s2", "Another chat's.");
    Connection::open(a.dir.path().join("sessions.db"))
        .unwrap()
        .execute(
            "INSERT INTO memory_contexts (runner, harness, session, context) VALUES (?1, ?2, 's1', ?3)",
            params![
                RUNNER,
                HARNESS,
                json!({
                    "profile": {"state": "resolved"},
                    "project_id": PROJECT,
                    "workspace_id": "ws-1",
                    "stamp": null,
                })
                .to_string()
            ],
        )
        .unwrap();
    move_session(&a, &b, CUT, "machine-b").await;
    assert_eq!(
        b.old_numbers(),
        Some((
            json!([[11, "a.m11"], [12, null], [13, "a.m13"], [14, "a.m14"]]),
            json!([[5, null]]),
        )),
        "note 1 got the same number here"
    );
    // Without a saved context nothing says which workspace the chat is in.
    let owners = moved_numbers::Owners::default();
    let (memories, _) = moved_numbers::carried(&a.conn(), HARNESS, "s1", &owners)
        .unwrap()
        .unwrap();
    assert!(
        memories.contains("a.m16") && !memories.contains("a.m15"),
        "{memories}"
    );
}

/// A chat without a project names its agent's own memories.
#[tokio::test]
async fn a_chat_without_a_project_carries_its_agents_memories() {
    let (a, _) = machines(&["s1"]);
    a.owned(21, Some("a.m21"), PORT, ("agent", "agent_1"));
    a.owned(22, Some("a.m22"), PUSH, ("agent", "agent_2"));
    let conn = a.conn();
    let carried =
        || moved_numbers::carried(&conn, HARNESS, "s1", &moved_numbers::Owners::default()).unwrap();
    assert_eq!(carried(), None);
    conn.execute(
        "INSERT INTO session_agent VALUES (?1, ?2, 's1', 'agent_1', 'head', 1)",
        [RUNNER, HARNESS],
    )
    .unwrap();
    assert_eq!(
        carried(),
        Some((r#"[[21,"a.m21"]]"#.to_owned(), "[]".to_owned()))
    );
}

#[tokio::test]
async fn arriving_notes_keep_their_old_numbers_apart_from_the_new_ones() {
    let (a, b) = machines(&["s1"]);
    a.note(1, "session", "s2", "Another chat's.");
    a.note(2, "session", "s1", "First.");
    a.note(3, "session", "s1", "Second.");
    a.note(4, "session", "s1", "Third.");
    a.note(9, "smart", "s2", "When the build is green.");
    a.conn()
        .execute(
            "INSERT INTO session_projects(session_id, harness, project_path, updated_at)
             VALUES ('s1', ?1, ?2, 1)",
            [HARNESS, PROJECT],
        )
        .unwrap();
    move_session(&a, &b, CUT, "machine-b").await;
    // They are 1, 2 and 3 here.
    assert_eq!(
        b.old_numbers(),
        Some((json!([]), json!([[2, 1], [3, 2], [4, 3], [9, null]])))
    );
    let refused = b.rewrite_note(3).unwrap_err();
    assert!(
        refused.contains("on this computer it is 'Third.'; before the move it was the note that has number 2 here: 'Second.'"),
        "{refused}"
    );
    assert!(b
        .rewrite_note(9)
        .unwrap_err()
        .contains("no note here goes by it"));
    let answer = b.rewrite_note(4).unwrap();
    assert!(
        answer.contains("Updated note #3:") && answer.contains("4 was the number of note 3"),
        "{answer}"
    );
    b.rewrite_note(2).unwrap();
    let notes: Vec<String> = b
        .conn()
        .prepare("SELECT content FROM notes ORDER BY id")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(notes, ["First.", "Rewritten.", "Rewritten."]);
}

/// Each computer numbers its own memories, and a second move adds what the
/// numbers meant on the computer in the middle.
#[tokio::test]
async fn two_moves_and_a_move_back_keep_every_meaning() {
    let (a, b) = machines(&["s1"]);
    let c = Machine::new(&a.shared);
    a.note(2, "session", "s1", "First.");
    a.note(3, "session", "s1", "Second.");
    seed(&a.conn(), "s1", PROJECT);
    a.numbered(57, Some("a.m57"), PORT);
    b.numbered(57, Some("b.m57"), PUSH);
    c.numbered(57, Some("c.m57"), RETRY);
    c.numbered(91, Some("a.m57"), PORT);
    c.numbered(92, Some("b.m57"), PUSH);

    move_session(&a, &b, CUT, "machine-b").await;
    let notes_on_b = json!([[2, 1], [3, 2], [4, 3]]);
    assert_eq!(
        b.old_numbers(),
        Some((json!([[57, "a.m57"]]), notes_on_b.clone()))
    );
    move_session(&b, &c, BACK, "machine-c").await;
    assert_eq!(
        c.old_numbers(),
        Some((json!([[57, "a.m57"], [57, "b.m57"]]), notes_on_b))
    );
    let before = c.texts();
    let refused = c.update(57).unwrap_err();
    assert!(
        refused.contains("57 means several memories")
            && [PORT, PUSH, RETRY]
                .iter()
                .all(|text| refused.contains(text)),
        "{refused}"
    );
    assert_eq!(c.texts(), before);
    c.update(92).unwrap();
    assert_eq!(c.text(92), "92 corrected");

    // Back on the first computer 57 is the memory it always was. The number
    // was shown on the last one, so what it meant there comes along.
    c.numbered(60, Some("c.m60"), "Only there.");
    a.numbered(60, Some("a.m60"), "Only here.");
    move_session(&c, &a, THIRD, "machine-a").await;
    let (memories, _) = a.old_numbers().unwrap();
    assert_eq!(
        memories,
        json!([[57, "c.m57"], [60, "c.m60"], [91, "a.m57"], [92, "b.m57"]])
    );
    // 91 is the first computer's own 57.
    assert!(a.update(91).unwrap().contains("Updated memory [ID: 57]"));
    assert_eq!(a.text(57), "91 corrected");
}

/// A memory that was not sent yet is carried by the id it will get.
#[tokio::test]
async fn an_unsent_memory_is_known_again_where_it_lives_and_where_it_arrives() {
    for sent in [false, true] {
        let (a, b) = machines(&["s1"]);
        seed(&a.conn(), "s1", PROJECT);
        let store = a.joined();
        let global = crate::replica::wire::global_id(&store, "memory", 60);
        a.numbered(60, None, PORT);
        move_session(&a, &b, CUT, "machine-b").await;
        assert_eq!(b.old_numbers(), Some((json!([[60, global]]), json!([]))));
        assert!(b.update(60).unwrap_err().contains("isn't here"));
        if sent {
            a.conn()
                .execute(
                    "UPDATE memories SET global_id = ?1 WHERE id = 60",
                    [&global],
                )
                .unwrap();
            b.numbered(95, Some(&global), PORT);
            assert!(b.update(60).unwrap().contains("Updated memory [ID: 95]"));
        }
        move_session(&b, &a, BACK, "machine-a").await;
        let left = if sent {
            json!([[95, global]])
        } else {
            json!([])
        };
        let (memories, _) = a.old_numbers().unwrap();
        assert_eq!(memories, left, "60 is its own memory");
        a.update(60).unwrap();
        assert_eq!(a.text(60), "60 corrected");
        if sent {
            assert!(a.update(95).unwrap().contains("Updated memory [ID: 60]"));
        }
    }
}

/// A store restored from a backup forms new ids, because the old ones may
/// name rows it no longer has. An unsent memory carried under an old id is
/// then not taken for its own row with that number.
#[tokio::test]
async fn a_restored_store_does_not_take_its_earlier_ids_for_its_rows() {
    let (a, b) = machines(&["s1"]);
    seed(&a.conn(), "s1", PROJECT);
    a.joined();
    a.numbered(60, None, PORT);
    move_session(&a, &b, CUT, "machine-b").await;
    crate::replica::new_store_id(&a.conn(), "it was restored").unwrap();
    move_session(&b, &a, BACK, "machine-a").await;
    let refused = a.update(60).unwrap_err();
    assert_eq!(
        refused,
        format!("Nothing was changed. 60 is a number from before this chat moved to this computer. Here it is '{PORT}'. Call again with the number you mean.")
    );
    a.update(60).unwrap();
    assert_eq!(a.text(60), "60 corrected");
}

/// A store that never joined can share its id with a copy of itself, so its
/// unsent memories travel as numbers alone.
#[tokio::test]
async fn a_store_that_never_joined_carries_the_number_alone() {
    let (a, b) = machines(&["s1"]);
    seed(&a.conn(), "s1", PROJECT);
    a.numbered(60, None, PORT);
    move_session(&a, &b, CUT, "machine-b").await;
    assert_eq!(b.old_numbers(), Some((json!([[60, null]]), json!([]))));
    move_session(&b, &a, BACK, "machine-a").await;
    assert!(a.update(60).unwrap_err().contains("Here it is"));
    a.update(60).unwrap();
    assert_eq!(a.text(60), "60 corrected");
}

/// The list says nothing about the chat's own rows: a new memory, or a
/// number the chat has settled, never makes a copy look changed.
#[tokio::test]
async fn the_numbers_never_count_as_a_change_of_the_chat() {
    let (a, b) = machines(&["s1"]);
    seed(&a.conn(), "s1", PROJECT);
    a.numbered(57, Some("a.m57"), PORT);
    b.numbered(57, Some("b.m57"), PUSH);
    let before = a.fingerprint("s1");
    let marked = a.marked_fingerprint("s1");
    move_session(&a, &b, CUT, "machine-b").await;
    assert_eq!(b.fingerprint("s1"), before);
    assert_eq!(b.entry("s1").unwrap().baseline, Some(marked));
    b.update(57).unwrap_err();
    assert_eq!(b.old_numbers(), None);
    assert_eq!(b.fingerprint("s1"), before);
    // The copy left behind is still the one that moved away.
    a.numbered(58, Some("a.m58"), RETRY);
    move_session(&b, &a, BACK, "machine-a").await;
    assert_eq!(a.fingerprint("s1"), before);
}

/// Repeating the install, also one that was cut short, gives the same lists.
#[tokio::test]
async fn a_repeated_install_stores_the_same_numbers() {
    let (a, b) = machines(&["s1"]);
    a.note(2, "session", "s1", "First.");
    seed(&a.conn(), "s1", PROJECT);
    a.numbered(57, Some("a.m57"), PORT);
    b.numbered(57, Some("b.m57"), PUSH);
    a.send_out(CUT, &["s1"]).await;
    b.op("import", CUT, &["s1"]).await.unwrap();
    assert_eq!(b.old_numbers(), None, "an import stores nothing");
    let lock = hold_store(&b);
    b.op("activate", CUT, &["s1"]).await.unwrap_err();
    drop(lock);
    let expected = Some((json!([[57, "a.m57"]]), json!([[2, 1], [3, 2]])));
    assert_eq!(b.old_numbers(), expected);
    let b = b.restart().await;
    for _ in 0..2 {
        assert_eq!(b.op("activate", CUT, &["s1"]).await.unwrap(), json!({}));
        assert_eq!(b.old_numbers(), expected);
    }
    assert_eq!(
        count(&b.conn(), "SELECT count(*) FROM session_moved_numbers"),
        1
    );
    // A repeat after the chat has settled a number doesn't bring it back.
    b.update(57).unwrap_err();
    assert_eq!(b.op("activate", CUT, &["s1"]).await.unwrap(), json!({}));
    assert_eq!(b.old_numbers(), Some((json!([]), json!([[2, 1], [3, 2]]))));
}

/// An undone move leaves the numbers of the copy that is here as they were.
#[tokio::test]
async fn an_undone_install_leaves_the_numbers_alone() {
    let (a, b) = machines(&["s1"]);
    seed(&a.conn(), "s1", PROJECT);
    a.numbered(57, Some("a.m57"), PORT);
    b.numbered(57, Some("b.m57"), PUSH);
    a.send_out(CUT, &["s1"]).await;
    b.op("import", CUT, &["s1"]).await.unwrap();
    b.op("abort", CUT, &["s1"]).await.unwrap();
    assert_eq!(b.old_numbers(), None);
    a.op("abort", CUT, &["s1"]).await.unwrap();
    assert_eq!(a.old_numbers(), None);

    move_session(&a, &b, BACK, "machine-b").await;
    let there = b.old_numbers();
    assert!(there.is_some());
    b.send_out(THIRD, &["s1"]).await;
    a.op("import", THIRD, &["s1"]).await.unwrap();
    a.op("abort", THIRD, &["s1"]).await.unwrap();
    b.op("abort", THIRD, &["s1"]).await.unwrap();
    assert_eq!(b.old_numbers(), there);
    assert_eq!(a.old_numbers(), None);
}

/// A snapshot from before the numbers were carried installs with none, over
/// a copy that has some.
#[tokio::test]
async fn a_snapshot_of_version_121_installs_with_no_numbers() {
    let bytes = std::fs::read(
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("testdata/agent-data-snapshot-versions/context-db-121.snapshot"),
    )
    .unwrap();
    let old = snapshot::decode(&bytes).unwrap();
    assert_eq!(old.header.schema_version, 121);
    assert!(!old.header.rows.contains_key(moved_numbers::TABLE));
    let (a, b) = machines(&["s1"]);
    b.numbered(57, Some("b.m57"), PUSH);
    b.conn()
        .execute(
            r#"INSERT INTO session_moved_numbers VALUES ('s1', ?1, '[[57,"a.m57"]]', '[]')"#,
            [HARNESS],
        )
        .unwrap();
    {
        let mut door = a.shared.door.lock().unwrap();
        let stream = source::session_ref(&key("s1"));
        door.streams.insert(stream.clone(), bytes.clone());
        door.sealed
            .insert((CUT.into(), stream), (bytes.len(), sha256(&bytes)));
    }
    b.op("import", CUT, &["s1"]).await.unwrap();
    b.op("activate", CUT, &["s1"]).await.unwrap();
    assert_eq!(count(&b.conn(), "SELECT count(*) FROM compartments"), 2);
    assert_eq!(b.old_numbers(), None);
    b.update(57).unwrap();
    assert_eq!(b.text(57), "57 corrected");
}

#[test]
fn a_snapshot_with_a_malformed_list_of_numbers_is_refused() {
    let conn = crate::context_db::ContextDb::fresh_in_memory();
    seed(&conn, "s1", PROJECT);
    let rows = snapshot::read_rows(&conn, HARNESS, "s1").unwrap();
    let last = rows.tables.len() - 1;
    let version = crate::agent_data::formats::WIRE_SCHEMA_VERSION;
    let decode = |memories: &str, notes: &str| {
        let mut rows = rows.clone();
        rows.tables[last] =
            vec![serde_json::from_value(json!({"memories": memories, "notes": notes})).unwrap()];
        snapshot::decode(&snapshot::encode(&key("s1"), version, &rows).bytes)
    };
    decode(r#"[[57,"a.m57"],[58,null]]"#, "[[1,0],[2,null]]").unwrap();
    for (memories, notes) in [
        ("[[57]]", "[]"),
        ("{}", "[]"),
        ("[[0,null]]", "[]"),
        ("[]", "[[1,1]]"),
        ("[]", "not json"),
    ] {
        let refused = decode(memories, notes).unwrap_err();
        assert!(refused.contains("list of numbers"), "{refused}");
    }
}

/// Retiring the agent, or erasing the chat, takes the list with the chat; a
/// change of harness on the same computer keeps it.
#[test]
fn the_numbers_go_and_stay_with_the_chat() {
    let conn = crate::context_db::ContextDb::fresh_in_memory();
    let table = crate::retire::tables::DELETED
        .iter()
        .find(|table| table.name == moved_numbers::TABLE)
        .expect("a retire deletes the list");
    assert_eq!(table.scope, crate::retire::tables::Scope::Harness(""));
    assert!(crate::move_batches::session_tables(&conn)
        .unwrap()
        .iter()
        .any(|table| table == moved_numbers::TABLE));
}
