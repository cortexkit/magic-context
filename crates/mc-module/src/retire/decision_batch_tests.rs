//! Forced orders at the boundaries between a round's decision transactions.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};
use std::time::Duration;

use rusqlite::{Connection, ErrorCode};

use super::fixture_tests::{store, AGENT, HARNESS};
use super::support_tests::{complete, opened, HostEvent, Listed, TestHost};
use crate::agent_data::gate::{Retired, SESSION_MOVED};
use crate::agent_data::journal::{Cut, Imports, Journal, Prepared};
use crate::retire::deciding::{Due, DECISION_CHATS};
use crate::retire::{rows, Host, Retire, REPEAT_AFTER};

struct Round {
    dir: tempfile::TempDir,
    host: Arc<TestHost>,
    chats: Vec<String>,
}

impl Round {
    fn new(total: usize, deleting: &[usize]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let conn = store(dir.path());
        let chats: Vec<_> = (0..total).map(|id| format!("ses-{id:05}")).collect();
        for (i, chat) in chats.iter().enumerate() {
            conn.execute(
                "INSERT INTO tags (session_id, harness, message_id, type, tag_number, byte_size)
                 VALUES (?1, ?2, 'message', 'message', 1, 100)",
                [chat, HARNESS],
            )
            .unwrap();
            // Only the named targets reach the delete. The other chats still
            // go through the decision transaction and exercise LeftStored.
            if !deleting.contains(&i) {
                rows::name_plan(&conn, std::slice::from_ref(chat), "still working").unwrap();
            }
        }
        let host = Arc::new(TestHost::new(conn, dir.path()));
        Self { dir, host, chats }
    }

    fn listing(&self) -> Arc<Listed> {
        Listed::with([complete(
            self.chats
                .iter()
                .map(|chat| opened(AGENT, AGENT, HARNESS, chat))
                .collect(),
            true,
        )])
    }

    fn retire(&self) -> Arc<Retire<Arc<Listed>, Arc<TestHost>>> {
        Retire::new(self.listing(), Arc::clone(&self.host))
    }

    fn due(&self) -> Vec<Due> {
        self.chats
            .iter()
            .map(|chat| {
                let entry = opened(AGENT, AGENT, HARNESS, chat);
                Due {
                    session: chat.clone(),
                    agent: AGENT.into(),
                    first: vec![entry.clone()],
                    second: vec![entry],
                }
            })
            .collect()
    }

    async fn run(&self) -> bool {
        self.retire().delete_round(self.due()).await
    }

    fn observe_writes(&self, check: impl Fn(&TestHost, usize) + Send + 'static) {
        let commits = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&commits);
        self.host
            .conn
            .lock()
            .unwrap()
            .commit_hook(Some(move || {
                count.fetch_add(1, Ordering::SeqCst);
                false
            }))
            .unwrap();
        let after = AtomicUsize::new(0);
        *self.host.after_write.lock().unwrap() = Some(Box::new(move |host| {
            let current = commits.load(Ordering::SeqCst);
            if current != after.swap(current, Ordering::SeqCst) {
                check(host, current);
            }
        }));
    }
}

fn state(conn: &Connection, session: &str) -> Option<String> {
    rows::decided(conn, session)
        .unwrap()
        .map(|(state, _)| state)
}

fn has_tag(conn: &Connection, session: &str) -> bool {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM tags WHERE session_id = ?1)",
        [session],
        |row| row.get(0),
    )
    .unwrap()
}

#[tokio::test]
async fn every_batch_closes_its_chats_before_the_first_delete() {
    let round = Round::new(DECISION_CHATS + 1, &[0, DECISION_CHATS]);
    let last = round.chats.last().unwrap().clone();
    let first = round.chats[0].clone();
    let seen = Arc::new(AtomicUsize::new(0));
    let calls = Arc::clone(&seen);
    let host = Arc::downgrade(&round.host);
    *round.host.on_stop.lock().unwrap() =
        Some(Box::new(move |conn| {
            if calls.fetch_add(1, Ordering::SeqCst) != DECISION_CHATS + 1 {
                return;
            }
            // The first delete is about to write. An activate of a different
            // harness sharing the last chat id must see it permanently closed,
            // even if the activate is made in a process without this Gate.
            let host = host.upgrade().unwrap();
            assert!(
                has_tag(conn, &first),
                "the first delete has already written"
            );
            let refusal = host
                .gate
                .check_any_runner("other-harness", &last)
                .unwrap_err();
            assert_eq!(
                refusal.code, SESSION_MOVED,
                "the last decision must precede the first delete"
            );
            assert!(rows::closed_chat(conn, &last).unwrap());
            assert_eq!(conn.execute(
            "INSERT INTO tags (session_id, harness, message_id, type, tag_number, byte_size)
             VALUES (?1, 'other-harness', 'live-import', 'message', 1, 100)",
            [&last],
        ).unwrap(), 0, "even a writer past the Gate is fenced");
        }));
    assert!(!round.run().await);
    assert_eq!(seen.load(Ordering::SeqCst), round.chats.len() + 2);
    assert_eq!(
        state(
            &round.host.conn.lock().unwrap(),
            &round.chats[DECISION_CHATS]
        )
        .as_deref(),
        Some("deleted")
    );
}

#[tokio::test]
async fn gate_is_told_each_committed_decision_before_the_next_batch() {
    let round = Round::new(DECISION_CHATS + 1, &[0, DECISION_CHATS]);
    let (first, kept, last) = (
        round.chats[0].clone(),
        round.chats[1].clone(),
        round.chats[DECISION_CHATS].clone(),
    );
    round.observe_writes(move |host, commit| {
        let conn = host.conn.lock().unwrap();
        if commit == 1 {
            assert_eq!(state(&conn, &first).as_deref(), Some("deleting"));
            assert_eq!(state(&conn, &last), None);
            assert_eq!(host.gate.retired(&first), Some(Retired::Deciding));
            assert_eq!(host.gate.retired(&kept), Some(Retired::Deciding));
        } else if commit == 2 {
            assert_eq!(host.gate.retired(&first), Some(Retired::Deleting));
            assert!(has_tag(&conn, &first));
            assert_eq!(host.gate.retired(&kept), None);
            let reason: String = conn
                .query_row(
                    "SELECT reason FROM retire_chats WHERE session = ?1",
                    [&kept],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(reason, crate::retire::deciding::MOVE_UNFINISHED);
            assert_eq!(state(&conn, &last).as_deref(), Some("deleting"));
            assert_eq!(host.gate.retired(&last), Some(Retired::Deciding));
        }
    });
    assert!(!round.run().await);
    assert_eq!(
        round.host.gate.retired(&round.chats[DECISION_CHATS]),
        Some(Retired::Deleted)
    );
}

#[tokio::test]
async fn a_full_single_batch_round_has_one_decision_transaction() {
    let round = Round::new(DECISION_CHATS, &[]);
    *round.host.events.lock().unwrap() = Some(Vec::new());
    let watched = Arc::new(AtomicUsize::new(0));
    let commits = Arc::clone(&watched);
    let last = round.chats.last().unwrap().clone();
    round.observe_writes(move |host, commit| {
        commits.store(commit, Ordering::SeqCst);
        assert_eq!(
            state(&host.conn.lock().unwrap(), &last).as_deref(),
            Some("left_stored")
        );
    });
    assert!(!round.run().await);
    assert_eq!(watched.load(Ordering::SeqCst), 1);
    let events = round.host.events.lock().unwrap().take().unwrap();
    assert!(matches!(events.first(), Some(HostEvent::Writer(_)))); // plan epoch
    assert!(matches!(events.last(), Some(HostEvent::Writer(_)))); // decision
    let holder_reads = || round.chats.iter().cloned().map(HostEvent::Holders);
    let expected = [HostEvent::Imports]
        .into_iter()
        .chain(holder_reads())
        .chain([HostEvent::Imports, HostEvent::UnknownSessionTables])
        .chain(holder_reads())
        .collect::<Vec<_>>();
    let reads = events
        .into_iter()
        .filter(|event| !matches!(event, HostEvent::Writer(_)))
        .collect::<Vec<_>>();
    assert_eq!(reads, expected);
}

fn add_session_holder(path: &std::path::Path, session: &str) {
    Connection::open(path)
        .unwrap()
        .execute(
            "INSERT INTO memory_contexts(runner, harness, session, context)
         VALUES ('external-runner', 'other-harness', ?1, '{}')",
            [session],
        )
        .unwrap();
}

fn assert_uncovered(conn: &Connection, session: &str) {
    assert_eq!(
        state(conn, session).as_deref(),
        Some("left_stored"),
        "new holder was not left stored: {session}"
    );
    let reason: (String, String) = conn
        .query_row(
            "SELECT state, reason FROM retire_chats WHERE session = ?1",
            [session],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(
        reason,
        ("left_stored".into(), "holder_not_listed".into()),
        "{session}"
    );
    assert!(has_tag(conn, session));
}

fn named_due(round: &Round) -> Vec<Due> {
    round
        .due()
        .into_iter()
        .enumerate()
        .map(|(index, chat)| {
            let agent = format!("agent-{index}");
            let entry = opened(&agent, &agent, HARNESS, &chat.session);
            Due {
                agent,
                first: vec![entry.clone()],
                second: vec![entry],
                ..chat
            }
        })
        .collect()
}

#[tokio::test]
async fn the_second_batch_sees_a_session_holder_added_after_the_first_commit() {
    let round = Round::new(DECISION_CHATS + 2, &[0, DECISION_CHATS, DECISION_CHATS + 1]);
    let session = round.chats[DECISION_CHATS].clone();
    let path = round.dir.path().join("sessions.db");
    round.observe_writes(move |_, commit| {
        if commit == 1 {
            add_session_holder(&path, &session);
        }
    });
    let log = crate::test_log::capture();
    assert!(!round.retire().delete_round(named_due(&round)).await);
    let conn = round.host.conn.lock().unwrap();
    assert_uncovered(&conn, &round.chats[DECISION_CHATS]);
    assert_eq!(round.host.gate.retired(&round.chats[DECISION_CHATS]), None);
    assert_eq!(
        state(&conn, &round.chats[DECISION_CHATS + 1]).as_deref(),
        Some("deleted")
    );
    let mate = format!(
        "agent=agent-{} session={}",
        DECISION_CHATS + 1,
        round.chats[DECISION_CHATS + 1]
    );
    assert!(log
        .text()
        .lines()
        .any(|line| line.contains("deleted a retired agent's chat data") && line.contains(&mate)));
}

#[tokio::test]
async fn the_second_batch_sees_an_import_activated_after_the_first_commit() {
    use cortexkit_role_agent_data::step::Step;

    let round = Round::new(DECISION_CHATS + 2, &[0, DECISION_CHATS, DECISION_CHATS + 1]);
    let session = round.chats[DECISION_CHATS].clone();
    round.observe_writes(move |host, commit| {
        if commit == 1 {
            // Reflect an activation outside this retire's in-process Gate.
            let journal = Journal::in_memory();
            journal
                .change(|contents| {
                    contents.cuts.insert(
                        "live-import".into(),
                        Cut {
                            step: Step::Activated,
                            imported: vec![Prepared {
                                ref_kind: "opencode2-session".into(),
                                reference: "external-import".into(),
                                runner: "external-runner".into(),
                                harness: "other-harness".into(),
                                session: session.clone(),
                                session_ref: format!("sref-{session}"),
                                start: 0,
                                end: 10,
                                digest: "d".repeat(64),
                                body: "b".repeat(64),
                            }],
                            ..Cut::default()
                        },
                    );
                })
                .unwrap();
            *host.imports.lock().unwrap() = journal.activated_imports();
        }
    });
    assert!(!round.run().await);
    let conn = round.host.conn.lock().unwrap();
    assert_uncovered(&conn, &round.chats[DECISION_CHATS]);
    assert_eq!(round.host.gate.retired(&round.chats[DECISION_CHATS]), None);
    assert_eq!(
        state(&conn, &round.chats[DECISION_CHATS + 1]).as_deref(),
        Some("deleted")
    );
}

#[tokio::test]
async fn an_unavailable_journal_before_the_second_batch_releases_it_and_the_tail() {
    for problem in [
        Imports::Busy,
        Imports::Unreadable("second look unavailable".into()),
    ] {
        let round = Round::new(
            2 * DECISION_CHATS + 1,
            &[0, DECISION_CHATS, 2 * DECISION_CHATS],
        );
        round.observe_writes(move |host, commit| {
            if commit == 1 {
                *host.imports.lock().unwrap() = problem.clone();
            }
        });
        assert!(round.run().await, "the unfinished round must be retried");
        let conn = round.host.conn.lock().unwrap();
        assert_eq!(state(&conn, &round.chats[0]).as_deref(), Some("deleted"));
        for chat in &round.chats[DECISION_CHATS..] {
            assert_eq!(
                state(&conn, chat),
                None,
                "decided after the journal became unavailable: {chat}"
            );
            assert_eq!(round.host.gate.retired(chat), None);
            assert!(has_tag(&conn, chat));
        }
    }
}

#[tokio::test]
async fn a_dropped_chat_does_not_shift_decisions_when_the_second_batch_fails() {
    let second = DECISION_CHATS;
    let round = Round::new(
        2 * second + 1,
        &[1, second, second + 1, second + 2, 2 * second],
    );
    let dropped = round.chats[second].clone();
    let path = round.dir.path().join("sessions.db");
    let failing = &round.chats[second + 2];
    round
        .host
        .conn
        .lock()
        .unwrap()
        .execute_batch(&format!(
            "CREATE TEMP TRIGGER fail_second BEFORE INSERT ON retire_chats
           WHEN NEW.session = '{failing}' AND NEW.state = 'deleting'
         BEGIN SELECT RAISE(ABORT, 'second batch fails after a dropped chat'); END;",
        ))
        .unwrap();
    // Installing the trigger commits too. Arm the hook afterwards so the
    // first commit it counts is a decision, not fixture setup.
    round.observe_writes(move |_, commit| {
        if commit == 1 {
            add_session_holder(&path, &dropped);
        }
    });
    assert!(round.retire().delete_round(named_due(&round)).await);
    let conn = round.host.conn.lock().unwrap();
    assert_eq!(
        rows::decided(&conn, &round.chats[0]).unwrap(),
        Some(("left_stored".into(), "agent-0".into()))
    );
    assert_eq!(
        rows::decided(&conn, &round.chats[1]).unwrap(),
        Some(("deleted".into(), "agent-1".into()))
    );
    assert_uncovered(&conn, &round.chats[second]);
    for chat in &round.chats[second + 1..] {
        assert_eq!(
            state(&conn, chat),
            None,
            "decided after the failed batch: {chat}"
        );
        assert_eq!(round.host.gate.retired(chat), None, "still held: {chat}");
        assert!(has_tag(&conn, chat));
    }
}

async fn second_decision_stops_round(change: impl FnOnce(&TestHost) + Send + 'static) {
    let round = Round::new(
        2 * DECISION_CHATS + 1,
        &[0, DECISION_CHATS, 2 * DECISION_CHATS],
    );
    let change = std::sync::Mutex::new(Some(change));
    round.observe_writes(move |host, commit| {
        if commit == 1 {
            change.lock().unwrap().take().unwrap()(host);
        }
    });
    let stop = AtomicUsize::new(0);
    let first = round.chats[0].clone();
    let tail = round.chats[DECISION_CHATS..].to_vec();
    let host = Arc::downgrade(&round.host);
    *round.host.on_stop.lock().unwrap() = Some(Box::new(move |conn| {
        if stop.fetch_add(1, Ordering::SeqCst) != 2 * DECISION_CHATS + 1 {
            return;
        }
        assert!(has_tag(conn, &first));
        let host = host.upgrade().unwrap();
        assert_eq!(host.gate.retired(&first), Some(Retired::Deleting));
        for chat in &tail {
            assert_eq!(
                host.gate.retired(chat),
                None,
                "not-yet-decided chat still held: {chat}"
            );
            assert_eq!(state(conn, chat), None);
        }
    }));

    assert!(
        round.run().await,
        "the incomplete decision must wait for another round"
    );
    let conn = round.host.conn.lock().unwrap();
    assert_eq!(state(&conn, &round.chats[0]).as_deref(), Some("deleted"));
    assert!(!has_tag(&conn, &round.chats[0]));
    for chat in &round.chats[DECISION_CHATS..] {
        assert_eq!(
            state(&conn, chat),
            None,
            "decided again after the interrupted transaction: {chat}"
        );
        assert!(has_tag(&conn, chat));
        assert_eq!(round.host.gate.retired(chat), None);
    }
}

#[tokio::test]
async fn failed_second_decision_releases_the_rolled_back_batch_and_tail() {
    second_decision_stops_round(|host| {
        // Abort the second commit, once, after all its statements ran. The
        // failure must not stop the writes that finish the first batch.
        let mut abort = true;
        host.conn
            .lock()
            .unwrap()
            .commit_hook(Some(move || std::mem::take(&mut abort)))
            .unwrap();
    })
    .await;
}

#[tokio::test]
async fn plan_epoch_change_releases_the_second_batch_and_tail() {
    second_decision_stops_round(|host| rows::bump_plan_epoch(&host.conn.lock().unwrap()).unwrap())
        .await;
}

async fn later_batch_waits_for_the_next_timer_round(fail_write: bool) {
    let round = Round::new(
        DECISION_CHATS + 1,
        &(0..=DECISION_CHATS).collect::<Vec<_>>(),
    );
    let retire = round.retire();
    retire.check().await;
    let first = tokio::time::Instant::now();
    assert_eq!(*retire.timer.lock().unwrap(), Some(first + REPEAT_AFTER));
    let last = &round.chats[DECISION_CHATS];
    if fail_write {
        round
            .host
            .conn
            .lock()
            .unwrap()
            .execute_batch(&format!(
                "CREATE TEMP TRIGGER fail_second_batch BEFORE INSERT ON retire_chats
             WHEN NEW.session = '{last}' AND NEW.state = 'deleting'
             BEGIN SELECT RAISE(ABORT, 'second batch failed'); END;"
            ))
            .unwrap();
    } else {
        let first = round.chats[0].clone();
        *round.host.after_write.lock().unwrap() = Some(Box::new(move |host| {
            if state(&host.conn.lock().unwrap(), &first).as_deref() == Some("deleting") {
                *host.imports.lock().unwrap() = Imports::Busy;
            }
        }));
    }

    retire.wake.notified().await;
    retire.step().await;
    assert_eq!(tokio::time::Instant::now(), first + REPEAT_AFTER);
    assert_eq!(retire.source.reads(), 2);
    assert_eq!(
        *retire.timer.lock().unwrap(),
        Some(first + 2 * REPEAT_AFTER)
    );
    assert!(retire.sightings.lock().unwrap().contains_key(last));
    assert_eq!(round.host.gate.retired(last), None);
    {
        let conn = round.host.conn.lock().unwrap();
        assert_eq!(state(&conn, last), None);
        assert!(has_tag(&conn, last));
        for chat in &round.chats[..DECISION_CHATS] {
            assert_eq!(state(&conn, chat).as_deref(), Some("deleted"));
        }
        if fail_write {
            conn.execute_batch("DROP TRIGGER temp.fail_second_batch")
                .unwrap();
        }
    }
    *round.host.after_write.lock().unwrap() = None;
    *round.host.imports.lock().unwrap() = Imports::Read(Vec::new());

    retire.wake.notified().await;
    retire.step().await;
    assert_eq!(tokio::time::Instant::now(), first + 2 * REPEAT_AFTER);
    assert_eq!(retire.source.reads(), 3);
    assert_eq!(
        state(&round.host.conn.lock().unwrap(), last).as_deref(),
        Some("deleted")
    );
    assert!(retire.sightings.lock().unwrap().is_empty());
    assert_eq!(*retire.timer.lock().unwrap(), None);
}

#[tokio::test(start_paused = true)]
async fn a_failed_later_batch_retries_on_the_next_timer_round() {
    later_batch_waits_for_the_next_timer_round(true).await;
}

#[tokio::test(start_paused = true)]
async fn a_busy_journal_before_a_later_batch_retries_on_the_next_timer_round() {
    later_batch_waits_for_the_next_timer_round(false).await;
}

#[tokio::test]
async fn another_writer_waits_for_one_batch_not_the_round() {
    let round = Round::new(DECISION_CHATS + 1, &[]);
    let db = round.dir.path().join("context.db");
    let window = Duration::from_secs(10);
    let (begin, ready) = mpsc::channel();
    let (blocked, wait_for_busy) = mpsc::channel();
    let (retry, wait_for_commit) = mpsc::channel();
    let (wrote, wait_for_write) = mpsc::channel();
    let other = std::thread::spawn(move || {
        let conn = Connection::open(db).unwrap();
        conn.busy_timeout(Duration::ZERO).unwrap();
        ready.recv_timeout(window).unwrap();
        let write = || {
            conn.execute(
                "INSERT INTO schema_migrations_meta (key, value) VALUES ('ck_mc_chunk_cursor:other-writer', '1')",
                [],
            )
        };
        assert_eq!(
            write().unwrap_err().sqlite_error_code(),
            Some(ErrorCode::DatabaseBusy)
        );
        blocked.send(()).unwrap();
        wait_for_commit.recv_timeout(window).unwrap();
        assert_eq!(write().unwrap(), 1);
        wrote.send(()).unwrap();
    });
    let commits = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&commits);
    round
        .host
        .conn
        .lock()
        .unwrap()
        .commit_hook(Some(move || {
            if count.fetch_add(1, Ordering::SeqCst) == 0 {
                begin.send(()).unwrap();
                wait_for_busy.recv_timeout(window).unwrap();
            }
            false
        }))
        .unwrap();
    let after = AtomicUsize::new(0);
    let last = round.chats.last().unwrap().clone();
    *round.host.after_write.lock().unwrap() = Some(Box::new(move |host| {
        let current = commits.load(Ordering::SeqCst);
        if current == 0 || current == after.swap(current, Ordering::SeqCst) {
            return;
        }
        if current == 1 {
            retry.send(()).unwrap();
            wait_for_write.recv_timeout(window).unwrap();
            assert_eq!(
                state(&host.conn.lock().unwrap(), &last),
                None,
                "the other writer waited for the whole round"
            );
        }
    }));
    assert!(!round.run().await);
    other.join().unwrap();
    assert_eq!(
        state(
            &round.host.conn.lock().unwrap(),
            round.chats.last().unwrap()
        )
        .as_deref(),
        Some("left_stored")
    );
}

// The delete's own commit walk is separate. Walk just the decision commits
// here, one cut per test so each test stays bounded on slow runners.
async fn decision_cut(cut: usize) {
    let targets = [0, DECISION_CHATS, 2 * DECISION_CHATS];
    let round = Round::new(targets[2] + 1, &targets);
    let listed = round.listing();
    round.observe_writes(move |_, commit| {
        if commit == cut {
            std::panic::panic_any("cut after decision commit");
        }
    });
    let retire = round.retire();
    let due = round.due();
    let stopped = tokio::spawn(async move { retire.delete_round(due).await })
        .await
        .unwrap_err()
        .into_panic();
    assert_eq!(
        stopped.downcast_ref::<&str>(),
        Some(&"cut after decision commit")
    );
    let Round { dir, host, chats } = round;
    {
        let conn = host.conn.lock().unwrap();
        for (i, target) in targets.into_iter().enumerate() {
            assert!(
                has_tag(&conn, &chats[target]),
                "delete wrote before the cut: {i}"
            );
            assert_eq!(
                state(&conn, &chats[target]).as_deref(),
                (i < cut).then_some("deleting"),
                "wrong decisions at cut {cut}"
            );
        }
    }
    drop(host);
    let mut conn = Connection::open(dir.path().join("context.db")).unwrap();
    crate::context_migrations::retire_114::settle(&mut conn).unwrap();
    let reopened = Arc::new(TestHost::new(conn, dir.path()));
    for (chat, _) in rows::closed(&reopened.conn.lock().unwrap()).unwrap() {
        reopened.hold(&chat, Retired::Deleting);
    }
    let restarted = Retire::new(Arc::clone(&listed), Arc::clone(&reopened));
    restarted.resume().await;
    restarted.check().await;
    assert_eq!(listed.reads(), 1);
    {
        let conn = reopened.conn.lock().unwrap();
        for (i, target) in targets.into_iter().enumerate() {
            assert_eq!(
                state(&conn, &chats[target]).as_deref(),
                (i < cut).then_some("deleted")
            );
            assert_eq!(has_tag(&conn, &chats[target]), i >= cut);
        }
    }
    tokio::time::advance(REPEAT_AFTER).await;
    restarted.check().await;
    let conn = reopened.conn.lock().unwrap();
    for target in targets {
        assert_eq!(state(&conn, &chats[target]).as_deref(), Some("deleted"));
        assert!(!has_tag(&conn, &chats[target]));
    }
}

#[tokio::test(start_paused = true)]
async fn decision_commit_walk_cut_after_first_batch() {
    decision_cut(1).await;
}

#[tokio::test(start_paused = true)]
async fn decision_commit_walk_cut_after_second_batch() {
    decision_cut(2).await;
}

#[tokio::test(start_paused = true)]
async fn decision_commit_walk_cut_after_final_batch() {
    decision_cut(3).await;
}
