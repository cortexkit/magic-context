//! What the tools do with a number that meant something else before the chat
//! moved here: one test per case, for memories and for notes. The moves that
//! write the lists are tested in `agent_data/moved_numbers_move_tests.rs`.

use super::*;
use crate::context_db::ContextDb;
use crate::memory_tool;
use crate::notes;
use crate::replica::wire;
use serde_json::{json, Value};

const HARNESS: &str = "pi";
const SESSION: &str = "chat";
const PROJECT: &str = "pj-api";
const WRITER: Writer<'static> = Writer {
    harness: HARNESS,
    session: SESSION,
    project: PROJECT,
    authority: None,
    line: None,
};

const PORT: &str = "The API listens on port 8080.";
const PUSH: &str = "Ask before every push.";

#[test]
fn restored_local_meaning_reads_with_the_old_pair_parser_and_exports_only_global_ids() {
    let chat = Chat::new();
    chat.memory(8, None, PORT);
    chat.old(json!([[1, restored_name(8, None)]]), json!([]));
    chat.db.with_connection(|db| {
        let pairs: String = db
            .query_row("SELECT memories FROM session_moved_numbers", [], |r| {
                r.get(0)
            })
            .unwrap();
        // The previous reader used this exact type and queried global_id for
        // every string. A local meaning came back absent, not a parse error.
        let parsed: Vec<(i64, Option<String>)> = serde_json::from_str(&pairs).unwrap();
        assert_eq!(parsed, [(1, Some("local:8".into()))]);
        assert!(!db
            .prepare("SELECT 1 FROM memories WHERE global_id = ?1")
            .unwrap()
            .exists([&parsed[0].1])
            .unwrap());
        let store_id = crate::replica::store_id(db).unwrap();
        assert_eq!(store_id.len(), 32);
        assert!(store_id.bytes().all(|b| b.is_ascii_hexdigit()));
        let formed = wire::global_id(&store_id, "memory", 8);
        assert!(!formed.starts_with(LOCAL));
        let (before, _) = carried(db, HARNESS, SESSION, &Owners::default())
            .unwrap()
            .unwrap();
        assert_eq!(before, "[[1,null]]");
        db.execute("UPDATE memories SET global_id = ?1 WHERE id = 8", [&formed])
            .unwrap();
        let (after, _) = carried(db, HARNESS, SESSION, &Owners::default())
            .unwrap()
            .unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&after).unwrap(),
            json!([[1, formed]])
        );
        db.execute("DELETE FROM memories WHERE id = 8", []).unwrap();
        assert_eq!(
            memory_meanings(db, &load(db, HARNESS, SESSION).unwrap().unwrap(), 1).unwrap(),
            BTreeSet::from([Meaning::Absent])
        );
    });
}

struct Chat {
    _dir: tempfile::TempDir,
    db: ContextDb,
}

impl Chat {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let db = ContextDb::create_for_tests(&dir.path().join("mc.db")).unwrap();
        db.with_connection(|conn| crate::memory_profile::visibility::install_sql(conn).unwrap());
        Self { _dir: dir, db }
    }

    fn execute(&self, sql: &str, params: impl rusqlite::Params) {
        self.db
            .with_connection(|conn| conn.execute(sql, params))
            .unwrap();
    }

    fn memory(&self, id: i64, global: Option<&str>, content: &str) {
        self.execute(
            "INSERT INTO memories(id, global_id, level, owner_id, category, origin_category, content,
                 normalized_hash, first_seen_at, created_at, updated_at, last_seen_at)
             VALUES (?1, ?2, 'project', ?3, 'swe:architecture', 'ARCHITECTURE', ?4, ?5, 1, 1, 1, 1)",
            params![
                id,
                global,
                PROJECT,
                content,
                crate::memory_writes::normalized_hash(content)
            ],
        );
    }

    fn note(&self, id: i64, kind: &str, session: &str, content: &str) {
        self.execute(
            "INSERT INTO notes(id, type, status, content, session_id, harness, project_path,
                 created_at, updated_at) VALUES (?1, ?2, 'active', ?3, ?4, ?5, ?6, 1, 1)",
            params![id, kind, content, session, HARNESS, PROJECT],
        );
    }

    /// The old numbers a move left the chat with.
    fn old(&self, memories: Value, notes: Value) {
        self.execute(
            "INSERT OR REPLACE INTO session_moved_numbers VALUES (?1, ?2, ?3, ?4)",
            params![SESSION, HARNESS, memories.to_string(), notes.to_string()],
        );
    }

    fn left(&self) -> Option<Numbers> {
        self.db
            .with_connection(|conn| load(conn, HARNESS, SESSION))
            .unwrap()
    }

    /// The numbers that still have an old meaning: memories, then notes.
    fn left_numbers(&self) -> (Vec<i64>, Vec<i64>) {
        let old = self.left().unwrap_or_default();
        (
            old.memories.iter().map(|(number, _)| *number).collect(),
            old.notes.iter().map(|(number, _)| *number).collect(),
        )
    }

    fn ctx_memory(&self, input: Value) -> Result<String, String> {
        self.db
            .with_connection(|conn| memory_tool::run(conn, &WRITER, &input))
    }

    fn update(&self, id: i64) -> Result<String, String> {
        self.ctx_memory(json!({"action": "update", "ids": [id], "content": "Corrected."}))
    }

    fn ctx_note(&self, input: Value) -> Result<String, String> {
        let scope = NoteScope {
            harness: HARNESS.into(),
            session: SESSION.into(),
            project: Some(PROJECT.into()),
        };
        notes::run(&self.db, &scope, &input, None, 2)
    }

    /// Every memory's text, status and revision.
    fn memories(&self) -> Vec<(i64, String, String, i64)> {
        self.rows("SELECT id, content, status, revision FROM memories ORDER BY id")
    }

    fn notes(&self) -> Vec<(i64, String, String, i64)> {
        self.rows("SELECT id, content, status, updated_at FROM notes ORDER BY id")
    }

    fn rows(&self, sql: &str) -> Vec<(i64, String, String, i64)> {
        self.db.with_connection(|conn| {
            conn.prepare(sql)
                .unwrap()
                .query_map([], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
                })
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap()
        })
    }

    fn text(&self, id: i64) -> String {
        self.memories()
            .into_iter()
            .find(|row| row.0 == id)
            .unwrap()
            .1
    }
}

/// 57 was the port memory, which has number 91 here. Here 57 is about pushes.
fn taken_number() -> Chat {
    let chat = Chat::new();
    chat.memory(57, Some("here.m57"), PUSH);
    chat.memory(91, Some("there.m57"), PORT);
    chat.old(json!([[57, "there.m57"]]), json!([]));
    chat
}

const TAKEN: &str = "Nothing was changed. 57 means two memories in this chat: on this computer it is 'Ask before every push.'; before the move it was the memory that has number 91 here: 'The API listens on port 8080.'. Call again with the number you mean.";

#[test]
fn a_number_without_an_old_meaning_is_the_one_here() {
    let chat = taken_number();
    chat.memory(60, Some("here.m60"), "Retries are off.");
    assert_eq!(
        chat.update(60).unwrap(),
        "Updated memory [ID: 60] in ARCHITECTURE."
    );
    assert_eq!(chat.text(60), "Corrected.");
    assert_eq!(chat.left_numbers().0, [57]);
    // One that names nothing, here or there, is unknown as before.
    assert_eq!(
        chat.update(61).unwrap_err(),
        "Error: Memory with ID 61 was not found."
    );
}

#[test]
fn a_free_number_that_was_one_memory_changes_that_memory_every_time() {
    let chat = Chat::new();
    chat.memory(91, Some("there.m57"), PORT);
    chat.old(json!([[57, "there.m57"]]), json!([]));
    let renamed = " Before this chat moved to this computer, 57 was the number of memory 91.";
    assert_eq!(
        chat.update(57).unwrap(),
        format!("Updated memory [ID: 91] in ARCHITECTURE.{renamed}")
    );
    assert_eq!(chat.text(91), "Corrected.");
    assert_eq!(
        chat.ctx_memory(json!({"action": "archive", "ids": [57, 91]}))
            .unwrap(),
        format!("Archived memory [ID: 91].{renamed}"),
        "both numbers name one memory"
    );
    assert_eq!(
        chat.ctx_memory(json!({"action": "restore", "ids": [57]}))
            .unwrap(),
        format!("Restored memory [ID: 91].{renamed}")
    );
    assert_eq!(chat.memories()[0].2, "active");
    // An error names the memory by the number it has here, too.
    chat.memory(92, None, "Retries are off.");
    assert_eq!(
        chat.ctx_memory(json!({"action": "update", "ids": [57], "content": "Retries are off."}))
            .unwrap_err(),
        format!("Error: Memory content already exists as ID 92; merge or archive duplicates instead.{renamed}")
    );
}

#[test]
fn a_free_number_of_a_memory_that_is_not_here_is_refused_until_it_arrives() {
    let chat = Chat::new();
    chat.memory(91, Some("here.m91"), PORT);
    chat.old(json!([[57, "there.m57"], [58, null]]), json!([]));
    let before = chat.memories();
    for _ in 0..2 {
        assert_eq!(
            chat.update(57).unwrap_err(),
            "Nothing was changed. 57 was a memory of the other computer and isn't here."
        );
    }
    assert_eq!(
        chat.update(58).unwrap_err(),
        "Nothing was changed. 58 is a number from before this chat moved to this computer, and no memory here goes by it."
    );
    assert_eq!(chat.memories(), before);
    // A memory saved later takes the number. The chat never saw it, so the
    // number still isn't taken for it.
    chat.memory(57, Some("here.m57"), PUSH);
    assert!(chat.update(57).is_err());
    assert_eq!(chat.text(57), PUSH);
    let chat = Chat::new();
    chat.old(json!([[57, "there.m57"]]), json!([]));
    assert!(chat.update(57).is_err());
    chat.memory(93, Some("there.m57"), PORT);
    assert!(chat.update(57).unwrap().contains("[ID: 93]"));
    assert_eq!(chat.text(93), "Corrected.");
}

#[test]
fn a_free_number_that_was_several_memories_is_refused_with_each() {
    let chat = Chat::new();
    chat.memory(91, Some("one.m57"), PORT);
    chat.memory(92, Some("two.m57"), PUSH);
    chat.old(json!([[57, "one.m57"], [57, "two.m57"]]), json!([]));
    let before = chat.memories();
    assert_eq!(
        chat.update(57).unwrap_err(),
        "Nothing was changed. 57 meant several memories before this chat moved to this computer: the memory that has number 91 here: 'The API listens on port 8080.'; or the memory that has number 92 here: 'Ask before every push.'. Call again with the number you mean."
    );
    assert_eq!(chat.memories(), before);
    chat.update(92).unwrap();
    assert_eq!(chat.text(92), "Corrected.");
}

#[test]
fn a_taken_number_is_refused_with_both_texts_and_the_next_call_goes_through() {
    for (second, other) in [(57, 91), (91, 57)] {
        let chat = taken_number();
        let before = chat.memories();
        assert_eq!(chat.update(57).unwrap_err(), TAKEN);
        assert_eq!(chat.memories(), before, "a refusal changes nothing");
        assert_eq!(chat.left(), None, "both numbers were explained");
        assert_eq!(
            chat.update(second).unwrap(),
            format!("Updated memory [ID: {second}] in ARCHITECTURE.")
        );
        assert_eq!(chat.text(second), "Corrected.");
        assert_ne!(chat.text(other), "Corrected.");
    }
}

#[test]
fn a_refusal_shows_the_first_200_characters_on_one_line() {
    let chat = Chat::new();
    chat.memory(
        57,
        Some("here.m57"),
        &format!("One\nline {}", "é".repeat(300)),
    );
    chat.old(json!([[57, "there.m57"]]), json!([]));
    let refused = chat.update(57).unwrap_err();
    assert!(
        refused.contains(&format!("it is 'One line {}…';", "é".repeat(191))),
        "{refused}"
    );
}

#[test]
fn archive_and_restore_refuse_a_taken_number_too() {
    for action in ["archive", "restore"] {
        let chat = taken_number();
        if action == "restore" {
            chat.execute("UPDATE memories SET status = 'archived'", []);
        }
        let before = chat.memories();
        assert_eq!(
            chat.ctx_memory(json!({"action": action, "ids": [57]}))
                .unwrap_err(),
            TAKEN,
            "{action}"
        );
        assert_eq!(chat.memories(), before, "{action}");
    }
}

/// The local memory is only said to be another one when that is certain.
#[test]
fn a_taken_number_says_no_more_than_is_known_of_a_memory_that_is_not_here() {
    let known = "Nothing was changed. 57 means two memories in this chat: on this computer it is 'Ask before every push.'; before the move it was a memory that isn't on this computer. Call again with the number you mean.";
    let unknown = "Nothing was changed. 57 is a number from before this chat moved to this computer. Here it is 'Ask before every push.'. Call again with the number you mean.";
    for (here, there, expected) in [
        (Some("here.m57"), json!("there.m57"), known),
        // Either of the two was never shared, so it can be the same memory.
        (None, json!("there.m57"), unknown),
        (Some("here.m57"), Value::Null, unknown),
        (None, Value::Null, unknown),
    ] {
        let chat = Chat::new();
        chat.memory(57, here, PUSH);
        chat.old(json!([[57, there]]), json!([]));
        assert_eq!(chat.update(57).unwrap_err(), expected);
        chat.update(57).unwrap();
        assert_eq!(chat.text(57), "Corrected.");
    }
}

/// A memory of another project is no more than absent to the chat: its text
/// is never shown, and its number is never used.
#[test]
fn a_memory_the_chat_may_not_see_is_not_shown_by_an_old_number() {
    let chat = taken_number();
    chat.execute(
        "UPDATE memories SET owner_id = 'pj-other' WHERE id = 91",
        [],
    );
    let refused = chat.update(57).unwrap_err();
    assert!(!refused.contains("8080"), "{refused}");
    chat.execute("DELETE FROM memories WHERE id = 57", []);
    chat.old(json!([[57, "there.m57"]]), json!([]));
    let refused = chat.update(57).unwrap_err();
    assert!(refused.contains("no memory here goes by it"), "{refused}");
}

#[test]
fn a_merge_with_one_unclear_number_changes_nothing() {
    let chat = taken_number();
    chat.memory(60, Some("here.m60"), "Retries are off.");
    let before = chat.memories();
    let merge = |ids: Value| {
        chat.ctx_memory(json!({"action": "merge", "ids": ids, "content": "One text."}))
    };
    assert_eq!(merge(json!([60, 57])).unwrap_err(), TAKEN);
    assert_eq!(chat.memories(), before);
    assert!(merge(json!([60, 57]))
        .unwrap()
        .starts_with("Merged memories [60, 57]"));
    assert_eq!(chat.text(91), PORT);

    // Two numbers of one memory are not two memories.
    let chat = Chat::new();
    chat.memory(91, Some("there.m57"), PORT);
    chat.old(json!([[57, "there.m57"]]), json!([]));
    let refused = chat
        .ctx_memory(json!({"action": "merge", "ids": [57, 91], "content": "One text."}))
        .unwrap_err();
    assert!(refused.contains("two distinct memory IDs"), "{refused}");
    assert_eq!(chat.text(91), PORT);
}

#[test]
fn get_answers_an_old_number_with_every_meaning_and_settles_it() {
    let chat = taken_number();
    let shown = chat
        .ctx_memory(json!({"action": "get", "ids": [57]}))
        .unwrap();
    assert!(shown.starts_with("Found 2 active memories:"), "{shown}");
    assert!(shown.contains(PUSH) && shown.contains(PORT), "{shown}");
    assert!(
        shown.ends_with("57 means two memories in this chat: on this computer it is memory 57; before the move it was the memory that has number 91 here."),
        "{shown}"
    );
    assert_eq!(chat.left(), None);
    chat.update(57).unwrap();
    assert_eq!(chat.text(57), "Corrected.");

    let chat = Chat::new();
    chat.memory(91, Some("there.m57"), PORT);
    chat.old(json!([[57, "there.m57"], [58, "there.m58"]]), json!([]));
    let shown = chat
        .ctx_memory(json!({"action": "get", "ids": [57, 58]}))
        .unwrap();
    assert!(shown.contains(PORT), "{shown}");
    assert!(
        shown.ends_with("Before this chat moved to this computer, 57 was the number of memory 91.\n58 was a memory of the other computer and isn't here."),
        "{shown}"
    );
    assert_eq!(
        chat.left_numbers().0,
        [57, 58],
        "neither number was shown with a meaning of its own here"
    );
}

/// Every answer that shows a number with its text settles the number.
#[test]
fn a_number_shown_since_the_move_means_what_was_shown() {
    let list = json!({"action": "list"});
    for (name, input) in [
        ("list", list),
        ("get", json!({"action": "get", "ids": [91]})),
    ] {
        let chat = taken_number();
        chat.old(json!([[57, "there.m57"], [91, "there.m91"]]), json!([]));
        chat.ctx_memory(input).unwrap();
        let expected: &[i64] = if name == "list" { &[] } else { &[57] };
        assert_eq!(chat.left_numbers().0, expected, "{name}");
    }

    // A new memory takes a number the chat knew as another one.
    let chat = Chat::new();
    chat.memory(56, None, PUSH);
    chat.old(json!([[57, "there.m57"]]), json!([]));
    let write = json!({"action": "write", "category": "ARCHITECTURE", "content": PORT});
    assert_eq!(
        chat.ctx_memory(write).unwrap(),
        "Saved memory [ID: 57] in ARCHITECTURE."
    );
    assert_eq!(chat.left(), None);
    chat.update(57).unwrap();
    assert_eq!(chat.text(57), "Corrected.");
}

fn search<T>(chat: &Chat, read: impl FnOnce(&mut Connection, &crate::search::Scope) -> T) -> T {
    let seen = Default::default();
    let scope = crate::search::Scope {
        harness: HARNESS,
        session: SESSION,
        project: Some(PROJECT),
        workspace: None,
        agent: None,
        memory_reader: Default::default(),
        cutoff: i64::MAX,
        visible_messages: None,
        visible_summaries: None,
        seen: &seen,
        memory_enabled: true,
        git_commits_enabled: false,
        git_repository: None,
        semantic: None,
    };
    chat.db.with_connection(|conn| read(conn, &scope))
}

#[test]
fn a_search_for_a_bare_old_number_answers_with_every_meaning() {
    let chat = taken_number();
    let by_ids = |query: &str| {
        search(&chat, |conn, scope| {
            crate::search::by_ids_shown(conn, scope, &json!({"query": query}))
        })
    };
    let (text, shown) = by_ids("#57").unwrap().unwrap();
    assert!(text.contains(PUSH) && text.contains(PORT), "{text}");
    assert!(
        text.contains("57 means two memories in this chat: on this computer it is memory 57; before the move it was the memory that has number 91 here."),
        "{text}"
    );
    assert_eq!(shown, [57, 91]);
    assert_eq!(
        chat.left_numbers().0,
        [57],
        "a search reader writes nothing"
    );

    chat.old(json!([[58, "there.m58"]]), json!([]));
    let (text, shown) = by_ids("58").unwrap().unwrap();
    assert_eq!(
        text,
        "58 was a memory of the other computer and isn't here."
    );
    assert!(shown.is_empty());
    assert!(by_ids("59").is_none(), "an unknown number is searched for");
}

#[test]
fn a_search_result_settles_the_memory_and_note_numbers_it_shows() {
    let chat = taken_number();
    chat.note(5, "session", SESSION, "Check the port again.");
    chat.old(
        json!([[57, "there.m57"], [91, "there.m91"]]),
        json!([[5, null], [6, null]]),
    );
    let found = search(&chat, |conn, scope| {
        crate::search::run(conn, scope, &json!({"query": "port"})).unwrap()
    });
    assert!(
        found.contains("id=91") && found.contains("id=#5"),
        "{found}"
    );
    assert_eq!(chat.left_numbers(), (vec![57], vec![6]));
}

/// A text the size limit cut out of an answer was not shown.
#[test]
fn an_answer_that_was_cut_off_settles_nothing_it_left_out() {
    let long = |what: &str| format!("{what} {}", "x".repeat(60_000));
    let chat = Chat::new();
    chat.memory(57, Some("here.m57"), &long("push"));
    chat.memory(91, Some("there.m57"), &long("port"));
    chat.note(5, "session", SESSION, &long("logo"));
    chat.note(12, "session", SESSION, &long("backup"));
    chat.old(json!([[57, "there.m57"]]), json!([[5, 12]]));
    let shown = chat
        .ctx_memory(json!({"action": "get", "ids": [57]}))
        .unwrap();
    assert!(shown.contains("omitted from this read"));
    chat.ctx_note(json!({"action": "read", "note_ids": [5]}))
        .unwrap();
    assert_eq!(chat.left_numbers(), (vec![57], vec![5]));

    // A call that names more old numbers than one answer can explain learns
    // them over several calls, and changes nothing until it knows them all.
    let chat = Chat::new();
    let numbers: Vec<i64> = (1..=250).collect();
    for number in &numbers {
        chat.memory(
            *number,
            Some(&format!("here.m{number}")),
            &format!("{number} {}", "é".repeat(250)),
        );
    }
    let old: Vec<Value> = numbers
        .iter()
        .map(|number| json!([number, format!("there.m{number}")]))
        .collect();
    chat.old(json!(old), json!([]));
    let archive = json!({"action": "archive", "ids": numbers});
    let mut calls = 0;
    while !chat.left_numbers().0.is_empty() {
        let before = chat.left_numbers().0.len();
        let refused = chat.ctx_memory(archive.clone()).unwrap_err();
        assert!(crate::tool_output::fits(&refused));
        let left = chat.left_numbers().0.len();
        assert_eq!(
            refused.matches("; before the move it was").count(),
            before - left
        );
        assert_eq!(
            left > 0,
            refused.contains(&format!("{left} more numbers of this call"))
        );
        calls += 1;
        assert!(calls <= 250 && left < before);
    }
    assert!(calls > 1);
    assert!(chat.memories().iter().all(|row| row.2 == "active"));
    chat.ctx_memory(archive).unwrap();
    assert!(chat.memories().iter().all(|row| row.2 == "archived"));
}

/// Only what a chat reads with the memory's text settles a number.
#[test]
fn shown_removes_exactly_the_numbers_it_is_given() {
    let chat = Chat::new();
    chat.old(
        json!([[1, "a.m1"], [2, "a.m2"], [2, "b.m2"], [12, null]]),
        json!([[1, 7], [2, null]]),
    );
    let forget = |memories: &[i64], notes: &[i64]| {
        chat.db
            .with_connection(|conn| shown(conn, HARNESS, SESSION, memories, notes))
            .unwrap();
    };
    forget(&[2], &[1]);
    assert_eq!(chat.left_numbers(), (vec![1, 12], vec![2]));
    chat.db
        .with_connection(|conn| shown(conn, HARNESS, "another", &[1], &[]))
        .unwrap();
    assert_eq!(chat.left_numbers(), (vec![1, 12], vec![2]));
    forget(&[1, 12], &[2]);
    let rows: i64 = chat.db.with_connection(|conn| {
        conn.query_row("SELECT count(*) FROM session_moved_numbers", [], |row| {
            row.get(0)
        })
        .unwrap()
    });
    assert_eq!(rows, 0, "an empty list leaves no row");
}

/// 5 was a note that has number 12 here. Here 5 is another note of the chat.
fn taken_note() -> Chat {
    let chat = Chat::new();
    chat.note(5, "session", SESSION, "Ask Leyla about the logo.");
    chat.note(12, "session", SESSION, "Run the backup.");
    chat.old(json!([]), json!([[5, 12]]));
    chat
}

const TAKEN_NOTE: &str = "Nothing was changed. 5 means two notes in this chat: on this computer it is 'Ask Leyla about the logo.'; before the move it was the note that has number 12 here: 'Run the backup.'. Call again with the number you mean.";

fn dismiss(ids: Value) -> Value {
    json!({"action": "dismiss", "note_ids": ids})
}

fn rewrite(id: i64) -> Value {
    json!({"action": "update", "note_ids": [id], "content": "Rewritten."})
}

#[test]
fn a_note_number_without_an_old_meaning_is_the_one_here() {
    let chat = taken_note();
    assert_eq!(
        chat.ctx_note(rewrite(12)).unwrap(),
        "Updated note #12:\nContent: Rewritten."
    );
    assert_eq!(
        chat.ctx_note(dismiss(json!([13]))).unwrap(),
        "Error: Note #13 not found in your session/project or already dismissed."
    );
    assert_eq!(chat.left_numbers().1, [5]);
}

#[test]
fn a_free_note_number_changes_the_note_it_was() {
    let chat = Chat::new();
    chat.note(12, "session", SESSION, "Run the backup.");
    chat.old(json!([]), json!([[5, 12]]));
    let renamed = "Before this chat moved to this computer, 5 was the number of note 12.";
    assert_eq!(
        chat.ctx_note(rewrite(5)).unwrap(),
        format!("Updated note #12:\n{renamed}\nContent: Rewritten.")
    );
    let shown = chat
        .ctx_note(json!({"action": "read", "note_ids": [5]}))
        .unwrap();
    assert!(
        shown.contains("- **#12** · ") && shown.contains(renamed),
        "{shown}"
    );
    assert_eq!(
        chat.ctx_note(dismiss(json!([5]))).unwrap(),
        format!("Note #12 dismissed.\n{renamed}")
    );
    assert_eq!(chat.notes()[0].2, "dismissed");
}

#[test]
fn a_free_note_number_of_a_note_left_behind_is_refused() {
    let chat = taken_note();
    chat.old(json!([]), json!([[8, null]]));
    let before = chat.notes();
    for input in [rewrite(8), dismiss(json!([5, 8]))] {
        assert_eq!(
            chat.ctx_note(input).unwrap_err(),
            "Nothing was changed. 8 is a number from before this chat moved to this computer, and no note here goes by it."
        );
    }
    assert_eq!(chat.notes(), before);
}

#[test]
fn a_taken_note_number_is_refused_with_both_texts_and_the_next_call_goes_through() {
    for (first, second, changed) in [
        (rewrite(5), rewrite(5), 0),
        (dismiss(json!([5])), dismiss(json!([12])), 1),
    ] {
        let chat = taken_note();
        let before = chat.notes();
        assert_eq!(chat.ctx_note(first).unwrap_err(), TAKEN_NOTE);
        assert_eq!(chat.notes(), before);
        chat.ctx_note(second).unwrap();
        let after = chat.notes();
        assert_ne!(after[changed], before[changed]);
        assert_eq!(after[1 - changed], before[1 - changed]);
    }
    // A smart note is the project's and stays behind, so what the number was
    // can't be said.
    let chat = taken_note();
    chat.old(json!([]), json!([[5, null]]));
    assert_eq!(
        chat.ctx_note(rewrite(5)).unwrap_err(),
        "Nothing was changed. 5 is a number from before this chat moved to this computer. Here it is 'Ask Leyla about the logo.'. Call again with the number you mean."
    );
    chat.ctx_note(rewrite(5)).unwrap();
}

#[test]
fn a_note_read_settles_the_numbers_it_shows() {
    let chat = taken_note();
    let shown = chat
        .ctx_note(json!({"action": "read", "note_ids": [5]}))
        .unwrap();
    assert!(
        shown.contains("Ask Leyla about the logo.") && shown.contains("Run the backup."),
        "{shown}"
    );
    assert!(
        shown.contains("5 means two notes in this chat: on this computer it is note 5; before the move it was the note that has number 12 here."),
        "{shown}"
    );
    assert_eq!(chat.left(), None);

    // The page of all notes shows only what fits on it.
    let chat = taken_note();
    chat.old(json!([]), json!([[5, 12], [12, null], [13, null]]));
    chat.ctx_note(json!({"action": "read", "limit": 1}))
        .unwrap();
    assert_eq!(chat.left_numbers().1, [5, 13]);

    // So does the number of a note just written.
    assert!(chat
        .ctx_note(json!({"action": "write", "content": "New."}))
        .unwrap()
        .starts_with("Saved session note #13."));
    assert_eq!(chat.left_numbers().1, [5]);
}

/// A chat that never moved pays one lookup by primary key, whatever it calls.
#[test]
fn a_chat_that_never_moved_pays_one_indexed_lookup_per_call() {
    use std::cell::RefCell;

    thread_local! {
        static STATEMENTS: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
    }
    fn record(event: rusqlite::trace::TraceEvent<'_>) {
        if let rusqlite::trace::TraceEvent::Stmt(_, sql) = event {
            STATEMENTS.with(|all| all.borrow_mut().push(sql.to_owned()));
        }
    }
    let chat = Chat::new();
    chat.memory(57, Some("here.m57"), PUSH);
    chat.memory(58, Some("here.m58"), PORT);
    chat.note(5, "session", SESSION, "Run the backup.");
    chat.db.with_connection(|conn| {
        conn.trace_v2(
            rusqlite::trace::TraceEventCodes::SQLITE_TRACE_STMT,
            Some(record),
        )
        .unwrap();
    });
    let count = |what: &str, call: &dyn Fn()| {
        STATEMENTS.with(|all| all.borrow_mut().clear());
        call();
        let asked: Vec<String> = STATEMENTS.with(|all| {
            all.borrow()
                .iter()
                .filter(|sql| sql.contains("session_moved_numbers"))
                .cloned()
                .collect()
        });
        assert_eq!(asked.len(), 1, "{what}: {asked:#?}");
        assert!(asked[0].trim_start().starts_with("SELECT"), "{what}");
    };
    for input in [
        json!({"action": "update", "ids": [57], "content": "Changed."}),
        json!({"action": "archive", "ids": [57]}),
        json!({"action": "restore", "ids": [57]}),
        json!({"action": "merge", "ids": [57, 58], "content": "Merged."}),
        json!({"action": "get", "ids": [57]}),
        json!({"action": "list"}),
        json!({"action": "write", "category": "ARCHITECTURE", "content": "New."}),
    ] {
        count(&input.to_string(), &|| {
            chat.ctx_memory(input.clone()).unwrap();
        });
    }
    for input in [
        rewrite(5),
        json!({"action": "read", "note_ids": [5]}),
        json!({"action": "read"}),
        json!({"action": "write", "content": "New."}),
        dismiss(json!([5])),
    ] {
        count(&input.to_string(), &|| {
            chat.ctx_note(input.clone()).unwrap();
        });
    }
    count("search", &|| {
        search(&chat, |conn, scope| {
            crate::search::run(conn, scope, &json!({"query": "merged"})).unwrap();
        });
    });
    count("search by number", &|| {
        search(&chat, |conn, scope| {
            crate::search::by_ids_shown(conn, scope, &json!({"query": "57"}));
        });
    });
    let plan: String = chat.db.with_connection(|conn| {
        conn.query_row(
            "EXPLAIN QUERY PLAN SELECT memories, notes FROM session_moved_numbers
              WHERE session_id = 'chat' AND harness = 'pi'",
            [],
            |row| row.get(3),
        )
        .unwrap()
    });
    assert!(
        plan.contains("SEARCH") && plan.contains("session_id=? AND harness=?"),
        "{plan}"
    );
}
