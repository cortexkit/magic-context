//! Database tests that exercise the module or its higher layers.

mod moved_numbers {
    // What the tools do with a number that meant something else before the chat
    // moved here: one test per case, for memories and for notes. The moves that
    // write the lists are tested in `agent_data/moved_numbers_move_tests.rs`.

    use crate::context_db::NoteScope;
    use crate::memory_writes::Writer;
    use crate::moved_numbers::{
        tests::{Chat as DbChat, HARNESS, PROJECT, SESSION},
        *,
    };
    use crate::{memory_tool, notes, replica::wire};
    use rusqlite::Connection;
    use serde_json::{json, Value};
    use std::collections::BTreeSet;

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

    struct Chat(DbChat);

    impl std::ops::Deref for Chat {
        type Target = DbChat;
        fn deref(&self) -> &DbChat {
            &self.0
        }
    }

    impl Chat {
        fn new() -> Self {
            Self(DbChat::new())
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
            visible_summaries: Vec::new(),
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
}

mod migration_117 {
    use crate::context_db::ContextDb;
    use crate::context_migrations::{
        self, cjk_117, cjk_117_tests::*, upgrade_through, KEEPER_VERSION,
    };
    use crate::search::{messages, sources, text, MemoryReader};
    use rusqlite::Connection;

    #[test]
    fn cjk_triggers_reject_writers_without_the_split_function() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mc.db");
        drop(ContextDb::create(&path).unwrap());
        let raw = Connection::open(&path).unwrap();
        let writer = crate::context_db::open_connection(&path, Default::default()).unwrap();

        for (index, insert) in [
            (
                "memories_fts",
                "INSERT INTO memories(id, level, owner_id, category, origin_category, content,
                     normalized_hash, first_seen_at, created_at, updated_at, last_seen_at)
                 VALUES (1, 'project', 'p', 'swe:project-rules', 'PROJECT_RULES', ?1, 'hash', 1, 1, 1, 1)",
            ),
            (
                "primers_fts",
                "INSERT INTO primers(id, project_path, question, answer, created_at, updated_at)
                 VALUES (1, 'p', ?1, ?1, 1, 1)",
            ),
            (
                "git_commits_fts",
                "INSERT INTO git_commits(sha, project_path, short_sha, message, author, committed_at, indexed_at)
                 VALUES ('commit', 'p', 'commit', ?1, 'Ada', 1, 1)",
            ),
        ] {
            let error = raw.execute(insert, ["a中文b"]).unwrap_err();
            assert!(
                matches!(&error, rusqlite::Error::SqliteFailure(_, Some(message)) if message == "no such function: mc_cjk_split"),
                "{index}: {error}"
            );
            writer.execute(insert, ["a中文b"]).unwrap();
            assert_eq!(ids(&writer, index, &text::sanitize_fts_query("中文")), [1]);
        }
    }

    #[test]
    fn cjk_token_phrases_match_in_all_four_indexes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mc.db");
        let conn = store_116(&path);
        for (n, &(word, body)) in SAMPLES.iter().enumerate() {
            let id = (n + 1) as i64;
            put(&conn, id, body);
            for index in INDEXES {
                assert!(!ids(&conn, index, &text::sanitize_fts_query(word)).contains(&id));
            }
        }
        // Both characters occur, but not at consecutive token positions.
        put(&conn, 20, "甲中甲文乙");
        drop(conn);
        let db = ContextDb::open(&path).unwrap();
        db.with_connection(|conn| {
            integrity(conn);
            assert!(ids(
                conn,
                "message_history_fts",
                &text::sanitize_fts_query("中文")
            )
            .is_empty());
        });
        crate::upkeep::cjk_reindex::run(&path).unwrap();
        db.with_connection(|conn| {
            integrity(conn);
            for (n, &(word, body)) in SAMPLES.iter().enumerate() {
                let id = (n + 1) as i64;
                let query = text::sanitize_fts_query(word);
                for index in INDEXES {
                    assert!(
                        ids(conn, index, &query).contains(&id),
                        "{index}: {word} in {body}"
                    );
                    if word == "中文" {
                        assert!(
                            !ids(conn, index, &query).contains(&20),
                            "{index}: nonconsecutive tokens"
                        );
                    }
                }
                let hits = messages::app_page(
                    conn,
                    &crate::storage_name::StorageId::own("s"),
                    word,
                    0,
                    20,
                );
                assert!(!format!("{hits:?}").contains('\u{2063}'));
                assert!(
                    hits.iter().any(|hit| hit.content == body),
                    "{word}: {hits:?}"
                );
                let (memories, _) = sources::search_memories(
                    conn,
                    sources::MemoryOwners {
                        project: Some("p"),
                        workspace: None,
                        agent: None,
                        reader: &MemoryReader::default(),
                    },
                    word,
                    20,
                    &Default::default(),
                    None,
                    None,
                    None,
                );
                let primers = sources::search_primers(conn, "p", word, 20, None, None, None);
                let commits = sources::search_commits(conn, "p", word, 20, None, None, None);
                assert!(memories
                    .iter()
                    .any(|hit| hit.id == id && hit.content == body));
                assert!(primers
                    .iter()
                    .any(|hit| hit.id == id && hit.content.contains(body)));
                assert!(commits.iter().any(|hit| hit.content.contains(body)));
                assert!(!format!("{memories:?}{primers:?}{commits:?}").contains('\u{2063}'));
            }
            for word in ["中文", "かな", "학교"] {
                assert!(!text::relaxed_fts_query(&format!("is it {word}")).is_empty());
                assert_eq!(
                    text::relaxed_fts_query(word),
                    text::sanitize_fts_query(word)
                );
            }
        });
    }

    #[test]
    fn cjk_live_writers_insert_update_and_remove_postings() {
        use cortexkit_role_compaction::{
            part::{Part, PartBody},
            read::{Entry, Role},
        };

        let mut conn = ContextDb::fresh_in_memory();
        put(&conn, 1, "x中文b");
        let entry = |body: &str| {
            Entry::new(
                1,
                "m",
                Role::User,
                1,
                vec![Part::new(
                    "p",
                    PartBody::Text {
                        text: body.to_owned().into(),
                    },
                )],
            )
        };
        messages::index(&mut conn, "pi", "live", &[entry("x中文b")]).unwrap();
        for index in &INDEXES[..3] {
            assert_eq!(ids(&conn, index, &text::sanitize_fts_query("中文")), [1]);
        }
        assert_eq!(
            messages::app_page(
                &conn,
                &crate::storage_name::StorageId::own("live"),
                "中文",
                0,
                10
            )[0]
            .content,
            "x中文b"
        );
        conn.execute_batch(
            "UPDATE memories SET content='x학교b' WHERE id=1;
             UPDATE primers SET question='x학교b', answer='x학교b' WHERE id=1;
             UPDATE git_commits SET message='x학교b' WHERE sha='1';",
        )
        .unwrap();
        messages::index(&mut conn, "pi", "live", &[entry("x학교b")]).unwrap();
        for index in &INDEXES[..3] {
            assert_eq!(
                ids(&conn, index, &text::sanitize_fts_query("학교")).len(),
                1,
                "{index} did not index the update"
            );
            assert!(ids(&conn, index, &text::sanitize_fts_query("中文")).is_empty());
        }
        assert_eq!(
            messages::app_page(
                &conn,
                &crate::storage_name::StorageId::own("live"),
                "학교",
                0,
                10
            )[0]
            .content,
            "x학교b"
        );
        conn.execute_batch("DELETE FROM memories; DELETE FROM primers; DELETE FROM git_commits;")
            .unwrap();
        for index in &INDEXES[..3] {
            assert!(ids(&conn, index, &text::sanitize_fts_query("학교")).is_empty());
        }
        integrity(&conn);
    }

    fn english_rows(conn: &Connection) -> Vec<Vec<Vec<rusqlite::types::Value>>> {
        INDEXES
            .into_iter()
            .map(|index| {
                let mut query = conn.prepare(&format!(
                    "SELECT rowid, *, bm25({index}) FROM {index} WHERE {index} MATCH 'zebra' ORDER BY rank, rowid"
                )).unwrap();
                let columns = query.column_count();
                let rows = query.query_map([], |row| {
                    (0..columns).map(|column| row.get(column)).collect()
                }).unwrap();
                rows.collect::<Result<_, _>>().unwrap()
            })
            .collect()
    }

    #[test]
    fn cjk_upgrade_preserves_english_bytes_and_bm25_order_with_global_memories() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mc.db");
        let mut conn = store_116(&path);
        put(&conn, 1, "zebra quiet punctuation; café λ");
        put(&conn, 2, "zebra zebra");
        conn.execute_batch(
            "INSERT INTO memories(id, level, owner_id, category, origin_category, content,
               normalized_hash, first_seen_at, created_at, updated_at, last_seen_at, status, revision)
             VALUES (3, 'global', 'user', 'swe:project-rules', 'PROJECT_RULES', 'zebra',
                     'global', 1, 1, 1, 1, 'active', 1);",
        )
        .unwrap();
        let before = english_rows(&conn);
        assert_eq!(ids(&conn, "memories_fts", "zebra"), [2, 1]);
        assert_eq!(text::sanitize_fts_query("zebra café"), "\"zebra\" \"café\"");
        assert_eq!(
            upgrade_through(&mut conn, KEEPER_VERSION, 117).unwrap(),
            117
        );
        assert_eq!(english_rows(&conn), before);
        let db = ContextDb::open(&path).unwrap();
        crate::upkeep::cjk_reindex::run(&path).unwrap();
        db.with_connection(|conn| assert_eq!(english_rows(conn), before));
    }

    fn planner_stats(conn: &Connection, shadow: bool) -> Vec<(String, Option<String>, String)> {
        conn.prepare(
            "SELECT tbl, idx, stat FROM sqlite_stat1
                      WHERE (tbl IN ('primers_fts_config', 'primers_fts_data')) = ?1
                      ORDER BY tbl, idx, stat",
        )
        .unwrap()
        .query_map([shadow], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
    }

    #[test]
    fn cjk_rollback_restores_116_schema_and_rows_on_a_copy() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source.db");
        let conn = store_116(&source);
        put(&conn, 1, "zebra café");
        put(&conn, 2, "a中文b");
        conn.execute("UPDATE memories SET level = 'global' WHERE id = 2", [])
            .unwrap();
        conn.execute_batch("ANALYZE memories;").unwrap();
        let ordinary_stats = planner_stats(&conn, false);
        assert!(ordinary_stats
            .iter()
            .any(|(table, _, _)| table == "memories"));
        let before = english_rows(&conn);
        let old_schema = schema(&conn);
        let copy = dir.path().join("mc.db");
        conn.execute("VACUUM INTO ?1", [copy.to_str().unwrap()])
            .unwrap();
        let migrated = ContextDb::open(&copy).unwrap();
        migrated.with_connection(|conn| {
            assert_eq!(planner_stats(conn, false), ordinary_stats);
            assert!(planner_stats(conn, true).is_empty());
        });
        crate::upkeep::cjk_reindex::run(&copy).unwrap();
        migrated.with_connection(|conn| {
            assert!(ids(
                conn,
                "message_history_fts",
                &text::sanitize_fts_query("中文")
            )
            .contains(&2))
        });
        drop(migrated);
        crate::context_db::rewind_126_for_tests(&copy);
        crate::context_db::rollback_context_125(&copy).unwrap();
        crate::context_db::rollback_context_124(&copy).unwrap();
        crate::context_db::rollback_context_123(&copy).unwrap();
        crate::context_db::rollback_context_122(&copy).unwrap();
        crate::context_db::rollback_context_121(&copy).unwrap();
        crate::context_db::rollback_context_120(&copy).unwrap();
        crate::context_db::rollback_context_119(&copy).unwrap();
        crate::context_db::rollback_context_118(&copy).unwrap();
        cjk_117::check_rollback_context_117(&copy).unwrap();
        cjk_117::rollback_context_117(&copy).unwrap();
        let restored = Connection::open(&copy).unwrap();
        assert_eq!(
            context_migrations::live_schema_version(&restored).unwrap(),
            KEEPER_VERSION
        );
        assert_eq!(schema(&restored), old_schema);
        assert_eq!(
            restored
                .query_row(
                    "SELECT content FROM message_history_fts WHERE rowid = 2",
                    [],
                    |row| row.get::<_, String>(0)
                )
                .unwrap(),
            "a中文b"
        );
        assert_eq!(
            restored
                .query_row(
                    "SELECT message FROM git_commits_fts WHERE rowid = 2",
                    [],
                    |row| row.get::<_, String>(0)
                )
                .unwrap(),
            "a中文b"
        );
        assert_eq!(
            restored
                .query_row(
                    "SELECT COUNT(*) FROM schema_migrations_meta WHERE key = 'cjk_reindex'",
                    [],
                    |row| row.get::<_, i64>(0)
                )
                .unwrap(),
            0
        );
        assert_eq!(english_rows(&restored), before);
        assert_eq!(planner_stats(&restored, false), ordinary_stats);
        assert!(planner_stats(&restored, true).is_empty());
        // Schema 116 can write and index original text without the new function.
        put(&restored, 3, "plain zebra");
        assert!(ids(&restored, "memories_fts", "zebra").contains(&3));
        assert_eq!(
            context_migrations::live_schema_version(&conn).unwrap(),
            KEEPER_VERSION
        );
    }

    #[test]
    #[ignore = "migration timing on a large synthetic fixture"]
    fn cjk_migration_time_on_50000_memories_200000_history_rows() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mc.db");
        let conn = store_116(&path);
        conn.execute_batch(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i < 50000)
             INSERT INTO memories(id, level, owner_id, category, origin_category, content,
                normalized_hash, first_seen_at, created_at, updated_at, last_seen_at, status, revision)
             SELECT i, 'project', 'p', 'swe:project-rules', 'PROJECT_RULES',
                'Keep settings documented and shared with the rest of the team. ' ||
                CASE WHEN i % 100 = 0 THEN 'この記憶は長く残る。' ELSE 'Preserve the historical record.' END,
                i, 1, 1, 1, 1, 'active', 1 FROM n;
             WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i < 200000)
             INSERT INTO message_history_fts(rowid, session_id, message_ordinal, message_id, role, content)
             SELECT i, 'fixture', i, 'fixture-' || i, 'assistant',
                'The test run confirmed that all of the fixture rows were available for verification. ' ||
                CASE WHEN i % 100 = 0 THEN 'この記憶は長く残る。' ELSE 'The result stays in history.' END
             FROM n;",
        ).unwrap();
        drop(conn);
        let started = std::time::Instant::now();
        let db = ContextDb::open(&path).unwrap();
        eprintln!(
            "cjk migration (50,000 memories / 200,000 history rows): {:.3} s",
            started.elapsed().as_secs_f64()
        );
        db.with_connection(|conn| {
            for (table, count) in [("memories_fts", 50_000), ("message_history_fts", 200_000)] {
                assert_eq!(
                    conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| row
                        .get::<_, i64>(0))
                        .unwrap(),
                    count
                );
            }
            assert!(ids(
                conn,
                "message_history_fts",
                &text::sanitize_fts_query("記憶")
            )
            .is_empty());
        });
    }

    /// Writes made while the store is at schema 117, then the same logical writes
    /// on a 116 store. History rows carry what each schema's writer would store.
    fn later_writes(conn: &Connection, split_history: bool) {
        put(conn, 5, "新しい記憶 zebra");
        memory(conn, 14, "global", "late global 中文");
        conn.execute_batch(
            "UPDATE memories SET content = 'zebra again' WHERE id = 2;
             DELETE FROM memories WHERE id = 3;
             DELETE FROM primers WHERE id = 3;
             UPDATE primers SET question = '学校の質問' WHERE id = 2;",
        )
        .unwrap();
        let body = "late 学校 row";
        let stored = if split_history {
            crate::cjk::cjk_split(body).into_owned()
        } else {
            body.to_owned()
        };
        history(conn, 22, &stored);
    }

    #[test]
    fn review_cjk_117_upgrade_walk_and_rollback_round_trip_exactly() {
        let dir = tempfile::tempdir().unwrap();
        let pristine_path = dir.path().join("pristine.db");
        let pristine = mixed_116(&pristine_path);
        let path = dir.path().join("mc.db");
        let source = mixed_116(&path);
        assert_eq!(all_postings(&source), all_postings(&pristine));
        let english = |conn: &Connection| -> Vec<Vec<(i64, f64)>> {
            INDEXES
                .iter()
                .map(|index| ranked(conn, index, "zebra"))
                .collect()
        };
        let english_116 = english(&source);
        // Non-CJK documents keep byte-identical postings through the upgrade.
        let plain_docs = |rows: Vec<(String, i64, String, i64)>, docs: &[i64]| {
            rows.into_iter()
                .filter(|row| docs.contains(&row.1))
                .collect::<Vec<_>>()
        };
        let plain_116 = plain_docs(postings(&source, "memories_fts"), &[13]);
        drop(source);

        let db = ContextDb::open(&path).unwrap();
        db.with_connection(|conn| {
            integrity(conn);
            assert_eq!(plain_docs(postings(conn, "memories_fts"), &[13]), plain_116);
            // Global memories stay out of the index.
            let docs: std::collections::BTreeSet<i64> = postings(conn, "memories_fts")
                .into_iter()
                .map(|row| row.1)
                .collect();
            assert_eq!(docs, [1, 2, 3, 4, 13].into_iter().collect());
            // The English hit sets are unchanged (their order is checked by
            // review_cjk_117_english_rank_order_unchanged_beside_cjk_documents).
            let sets = |hits: &Vec<Vec<(i64, f64)>>| -> Vec<std::collections::BTreeSet<i64>> {
                hits.iter()
                    .map(|hits| hits.iter().map(|h| h.0).collect())
                    .collect()
            };
            assert_eq!(sets(&english(conn)), sets(&english_116));
        });
        crate::upkeep::cjk_reindex::run(&path).unwrap();
        db.with_connection(|conn| {
            integrity(conn);
            for (index, id, word) in [
                ("memories_fts", 1, "記憶"),
                ("primers_fts", 1, "かな"),
                ("message_history_fts", 21, "中立"),
            ] {
                assert!(
                    ids(conn, index, &text::sanitize_fts_query(word)).contains(&id),
                    "{index}: {word}"
                );
            }
            let commits: Vec<String> = conn
                .prepare(
                    "SELECT sha FROM git_commits_fts WHERE git_commits_fts MATCH ?1 ORDER BY sha",
                )
                .unwrap()
                .query_map([text::sanitize_fts_query("中文")], |r| r.get(0))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            assert_eq!(commits, ["2", "4"]);
            later_writes(conn, true);
            integrity(conn);
        });
        drop(db);
        later_writes(&pristine, false);

        crate::context_db::rewind_126_for_tests(&path);
        crate::context_db::rollback_context_125(&path).unwrap();
        crate::context_db::rollback_context_124(&path).unwrap();
        crate::context_db::rollback_context_123(&path).unwrap();
        crate::context_db::rollback_context_122(&path).unwrap();
        crate::context_db::rollback_context_121(&path).unwrap();
        crate::context_db::rollback_context_120(&path).unwrap();
        crate::context_db::rollback_context_119(&path).unwrap();
        crate::context_db::rollback_context_118(&path).unwrap();
        cjk_117::check_rollback_context_117(&path).unwrap();
        cjk_117::rollback_context_117(&path).unwrap();
        let restored = Connection::open(&path).unwrap();
        assert_eq!(
            context_migrations::live_schema_version(&restored).unwrap(),
            KEEPER_VERSION
        );
        let differing = |left: Vec<(String, String)>, right: Vec<(String, String)>| {
            let left: std::collections::BTreeSet<_> = left.into_iter().collect();
            let right: std::collections::BTreeSet<_> = right.into_iter().collect();
            (
                left.difference(&right).cloned().collect::<Vec<_>>(),
                right.difference(&left).cloned().collect::<Vec<_>>(),
            )
        };
        assert_eq!(
            differing(schema(&restored), schema(&pristine)),
            (Vec::new(), Vec::new()),
            "schema entries only after rollback, only in the untouched 116 store"
        );
        external_integrity(&restored);
        external_integrity(&pristine);
        assert_eq!(all_postings(&restored), all_postings(&pristine));
        assert_eq!(english(&restored), english(&pristine));
        let meta = |conn: &Connection| -> Vec<(String, String)> {
            conn.prepare("SELECT key, value FROM schema_migrations_meta ORDER BY key")
                .unwrap()
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap()
        };
        assert_eq!(meta(&restored), meta(&pristine));
    }

    fn english_results_across_migration(neighbor: &str, check_order: bool) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mc.db");
        let conn = store_116(&path);
        memory(&conn, 1, "project", "zebra");
        memory(
            &conn,
            2,
            "project",
            "zebra zebra alpha beta gamma delta epsilon zeta eta theta",
        );
        memory(&conn, 3, "project", neighbor);
        for id in 4..9 {
            memory(&conn, id, "project", "filler words here");
        }
        history(&conn, 1, "zebra");
        history(
            &conn,
            2,
            "zebra zebra alpha beta gamma delta epsilon zeta eta theta",
        );
        history(&conn, 3, neighbor);
        for id in 4..9 {
            history(&conn, id, "filler words here");
        }
        let indexes = ["memories_fts", "message_history_fts"];
        let before = indexes.map(|index| ids(&conn, index, "zebra"));
        drop(conn);
        let db = ContextDb::open(&path).unwrap();
        crate::upkeep::cjk_reindex::run(&path).unwrap();
        db.with_connection(|conn| {
            for (index, mut expected) in indexes.into_iter().zip(before) {
                let mut actual = ids(conn, index, "zebra");
                assert_eq!(expected.len(), 2, "{index}: expected two English hits");
                // Splitting CJK changes average document length, which can move
                // English hits in relevance order without changing which rows match.
                if !check_order {
                    expected.sort_unstable();
                    actual.sort_unstable();
                }
                assert_eq!(actual, expected, "{index}");
            }
        });
    }

    #[test]
    fn review_cjk_117_keeps_english_hit_sets_beside_cjk_documents() {
        english_results_across_migration(&"这是一段很长的中文说明".repeat(100), false);
    }

    #[test]
    fn review_cjk_117_keeps_english_hit_order_without_cjk_documents() {
        english_results_across_migration(&"This is a long English description. ".repeat(100), true);
    }

    /// Run the background walk over `rows` history rows while a foreground
    /// connection with the production busy timeout makes a small write every few
    /// milliseconds. Returns (walk seconds, writes, busy failures, slowest write).
    fn walk_against_foreground(
        rows: i64,
        body: impl Fn(i64) -> String,
    ) -> (f64, usize, usize, f64) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mc.db");
        let db = ContextDb::create(&path).unwrap();
        db.with_connection(|conn| {
            let tx = conn.transaction().unwrap();
            for id in 1..=rows {
                history(&tx, id, &body(id));
            }
            tx.execute(
                "INSERT OR REPLACE INTO schema_migrations_meta(key, value) VALUES (?1, '0')",
                [cjk_117::CURSOR],
            )
            .unwrap();
            // A scratch table for the probe's writes: schema_migrations_meta
            // refuses keys it doesn't classify.
            tx.execute_batch("CREATE TABLE review_probe(i INTEGER)")
                .unwrap();
            tx.commit().unwrap();
        });
        let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let writer = {
            let done = done.clone();
            let path = path.clone();
            std::thread::spawn(move || {
                let db = ContextDb::open(&path).unwrap();
                let (mut writes, mut busy, mut slowest) = (0usize, 0usize, 0f64);
                while !done.load(std::sync::atomic::Ordering::SeqCst) {
                    let started = std::time::Instant::now();
                    let result = db.with_connection(|conn| {
                        conn.execute("INSERT INTO review_probe(i) VALUES (?1)", [writes as i64])
                    });
                    slowest = slowest.max(started.elapsed().as_secs_f64());
                    writes += 1;
                    if let Err(error) = result {
                        assert_eq!(
                            error.sqlite_error_code(),
                            Some(rusqlite::ErrorCode::DatabaseBusy),
                            "{error}"
                        );
                        busy += 1;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                (writes, busy, slowest)
            })
        };
        std::thread::sleep(std::time::Duration::from_millis(50));
        let started = std::time::Instant::now();
        crate::upkeep::cjk_reindex::run(&path).unwrap();
        let walked = started.elapsed().as_secs_f64();
        done.store(true, std::sync::atomic::Ordering::SeqCst);
        let (writes, busy, slowest) = writer.join().unwrap();
        db.with_connection(|conn| integrity(conn));
        (walked, writes, busy, slowest)
    }

    #[test]
    #[ignore = "measures foreground writer contention on a large synthetic fixture"]
    fn review_cjk_117_walk_never_starves_foreground_writers() {
        let mut report = Vec::new();
        for (name, rows, body) in [
            (
                "non-CJK (Turkish) rows",
                200_000,
                Box::new(|id: i64| {
                    format!("{id}: Değişiklikleri gözden geçirdim; testler çalıştı ve sonuçlar kaydedildi. {}", "Ayrıntılar aşağıda. ".repeat(10))
                }) as Box<dyn Fn(i64) -> String>,
            ),
            (
                "CJK-heavy rows",
                5_000,
                Box::new(|id: i64| {
                    format!(
                        "{id} {}",
                        "这是一段很长的中文说明，包含很多汉字。".repeat(100)
                    )
                }) as Box<dyn Fn(i64) -> String>,
            ),
        ] {
            let (walked, writes, busy, slowest) = walk_against_foreground(rows, body);
            let line = format!(
                "{name}: {rows} rows walked in {walked:.2} s ({:.0} rows/s); foreground writes {writes}, busy failures {busy}, slowest {:.0} ms",
                rows as f64 / walked,
                slowest * 1000.0
            );
            eprintln!("{line}");
            report.push((line, busy));
        }
        assert!(report.iter().all(|(_, busy)| *busy == 0), "{report:#?}");
    }
}

mod keeper {
    use crate::keeper_protect::tests::protection;
    use crate::memory_tool::run;
    use crate::memory_writes::get_memory;
    use crate::memory_writes::person::{self, Edit, LeftAlone};
    use crate::memory_writes::restore::tests::*;
    use rusqlite::{params, Connection};
    use serde_json::json;

    #[test]
    fn real_single_entry_undo_is_not_keeper_protection_but_a_prior_edit_is() {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = test_store(&dir);
        let automated = memory(&mut conn, "Only the keeper changed this text");
        let edited = memory(&mut conn, "A person changed this memory first");
        let edited_target = target(&conn, edited);
        person::edit(
            &mut conn,
            &owner(),
            edited_target,
            &Edit {
                importance: Some(81),
                ..Edit::default()
            },
        )
        .unwrap();
        for id in [automated, edited] {
            keeper_change(&mut conn, &[id], "retire", None, |tx, _| {
                tx.execute(
                    "UPDATE memories SET status = 'archived' WHERE id = ?1",
                    [id],
                )
                .unwrap();
            });
            let archived = target(&conn, id);
            let entry = person::entry(&conn, id, archived.revision)
                .unwrap()
                .unwrap();
            person::undo(&mut conn, &owner(), archived, &entry).unwrap();
        }
        let check = |conn: &Connection| {
            assert_eq!(
                get_memory(conn, automated).unwrap().unwrap().status,
                "active"
            );
            assert_eq!(protection(conn, automated), (false, true, true));
            assert_eq!(get_memory(conn, edited).unwrap().unwrap().status, "active");
            assert_eq!(protection(conn, edited), (true, true, true));
        };
        check(&conn);
        check(&reopen(conn, &dir));
    }

    #[test]
    fn keeper_run_undo_restores_the_row_and_successor_but_not_keep_or_later_edits() {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = test_store(&dir);
        let source = memory(&mut conn, "Merged source from this run");
        let survivor = memory(&mut conn, "Merged survivor from this run");
        let ends = memory(&mut conn, "Memory with an end condition");
        let kept = memory(&mut conn, "A keep was recorded for this memory");
        let edited = memory(&mut conn, "This memory was edited after the run");
        let original_expiry = 1_900_000_000_000_i64;
        conn.execute(
            "UPDATE memories SET metadata_json = '{\"label\":\"stay\"}', expires_at = ?2 WHERE id = ?1",
            params![ends, original_expiry],
        )
        .unwrap();
        keeper_merge(&mut conn, source, survivor);
        keeper_change(&mut conn, &[ends], "ends_with", None, |tx, _| {
            tx.execute("UPDATE memories SET metadata_json = json_set(metadata_json, '$.until', 'branch is retired'),
                            expires_at = ?2 WHERE id = ?1", params![ends, original_expiry - 86_400_000]).unwrap();
        });
        keeper_change(&mut conn, &[edited], "ends_with", None, |tx, _| {
            tx.execute(
                "UPDATE memories SET expires_at = ?2 WHERE id = ?1",
                params![edited, original_expiry],
            )
            .unwrap();
        });
        conn.execute(
            "UPDATE memories SET verified_at = 1234567 WHERE id = ?1",
            [kept],
        )
        .unwrap();
        run(
            &mut conn,
            &WRITER,
            &json!({"action":"update", "ids":[edited], "content":"Later agent text"}),
        )
        .unwrap();
        let after_agent_edit = get_memory(&conn, edited).unwrap().unwrap();

        let mut conn = reopen(conn, &dir);
        let plan = person::plan_run_undo(&conn, &owner(), KEEPER_RUN).unwrap();
        assert_eq!(plan.left, vec![(edited, LeftAlone::ChangedAfter)]);
        assert_eq!(
            plan.restore
                .iter()
                .map(|(target, _)| target.id)
                .collect::<Vec<_>>(),
            vec![source, survivor, ends]
        );
        // All three memories have been shared and have no outgoing changes
        // yet. Removing the source's successor link also captures the survivor.
        crate::replica::test_support::mark_sent(&conn);
        person::undo_run(&mut conn, &owner(), KEEPER_RUN, &plan).unwrap();
        for (before, _) in &plan.restore {
            assert_eq!(target(&conn, before.id).revision, before.revision + 65_537);
        }

        let check = |conn: &Connection| {
            let restored = get_memory(conn, source).unwrap().unwrap();
            assert_eq!(
                (restored.status.as_str(), restored.superseded_by_memory_id),
                ("active", None)
            );
            let links: i64 = conn
                .query_row(
                    "SELECT count(*) FROM memory_successor_links WHERE source_id = ?1",
                    [source],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(links, 0);
            assert_eq!(
                get_memory(conn, survivor).unwrap().unwrap().merged_from,
                None
            );
            let (metadata, expiry): (String, i64) = conn
                .query_row(
                    "SELECT metadata_json, expires_at FROM memories WHERE id = ?1",
                    [ends],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .unwrap();
            assert_eq!(metadata, r#"{"label":"stay"}"#);
            assert_eq!(expiry, original_expiry);
            let verified: (i64, i64) = conn
                .query_row(
                    "SELECT verified_at, revision FROM memories WHERE id = ?1",
                    [kept],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .unwrap();
            assert_eq!(verified, (1234567, 1));
            assert_eq!(get_memory(conn, edited).unwrap().unwrap(), after_agent_edit);
            for id in [source, survivor, ends] {
                assert_eq!(protection(conn, id), (false, true, true), "memory {id}");
            }
            assert_eq!(protection(conn, kept), (false, false, false));
        };
        check(&conn);
        check(&reopen(conn, &dir));
    }
}

mod fetch_render {
    /// A task document that places another kind's output contract, or the
    /// summarizer's, is refused at check: it would ask the task's model for a
    /// reply its run's parser does not read.
    #[tokio::test(start_paused = true)]
    async fn a_task_document_placing_another_kinds_output_contract_is_refused_at_check() {
        let refused = |task: &str, frame: &str| {
            vec![format!(
                "@cortexkit/memory-swe 9.9.9: its nightly task {task} places the output contract {frame}, which is not its own"
            )]
        };
        for (task, role, placed, expected) in [
            (
                "swe:curate",
                "user",
                "classify-memories.output-contract",
                refused("swe:curate", "dreamer/classify-memories.output-contract"),
            ),
            (
                "swe:keeper",
                "system",
                "verify.output-contract",
                refused("swe:keeper", "dreamer/verify.output-contract"),
            ),
            (
                "swe:keeper",
                "system",
                "historian/output-contract",
                refused("swe:keeper", "historian/output-contract"),
            ),
            // Its own contract placed once more is the module's own text, and
            // what its parser reads.
            ("swe:curate", "user", "curate.output-contract", vec![]),
        ] {
            let line = format!("\u{27e6}mc:{placed}\u{27e7}");
            assert_eq!(
                checked(&swe_with_task_line(task, role, &line)).await,
                expected,
                "{task} {role}: {placed}"
            );
        }
    }
    use crate::memory_profile::fetch::render_tests::{checked, with_line};
    use crate::memory_profile::pack_fixtures::Built;
    use crate::memory_profile::{bundled, list, text};

    /// The software pack republished at 9.9.9 with `line` added to the last
    /// file of the document task `task_id`'s run reads for prompt role `role`.
    fn swe_with_task_line(task_id: &str, role: &str, line: &str) -> Built {
        let swe = if task_id == "swe:verify" {
            &crate::memory_profile::legacy_swe_packages()[1]
        } else {
            &bundled::packages()[1]
        };
        let task = list(&swe.env["body"], "tasks")
            .iter()
            .find(|task| task["id"] == task_id)
            .unwrap();
        let document =
            crate::dreamer::task::run_document(text(task, "kind"), task_id, &task["prompts"], role)
                .unwrap();
        let file = list(&swe.env["body"]["prompts"][&document], "sections")
            .iter()
            .filter_map(|section| section["file"].as_str())
            .next_back()
            .unwrap()
            .to_owned();
        with_line(swe, &file, line)
    }

    /// A task document that places another run's input frame passes every
    /// other check and would fail every run of its task, which fills only its
    /// own input frame: the check renders each document with exactly the frame
    /// the run fills, and refuses it naming the task and the frame.
    #[tokio::test(start_paused = true)]
    async fn a_task_document_placing_a_frame_its_run_does_not_fill_is_refused_at_check() {
        let refused = |task: &str, frame: &str| {
            vec![format!(
                "@cortexkit/memory-swe 9.9.9: its nightly task {task} places the frame {frame}, which its run does not fill"
            )]
        };
        for (task, role, frame, expected) in [
            (
                "swe:keeper",
                "system",
                "verify.input",
                refused("swe:keeper", "dreamer/verify.input"),
            ),
            (
                "swe:keeper",
                "user",
                "classify-memories.input",
                refused("swe:keeper", "dreamer/classify-memories.input"),
            ),
            // A memory with a diff: its message must not place the frame of a
            // memory without one.
            (
                "swe:verify",
                "user",
                "verify.input",
                refused("swe:verify", "dreamer/verify.input"),
            ),
            (
                "swe:verify",
                "user_without_diff",
                "verify.input.with-diff",
                refused("swe:verify", "dreamer/verify.input.with-diff"),
            ),
            // Its own output contract is static text: no run fills it, and none
            // needs to.
            ("swe:keeper", "system", "keeper.output-contract", vec![]),
        ] {
            let line = format!("\u{27e6}mc:{frame}\u{27e7}");
            assert_eq!(
                checked(&swe_with_task_line(task, role, &line)).await,
                expected,
                "{task} {role}: {frame}"
            );
        }
    }
}

mod fetch_refusal {
    use crate::db_joined_tests::fetch::recorded;
    use crate::memory_pack_service::entorhinal_packs::decode;
    use crate::memory_profile::fetch::{
        tests::{failure, load, loader},
        ReadError, REFUSED_FOR,
    };
    use crate::memory_profile::pack_fixtures::{legal, Fake};
    use std::time::Duration;

    #[tokio::test(start_paused = true)]
    async fn a_final_refusal_is_not_retried_and_a_new_load_waits_a_minute() {
        let from_samples =
            |case| decode(recorded(case)["reply_bytes"].as_str().unwrap().as_bytes()).unwrap_err();
        for error in [
            from_samples("member_not_found"),
            from_samples("catalog_consumer_required"),
            ReadError::Refused("version_tombstoned".into()),
            ReadError::Refused("blob_corrupt".into()),
            ReadError::Refused("a_code_this_build_does_not_know".into()),
        ] {
            let pack = legal(|_| {});
            let fake = Fake::serving(&[&pack]);
            fake.always("ck.json", error.clone());
            let loader = loader();
            let failure = failure(load(&loader, &fake, &pack, &[]).await);
            assert!(!failure.retried, "{error:?}");
            assert_eq!(fake.read_count(), 1, "{error:?}: tried once");
            tokio::time::sleep(REFUSED_FOR - Duration::from_millis(1)).await;
            assert_eq!(load(&loader, &fake, &pack, &[]).await.unwrap_err(), failure);
            assert_eq!(fake.read_count(), 1, "{error:?}: remembered for a minute");
            tokio::time::sleep(Duration::from_millis(1)).await;
            fake.heal("ck.json");
            load(&loader, &fake, &pack, &[]).await.unwrap();
        }
    }
}

#[path = "context_migrations_108_tests.rs"]
mod migration_108;
#[path = "context_migrations_123_tests.rs"]
mod migration_123;
#[path = "rehearsal_migration_118_tests.rs"]
mod rehearsal_migration_118;
#[path = "memory_save_ended_tests.rs"]
pub(crate) mod save_ended_tests;

mod damaged_summaries {
    use crate::context_db::damaged_summaries::{
        sweep,
        tests::{copy_of, known, store},
    };
    use serde_json::json;

    #[test]
    fn a_start_deletes_only_the_copies_of_chats_that_are_gone() {
        let (_dir, db) = store();
        let gone = copy_of(&db, "pi", "gone");
        let here = copy_of(&db, "pi", "here");
        known(&db, "pi", "here");
        let unfinished = here.with_file_name(".unfinished.json.1.2.0.tmp");
        std::fs::write(&unfinished, "words of the chat").unwrap();
        // The rows of a chat that went on under another harness have its new name.
        let moved = copy_of(&db, "pi", "before");
        known(&db, "broca", "after");
        let record = json!({
            "version": 3, "state": "moved", "source_runner_entries": true,
            "source_harness": "pi", "source_session": "before",
            "runner": "broca", "harness": "broca", "session": "after",
        })
        .to_string();
        db.with_connection(|conn| {
            for (harness, session) in [("pi", "before"), ("broca", "after")] {
                conn.execute(
                    "INSERT INTO schema_migrations_meta(key, value) VALUES (?1, ?2)",
                    [crate::move_in::fence_key(harness, session), record.clone()],
                )
                .unwrap();
            }
        });

        sweep(&db.path, crate::start::damaged_chat_gone);
        assert!(!gone.exists());
        assert!(!unfinished.exists());
        assert!(here.exists());
        assert!(moved.exists(), "the chat goes on");

        db.with_connection(|conn| {
            conn.execute(
                "DELETE FROM session_projects WHERE session_id = 'after'",
                [],
            )
        })
        .unwrap();
        sweep(&db.path, crate::start::damaged_chat_gone);
        assert!(!moved.exists());
        assert!(here.exists());
    }
}

mod migration_112 {
    use crate::context_db::SCHEMA_VERSION;
    use crate::context_migrations::tests_112::objects;

    #[test]
    fn a_store_ck_mc_creates_has_the_replication_tables_and_no_engram_sync() {
        let dir = tempfile::tempdir().unwrap();
        let db =
            crate::context_db::ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
        let (version, names) = db.with_connection(|conn| {
            (
                crate::context_db::live_schema_version(conn).unwrap(),
                objects(conn)
                    .into_iter()
                    .map(|(_, name)| name)
                    .collect::<Vec<_>>(),
            )
        });
        assert_eq!(version, i64::from(SCHEMA_VERSION));
        assert!(names.iter().any(|name| name == "replica_outbox"));
        assert!(names
            .iter()
            .any(|name| name == "idx_message_fts_rowid_map_fts_rowid"));
        assert!(names.iter().any(|name| name == "memories_replica_au"));
        assert!(!names
            .iter()
            .any(|name| name == "memory_ops" || name == "memory_sync_state"));
        // Each store ck-mc creates forms its global ids under a store id of its own.
        let other = tempfile::tempdir().unwrap();
        let second =
            crate::context_db::ContextDb::create_for_tests(&other.path().join("context.db"))
                .unwrap();
        let ids: Vec<String> = [&db, &second]
            .iter()
            .map(|db| {
                db.with_connection(|conn| crate::replica::store_id(conn))
                    .unwrap()
            })
            .collect();
        assert_ne!(ids[0], ids[1]);
    }
}

mod migration_114 {
    #[test]
    fn rollback_114_clears_the_retire_mark_from_the_stored_memory_contexts() {
        use cortexkit_role_compaction::read::SessionRef;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sessions.db");
        let store = crate::store::Store::open(&path).unwrap();
        let marked = SessionRef::new("r", "pi", "gone");
        let plain = SessionRef::new("r", "pi", "live");
        let mut context: crate::memory_profile::MemoryContext = serde_json::from_value(
            serde_json::json!({"profile": {"state": "resolved"}, "stamp": null}),
        )
        .unwrap();
        store.keep_memory_context(&plain, context.clone());
        context.agent_gone = true;
        store.keep_memory_context(&marked, context);
        drop(store);
        assert_eq!(crate::store::rollback_agent_gone(&path).unwrap(), 1);
        let store = crate::store::Store::open(&path).unwrap();
        assert!(!store.memory_context(&marked).unwrap().agent_gone);
        assert!(!store.memory_context(&plain).unwrap().agent_gone);
        // A missing store is nothing to roll back.
        assert_eq!(
            crate::store::rollback_agent_gone(&dir.path().join("absent.db")).unwrap(),
            0
        );
    }
}

mod migration_121 {
    use crate::context_db::{live_schema_version, ContextDb};
    use crate::context_migrations::moved_numbers_122::rollback_context_122;
    use crate::context_migrations::storage_names_121::tests::{rows, schema, store_at_120};
    use crate::context_migrations::storage_names_121::*;
    use crate::search::messages::row_map::cleanup;
    use rusqlite::{Connection, OpenFlags};

    #[test]
    fn migration_121_makes_the_search_row_clean_up_check_everything_again() {
        let left = |conn: &Connection| -> i64 {
            conn.query_row(
                "SELECT count(*) FROM schema_migrations_meta WHERE key LIKE 'message_fts_rowid_cleanup%'",
                [],
                |row| row.get(0),
            )
            .unwrap()
        };
        // A finished clean-up, and one stopped behind the unpaired row.
        for state in [
            vec![(CLEANUP_DONE.to_owned(), "1")],
            vec![
                (SCAN.to_owned(), "2"),
                (RETRY.to_owned(), "message_fts_rowid_cleanup_deferred:2"),
                (format!("{}2", DEFERRED), "2"),
            ],
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("mc.db");
            let conn = store_at_120(&path);
            for (key, value) in &state {
                conn.execute(
                    "INSERT INTO schema_migrations_meta(key, value) VALUES (?1, ?2)",
                    [key.as_str(), value],
                )
                .unwrap();
            }
            assert_eq!(left(&conn), state.len() as i64);
            drop(conn);
            let db = ContextDb::open(&path).unwrap();
            assert_eq!(db.with_connection(|conn| left(conn)), 0, "{state:?}");
            drop(db);
            assert!(cleanup::run(&path, &Default::default()).unwrap());
            let conn = crate::sqlite_checkpoint::open_context(&path, OpenFlags::default()).unwrap();
            let mapped: i64 = conn
                .query_row(
                    "SELECT fts_rowid FROM message_fts_rowid_map WHERE session_id='chat' AND message_ordinal=2",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(mapped, 2, "{state:?}");
        }
    }

    #[test]
    fn rollback_121_restores_the_older_schema_also_while_a_retire_fence_stands() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mc.db");
        let conn = store_at_120(&path);
        let old = schema(&conn);
        let before = rows(&conn);
        drop(conn);
        let db = ContextDb::open(&path).unwrap();
        db.with_connection(|conn| {
            crate::retire::rows::begin_delete(conn, "gone", "agent", 1).unwrap();
            // The fence on a message table reads the mapping.
            assert!(schema(conn)
                .iter()
                .any(|(name, sql)| name == "retire_fence_message_history_source"
                    && sql.contains("chat_storage_names")));
        });
        drop(db);
        crate::context_db::rewind_126_for_tests(&path);
        crate::context_db::rollback_context_125(&path).unwrap();
        crate::context_db::rollback_context_124(&path).unwrap();
        crate::context_db::rollback_context_123(&path).unwrap();
        rollback_context_122(&path).unwrap();
        check_rollback_context_121(&path).unwrap();
        rollback_context_121(&path).unwrap();
        let conn = crate::sqlite_checkpoint::open_context(&path, OpenFlags::default()).unwrap();
        assert_eq!(live_schema_version(&conn).unwrap(), 120);
        assert_eq!(rows(&conn), before);
        let left: Vec<_> = schema(&conn)
            .into_iter()
            .filter(|(name, _)| !name.starts_with("retire_fence_"))
            .collect();
        assert_eq!(left, old);
        assert!(schema(&conn)
            .iter()
            .all(|(_, sql)| !sql.contains("chat_storage_names")));
        // The tables whose fence went still take a row.
        conn.execute("DELETE FROM message_fts_rowid_map", [])
            .unwrap();
        conn.execute(
            "INSERT INTO message_fts_rowid_map VALUES ('chat', 1, 1, 1000)",
            [],
        )
        .unwrap();
    }
}

mod migration_122 {
    use crate::context_db::{live_schema_version, ContextDb};
    use crate::context_migrations::moved_numbers_122::tests::{schema, store_at_121};
    use crate::context_migrations::moved_numbers_122::*;
    use rusqlite::OpenFlags;

    #[test]
    fn rollback_122_forgets_the_old_numbers_also_while_a_retire_fence_stands() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mc.db");
        let conn = store_at_121(&path);
        let old = schema(&conn);
        drop(conn);
        let db = ContextDb::open(&path).unwrap();
        db.with_connection(|conn| {
            conn.execute(
                &format!("INSERT INTO {TABLE} VALUES ('chat', 'pi', '[[57,null]]', '[]')"),
                [],
            )
            .unwrap();
            crate::retire::rows::begin_delete(conn, "gone", "agent", 1).unwrap();
            conn.execute(
                "INSERT INTO schema_migrations_meta(key, value) VALUES ('engram_discard:ref', '{}')",
                [],
            )
            .unwrap();
            assert!(schema(conn)
                .iter()
                .any(|(name, _)| *name == format!("retire_fence_{TABLE}")));
        });
        drop(db);
        let copies = dir.path().join("damaged-summaries");
        std::fs::create_dir(&copies).unwrap();
        std::fs::write(copies.join("a.json"), "{}").unwrap();
        let given_up = GivenUp {
            chats: 1,
            damaged_summaries: 1,
            discards: 1,
        };
        crate::context_db::rewind_126_for_tests(&path);
        crate::context_db::rollback_context_125(&path).unwrap();
        crate::context_db::rollback_context_124(&path).unwrap();
        crate::context_db::rollback_context_123(&path).unwrap();
        assert_eq!(check_rollback_context_122(&path), Ok(given_up));
        assert_eq!(rollback_context_122(&path), Ok(given_up));
        let conn = crate::sqlite_checkpoint::open_context(&path, OpenFlags::default()).unwrap();
        assert_eq!(live_schema_version(&conn).unwrap(), 121);
        let left: Vec<_> = schema(&conn)
            .into_iter()
            .filter(|(name, _)| !name.starts_with("retire_fence_"))
            .collect();
        assert_eq!(left, old);
        assert!(schema(&conn).iter().all(|(_, sql)| !sql.contains(TABLE)));
    }
}

mod migration_keeper {
    use crate::context_migrations::{
        keeper_tests::{populate_115, TABLES},
        tests_115::{read_rows, schema, store_at_115},
        *,
    };
    use rusqlite::Connection;

    #[test]
    fn keeper_migration_round_trips_a_populated_store_copy() {
        let dir = tempfile::tempdir().unwrap();
        let source = store_at_115(&dir.path().join("source.db"));
        populate_115(&source);
        let path = dir.path().join("mc.db");
        source
            .execute("VACUUM INTO ?1", [path.to_str().unwrap()])
            .unwrap();
        let mut conn = Connection::open(&path).unwrap();
        let before = schema(&conn);
        let old_data: Vec<_> = before
            .iter()
            .filter(|(kind, _, _, ddl, _)| {
                kind == "table"
                    && !ddl
                        .as_ref()
                        .is_some_and(|ddl| ddl.starts_with("CREATE VIRTUAL TABLE"))
            })
            .map(|(_, table, _, _, _)| {
                let mut query = format!("SELECT * FROM {}", crate::move_batches::quoted(table));
                if table == "schema_migrations" {
                    query.push_str(" WHERE version != 116");
                }
                (read_rows(&conn, &query), query)
            })
            .collect();

        assert_eq!(upgrade_through(&mut conn, 115, 116).unwrap(), 116);
        let after = schema(&conn);
        assert_eq!(
            after
                .iter()
                .filter(|(kind, table, _, _, _)| kind == "table" && table.starts_with("keeper_"))
                .map(|(_, table, _, _, _)| table.as_str())
                .collect::<Vec<_>>(),
            TABLES
        );
        let memory_triggers = ["memories_keeper_purge", "memories_keeper_supersede"];
        for trigger in memory_triggers {
            assert!(
                after.iter().any(|(kind, table, name, _, _)| {
                    kind == "trigger" && table == "memories" && name == trigger
                }),
                "missing migration trigger {trigger}"
            );
        }
        assert_eq!(
            after
                .into_iter()
                .filter(|(_, table, name, _, _)| !table.starts_with("keeper_")
                    && !memory_triggers.contains(&name.as_str()))
                .collect::<Vec<_>>(),
            before
        );
        for (rows, query) in &old_data {
            assert_eq!(&read_rows(&conn, query), rows, "upgrading changed {query}");
        }
        for table in TABLES {
            assert!(
                read_rows(&conn, &format!("SELECT * FROM {table}")).is_empty(),
                "{table}"
            );
        }
        drop(conn);

        // The operator can optionally point the test at a ck-mc built before 116.
        if let Some(binary) = std::env::var_os("MC_KEEPER_PRE_MIGRATION_BINARY") {
            let run = || {
                std::process::Command::new(&binary)
                    .arg("rollback-context-115")
                    .arg("--check")
                    .arg("--give-up-imports")
                    .arg("--db")
                    .arg(&path)
                    .output()
                    .unwrap()
            };
            let refused = run();
            assert!(!refused.status.success(), "{refused:?}");
            assert!(
                String::from_utf8_lossy(&refused.stderr)
                    .contains("expected schema version 115, found 116"),
                "{refused:?}"
            );
            check_rollback_context_116(&path, false).unwrap();
            rollback_context_116(&path, false).unwrap();
            let opened = run();
            assert!(opened.status.success(), "{opened:?}");
            assert!(
                String::from_utf8_lossy(&opened.stdout)
                    .contains("would downgrade schema 115 to 114"),
                "{opened:?}"
            );
            eprintln!(
                "pre-migration ck-mc: {}",
                String::from_utf8_lossy(&opened.stdout).trim()
            );
        } else {
            check_rollback_context_116(&path, false).unwrap();
            rollback_context_116(&path, false).unwrap();
        }
        let conn = Connection::open(&path).unwrap();
        assert_eq!(live_schema_version(&conn).unwrap(), 115);
        assert_eq!(schema(&conn), before);
        for (rows, query) in old_data {
            assert_eq!(
                read_rows(&conn, &query),
                rows,
                "downgrading changed {query}"
            );
        }
        assert_eq!(live_schema_version(&source).unwrap(), 115);
    }
}

mod migration_plugin {
    use crate::context_db::{PLUGIN_SCHEMA_VERSION, SCHEMA_VERSION};
    use crate::context_migrations::{
        tests::{plugin_store, version},
        upgrade,
    };

    #[test]
    fn plugin_store_upgrade_preserves_pi_settled_at_rows() {
        use crate::retire::tests::fixture_tests::{pi_settled_at_rows, seed_pi_settled_at};

        let mut conn = plugin_store();
        let from = i64::from(PLUGIN_SCHEMA_VERSION);
        assert_eq!(version(&conn), from);
        let expected = seed_pi_settled_at(&conn, "pi-chat");
        assert_eq!(upgrade(&mut conn, from).unwrap(), i64::from(SCHEMA_VERSION));
        assert_eq!(pi_settled_at_rows(&conn), expected);
    }
}

mod memory_line {
    use crate::context_db::ContextDb;
    use crate::dreamer::checkout::tests::{git_at, Repo};
    use crate::memory_line::{
        tests::{line, store},
        *,
    };
    use crate::memory_writes::Writer;
    use serde_json::json;
    use std::{path::Path, time::Duration};

    #[test]
    fn a_folders_line_is_its_branch_and_commit_or_its_commit_when_detached() {
        let of_folder = |path: &Path| Line::of_folder_with_timeout(path, Duration::from_secs(60));
        let repo = Repo::on("master", &[("a.rs", "a\n")]);
        let head = repo.git(&["rev-parse", "HEAD"]).trim().to_owned();
        assert_eq!(of_folder(repo.path()), Some(line(Some("master"), &head)));
        let (_outer, worktree) = repo.worktree("feature/x");
        std::fs::create_dir_all(worktree.join("deep")).unwrap();
        assert_eq!(
            of_folder(&worktree.join("deep")),
            Some(line(Some("feature/x"), &head))
        );
        git_at(&worktree, &["checkout", "-q", "--detach"]);
        assert_eq!(of_folder(&worktree), Some(line(None, &head)));
        // No repository, no folder, and a branch without a commit: no line.
        let plain = tempfile::tempdir().unwrap();
        assert_eq!(of_folder(plain.path()), None);
        assert_eq!(of_folder(&plain.path().join("missing")), None);
        let empty = tempfile::tempdir().unwrap();
        git_at(empty.path(), &["init", "-q"]);
        assert_eq!(of_folder(empty.path()), None);
    }

    fn stored(db: &ContextDb, id: i64) -> Option<Line> {
        db.with_connection(|conn| of_memory(conn, id)).unwrap()
    }

    /// Run one `ctx_memory` call as a session on `on`; the memory id its reply
    /// names.
    fn call(db: &ContextDb, on: Option<&Line>, input: serde_json::Value) -> i64 {
        let who = Writer {
            harness: "pi",
            session: "head",
            project: "pj-line",
            authority: None,
            line: on,
        };
        let reply = db
            .with_connection(|conn| crate::memory_tool::call(conn, &who, &input, None))
            .unwrap();
        let digits: String = reply
            .text
            .split("ID:")
            .nth(1)
            .unwrap_or_else(|| panic!("{}", reply.text))
            .trim_start()
            .chars()
            .take_while(char::is_ascii_digit)
            .collect();
        digits.parse().unwrap()
    }

    #[test]
    fn the_memory_tool_records_the_sessions_line_and_a_merge_the_shared_one() {
        let (_dir, db) = store();
        let master = line(Some("master"), &"a".repeat(40));
        let next = line(Some("next"), &"b".repeat(40));
        let first = call(
            &db,
            Some(&master),
            json!({"action": "write", "category": "ARCHITECTURE", "content": "The head renders the memory block."}),
        );
        assert_eq!(stored(&db, first), Some(master.clone()));
        let second = call(
            &db,
            Some(&master),
            json!({"action": "write", "category": "ARCHITECTURE", "content": "The head renders the history block."}),
        );
        let third = call(
            &db,
            None,
            json!({"action": "write", "category": "ARCHITECTURE", "content": "The head renders the docs block."}),
        );
        assert_eq!(stored(&db, third), None);

        // An update records the line of the session that wrote the new text.
        call(
            &db,
            Some(&next),
            json!({"action": "update", "ids": [third], "content": "The head renders the project docs block."}),
        );
        assert_eq!(stored(&db, third), Some(next.clone()));

        // A merge of two memories on one line carries it, whoever merges.
        let merged = call(
            &db,
            Some(&next),
            json!({"action": "merge", "ids": [first, second], "content": "The head renders the memory and history blocks."}),
        );
        assert_eq!(stored(&db, merged), Some(master.clone()));
        // Sources on two lines: none.
        let mixed = call(
            &db,
            Some(&master),
            json!({"action": "merge", "ids": [merged, third], "content": "The head renders the memory, history and project docs blocks."}),
        );
        assert_eq!(stored(&db, mixed), None);
    }
}

mod fetch {
    use crate::memory_pack_service::entorhinal_packs::{decode, member_request};
    use crate::memory_profile::fetch::{Chunk, ReadError};
    use serde_json::Value;

    pub(super) fn recorded(case: &str) -> Value {
        let records: Vec<Value> = serde_json::from_str(include_str!(
            "../testdata/entorhinal-catalog/catalog-member-v1/records.json"
        ))
        .unwrap();
        records.into_iter().find(|r| r["case"] == case).unwrap()
    }

    #[test]
    fn entorhinals_recorded_member_replies_decode() {
        let reply = |case| {
            recorded(case)["reply_bytes"]
                .as_str()
                .unwrap()
                .as_bytes()
                .to_vec()
        };
        assert_eq!(
            decode(&reply("whole_member")),
            Ok(Chunk {
                bytes: b"Read me.\n".to_vec(),
                offset: 0,
                total: 9
            })
        );
        assert_eq!(
            decode(&reply("member_chunk")),
            Ok(Chunk {
                bytes: b"me".to_vec(),
                offset: 5,
                total: 9
            })
        );
        for code in ["member_not_found", "catalog_consumer_required"] {
            assert_eq!(decode(&reply(code)), Err(ReadError::Refused(code.into())));
        }
        // The module's request for a page is the recorded one, byte for byte.
        let chunk = recorded("member_chunk");
        let request = chunk["request_bytes"].as_str().unwrap();
        let params: Value = serde_json::from_str(request).unwrap();
        let ours = member_request(
            params["params"]["archive_sha256"].as_str().unwrap(),
            "guides/brief.md",
            5,
            2,
        );
        assert_eq!(serde_json::to_string(&ours).unwrap(), request);
    }
}

mod workspace {
    use crate::workspace::{
        tests::{database, insert},
        *,
    };
    use rusqlite::params;

    #[test]
    fn a_single_member_keeps_project_order_and_does_not_expand_aliases() {
        let conn = database();
        conn.execute_batch(
            "DELETE FROM workspace_members WHERE project_path <> 'pj-a';
            INSERT INTO v22_identity_rekey_map VALUES('git:old-a','pj-a',0);",
        )
        .unwrap();
        insert(&conn, 1, "pj-a", "PROJECT_RULES");
        insert(&conn, 2, "pj-a", "CONSTRAINTS");
        insert(&conn, 3, "git:old-a", "CONSTRAINTS");
        let workspace = Workspace::resolve(&conn, "pj-a").unwrap();
        assert!(!workspace.is_workspaced());
        assert_eq!(workspace.expanded, ["pj-a"]);
        assert_eq!(workspace.share_categories, None);
        let memories = workspace.memories(&conn, 1).unwrap();
        assert_eq!(
            memories.iter().map(|memory| memory.id).collect::<Vec<_>>(),
            [1, 2]
        );
        assert_eq!(
            crate::memory_legacy::trim_workspace_to_budget(
                memories.clone(),
                30,
                &workspace,
                crate::count::Counter::for_model(None)
            ),
            crate::memory_legacy::trim_to_budget(
                memories,
                30,
                crate::count::Counter::for_model(None)
            )
        );
    }

    #[test]
    fn plugin_workspace_trim_and_render_vectors_match_byte_for_byte() {
        let conn = database();
        let fixture: serde_json::Value =
            serde_json::from_str(include_str!("../testdata/workspace-memory-vectors.json"))
                .unwrap();
        for input in fixture["inputs"].as_array().unwrap() {
            let row = input.as_array().unwrap();
            insert(
                &conn,
                row[0].as_i64().unwrap(),
                row[1].as_str().unwrap(),
                row[2].as_str().unwrap(),
            );
            conn.execute(
                "UPDATE memories SET content=?1,importance=?2,status=?3 WHERE id=?4",
                params![
                    row[3].as_str().unwrap(),
                    row[4].as_i64().unwrap(),
                    row[5].as_str().unwrap(),
                    row[0].as_i64().unwrap()
                ],
            )
            .unwrap();
        }
        let workspace = Workspace::resolve(&conn, "pj-a").unwrap();
        let memories = workspace.memories(&conn, 1).unwrap();
        assert_eq!(
            serde_json::json!(memories.iter().map(|memory| memory.id).collect::<Vec<_>>()),
            fixture["pool"]
        );
        for vector in fixture["vectors"].as_array().unwrap() {
            let selected = crate::memory_legacy::trim_workspace_to_budget(
                memories.clone(),
                vector["budget"].as_u64().unwrap(),
                &workspace,
                crate::count::Counter::for_model(None),
            );
            assert_eq!(
                serde_json::json!(selected.iter().map(|memory| memory.id).collect::<Vec<_>>()),
                vector["selected"],
                "budget {}",
                vector["budget"]
            );
            assert_eq!(
                crate::memory_legacy::render_workspace_block(
                    &selected,
                    "project-memory",
                    Some(&workspace)
                ),
                vector["rendered"].as_str().unwrap(),
                "budget {}",
                vector["budget"]
            );
        }
    }

    mod memory_line_tests {
        #[test]
        fn memory_update_lines_name_their_level_and_escape_text() {
            assert_eq!(
                crate::memory::added_line(1, "workspace", Some("CONSTRAINTS"), "x < y"),
                "  <added id=\"1\" level=\"workspace\" category=\"CONSTRAINTS\">x &lt; y</added>"
            );
            assert_eq!(
                crate::memory::updated_line(1, "global", None, "x"),
                "  <updated id=\"1\" level=\"global\">x</updated>"
            );
            assert_eq!(
                crate::memory::removed_line(1, "global"),
                "  <removed id=\"1\" level=\"global\"/>"
            );
            assert_eq!(
                crate::memory::superseded_line(1, "project", 2),
                "  <superseded id=\"1\" level=\"project\" by=\"2\"/>"
            );
        }
    }
}

mod memory_restore {
    use crate::app_read::Change;
    use crate::context_db::ContextDb;
    use crate::memory_tool::{call, run};
    use crate::memory_writes::{restore::tests::*, *};
    use rusqlite::Connection;
    use serde_json::{json, Value};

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
        let writes = |conn: &Connection| {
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
    /// for each. The store has revision 3, while the nightly list for that
    /// version records revision 2. Returns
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
        use crate::db_joined_tests::save_ended_tests::{keeper_ends, shown};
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
}
