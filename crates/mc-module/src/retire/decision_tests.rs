//! The decision on Entorhinal's list, against a stand-in for the list: the
//! five conditions of a delete, each shown failing on its own, and what a
//! read of the list costs when nobody is retired.

use std::sync::Arc;
use std::time::Duration;

use cortexkit_role_compaction::read::SessionRef;
use rusqlite::Connection;

use super::fixture_tests::{dump_without_retire, seed_session, store, GONE, HARNESS, OTHER};
use super::support_tests::{complete, held_by, keep_state, opened, unopened, Listed, TestHost};
use crate::agent_data::journal::{Import, Imports};
use crate::retire::listing::Listing;
use crate::retire::rows::{self, Role, Row};
use crate::retire::{round, Retire, REPEAT_AFTER};

const RUNNER: &str = "thalamus";
/// The agent Entorhinal names retired.
const RETIRED: &str = "agent-retired";

type Tested = Arc<Retire<Arc<Listed>, Arc<TestHost>>>;

/// A store holding [`GONE`] and [`OTHER`], with a stand-in list.
fn fixture(dir: &std::path::Path, listed: Arc<Listed>) -> (Tested, Arc<TestHost>) {
    let conn = store(dir);
    assert!(seed_session(&conn, GONE, HARNESS, 2).is_empty());
    assert!(seed_session(&conn, OTHER, HARNESS, 2).is_empty());
    let host = Arc::new(TestHost::new(conn, dir));
    keep_state(&host.store, &SessionRef::new(RUNNER, HARNESS, GONE));
    keep_state(&host.store, &SessionRef::new(RUNNER, HARNESS, OTHER));
    (Retire::new(listed, Arc::clone(&host)), host)
}

fn record(conn: &Connection, session: &str, agent: &str) {
    rows::insert(
        conn,
        &Row {
            session: SessionRef::new(RUNNER, HARNESS, session),
            agent_id: agent.into(),
            role: Role::Head,
        },
        1,
    )
    .unwrap();
}

/// The retired agent's chat [`GONE`], opened here.
fn gone() -> crate::retire::listing::RetiredChat {
    opened(RETIRED, RETIRED, HARNESS, GONE)
}

fn summaries(host: &TestHost, session: &str) -> i64 {
    host.conn
        .lock()
        .unwrap()
        .query_row(
            "SELECT count(*) FROM compartments WHERE session_id = ?1",
            [session],
            |row| row.get(0),
        )
        .unwrap()
}

fn state(host: &TestHost, session: &str) -> Option<(String, Option<String>)> {
    host.conn
        .lock()
        .unwrap()
        .query_row(
            "SELECT state, reason FROM retire_chats WHERE session = ?1",
            [session],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .ok()
}

fn deleted(host: &TestHost, session: &str) -> bool {
    state(host, session).is_some_and(|(state, _)| state == "deleted")
}

fn left_stored(host: &TestHost, session: &str) -> Option<String> {
    state(host, session).and_then(|(state, reason)| (state == "left_stored").then_some(reason?))
}

async fn later(by: Duration) {
    tokio::time::advance(by).await;
}

/// Conditions 1 and 2: two complete, caught-up reads a minute apart delete
/// the chat whole; nothing else in the store goes.
#[tokio::test(start_paused = true)]
async fn two_caught_up_reads_a_minute_apart_delete_the_chat() {
    let dir = tempfile::tempdir().unwrap();
    let listed = Listed::with([complete(vec![gone()], true)]);
    let (retire, host) = fixture(dir.path(), Arc::clone(&listed));
    retire.check().await;
    assert_eq!(summaries(&host, GONE), 2, "one read deletes nothing");
    assert_eq!(state(&host, GONE), None);
    later(REPEAT_AFTER).await;
    retire.check().await;
    assert!(deleted(&host, GONE));
    assert_eq!(summaries(&host, GONE), 0);
    assert_eq!(summaries(&host, OTHER), 2, "another chat stays");
}

/// Condition 1: a second read less than a minute after the first deletes
/// nothing, however many reads come in between.
#[tokio::test(start_paused = true)]
async fn reads_less_than_a_minute_apart_delete_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let listed = Listed::with([complete(vec![gone()], true)]);
    let (retire, host) = fixture(dir.path(), listed);
    for _ in 0..6 {
        retire.check().await;
        later(Duration::from_secs(9)).await;
    }
    retire.check().await;
    assert_eq!(state(&host, GONE), None);
    assert_eq!(summaries(&host, GONE), 2);
    later(Duration::from_secs(6)).await;
    retire.check().await;
    assert!(deleted(&host, GONE), "60 s after the first read");
}

/// Condition 1: the first sighting lives in this process only; a restart
/// starts the proof over.
#[tokio::test(start_paused = true)]
async fn a_restart_between_the_two_reads_starts_the_proof_over() {
    let dir = tempfile::tempdir().unwrap();
    let listed = Listed::with([complete(vec![gone()], true)]);
    let (retire, host) = fixture(dir.path(), Arc::clone(&listed));
    retire.check().await;
    drop(retire);
    later(REPEAT_AFTER * 5).await;
    let restarted = Retire::new(Arc::clone(&listed), Arc::clone(&host));
    restarted.check().await;
    assert_eq!(state(&host, GONE), None);
    assert_eq!(summaries(&host, GONE), 2);
    later(REPEAT_AFTER).await;
    restarted.check().await;
    assert!(deleted(&host, GONE));
}

/// A chat that left the list between two reads is not deleted, and its
/// first sighting is forgotten: it needs two new reads a minute apart.
#[tokio::test(start_paused = true)]
async fn a_chat_that_left_the_list_between_the_reads_is_forgotten() {
    let dir = tempfile::tempdir().unwrap();
    let listed = Listed::with([
        complete(vec![gone()], true),
        complete(Vec::new(), true),
        complete(vec![gone()], true),
    ]);
    let (retire, host) = fixture(dir.path(), listed);
    retire.check().await;
    later(REPEAT_AFTER).await;
    retire.check().await;
    later(REPEAT_AFTER).await;
    retire.check().await;
    assert_eq!(state(&host, GONE), None, "not deleted, and not left stored");
    assert_eq!(summaries(&host, GONE), 2);
    later(REPEAT_AFTER).await;
    retire.check().await;
    assert!(deleted(&host, GONE));
}

/// Condition 2: a read that says Entorhinal has not caught up counts for
/// nothing, before or after the first sighting. The chat is recorded left
/// stored with the reason meanwhile, and the minute starts with the first
/// read that meets every condition.
#[tokio::test(start_paused = true)]
async fn a_read_that_is_not_caught_up_counts_for_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let listed = Listed::with([
        complete(vec![gone()], false),
        complete(vec![gone()], true),
        complete(vec![gone()], false),
        complete(vec![gone()], true),
        complete(vec![gone()], true),
    ]);
    let (retire, host) = fixture(dir.path(), listed);
    retire.check().await;
    assert_eq!(
        left_stored(&host, GONE).as_deref(),
        Some(round::NOT_CAUGHT_UP)
    );
    later(REPEAT_AFTER).await;
    retire.check().await;
    assert_eq!(
        state(&host, GONE),
        None,
        "a sighting is no longer left stored"
    );
    later(REPEAT_AFTER).await;
    retire.check().await;
    assert_eq!(
        left_stored(&host, GONE).as_deref(),
        Some(round::NOT_CAUGHT_UP)
    );
    later(REPEAT_AFTER).await;
    retire.check().await;
    assert_eq!(summaries(&host, GONE), 2);
    later(REPEAT_AFTER).await;
    retire.check().await;
    assert!(deleted(&host, GONE));
}

/// Condition 3: a chat id another agent also holds is left stored whole,
/// with nothing of either store changed.
#[tokio::test(start_paused = true)]
async fn a_chat_another_agent_also_holds_is_left_stored_whole() {
    let dir = tempfile::tempdir().unwrap();
    let listed = Listed::with([complete(
        vec![held_by(gone(), "agent-live", "opencode")],
        true,
    )]);
    let (retire, host) = fixture(dir.path(), listed);
    let before = dump_without_retire(&host.conn.lock().unwrap());
    for _ in 0..3 {
        retire.check().await;
        later(REPEAT_AFTER).await;
    }
    assert_eq!(
        left_stored(&host, GONE).as_deref(),
        Some(round::HELD_BY_ANOTHER)
    );
    assert_eq!(dump_without_retire(&host.conn.lock().unwrap()), before);
    assert!(host
        .store
        .memory_context(&SessionRef::new(RUNNER, HARNESS, GONE))
        .is_some());
}

/// Condition 4: a record of who started the chat that names an agent the
/// entry does not name leaves it stored. No record, or one naming the agent
/// it was started under or the retired agent, is no disagreement.
#[tokio::test(start_paused = true)]
async fn a_record_naming_another_agent_leaves_the_chat_stored() {
    for (recorded, kept) in [
        (Some("agent-live"), true),
        (None, false),
        (Some("agent-started"), false),
        (Some(RETIRED), false),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let chat = opened(RETIRED, "agent-started", HARNESS, GONE);
        let listed = Listed::with([complete(vec![chat], true)]);
        let (retire, host) = fixture(dir.path(), listed);
        if let Some(agent) = recorded {
            record(&host.conn.lock().unwrap(), GONE, agent);
        }
        let before = dump_without_retire(&host.conn.lock().unwrap());
        retire.check().await;
        // The first read already finds the disagreement: no first sighting
        // is taken for the chat.
        if kept {
            assert_eq!(
                left_stored(&host, GONE).as_deref(),
                Some(round::RECORD_DISAGREES)
            );
        }
        later(REPEAT_AFTER).await;
        retire.check().await;
        if kept {
            assert_eq!(
                left_stored(&host, GONE).as_deref(),
                Some(round::RECORD_DISAGREES)
            );
            assert_eq!(dump_without_retire(&host.conn.lock().unwrap()), before);
        } else {
            assert!(deleted(&host, GONE), "{recorded:?}");
        }
    }
}

/// Condition 4, checked again under the hold: a record a Setup wrote after
/// the round read the records still leaves the chat stored.
#[tokio::test(start_paused = true)]
async fn a_record_written_just_before_the_delete_leaves_the_chat_stored() {
    let dir = tempfile::tempdir().unwrap();
    let (retire, host) = fixture(dir.path(), Arc::new(Listed::default()));
    record(&host.conn.lock().unwrap(), GONE, "agent-live");
    let named = std::collections::BTreeSet::from([RETIRED.to_owned()]);
    let done = retire.delete_chat(RETIRED, GONE, &named).await.unwrap();
    assert_eq!(
        done,
        crate::retire::Done::LeftStored(round::RECORD_DISAGREES)
    );
    assert_eq!(summaries(&host, GONE), 2);
}

/// Condition 5: a store this build does not fully know leaves every chat
/// stored: an unknown table, and a known table with an unexpected column.
#[tokio::test(start_paused = true)]
async fn a_store_this_build_does_not_fully_know_leaves_the_chat_stored() {
    for change in [
        "CREATE TABLE summary_quotes (session_id TEXT, quote TEXT)",
        "ALTER TABLE notes ADD COLUMN quoted TEXT",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let listed = Listed::with([complete(vec![gone()], true)]);
        let (retire, host) = fixture(dir.path(), listed);
        host.conn.lock().unwrap().execute_batch(change).unwrap();
        let before = dump_without_retire(&host.conn.lock().unwrap());
        retire.check().await;
        later(REPEAT_AFTER).await;
        retire.check().await;
        assert_eq!(
            left_stored(&host, GONE).as_deref(),
            Some(crate::retire::decide::STORE_NOT_KNOWN),
            "{change}"
        );
        assert_eq!(dump_without_retire(&host.conn.lock().unwrap()), before);
    }
}

/// A store at the shape an earlier, never-placed build of schema 114 gave
/// it is not one this build knows: it is refused by name, never repaired.
#[test]
fn an_earlier_shape_of_schema_114_is_named_and_refused() {
    let dir = tempfile::tempdir().unwrap();
    let conn = store(dir.path());
    conn.execute_batch(
        "CREATE TABLE retire_agents (agent_id TEXT PRIMARY KEY, settled_at INTEGER NOT NULL);
         ALTER TABLE session_agent ADD COLUMN gone_seen_at INTEGER;",
    )
    .unwrap();
    assert_eq!(
        crate::retire::decide::unknown_tables(&conn).unwrap(),
        ["retire_agents", "session_agent"]
    );
}

/// A read that is not complete forgets every first sighting and deletes
/// nothing; a chat that had one is recorded left stored for it.
#[tokio::test(start_paused = true)]
async fn an_unknown_read_forgets_every_sighting() {
    let dir = tempfile::tempdir().unwrap();
    let listed = Listed::with([
        complete(vec![gone()], true),
        Listing::Unknown("no answer".into()),
        complete(vec![gone()], true),
        complete(vec![gone()], true),
    ]);
    let (retire, host) = fixture(dir.path(), listed);
    retire.check().await;
    later(REPEAT_AFTER / 2).await;
    retire.check().await;
    assert_eq!(
        left_stored(&host, GONE).as_deref(),
        Some(round::LIST_UNKNOWN)
    );
    later(REPEAT_AFTER / 2).await;
    retire.check().await;
    assert_eq!(summaries(&host, GONE), 2, "the first read no longer counts");
    later(REPEAT_AFTER).await;
    retire.check().await;
    assert!(deleted(&host, GONE));
}

/// The module never deletes a chat the list does not name: another agent's
/// chat, and a chat no record or entry attributes, stay untouched however
/// often a retired agent's chat is deleted next to them.
#[tokio::test(start_paused = true)]
async fn a_chat_the_list_does_not_name_is_never_deleted() {
    let dir = tempfile::tempdir().unwrap();
    let listed = Listed::with([complete(vec![gone()], true)]);
    let (retire, host) = fixture(dir.path(), listed);
    {
        let conn = host.conn.lock().unwrap();
        record(&conn, OTHER, RETIRED);
        assert!(seed_session(&conn, "ses_unattributed", HARNESS, 1).is_empty());
    }
    for _ in 0..3 {
        retire.check().await;
        later(REPEAT_AFTER).await;
    }
    assert!(deleted(&host, GONE));
    assert_eq!(summaries(&host, OTHER), 2);
    assert_eq!(summaries(&host, "ses_unattributed"), 1);
    assert_eq!(state(&host, OTHER), None);
}

/// A chat moved here and never opened is found by the ref of its move in
/// an activated import, and deleted like any other. The same ref imported
/// twice selects its chat once.
#[tokio::test(start_paused = true)]
async fn an_unopened_moved_chat_is_found_by_its_activated_import() {
    let dir = tempfile::tempdir().unwrap();
    let listed = Listed::with([complete(
        vec![unopened(RETIRED, "pi-session", "ref-gone")],
        true,
    )]);
    let (retire, host) = fixture(dir.path(), listed);
    let import = Import {
        ref_kind: "pi-session".into(),
        reference: "ref-gone".into(),
        runner: RUNNER.into(),
        harness: HARNESS.into(),
        session: GONE.into(),
    };
    *host.imports.lock().unwrap() = Imports::Read(vec![import.clone(), import]);
    retire.check().await;
    assert_eq!(summaries(&host, GONE), 2);
    later(REPEAT_AFTER).await;
    retire.check().await;
    assert!(deleted(&host, GONE));
    assert_eq!(summaries(&host, OTHER), 2);
}

/// An unopened chat with no activated import of its ref holds nothing here:
/// recorded apart, with nothing deleted. An unreadable journal is recorded
/// too; a journal being written makes the entry wait, recording nothing.
#[tokio::test(start_paused = true)]
async fn an_unopened_chat_without_an_activated_import_deletes_nothing() {
    for (imports, found) in [
        (Imports::Read(Vec::new()), Some(round::NOTHING_STORED_HERE)),
        (
            Imports::Unreadable("broken".into()),
            Some(round::JOURNAL_UNREADABLE),
        ),
        (Imports::Busy, None),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let listed = Listed::with([complete(
            vec![unopened(RETIRED, "pi-session", "ref-gone")],
            true,
        )]);
        let (retire, host) = fixture(dir.path(), listed);
        *host.imports.lock().unwrap() = imports;
        let before = dump_without_retire(&host.conn.lock().unwrap());
        for _ in 0..3 {
            retire.check().await;
            later(REPEAT_AFTER).await;
        }
        let conn = host.conn.lock().unwrap();
        let recorded: Option<String> = conn
            .query_row(
                "SELECT found FROM retire_refs WHERE ref_kind = 'pi-session' AND ref = 'ref-gone'",
                [],
                |row| row.get(0),
            )
            .ok();
        assert_eq!(recorded.as_deref(), found);
        let mut after = dump_without_retire(&conn);
        after.remove("retire_refs");
        let mut before = before.clone();
        before.remove("retire_refs");
        assert_eq!(after, before);
    }
}

/// What a round costs a store where nobody is retired: one read of the
/// list, and no write to the store.
#[tokio::test(start_paused = true)]
async fn a_round_with_nobody_retired_reads_the_list_once_and_writes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let listed = Arc::new(Listed::default());
    let (retire, host) = fixture(dir.path(), Arc::clone(&listed));
    let commits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    {
        let seen = Arc::clone(&commits);
        let mut conn = host.conn.lock().unwrap();
        let _ = conn.commit_hook(Some(move || {
            seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            false
        }));
    }
    for round in 1..=3 {
        retire.check().await;
        assert_eq!(listed.reads(), round);
    }
    assert_eq!(commits.load(std::sync::atomic::Ordering::SeqCst), 0);
}
