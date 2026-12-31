use super::*;
use crate::context_db::ContextDb;
use crate::dreamer::engine::Engine;

const START: i64 = 1_800_000_000_000;
const CRON: &str = "0 5 * * *";
const HOLDER: &str = "ck-mc:2147483647";
const DEAD_PID: u32 = i32::MAX as u32;
const CLASSIFY: &str = tasks::classify::KIND;

fn start_run(
    conn: &mut Connection,
    due: &Due,
    kind: &str,
    profile: &str,
    now: i64,
    holder: &str,
) -> rusqlite::Result<i64> {
    super::start_run(conn, due, kind, profile, now, holder, DEAD_PID)
}

fn recover(
    conn: &mut Connection,
    now: i64,
    probe: impl Fn(u32) -> Liveness,
) -> rusqlite::Result<Recovery> {
    super::recover(conn, now, pid_namespace().as_deref(), probe)
}

fn dead(_: u32) -> Liveness {
    Liveness::Gone
}

fn claim(conn: &mut Connection, owner: &OwnerKey, task: &str, kind: &str, now: i64) -> i64 {
    let due = store::schedule_of(conn, owner, task).unwrap().unwrap();
    start_run(conn, &due, kind, "swe", now, HOLDER).unwrap()
}

/// Cut an open cron run after `apply` commits one part, then dispatch by
/// re-planning from the fixture's store, not from its original batches.
pub(in crate::dreamer) fn cut_after_apply(
    db: &ContextDb,
    project: &str,
    task: &str,
    kind: &str,
    apply: impl FnOnce(i64),
) {
    let owner = OwnerKey::project(project);
    let run = db.with_connection(|conn| {
        if store::schedule_of(conn, &owner, task).unwrap().is_none() {
            store::ensure_schedule(conn, &owner, task, CRON, START).unwrap();
        }
        store::due_at(conn, &owner, task, START - 1).unwrap();
        claim(conn, &owner, task, kind, START)
    });
    apply(run);
    Engine::new("new", vec![]).start(db, START);
    assert_eq!(
        db.with_connection(|conn| slot(conn, &owner, task)),
        START + DELAY_MS
    );
}

fn slot(conn: &Connection, owner: &OwnerKey, task: &str) -> i64 {
    store::schedule_of(conn, owner, task)
        .unwrap()
        .unwrap()
        .next_due_at
}

fn due(conn: &Connection, owner: &OwnerKey, task: &str) -> Due {
    store::schedule_of(conn, owner, task).unwrap().unwrap()
}

fn own_app_crash(marked_before_question: bool, sent: bool, restart_twice: bool) {
    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    let owner = OwnerKey::project("local-project");
    db.with_connection(|conn| {
        store::ensure_schedule(conn, &owner, CLASSIFY, CRON, START - 1).unwrap();
        store::due_at(conn, &owner, CLASSIFY, START).unwrap();
        let run = start_own_app(
            conn,
            &due(conn, &owner, CLASSIFY),
            CLASSIFY,
            "swe",
            START,
            (HOLDER, DEAD_PID),
        )
        .unwrap()
        .unwrap();
        if marked_before_question {
            assert!(before_own_app_question(conn, run, HOLDER).unwrap());
        }
        let recovery_at = START + 10;
        let recovered = recover(conn, recovery_at, dead).unwrap();
        assert_eq!(recovered.closed, 1);
        assert!(recovered.retries.is_empty());
        let after = due(conn, &owner, CLASSIFY);
        assert_eq!(after.failures, 0);
        let is_due = !store::due(conn, recovery_at).unwrap().is_empty();
        assert_eq!(is_due, !marked_before_question);
        assert!(usize::from(sent) + usize::from(is_due) <= 1);
        assert!(
            !before_own_app_question(conn, run, HOLDER).unwrap(),
            "a superseded writer cannot send"
        );
        let (outcome, error): (String, String) = conn
            .query_row(
                "SELECT outcome,error FROM dream_task_runs WHERE id=?1",
                [run],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(outcome, "interrupted");
        assert!(error.contains("restarted"));
        if restart_twice {
            assert_eq!(recover(conn, recovery_at + 1, dead).unwrap().closed, 0);
            assert_eq!(due(conn, &owner, CLASSIFY), after);
        }
    });
}

#[test]
fn own_app_nightly_restart_can_retry_only_a_certainly_unsent_slot() {
    own_app_crash(false, false, false);
    own_app_crash(true, false, false);
}

#[test]
fn own_app_nightly_restart_does_not_repeat_an_already_sent_question() {
    own_app_crash(true, true, false);
}

#[test]
fn own_app_nightly_second_restart_leaves_the_next_regular_slot_unchanged() {
    own_app_crash(true, true, true);
}

#[test]
fn personal_guard_a_settled_waiting_slot_cannot_ask_but_a_held_manual_slot_can() {
    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    db.with_connection(|conn| {
        let owner = OwnerKey::project("local-project");
        store::ensure_schedule(conn, &owner, CLASSIFY, CRON, START - 1).unwrap();
        store::due_at(conn, &owner, CLASSIFY, START).unwrap();
        let first = due(conn, &owner, CLASSIFY);
        let waiting = first.clone();
        let start = |slot: &Due| {
            start_own_app(conn, slot, CLASSIFY, "swe", START, (HOLDER, DEAD_PID)).unwrap()
        };
        let run = start(&first).unwrap();
        assert!(before_own_app_question(conn, run, HOLDER).unwrap());
        assert!(store::settle_slot(
            conn,
            &first,
            &store::Settled::Ran { status: "applied" },
            None,
            START
        )
        .unwrap());
        conn.execute(
            "UPDATE dream_task_runs SET ended_at=?1 WHERE id=?2",
            params![START, run],
        )
        .unwrap();
        assert!(
            start(&waiting).is_none(),
            "a second holder could ask about the settled slot"
        );

        let next = due(conn, &owner, CLASSIFY);
        assert!(store::settle_slot(
            conn,
            &next,
            &store::Settled::OwnAppHold {
                reason: "app is closed".into()
            },
            None,
            START
        )
        .unwrap());
        let held = due(conn, &owner, CLASSIFY);
        assert_eq!(held.next_due_at, 0);
        assert!(
            !store::same_slot(conn, &held).unwrap(),
            "there is no timed slot for the manual command"
        );
        let manual = start(&held).expect("a manual command can start a held task");
        assert!(before_own_app_question(conn, manual, HOLDER).unwrap());
    });
}

#[test]
fn restart_allows_only_tasks_with_a_durable_position() {
    let enabled: Vec<_> = crate::dreamer::tasks()
        .iter()
        .map(|task| task.kind())
        .filter(|kind| eligible(kind))
        .collect();
    assert_eq!(
        enabled,
        [
            "classify-memories",
            "compress-cues",
            "maintain-docs",
            "map-memories",
            "reflect-events",
            "verify"
        ]
    );
    assert!(!eligible("a-new-task-kind"));
}

#[test]
fn restart_leaves_an_interrupted_run_with_deleted_input_to_the_next_regular_slot() {
    use crate::attribution::{Attribution, Purpose};
    use cortexkit_role_compaction::read::SessionRef;
    use mc_db::side_chats::{self, Fence, Scope};

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("context.db");
    let db = ContextDb::create_for_tests(&path).unwrap();
    let owner = OwnerKey::project("pj-interrupted-delete");
    let scope = Scope::MemoryOwner {
        level: "project",
        id: &owner.owner_id,
    };
    let (child, fence) = db.with_connection(|conn| {
        store::ensure_schedule(conn, &owner, CLASSIFY, CRON, START).unwrap();
        store::due_at(conn, &owner, CLASSIFY, START).unwrap();
        let run = claim(conn, &owner, CLASSIFY, CLASSIFY, START);
        let name = store::runner_name(conn, &run.to_string()).unwrap();
        (
            SessionRef::new("runner", "mock", format!("mc-dream:{name}.0:0.0")),
            Fence::capture(conn, &[scope]).unwrap(),
        )
    });
    let purpose = Purpose::dream(CLASSIFY, Some(&owner.owner_id));
    assert!(Attribution {
        db: &db,
        purpose: &purpose,
        deletion_fence: Some(&fence)
    }
    .record(&child));
    let now = crate::memory_writes::now_ms();
    db.with_connection(|conn| {
        let tx = conn.transaction().unwrap();
        side_chats::deleted(&tx, &[scope], now).unwrap();
        tx.commit().unwrap();
        let release = side_chats::due(conn, now, 1).unwrap().pop().unwrap();
        assert!(side_chats::settled(conn, &release).unwrap());
    });
    drop(db);
    let mut conn = Connection::open(path).unwrap();
    let recovered = recover(&mut conn, now, dead).unwrap();
    assert!(recovered.retries.is_empty());
    assert_eq!(
        slot(&conn, &owner, CLASSIFY),
        cron::next_due(CRON, now.max(START)).unwrap()
    );
    assert_eq!(side_chats::due(&conn, now, 1).unwrap()[0].chat, child);
}

#[test]
fn restart_two_retries_then_next_cron_starts_a_new_occurrence() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("context.db");
    drop(ContextDb::create_for_tests(&path).unwrap());
    let mut conn = Connection::open(&path).unwrap();
    let owner = OwnerKey::project("pj-a");
    store::ensure_schedule(&conn, &owner, CLASSIFY, CRON, START).unwrap();
    store::due_at(&conn, &owner, CLASSIFY, START).unwrap();
    for (offset, number) in [(0, 1), (DELAY_MS, 2)] {
        claim(&mut conn, &owner, CLASSIFY, CLASSIFY, START + offset);
        let recovery = recover(&mut conn, START + offset, dead).unwrap();
        assert_eq!(recovery.retries[0].number, number);
        assert_eq!(slot(&conn, &owner, CLASSIFY), START + offset + DELAY_MS);
        assert_eq!(
            recover(&mut conn, START + offset + 1, dead).unwrap().closed,
            0
        );
        assert_eq!(slot(&conn, &owner, CLASSIFY), START + offset + DELAY_MS);
        drop(conn);
        conn = Connection::open(&path).unwrap();
    }
    let third = START + 2 * DELAY_MS;
    claim(&mut conn, &owner, CLASSIFY, CLASSIFY, third);
    let recovery = recover(&mut conn, third, dead).unwrap();
    assert!(recovery.retries.is_empty());
    assert_eq!(recovery.limited, [CLASSIFY]);
    let next = cron::next_due(CRON, third).unwrap();
    assert_eq!(slot(&conn, &owner, CLASSIFY), next);
    let fourth = claim(&mut conn, &owner, CLASSIFY, CLASSIFY, next);
    assert_eq!(journal_predecessor(&conn, fourth).unwrap(), Some(None));
    assert_eq!(recover(&mut conn, next, dead).unwrap().retries[0].number, 1);
}

#[test]
fn restart_backward_clock_cannot_rearm_the_limited_occurrence() {
    let mut conn = ContextDb::fresh_in_memory();
    let owner = OwnerKey::project("pj-a");
    let occurrence = cron::next_due(CRON, START).unwrap();
    store::ensure_schedule(&conn, &owner, CLASSIFY, CRON, START).unwrap();
    claim(&mut conn, &owner, CLASSIFY, CLASSIFY, occurrence);
    let set_back = occurrence - 60 * 60_000;
    for (at, number) in [(set_back, 1), (set_back + DELAY_MS, 2)] {
        assert_eq!(
            recover(&mut conn, at, dead).unwrap().retries[0].number,
            number
        );
        claim(&mut conn, &owner, CLASSIFY, CLASSIFY, at + DELAY_MS);
    }
    let third = recover(&mut conn, set_back + 2 * DELAY_MS, dead).unwrap();
    assert_eq!(third.limited, [CLASSIFY]);
    assert_eq!(
        slot(&conn, &owner, CLASSIFY),
        cron::next_due(CRON, occurrence).unwrap()
    );
}

#[test]
fn restart_does_not_release_a_foreign_namespace_lock() {
    let mut conn = ContextDb::fresh_in_memory();
    let owner = OwnerKey::project("pj-a");
    store::ensure_schedule(&conn, &owner, CLASSIFY, CRON, START).unwrap();
    store::due_at(&conn, &owner, CLASSIFY, START).unwrap();
    store::lock(
        &mut conn,
        &owner,
        HOLDER,
        CLASSIFY,
        START,
        START + 1_000_000,
    )
    .unwrap();
    claim(&mut conn, &owner, CLASSIFY, CLASSIFY, START);
    let recovery = super::recover(&mut conn, START, Some("another-namespace"), dead).unwrap();
    assert_eq!(recovery.closed, 1);
    assert_eq!(recovery.retries[0].number, 1);
    assert_eq!(
        store::lock_holder(&conn, &owner, START).unwrap().unwrap().0,
        HOLDER
    );
}

#[test]
fn restart_schedules_unproven_writers_after_the_later_of_lock_end_and_startup_delay() {
    let mut conn = ContextDb::fresh_in_memory();
    for (project, term, expected) in [("long", 1_000_000, 1_005_000), ("short", 1_000, DELAY_MS)] {
        let owner = OwnerKey::project(project);
        store::ensure_schedule(&conn, &owner, CLASSIFY, CRON, START).unwrap();
        store::due_at(&conn, &owner, CLASSIFY, START).unwrap();
        store::lock(&mut conn, &owner, HOLDER, CLASSIFY, START, START + term).unwrap();
        claim(&mut conn, &owner, CLASSIFY, CLASSIFY, START);
        let recovered = super::recover(&mut conn, START, None, dead).unwrap();
        assert_eq!(recovered.retries[0].number, 1);
        let at = slot(&conn, &owner, CLASSIFY);
        assert_eq!(at, START + expected);
        let next_holder = "ck-mc:2147483647:another-instance";
        assert!(store::renew(&conn, &owner, HOLDER, at + 1).unwrap());
        assert!(
            !store::lock(&mut conn, &owner, next_holder, CLASSIFY, at, at + 1_000_000).unwrap()
        );
        assert!(store::lock(
            &mut conn,
            &owner,
            next_holder,
            CLASSIFY,
            at + 1,
            at + 1_000_000
        )
        .unwrap());
        assert!(!store::renew(&conn, &owner, HOLDER, at + 1_000_000).unwrap());
    }
}

#[test]
fn restart_surviving_writer_settles_its_delayed_retry_when_it_finishes() {
    let mut conn = ContextDb::fresh_in_memory();
    for (project, waiting) in [("applied", false), ("waiting", true)] {
        let owner = OwnerKey::project(project);
        store::ensure_schedule(&conn, &owner, CLASSIFY, CRON, START).unwrap();
        store::due_at(&conn, &owner, CLASSIFY, START).unwrap();
        let first = claim(&mut conn, &owner, CLASSIFY, CLASSIFY, START);
        conn.execute(
            "UPDATE dream_task_runs SET input_tokens = 20 WHERE id = ?1",
            [first],
        )
        .unwrap();
        recover(&mut conn, START, dead).unwrap();
        let due = due(&conn, &owner, CLASSIFY);
        let at = due.next_due_at;
        store::lock(&mut conn, &owner, HOLDER, CLASSIFY, at, at + 1_000_000).unwrap();
        let survivor = start_run(&mut conn, &due, CLASSIFY, "swe", at, HOLDER).unwrap();
        super::recover(&mut conn, at + 1, None, dead).unwrap();
        let deferred = slot(&conn, &owner, CLASSIFY);
        assert_eq!(deferred, at + 1_005_000);
        assert_eq!(
            store::resumed_budget(&conn, &due, survivor).unwrap().carry,
            Some((first, 20))
        );
        let finish = at + 2;
        let reset = finish + 60_000;
        let (end, settlement) = if waiting {
            (
                store::RunEnd {
                    outcome: "waiting".into(),
                    input_tokens: 5,
                    batches: vec![serde_json::json!({"wait_until": reset, "resumed_run": first})],
                    ..store::RunEnd::default()
                },
                store::Settled::Waiting {
                    until: reset,
                    reason: "full".into(),
                },
            )
        } else {
            (
                store::RunEnd {
                    outcome: "applied".into(),
                    input_tokens: 5,
                    ..store::RunEnd::default()
                },
                store::Settled::Ran { status: "applied" },
            )
        };
        store::finish_slot(&mut conn, &due, survivor, &end, &settlement, finish, HOLDER).unwrap();
        store::unlock(&conn, &owner, HOLDER).unwrap();
        assert!(journal_predecessor(&conn, survivor).unwrap().is_none());
        assert!(recover(&mut conn, finish + 1, dead)
            .unwrap()
            .retries
            .is_empty());
        if waiting {
            assert_eq!(slot(&conn, &owner, CLASSIFY), reset);
            let next_due = store::schedule_of(&conn, &owner, CLASSIFY)
                .unwrap()
                .unwrap();
            let next = claim(&mut conn, &owner, CLASSIFY, CLASSIFY, reset);
            assert_eq!(
                store::resumed_budget(&conn, &next_due, next).unwrap().carry,
                Some((survivor, 25))
            );
        } else {
            assert_eq!(
                slot(&conn, &owner, CLASSIFY),
                cron::next_due(CRON, finish).unwrap()
            );
        }
    }
}

#[test]
fn restart_stale_writer_cannot_finish_after_its_retry_moved_or_took_the_lock() {
    let mut conn = ContextDb::fresh_in_memory();
    for (project, moved) in [("moved", true), ("new-writer", false)] {
        let owner = OwnerKey::project(project);
        store::ensure_schedule(&conn, &owner, CLASSIFY, CRON, START).unwrap();
        store::due_at(&conn, &owner, CLASSIFY, START).unwrap();
        let due = due(&conn, &owner, CLASSIFY);
        store::lock(
            &mut conn,
            &owner,
            HOLDER,
            CLASSIFY,
            START,
            START + 1_000_000,
        )
        .unwrap();
        let survivor = start_run(&mut conn, &due, CLASSIFY, "swe", START, HOLDER).unwrap();
        super::recover(&mut conn, START, None, dead).unwrap();
        let deferred = slot(&conn, &owner, CLASSIFY);
        let (finish, target, newer) = if moved {
            store::due_at(&conn, &owner, CLASSIFY, deferred + 1).unwrap();
            (START + 1, deferred + 1, None)
        } else {
            let next_holder = "ck-mc:2147483647:another-instance";
            assert!(store::lock(
                &mut conn,
                &owner,
                next_holder,
                CLASSIFY,
                deferred,
                deferred + 1_000_000
            )
            .unwrap());
            let next_due = store::schedule_of(&conn, &owner, CLASSIFY)
                .unwrap()
                .unwrap();
            let next =
                start_run(&mut conn, &next_due, CLASSIFY, "swe", deferred, next_holder).unwrap();
            (deferred + 1, deferred, Some(next))
        };
        store::finish_slot(
            &mut conn,
            &due,
            survivor,
            &store::RunEnd {
                outcome: "applied".into(),
                ..store::RunEnd::default()
            },
            &store::Settled::Ran { status: "applied" },
            finish,
            HOLDER,
        )
        .unwrap();
        assert_eq!(slot(&conn, &owner, CLASSIFY), target);
        let outcome = |run| {
            conn.query_row(
                "SELECT outcome FROM dream_task_runs WHERE id = ?1",
                [run],
                |row| row.get::<_, Option<String>>(0),
            )
            .unwrap()
        };
        assert_eq!(outcome(survivor).as_deref(), Some("interrupted"));
        if let Some(newer) = newer {
            assert_eq!(outcome(newer), None);
        }
    }
}

#[test]
fn restart_adopts_the_waiting_retry_after_an_older_build_closed_its_run() {
    let mut conn = ContextDb::fresh_in_memory();
    let owner = OwnerKey::project("pj-a");
    store::ensure_schedule(&conn, &owner, CLASSIFY, CRON, START).unwrap();
    store::due_at(&conn, &owner, CLASSIFY, START).unwrap();
    let first = claim(&mut conn, &owner, CLASSIFY, CLASSIFY, START);
    conn.execute(
        "UPDATE dream_task_runs SET input_tokens = 20, output_tokens = 5 WHERE id = ?1",
        [first],
    )
    .unwrap();
    recover(&mut conn, START, dead).unwrap();
    let at = START + DELAY_MS;
    let second = claim(&mut conn, &owner, CLASSIFY, CLASSIFY, at);
    conn.execute(
        "UPDATE dream_task_runs SET input_tokens = 2 WHERE id = ?1",
        [second],
    )
    .unwrap();
    assert_eq!(store::close_interrupted(&conn, at + 1).unwrap(), 1);
    let recovered = recover(&mut conn, at + 2, dead).unwrap();
    assert_eq!(recovered.closed, 0);
    assert_eq!(recovered.retries[0].number, 2);
    assert_eq!(slot(&conn, &owner, CLASSIFY), at);
    assert!(recover(&mut conn, at + 3, dead).unwrap().retries.is_empty());
    let third = claim(&mut conn, &owner, CLASSIFY, CLASSIFY, at + 4);
    assert_eq!(
        store::resumed_budget(&conn, &due(&conn, &owner, CLASSIFY), third)
            .unwrap()
            .carry,
        Some((second, 27))
    );
    assert_eq!(
        recover(&mut conn, at + 5, dead).unwrap().limited,
        [CLASSIFY]
    );
}

#[test]
fn restart_second_upgrade_keeps_lineage_when_a_live_process_reuses_the_pid() {
    for (case, liveness, holder, term) in [
        ("alive-held", Liveness::Alive, HOLDER, 1_000),
        ("alive-expired", Liveness::Alive, HOLDER, 1),
        ("alive-foreign", Liveness::Alive, "foreign-holder", 1_000),
        ("unknown-held", Liveness::Unknown, HOLDER, 1_000),
        ("unknown-expired", Liveness::Unknown, HOLDER, 1),
        (
            "unknown-foreign",
            Liveness::Unknown,
            "foreign-holder",
            1_000,
        ),
        ("gone-held", Liveness::Gone, HOLDER, 1_000),
        ("gone-expired", Liveness::Gone, HOLDER, 1),
        ("gone-foreign", Liveness::Gone, "foreign-holder", 1_000),
    ] {
        let mut conn = ContextDb::fresh_in_memory();
        let owner = OwnerKey::project("rollback-pid-reuse");
        store::ensure_schedule(&conn, &owner, CLASSIFY, CRON, START).unwrap();
        store::due_at(&conn, &owner, CLASSIFY, START).unwrap();
        let first = claim(&mut conn, &owner, CLASSIFY, CLASSIFY, START);
        conn.execute(
            "UPDATE dream_task_runs SET input_tokens = 20, output_tokens = 5 WHERE id = ?1",
            [first],
        )
        .unwrap();
        recover(&mut conn, START, dead).unwrap();

        let at = START + DELAY_MS;
        let expires = at + term;
        assert!(store::lock(&mut conn, &owner, holder, CLASSIFY, at, expires).unwrap());
        let second = claim(&mut conn, &owner, CLASSIFY, CLASSIFY, at);
        conn.execute(
            "UPDATE dream_task_runs SET input_tokens = 2, output_tokens = 1 WHERE id = ?1",
            [second],
        )
        .unwrap();
        assert_eq!(store::close_interrupted(&conn, at + 1).unwrap(), 1);

        let recovered = recover(&mut conn, at + 2, |_| liveness).unwrap();
        assert!(recovered.alive.is_empty(), "{case}");
        assert_eq!(recovered.retries.len(), 1, "{case}");
        assert_eq!(recovered.retries[0].number, 2, "{case}");
        let gone = liveness == Liveness::Gone;
        let marked: String = conn
            .query_row(
                "SELECT json_extract(batches_json, '$[0].scheduled_run.disposition')
                   FROM dream_task_runs WHERE id = ?1",
                [second],
                |row| row.get(0),
            )
            .unwrap();
        let expected_mark = if gone {
            "retry_scheduled"
        } else {
            "holder_not_proven_gone"
        };
        assert_eq!(marked, expected_mark, "{case}");
        let stored_holder: Option<String> = conn
            .query_row(
                "SELECT holder FROM dream_locks WHERE level = ?1 AND owner_id = ?2",
                params![owner.level, owner.owner_id],
                |row| row.get(0),
            )
            .optional()
            .unwrap();
        assert_eq!(
            stored_holder.as_deref(),
            (!gone || holder != HOLDER).then_some(holder),
            "{case}"
        );

        let later = recover(&mut conn, at + 3, dead).unwrap();
        assert!(later.retries.is_empty(), "{case}");
        let pending = due(&conn, &owner, CLASSIFY);
        let expected = if !gone && term > 2 && holder == HOLDER {
            expires + LOCK_GRACE_MS
        } else {
            at
        };
        assert_eq!(pending.next_due_at, expected, "{case}");
        assert_eq!(
            pending_retry(&conn, &pending, CLASSIFY).unwrap(),
            Some(second),
            "{case}"
        );
        let dispatch = pending.next_due_at.max(expires);
        assert!(store::lock(
            &mut conn,
            &owner,
            "new-writer",
            CLASSIFY,
            dispatch,
            dispatch + 1_000_000,
        )
        .unwrap());
        let next = claim(&mut conn, &owner, CLASSIFY, CLASSIFY, dispatch);
        assert_eq!(
            store::resumed_budget(&conn, &pending, next).unwrap().carry,
            Some((second, 28)),
            "{case}"
        );
    }
}

#[test]
fn restart_manual_cut_preserves_the_spend_and_two_resume_limit() {
    let mut conn = ContextDb::fresh_in_memory();
    let owner = OwnerKey::project("manual-between-retries");
    store::ensure_schedule(&conn, &owner, CLASSIFY, CRON, START).unwrap();
    store::due_at(&conn, &owner, CLASSIFY, START).unwrap();
    store::lock(
        &mut conn,
        &owner,
        HOLDER,
        CLASSIFY,
        START,
        START + 1_000_000,
    )
    .unwrap();
    let first = claim(&mut conn, &owner, CLASSIFY, CLASSIFY, START);
    checkpoint(&conn, first, HOLDER, 20, 0, START).unwrap();
    assert_eq!(
        recover(&mut conn, START, dead).unwrap().retries[0].number,
        1
    );

    let manual_due = due(&conn, &owner, CLASSIFY);
    assert_eq!(manual_due.next_due_at, START + DELAY_MS);
    let at = START + 1;
    store::lock(&mut conn, &owner, HOLDER, CLASSIFY, at, at + 1_000_000).unwrap();
    let manual = start_manual(
        &mut conn,
        &manual_due,
        CLASSIFY,
        "swe",
        at,
        (HOLDER, DEAD_PID),
        Some(first),
    )
    .unwrap()
    .unwrap();
    assert_eq!(
        store::resumed_budget(&conn, &manual_due, manual)
            .unwrap()
            .carry,
        Some((first, 20))
    );
    checkpoint(&conn, manual, HOLDER, 5, 0, at).unwrap();
    let manual_cut = recover(&mut conn, at + 1, dead).unwrap();
    assert_eq!(manual_cut.closed, 1);
    assert_eq!(manual_cut.retries[0].number, 2);

    let next_due = due(&conn, &owner, CLASSIFY);
    let at = next_due.next_due_at;
    let next = claim(&mut conn, &owner, CLASSIFY, CLASSIFY, at);
    assert_eq!(
        store::resumed_budget(&conn, &next_due, next).unwrap().carry,
        Some((manual, 25))
    );
    let last = recover(&mut conn, at + 1, dead).unwrap();
    assert!(last.retries.is_empty());
    assert_eq!(last.limited, [CLASSIFY]);
    assert_eq!(
        slot(&conn, &owner, CLASSIFY),
        cron::next_due(CRON, at + 1).unwrap()
    );
}

#[test]
fn restart_manual_start_refuses_a_moved_retry_but_does_not_journal_an_ordinary_slot() {
    let mut conn = ContextDb::fresh_in_memory();
    let owner = OwnerKey::project("manual-stale-retry");
    store::ensure_schedule(&conn, &owner, CLASSIFY, CRON, START).unwrap();
    store::due_at(&conn, &owner, CLASSIFY, START).unwrap();
    let writer = (HOLDER, DEAD_PID);
    let ordinary_due = due(&conn, &owner, CLASSIFY);
    let ordinary = start_manual(
        &mut conn,
        &ordinary_due,
        CLASSIFY,
        "swe",
        START,
        writer,
        None,
    )
    .unwrap()
    .unwrap();
    assert_eq!(journal_predecessor(&conn, ordinary).unwrap(), None);

    let first = claim(&mut conn, &owner, CLASSIFY, CLASSIFY, START);
    recover(&mut conn, START, dead).unwrap();
    let pending = due(&conn, &owner, CLASSIFY);
    store::due_at(&conn, &owner, CLASSIFY, pending.next_due_at + 1).unwrap();
    assert_eq!(
        start_manual(
            &mut conn,
            &pending,
            CLASSIFY,
            "swe",
            START + 1,
            writer,
            Some(first)
        )
        .unwrap(),
        None
    );
    assert_eq!(conn.last_insert_rowid(), first);
}

#[test]
fn restart_manual_start_in_an_account_wait_is_not_journaled() {
    let mut conn = ContextDb::fresh_in_memory();
    let owner = OwnerKey::project("manual-account-wait");
    store::ensure_schedule(&conn, &owner, CLASSIFY, CRON, START).unwrap();
    store::due_at(&conn, &owner, CLASSIFY, START).unwrap();
    let first = claim(&mut conn, &owner, CLASSIFY, CLASSIFY, START);
    recover(&mut conn, START, dead).unwrap();

    let retry = due(&conn, &owner, CLASSIFY);
    let at = retry.next_due_at;
    let wait = claim(&mut conn, &owner, CLASSIFY, CLASSIFY, at);
    let reset = at + 1;
    store::finish_slot(
        &mut conn,
        &retry,
        wait,
        &store::RunEnd {
            outcome: "waiting".into(),
            input_tokens: 5,
            batches: vec![serde_json::json!({"wait_until": reset, "resumed_run": first})],
            ..store::RunEnd::default()
        },
        &store::Settled::Waiting {
            until: reset,
            reason: "full".into(),
        },
        at,
        HOLDER,
    )
    .unwrap();

    let waiting_due = due(&conn, &owner, CLASSIFY);
    assert_eq!(waiting_due.next_due_at, reset);
    assert_eq!(pending_retry(&conn, &waiting_due, CLASSIFY).unwrap(), None);
    let manual = start_manual(
        &mut conn,
        &waiting_due,
        CLASSIFY,
        "swe",
        reset,
        (HOLDER, DEAD_PID),
        None,
    )
    .unwrap()
    .unwrap();
    assert_eq!(journal_predecessor(&conn, manual).unwrap(), None);
    let budget = store::resumed_budget(&conn, &waiting_due, manual).unwrap();
    assert!(budget.last_waited);
    assert_eq!(budget.carry, Some((wait, 5)));
}

#[test]
fn restart_requires_the_same_claimed_schedule_even_when_another_slot_is_due() {
    let mut conn = ContextDb::fresh_in_memory();
    let owner = OwnerKey::project("pj-a");
    for (task, change) in [("new-cron", true), ("other-slot", false)] {
        store::ensure_schedule(&conn, &owner, task, CRON, START).unwrap();
        store::due_at(&conn, &owner, task, START - 1).unwrap();
        claim(&mut conn, &owner, task, CLASSIFY, START);
        if change {
            conn.execute(
                "UPDATE dream_schedules SET schedule = '5 5 * * *' WHERE task = ?1",
                [task],
            )
            .unwrap();
        } else {
            store::due_at(&conn, &owner, task, START - 2).unwrap();
        }
    }
    let recovery = recover(&mut conn, START, dead).unwrap();
    assert_eq!(recovery.closed, 2);
    assert!(recovery.retries.is_empty());
    assert_eq!(slot(&conn, &owner, "new-cron"), START - 1);
    assert_eq!(slot(&conn, &owner, "other-slot"), START - 2);
}

#[test]
fn restart_does_not_requeue_an_open_row_superseded_by_a_newer_run() {
    let mut conn = ContextDb::fresh_in_memory();
    let owner = OwnerKey::project("pj-a");
    store::ensure_schedule(&conn, &owner, CLASSIFY, CRON, START).unwrap();
    store::due_at(&conn, &owner, CLASSIFY, START - 1).unwrap();
    claim(&mut conn, &owner, CLASSIFY, CLASSIFY, START);
    let newer = claim(&mut conn, &owner, CLASSIFY, CLASSIFY, START);
    store::finish_run(
        &conn,
        newer,
        &store::RunEnd {
            outcome: "applied".into(),
            ..store::RunEnd::default()
        },
        START,
    )
    .unwrap();
    let recovery = recover(&mut conn, START, dead).unwrap();
    assert_eq!(recovery.closed, 1);
    assert!(recovery.retries.is_empty());
    assert_eq!(slot(&conn, &owner, CLASSIFY), START - 1);
}

#[test]
fn restart_does_not_carry_an_interruption_to_another_due_time() {
    let mut conn = ContextDb::fresh_in_memory();
    let owner = OwnerKey::project("pj-a");
    store::ensure_schedule(&conn, &owner, CLASSIFY, CRON, START).unwrap();
    store::due_at(&conn, &owner, CLASSIFY, START - 1).unwrap();
    claim(&mut conn, &owner, CLASSIFY, CLASSIFY, START);
    recover(&mut conn, START, dead).unwrap();
    let next = START + DELAY_MS + 1;
    store::due_at(&conn, &owner, CLASSIFY, next).unwrap();
    let run = claim(&mut conn, &owner, CLASSIFY, CLASSIFY, next);
    assert_eq!(journal_predecessor(&conn, run).unwrap(), Some(None));
}

#[test]
fn restart_does_not_carry_spend_after_the_schedule_changes_during_planning() {
    let mut conn = ContextDb::fresh_in_memory();
    let owner = OwnerKey::project("pj-a");
    store::ensure_schedule(&conn, &owner, CLASSIFY, CRON, START).unwrap();
    store::due_at(&conn, &owner, CLASSIFY, START - 1).unwrap();
    let first = claim(&mut conn, &owner, CLASSIFY, CLASSIFY, START);
    conn.execute(
        "UPDATE dream_task_runs SET input_tokens = 20 WHERE id = ?1",
        [first],
    )
    .unwrap();
    recover(&mut conn, START, dead).unwrap();
    let retry = due(&conn, &owner, CLASSIFY);
    let run = claim(&mut conn, &owner, CLASSIFY, CLASSIFY, retry.next_due_at);
    assert_eq!(
        store::resumed_budget(&conn, &retry, run).unwrap().carry,
        Some((first, 20))
    );
    store::ensure_schedule(&conn, &owner, CLASSIFY, "5 5 * * *", retry.next_due_at).unwrap();
    assert_eq!(
        store::resumed_budget(&conn, &retry, run).unwrap().carry,
        None
    );
}

#[test]
fn restart_cannot_publish_a_retry_without_closing_the_cut_run() {
    let mut conn = ContextDb::fresh_in_memory();
    let owner = OwnerKey::project("pj-a");
    store::ensure_schedule(&conn, &owner, CLASSIFY, CRON, START).unwrap();
    store::due_at(&conn, &owner, CLASSIFY, START - 1).unwrap();
    store::lock(
        &mut conn,
        &owner,
        HOLDER,
        CLASSIFY,
        START,
        START + 1_000_000,
    )
    .unwrap();
    claim(&mut conn, &owner, CLASSIFY, CLASSIFY, START);
    conn.execute_batch(
        "CREATE TRIGGER reject_interruption BEFORE UPDATE OF outcome ON dream_task_runs
          WHEN NEW.outcome = 'interrupted' BEGIN SELECT RAISE(ABORT, 'cut rejected'); END;",
    )
    .unwrap();
    assert!(recover(&mut conn, START, dead).is_err());
    assert_eq!(slot(&conn, &owner, CLASSIFY), START - 1);
    assert_eq!(
        store::lock_holder(&conn, &owner, START).unwrap().unwrap().0,
        HOLDER
    );
}

#[cfg(unix)]
#[test]
fn restart_releases_only_the_dead_exact_holder_of_the_interrupted_task() {
    let mut conn = ContextDb::fresh_in_memory();
    let cases = [
        ("dead", HOLDER, CLASSIFY, true),
        ("live", HOLDER, CLASSIFY, false),
        ("other-holder", "ck-mc:other", CLASSIFY, true),
        ("other-task", HOLDER, "different-task", true),
    ];
    for (project, locked_by, lock_task, _) in cases {
        let owner = OwnerKey::project(project);
        store::ensure_schedule(&conn, &owner, CLASSIFY, CRON, START).unwrap();
        store::due_at(&conn, &owner, CLASSIFY, START - 1).unwrap();
        store::lock(
            &mut conn,
            &owner,
            locked_by,
            lock_task,
            START,
            START + 1_000_000,
        )
        .unwrap();
        let id = claim(&mut conn, &owner, CLASSIFY, CLASSIFY, START);
        if project == "live" {
            conn.execute("UPDATE dream_task_runs SET batches_json = json_set(batches_json, '$[0].scheduled_run.holder', 'ck-mc:live', '$[0].scheduled_run.pid', 1) WHERE id = ?1", [id]).unwrap();
            conn.execute(
                "UPDATE dream_locks SET holder = 'ck-mc:live' WHERE owner_id = ?1",
                [project],
            )
            .unwrap();
        }
    }
    recover(&mut conn, START, |pid| {
        if pid == 1 {
            Liveness::Alive
        } else {
            Liveness::Gone
        }
    })
    .unwrap();
    for (project, _, _, _) in cases {
        let owner = OwnerKey::project(project);
        assert_eq!(
            store::lock_holder(&conn, &owner, START).unwrap().is_none(),
            project == "dead",
            "{project}"
        );
    }
}

#[cfg(unix)]
#[test]
fn restart_leaves_the_schedule_alone_for_live_writers_even_after_they_die() {
    let mut conn = ContextDb::fresh_in_memory();
    let live_holder = "ck-mc:live:opaque";
    let owner = OwnerKey::project("pj-live");
    store::ensure_schedule(&conn, &owner, CLASSIFY, CRON, START).unwrap();
    store::due_at(&conn, &owner, CLASSIFY, START - 1).unwrap();
    store::lock(
        &mut conn,
        &owner,
        live_holder,
        CLASSIFY,
        START,
        START + 1_000_000,
    )
    .unwrap();
    let due = due(&conn, &owner, CLASSIFY);
    super::start_run(
        &mut conn,
        &due,
        CLASSIFY,
        "swe",
        START,
        live_holder,
        std::process::id(),
    )
    .unwrap();
    let result = recover(&mut conn, START, probe_pid).unwrap();
    assert_eq!(result.closed, 1);
    assert_eq!(result.alive, [CLASSIFY]);
    assert!(result.retries.is_empty());
    assert!(recover(&mut conn, START + 1, dead)
        .unwrap()
        .retries
        .is_empty());
    assert_eq!(slot(&conn, &owner, CLASSIFY), START - 1);
    assert_eq!(
        store::lock_holder(&conn, &owner, START).unwrap().unwrap().0,
        live_holder
    );
}

#[test]
fn restart_frees_the_lock_of_a_gone_process_whatever_task_it_was_taken_for() {
    let here = pid_namespace().unwrap();
    for (case, namespace, liveness, freed) in [
        ("gone", here.as_str(), Liveness::Gone, true),
        ("alive", here.as_str(), Liveness::Alive, false),
        ("unknown", here.as_str(), Liveness::Unknown, false),
        (
            "another namespace",
            "another-namespace",
            Liveness::Gone,
            false,
        ),
    ] {
        let mut conn = ContextDb::fresh_in_memory();
        let owner = OwnerKey::project("pj-a");
        let holder = holder_name(DEAD_PID, 7);
        store::ensure_schedule(&conn, &owner, "verify-broad", CRON, START).unwrap();
        store::due_at(&conn, &owner, "verify-broad", START - 1).unwrap();
        store::lock(
            &mut conn,
            &owner,
            &holder,
            "verify-broad",
            START,
            START + 1_000_000,
        )
        .unwrap();
        store::start_run(&conn, &owner, "verify-broad", "verify-broad", "swe", START).unwrap();
        super::recover(&mut conn, START, Some(namespace), |pid| {
            assert_eq!(pid, DEAD_PID);
            liveness
        })
        .unwrap();
        assert_eq!(
            store::lock_holder(&conn, &owner, START).unwrap().is_none(),
            freed,
            "{case}"
        );
        assert_eq!(slot(&conn, &owner, "verify-broad"), START - 1, "{case}");
    }
}

/// The holder here names no pid namespace, as older builds wrote it, so
/// nothing proves its process gone.
#[test]
fn restart_old_and_excluded_runs_keep_their_base_schedule_and_lock() {
    let mut conn = ContextDb::fresh_in_memory();
    for (project, kind, legacy) in [("old", CLASSIFY, true), ("excluded", "verify-broad", false)] {
        let owner = OwnerKey::project(project);
        store::ensure_schedule(&conn, &owner, kind, CRON, START).unwrap();
        store::due_at(&conn, &owner, kind, START - 1).unwrap();
        store::lock(&mut conn, &owner, HOLDER, kind, START, START + 1_000_000).unwrap();
        let run = if legacy {
            store::start_run(&conn, &owner, kind, kind, "swe", START).unwrap()
        } else {
            claim(&mut conn, &owner, kind, kind, START)
        };
        assert_eq!(journal_predecessor(&conn, run).unwrap(), None);
    }
    let unknown = OwnerKey::project("unknown-to-this-build");
    store::ensure_schedule(&conn, &unknown, "task", CRON, START).unwrap();
    store::due_at(&conn, &unknown, "task", START - 1).unwrap();
    let run = claim(&mut conn, &unknown, "task", CLASSIFY, START);
    // A build with a different allow-list could have written a journal.
    conn.execute(
        "UPDATE dream_task_runs SET kind = 'a-new-task-kind' WHERE id = ?1",
        [run],
    )
    .unwrap();
    let result = recover(&mut conn, START, dead).unwrap();
    assert_eq!(result.closed, 3);
    assert!(result.retries.is_empty());
    assert_eq!(slot(&conn, &unknown, "task"), START - 1);
    for (project, kind) in [("old", CLASSIFY), ("excluded", "verify-broad")] {
        let owner = OwnerKey::project(project);
        assert_eq!(slot(&conn, &owner, kind), START - 1);
        assert_eq!(
            store::lock_holder(&conn, &owner, START).unwrap().unwrap().0,
            HOLDER
        );
    }
}

#[test]
fn restart_keeps_every_finished_outcomes_base_schedule() {
    fn snapshot(conn: &Connection) -> Vec<String> {
        conn.prepare(
            "SELECT json_array(r.outcome, r.ended_at, r.batches_json, r.input_tokens,
                               s.next_due_at, s.last_status, s.last_error, s.failures, s.last_run_at,
                               s.watermark_json)
               FROM dream_task_runs r JOIN dream_schedules s USING (level, owner_id, task)
              ORDER BY r.id",
        ).unwrap().query_map([], |row| row.get(0)).unwrap().collect::<rusqlite::Result<_>>().unwrap()
    }
    let owner = OwnerKey::project("pj-a");
    let seed = || {
        let mut conn = ContextDb::fresh_in_memory();
        for outcome in [
            "waiting",
            "failed",
            "budget_stopped",
            "lease_lost",
            "applied",
            "nothing_to_do",
        ] {
            store::ensure_schedule(&conn, &owner, outcome, CRON, START).unwrap();
            store::due_at(&conn, &owner, outcome, START - 1).unwrap();
            let run = claim(&mut conn, &owner, outcome, CLASSIFY, START);
            store::finish_run(
                &conn,
                run,
                &store::RunEnd {
                    outcome: outcome.into(),
                    input_tokens: 17,
                    batches: vec![serde_json::json!({"model": "p/a"})],
                    ..store::RunEnd::default()
                },
                START,
            )
            .unwrap();
            let end = match outcome {
                "waiting" => store::Settled::Waiting {
                    until: START + 300_000,
                    reason: "full".into(),
                },
                "lease_lost" | "failed" => store::Settled::Failed {
                    error: outcome.into(),
                },
                status => store::Settled::Ran { status },
            };
            store::settle_slot(
                &conn,
                &due(&conn, &owner, outcome),
                &end,
                Some(&serde_json::json!({"cursor": 1})),
                START,
            )
            .unwrap();
        }
        conn
    };
    let base = seed();
    // Closing open rows by itself does not settle a schedule.
    assert_eq!(
        store::close_interrupted(&base, START + DELAY_MS).unwrap(),
        0
    );
    let mut resumed = seed();
    assert_eq!(
        recover(&mut resumed, START + DELAY_MS, dead)
            .unwrap()
            .closed,
        0
    );
    assert_eq!(snapshot(&base), snapshot(&resumed));
}

#[test]
fn restart_counts_interruptions_across_an_account_wait_but_does_not_count_the_wait() {
    let mut conn = ContextDb::fresh_in_memory();
    let owner = OwnerKey::project("pj-a");
    store::ensure_schedule(&conn, &owner, CLASSIFY, CRON, START).unwrap();
    store::due_at(&conn, &owner, CLASSIFY, START).unwrap();
    let first = claim(&mut conn, &owner, CLASSIFY, CLASSIFY, START);
    conn.execute(
        "UPDATE dream_task_runs SET input_tokens = 20 WHERE id = ?1",
        [first],
    )
    .unwrap();
    assert_eq!(
        recover(&mut conn, START, dead).unwrap().retries[0].number,
        1
    );

    let at = START + DELAY_MS;
    let waiting_due = due(&conn, &owner, CLASSIFY);
    let wait = claim(&mut conn, &owner, CLASSIFY, CLASSIFY, at);
    let reset = at + 1;
    let carry = store::resumed_budget(&conn, &waiting_due, wait).unwrap();
    assert_eq!(carry.carry, Some((first, 20)));
    assert!(!carry.last_waited);
    store::finish_run(
        &conn,
        wait,
        &store::RunEnd {
            outcome: "waiting".into(),
            input_tokens: 5,
            batches: vec![serde_json::json!({"wait_until": reset, "resumed_run": first})],
            ..store::RunEnd::default()
        },
        at,
    )
    .unwrap();
    store::settle_slot(
        &conn,
        &waiting_due,
        &store::Settled::Waiting {
            until: reset,
            reason: "full".into(),
        },
        None,
        at,
    )
    .unwrap();
    assert!(recover(&mut conn, reset, dead).unwrap().retries.is_empty());

    let retry = due(&conn, &owner, CLASSIFY);
    let current = claim(&mut conn, &owner, CLASSIFY, CLASSIFY, reset);
    let carry = store::resumed_budget(&conn, &retry, current).unwrap();
    assert_eq!(carry.carry, Some((wait, 25)));
    assert!(carry.last_waited);
    assert_eq!(
        recover(&mut conn, reset, dead).unwrap().retries[0].number,
        2
    );
}

#[test]
fn restart_wait_settlement_cannot_lose_the_spend_lineage() {
    let mut conn = ContextDb::fresh_in_memory();
    let owner = OwnerKey::project("pj-a");
    store::ensure_schedule(&conn, &owner, CLASSIFY, CRON, START).unwrap();
    store::due_at(&conn, &owner, CLASSIFY, START).unwrap();
    let first = claim(&mut conn, &owner, CLASSIFY, CLASSIFY, START);
    conn.execute(
        "UPDATE dream_task_runs SET input_tokens = 20 WHERE id = ?1",
        [first],
    )
    .unwrap();
    recover(&mut conn, START, dead).unwrap();
    let waiting_due = due(&conn, &owner, CLASSIFY);
    let at = waiting_due.next_due_at;
    let wait = claim(&mut conn, &owner, CLASSIFY, CLASSIFY, at);
    let reset = at + 60_000;
    let end = store::RunEnd {
        outcome: "waiting".into(),
        input_tokens: 5,
        batches: vec![serde_json::json!({"wait_until": reset, "resumed_run": first})],
        ..store::RunEnd::default()
    };
    let settlement = store::Settled::Waiting {
        until: reset,
        reason: "full".into(),
    };
    conn.execute_batch(
        "CREATE TRIGGER reject_wait BEFORE UPDATE OF next_due_at ON dream_schedules
          BEGIN SELECT RAISE(ABORT, 'wait settlement rejected'); END;",
    )
    .unwrap();
    assert!(
        store::finish_slot(&mut conn, &waiting_due, wait, &end, &settlement, at, HOLDER).is_err()
    );
    let ended: Option<i64> = conn
        .query_row(
            "SELECT ended_at FROM dream_task_runs WHERE id = ?1",
            [wait],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        ended, None,
        "there must not be a committed wait without its schedule"
    );
    conn.execute_batch("DROP TRIGGER reject_wait;").unwrap();
    store::finish_slot(&mut conn, &waiting_due, wait, &end, &settlement, at, HOLDER).unwrap();
    recover(&mut conn, at + 1, dead).unwrap();
    let next = due(&conn, &owner, CLASSIFY);
    assert_eq!(next.next_due_at, reset);
    let run = claim(&mut conn, &owner, CLASSIFY, CLASSIFY, reset);
    assert_eq!(
        store::resumed_budget(&conn, &next, run).unwrap().carry,
        Some((wait, 25))
    );
}

#[test]
fn restart_once_settlement_cannot_leave_a_committed_run_without_its_record() {
    let mut conn = ContextDb::fresh_in_memory();
    let owner = OwnerKey::project("pj-a");
    let task = tasks::lift_workspace::KIND;
    let run = store::start_run(&conn, &owner, task, task, "swe", START).unwrap();
    let end = store::RunEnd {
        outcome: "applied".into(),
        ..store::RunEnd::default()
    };
    conn.execute_batch(
        "CREATE TRIGGER reject_once BEFORE INSERT ON dream_schedules
          BEGIN SELECT RAISE(ABORT, 'once settlement rejected'); END;",
    )
    .unwrap();
    assert!(store::finish_once(&mut conn, &owner, task, "workspace", run, &end, START).is_err());
    let outcome = || {
        conn.query_row(
            "SELECT outcome FROM dream_task_runs WHERE id = ?1",
            [run],
            |row| row.get::<_, Option<String>>(0),
        )
        .unwrap()
    };
    assert_eq!(outcome(), None);
    conn.execute_batch("DROP TRIGGER reject_once;").unwrap();
    store::finish_once(&mut conn, &owner, task, "workspace", run, &end, START).unwrap();
    assert_eq!(
        conn.query_row(
            "SELECT outcome FROM dream_task_runs WHERE id = ?1",
            [run],
            |row| row.get::<_, String>(0)
        )
        .unwrap(),
        "applied"
    );
    assert_eq!(
        store::once_record(&conn, &owner, task)
            .unwrap()
            .done_for
            .as_deref(),
        Some("workspace")
    );
}

#[test]
fn restart_checkpoints_only_the_current_writer_of_an_open_run() {
    let mut conn = ContextDb::fresh_in_memory();
    let owner = OwnerKey::project("pj-a");
    store::ensure_schedule(&conn, &owner, CLASSIFY, CRON, START).unwrap();
    store::due_at(&conn, &owner, CLASSIFY, START).unwrap();
    let id = claim(&mut conn, &owner, CLASSIFY, CLASSIFY, START);
    let first_expiry = START + 10;
    store::lock(&mut conn, &owner, HOLDER, CLASSIFY, START, first_expiry).unwrap();
    let spent = |conn: &Connection| {
        conn.query_row(
            "SELECT input_tokens FROM dream_task_runs WHERE id = ?1",
            [id],
            |row| row.get::<_, i64>(0),
        )
        .unwrap()
    };
    checkpoint(&conn, id, "other", 100, 0, START).unwrap();
    assert_eq!(spent(&conn), 0);
    checkpoint(&conn, id, HOLDER, 7, 0, START).unwrap();
    assert_eq!(spent(&conn), 7);
    checkpoint(&conn, id, HOLDER, 100, 0, first_expiry).unwrap();
    assert_eq!(spent(&conn), 7);
    store::lock(
        &mut conn,
        &owner,
        HOLDER,
        "different-task",
        first_expiry,
        first_expiry + 10,
    )
    .unwrap();
    checkpoint(&conn, id, HOLDER, 100, 0, first_expiry).unwrap();
    assert_eq!(spent(&conn), 7);
    store::lock(
        &mut conn,
        &owner,
        HOLDER,
        CLASSIFY,
        first_expiry + 10,
        first_expiry + 20,
    )
    .unwrap();
    store::close_interrupted(&conn, first_expiry + 10).unwrap();
    checkpoint(&conn, id, HOLDER, 100, 0, first_expiry + 10).unwrap();
    assert_eq!(spent(&conn), 7);
}
