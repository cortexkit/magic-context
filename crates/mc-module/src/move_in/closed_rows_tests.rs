//! The four large message tables across switches with closed history: no
//! switch writes them, the indexer brings them up to date afterwards, and
//! what is stored is found under the chat's current name.

use super::*;
use crate::base_joined_tests::storage_name_chat_tests as twins;
use crate::search::background::run_indexer;
use crate::search::messages::{self, IndexGeneration};
use crate::storage_name::{storage_of, StorageName, TABLES};
use cortexkit_role_compaction::view::EditOp;

type Name = (&'static str, &'static str);

/// The first name of the chat, and the last one. The apps' test replica
/// serves the last; both are of one harness.
const FIRST: Name = ("opencode2", twins::LEFT.1);
const NOW: Name = twins::NOW;
const LAST_CLOSED: u64 = 6;
/// The pages of messages a harness added of its own start here.
const ADDED: u64 = 300;

/// A chat as its runner has it: the messages with their text, and what it
/// applied. The stores are the module's.
struct Chat {
    fixture: ClosedFixture,
    name: Name,
    entries: Vec<Entry>,
    view: View,
}

/// Message `number` with the text of page `page`. The page names the message
/// for good; its number and id can change in a switch.
fn page(number: u64, mid: &str, page: u64) -> Entry {
    let text = format!("The needle parser reads page {page} of the zirconium file");
    let mut entry = twins::entry(number, &text);
    entry.mid = mid.into();
    entry.role = twins::entry(page, "").role;
    entry.written_at = twins::entry(page, "").written_at;
    entry.parts[0].tag = Some(page);
    entry
}

fn pages(entries: &[Entry]) -> Vec<u64> {
    entries
        .iter()
        .map(|entry| entry.parts[0].tag.unwrap())
        .collect()
}

impl Chat {
    /// Twelve messages, all indexed. Three summaries end at 3, 6 and 8, and
    /// the applied view cuts through 8.
    fn new() -> Self {
        let mut fixture = ClosedFixture::new(12, LAST_CLOSED, 8, 8);
        let entries: Vec<Entry> = (1..=12).map(|n| page(n, &format!("m{n}"), n)).collect();
        let mut conn = fixture.context();
        conn.execute_batch(
            "DELETE FROM message_history_fts; DELETE FROM message_fts_rowid_map;
             DELETE FROM message_history_source; DELETE FROM compartments; DELETE FROM notes;",
        )
        .unwrap();
        for table in ["tags", "compression_depth"] {
            conn.execute(
                &format!("UPDATE {table} SET session_id=?1,harness=?2"),
                [FIRST.1, FIRST.0],
            )
            .unwrap();
        }
        // A number the old plugin gave out after the messages of the list.
        conn.execute(
            "INSERT INTO tags(session_id,harness,tag_number,type) VALUES (?1,?2,500,'message')",
            [FIRST.1, FIRST.0],
        )
        .unwrap();
        project(&conn, FIRST);
        messages::index(
            &mut conn,
            "pi",
            "other",
            &(1..=3)
                .map(|n| page(n, &format!("o{n}"), n))
                .collect::<Vec<_>>(),
        )
        .unwrap();
        twins::summaries(
            &conn,
            FIRST,
            &[(1, "m1", 3, "m3"), (4, "m4", 6, "m6"), (7, "m7", 8, "m8")],
        );
        drop(conn);
        let state = fixture
            .store
            .load(&SessionRef::new(RUNNER, FROM, SOURCE))
            .unwrap();
        fixture.store = Store::open(&fixture.dir.path().join("sessions.db")).unwrap();
        let chat = Self {
            fixture,
            name: FIRST,
            entries,
            view: source_view(8, 7),
        };
        chat.fixture.store.save(&chat.key(), &state).unwrap();
        chat.index();
        chat
    }

    fn key(&self) -> SessionRef {
        SessionRef::new(RUNNER, self.name.0, self.name.1)
    }

    fn conn(&self) -> Connection {
        crate::retire::metadata::test_guard::open(self.fixture.dir.path().join("context.db"))
            .unwrap()
    }

    fn index(&self) {
        run_indexer(&mut self.conn(), &self.key(), &self.entries);
    }

    /// New messages, which the runner adds and the indexer reads.
    fn grow(&mut self, prefix: &str, count: u64) {
        for _ in 0..count {
            let number = self.entries.len() as u64 + 1;
            let next = pages(&self.entries)
                .into_iter()
                .filter(|page| *page < ADDED)
                .max()
                .unwrap()
                + 1;
            self.entries
                .push(page(number, &format!("{prefix}{number}"), next));
        }
        self.index();
    }

    /// The list of a switch to `to` that leaves the messages up to `border`,
    /// and the chat's messages in the new harness. The messages after the
    /// border get new ids, or keep theirs when `prefix` is empty; with `added`, the new harness puts one of its own
    /// after that message, which shifts every later number.
    fn list(&self, to: Name, border: u64, prefix: &str, added: Option<u64>) -> (Value, Vec<Entry>) {
        let (closed, kept) = self.entries.split_at(border as usize);
        let mut entries = closed.to_vec();
        let mut rows = Vec::new();
        let mut push = |old: Option<&Entry>, page_number| {
            let number = entries.len() as u64 + 1;
            let mid = match old {
                Some(old) if prefix.is_empty() => old.mid.clone(),
                _ => format!("{prefix}{number}"),
            };
            let entry = page(number, &mid, page_number);
            let mut row = json!({"entry": Entry::new(
                number, &entry.mid, entry.role.clone(), entry.written_at, vec![entry.parts[0].clone().compact()],
            )});
            if let Some(old) = old {
                row["source"] = json!([{"ordinal": old.ordinal, "mid": old.mid,
                    "parts": [{"id": "p", "to": ["p"]}]}]);
            }
            rows.push(row);
            entries.push(entry);
        };
        for old in kept {
            push(Some(old), old.parts[0].tag.unwrap());
            if added == Some(old.ordinal) {
                push(None, ADDED + old.ordinal);
            }
        }
        let newest = entries.last().unwrap();
        let old_newest = self.entries.last().unwrap();
        let border_entry = &self.entries[border as usize - 1];
        let list = json!({
            "list_version":2,
            "sealed_through":{"ordinal":border,"mid":border_entry.mid,"tag_checkpoint":border},
            "source_newest":{"ordinal":old_newest.ordinal,"mid":old_newest.mid},
            "view":self.view,
            "session":{"runner":RUNNER,"harness":to.0,"session":to.1},
            "source_harness":self.name.0,"source_session":self.name.1,"source_runner_entries":true,
            "preset":"head","model":{"provider":"test","model":"model"},
            "context_window":100_000,"output_reserve":1_000,"now":10,
            "rules":{"signed_parts":"none","history_edit_cost":"suffix"},
            "newest":Cursor::new(newest.ordinal, &newest.mid, "digest"),"messages":rows,
            "tag_floor":500,
        });
        (list, entries)
    }

    /// Switch, up to the moment the new chat's runner has applied its first
    /// view. The indexer has not run yet.
    fn switch(&mut self, to: Name, border: u64, prefix: &str, added: Option<u64>) -> Moved {
        let (list, entries) = self.list(to, border, prefix, added);
        let list = parse(&list);
        let checked = self.fixture.check(&list, RUNNER);
        assert!(checked.details.is_empty(), "{:?}", checked.details);
        let moved = self.fixture.run(&list, RUNNER).unwrap();
        assert!(!moved.source_advanced);
        assert_eq!(moved.tag_checkpoint, 500);
        self.name = to;
        self.entries = entries;
        self.view = moved.view.clone();
        let mut state = self.fixture.store.load(&self.key()).unwrap();
        state.newest_applied = moved.view.version;
        self.fixture.store.save(&self.key(), &state).unwrap();
        moved
    }

    /// The pages a search in this chat finds, by message number, and each
    /// under the id the message has now.
    fn found(&self) -> Vec<u64> {
        let conn = self.conn();
        let Some(name) = storage_of(&conn, self.name.0, self.name.1).unwrap() else {
            return Vec::new();
        };
        let reach = messages::reach(&conn, &mut messages::Coverage::default(), &name, None);
        let wanted = messages::Query {
            text: "zirconium",
            limit: 100,
            probes: &[],
            dates: None,
            visible: None,
        };
        let mut hits = messages::search(&conn, &name, &wanted, i64::MAX, false, &reach);
        hits.sort_by_key(|hit| hit.number);
        hits.iter()
            .map(|hit| {
                let entry = &self.entries[hit.number as usize - 1];
                assert_eq!(hit.message_id, entry.mid);
                let page = entry.parts[0].tag.unwrap();
                assert!(hit.content.contains(&format!("page {page} ")), "{hit:?}");
                page
            })
            .collect()
    }

    /// A search finds every message, each once.
    fn finds_all(&self, what: &str) {
        assert_eq!(self.found(), pages(&self.entries), "{what}");
    }
}

/// The day message `n` was written.
fn day(n: u64) -> String {
    crate::summary::dates::utc_day(twins::entry(n, "").written_at).unwrap()
}

fn project(conn: &Connection, name: Name) {
    conn.execute(
        "INSERT INTO session_projects(session_id,harness,project_path,updated_at) VALUES (?1,?2,?3,1)",
        [name.1, name.0, twins::PROJECT],
    )
    .unwrap();
}

/// Every column and the row number of every row of the four tables, up to the
/// message (or, for the tags, the number) `through`.
fn dump(conn: &Connection, through: u64) -> Vec<String> {
    TABLES
        .iter()
        .flat_map(|table| {
            let number = if *table == "tags" {
                "tag_number"
            } else {
                "message_ordinal"
            };
            let mut statement = conn
                .prepare(&format!(
                    "SELECT rowid,* FROM {table} WHERE session_id<>'other' AND CAST({number} AS INTEGER)<=?1 ORDER BY rowid"
                ))
                .unwrap();
            let columns = statement.column_count();
            statement
                .query_map([through as i64], |row| {
                    let values: Vec<String> = (0..columns)
                        .map(|column| format!("{:?}", row.get_ref(column).unwrap()))
                        .collect();
                    Ok(format!("{table}: {}", values.join(" | ")))
                })
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
        })
        .collect()
}

/// The rows of the four tables, the mapping and the indexing progress.
fn message_state(conn: &Connection) -> Vec<String> {
    let mut lines = dump(conn, i64::MAX as u64);
    for sql in [
        "SELECT concat_ws('|','name',session_id,harness,storage_session_id,storage_harness) FROM chat_storage_names ORDER BY 1",
        "SELECT concat_ws('|','progress',session_id,harness,last_indexed_ordinal,dirty_floor_ordinal) FROM message_history_index ORDER BY 1",
    ] {
        lines.extend(
            conn.prepare(sql)
                .unwrap()
                .query_map([], |row| row.get::<_, String>(0))
                .unwrap()
                .map(Result::unwrap),
        );
    }
    lines
}

fn progress(conn: &Connection, name: Name) -> Option<(i64, i64)> {
    conn.query_row(
        "SELECT last_indexed_ordinal,dirty_floor_ordinal FROM message_history_index WHERE session_id=?1 AND harness=?2",
        [name.1, name.0],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .optional()
    .unwrap()
}

const SECOND: Name = ("broca", "middle");
const THIRD: Name = ("pi", "next");

#[test]
fn a_switch_rewinds_to_the_first_unreadable_message_without_carrying_the_record() {
    use mc_db::search_gaps::{self, Gap, Reason};

    let mut chat = Chat::new();
    let conn = chat.conn();
    let tx = conn.unchecked_transaction().unwrap();
    crate::search::messages::test_support::delete_mapped(
        &tx,
        &crate::storage_name::StorageId::own(FIRST.1),
        3,
        4,
    )
    .unwrap();
    tx.execute(
        "DELETE FROM message_history_source WHERE session_id=?1 AND message_ordinal BETWEEN 3 AND 4",
        [FIRST.1],
    ).unwrap();
    search_gaps::append(
        &tx,
        FIRST.1,
        Gap {
            first: 3,
            through: 4,
            reason: Reason::Missing,
        },
    )
    .unwrap();
    tx.commit().unwrap();

    chat.switch(SECOND, LAST_CLOSED, "b", None);
    assert_eq!(progress(&conn, SECOND), Some((2, 3)));
    assert!(search_gaps::read(&conn, FIRST.1).unwrap().is_empty());
    assert!(search_gaps::read(&conn, SECOND.1).unwrap().is_empty());
    chat.index();
    assert_eq!(progress(&conn, SECOND), Some((12, 0)));
    chat.finds_all("after reading the previously skipped part");
}

#[test]
fn a_switch_writes_no_stored_message_and_hands_over_the_progress() {
    let mut chat = Chat::new();
    let conn = chat.conn();
    let before = message_state(&conn);
    let rows = dump(&conn, u64::MAX >> 1);
    let (list, _) = chat.list(SECOND, LAST_CLOSED, "b", None);
    assert!(chat.fixture.check(&parse(&list), RUNNER).details.is_empty());
    assert_eq!(message_state(&conn), before, "a check wrote");
    chat.switch(SECOND, LAST_CLOSED, "b", None);
    assert_eq!(dump(&conn, u64::MAX >> 1), rows);
    let stored = storage_of(&conn, SECOND.0, SECOND.1).unwrap().unwrap();
    assert_eq!((stored.harness(), stored.session()), FIRST);
    assert_eq!(storage_of(&conn, FIRST.0, FIRST.1).unwrap(), None);
    assert_eq!(progress(&conn, FIRST), None);
    assert_eq!(progress(&conn, SECOND), Some((6, 7)));
    chat.index();
    assert_eq!(progress(&conn, SECOND), Some((12, 0)));
    assert_eq!(dump(&conn, LAST_CLOSED), {
        let mut closed = rows;
        closed.retain(|row| dump(&conn, LAST_CLOSED).contains(row));
        closed
    });
    chat.finds_all("after the indexer");
}

/// Out, on, and back to the first harness, with new messages in between and
/// one switch that shifts the numbers. Beside a twin that always had the last
/// name and the same messages, every search, date, app read and vector is the
/// same.
#[tokio::test]
async fn three_switches_in_a_row_leave_one_chat_under_its_first_storage_name() {
    let mut chat = Chat::new();
    let conn = chat.conn();
    for (to, border, prefix, added) in [
        (SECOND, LAST_CLOSED, "b", Some(9)),
        (THIRD, 8, "c", None),
        (NOW, 8, "d", None),
    ] {
        let closed = dump(&conn, border);
        chat.switch(to, border, prefix, added);
        assert_eq!(chat.found(), pages(&chat.entries)[..border as usize]);
        chat.index();
        assert_eq!(dump(&conn, border), closed, "{to:?}");
        chat.finds_all("after a switch");
        chat.grow(prefix, 2);
        chat.finds_all("after new messages");
        let stored = storage_of(&conn, to.0, to.1).unwrap().unwrap();
        assert_eq!((stored.harness(), stored.session()), FIRST);
    }
    let mapped: i64 = conn
        .query_row("SELECT count(*) FROM chat_storage_names", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(mapped, 1);
    // An old message, one from the middle harness and a new one, each once.
    for (page, mid) in [(2, "m2"), (13, "d14"), (18, "d19")] {
        let hits = chat
            .entries
            .iter()
            .filter(|entry| entry.parts[0].tag == Some(page))
            .map(|entry| entry.mid.as_str())
            .collect::<Vec<_>>();
        assert_eq!(hits, [mid]);
    }

    let dir = tempfile::tempdir().unwrap();
    let plain = ContextDb::create_for_tests(&dir.path().join("plain.db")).unwrap();
    plain.with_connection(|conn| {
        project(conn, NOW);
        let other: Vec<_> = (1..=3).map(|n| page(n, &format!("o{n}"), n)).collect();
        messages::index(conn, "pi", "other", &other).unwrap();
        twins::summaries(
            conn,
            NOW,
            &[(1, "m1", 3, "m3"), (4, "m4", 6, "m6"), (7, "b7", 8, "b8")],
        );
        run_indexer(conn, &SessionRef::new(RUNNER, NOW.0, NOW.1), &chat.entries);
    });
    let moved = chat.fixture.db();
    let mids: Vec<String> = chat.entries.iter().map(|entry| entry.mid.clone()).collect();
    assert_eq!(
        moved.with_connection(twins::answers),
        plain.with_connection(twins::answers)
    );
    let app = crate::app_read::storage_name_tests::app_answers(&moved, &mids);
    assert_eq!(app[0]["hits"].as_array().unwrap().len(), mids.len());
    assert_eq!(
        app,
        crate::app_read::storage_name_tests::app_answers(&plain, &mids)
    );
    let embed = |db| crate::search_joined_tests::chunks::embedded(db, NOW, 3);
    let vectors = embed(&moved).await;
    assert_eq!(vectors.0, 3);
    assert_eq!(vectors, embed(&plain).await);
}

/// Between a switch and the indexer's clean-up the rows after the border hold
/// the old harness's messages. No reader takes one.
#[tokio::test]
async fn until_the_clean_up_no_reader_takes_a_row_after_the_border() {
    let mut chat = Chat::new();
    // The summary after the border and the second message after it get other
    // numbers, so that every old row there names a wrong message.
    chat.switch(NOW, LAST_CLOSED, "d", Some(7));
    let db = chat.fixture.db();
    assert_eq!(chat.found(), [1, 2, 3, 4, 5, 6]);
    let old_words = |text: &str| {
        (7..=12).any(|page| text.contains(&format!("page {page} ")))
            || (7..=12).any(|n| text.contains(&format!("m{n}")))
    };
    db.with_connection(|conn| {
        let seen = BTreeMap::new();
        for input in [
            json!({"query": "zirconium parser", "sources": ["message"]}),
            json!({"query": "where is `page 9` read?", "sources": ["message"]}),
            json!({"query": "zirconium", "sources": ["message"], "from": "2023-01-01", "to": "2024-12-31"}),
        ] {
            let prepared = crate::search::prepare(
                conn,
                &mut messages::Coverage::default(),
                &twins::scope(NOW, &seen, i64::MAX),
                &input,
                Some(20),
            )
            .unwrap();
            let candidates = prepared.candidates().join("\n");
            // A summary word hit reranks the summary itself rather than
            // reading from the old message stream across the border.
            let dated = input.get("from").is_some();
            if dated {
                assert!(candidates.contains("page 6"), "{candidates}");
            } else {
                assert!(candidates.contains("Reading the parser\nSummary detail"), "{candidates}");
            }
            assert!(!old_words(&candidates), "{candidates}");
            let reply =
                crate::search::run(conn, &twins::scope(NOW, &seen, i64::MAX), &input).unwrap();
            assert_eq!(reply.contains("range=7-9"), !dated, "{reply}");
            assert!(!old_words(&reply), "{reply}");
        }
        for history in [
            crate::search::lab::History::load(conn, twins::PROJECT, None).unwrap(),
            crate::search::lab::History::for_keeper(conn, twins::PROJECT).unwrap(),
        ] {
            let found = history
                .search(conn, &json!({"query": "zirconium parser", "include_agent": true}), None)
                .unwrap();
            assert!(found.contains("page 6"), "{found}");
            assert!(!old_words(&found), "{found}");
            for late in [7, 9] {
                assert!(!found.contains(&day(late)), "{found}");
            }
            for reference in ["7", "11"] {
                let read = crate::search::lab::history_read(
                    conn,
                    twins::PROJECT,
                    &history.scope,
                    &json!({"ref": reference}),
                );
                let read = read.map_or_else(|error| error, |read| read.text);
                assert!(!old_words(&read), "{read}");
            }
        }
        let name = storage_of(conn, NOW.0, NOW.1).unwrap().unwrap();
        // Only message 6 is newer than the cutoff.
        let live = messages::count_live_matches(
            conn,
            name.id(),
            "zirconium",
            5,
            None,
            None,
            &messages::Reach::Mapped,
        );
        assert_eq!(live, 1);
        let dated = crate::summary::dates::search_times(conn, &name, &[(6, ""), (7, ""), (11, "")]);
        assert_eq!(dated.into_keys().map(|(n, _)| n).collect::<Vec<_>>(), [6]);
        let near = crate::summary::dates::Near {
            low: 1,
            high: 20,
            newest: true,
        };
        assert_eq!(
            crate::summary::dates::search_time_near(conn, &name, near).unwrap().0,
            6
        );
    });
    let asked = ["m5", "m9", "m12"].map(String::from);
    let app = crate::app_read::storage_name_tests::app_answers(&db, &asked);
    assert_eq!(app[0]["hits"].as_array().unwrap().len(), 6);
    assert!(!old_words(&app[0].to_string()), "{}", app[0]);
    let state = |index: usize| {
        let mut state = app[1]["messages"][index].clone();
        state["message_id"] = Value::Null;
        state
    };
    assert_ne!(state(0), state(1));
    assert_eq!(state(1), state(2));
    // Even an id the new harness kept doesn't make an old row current.
    db.with_connection(|conn| {
        conn.execute("UPDATE compartments SET end_message_id='m9' WHERE id=3", [])
            .unwrap()
    });
    let times = &crate::app_read::storage_name_tests::app_answers(&db, &asked)[2];
    assert!(times[1][1].is_u64() && times[2][1].is_null(), "{times}");
    // The vectors of the summary after the border wait; those of the closed
    // ones do not.
    let (count, texts, _) = crate::search_joined_tests::chunks::embedded(&db, NOW, 3).await;
    assert_eq!(count, 2, "{texts:?}");
    assert!(!old_words(&format!("{texts:?}")), "{texts:?}");
    chat.index();
    chat.finds_all("after the clean-up");
    let (count, texts, _) = crate::search_joined_tests::chunks::embedded(&db, NOW, 3).await;
    // Each round has a model of its own here, so all three are embedded.
    assert_eq!(count, 3);
    assert!(format!("{texts:?}").contains("page 8"), "{texts:?}");
}

/// The next switch can come before the clean-up of the last one, also with a
/// border past the first one's. The mark stays where the old rows begin.
#[test]
fn a_second_switch_before_the_clean_up_keeps_the_lower_mark() {
    // With kept ids an old row can name, before the new border, a message that
    // is after it now.
    for (border, prefix) in [(LAST_CLOSED, "b"), (8, "b"), (8, "")] {
        let mut chat = Chat::new();
        chat.switch(SECOND, LAST_CLOSED, prefix, Some(7));
        let conn = chat.conn();
        let rows = dump(&conn, u64::MAX >> 1);
        chat.switch(
            THIRD,
            border,
            if prefix.is_empty() { "" } else { "c" },
            None,
        );
        assert_eq!(dump(&conn, u64::MAX >> 1), rows);
        assert_eq!(progress(&conn, THIRD), Some((6, 7)), "border {border}");
        assert_eq!(chat.found(), [1, 2, 3, 4, 5, 6]);
        chat.index();
        chat.finds_all("after both");
        let stored = storage_of(&conn, THIRD.0, THIRD.1).unwrap().unwrap();
        assert_eq!((stored.harness(), stored.session()), FIRST);
    }
}

/// Every way to delete a chat: by the apps, with its project, and by the
/// retire of its agent.
fn delete(conn: &mut Connection, name: Name, how: &str) {
    use crate::retire::{delete, rows};
    match how {
        "erase" => delete::erase_chat(conn, name.1, name.0.into(), None).unwrap(),
        "project" => delete::erase_project_chat(conn, name.1, name.0.into()).unwrap(),
        _ => {
            rows::begin_delete(conn, name.1, "agent", 1).unwrap();
            let target = delete::Target {
                session: name.1,
                agent: "agent",
            };
            delete::delete_session(conn, target).unwrap();
            rows::finish_delete(conn, name.1, 2).unwrap();
        }
    }
}

#[test]
fn deleting_the_name_a_switch_left_takes_nothing_and_the_living_name_everything() {
    for cleaned in [false, true] {
        for how in ["erase", "project", "retire"] {
            let what = format!("{how}, cleaned {cleaned}");
            let mut chat = Chat::new();
            chat.switch(SECOND, LAST_CLOSED, "b", None);
            let mut conn = chat.conn();
            if cleaned {
                chat.index();
            }
            let before = message_state(&conn);
            // The rows an older indexer might still write under the left name
            // and the clean-up that looks for rows without an owner.
            messages::index(&mut conn, FIRST.0, FIRST.1, &chat.entries).unwrap();
            assert_eq!(message_state(&conn), before, "{what}: a late write");
            delete(&mut conn, FIRST, how);
            assert_eq!(message_state(&conn), before, "{what}: the left name");
            conn.execute_batch(
                "UPDATE message_fts_rowid_map_backfill_state SET completed=1;
                 DELETE FROM schema_migrations_meta WHERE key LIKE 'message_fts_rowid_cleanup%';",
            )
            .unwrap();
            for _ in 0..3 {
                messages::row_map::cleanup::run(
                    &chat.fixture.dir.path().join("context.db"),
                    &IndexGeneration::default(),
                )
                .unwrap();
            }
            assert_eq!(message_state(&conn), before, "{what}: the row map");
            chat.index();
            chat.finds_all(&what);
            let other = |conn: &Connection| twins::rows_of(conn, "other");
            let others = other(&conn);
            delete(&mut conn, SECOND, how);
            for name in [FIRST, SECOND] {
                assert_eq!(twins::rows_of(&conn, name.1), 0, "{what}: {name:?}");
                assert_eq!(progress(&conn, name), None, "{what}: {name:?}");
            }
            assert_eq!(other(&conn), others, "{what}");
            assert_eq!(
                message_state(&conn)
                    .iter()
                    .filter(|row| row.starts_with("name|"))
                    .count(),
                0,
                "{what}"
            );
        }
    }
    // Without the indexer's clean-up in between, too.
    for how in ["erase", "project", "retire"] {
        let mut chat = Chat::new();
        chat.switch(SECOND, LAST_CLOSED, "b", None);
        let mut conn = chat.conn();
        delete(&mut conn, SECOND, how);
        assert_eq!(
            message_state(&conn).len(),
            1,
            "{how}: {:?}",
            message_state(&conn)
        );
    }
}

/// The move stops after each of its commits, and before each of the writes
/// that commit it. Up to the last commit nothing has changed for the source;
/// the same request then ends as an uninterrupted one.
#[test]
fn a_move_that_stops_anywhere_has_changed_no_message_row_and_ends_the_same() {
    let straight = Chat::new();
    let (list, _) = straight.list(SECOND, LAST_CLOSED, "b", Some(7));
    let list = parse(&list);
    let expected = serde_json::to_vec(&straight.fixture.run(&list, RUNNER).unwrap()).unwrap();
    // The rows of the messages stay each chat's own; what a move changes is
    // the name and the progress.
    let straight = message_state(&straight.conn());
    let is_row = |line: &&String| !line.starts_with("name|") && !line.starts_with("progress|");
    let finished_from = |before: &[String]| -> Vec<String> {
        before
            .iter()
            .filter(is_row)
            .chain(straight.iter().filter(|line| !is_row(line)))
            .cloned()
            .collect()
    };
    let stopped = |chat: &Chat, error: String, before: &[String], what: &str| {
        let conn = chat.conn();
        let finished = finished_from(before);
        let committed = conn
            .query_row(
                "SELECT count(*) FROM schema_migrations_meta WHERE key=?1 AND json_extract(value,'$.state')='moved'",
                [fence_key(FIRST.0, FIRST.1)],
                |row| row.get::<_, i64>(0),
            )
            .unwrap()
            == 1;
        if committed {
            assert_eq!(message_state(&conn), finished, "{what}: {error}");
        } else {
            assert_eq!(message_state(&conn), before, "{what}: {error}");
            chat.finds_all(what);
        }
        for _ in 0..2 {
            let again = chat.fixture.run(&list, RUNNER).unwrap();
            assert_eq!(serde_json::to_vec(&again).unwrap(), expected, "{what}");
            assert_eq!(message_state(&conn), finished, "{what}");
        }
        committed
    };
    // How many writes share a commit depends on the time they take, so the
    // last commit is stopped by name.
    let mut stops: Vec<_> = (0..100).map(Some).chain([None]).rev().collect();
    let mut before_the_end = 0;
    while let Some(number) = stops.pop() {
        let chat = Chat::new();
        let before = message_state(&chat.conn());
        match number {
            Some(_) => CRASH_AFTER.with_borrow_mut(|n| *n = number),
            None => crash_after_phase("fence"),
        }
        let first = chat.fixture.run(&list, RUNNER);
        CRASH_AFTER.with_borrow_mut(|n| *n = None);
        let Err(error) = first else {
            assert!(number.is_some());
            stops.truncate(1);
            continue;
        };
        assert!(error.contains("simulated process exit"), "{error}");
        let committed = stopped(&chat, error, &before, &format!("commit {number:?}"));
        assert!(committed || number.is_some());
        before_the_end += usize::from(!committed);
    }
    assert!(before_the_end > 5, "{before_the_end}");
    for write in [
        "DELETE ON message_history_index",
        "UPDATE ON message_history_index",
        "INSERT ON chat_storage_names",
        "INSERT ON schema_migrations_meta WHEN json_valid(NEW.value) AND json_extract(NEW.value,'$.state')='moved'",
    ] {
        let chat = Chat::new();
        let before = message_state(&chat.conn());
        let conn = open_connection(&chat.fixture.dir.path().join("context.db"), Default::default())
            .unwrap();
        let (event, condition) = write.split_once(" WHEN ").unwrap_or((write, "1"));
        conn.execute_batch(&format!(
            "CREATE TRIGGER stop BEFORE {event} WHEN {condition} BEGIN SELECT RAISE(FAIL,'stopped'); END;"
        ))
        .unwrap();
        let first = chat.fixture.run(&list, RUNNER);
        conn.execute_batch("DROP TRIGGER stop").unwrap();
        if write.starts_with("DELETE") {
            first.expect("the commit deletes no progress");
            continue;
        }
        let error = first.unwrap_err();
        assert!(error.contains("stopped"), "{write}: {error}");
        assert!(!stopped(&chat, error, &before, write));
    }
}

/// A move that was refused, or stopped before it started, leaves the chat to
/// its old harness: the indexer goes on there and nothing is missing.
#[test]
fn the_source_of_an_abandoned_move_goes_on_and_finds_everything() {
    let mut chat = Chat::new();
    let (mut list, _) = chat.list(SECOND, LAST_CLOSED, "b", None);
    crash_after_phase("stage/batch");
    let stopped = chat.fixture.run(&parse(&list), RUNNER).unwrap_err();
    assert!(!stopped.starts_with(MOVE_INCOMPLETE), "{stopped}");
    list["context_window"] = json!(1_001);
    let refused = chat.fixture.run(&parse(&list), RUNNER).unwrap_err();
    assert!(refused.starts_with("first_request_too_large:"), "{refused}");
    chat.finds_all("before the indexer ran");
    chat.grow("m", 3);
    chat.finds_all("after it");
    assert_eq!(progress(&chat.conn(), FIRST), Some((15, 0)));
}

/// A chat whose summaries reach its newest message, as they do after the
/// summary a switch asks for. Its runner applied a cut through `border`.
fn summarized_to_the_end(border: u64) -> Chat {
    let mut chat = Chat::new();
    let conn = chat.conn();
    conn.execute_batch("DELETE FROM compartment_chunk_embeddings; DELETE FROM compartments;")
        .unwrap();
    twins::summaries(
        &conn,
        FIRST,
        &[
            (1, "m1", 3, "m3"),
            (4, "m4", 6, "m6"),
            (7, "m7", 8, "m8"),
            (9, "m9", 12, "m12"),
        ],
    );
    let mut state = chat.fixture.store.load(&chat.key()).unwrap();
    state.cut = Some(border);
    chat.fixture.store.save(&chat.key(), &state).unwrap();
    chat.view = source_view(border, 7);
    chat
}

fn cuts(view: &View) -> Vec<&str> {
    view.edits
        .iter()
        .filter_map(|edit| match &edit.op {
            EditOp::Cut { through } => Some(through.as_str()),
            _ => None,
        })
        .collect()
}

/// One message is left after the closed ones, an assistant's, and the newest
/// summary covers it. The first view cuts at the border: the message stays in
/// full behind the summary, and the chat goes on in the new harness.
#[test]
fn a_single_message_after_the_border_stays_when_a_summary_covers_it() {
    let mut chat = summarized_to_the_end(11);
    let moved = chat.switch(SECOND, 11, "b", None);
    assert_eq!(cuts(&moved.view), ["m11"]);
    let covered: i64 = chat
        .conn()
        .query_row(
            "SELECT MAX(end_message) FROM compartments WHERE session_id=?1 AND harness=?2",
            [SECOND.1, SECOND.0],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(covered, 12);
    chat.index();
    chat.grow("m", 2);
    chat.finds_all("after two more messages");
}

/// The message the next request ends on isn't always the newest row: a system
/// note, or a row that shows nothing, can stand after it. A runner refuses a
/// view that cuts it, so the cut stays before it.
#[test]
fn a_first_cut_leaves_the_last_message_that_is_not_a_note() {
    use cortexkit_role_compaction::read::Role;
    for (last, role, omitted) in [
        ("a system note", Role::System, false),
        ("nothing shown", Role::Assistant, true),
    ] {
        let chat = summarized_to_the_end(8);
        let (mut list, _) = chat.list(SECOND, 8, "b", None);
        let mut newest: Entry =
            serde_json::from_value(list["messages"][3]["entry"].clone()).unwrap();
        newest.parts[0].omitted = omitted;
        list["messages"][3]["entry"] = json!(Entry::new(
            newest.ordinal,
            &newest.mid,
            role,
            newest.written_at,
            newest.parts.clone(),
        ));
        let list = parse(&list);
        let checked = chat.fixture.check(&list, RUNNER);
        assert!(checked.details.is_empty(), "{last}: {:?}", checked.details);
        let moved = chat.fixture.run(&list, RUNNER).unwrap();
        assert_eq!(cuts(&moved.view), ["b10"], "{last}");
    }
}

/// The indexer was behind the list, or ahead of it.
#[test]
fn the_progress_of_an_index_that_is_behind_or_ahead() {
    // Behind the border: it goes on from where it was.
    let mut chat = Chat::new();
    let conn = chat.conn();
    conn.execute_batch(
        "DELETE FROM message_history_fts WHERE rowid IN (SELECT fts_rowid FROM message_fts_rowid_map WHERE session_id<>'other' AND message_ordinal>4);
         DELETE FROM message_fts_rowid_map WHERE session_id<>'other' AND message_ordinal>4;
         DELETE FROM message_history_source WHERE session_id<>'other' AND message_ordinal>4;
         UPDATE message_history_index SET last_indexed_ordinal=4 WHERE session_id<>'other';",
    )
    .unwrap();
    chat.switch(SECOND, LAST_CLOSED, "b", None);
    assert_eq!(progress(&conn, SECOND), Some((4, 7)));
    chat.index();
    chat.finds_all("an index behind the border");

    // Without any progress it starts from the first message, and the old rows
    // after the border still are not shown meanwhile.
    let mut chat = Chat::new();
    let conn = chat.conn();
    conn.execute(
        "DELETE FROM message_history_index WHERE session_id<>'other'",
        [],
    )
    .unwrap();
    chat.switch(SECOND, LAST_CLOSED, "b", None);
    assert_eq!(progress(&conn, SECOND), Some((0, 7)));
    assert_eq!(chat.found(), [1, 2, 3, 4, 5, 6]);
    chat.index();
    chat.finds_all("an index without progress");

    // Ahead: the list is older than the index.
    let mut chat = Chat::new();
    let (list, _) = chat.list(SECOND, LAST_CLOSED, "b", None);
    chat.grow("m", 1);
    let before = message_state(&chat.conn());
    let list = parse(&list);
    let checked = chat.fixture.check(&list, RUNNER);
    assert!(
        checked.counts.contains_key("ordinal_unmapped"),
        "{:?}",
        checked.details
    );
    let refused = chat.fixture.run(&list, RUNNER).unwrap_err();
    assert!(refused.starts_with("ordinal_unmapped:"), "{refused}");
    assert_eq!(message_state(&chat.conn()), before);

    // Ahead only once the move had started: the answer says so, and the late
    // row goes with the other rows after the border.
    let mut chat = Chat::new();
    let (value, entries) = chat.list(SECOND, LAST_CLOSED, "b", None);
    let path = chat.fixture.dir.path().join("context.db");
    let mut late = chat.entries.clone();
    late.push(page(13, "m13", 13));
    at_next_commit("runner/state_save", move || {
        let mut conn = Connection::open(path).unwrap();
        messages::as_pre_fence_indexer(|| {
            messages::index(&mut conn, FIRST.0, FIRST.1, &late).unwrap()
        });
    });
    let moved = chat.fixture.run(&parse(&value), RUNNER).unwrap();
    assert!(moved.source_advanced);
    chat.name = SECOND;
    chat.entries = entries;
    assert_eq!(chat.found(), [1, 2, 3, 4, 5, 6]);
    chat.index();
    chat.finds_all("a late row");
}

/// Stores of the old plugin have text with an entry in the row map and no row
/// in `message_history_source`. Such a message counts as one the list has to
/// know, even when the indexing progress doesn't reach it.
#[test]
fn a_mapped_message_without_a_source_row_must_be_in_the_list() {
    let mut chat = Chat::new();
    let (list, _) = chat.list(SECOND, LAST_CLOSED, "b", None);
    let conn = chat.conn();
    conn.execute(
        "INSERT INTO message_history_fts(session_id,message_ordinal,message_id,role,content) VALUES (?1,13,'m13','user','old text')",
        [FIRST.1],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO message_fts_rowid_map(session_id,message_ordinal,fts_rowid) VALUES (?1,13,?2)",
        params![FIRST.1, conn.last_insert_rowid()],
    )
    .unwrap();
    assert_eq!(progress(&conn, FIRST), Some((12, 0)));
    refused(&mut chat, &list, "ordinal_unmapped");
}

/// Stored rows at or above a chat's dirty mark (`dirty_floor_ordinal`) can be
/// out of date, so a move ignores them. When the old indexer adds a message
/// there during the move, only `last_indexed_ordinal` shows it, and the
/// answer still has to report it.
#[test]
fn a_late_message_behind_a_dirty_mark_is_reported() {
    for late in [false, true] {
        let mut chat = Chat::new();
        chat.conn()
            .execute(
                "UPDATE message_history_index SET dirty_floor_ordinal=9 WHERE session_id=?1",
                [FIRST.1],
            )
            .unwrap();
        let (list, entries) = chat.list(SECOND, LAST_CLOSED, "b", None);
        let path = chat.fixture.dir.path().join("context.db");
        let mut read = chat.entries.clone();
        if late {
            read.push(page(13, "m13", 13));
        }
        at_next_commit("runner/state_save", move || {
            let mut conn = Connection::open(path).unwrap();
            messages::as_pre_fence_indexer(|| {
                messages::index(&mut conn, FIRST.0, FIRST.1, &read).unwrap()
            });
            let last = 12 + i64::from(late);
            assert_eq!(progress(&conn, FIRST), Some((last, 9)));
        });
        let moved = chat.fixture.run(&parse(&list), RUNNER).unwrap();
        assert_eq!(moved.source_advanced, late);
        (chat.name, chat.entries) = (SECOND, entries);
        chat.index();
        chat.finds_all("after a late message");
    }
}

/// A move that keeps the session id changes only the harness. The rows stay
/// under the first harness's name, and the id can go on to a third.
#[test]
fn a_switch_that_keeps_the_session_id_leaves_the_rows_to_the_first_harness() {
    let mut chat = Chat::new();
    let conn = chat.conn();
    let rows = dump(&conn, u64::MAX >> 1);
    for harness in ["broca", "pi"] {
        chat.switch((harness, FIRST.1), LAST_CLOSED, "", None);
        assert_eq!(dump(&conn, u64::MAX >> 1), rows, "{harness}");
        let stored = storage_of(&conn, harness, FIRST.1).unwrap().unwrap();
        assert_eq!((stored.harness(), stored.session()), FIRST);
        assert_eq!(progress(&conn, (harness, FIRST.1)), Some((6, 7)));
        assert_eq!(storage_of(&conn, FIRST.0, FIRST.1).unwrap(), None);
        // An undo in the new harness, and other words in the same place,
        // before the indexer removed the old row there.
        chat.entries[8].mid = format!("{harness}-again");
    }
    chat.index();
    chat.finds_all("under one id");
    // Rows of a third harness under the same id can't be told apart.
    let mut chat = Chat::new();
    let (list, _) = chat.list(("broca", FIRST.1), LAST_CLOSED, "m", None);
    chat.conn()
        .execute(
            "UPDATE message_history_source SET harness='codex' WHERE session_id=?1 AND message_ordinal=9",
            [FIRST.1],
        )
        .unwrap();
    refused(&mut chat, &list, "target_exists");
}

/// Check and run refuse with `code`, and neither writes.
fn refused(chat: &mut Chat, list: &Value, code: &str) {
    let list = parse(list);
    let records = |chat: &Chat| -> i64 {
        chat.conn()
            .query_row("SELECT count(*) FROM schema_migrations_meta", [], |row| {
                row.get(0)
            })
            .unwrap()
    };
    let before = (message_state(&chat.conn()), records(chat));
    let checked = chat.fixture.check(&list, RUNNER);
    assert_eq!(checked.counts.get(code), Some(&1), "{:?}", checked.details);
    let error = chat.fixture.run(&list, RUNNER).unwrap_err();
    assert!(error.starts_with(&format!("{code}:")), "{code}: {error}");
    assert_eq!(
        (message_state(&chat.conn()), records(chat)),
        before,
        "{code}"
    );
    assert!(!chat.fixture.store.has_rows(&list.session).unwrap());
}

#[test]
fn a_switch_is_refused_while_a_name_is_closed_or_taken() {
    let list = |chat: &Chat| chat.list(SECOND, LAST_CLOSED, "b", None).0;
    for name in [FIRST, SECOND] {
        let mut chat = Chat::new();
        let list = list(&chat);
        crate::retire::rows::begin_delete(&chat.conn(), name.1, "agent", 1).unwrap();
        refused(&mut chat, &list, "session_retired");
    }
    for taken in [
        "INSERT INTO message_history_source(session_id,message_id,message_ordinal,source_version,normalized_content_hash,role,harness,updated_at)
             VALUES ('middle','x',1,'','','user','codex',1)",
        "INSERT INTO message_fts_rowid_map(session_id,message_ordinal,fts_rowid) VALUES ('middle',1,900)",
        "INSERT INTO tags(session_id,harness,tag_number,type) VALUES ('middle','codex',1,'message')",
        "INSERT INTO message_history_index(session_id,harness,last_indexed_ordinal,updated_at) VALUES ('middle','codex',1,1)",
        // The destination is a chat with a storage name of its own.
        "INSERT INTO chat_storage_names VALUES ('middle','broca','elsewhere','pi')",
        // Another chat is stored under the destination's id.
        "INSERT INTO chat_storage_names VALUES ('someone','pi','middle','codex')",
    ] {
        let mut chat = Chat::new();
        let list = list(&chat);
        chat.conn().execute_batch(taken).unwrap();
        refused(&mut chat, &list, "target_exists");
    }
}

/// An install or a mover that stopped halfway can still write full-text rows
/// under the destination's id. Nothing shows there yet except the plan.
#[test]
fn a_destination_an_unfinished_plan_writes_to_is_taken() {
    use crate::agent_data::install;
    use crate::retire::rows::name_plan;
    let install_for = |conn: &mut Connection, harness: &str| {
        let at = SessionRef::new(RUNNER, harness, SECOND.1);
        assert!(install::claim(conn, "cut", &[at]).unwrap().is_none());
    };
    let renumbering_of = |conn: &mut Connection, harness: &str| {
        let key = crate::move_renumber::record_key(harness, SECOND.1);
        conn.execute(
            "INSERT INTO schema_migrations_meta(key,value) VALUES (?1,?2)",
            [
                &key,
                &json!({"state":"applying","next":0,"batches":1}).to_string(),
            ],
        )
        .unwrap();
        name_plan(conn, &[SECOND.1.to_owned()], &key).unwrap();
    };
    for plan in [install_for as fn(&mut Connection, &str), renumbering_of] {
        let mut chat = Chat::new();
        let (list, _) = chat.list(SECOND, LAST_CLOSED, "b", None);
        plan(&mut chat.conn(), SECOND.0);
        refused(&mut chat, &list, "target_exists");
        // A plan for another harness's chat with the same id doesn't hold this
        // destination.
        let chat = Chat::new();
        plan(&mut chat.conn(), "codex");
        let checked = chat.fixture.check(&parse(&list), RUNNER);
        assert!(checked.details.is_empty(), "{:?}", checked.details);
    }
}

/// A list of every message would rename rows that aren't stored under the
/// chat's name, or another chat's.
#[test]
fn a_list_without_closed_history_cannot_move_a_chat_that_kept_a_storage_name() {
    let unsealed = |chat: &Chat, to: Name| {
        let (mut list, _) = chat.list(to, LAST_CLOSED, "m", None);
        for name in ["list_version", "sealed_through", "source_newest", "view"] {
            list.as_object_mut().unwrap().remove(name);
        }
        list["messages"] = chat
            .entries
            .iter()
            .map(
                |entry| json!({"mid":entry.mid,"entry":entry.ordinal,"source_entry":entry.ordinal}),
            )
            .collect();
        let newest = chat.entries.last().unwrap();
        list["newest"] = json!(Cursor::new(newest.ordinal, &newest.mid, "digest"));
        list
    };
    let mut chat = Chat::new();
    let first = unsealed(&chat, SECOND);
    let checked = chat.fixture.check(&parse(&first), RUNNER);
    assert!(
        !checked.counts.contains_key("sealed_history_not_carried"),
        "{:?}",
        checked.details
    );
    chat.switch(SECOND, LAST_CLOSED, "b", None);
    chat.index();
    let list = unsealed(&chat, THIRD);
    refused(&mut chat, &list, "sealed_history_not_carried");
    // The left name has nothing to move, by any list.
    chat.name = FIRST;
    let list = unsealed(&chat, THIRD);
    refused(&mut chat, &list, "session_already_moved");
    // Not even when the record of the move is gone.
    chat.conn()
        .execute(
            "DELETE FROM schema_migrations_meta WHERE key IN (?1,?2)",
            [
                fence_key(FIRST.0, FIRST.1),
                runner_progress_key(FIRST.0, FIRST.1),
            ],
        )
        .unwrap();
    refused(&mut chat, &list, "session_already_moved");
    let (list, _) = chat.list(THIRD, LAST_CLOSED, "c", None);
    refused(&mut chat, &list, "session_already_moved");
}

/// What a move costs doesn't depend on how much of the chat is closed: every
/// statement on the four tables reads rows after the border or one row by
/// its key, and a chat twenty times as long takes the same steps in SQLite.
/// Only the check of a chat that never switched looks at every row once.
#[test]
fn no_closed_row_is_read_by_a_check_or_a_move() {
    use rusqlite::trace::{TraceEvent, TraceEventCodes};
    use std::sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    };
    const TAIL: u64 = 60;
    let mut steps = Vec::new();
    for (total, switched) in [(400, false), (8_000, false), (400, true), (8_000, true)] {
        let border = total - TAIL;
        let fixture = ClosedFixture::new(total, border, border, border);
        fixture
            .context()
            .execute(
                "INSERT INTO message_history_index(session_id,harness,last_indexed_ordinal,updated_at) VALUES (?1,?2,?3,1)",
                params![SOURCE, FROM, total as i64],
            )
            .unwrap();
        if switched {
            // As an earlier switch left it: the rows are under the first name.
            let conn = fixture.context();
            let first = StorageName::own("pi", "first");
            for table in TABLES {
                conn.execute(
                    &format!("UPDATE {table} SET session_id=?1 WHERE session_id=?2"),
                    [first.session(), SOURCE],
                )
                .unwrap();
            }
            for table in ["message_history_source", "tags"] {
                conn.execute(&format!("UPDATE {table} SET harness=?1"), [first.harness()])
                    .unwrap();
            }
            crate::storage_name::set(&conn, (FROM, SOURCE), &first).unwrap();
        }
        let list = parse(&list_json(total, border, border));
        let counted = Arc::new(AtomicU64::new(0));
        let statements = Arc::new(Mutex::new(std::collections::BTreeSet::new()));
        let watched = || {
            let db = fixture.db();
            db.with_connection(|conn| {
                let counter = Arc::clone(&counted);
                conn.progress_handler(
                    10,
                    Some(move || {
                        counter.fetch_add(1, Ordering::Relaxed);
                        false
                    }),
                )
                .unwrap();
                let seen = Arc::clone(&statements);
                conn.trace_v2(
                    TraceEventCodes::SQLITE_TRACE_STMT,
                    Some(move |event: TraceEvent<'_>| {
                        if let TraceEvent::Stmt(statement, sql) = event {
                            if !sql.trim_start().starts_with("--") {
                                seen.lock().unwrap().insert(statement.sql().into_owned());
                            }
                        }
                    }),
                )
                .unwrap();
            });
            db
        };
        let checked =
            inspect_move_list(&watched(), &fixture.store, &list, RUNNER, &config()).unwrap();
        assert!(checked.details.is_empty(), "{:?}", checked.details);
        let check = counted.swap(0, Ordering::Relaxed);
        move_list_from_runner(watched(), &fixture.store, &config(), &list, RUNNER).unwrap();
        let run = counted.swap(0, Ordering::Relaxed);
        eprintln!("CLOSED_STEPS total={total} switched={switched} check={check} run={run}");
        steps.push([check, run]);

        let conn = fixture.context();
        let mut read = 0;
        for sql in statements.lock().unwrap().iter() {
            let named = |text: &str| {
                TABLES.iter().any(|table| {
                    text.split(|c: char| !(c.is_alphanumeric() || c == '_'))
                        .any(|word| word == *table)
                })
            };
            if !named(sql) {
                continue;
            }
            read += 1;
            assert!(
                sql.trim_start().starts_with("SELECT")
                    || !named(sql.split("SELECT").next().unwrap()),
                "a write: {sql}"
            );
            let plan: Vec<String> = conn
                .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
                .unwrap()
                .raw_query()
                .mapped(|row| row.get(3))
                .collect::<Result<_, _>>()
                .unwrap();
            eprintln!(
                "CLOSED_PLAN {}\n    {plan:?}",
                sql.split_whitespace().collect::<Vec<_>>().join(" ")
            );
            for step in &plan {
                assert!(
                    !step.contains("TEMP B-TREE") || !step.contains("ORDER BY"),
                    "{sql}: {step}"
                );
                if !named(step)
                    && !["m ", "s ", "f "]
                        .iter()
                        .any(|t| step.contains(&format!(" {t}")))
                {
                    continue;
                }
                let bounded = [
                    "message_ordinal>?",
                    "message_ordinal=?",
                    "message_id=?",
                    "VIRTUAL TABLE INDEX 0:=",
                ]
                .iter()
                .any(|bound| step.contains(bound));
                // One row each: the highest tag, and whether the
                // destination's id has any row at all.
                let whole_check = !switched
                    && sql.contains(
                        "OR EXISTS(SELECT 1 FROM tags WHERE session_id = ?1 AND harness <> ?2)",
                    );
                let first_or_last = sql.contains("SC LIMIT 1") && sql.contains("harness <> ?2");
                let one_row = whole_check
                    || first_or_last
                    || sql.contains("ORDER BY tag_number DESC LIMIT 1")
                    || (sql.contains("SELECT EXISTS(SELECT 1 FROM")
                        && sql.contains("WHERE session_id=?1)"));
                assert!(bounded || one_row, "{sql}: {step}");
            }
        }
        assert!(read >= 8, "{read} statements");
    }
    // The check of a chat that never switched looks once at each message and
    // tag for one of another harness; nothing else grows with the chat.
    for (pair, once) in steps.chunks(2).zip([2 * 7_600, 0]) {
        let [short, long] = [pair[0], pair[1]];
        // How many writes share a commit depends on the time they take, so two
        // runs differ a little. One read of the closed rows would add 7%.
        assert!(long[1] <= short[1] + short[1] / 25, "{steps:?}");
        assert!(long[0] <= short[0] + short[0] / 25 + once, "{steps:?}");
    }
}

/// After the clean-up, the next full rebuild shows the head of the first
/// view, dates included.
#[test]
fn a_rebuild_after_the_clean_up_dates_the_summaries_as_the_first_view_did() {
    let mut chat = Chat::new();
    let (value, _) = chat.list(SECOND, LAST_CLOSED, "b", Some(9));
    let moved = chat.switch(SECOND, LAST_CLOSED, "b", Some(9));
    let head = |view: &View| -> Vec<EditOp> {
        view.edits
            .iter()
            .filter(|edit| matches!(edit.op, EditOp::Insert { .. }))
            .map(|edit| edit.op.clone())
            .collect()
    };
    let shown = head(&moved.view);
    let text = serde_json::to_string(&shown).unwrap();
    let late = format!("## 7-8 · {}→{} ·", day(7), &day(8)[8..]);
    assert!(text.contains(&late), "{late}: {text}");
    chat.index();
    let cut = moved.view.edits.iter().find_map(|edit| match &edit.op {
        EditOp::Cut { through } => chat.entries.iter().find(|entry| entry.mid == *through),
        _ => None,
    });
    let cut = cut.map(|entry| (entry.ordinal, entry.mid.clone()));
    let again = crate::move_in::runner::render_rekeyed_for_test(
        std::sync::Arc::new(chat.fixture.db()),
        &parse(&value),
        &json!({ "cut": cut }),
    )
    .unwrap();
    assert_eq!(head(&again.view), shown);
    let own = StorageName::own(SECOND.0, SECOND.1);
    assert_eq!(
        crate::summary::dates::search_times(&chat.conn(), &own, &[(1, "m1")]).len(),
        0,
        "the dates come from the storage name"
    );
}

/// The runners compute the number new tags start above from the list. A list
/// that ends below a tag the chat has used is refused before anything is
/// written, and the answer is exactly the list's number.
#[test]
fn the_reply_names_the_lists_tag_number_or_the_list_is_refused() {
    let mut chat = Chat::new();
    let (mut list, _) = chat.list(SECOND, LAST_CLOSED, "b", None);
    list["tag_floor"] = json!(499);
    refused(&mut chat, &list, "list_unreadable");
    list.as_object_mut().unwrap().remove("tag_floor");
    refused(&mut chat, &list, "list_unreadable");
    let error = chat.fixture.run(&parse(&list), RUNNER).unwrap_err();
    assert!(
        error.contains("tag_floor 12 is below number 500 that this chat has already used"),
        "{error}"
    );
    for floor in [500, 700] {
        let chat = Chat::new();
        list["tag_floor"] = json!(floor);
        let list = parse(&list);
        for _ in 0..2 {
            let moved = chat.fixture.run(&list, RUNNER).unwrap();
            assert_eq!(moved.tag_checkpoint, floor);
        }
    }
    // After a switch the tags are found under the storage name.
    chat.switch(SECOND, LAST_CLOSED, "b", None);
    chat.index();
    let (mut list, _) = chat.list(THIRD, LAST_CLOSED, "c", None);
    list["tag_floor"] = json!(499);
    refused(&mut chat, &list, "list_unreadable");
}

/// Let the session's own index hold these messages.
fn hold(chat: &Chat, rows: &[(u64, &str)]) {
    let conn = Connection::open(chat.fixture.dir.path().join("sessions.db")).unwrap();
    for (number, mid) in rows {
        conn.execute(
            "INSERT INTO app_read_messages VALUES (?1,?2,?3,?4,?5,1,X'00')",
            params![RUNNER, chat.name.0, chat.name.1, mid, *number as i64],
        )
        .unwrap();
    }
}

fn dropped(mid: &str) -> cortexkit_role_compaction::view::Edit {
    let op = EditOp::Drop {
        mid: mid.into(),
        part: Some("p".into()),
    };
    cortexkit_role_compaction::view::Edit::new(7, op)
}

/// An id the list gives to another message, or that the chat doesn't have,
/// would send the reductions of one message to another, or lose them.
#[test]
fn a_list_with_wrong_source_ids_is_refused() {
    let held = [(9, "m9"), (10, "m10"), (11, "m11"), (12, "m12")];
    // With and without the session's own index; the message index alone knows
    // the messages too. After a second switch it knows them by storage name.
    for (held, switched) in [(&held[..], false), (&[], false), (&[], true)] {
        for (wrong, code) in [
            ([(10, "m11"), (11, "m10")], "list_unreadable"),
            ([(10, "unknown"), (0, "")], "list_unreadable"),
            // Between the border and the cut.
            ([(7, "m8"), (8, "m7")], "list_unreadable"),
        ] {
            let mut chat = Chat::new();
            let mut to = SECOND;
            if switched {
                chat.switch(SECOND, LAST_CLOSED, "", None);
                chat.index();
                to = THIRD;
            }
            hold(&chat, held);
            let (mut list, _) = chat.list(to, LAST_CLOSED, "x", None);
            for (number, mid) in wrong {
                if number > 0 {
                    list["messages"][number - 7]["source"][0]["mid"] = json!(mid);
                }
            }
            // The view's cut must still be the listed message 8, so that only
            // the ids are wrong.
            if wrong[1].0 == 8 {
                let version = chat.view.version;
                let edits = chat.view.edits.iter().cloned().map(|mut edit| {
                    if let EditOp::Cut { through } = &mut edit.op {
                        *through = "m7".into();
                    }
                    edit
                });
                list["view"] = json!(View::seal(version, edits.collect()));
            }
            refused(&mut chat, &list, code);
        }
    }
}

/// The list gives an id a number nothing is known of, and here the id has
/// another one.
#[test]
fn a_list_that_moves_an_id_to_another_number_is_refused() {
    let mut chat = Chat::new();
    let (list, _) = chat.list(SECOND, LAST_CLOSED, "b", None);
    chat.conn()
        .execute_batch(
            "DELETE FROM message_fts_rowid_map WHERE session_id<>'other' AND message_ordinal=12;
             DELETE FROM message_history_source WHERE message_id='m12';",
        )
        .unwrap();
    hold(&chat, &[(11, "m11"), (13, "m12")]);
    refused(&mut chat, &list, "list_unreadable");
}

/// After an undo the message index can still name the old messages. The
/// session's own index counts, and an edit of an undone message has nothing
/// left to edit.
#[test]
fn a_list_after_an_undo_is_compared_with_the_sessions_own_index() {
    let mut chat = Chat::new();
    chat.entries[11] = page(12, "said-again", 12);
    hold(&chat, &[(10, "m10"), (11, "m11"), (12, "said-again")]);
    let cut = source_view(8, 7).edits[0].clone();
    chat.view = View::seal(7, vec![cut, dropped("m12")]);
    let (list, entries) = chat.list(SECOND, LAST_CLOSED, "b", None);
    let list = parse(&list);
    let checked = chat.fixture.check(&list, RUNNER);
    assert!(checked.details.is_empty(), "{:?}", checked.details);
    chat.fixture.run(&list, RUNNER).unwrap();
    (chat.name, chat.entries) = (SECOND, entries);
    chat.index();
    chat.finds_all("after an undo");
}

/// An applied edit or a waiting drop of a message after the cut must find it
/// in the list. Of a message neither index has seen yet nothing is known, and
/// that is no error.
#[test]
fn an_edit_of_a_known_message_the_list_leaves_out_is_refused() {
    for waiting in [false, true] {
        for known in [false, true] {
            let mut chat = Chat::new();
            if waiting {
                let mut state = chat.fixture.store.load(&chat.key()).unwrap();
                state.queued.insert(("m13".into(), "p".into()));
                chat.fixture.store.save(&chat.key(), &state).unwrap();
            } else {
                let cut = source_view(8, 7).edits[0].clone();
                chat.view = View::seal(7, vec![cut, dropped("m13")]);
            }
            let (list, _) = chat.list(SECOND, LAST_CLOSED, "b", None);
            if known {
                hold(&chat, &[(12, "m12"), (13, "m13")]);
                refused(&mut chat, &list, "list_unreadable");
            } else {
                chat.fixture.run(&parse(&list), RUNNER).unwrap();
            }
        }
    }
}

/// Two harnesses can have a chat of the same id. Such a chat is not switched,
/// because its rows and the other's could not be told apart any more.
#[test]
fn a_chat_whose_id_another_harness_uses_is_not_switched() {
    for number in [1, 9, 12] {
        let mut chat = Chat::new();
        let (list, _) = chat.list(SECOND, LAST_CLOSED, "b", None);
        chat.conn()
            .execute(
                "UPDATE message_history_source SET harness='codex' WHERE session_id=?1 AND message_ordinal=?2",
                params![FIRST.1, number],
            )
            .unwrap();
        refused(&mut chat, &list, "target_exists");
    }
    // The other chat counts its messages from one too.
    let mut chat = Chat::new();
    let (list, _) = chat.list(SECOND, LAST_CLOSED, "b", None);
    chat.conn()
        .execute(
            "INSERT INTO message_history_source(session_id,harness,message_id,message_ordinal,source_version,normalized_content_hash,role,updated_at)
             VALUES (?1,'codex','other-1',1,'d','h','user',1)",
            [FIRST.1],
        )
        .unwrap();
    refused(&mut chat, &list, "target_exists");
    // A row in the middle of the closed history is seen by the check only.
    for change in [
        "UPDATE message_history_source SET harness='codex' WHERE session_id<>'other' AND message_ordinal=3",
        "UPDATE tags SET harness='codex' WHERE tag_number=3",
    ] {
        let chat = Chat::new();
        let (list, _) = chat.list(SECOND, LAST_CLOSED, "b", None);
        chat.conn().execute(change, []).unwrap();
        let checked = chat.fixture.check(&parse(&list), RUNNER);
        assert_eq!(checked.counts.get("target_exists"), Some(&1), "{change}");
        assert!(
            checked.details[0].contains("another harness owns rows for this session id"),
            "{:?}",
            checked.details
        );
    }
}

/// The old plugin marks a chat before a write, and nothing clears the mark
/// until the chat is opened again. A chat that never switched is searched and
/// dated in full all the same.
#[tokio::test]
async fn a_mark_that_stands_in_a_chat_that_never_switched_hides_nothing() {
    let mut chat = Chat::new();
    chat.name = NOW;
    let conn = chat.conn();
    for table in TABLES
        .iter()
        .chain(&["message_history_index", "compartments", "session_projects"])
    {
        conn.execute(
            &format!("UPDATE {table} SET session_id=?1 WHERE session_id=?2"),
            [NOW.1, FIRST.1],
        )
        .unwrap();
    }
    let db = chat.fixture.db();
    let read = || {
        let mids: Vec<String> = chat.entries.iter().map(|entry| entry.mid.clone()).collect();
        (
            db.with_connection(twins::answers),
            crate::app_read::storage_name_tests::app_answers(&db, &mids),
        )
    };
    let before = read();
    conn.execute(
        "UPDATE message_history_index SET dirty_floor_ordinal=4 WHERE session_id=?1",
        [NOW.1],
    )
    .unwrap();
    assert_eq!(read(), before);
    chat.finds_all("with a standing mark");
    let (count, texts, _) = crate::search_joined_tests::chunks::embedded(&db, NOW, 3).await;
    assert_eq!(count, 3, "{texts:?}");
}

/// An undo right before the switch: the indexer has set the mark and not yet
/// removed the undone messages. Their numbers and ids are no fault of the
/// list, and nothing is dated by them.
#[test]
fn a_switch_before_the_clean_up_of_an_undo_is_accepted() {
    let mut chat = Chat::new();
    chat.entries.truncate(10);
    chat.entries[9] = page(10, "said-again", 10);
    chat.conn()
        .execute(
            "UPDATE message_history_index SET dirty_floor_ordinal=10,last_indexed_ordinal=9 WHERE session_id=?1",
            [FIRST.1],
        )
        .unwrap();
    chat.switch(SECOND, LAST_CLOSED, "b", None);
    assert_eq!(chat.found(), [1, 2, 3, 4, 5, 6]);
    chat.index();
    chat.finds_all("after an undo");
}
