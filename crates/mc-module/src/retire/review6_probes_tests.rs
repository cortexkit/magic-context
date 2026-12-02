//! Tests adopted from an independent review's probes of the retire. Each
//! pins a behaviour no other test pinned: that a chat id with a holder the
//! list does not cover in both reads stays stored whole, that the decision
//! reads the move journal again, that an import is matched by its ref kind
//! as well as its ref, how the minute between the two reads is measured,
//! and what a crash after the decision and a parked delete leave behind.
//! One test pins a stated limit rather than a rule; its name says so.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use cortexkit_role_compaction::read::SessionRef;
use rusqlite::{params, Connection};

use super::fixture_tests::{dump, seed_row, seed_session, session_tables, store};
use super::support_tests::{
    complete, keep_state, nothing_listed, opened, unopened, Listed, TestHost,
};
use crate::agent_data::gate::Retired;
use crate::agent_data::journal::{Import, Imports};
use crate::context_migrations::retire_114::{settle, Fence};
use crate::retire::deciding::{mark, ToMark};
use crate::retire::listing::{Listing, RetiredChats};
use crate::retire::rows::{self, Role, Row};
use crate::retire::tables::{Scope, DELETED};
use crate::retire::{round, Done, Retire, REPEAT_AFTER};

const RETIRED: &str = "agent-retired";
const LIVE: &str = "agent-live";
const S: &str = "ses_shared";
const LEFT_STORED: &str = "left_stored:holder_not_listed";

/// The retire's recorded state of chat id `session` (with its reason when
/// it has one), or `untouched` when the retire never recorded it.
fn outcome(host: &TestHost, session: &str) -> String {
    host.conn
        .lock()
        .unwrap()
        .query_row(
            "SELECT state || COALESCE(':' || reason, '') FROM retire_chats WHERE session = ?1",
            [session],
            |row| row.get(0),
        )
        .unwrap_or_else(|_| "untouched".into())
}

fn count(conn: &Connection, sql: &str, session: &str) -> i64 {
    conn.query_row(sql, [session], |row| row.get(0)).unwrap()
}

fn rows_under(host: &TestHost, table: &str, session: &str, harness: &str) -> i64 {
    host.conn
        .lock()
        .unwrap()
        .query_row(
            &format!("SELECT count(*) FROM \"{table}\" WHERE session_id = ?1 AND harness = ?2"),
            params![session, harness],
            |row| row.get(0),
        )
        .unwrap()
}

/// The tables, other than the retire's own, whose rows differ between two
/// dumps of the store.
fn changed_tables(
    before: &std::collections::BTreeMap<String, Vec<String>>,
    after: &std::collections::BTreeMap<String, Vec<String>>,
) -> Vec<String> {
    before
        .keys()
        .chain(after.keys())
        .filter(|table| before.get(*table) != after.get(*table) && !table.starts_with("retire_"))
        .cloned()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

/// A store holding chat id `S` under harness `broca`, in both stores.
fn host_broca() -> (tempfile::TempDir, Arc<TestHost>) {
    let dir = tempfile::tempdir().unwrap();
    let conn = store(dir.path());
    assert!(seed_session(&conn, S, "broca", 1).is_empty());
    let host = Arc::new(TestHost::new(conn, dir.path()));
    keep_state(&host.store, &SessionRef::new("broca", "broca", S));
    (dir, host)
}

/// Two rounds a minute apart: the shortest path from a first read of the
/// list to a delete.
async fn two_reads(
    host: &Arc<TestHost>,
    listings: Vec<Listing>,
) -> Arc<Retire<Arc<Listed>, Arc<TestHost>>> {
    let retire = Retire::new(Listed::with(listings), Arc::clone(host));
    retire.check().await;
    tokio::time::advance(REPEAT_AFTER).await;
    retire.check().await;
    retire
}

fn listed_broca() -> Vec<Listing> {
    vec![complete(vec![opened(RETIRED, RETIRED, "broca", S)], true)]
}

fn pi_import(ref_kind: &str, reference: &str, harness: &str) -> Import {
    Import {
        ref_kind: ref_kind.into(),
        reference: reference.into(),
        runner: "thalamus".into(),
        harness: harness.into(),
        session: S.into(),
    }
}

// ------------------------------------------------ every holder covered

/// The same chat id fully held under two harnesses, and the list names only
/// one: the other harness's rows may be another agent's chat, so nothing of
/// the id may go, under either harness.
#[tokio::test(start_paused = true)]
async fn r6_two_harnesses_fully_seeded_list_names_one() {
    let (_dir, host) = host_broca();
    {
        let conn = host.conn.lock().unwrap();
        assert!(seed_session(&conn, S, "pi", 1).is_empty());
    }
    keep_state(&host.store, &SessionRef::new("thalamus", "pi", S));
    let before = dump(&host.conn.lock().unwrap());
    two_reads(&host, listed_broca()).await;
    let after = dump(&host.conn.lock().unwrap());
    assert_eq!(outcome(&host, S), LEFT_STORED);
    assert_eq!(changed_tables(&before, &after), Vec::<String>::new());
}

/// A harness is compared exactly: the list's `Broca` does not cover the
/// store's `broca`, so the chat stays stored rather than being matched
/// loosely.
#[tokio::test(start_paused = true)]
async fn r6_harness_spelled_differently() {
    let (_dir, host) = host_broca();
    let summaries = rows_under(&host, "compartments", S, "broca");
    assert!(summaries > 0);
    let listings = vec![complete(vec![opened(RETIRED, RETIRED, "Broca", S)], true)];
    two_reads(&host, listings).await;
    assert_eq!(outcome(&host, S), LEFT_STORED);
    assert_eq!(rows_under(&host, "compartments", S, "broca"), summaries);
}

/// The id is held here under `broca` and `pi`; the first read lists it
/// under `broca` and the second under `pi`. Neither read covers both
/// holders, so the chat stays stored whole.
#[tokio::test(start_paused = true)]
async fn r6_entry_harness_changes_between_reads() {
    let (_dir, host) = host_broca();
    {
        let conn = host.conn.lock().unwrap();
        assert!(seed_session(&conn, S, "pi", 1).is_empty());
    }
    let broca = rows_under(&host, "compartments", S, "broca");
    let pi = rows_under(&host, "compartments", S, "pi");
    let listings = vec![
        complete(vec![opened(RETIRED, RETIRED, "broca", S)], true),
        complete(vec![opened(RETIRED, RETIRED, "pi", S)], true),
    ];
    two_reads(&host, listings).await;
    assert_eq!(outcome(&host, S), LEFT_STORED);
    assert_eq!(rows_under(&host, "compartments", S, "broca"), broca);
    assert_eq!(rows_under(&host, "compartments", S, "pi"), pi);
}

/// Every holder is covered by the first read, and the second read no
/// longer lists the `pi` binding. Coverage by one read alone is not enough:
/// the second read is the one that confirms the agent's chats, so a holder
/// it does not cover may now belong to someone else. Nothing changes.
#[tokio::test(start_paused = true)]
async fn r6_holder_covered_in_the_first_read_only() {
    let (_dir, host) = host_broca();
    {
        let conn = host.conn.lock().unwrap();
        assert!(seed_session(&conn, S, "pi", 1).is_empty());
    }
    let listings = vec![
        complete(
            vec![
                opened(RETIRED, RETIRED, "broca", S),
                opened(RETIRED, RETIRED, "pi", S),
            ],
            true,
        ),
        complete(vec![opened(RETIRED, RETIRED, "broca", S)], true),
    ];
    let pi_tags = rows_under(&host, "tags", S, "pi");
    assert!(pi_tags > 0);
    let before = dump(&host.conn.lock().unwrap());
    two_reads(&host, listings).await;
    let after = dump(&host.conn.lock().unwrap());
    assert_eq!(outcome(&host, S), LEFT_STORED);
    assert_eq!(rows_under(&host, "tags", S, "pi"), pi_tags);
    assert_eq!(changed_tables(&before, &after), Vec::<String>::new());
}

/// An activated import of a ref the list does not name appears in the move
/// journal after the round looked for holders and before it decides. The
/// decision reads the journal again, so the new holder is seen and the chat
/// stays stored.
#[tokio::test(start_paused = true)]
async fn r6_import_appearing_between_the_look_and_the_decision() {
    let (_dir, host) = host_broca();
    let summaries = rows_under(&host, "compartments", S, "broca");
    assert!(summaries > 0);
    *host.after_holders.lock().unwrap() = Some(Box::new(|host: &TestHost| {
        *host.imports.lock().unwrap() =
            Imports::Read(vec![pi_import("pi-session", "ref-live", "broca")]);
    }));
    two_reads(&host, listed_broca()).await;
    assert_eq!(outcome(&host, S), LEFT_STORED);
    assert_eq!(rows_under(&host, "compartments", S, "broca"), summaries);
}

// ------------------------------------------------ an import's ref kind

/// An import is known by its ref kind and its ref together: an entry never
/// opened here finds only an import with both. A ref of another kind is
/// another binding, so the entry holds nothing here and is recorded so.
#[test]
fn group_matches_an_import_by_its_ref_kind_and_its_ref() {
    let other_kind = || Imports::Read(vec![pi_import("broca-session", "ref-shared", "broca")]);
    let grouped = round::group(
        vec![unopened(RETIRED, "pi-session", "ref-shared")],
        other_kind,
    );
    assert!(grouped.chats.is_empty(), "{:?}", grouped.chats.keys());
    assert_eq!(
        grouped
            .refs
            .get(&("pi-session".to_owned(), "ref-shared".to_owned())),
        Some(&round::NOTHING_STORED_HERE)
    );

    // The same entry with the import's own kind finds its chat id.
    let same_kind = || Imports::Read(vec![pi_import("pi-session", "ref-shared", "broca")]);
    let grouped = round::group(
        vec![unopened(RETIRED, "pi-session", "ref-shared")],
        same_kind,
    );
    assert_eq!(grouped.chats.keys().collect::<Vec<_>>(), vec![S]);
    assert!(grouped.refs.is_empty());
}

/// Through a whole round: an entry whose ref matches an activated import of
/// another kind leaves that import's chat untouched (not even a candidate
/// for the delete) and records its own ref as holding nothing here.
#[tokio::test(start_paused = true)]
async fn an_import_of_another_ref_kind_leaves_its_chat_untouched() {
    let (_dir, host) = host_broca();
    *host.imports.lock().unwrap() =
        Imports::Read(vec![pi_import("broca-session", "ref-shared", "broca")]);
    let listings = vec![complete(
        vec![unopened(RETIRED, "pi-session", "ref-shared")],
        true,
    )];
    let before = dump(&host.conn.lock().unwrap());
    two_reads(&host, listings).await;
    let after = dump(&host.conn.lock().unwrap());
    assert_eq!(outcome(&host, S), "untouched");
    assert_eq!(changed_tables(&before, &after), Vec::<String>::new());
    let found: String = host
        .conn
        .lock()
        .unwrap()
        .query_row(
            "SELECT found FROM retire_refs WHERE ref_kind = 'pi-session' AND ref = 'ref-shared'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(found, round::NOTHING_STORED_HERE);
}

// ------------------------------------------------ the minute between reads

/// A read of the list whose reads take scripted time on the paused clock.
struct Slow {
    script: std::sync::Mutex<std::collections::VecDeque<(Duration, Listing)>>,
}

impl RetiredChats for Arc<Slow> {
    async fn read(&self) -> Listing {
        let (delay, listing) = {
            let mut script = self.script.lock().unwrap();
            if script.len() > 1 {
                script.pop_front().unwrap()
            } else {
                script.front().cloned().unwrap()
            }
        };
        tokio::time::sleep(delay).await;
        listing
    }
}

/// The minute between two reads runs from the end of the first read, not
/// its start: Entorhinal may have answered from a state the end of a slow
/// read reflects. The first read takes 70 s; a second read starting 125 s
/// after the first began (55 s after it ended) deletes nothing, and a third
/// starting 61 s after the first ended deletes.
#[tokio::test(start_paused = true)]
async fn r6_slow_first_read_is_measured_from_its_end() {
    let (_dir, host) = host_broca();
    let listing = complete(vec![opened(RETIRED, RETIRED, "broca", S)], true);
    let slow = Arc::new(Slow {
        script: std::sync::Mutex::new(
            [
                (Duration::from_secs(70), listing.clone()),
                (Duration::ZERO, listing.clone()),
                (Duration::ZERO, listing),
            ]
            .into_iter()
            .collect(),
        ),
    });
    let retire = Retire::new(slow, Arc::clone(&host));
    let t0 = tokio::time::Instant::now();
    retire.check().await; // ends 70 s after t0
    tokio::time::advance(Duration::from_secs(125) - t0.elapsed()).await;
    retire.check().await; // 55 s after the first read ended
    assert_eq!(outcome(&host, S), "untouched");
    tokio::time::advance(Duration::from_secs(6)).await;
    retire.check().await; // 61 s after the first read ended
    assert_eq!(t0.elapsed(), Duration::from_secs(131));
    assert_eq!(outcome(&host, S), "deleted");
}

// ------------------------------------------------ crashes and parking

fn to_mark(session: &str, harness: &str) -> ToMark {
    ToMark {
        session: session.into(),
        agent: RETIRED.into(),
        named: BTreeSet::from([RETIRED.to_owned()]),
        holders: vec![(harness.into(), harness.into())],
    }
}

/// The process stops right after the decision transaction: both chats are
/// `deleting` and nothing is deleted yet. At the next start the fence is
/// kept, the store names both chats closed, a late write for one of them is
/// dropped by the fence, and the next round finishes both deletes.
#[tokio::test(start_paused = true)]
async fn r6_crash_after_the_decision_transaction() {
    let dir = tempfile::tempdir().unwrap();
    {
        let mut conn = store(dir.path());
        assert!(seed_session(&conn, "ses_a", "broca", 2).is_empty());
        assert!(seed_session(&conn, "ses_b", "broca", 2).is_empty());
        let decided = mark(
            &mut conn,
            vec![to_mark("ses_a", "broca"), to_mark("ses_b", "broca")],
            &[],
            None,
            1,
        )
        .unwrap();
        assert_eq!(
            decided,
            vec![
                ("ses_a".to_owned(), Done::Deleted),
                ("ses_b".to_owned(), Done::Deleted)
            ]
        );
        // The process stops here: the connection goes with nothing deleted.
    }
    let mut conn = Connection::open(dir.path().join("context.db")).unwrap();
    assert_eq!(settle(&mut conn).unwrap(), Fence::Kept);
    assert_eq!(
        rows::closed(&conn).unwrap(),
        vec![
            ("ses_a".to_owned(), "deleting".to_owned()),
            ("ses_b".to_owned(), "deleting".to_owned())
        ]
    );
    // Any writer's row for a closed id is dropped by the fence.
    conn.execute(
        "INSERT INTO tags (session_id, harness, message_id, type, tag_number, byte_size)
         VALUES ('ses_b', 'opencode', 'late', 'message', 4242, 1)",
        [],
    )
    .unwrap();
    let late = "SELECT count(*) FROM tags WHERE session_id = ?1 AND tag_number = 4242";
    assert_eq!(count(&conn, late, "ses_b"), 0);
    let host = Arc::new(TestHost::new(conn, dir.path()));
    Retire::new(nothing_listed(), Arc::clone(&host))
        .check()
        .await;
    assert_eq!(outcome(&host, "ses_a"), "deleted");
    assert_eq!(outcome(&host, "ses_b"), "deleted");
    let conn = host.conn.lock().unwrap();
    let summaries = "SELECT count(*) FROM compartments WHERE session_id = ?1";
    assert_eq!(count(&conn, summaries, "ses_a"), 0);
    assert_eq!(count(&conn, summaries, "ses_b"), 0);
}

/// A delete that fails at the summaries table three times in a row is
/// parked: the fence comes down, the chat id stays closed in the Gate, the
/// tables deleted before the failure stay empty, the summaries and the
/// `sessions.db` state remain, Setup's record of who started a chat is not
/// written for the parked id, and a restart leaves it parked rather than
/// trying it again.
#[tokio::test(start_paused = true)]
async fn r6_park_then_restart() {
    let dir = tempfile::tempdir().unwrap();
    let conn = store(dir.path());
    assert!(seed_session(&conn, S, "pi", 2).is_empty());
    assert!(seed_session(&conn, "ses_other_deleting", "pi", 1).is_empty());
    let summaries = count(
        &conn,
        "SELECT count(*) FROM compartments WHERE session_id = ?1",
        S,
    );
    assert!(summaries > 0);
    // A temporary trigger on the delete's connection: a stored one is a
    // trigger the build does not know, which stops the delete before it
    // starts.
    conn.execute_batch(
        "CREATE TEMP TRIGGER refuse_summary_delete BEFORE DELETE ON compartments
         WHEN OLD.session_id = 'ses_shared'
         BEGIN SELECT RAISE(ABORT, 'disk says no'); END;",
    )
    .unwrap();
    let host = Arc::new(TestHost::new(conn, dir.path()));
    keep_state(&host.store, &SessionRef::new("thalamus", "pi", S));
    let retire = Retire::new(nothing_listed(), Arc::clone(&host));
    let named = BTreeSet::from([RETIRED.to_owned()]);
    for (attempt, state) in [(1, "deleting"), (2, "deleting"), (3, "parked")] {
        let done = retire.delete_chat(RETIRED, S, &named).await;
        assert!(
            done.as_ref().is_err_and(|e| e.contains("disk says no")),
            "attempt {attempt}: {done:?}"
        );
        assert_eq!(outcome(&host, S), state, "attempt {attempt}");
    }
    {
        let conn = host.conn.lock().unwrap();
        let fence: i64 = conn
            .query_row(
                "SELECT count(*) FROM sqlite_schema WHERE type = 'trigger' AND name LIKE 'retire_fence_%'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(fence, 0);
        assert_eq!(host.gate.retired(S), Some(Retired::Deleted));
        // Every table the delete reaches before the summaries is empty.
        let failed_at = DELETED
            .iter()
            .position(|table| table.name == "compartments")
            .unwrap();
        let present: BTreeSet<String> = session_tables(&conn).into_iter().map(|(t, _)| t).collect();
        for table in &DELETED[..failed_at] {
            if !present.contains(table.name) {
                continue;
            }
            let sql = format!(
                "SELECT count(*) FROM \"{}\" WHERE session_id = ?1",
                table.name
            );
            assert_eq!(count(&conn, &sql, S), 0, "{}", table.name);
        }
        let fts = "SELECT count(*) FROM message_history_fts WHERE session_id = ?1";
        assert_eq!(count(&conn, fts, S), 0);
        let left = "SELECT count(*) FROM compartments WHERE session_id = ?1";
        assert_eq!(count(&conn, left, S), summaries);
        assert!(host
            .store
            .memory_context(&SessionRef::new("thalamus", "pi", S))
            .is_some());
        // With the fence down, a raw write for the parked id lands.
        let landed = conn.execute(
            "INSERT INTO compartments (session_id, harness, sequence, start_message, end_message, title, content, created_at)
             VALUES (?1, 'pi', 999, 1, 2, 'late', 'late body', 1)",
            [S],
        );
        assert_eq!(landed.unwrap(), 1);
        // Setup's record of who started a chat skips a closed id.
        let record = rows::insert(
            &conn,
            &Row {
                session: SessionRef::new("thalamus", "pi", S),
                agent_id: LIVE.into(),
                role: Role::Head,
            },
            5,
        );
        assert!(!record.unwrap());
    }
    Retire::new(nothing_listed(), Arc::clone(&host))
        .check()
        .await;
    assert_eq!(outcome(&host, S), "parked");
}

// ------------------------------------------------ a stated limit

/// A stated limit, pinned so a change to it is seen: rows of the listed
/// chat id in tables without a harness column cannot be told apart by
/// harness, so they go with the listed chat, even if another chat under
/// another harness wrote them. Chat ids are random, so two chats sharing
/// an id is not expected.
#[tokio::test(start_paused = true)]
async fn stated_limit_harnessless_rows_of_another_chat_go_with_the_listed_one() {
    let (_dir, host) = host_broca();
    let mut seeded = Vec::new();
    {
        let conn = host.conn.lock().unwrap();
        for table in DELETED {
            if table.scope != Scope::Session {
                continue;
            }
            let present: bool = conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = ?1)",
                    [table.name],
                    |row| row.get(0),
                )
                .unwrap();
            if !present {
                continue;
            }
            let sql = format!(
                "SELECT count(*) FROM \"{}\" WHERE session_id = ?1",
                table.name
            );
            let before = count(&conn, &sql, S);
            if seed_row(&conn, table.name, S, "x", 700).is_ok() && count(&conn, &sql, S) > before {
                seeded.push(table.name);
            }
        }
    }
    assert!(!seeded.is_empty());
    two_reads(&host, listed_broca()).await;
    assert_eq!(outcome(&host, S), "deleted");
    let conn = host.conn.lock().unwrap();
    for table in seeded {
        let sql = format!("SELECT count(*) FROM \"{table}\" WHERE session_id = ?1");
        assert_eq!(count(&conn, &sql, S), 0, "{table}");
    }
}
