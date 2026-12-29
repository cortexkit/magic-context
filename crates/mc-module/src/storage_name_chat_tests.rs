//! A chat that switched harness beside its twin: the same messages, stored
//! under the twin's own name. Every answer about the two must be the same,
//! and nothing done to the name the chat left may touch its rows.

use std::collections::BTreeMap;

use cortexkit_role_compaction::part::{Part, PartBody};
use cortexkit_role_compaction::read::{Entry, Role, SessionRef};
use rusqlite::{params, Connection};
use serde_json::{json, Value};

use super::storage_name_tests::switch;
use crate::context_db::ContextDb;
use crate::search::messages::{self, IndexGeneration};
use crate::search::{self, lab, sources::Semantic};
use crate::storage_name::*;

/// The name the chat had before the switch, and its name now. The apps' test
/// replica serves the second one.
pub(crate) const LEFT: (&str, &str) = ("pi", "earlier-name");
pub(crate) const NOW: (&str, &str) = ("opencode2", "s");
pub(crate) const PROJECT: &str = "pj-twins";
const OTHER: (&str, &str) = ("pi", "other");

pub(crate) fn key(name: (&str, &str)) -> SessionRef {
    SessionRef::new("thalamus-harness", name.0, name.1)
}

pub(crate) fn entry(number: u64, text: &str) -> Entry {
    let role = if number % 2 == 1 {
        Role::User
    } else {
        Role::Assistant
    };
    Entry::new(
        number,
        format!("m{number}"),
        role,
        // A day apart, so summaries get different dates.
        1_700_000_000_000 + number * 86_400_000,
        vec![Part::new("p", PartBody::Text { text: text.into() })],
    )
}

fn words(number: u64) -> String {
    format!("The needle parser reads page {number} of the zirconium file")
}

pub(crate) fn entries(numbers: std::ops::RangeInclusive<u64>) -> Vec<Entry> {
    numbers.map(|n| entry(n, &words(n))).collect()
}

pub(crate) struct Twins {
    _dir: tempfile::TempDir,
    /// The chat switched from [`LEFT`] to [`NOW`] and kept its rows.
    pub moved: ContextDb,
    /// The chat was always [`NOW`].
    pub plain: ContextDb,
}

/// Store the chat's summaries, each from a message to another by number and
/// id, with one vector each.
pub(crate) fn summaries(conn: &Connection, name: (&str, &str), ranges: &[(i64, &str, i64, &str)]) {
    for (id, (first, first_id, last, last_id)) in (1..).zip(ranges) {
        conn.execute(
            "INSERT INTO compartments(id,session_id,harness,sequence,start_message,end_message,
                 start_message_id,end_message_id,title,content,p1,created_at)
             VALUES (?1,?2,?3,?1,?4,?5,?6,?7,'Reading the parser','Summary text','Summary detail',?1)",
            params![id, name.1, name.0, first, last, first_id, last_id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO compartment_chunk_embeddings(compartment_id,session_id,project_path,harness,
                 window_index,start_ordinal,end_ordinal,chunk_hash,model_id,dims,vector,created_at)
             VALUES (?1,?2,?3,?4,0,?5,?6,'hash','model',2,?7,1)",
            params![
                id,
                name.1,
                PROJECT,
                name.0,
                first,
                last,
                crate::embedding::encode(&[1.0, id as f32])
            ],
        )
        .unwrap();
    }
}

impl Twins {
    pub fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let store = |file: &str, name: (&str, &str)| {
            let db = ContextDb::create_for_tests(&dir.path().join(file)).unwrap();
            db.with_connection(|conn| {
                messages::index(conn, OTHER.0, OTHER.1, &entries(1..=3)).unwrap();
                messages::index(conn, name.0, name.1, &entries(1..=8)).unwrap();
                for tag in 1..=3 {
                    conn.execute(
                        "INSERT INTO tags(session_id,harness,message_id,tag_number,type)
                         VALUES (?1,?2,?3,?4,'message')",
                        params![name.1, name.0, format!("m{tag}"), tag],
                    )
                    .unwrap();
                }
                if name != NOW {
                    // What a switch renames, and the mapping it writes.
                    for table in ["message_history_index", "session_meta"] {
                        conn.execute(
                            &format!("UPDATE {table} SET session_id=?1, harness=?2 WHERE session_id=?3"),
                            [NOW.1, NOW.0, name.1],
                        )
                        .unwrap();
                    }
                    switch(conn, name, NOW);
                }
                conn.execute(
                    "INSERT INTO session_projects(session_id,harness,project_path,updated_at) VALUES (?1,?2,?3,1)",
                    [NOW.1, NOW.0, PROJECT],
                )
                .unwrap();
                summaries(conn, NOW, &[(1, "m1", 3, "m3"), (4, "m4", 6, "m6")]);
            });
            db
        };
        Self {
            moved: store("moved.db", LEFT),
            plain: store("plain.db", NOW),
            _dir: dir,
        }
    }

    pub fn each(&self, write: impl Fn(&mut Connection)) {
        self.moved.with_connection(&write);
        self.plain.with_connection(&write);
    }

    /// `read` answers the same of both, and never says the stored name.
    pub fn same<T: PartialEq + std::fmt::Debug>(
        &self,
        what: &str,
        read: impl Fn(&mut Connection) -> T,
    ) -> T {
        let moved = self.moved.with_connection(&read);
        let plain = self.plain.with_connection(&read);
        assert_eq!(moved, plain, "{what}");
        assert!(!format!("{moved:?}").contains(LEFT.1), "{what}: {moved:?}");
        moved
    }

    /// The chat's stored rows are the twin's, except for the name they carry.
    pub fn same_rows(&self, what: &str) {
        self.same(what, |conn| {
            let moved = storage_of(conn, NOW.0, NOW.1).unwrap().unwrap().session() == LEFT.1;
            if moved {
                assert_eq!(rows_of(conn, NOW.1), 0, "{what}: rows under the new name");
            }
            stored(conn)
        });
    }
}

/// Every row of the four tables and the index position, with [`LEFT`]
/// written as [`NOW`] and without the wall clock.
fn stored(conn: &Connection) -> BTreeMap<String, Vec<String>> {
    TABLES
        .iter()
        .chain(&["message_history_index"])
        .map(|table| {
            let columns: Vec<String> = conn
                .prepare("SELECT name FROM pragma_table_info(?1) ORDER BY cid")
                .unwrap()
                .query_map([table], |row| row.get(0))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap();
            let harness = columns.iter().any(|column| column == "harness");
            let values: Vec<String> = columns
                .iter()
                .filter(|column| *column != "updated_at")
                .map(|column| match column.as_str() {
                    "session_id" => format!("quote(replace(session_id,'{}','{}'))", LEFT.1, NOW.1),
                    "harness" if harness => format!(
                        "CASE WHEN session_id='{}' THEN quote('{}') ELSE quote(harness) END",
                        LEFT.1, NOW.0
                    ),
                    column => format!("quote({column})"),
                })
                .collect();
            let rows = conn
                .prepare(&format!(
                    "SELECT concat_ws('|', rowid, {}) FROM {table} ORDER BY rowid",
                    values.join(",")
                ))
                .unwrap()
                .query_map([], |row| row.get(0))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap();
            ((*table).to_owned(), rows)
        })
        .collect()
}

/// How many rows of the four tables carry the session id `id`.
pub(crate) fn rows_of(conn: &Connection, id: &str) -> i64 {
    TABLES
        .iter()
        .map(|table| {
            conn.query_row(
                &format!("SELECT count(*) FROM {table} WHERE session_id=?1"),
                [id],
                |row| row.get::<_, i64>(0),
            )
            .unwrap()
        })
        .sum()
}

fn semantic(vector: &[f32]) -> Semantic<'_> {
    Semantic {
        vector,
        model_id: "model",
        chunk_model_id: "model",
    }
}

pub(crate) fn scope<'a>(
    name: (&'a str, &'a str),
    seen: &'a BTreeMap<i64, String>,
    cutoff: i64,
) -> search::Scope<'a> {
    search::Scope {
        harness: name.0,
        session: name.1,
        project: Some(PROJECT),
        workspace: None,
        agent: None,
        memory_reader: Default::default(),
        cutoff,
        visible_messages: None,
        visible_summaries: Vec::new(),
        seen,
        memory_enabled: true,
        git_commits_enabled: true,
        git_repository: Some(true),
        semantic: Some(semantic(&[1.0, 0.0])),
    }
}

/// Every form in which the chat's messages are searched or dated.
pub(crate) fn answers(conn: &mut Connection) -> Vec<String> {
    let mut out = Vec::new();
    let seen = BTreeMap::new();
    let day =
        |n: i64| crate::summary::dates::utc_day(1_700_000_000_000 + n as u64 * 86_400_000).unwrap();
    for (input, cutoff) in [
        (
            json!({"query": "zirconium parser", "sources": ["message"]}),
            i64::MAX,
        ),
        // Part of the chat is in the model's view: only the rest is a result.
        (
            json!({"query": "zirconium parser", "sources": ["message"]}),
            5,
        ),
        // A literal probe is weighed by how much of the chat it matches.
        (
            json!({"query": "where is `page 4` read?", "sources": ["message"]}),
            i64::MAX,
        ),
        (
            json!({"query": "zirconium", "sources": ["message"], "from": day(2), "to": day(5)}),
            i64::MAX,
        ),
    ] {
        out.push(search::run(conn, &scope(NOW, &seen, cutoff), &input).unwrap());
        // A reranked search reads the candidates' stored text.
        let prepared = search::prepare(
            conn,
            &mut messages::Coverage::default(),
            &scope(NOW, &seen, cutoff),
            &input,
            Some(20),
        )
        .unwrap();
        assert!(!prepared.candidates().is_empty(), "{input}");
        out.push(prepared.candidates().join("\n---\n"));
    }
    out.push(format!(
        "{:?}",
        search::auto_hits(
            conn,
            &mut messages::Coverage::default(),
            &scope(NOW, &seen, i64::MAX),
            "how does the zirconium parser read a page"
        )
    ));
    for history in [
        lab::History::load(conn, PROJECT, None).unwrap(),
        lab::History::for_keeper(conn, PROJECT).unwrap(),
    ] {
        for input in [
            json!({"query": "zirconium parser", "include_agent": true}),
            json!({"query": "zirconium parser", "include_agent": true, "from": day(2), "to": day(5)}),
        ] {
            let found = history
                .search(conn, &input, Some(semantic(&[1.0, 0.0])))
                .unwrap();
            assert!(found.contains("The person's messages"), "{found}");
            assert!(found.contains("page 3"), "{found}");
            assert!(found.contains("page 4"), "{found}");
            out.push(found);
        }
        // The keeper's scope labels its chats; the lab's names one alone.
        for reference in ["3", "4-6", "s1:3", "s1:4-6"] {
            let read = lab::history_read(conn, PROJECT, &history.scope, &json!({"ref": reference}));
            out.push(read.map_or_else(|error| error, |read| read.text));
            out.push(format!(
                "{:?}",
                history
                    .scope
                    .citation(conn, PROJECT, &format!("history:{reference}"))
            ));
            out.push(format!(
                "{:?}",
                history.scope.verdict_citation(conn, PROJECT, reference)
            ));
        }
        out.push(format!(
            "{:?}",
            lab::history_read(
                conn,
                PROJECT,
                &history.scope,
                &json!({"from": day(1), "to": day(8)})
            )
            .map(|read| read.text)
        ));
    }
    let name = storage_of(conn, NOW.0, NOW.1).unwrap().unwrap();
    let times =
        crate::summary::dates::search_times(conn, &name, &[(1, "m1"), (6, "m6"), (2, "not-m2")]);
    assert_eq!(times.len(), 2, "{times:?}");
    out.push(format!(
        "{:?}",
        times.into_iter().collect::<BTreeMap<_, _>>()
    ));
    for newest in [true, false] {
        let near = crate::summary::dates::Near {
            low: 2,
            high: 5,
            newest,
        };
        out.push(format!(
            "{:?}",
            crate::summary::dates::search_time_near(conn, &name, near).unwrap()
        ));
    }
    out
}

#[test]
fn a_chat_that_switched_harness_is_searched_and_dated_as_its_twin() {
    let twins = Twins::new();
    twins.same_rows("indexed before the switch");
    let answers = twins.same("answers", answers);
    assert!(answers[0].contains("page 8"), "{}", answers[0]);
    assert!(answers
        .iter()
        .any(|a| a.contains("The person's message") && a.contains("page 3")));
}

/// The weight of a literal probe depends on how many messages the chat has,
/// which is kept under its current name: with it, the only message that has
/// the rare word ranks above those that have the common one.
#[test]
fn a_probe_is_weighed_by_the_number_of_messages_under_the_current_name() {
    let twins = Twins::new();
    twins.each(|conn| {
        messages::index(conn, NOW.0, NOW.1, &[entry(9, "Only the quartzite clue")]).unwrap()
    });
    let ranked = twins.same("probe weights", |conn| {
        let name = storage_of(conn, NOW.0, NOW.1).unwrap().unwrap();
        let reach = messages::reach(conn, &mut messages::Coverage::default(), &name, None);
        let probes = ["needle", "quartzite"].map(String::from);
        let wanted = messages::Query {
            text: "neither word occurs",
            limit: 9,
            probes: &probes,
            dates: None,
            visible: None,
        };
        messages::search(conn, &name, &wanted, i64::MAX, true, &reach)
            .iter()
            .map(|hit| hit.number)
            .collect::<Vec<_>>()
    });
    assert_eq!(ranked.len(), 9);
    assert_eq!(ranked[0], 9, "{ranked:?}");
}

/// Messages a chat got after its switch join the ones it had.
#[test]
fn a_switched_chat_cannot_append_under_a_storage_id_owned_by_another_harness() {
    let twins = Twins::new();
    twins.moved.with_connection(|conn| {
        // The current watermark is valid, but the ID the chat uses for its
        // rows has acquired an owner other than the chat's storage harness.
        conn.execute(
            "INSERT INTO message_history_index
                (session_id, harness, last_indexed_ordinal, dirty_floor_ordinal, updated_at)
             VALUES (?1, 'mock', 8, 0, 0)",
            [LEFT.1],
        )
        .unwrap();
        let last = |conn: &Connection| {
            conn.query_row(
                "SELECT MAX(message_ordinal) FROM message_history_source WHERE session_id=?1",
                [LEFT.1],
                |row| row.get::<_, i64>(0),
            )
            .unwrap()
        };
        messages::index(conn, NOW.0, NOW.1, &entries(9..=9)).unwrap();
        assert_eq!(last(conn), 8);

        conn.execute(
            "DELETE FROM message_history_index WHERE session_id=?1",
            [LEFT.1],
        )
        .unwrap();
        messages::index(conn, NOW.0, NOW.1, &entries(9..=9)).unwrap();
        assert_eq!(
            last(conn),
            9,
            "the switched chat can write once the foreign owner is gone"
        );
    });
}

#[test]
fn a_chat_that_switched_harness_is_written_and_truncated_as_its_twin() {
    let twins = Twins::new();
    let write = |what: &str, write: &dyn Fn(&mut Connection)| {
        twins.each(write);
        twins.same_rows(what);
        twins.same(what, answers);
    };
    write("new messages", &|conn| {
        messages::index(conn, NOW.0, NOW.1, &entries(1..=12)).unwrap()
    });
    write("a longer newest message", &|conn| {
        messages::index(
            conn,
            NOW.0,
            NOW.1,
            &[entry(12, "It grew by a zirconium word")],
        )
        .unwrap()
    });
    write("reconciled after an edit", &|conn| {
        let mut all = entries(1..=12);
        all[4] = entry(5, "An edited zirconium sentence on page 4");
        messages::reconcile_for_move_test(conn, NOW.0, NOW.1, &all).unwrap()
    });
    write("a row the map lost is replaced", &|conn| {
        let id = storage_of(conn, NOW.0, NOW.1).unwrap().unwrap();
        conn.execute(
            "DELETE FROM message_fts_rowid_map WHERE session_id=?1 AND message_ordinal IN (7, 12)",
            [id.id()],
        )
        .unwrap();
        messages::reconcile_for_move_test(
            conn,
            NOW.0,
            NOW.1,
            &[entry(7, "Seven again: zirconium page 7")],
        )
        .unwrap();
        messages::index(conn, NOW.0, NOW.1, &[entry(12, "Twelve again: zirconium")]).unwrap()
    });
    write("truncated", &|conn| {
        crate::search::background::truncate(conn, &key(NOW), 10)
    });
    write("forgotten and indexed again", &|conn| {
        messages::forget_from(conn, NOW.0, NOW.1, 9).unwrap();
        messages::index(conn, NOW.0, NOW.1, &entries(9..=11)).unwrap()
    });
}

/// The state of the store as far as the living chat is concerned.
fn living(conn: &mut Connection) -> (BTreeMap<String, Vec<String>>, Vec<String>) {
    (stored(conn), answers(conn))
}

#[test]
fn erasing_the_name_a_chat_left_takes_nothing_from_the_chat() {
    let twins = Twins::new();
    twins.moved.with_connection(|conn| {
        let before = living(conn);
        crate::retire::delete::erase_chat(conn, LEFT.1, LEFT.0.into(), None).unwrap();
        assert_eq!(living(conn), before, "chat.erase");
        crate::retire::delete::erase_project_chat(conn, LEFT.1, LEFT.0.into()).unwrap();
        assert_eq!(living(conn), before, "project removal");
        crate::retire::rows::begin_delete(conn, LEFT.1, "agent", 1).unwrap();
        crate::retire::delete::delete_session(
            conn,
            crate::retire::delete::Target {
                session: LEFT.1,
                agent: "agent",
            },
        )
        .unwrap();
        crate::retire::rows::finish_delete(conn, LEFT.1, 2).unwrap();
        assert_eq!(living(conn), before, "retire");
        for table in crate::retire::holders::harness_tables(conn).unwrap() {
            assert!(
                crate::retire::holders::table_harnesses(conn, &table, LEFT.1)
                    .unwrap()
                    .is_empty(),
                "{table} names a holder of the name the chat left"
            );
        }
    });
    // The retire's fence still stands, and closes the left name only.
    twins.each(|conn| messages::index(conn, NOW.0, NOW.1, &entries(1..=10)).unwrap());
    twins.same_rows("indexed behind the fence");
}

/// The left name closed by a retire and the move recorded under it are both
/// reasons to delete a row found without a map entry, if it were the left
/// name's row.
#[test]
fn the_clean_up_of_late_rows_repairs_the_rows_of_the_chat_that_went_on() {
    let twins = Twins::new();
    let moved_away = json!({
        "state": "moved", "version": 3, "source_runner_entries": true,
        "source_harness": LEFT.0, "source_session": LEFT.1,
        "runner": "thalamus-harness", "harness": NOW.0, "session": NOW.1,
    });
    twins.moved.with_connection(|conn| {
        conn.execute(
            "INSERT INTO schema_migrations_meta(key,value) VALUES (?1,?2)",
            [
                crate::move_in::fence_key(LEFT.0, LEFT.1),
                moved_away.to_string(),
            ],
        )
        .unwrap();
        crate::retire::rows::begin_delete(conn, LEFT.1, "agent", 1).unwrap();
        crate::retire::rows::finish_delete(conn, LEFT.1, 2).unwrap();
        let before = answers(conn);
        let rows = stored(conn);
        conn.execute(
            "DELETE FROM message_fts_rowid_map WHERE session_id=?1 AND message_ordinal IN (2, 5)",
            [LEFT.1],
        )
        .unwrap();
        conn.execute(
            "UPDATE message_fts_rowid_map_backfill_state SET completed=1",
            [],
        )
        .unwrap();
        (before, rows)
    });
    let path = twins.moved.path.clone();
    let run = || {
        // One round can leave a deferred row to the next.
        (0..3).any(|_| {
            crate::search::messages::row_map::cleanup::run(&path, &IndexGeneration::default())
                .unwrap()
        })
    };
    assert!(run());
    twins.moved.with_connection(|conn| {
        let mapped: i64 = conn
            .query_row(
                "SELECT count(*) FROM message_fts_rowid_map WHERE session_id=?1",
                [LEFT.1],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(mapped, 8);
        let text: i64 = conn
            .query_row(
                "SELECT count(*) FROM message_history_fts WHERE session_id=?1",
                [LEFT.1],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(text, 8);
    });
}

/// While the chat that went on is being moved again, its rows wait.
#[test]
fn the_clean_up_waits_for_work_on_the_chats_current_name() {
    let twins = Twins::new();
    twins.moved.with_connection(|conn| {
        conn.execute(
            "INSERT INTO schema_migrations_meta(key,value) VALUES (?1,?2)",
            [
                crate::move_in::fence_key(NOW.0, NOW.1),
                json!({"state": "moving"}).to_string(),
            ],
        )
        .unwrap();
        conn.execute(
            "DELETE FROM message_fts_rowid_map WHERE session_id=?1 AND message_ordinal=2",
            [LEFT.1],
        )
        .unwrap();
        conn.execute(
            "UPDATE message_fts_rowid_map_backfill_state SET completed=1",
            [],
        )
        .unwrap();
    });
    let done = crate::search::messages::row_map::cleanup::run(
        &twins.moved.path,
        &IndexGeneration::default(),
    )
    .unwrap();
    assert!(!done);
    twins
        .moved
        .with_connection(|conn| assert_eq!(rows_of(conn, LEFT.1), 8 + 7 + 8 + 3));
}

#[test]
fn deleting_the_living_chat_deletes_its_rows_under_every_name_and_the_mapping() {
    for purpose in ["erase", "project removal", "retire"] {
        let twins = Twins::new();
        twins.moved.with_connection(|conn| {
            // A row a writer left under the new name goes too.
            conn.execute(
                "INSERT INTO message_history_fts(session_id,message_ordinal,message_id,role,content)
                 VALUES (?1,99,'late','user','late')",
                [NOW.1],
            )
            .unwrap();
            let other = rows_of(conn, OTHER.1);
            match purpose {
                "erase" => {
                    crate::retire::delete::erase_chat(conn, NOW.1, NOW.0.into(), None).unwrap()
                }
                "retire" => {
                    crate::retire::delete::delete_session(
                        conn,
                        crate::retire::delete::Target {
                            session: NOW.1,
                            agent: "agent",
                        },
                    )
                    .unwrap();
                }
                _ => crate::retire::delete::erase_project_chat(conn, NOW.1, NOW.0.into()).unwrap(),
            }
            for name in [LEFT, NOW] {
                assert_eq!(rows_of(conn, name.1), 0, "{purpose}: {name:?}");
                for table in [
                    "message_history_index",
                    "session_meta",
                    "chat_storage_names",
                ] {
                    let left: i64 = conn
                        .query_row(
                            &format!("SELECT count(*) FROM {table} WHERE session_id=?1"),
                            [name.1],
                            |row| row.get(0),
                        )
                        .unwrap();
                    assert_eq!(left, 0, "{purpose}: {table} under {name:?}");
                }
            }
            assert_eq!(rows_of(conn, OTHER.1), other, "{purpose}");
            // The left name is an ordinary free name again.
            assert_eq!(
                storage_of(conn, LEFT.0, LEFT.1).unwrap(),
                Some(StorageName::own(LEFT.0, LEFT.1))
            );
        });
    }
}

/// A switch in another process can take the chat's rows on to a new name
/// while the delete of the old one is under way. A trigger plays the switch,
/// once before the delete looks for the chat's tags and once after it found
/// them, while it deletes them. The tags left at that moment stay.
#[test]
fn a_switch_during_a_delete_keeps_the_rows_it_took_to_another_name() {
    for (table, stopped) in [("message_history_index", false), ("tags", true)] {
        let twins = Twins::new();
        twins.moved.with_connection(|conn| {
            conn.execute_batch(&format!(
                "CREATE TRIGGER switched AFTER DELETE ON {table} BEGIN
                     UPDATE chat_storage_names SET session_id='next', harness='broca' WHERE session_id='{}';
                 END;",
                NOW.1
            ))
            .unwrap();
            match crate::retire::delete::erase_chat(conn, NOW.1, NOW.0.into(), None) {
                Err(error) => {
                    assert!(stopped && error.contains("went to another chat"), "{table}: {error}")
                }
                Ok(()) => assert!(!stopped, "{table}"),
            }
            let tags: i64 = conn
                .query_row(
                    "SELECT count(*) FROM tags WHERE session_id=?1",
                    [LEFT.1],
                    |row| row.get(0),
                )
                .unwrap();
            // The tag whose delete set off the second switch was still the
            // chat's own.
            assert_eq!(tags, if stopped { 2 } else { 3 }, "{table}");
        });
    }
}

/// The fence drops late writes of the chat that is deleted, whose rows carry
/// its earlier name.
#[test]
fn the_retire_fence_closes_the_storage_name_of_the_chat_it_closes() {
    let twins = Twins::new();
    twins.moved.with_connection(|conn| {
        crate::retire::rows::begin_delete(conn, NOW.1, "agent", 1).unwrap();
        for sql in [
            "INSERT INTO message_fts_rowid_map(session_id,message_ordinal,fts_rowid) VALUES (?1,50,50)",
            "INSERT INTO message_history_source(session_id,message_id,message_ordinal,source_version,
                 normalized_content_hash,role,harness,updated_at) VALUES (?1,'late',50,'','','user','pi',1)",
            "INSERT INTO tags(session_id,harness,tag_number,type) VALUES (?1,'pi',50,'message')",
        ] {
            assert_eq!(conn.execute(sql, [LEFT.1]).unwrap(), 0, "{sql}");
        }
        let refused: i64 = conn
            .query_row(
                "SELECT fenced_writes FROM retire_chats WHERE session=?1",
                [NOW.1],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(refused, 3);
        let error = conn
            .execute(
                "UPDATE message_fts_rowid_map SET session_id='elsewhere' WHERE session_id=?1",
                [LEFT.1],
            )
            .unwrap_err();
        assert!(error.to_string().contains("session_retired"), "{error}");
    });
}

/// A late indexer still running under the name the chat left writes nothing.
#[test]
fn the_name_a_chat_left_writes_and_finds_nothing() {
    let twins = Twins::new();
    twins.moved.with_connection(|conn| {
        let before = living(conn);
        for name in [LEFT, ("opencode", LEFT.1)] {
            messages::index(conn, name.0, name.1, &entries(1..=20)).unwrap();
            messages::reconcile_for_move_test(conn, name.0, name.1, &[entry(1, "other words")])
                .unwrap();
            messages::forget_from(conn, name.0, name.1, 1).unwrap();
            assert_eq!(living(conn), before, "{name:?}");
            let seen = BTreeMap::new();
            let found = search::run(
                conn,
                &scope(name, &seen, i64::MAX),
                &json!({"query": "zirconium", "sources": ["message"]}),
            )
            .unwrap();
            assert!(!found.contains("page"), "{found}");
        }
    });
}

/// Every statement that a search, a dated read or an index write runs on the
/// message tables has the query plan it has for a chat stored under its own
/// name.
#[test]
fn the_statements_keep_the_query_plans_of_a_chat_under_its_own_name() {
    use rusqlite::trace::{TraceEvent, TraceEventCodes};
    use std::collections::BTreeSet;
    use std::sync::{Arc, Mutex};
    let twins = Twins::new();
    // How the storage name itself is found differs by one lookup, and
    // `the_lookups_search_an_index` checks those plans.
    let named = |sql: &str| {
        TABLES[..3].iter().any(|table| sql.contains(table)) && !sql.contains("chat_storage_names")
    };
    let plans = twins.same("query plans", |conn| {
        let traced = Arc::new(Mutex::new(BTreeSet::new()));
        let seen = Arc::clone(&traced);
        conn.trace_v2(
            TraceEventCodes::SQLITE_TRACE_STMT,
            Some(move |event: TraceEvent<'_>| {
                if let TraceEvent::Stmt(statement, sql) = event {
                    // Records that start with a comment are the internals of
                    // triggers and virtual tables.
                    if !sql.trim_start().starts_with("--") {
                        seen.lock().unwrap().insert(statement.sql().into_owned());
                    }
                }
            }),
        )
        .unwrap();
        answers(conn);
        messages::index(conn, NOW.0, NOW.1, &entries(1..=12)).unwrap();
        messages::reconcile_for_move_test(conn, NOW.0, NOW.1, &[entry(5, "An edit")]).unwrap();
        crate::search::background::truncate(conn, &key(NOW), 10);
        conn.trace_v2(TraceEventCodes::empty(), None::<fn(TraceEvent<'_>)>)
            .unwrap();
        let statements = traced.lock().unwrap().clone();
        statements
            .iter()
            .filter(|sql| named(sql))
            // The test's own reads of whole tables.
            .filter(|sql| !sql.contains("concat_ws"))
            .map(|sql| {
                let mut explain = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
                let steps: Vec<String> = explain
                    .raw_query()
                    .mapped(|row| row.get(3))
                    .collect::<rusqlite::Result<_>>()
                    .unwrap();
                (sql.split_whitespace().collect::<Vec<_>>().join(" "), steps)
            })
            .collect::<Vec<_>>()
    });
    assert!(plans.len() > 20, "{plans:#?}");
    for (sql, steps) in &plans {
        eprintln!("{sql}");
        for step in steps {
            eprintln!("    {step}");
        }
    }
}

/// A saved value of a reply, for the apps' tests.
pub(crate) fn without_clock(mut reply: Value) -> Value {
    reply["as_of_ms"] = Value::Null;
    reply
}

/// Two harnesses have a chat under one session id. A switch of the one can't
/// take the other's rows along, and erasing the switched name leaves them.
#[test]
fn a_switch_does_not_take_a_namesakes_rows() {
    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("a.db")).unwrap();
    db.with_connection(|conn| {
        let (ours, namesake) = (("pi", "x"), ("opencode", "x"));
        let first = entry(1, "marmalade of the namesake");
        messages::index(conn, namesake.0, namesake.1, std::slice::from_ref(&first)).unwrap();
        let finds = |conn: &mut Connection, words: &str| {
            let seen = BTreeMap::new();
            let input = json!({"query": "marmalade", "sources": ["message"]});
            search::run(conn, &scope(namesake, &seen, i64::MAX), &input)
                .unwrap()
                .contains(words)
        };
        assert!(finds(conn, "namesake"));
        // What a switch of the other chat would write.
        let storage = storage_of(conn, ours.0, ours.1).unwrap().unwrap();
        assert!(set(conn, ("broca", "y"), &storage).is_err());
        messages::index(
            conn,
            namesake.0,
            namesake.1,
            &[first, entry(2, "second marmalade")],
        )
        .unwrap();
        let rows = rows_of(conn, namesake.1);
        crate::retire::delete::erase_chat(conn, "y", "broca".into(), None).unwrap();
        assert_eq!(rows_of(conn, namesake.1), rows);
        assert!(finds(conn, "namesake") && finds(conn, "second"));
    });
}
