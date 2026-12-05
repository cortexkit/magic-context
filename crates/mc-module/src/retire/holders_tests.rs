//! Rule 6: a chat id is deleted only when Entorhinal's list covers every
//! holder of it found here, in both reads; and rule 7: a round holds every
//! chat it will delete, in the Gate and in the store, before the first row
//! of any goes.

use std::sync::Arc;

use cortexkit_role_compaction::read::SessionRef;
use rusqlite::{params, Connection};

use super::fixture_tests::{seed_session, store};
use super::support_tests::{complete, keep_state, opened, unopened, Listed, TestHost};
use crate::agent_data::journal::{Import, Imports};
use crate::retire::deciding::{HOLDER_NOT_LISTED, MOVE_UNFINISHED};
use crate::retire::holders::{uncovered, Holders};
use crate::retire::listing::Listing;
use crate::retire::rows;
use crate::retire::{Retire, REPEAT_AFTER};

const RETIRED: &str = "agent-retired";
const S: &str = "ses_shared";

fn import(reference: &str, harness: &str, session: &str) -> Import {
    Import {
        ref_kind: "pi-session".into(),
        reference: reference.into(),
        runner: "thalamus".into(),
        harness: harness.into(),
        session: session.into(),
    }
}

fn holders(context: &[&str], sessions: &[&str], imports: Vec<Import>) -> Holders {
    Holders {
        context: context.iter().map(|h| (*h).to_owned()).collect(),
        sessions: sessions
            .iter()
            .map(|h| ("thalamus".to_owned(), (*h).to_owned()))
            .collect(),
        imports,
    }
}

#[test]
fn every_holder_must_be_covered_by_the_entries() {
    let broca = vec![opened(RETIRED, RETIRED, "broca", S)];
    // Covered: the one harness the entry names, in either store.
    assert!(uncovered(S, &holders(&["broca"], &["broca"], vec![]), &broca).is_empty());
    // A second harness in the session store only, or in the context store only.
    assert_eq!(
        uncovered(S, &holders(&["broca"], &["pi"], vec![]), &broca).len(),
        1
    );
    assert_eq!(
        uncovered(S, &holders(&["broca", "pi"], &[], vec![]), &broca).len(),
        1
    );
    // An activated import of a ref the list does not name.
    let unlisted = holders(&["broca"], &[], vec![import("ref-live", "pi", S)]);
    assert_eq!(uncovered(S, &unlisted, &broca).len(), 1, "the import");
    // An import is covered by an unopened entry with its ref, which also
    // covers the rows under the import's harness.
    let moved = vec![unopened(RETIRED, "pi-session", "ref-r")];
    assert!(uncovered(
        S,
        &holders(&["pi"], &["pi"], vec![import("ref-r", "pi", S)]),
        &moved
    )
    .is_empty());
    // ...or by an opened entry with its ref, the id and its own harness, but
    // not by one naming the ref under another harness.
    let mut same = opened(RETIRED, RETIRED, "pi", S);
    same.ref_kind = "pi-session".into();
    same.reference = "ref-r".into();
    assert!(uncovered(
        S,
        &holders(&["pi"], &[], vec![import("ref-r", "pi", S)]),
        &[same.clone()]
    )
    .is_empty());
    let mut other = same;
    other.harness = Some("broca".into());
    assert!(!uncovered(
        S,
        &holders(&[], &[], vec![import("ref-r", "pi", S)]),
        &[other]
    )
    .is_empty());
    // A chat with rows only in tables without a harness has no holder to
    // tell apart: an entry naming it covers it.
    assert!(uncovered(S, &holders(&[], &[], vec![]), &broca).is_empty());
}

/// A store holding chat id `S` under `broca` (the retired agent's), plus
/// whatever `extra` adds.
fn host_with(extra: impl FnOnce(&Connection)) -> (tempfile::TempDir, Arc<TestHost>) {
    let dir = tempfile::tempdir().unwrap();
    let conn = store(dir.path());
    assert!(seed_session(&conn, S, "broca", 1).is_empty());
    extra(&conn);
    let host = Arc::new(TestHost::new(conn, dir.path()));
    keep_state(&host.store, &SessionRef::new("broca", "broca", S));
    (dir, host)
}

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

fn compartments(host: &TestHost, session: &str) -> i64 {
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

fn listed_broca() -> Vec<Listing> {
    vec![complete(vec![opened(RETIRED, RETIRED, "broca", S)], true)]
}

#[tokio::test(start_paused = true)]
async fn a_holder_only_in_the_session_store_leaves_the_chat_stored() {
    let (_dir, host) = host_with(|_| {});
    keep_state(&host.store, &SessionRef::new("thalamus", "pi", S));
    two_reads(&host, listed_broca()).await;
    assert_eq!(
        outcome(&host, S),
        format!("left_stored:{HOLDER_NOT_LISTED}")
    );
    assert_eq!(compartments(&host, S), 1);
    assert!(host
        .store
        .memory_context(&SessionRef::new("thalamus", "pi", S))
        .is_some());
    assert!(host.gate.retired(S).is_none(), "released again");
}

#[tokio::test(start_paused = true)]
async fn a_holder_only_in_a_context_table_leaves_the_chat_stored() {
    let (_dir, host) = host_with(|conn| {
        conn.execute(
            "INSERT INTO tags (session_id, harness, message_id, type, tag_number, byte_size)
             VALUES (?1, 'pi', 'm-live', 'message', 9999, 10)",
            [S],
        )
        .unwrap();
    });
    two_reads(&host, listed_broca()).await;
    assert_eq!(
        outcome(&host, S),
        format!("left_stored:{HOLDER_NOT_LISTED}")
    );
    assert_eq!(compartments(&host, S), 1);
}

#[tokio::test(start_paused = true)]
async fn a_holder_only_as_an_activated_import_of_an_unlisted_ref_leaves_the_chat_stored() {
    let (_dir, host) = host_with(|_| {});
    *host.imports.lock().unwrap() = Imports::Read(vec![import("ref-live", "broca", S)]);
    two_reads(&host, listed_broca()).await;
    assert_eq!(
        outcome(&host, S),
        format!("left_stored:{HOLDER_NOT_LISTED}")
    );
    assert_eq!(compartments(&host, S), 1);
}

/// A holder that appears after the round's look and before its decision is
/// seen by the decision's re-check of the session store.
#[tokio::test(start_paused = true)]
async fn a_holder_appearing_between_the_look_and_the_decision_leaves_the_chat_stored() {
    let (_dir, host) = host_with(|_| {});
    *host.after_holders.lock().unwrap() = Some(Box::new(|host: &TestHost| {
        keep_state(&host.store, &SessionRef::new("thalamus", "pi", S));
    }));
    two_reads(&host, listed_broca()).await;
    assert_eq!(
        outcome(&host, S),
        format!("left_stored:{HOLDER_NOT_LISTED}")
    );
    assert_eq!(compartments(&host, S), 1);
}

/// A re-keying plan that writes between the look and the decision (it may
/// have moved rows of the chat unseen) makes the decision wait for a later
/// round, which then decides on a fresh look.
#[tokio::test(start_paused = true)]
async fn a_plan_writing_during_the_look_makes_the_decision_wait() {
    let (_dir, host) = host_with(|_| {});
    *host.after_holders.lock().unwrap() = Some(Box::new(|host: &TestHost| {
        rows::bump_plan_epoch(&host.conn.lock().unwrap()).unwrap();
    }));
    let retire = two_reads(&host, listed_broca()).await;
    assert_eq!(outcome(&host, S), "untouched");
    assert_eq!(compartments(&host, S), 1);
    // The next round decides it.
    tokio::time::advance(REPEAT_AFTER).await;
    retire.check().await;
    assert_eq!(outcome(&host, S), "deleted");
    assert_eq!(compartments(&host, S), 0);
}

/// Two chats in one round: while the first is deleted, a move tries to
/// install the second; it is refused, because the round marked both closed
/// in the store before deleting either.
#[tokio::test(start_paused = true)]
async fn an_install_of_a_later_chat_during_the_first_ones_delete_is_refused() {
    const FIRST: &str = "ses_a_first";
    const LATE: &str = "ses_z_late";
    let dir = tempfile::tempdir().unwrap();
    let conn = store(dir.path());
    assert!(seed_session(&conn, FIRST, "broca", 1).is_empty());
    assert!(seed_session(&conn, LATE, "broca", 1).is_empty());
    let host = Arc::new(TestHost::new(conn, dir.path()));
    let refused = Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = Arc::clone(&refused);
    let stops = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    *host.on_stop.lock().unwrap() = Some(Box::new(move |conn: &Connection| {
        // The third stop is the first chat's delete, after the decision.
        if stops.fetch_add(1, std::sync::atomic::Ordering::SeqCst) != 2 {
            return;
        }
        let plan = crate::move_batches::Plan::default();
        plan.guard(&[LATE]);
        plan.phase("install/compartments");
        plan.execute(
            "INSERT INTO compartments (session_id, harness, sequence, start_message, end_message, title, content, created_at)
             VALUES (?1, 'pi', 77, 1, 2, 'live', 'live body', 1)",
            params![LATE],
        )
        .unwrap();
        // The stop hook holds the connection; a second one stands for the
        // installing process.
        let path = conn.path().unwrap().to_owned();
        let mut installer = crate::retire::metadata::test_guard::open(path).unwrap();
        installer
            .busy_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        seen.lock().unwrap().push(plan.stage(
            &mut installer,
            &crate::agent_data::install::key("late-cut", "pi", LATE),
            serde_json::json!({}),
        ));
    }));
    let listings = vec![complete(
        vec![
            opened(RETIRED, RETIRED, "broca", FIRST),
            opened(RETIRED, RETIRED, "broca", LATE),
        ],
        true,
    )];
    two_reads(&host, listings).await;
    let refused = refused.lock().unwrap().clone();
    assert_eq!(refused.len(), 1);
    assert!(
        refused[0]
            .as_ref()
            .is_err_and(|error| error.starts_with("session_retired")),
        "{refused:?}"
    );
    assert_eq!(outcome(&host, FIRST), "deleted");
    assert_eq!(outcome(&host, LATE), "deleted");
    assert_eq!(compartments(&host, LATE), 0);
}

/// Both reasons found at the decision are decided again in a later round:
/// when the other holder becomes covered (its agent was retired too), or
/// the unfinished plan finishes, the chat is deleted.
#[tokio::test(start_paused = true)]
async fn a_holder_not_listed_or_a_move_unfinished_is_decided_again_later() {
    // A second holder, later covered.
    let (_dir, host) = host_with(|_| {});
    keep_state(&host.store, &SessionRef::new("thalamus", "pi", S));
    let both = vec![
        opened(RETIRED, RETIRED, "broca", S),
        opened(RETIRED, "agent-other", "pi", S),
    ];
    let listings = vec![
        complete(vec![opened(RETIRED, RETIRED, "broca", S)], true),
        complete(vec![opened(RETIRED, RETIRED, "broca", S)], true),
        complete(both.clone(), true),
        complete(both, true),
    ];
    let retire = two_reads(&host, listings).await;
    assert_eq!(
        outcome(&host, S),
        format!("left_stored:{HOLDER_NOT_LISTED}")
    );
    retire.check().await;
    // Still recorded while the next proof runs.
    assert_eq!(
        outcome(&host, S),
        format!("left_stored:{HOLDER_NOT_LISTED}")
    );
    tokio::time::advance(REPEAT_AFTER).await;
    retire.check().await;
    assert_eq!(outcome(&host, S), "deleted");

    // An unfinished plan naming the id, later finished.
    let (_dir, host) = host_with(|_| {});
    rows::name_plan(&host.conn.lock().unwrap(), &[S.to_owned()], "plan_rekey:x").unwrap();
    let retire = two_reads(&host, listed_broca()).await;
    assert_eq!(outcome(&host, S), format!("left_stored:{MOVE_UNFINISHED}"));
    assert_eq!(compartments(&host, S), 1);
    rows::unname_plan(&host.conn.lock().unwrap(), &[S.to_owned()], "plan_rekey:x").unwrap();
    retire.check().await;
    tokio::time::advance(REPEAT_AFTER).await;
    retire.check().await;
    assert_eq!(outcome(&host, S), "deleted");
}
