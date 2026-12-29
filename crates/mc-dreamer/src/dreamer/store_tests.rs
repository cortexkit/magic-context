use chrono::{Local, TimeZone};
use serde_json::json;

use super::*;

#[test]
fn own_app_setup_hold_does_not_schedule_a_timer_or_count_as_a_failure() {
    let hold = Settled::OwnAppHold {
        reason: "not_runnable".into(),
    };
    let settlement = Settlement::of("0 2 * * *", &hold, 1_800_000_000_000);
    assert_eq!(settlement.status, "waiting");
    assert_eq!(settlement.next_due, None);
    assert_eq!(settlement.failures, "failures");
    assert!(!settlement.ran);
}
use crate::context_db::ContextDb;

const HOUR: i64 = 3_600_000;

#[test]
fn a_chat_in_a_started_project_removal_does_not_make_its_project_recent() {
    let conn = ContextDb::fresh_in_memory();
    let now = local(10, 4);
    let project = OwnerKey::project("pj-a");
    ensure_schedule(&conn, &project, "swe:curate", "0 4 * * *", now).unwrap();
    conn.execute(
        "INSERT INTO session_projects(session_id, harness, project_path, updated_at)
         VALUES ('chat-a', 'mock', ?1, ?2)",
        params![project.owner_id, now],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO project_removal_chats(removal_id, computer, session, state)
         VALUES ('removal-a', 'computer-a', 'chat-a', 'started')",
        [],
    )
    .unwrap();

    assert!(recently_used_projects(&conn, now - HOUR)
        .unwrap()
        .is_empty());

    conn.execute(
        "UPDATE project_removal_chats SET state = 'kept' WHERE session = 'chat-a'",
        [],
    )
    .unwrap();
    assert_eq!(
        recently_used_projects(&conn, now - HOUR).unwrap(),
        BTreeSet::from([project.owner_id])
    );
}

#[test]
fn only_successful_task_settlement_with_accepted_model_work_removes_the_restriction() {
    use mc_db::spend_restrictions::{Limit, Record};
    for (outcome, accepted, clears) in [
        ("nothing_to_do", false, false),
        ("nothing_to_do", true, true),
        ("applied", true, true),
        ("waiting", true, false),
        ("failed", true, false),
        ("budget_stopped", true, false),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
        let owner = OwnerKey::project("pj-a");
        let task = "swe:curate";
        let start = local(10, 4);
        let slot = db.with_connection(|conn| {
            ensure_schedule(conn, &owner, task, "0 4 * * *", local(10, 3)).unwrap();
            due(conn, start).unwrap().pop().unwrap()
        });
        let key = slot.spend_work();
        key.save(
            &db,
            &Record {
                limit: Limit {
                    scope: "overall".into(),
                    id: None,
                    period: "day".into(),
                    resets_at_ms: (start + HOUR) as u64,
                    room_nanos: 0,
                },
                asked_at_ms: Some(start),
            },
            start,
        )
        .unwrap();
        let end = RunEnd {
            outcome: outcome.into(),
            batches: if accepted {
                vec![json!({"child": "a-completed-batch"})]
            } else {
                Vec::new()
            },
            ..RunEnd::default()
        };
        let settled = match outcome {
            "waiting" => Settled::Waiting {
                until: start + HOUR,
                reason: "spend_limit".into(),
            },
            "failed" => Settled::Failed {
                error: "model failed".into(),
            },
            status => Settled::Ran { status },
        };
        db.with_connection(|conn| {
            assert!(lock(conn, &owner, "a", task, start, start + HOUR).unwrap());
            let id = start_run(conn, &owner, task, "curate", "test", start).unwrap();
            assert!(finish_slot(conn, &slot, id, &end, &settled, start + 1, "a")
                .unwrap()
                .is_some());
        });
        assert_eq!(
            key.get(&db).unwrap().is_none(),
            clears,
            "{outcome}, accepted={accepted}"
        );
    }
}

#[test]
fn a_finished_one_time_task_removes_its_spending_restriction() {
    use mc_db::spend_restrictions::{Key, Limit, Record};
    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    let owner = OwnerKey::project("pj-a");
    let task = crate::dreamer::tasks::lift_workspace::KIND;
    let start = local(10, 4);
    let key = Key::nightly(&owner.level, &owner.owner_id, task);
    let record = Record {
        limit: Limit {
            scope: "overall".into(),
            id: None,
            period: "day".into(),
            resets_at_ms: (start + HOUR) as u64,
            room_nanos: 0,
        },
        asked_at_ms: Some(start),
    };
    key.save(&db, &record, start).unwrap();
    let end = RunEnd {
        outcome: "applied".into(),
        batches: vec![json!({"child": "a-completed-batch"})],
        ..RunEnd::default()
    };
    db.with_connection(|conn| {
        let run = start_run(conn, &owner, task, task, "test", start).unwrap();
        finish_once(conn, &owner, task, "workspace", run, &end, start).unwrap();
    });
    assert!(key.get(&db).unwrap().is_none());
}

#[test]
fn finishing_after_a_clock_setback_does_not_repeat_the_scheduled_slot() {
    let mut conn = ContextDb::fresh_in_memory();
    let owner = OwnerKey::project("pj-a");
    let task = "swe:curate";
    ensure_schedule(&conn, &owner, task, "0 4 * * *", local(10, 3)).unwrap();
    let start = local(10, 4);
    let slot = due(&conn, start).unwrap().pop().unwrap();
    assert!(lock(&mut conn, &owner, "a", task, start, start + HOUR).unwrap());
    let id = start_run(&conn, &owner, task, "curate", "test", start).unwrap();
    let end = RunEnd {
        outcome: "applied".into(),
        input_tokens: 1000,
        ..RunEnd::default()
    };
    let settled = Settled::Ran { status: "applied" };
    let next = finish_slot(&mut conn, &slot, id, &end, &settled, start - 60_000, "a").unwrap();
    unlock(&conn, &owner, "a").unwrap();
    assert_eq!(next, Some(local(11, 4)));
    assert!(due(&conn, start).unwrap().is_empty());
}

#[test]
fn an_early_manual_run_keeps_the_upcoming_slot() {
    let mut conn = ContextDb::fresh_in_memory();
    let owner = OwnerKey::project("pj-a");
    let task = "swe:curate";
    let early = local(10, 3);
    ensure_schedule(&conn, &owner, task, "0 4 * * *", early).unwrap();
    let slot = schedule_of(&conn, &owner, task).unwrap().unwrap();
    let run = start_run(&conn, &owner, task, "curate", "test", early).unwrap();
    let end = RunEnd {
        outcome: "applied".into(),
        ..RunEnd::default()
    };
    let settled = Settled::Ran { status: "applied" };
    let next =
        finish_early_slot(&mut conn, &slot, run, &end, &settled, early + 60_000, "a").unwrap();
    assert_eq!(next, Some(local(10, 4)));
}

fn local(day: u32, hour: u32) -> i64 {
    Local
        .with_ymd_and_hms(2026, 6, day, hour, 0, 0)
        .single()
        .unwrap()
        .timestamp_millis()
}

fn row(
    conn: &Connection,
    task: &str,
) -> (
    Option<i64>,
    Option<String>,
    Option<String>,
    i64,
    Option<i64>,
) {
    conn.query_row(
        "SELECT next_due_at, last_status, last_error, failures, last_run_at FROM dream_schedules
          WHERE level = 'project' AND owner_id = 'pj-a' AND task = ?1",
        [task],
        |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
            ))
        },
    )
    .unwrap()
}

#[test]
fn the_0_49_dreamer_tables_are_gone_and_the_modules_exist() {
    let conn = ContextDb::fresh_in_memory();
    let tables: Vec<String> = conn
        .prepare("SELECT name FROM sqlite_master WHERE type = 'table' AND name LIKE 'dream%' OR name = 'task_schedule_state' ORDER BY name")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        tables,
        ["dream_locks", "dream_schedules", "dream_task_runs"]
    );
}

#[test]
fn a_schedule_is_due_at_its_next_slot_and_moves_when_its_setting_changes() {
    let conn = ContextDb::fresh_in_memory();
    let owner = OwnerKey::project("pj-a");
    let now = local(10, 1);
    ensure_schedule(&conn, &owner, "swe:classify-memories", "0 6 * * *", now).unwrap();
    assert_eq!(row(&conn, "swe:classify-memories").0, Some(local(10, 6)));
    // The same setting again changes nothing.
    ensure_schedule(
        &conn,
        &owner,
        "swe:classify-memories",
        "0 6 * * *",
        local(10, 5),
    )
    .unwrap();
    assert_eq!(row(&conn, "swe:classify-memories").0, Some(local(10, 6)));
    // An edited setting moves the task to its new next slot.
    ensure_schedule(&conn, &owner, "swe:classify-memories", "0 2 * * *", now).unwrap();
    assert_eq!(row(&conn, "swe:classify-memories").0, Some(local(10, 2)));
    // Switched off: no due time.
    ensure_schedule(&conn, &owner, "swe:classify-memories", "", now).unwrap();
    assert_eq!(row(&conn, "swe:classify-memories").0, None);

    ensure_schedule(&conn, &owner, "swe:curate", "0 4 * * *", now).unwrap();
    assert!(due(&conn, local(10, 3)).unwrap().is_empty());
    let found = due(&conn, local(10, 4)).unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(
        (found[0].task.as_str(), found[0].next_due_at),
        ("swe:curate", local(10, 4))
    );
}

#[test]
fn audit_a_wait_cannot_enable_a_disabled_schedule() {
    let conn = ContextDb::fresh_in_memory();
    let owner = OwnerKey::project("pj-a");
    let task = "swe:classify-memories";
    let now = local(10, 1);
    ensure_schedule(&conn, &owner, task, "0 6 * * *", now).unwrap();
    ensure_schedule(&conn, &owner, task, "", now).unwrap();
    let until = now + HOUR;
    settle(
        &conn,
        &owner,
        task,
        &Settled::Waiting {
            until,
            reason: "concurrency_full".into(),
        },
        None,
        now,
    )
    .unwrap();
    assert_eq!(due(&conn, until).unwrap().len(), 0);
    assert_eq!(row(&conn, task).1.as_deref(), Some("waiting"));
}

#[test]
fn settling_moves_the_due_time_and_counts_only_failures() {
    let conn = ContextDb::fresh_in_memory();
    let owner = OwnerKey::project("pj-a");
    let task = "swe:classify-memories";
    ensure_schedule(&conn, &owner, task, "0 6 * * *", local(10, 1)).unwrap();

    let ran_at = local(10, 6);
    settle(
        &conn,
        &owner,
        task,
        &Settled::Failed {
            error: "boom".into(),
        },
        None,
        ran_at,
    )
    .unwrap();
    settle(
        &conn,
        &owner,
        task,
        &Settled::Failed {
            error: "boom".into(),
        },
        None,
        ran_at,
    )
    .unwrap();
    assert_eq!(
        row(&conn, task),
        (
            Some(local(11, 6)),
            Some("failed".into()),
            Some("boom".into()),
            2,
            Some(ran_at)
        )
    );

    // A wait counts nothing, keeps the last run time, and is due when the
    // wait ends, or at the next slot if that comes first.
    let later = ran_at + HOUR;
    settle(
        &conn,
        &owner,
        task,
        &Settled::Waiting {
            until: later + HOUR,
            reason: "account".into(),
        },
        None,
        later,
    )
    .unwrap();
    assert_eq!(
        row(&conn, task),
        (
            Some(later + HOUR),
            Some("waiting".into()),
            Some("account".into()),
            2,
            Some(ran_at)
        )
    );
    settle(
        &conn,
        &owner,
        task,
        &Settled::Waiting {
            until: later + 48 * HOUR,
            reason: "account".into(),
        },
        None,
        later,
    )
    .unwrap();
    assert_eq!(row(&conn, task).0, Some(local(11, 6)));

    // A run resets the failures and stores the task's resume point.
    settle(
        &conn,
        &owner,
        task,
        &Settled::Ran { status: "applied" },
        Some(&json!({"commit": "abc"})),
        later,
    )
    .unwrap();
    assert_eq!(
        row(&conn, task),
        (
            Some(local(11, 6)),
            Some("applied".into()),
            None,
            0,
            Some(later)
        )
    );
    // Skipping keeps the resume point.
    settle(
        &conn,
        &owner,
        task,
        &Settled::Skipped {
            reason: crate::dreamer::skip::Reason::new(
                crate::dreamer::skip::Kind::FolderMissing,
                "no folder",
            ),
        },
        None,
        later,
    )
    .unwrap();
    assert_eq!(
        due(&conn, local(11, 6)).unwrap()[0].watermark,
        Some(json!({"commit": "abc"}))
    );
}

#[test]
fn an_owner_has_one_writer_until_its_lock_lapses() {
    let mut conn = ContextDb::fresh_in_memory();
    let owner = OwnerKey::project("pj-a");
    let now = 1_000_000;
    assert!(lock(&mut conn, &owner, "one", "swe:curate", now, now + 10).unwrap());
    // Another writer waits; the holder may take it again.
    assert!(!lock(&mut conn, &owner, "two", "swe:verify", now + 5, now + 20).unwrap());
    assert!(lock(&mut conn, &owner, "one", "swe:curate", now + 5, now + 20).unwrap());
    assert!(renew(&conn, &owner, "one", now + 30).unwrap());
    // Lapsed: another writer takes it, and the old holder can't renew.
    assert!(lock(&mut conn, &owner, "two", "swe:verify", now + 31, now + 60).unwrap());
    assert!(!renew(&conn, &owner, "one", now + 90).unwrap());
    // Only the holder releases it.
    unlock(&conn, &owner, "one").unwrap();
    assert!(!lock(&mut conn, &owner, "three", "swe:curate", now + 40, now + 70).unwrap());
    unlock(&conn, &owner, "two").unwrap();
    assert!(lock(&mut conn, &owner, "three", "swe:curate", now + 40, now + 70).unwrap());
    // Another owner is independent.
    assert!(lock(
        &mut conn,
        &OwnerKey::project("pj-b"),
        "one",
        "swe:curate",
        now + 40,
        now + 70
    )
    .unwrap());
}

#[test]
fn a_run_record_holds_its_end_and_a_stopped_process_leaves_none_open() {
    let conn = ContextDb::fresh_in_memory();
    let owner = OwnerKey::project("pj-a");
    let done = start_run(
        &conn,
        &owner,
        "swe:classify-memories",
        "classify-memories",
        "swe",
        10,
    )
    .unwrap();
    let open = start_run(&conn, &owner, "swe:curate", "curate", "swe", 11).unwrap();
    finish_run(
        &conn,
        done,
        &RunEnd {
            outcome: "applied".into(),
            input_tokens: 120,
            output_tokens: 30,
            proposed: 4,
            applied: 3,
            dropped: vec![
                crate::dreamer::dropped::Dropped::unclassified("memory 9 changed"),
                crate::dreamer::dropped::Dropped::unclassified("line 1\n\"line 2\" — café"),
            ],
            batches: vec![json!({"model": "deepseek/deepseek-flash"})],
            ..RunEnd::default()
        },
        20,
    )
    .unwrap();
    assert_eq!(close_interrupted(&conn, 30).unwrap(), 1);
    let rows: Vec<(i64, String, i64, Option<String>)> = conn
        .prepare("SELECT id, outcome, ended_at, dropped_json FROM dream_task_runs ORDER BY id")
        .unwrap()
        .query_map([], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        rows,
        [
            (
                done,
                "applied".into(),
                20,
                Some(r#"["memory 9 changed","line 1\n\"line 2\" — café"]"#.into())
            ),
            (open, "interrupted".into(), 30, None),
        ]
    );
}

#[test]
fn a_second_account_wait_keeps_earlier_spend_but_the_next_cron_slot_does_not() {
    let conn = ContextDb::fresh_in_memory();
    let owner = OwnerKey::project("pj-a");
    let task = "swe:verify";
    ensure_schedule(&conn, &owner, task, "0 6 * * *", local(11, 5)).unwrap();
    let start = |now| start_run(&conn, &owner, task, "verify", "swe", now).unwrap();
    let due_at_now = || schedule_of(&conn, &owner, task).unwrap().unwrap();
    let wait = |run, ended, until, resumed: Option<i64>, input, output| {
        finish_run(
            &conn,
            run,
            &RunEnd {
                outcome: "waiting".into(),
                input_tokens: input,
                output_tokens: output,
                batches: vec![json!({"wait_until": until, "resumed_run": resumed})],
                ..RunEnd::default()
            },
            ended,
        )
        .unwrap();
        settle(
            &conn,
            &owner,
            task,
            &Settled::Waiting {
                until,
                reason: "account wait".into(),
            },
            None,
            ended,
        )
        .unwrap();
    };

    let first = start(local(11, 6));
    wait(first, local(11, 6), local(11, 7), None, 12_000_000, 0);
    let second = start(local(11, 7));
    assert_eq!(
        resumed_budget(&conn, &due_at_now(), second).unwrap().carry,
        Some((first, 12_000_000))
    );
    wait(
        second,
        local(11, 7),
        local(11, 8),
        Some(first),
        3_000_000,
        1_000_000,
    );
    let third = start(local(11, 8));
    assert_eq!(
        resumed_budget(&conn, &due_at_now(), third).unwrap().carry,
        Some((second, 16_000_000))
    );

    wait(
        third,
        local(11, 8),
        local(12, 7),
        Some(second),
        4_000_000,
        0,
    );
    let next_due = due_at_now();
    assert_eq!(next_due.next_due_at, local(12, 6));
    let next_slot = start(next_due.next_due_at);
    assert_eq!(
        resumed_budget(&conn, &next_due, next_slot).unwrap().carry,
        None
    );
}

/// Each lock row, in the order the rows were written: level, owner and
/// holder.
fn locks(conn: &Connection) -> Vec<(String, String, String)> {
    conn.prepare("SELECT level, owner_id, holder FROM dream_locks ORDER BY rowid")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

#[test]
fn several_locks_are_taken_workspace_before_project_all_or_none() {
    let (workspace, project) = (OwnerKey::workspace("ws-a"), OwnerKey::project("pj-a"));
    // Asked for in either order, the workspace's lock comes first.
    assert_eq!(
        lock_order(&[project.clone(), workspace.clone()]),
        [workspace.clone(), project.clone()]
    );
    assert_eq!(
        lock_order(&[
            OwnerKey::project("pj-b"),
            project.clone(),
            OwnerKey::global()
        ]),
        [
            OwnerKey::global(),
            project.clone(),
            OwnerKey::project("pj-b")
        ]
    );

    let mut conn = ContextDb::fresh_in_memory();
    assert!(lock_all(
        &mut conn,
        &[project.clone(), workspace.clone()],
        "this",
        "swe:lift-workspace",
        0,
        100
    )
    .unwrap());
    assert_eq!(
        locks(&conn),
        [
            ("workspace".into(), "ws-a".into(), "this".into()),
            ("project".into(), "pj-a".into(), "this".into()),
        ]
    );
    // Both renew; once another writer takes one after it lapsed, renewing
    // both fails.
    assert!(renew_all(&conn, &[workspace.clone(), project.clone()], "this", 200).unwrap());
    unlock_all(&conn, &[project.clone(), workspace.clone()], "this").unwrap();
    assert!(locks(&conn).is_empty());

    // Another writer holds the project's memories: nothing is taken, not
    // even the workspace's free lock.
    assert!(lock(&mut conn, &project, "other", "swe:curate", 0, 100).unwrap());
    assert!(!lock_all(
        &mut conn,
        &[workspace.clone(), project.clone()],
        "this",
        "swe:lift-workspace",
        0,
        100
    )
    .unwrap());
    assert_eq!(
        locks(&conn),
        [("project".into(), "pj-a".into(), "other".into())]
    );
    assert!(!renew_all(&conn, &[workspace.clone(), project.clone()], "this", 200).unwrap());
    unlock(&conn, &project, "other").unwrap();

    // Another writer holds the workspace's: the same.
    assert!(lock(
        &mut conn,
        &workspace,
        "other",
        "swe:curate-workspace",
        0,
        100
    )
    .unwrap());
    assert!(!lock_all(
        &mut conn,
        &[project.clone(), workspace.clone()],
        "this",
        "swe:lift-workspace",
        0,
        100
    )
    .unwrap());
    assert_eq!(
        locks(&conn),
        [("workspace".into(), "ws-a".into(), "other".into())]
    );
    // A lapsed lock is free to take.
    assert!(lock_all(
        &mut conn,
        &[project.clone(), workspace.clone()],
        "this",
        "swe:lift-workspace",
        100,
        300
    )
    .unwrap());
}

#[test]
fn a_task_made_due_at_a_time_is_due_then_until_it_settles() {
    let conn = ContextDb::fresh_in_memory();
    let owner = OwnerKey::workspace("ws-a");
    let now = local(1, 12);
    ensure_schedule(&conn, &owner, "swe:curate-workspace", "0 4 * * 0", now).unwrap();
    let at = now + HOUR / 2;
    assert!(due_at(&conn, &owner, "swe:curate-workspace", at).unwrap());
    assert_eq!(
        schedule_of(&conn, &owner, "swe:curate-workspace")
            .unwrap()
            .unwrap()
            .next_due_at,
        at
    );
    // Its run settles it back onto the schedule's own slots.
    settle(
        &conn,
        &owner,
        "swe:curate-workspace",
        &Settled::Ran { status: "applied" },
        None,
        at,
    )
    .unwrap();
    assert_eq!(
        schedule_of(&conn, &owner, "swe:curate-workspace")
            .unwrap()
            .unwrap()
            .next_due_at,
        cron::next_due("0 4 * * 0", at).unwrap()
    );
    // A task the settings switch off, or one with no schedule, is not made
    // due.
    ensure_schedule(&conn, &owner, "swe:curate-workspace", "", now).unwrap();
    assert!(!due_at(&conn, &owner, "swe:curate-workspace", at).unwrap());
    assert!(!due_at(&conn, &owner, "swe:other", at).unwrap());
}

const LEASE_ROLE: &str = "dreamer.pj-a";

fn lease_run(conn: &Connection, leases: Option<&str>) -> i64 {
    let run = start_run(
        conn,
        &OwnerKey::project("pj-a"),
        "swe:curate",
        "curate",
        "swe",
        1,
    )
    .unwrap();
    conn.execute(
        "UPDATE dream_task_runs SET leases_json = ?2 WHERE id = ?1",
        params![run, leases],
    )
    .unwrap();
    run
}

/// Reading a run whose leases aren't JSON fails, so the old runs here show
/// whether they were read at all.
#[test]
fn journaling_a_lease_reads_no_run_before_the_newest_that_held_the_role() {
    let mut conn = ContextDb::fresh_in_memory();
    for _ in 0..50 {
        lease_run(&conn, Some("not json"));
    }
    lease_run(&conn, Some(&json!({LEASE_ROLE: 7}).to_string()));
    lease_run(&conn, Some(&json!({"dreamer.pj-b": 40}).to_string()));
    let run = lease_run(&conn, None);

    let refused = journal_leases(&mut conn, run, &[(LEASE_ROLE.into(), 6)]).unwrap();
    assert_eq!(
        refused,
        Err(format!(
            "the journal has seen generation 7 of {LEASE_ROLE}, newer than this run's 6"
        ))
    );
    for gen in [7, 8] {
        journal_leases(&mut conn, run, &[(LEASE_ROLE.into(), gen)])
            .unwrap()
            .unwrap();
    }
    assert_eq!(newest_lease(&conn, LEASE_ROLE).unwrap(), Some((run, 8)));
}

/// A run that stood still while another took its lock wakes up with a newer
/// lease. Its record must not hide behind the later run's.
#[test]
fn a_run_cannot_journal_a_role_a_later_run_already_acts_for() {
    let mut conn = ContextDb::fresh_in_memory();
    let stalled = lease_run(&conn, Some(&json!({LEASE_ROLE: 3}).to_string()));
    let later = lease_run(&conn, None);
    // Until the later run records the role, the earlier one still may.
    for (run, gen) in [(stalled, 4), (later, 4)] {
        journal_leases(&mut conn, run, &[(LEASE_ROLE.into(), gen)])
            .unwrap()
            .unwrap();
    }
    let refused = journal_leases(&mut conn, stalled, &[(LEASE_ROLE.into(), 9)]).unwrap();
    assert_eq!(
        refused,
        Err(format!("a later run already acts for {LEASE_ROLE}"))
    );
    assert_eq!(newest_lease(&conn, LEASE_ROLE).unwrap(), Some((later, 4)));
}

#[test]
fn a_run_after_a_restore_takes_no_name_that_a_runner_may_still_know() {
    let conn = ContextDb::fresh_in_memory();
    let owner = OwnerKey::project("p");
    let start = |at| start_run(&conn, &owner, "swe:verify", "verify", "swe", at).unwrap();
    let name = |id: i64| runner_name(&conn, &id.to_string()).unwrap();
    let lost = start(1_798_516_000_000);
    let lost_name = name(lost);
    assert_eq!(lost_name, name(lost), "a run keeps its name");

    // The backup knows neither the run nor how far the ids had counted.
    conn.execute_batch("DELETE FROM dream_task_runs; DELETE FROM sqlite_sequence")
        .unwrap();
    let next = start(1_798_516_000_001);
    assert_eq!(next, lost);
    assert_ne!(name(next), lost_name);
}
