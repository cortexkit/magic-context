use std::sync::{mpsc, Arc};

use super::generated_history::{self as generated, Size, Words, MAIN, PROJECT};
use super::*;

const SMALL: Size = Size {
    main_messages: 800,
    main_summaries: 70,
    small_chats: 6,
    small_messages: 60,
    other_messages: 1_000,
    dims: 6,
};

fn stop() -> Stop<'static> {
    Stop {
        deadline: Instant::now() + Duration::from_secs(300),
        message: "history_search timed out",
    }
}

fn store() -> Connection {
    let mut conn = crate::context_db::ContextDb::fresh_in_memory();
    generated::generate(&mut conn, &SMALL);
    unusual_chats(&conn);
    conn
}

/// Chats a search treats in a way of its own.
fn unusual_chats(conn: &Connection) {
    let words = &mut Words::new(3);
    // Its rows are stored under the name it had before it switched harness,
    // and those from message 5 on are out of date.
    generated::chat(conn, PROJECT, "switched", 8);
    conn.execute(
        "INSERT INTO chat_storage_names(session_id,harness,storage_session_id,storage_harness)
         VALUES ('switched','mock','before-switch','mock')",
        [],
    )
    .unwrap();
    conn.execute(
        "UPDATE message_history_index SET dirty_floor_ordinal=5 WHERE session_id='switched'",
        [],
    )
    .unwrap();
    for number in 1..=8 {
        let role = if number % 2 == 0 { "assistant" } else { "user" };
        // The rows that are out of date would make `alpha_probe` the more
        // common of the two literals, and so the less important one.
        let literal = if number == 3 {
            "beta_probe"
        } else {
            "alpha_probe"
        };
        let text = format!("switchedterm the kada {literal}");
        generated::message(conn, "before-switch", number, role, &text);
    }
    // One literal is in nearly every message, the other in the last one.
    generated::chat(conn, PROJECT, "literals", 9);
    for number in 1..=9 {
        let literal = if number == 9 {
            "rare_probe"
        } else {
            "common_probe"
        };
        generated::message(conn, "literals", number, "user", &format!("the {literal}"));
    }
    generated::summary(conn, "switched", 1, (1, 8), words);
    // Another project has a chat of the same id.
    generated::chat(conn, PROJECT, "ambiguous", 2);
    conn.execute(
        "INSERT INTO session_projects(session_id,harness,project_path,updated_at) VALUES ('ambiguous','pi','another project',1)",
        [],
    )
    .unwrap();
    generated::message(conn, "ambiguous", 1, "user", "ambiguousterm the kada");
    generated::summary(conn, "ambiguous", 1, (1, 2), words);
    // What a worker's chat has as the user's words is an agent's brief.
    generated::chat(conn, PROJECT, "worker", 2);
    conn.execute(
        "INSERT INTO session_meta(session_id,harness,is_subagent) VALUES ('worker','mock',?1)",
        [crate::preset::HistorySource::Subagent.column_value()],
    )
    .unwrap();
    generated::message(conn, "worker", 1, "user", "workerterm the kada");
    // Rows from before the store mapped them, a hint an older version put
    // into the person's message, and a summary that names no messages.
    generated::chat(conn, PROJECT, "old", 9);
    for (number, role, text) in [
        (1, "user", "oldterm the kada"),
        (2, "assistant", "oldterm the answer"),
        (
            3,
            "user",
            "The kada. <ctx-search-hint> Your memory may contain 1 related fragment: - hintedterm the… </ctx-search-hint>",
        ),
    ] {
        generated::message(conn, "old", number, role, text);
    }
    conn.execute(
        "DELETE FROM message_fts_rowid_map WHERE session_id='old' AND message_ordinal<3",
        [],
    )
    .unwrap();
    let id = generated::summary(conn, "old", 1, (0, 0), words);
    conn.execute(
        "INSERT INTO compartment_chunk_embeddings(compartment_id,session_id,project_path,harness,
            window_index,start_ordinal,end_ordinal,chunk_hash,model_id,dims,vector,created_at)
         VALUES (?1,'old',?2,'mock',0,0,0,'hash','model',?3,?4,1)",
        params![
            id,
            PROJECT,
            SMALL.dims as i64,
            crate::embedding::encode(&generated::query_vector(SMALL.dims))
        ],
    )
    .unwrap();
}

/// The whole answer, and every hit behind it with its order and date.
fn answer(history: &History, conn: &Connection, input: &Value, copy: Prepared<'_>) -> String {
    let vector = generated::query_vector(SMALL.dims);
    let semantic = input["query"]
        .as_str()
        .unwrap()
        .len()
        .is_multiple_of(2)
        .then_some(sources::Semantic {
            vector: &vector,
            model_id: "model",
            chunk_model_id: "model",
        });
    let created = input
        .get("about_memory")
        .map(|_| generated::START_MS + 400 * generated::STEP_MS);
    let prepared = history
        .prepare(conn, input, semantic, None, false, copy)
        .unwrap();
    let result = prepared.render(&history.scope, None, false, created, |_| "", "off");
    format!(
        "{}\n{}",
        result.text,
        serde_json::to_string(&result.log).unwrap()
    )
}

fn direct(history: &History, conn: &Connection, input: &Value) -> String {
    let people = direct_search::people(conn, history).unwrap();
    let copy = Prepared {
        people: &people,
        words: &words::SummaryWords::default(),
        direct: true,
    };
    answer(history, conn, input, copy)
}

fn copied(history: &History, conn: &Connection, input: &Value, copy: &mut HistoryCopy) -> String {
    copy.sync(conn, history, stop()).unwrap();
    copy.search(stop(), |copy| Ok(answer(history, conn, input, copy)))
        .unwrap()
}

fn queries() -> Vec<Value> {
    let mut queries = generated::queries(240, &SMALL);
    for (index, query) in queries.iter_mut().enumerate() {
        if index % 6 == 0 {
            query["about_memory"] = 1.into();
        }
    }
    for text in [
        "switchedterm",
        "ambiguousterm",
        "workerterm",
        "oldterm",
        "hintedterm",
        "switchedterm oldterm hintedterm kada",
        "alpha_probe beta_probe",
        "common_probe rare_probe",
        "記憶",
        "the",
        "\"",
    ] {
        queries.push(serde_json::json!({"query":text}));
        queries.push(serde_json::json!({"query":text,"include_agent":true,"limit":3}));
        queries.push(serde_json::json!({"query":text,"include_agent":true,"from":"2025-10-09"}));
    }
    queries
}

#[test]
fn a_kept_copy_gives_the_answers_of_a_search_that_reads_everything_again() {
    let conn = store();
    let history = History::for_keeper(&conn, PROJECT).unwrap();
    let mut copy = HistoryCopy::default();
    let mut with_hits = 0;
    for input in queries() {
        let wanted = direct(&history, &conn, &input);
        let found = copied(&history, &conn, &input, &mut copy);
        assert_eq!(found, wanted, "{input}");
        with_hits += usize::from(found.contains(" ref="));
    }
    assert!(with_hits > 150, "only {with_hits} searches found something");
    // The chats made for this comparison take part in it.
    for (query, messages) in [
        ("switchedterm", 2),
        ("oldterm", 1),
        ("hintedterm", 0),
        ("ambiguousterm", 0),
        ("workerterm", 0),
    ] {
        let found = copied(
            &history,
            &conn,
            &serde_json::json!({"query":query}),
            &mut copy,
        );
        let people = found.split("## The person's messages").nth(1).unwrap();
        let people = people.split("## Commits").next().unwrap();
        assert_eq!(
            people.matches(" ref=").count(),
            messages,
            "{query}: {people}"
        );
    }
}

#[test]
fn later_searches_read_no_summary_and_no_message_into_the_copy_again() {
    let conn = store();
    let history = History::for_keeper(&conn, PROJECT).unwrap();
    let mut copy = HistoryCopy::default();
    let input = serde_json::json!({"query":"the kada"});
    copied(&history, &conn, &input, &mut copy);
    let first = copy.rows_read();
    let summaries: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM compartments WHERE session_id NOT IN ('worker')",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(first.1, summaries as usize);
    assert!(first.0 > 90, "{first:?}");
    for input in queries().iter().take(20) {
        copied(&history, &conn, input, &mut copy);
    }
    assert_eq!(copy.rows_read(), first);
    // It is the same copy: only a new one says what it was made of.
    assert!(copy.sync(&conn, &history, stop()).unwrap().is_none());

    // A new summary and a new message cost one row each, not their chat's.
    generated::summary(
        &conn,
        MAIN,
        SMALL.main_summaries + 1,
        (801, 810),
        &mut Words::new(5),
    );
    generated::message(&conn, MAIN, 801, "user", "freshterm the kada");
    copied(&history, &conn, &input, &mut copy);
    assert_eq!(copy.rows_read(), (first.0 + 1, first.1 + 1));
}

#[test]
fn a_kept_copy_follows_every_change_of_the_store() {
    type Change = (&'static str, fn(&Connection));
    fn run(conn: &Connection, sql: &str) {
        conn.execute_batch(sql).unwrap();
    }
    fn replace_newest(conn: &Connection, text: &str) {
        let rowid: i64 = conn
            .query_row("SELECT MAX(rowid) FROM message_history_fts", [], |row| {
                row.get(0)
            })
            .unwrap();
        conn.execute("DELETE FROM message_history_fts WHERE rowid=?1", [rowid])
            .unwrap();
        conn.execute(
            "INSERT INTO message_history_fts(session_id,message_ordinal,message_id,role,content)
             VALUES (?1,801,?1||'-801','user',?2)",
            params![MAIN, text],
        )
        .unwrap();
        assert_eq!(conn.last_insert_rowid(), rowid);
    }
    let changes: [Change; 16] = [
        ("a new message", |conn| {
            generated::message(conn, MAIN, 801, "user", "freshterm the kada");
        }),
        ("a message written again in its place", |conn| {
            replace_newest(conn, "rewrittenterm the kada");
        }),
        ("messages replaced after the last ones were cut", |conn| {
            run(conn, "DELETE FROM message_history_fts WHERE rowid IN (SELECT rowid FROM message_history_fts ORDER BY rowid DESC LIMIT 5);
                 DELETE FROM message_fts_rowid_map WHERE fts_rowid NOT IN (SELECT rowid FROM message_history_fts);
                 DELETE FROM message_history_source WHERE session_id='main-chat' AND message_ordinal>1490;");
            for number in 802..809 {
                generated::message(conn, MAIN, number, "user", "freshterm after the cut");
            }
        }),
        ("a message whose time was filled in", |conn| {
            run(conn, "INSERT INTO message_history_fts(session_id,message_ordinal,message_id,role,content)
                   VALUES ('main-chat',900,'late','user','freshterm without a time');
                 INSERT INTO message_fts_rowid_map VALUES ('main-chat',900,last_insert_rowid(),NULL)");
        }),
        ("the time itself", |conn| {
            run(conn, "UPDATE message_fts_rowid_map SET message_time_ms=1760000000000 WHERE message_ordinal=900");
        }),
        ("messages that are the agent's now", |conn| {
            run(conn, "UPDATE message_history_fts SET role='assistant' WHERE session_id='main-chat' AND CAST(message_ordinal AS INTEGER) BETWEEN 802 AND 808");
        }),
        ("a new summary", |conn| {
            generated::summary(conn, MAIN, 71, (790, 800), &mut Words::new(5));
        }),
        ("an edited summary", |conn| {
            run(conn, "UPDATE compartments SET title='freshterm title', p1='rewrittenterm text' WHERE session_id='main-chat' AND sequence=40");
        }),
        ("a summary edited while another was added", |conn| {
            run(conn, "UPDATE compartments SET content='freshterm the kada' WHERE session_id='main-chat' AND sequence=41");
            generated::summary(conn, MAIN, 72, (801, 802), &mut Words::new(6));
        }),
        ("a deleted summary", |conn| {
            run(
                conn,
                "DELETE FROM compartments WHERE session_id='main-chat' AND sequence=40",
            );
        }),
        ("a summary replaced in one statement", |conn| {
            run(conn, "INSERT OR REPLACE INTO compartments(session_id,harness,sequence,start_message,end_message,title,content,created_at)
                 VALUES ('main-chat','mock',41,441,451,'replacedterm','the kada',1)");
        }),
        ("a dirty mark on a switched chat", |conn| {
            run(conn, "UPDATE message_history_index SET dirty_floor_ordinal=3 WHERE session_id='switched'");
        }),
        ("a chat whose rows were given to another", |conn| {
            run(conn, "UPDATE message_history_fts SET session_id='elsewhere' WHERE session_id='small-002';
                 UPDATE message_fts_rowid_map SET session_id='elsewhere' WHERE session_id='small-002';");
        }),
        ("a chat that left the project", |conn| {
            run(conn, "UPDATE session_projects SET project_path='another project' WHERE session_id='small-003'");
        }),
        ("a chat that left the project under one harness", |conn| {
            run(
                conn,
                "DELETE FROM session_projects WHERE session_id='small-005' AND harness='pi'",
            );
        }),
        (
            "an erased chat, with what the store counted of it",
            |conn| {
                run(conn, "DELETE FROM message_history_fts WHERE rowid IN (SELECT fts_rowid FROM message_fts_rowid_map WHERE session_id='small-004');
                 DELETE FROM message_fts_rowid_map WHERE session_id='small-004';
                 DELETE FROM message_history_source WHERE session_id='small-004';
                 DELETE FROM message_history_index WHERE session_id='small-004';
                 DELETE FROM compartments WHERE session_id='small-004';
                 DELETE FROM compartment_history_versions WHERE session_id='small-004';");
            },
        ),
    ];
    let conn = store();
    // The store has not counted anything about this chat, as with one that
    // is older than the counting.
    run(
        &conn,
        "DELETE FROM compartment_history_versions WHERE session_id='small-004'",
    );
    // This chat belongs to the project under two harnesses, and one of its
    // summaries was written under the second.
    run(
        &conn,
        "INSERT INTO session_projects(session_id,harness,project_path,updated_at)
              SELECT session_id,'pi',project_path,1 FROM session_projects WHERE session_id='small-005';
         UPDATE compartments SET harness='pi' WHERE session_id='small-005' AND sequence=2;",
    );
    let own_words = |chat: &str| -> String {
        conn.query_row(
            "SELECT content FROM compartments WHERE session_id=?1 AND sequence=2",
            [chat],
            |row| row.get(0),
        )
        .unwrap()
    };
    let mut inputs: Vec<_> = [
        "freshterm",
        "rewrittenterm",
        "replacedterm",
        "switchedterm",
        "the kada",
    ]
    .map(str::to_owned)
    .into_iter()
    .chain(["small-002", "small-003", "small-004", "small-005"].map(own_words))
    .map(|query| serde_json::json!({"query":query,"limit":3}))
    .collect();
    inputs.push(serde_json::json!({"query":"freshterm the","from":"2025-10-01","to":"2025-10-11"}));
    let history = History::for_keeper(&conn, PROJECT).unwrap();
    let mut copy = HistoryCopy::default();
    let mut before: Vec<_> = inputs
        .iter()
        .chain(&inputs)
        .map(|input| copied(&history, &conn, input, &mut copy))
        .collect();
    for (what, change) in changes {
        change(&conn);
        // A search may have read the project's chats before the change, or
        // after it. A chat known under two harnesses is searched only once
        // one of them is left.
        let fresh = History::for_keeper(&conn, PROJECT).unwrap();
        let mut wanted = Vec::new();
        for history in [&history, &fresh] {
            for input in &inputs {
                let found = copied(history, &conn, input, &mut copy);
                wanted.push(direct(history, &conn, input));
                assert_eq!(Some(&found), wanted.last(), "{what}: {input}");
            }
        }
        assert_ne!(wanted, before, "{what} should change an answer");
        before = wanted;
    }
}

#[test]
fn a_search_gives_up_waiting_for_the_copy_at_its_deadline() {
    let shared = Arc::new(SharedCopy::new(HistoryCopy::default()));
    let (entered, reached) = mpsc::channel();
    let (release, released) = mpsc::channel::<()>();
    let holder = {
        let shared = shared.clone();
        std::thread::spawn(move || {
            shared
                .with(stop(), |_| {
                    entered.send(()).unwrap();
                    released.recv().unwrap();
                    Ok(())
                })
                .unwrap();
        })
    };
    reached.recv().unwrap();
    let short = Stop {
        deadline: Instant::now() + Duration::from_millis(50),
        message: "gave up",
    };
    assert_eq!(shared.with(short, |_| Ok(())), Err("gave up".into()));
    release.send(()).unwrap();
    holder.join().unwrap();
    assert_eq!(shared.with(stop(), |_| Ok(7)), Ok(7));
}

#[test]
fn a_copy_that_was_not_finished_in_time_is_finished_by_the_next_search() {
    let conn = store();
    let history = History::for_keeper(&conn, PROJECT).unwrap();
    let mut copy = HistoryCopy::default();
    let passed = Stop {
        deadline: Instant::now(),
        message: "history_search timed out",
    };
    assert_eq!(
        copy.sync(&conn, &history, passed).err(),
        Some("history_search timed out".into())
    );
    // The same for the part about the summaries, one chat of which was begun.
    let mut words = words::SummaryWords::default();
    for (stop, expected) in [(passed, false), (stop(), true)] {
        let level = words.sync(&conn, PROJECT, [MAIN].into_iter(), stop);
        assert_eq!(level.is_ok(), expected);
    }
    assert_eq!(words.of(MAIN).len() as i64, SMALL.main_summaries);
    let input = serde_json::json!({"query":"the kada"});
    assert_eq!(
        copied(&history, &conn, &input, &mut copy),
        direct(&history, &conn, &input)
    );
}

#[test]
fn a_search_that_panics_leaves_an_empty_copy() {
    let conn = store();
    let history = History::for_keeper(&conn, PROJECT).unwrap();
    let shared = SharedCopy::new(HistoryCopy::default());
    let level = |copy: &mut HistoryCopy| {
        copy.sync(&conn, &history, stop())?;
        Ok(copy.rows_read())
    };
    let read = shared.with(stop(), level).unwrap();
    assert!(read.0 > 0 && read.1 > 0, "{read:?}");
    // A search that ends as usual gives back what it read.
    assert_eq!(shared.with(stop(), |copy| Ok(copy.rows_read())), Ok(read));
    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        shared.with(stop(), |_| -> Result<(), String> { panic!("in a search") })
    }));
    assert!(panicked.is_err());
    assert_eq!(shared.with(stop(), |copy| Ok(copy.rows_read())), Ok((0, 0)));
    assert_eq!(shared.with(stop(), level), Ok(read));
}

#[test]
fn a_closed_copy_is_freed_even_when_a_search_still_uses_it() {
    let conn = store();
    let history = History::for_keeper(&conn, PROJECT).unwrap();
    let shared = SharedCopy::new(HistoryCopy::default());
    shared
        .with(stop(), |copy| {
            copy.sync(&conn, &history, stop())?;
            let (people, words) = copy.bytes();
            assert!(people > 50_000 && words > 10_000, "{people} {words}");
            shared.close();
            Ok(())
        })
        .unwrap();
    assert!(shared.is_closed());
    assert_eq!(
        shared.with(stop(), |_| Ok(())),
        Err("this review has ended".into())
    );
}

/// Counts the steps of SQLite's virtual machine on a connection, in hundreds.
struct Steps(Arc<std::sync::atomic::AtomicUsize>);

impl Steps {
    fn on(conn: &mut Connection) -> Self {
        let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = count.clone();
        conn.progress_handler(
            100,
            Some(move || {
                counted.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                false
            }),
        )
        .unwrap();
        Self(count)
    }

    fn of(&self, work: impl FnOnce()) -> usize {
        let before = self.0.load(std::sync::atomic::Ordering::Relaxed);
        work();
        self.0.load(std::sync::atomic::Ordering::Relaxed) - before
    }
}

#[test]
fn the_message_search_costs_about_the_same_for_every_chat_and_with_dates() {
    let mut conn = store();
    let history = History::for_keeper(&conn, PROJECT).unwrap();
    let mut people = people::PersonCopy::new().unwrap();
    people.sync(&conn, &history, stop()).unwrap();
    let names: Vec<_> = history
        .sessions
        .iter()
        .filter(|session| !session.ambiguous)
        .filter_map(|session| session.stored.as_ref())
        .collect();
    assert!(names.len() > 6);
    let main = names.iter().position(|name| name.chat() == MAIN).unwrap();
    for (conn, role) in [
        (&mut people.index, LabRole::Person),
        (&mut conn, LabRole::Agent),
    ] {
        let steps = Steps::on(conn);
        let cost = |names: &[&StorageName], dates| {
            let query = messages::Query {
                text: "the",
                limit: 30,
                probes: &[],
                dates,
                visible: None,
            };
            let run = || {
                let found = messages::rank_each_chat(conn, names, &query, role);
                assert!(found.iter().any(|chat| !chat.is_empty()));
            };
            run();
            steps.of(run)
        };
        let always = messages::DateRange {
            from: 0,
            to: i64::MAX,
        };
        let one = cost(&names[main..=main], None);
        let all = cost(&names, None);
        // The other chats have about half as many messages as the main one.
        assert!(all < 3 * one, "one chat {one}, all chats {all}");
        let dated = cost(&names, Some(always));
        assert!(dated < 2 * all, "without dates {all}, with dates {dated}");
    }
}

#[test]
fn a_chats_vectors_are_found_without_walking_those_of_the_other_chats() {
    let mut conn = store();
    let steps = Steps::on(&mut conn);
    let vector = generated::query_vector(SMALL.dims);
    let search = || {
        let hits = sources::search_chunks_in_project(
            &conn,
            "small-001",
            None,
            PROJECT,
            30,
            None,
            sources::Semantic {
                vector: &vector,
                model_id: "model",
                chunk_model_id: "model",
            },
            None,
        );
        assert!(!hits.is_empty());
    };
    search();
    let before = steps.of(search);
    conn.execute(
        "INSERT INTO compartment_chunk_embeddings(compartment_id,session_id,project_path,harness,
            window_index,start_ordinal,end_ordinal,chunk_hash,model_id,dims,vector,created_at)
         SELECT compartment_id,session_id,project_path,harness,window_index+more.value,start_ordinal,
                end_ordinal,chunk_hash,model_id,dims,vector,created_at
           FROM compartment_chunk_embeddings, json_each('[1,2,3,4,5,6,7,8,9]') more
          WHERE session_id=?1",
        [MAIN],
    )
    .unwrap();
    let after = steps.of(search);
    assert!(after <= before + 1, "{before} steps, then {after}");
}
