use super::super::HistoryStretch;
use super::child::{Text, WriteOutcome};
use super::store::{commit, oldest_owed, save, Saved, Selection};
use crate::context_db::ContextDb;
use rusqlite::params;

fn seed(db: &ContextDb, fingerprint: &str) -> HistoryStretch {
    db.with_connection(|conn| {
        conn.execute(
            "INSERT INTO history_stretches (session_id, harness, stretch_index,
                first_sequence, last_sequence, first_message, last_message,
                members, input_tokens, input_fingerprint, created_at)
             VALUES ('session', 'harness', 1, 1, 2, 11, 22, 2, 42, ?1, 1)",
            params![fingerprint],
        )
        .unwrap();
    });
    row(db)
}

fn row(db: &ContextDb) -> HistoryStretch {
    crate::summary::stretch::history_stretches(db, "harness", "session")
        .unwrap()
        .remove(0)
}

fn written() -> WriteOutcome {
    WriteOutcome::Written(Text {
        forms: [
            Some("Longest".into()),
            Some("Lighter".into()),
            Some("Short".into()),
            Some("Line".into()),
        ],
        form_tokens: [Some(4), Some(3), Some(2), Some(1)],
        model: "provider/model".into(),
        child: None,
    })
}

#[test]
fn a_returned_stretch_cannot_store_text_from_a_deleted_project() {
    use crate::attribution::{Attribution, Purpose};
    use cortexkit_role_compaction::read::SessionRef;
    use mc_db::side_chats::{self, Fence, Scope};
    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    let sent = seed(&db, "original");
    let head = SessionRef::new("runner", "harness", "session");
    let child = SessionRef::new("runner", "harness", "session:mc-summary:stretch");
    let scope = Scope::Project("pj-stretch");
    let fence = db
        .with_connection(|conn| Fence::capture(conn, &[scope]))
        .unwrap();
    let purpose = Purpose::summary(&head, None, Some("pj-stretch"));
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
        assert!(side_chats::settled(conn, &side_chats::due(conn, now, 1).unwrap()[0]).unwrap());
    });
    const DELETED: &str = "Keep the Zephyr pilot account separate.";
    let outcome = WriteOutcome::Written(Text {
        forms: [Some(DELETED.into()), None, None, None],
        form_tokens: [Some(8), None, None, None],
        model: "provider/model".into(),
        child: Some(Box::new(child.clone())),
    });
    assert!(!commit(&db, "harness", "session", &sent, &outcome, now).unwrap());
    assert_eq!(row(&db).forms, sent.forms);
    assert_eq!(row(&db).attempts, sent.attempts);
    assert_eq!(
        db.with_connection(|conn| side_chats::due(conn, now, 1))
            .unwrap()[0]
            .chat,
        child
    );
}

#[test]
fn a_stretch_spend_wait_paces_the_retry_and_only_a_saved_text_clears_the_restriction() {
    use mc_db::spend_restrictions::{Key, Limit, Record};
    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    let sent = seed(&db, "original");
    let key = Key::stretch("harness", "session", sent.stretch_index);
    key.save(
        &db,
        &Record {
            limit: Limit {
                scope: "overall".into(),
                id: None,
                period: "day".into(),
                resets_at_ms: 100_000,
                room_nanos: 0,
            },
            asked_at_ms: None,
        },
        10,
    )
    .unwrap();
    assert!(commit(
        &db,
        "harness",
        "session",
        &sent,
        &WriteOutcome::SpendHold { until_ms: 20 },
        10
    )
    .unwrap());
    let waiting = row(&db);
    assert_eq!(waiting.next_attempt_at, Some(20));
    assert_eq!(waiting.attempts, 0);
    assert!(key.get(&db).unwrap().is_some());
    let stale = HistoryStretch {
        input_fingerprint: "stale".into(),
        ..sent
    };
    assert!(!commit(&db, "harness", "session", &stale, &written(), 20).unwrap());
    assert!(key.get(&db).unwrap().is_some());
    assert!(commit(&db, "harness", "session", &waiting, &written(), 20).unwrap());
    assert!(key.get(&db).unwrap().is_none());
}

#[tokio::test]
async fn payer_stretch_waits_for_setup_or_stays_abandoned_after_restart() {
    for (outcome, resumes) in [
        (WriteOutcome::PayerSetup, true),
        (WriteOutcome::PayerAbandoned, false),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("context.db");
        let db = ContextDb::create_for_tests(&path).unwrap();
        let stretch = seed(&db, "unchanged");
        assert_eq!(
            save(&db, "harness", "session", &stretch, &outcome, 10, 10).unwrap(),
            Saved::FirstWrite
        );
        drop(db);

        let db = std::sync::Arc::new(ContextDb::open(&path).unwrap());
        super::store::read_setup_holds(&db).unwrap();
        assert!(matches!(
            oldest_owed(&[row(&db)], 20, true),
            Selection::Empty
        ));
        super::store::release_payer_setup(&db, "harness", "session", 30).await;
        let stored = [row(&db)];
        assert_eq!(stored[0].attempts, 0);
        assert_eq!(
            matches!(oldest_owed(&stored, 30, true), Selection::Due(_)),
            resumes
        );
    }
}

#[test]
fn a_late_model_answer_cannot_reopen_an_abandoned_write() {
    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    let sent = seed(&db, "original");
    // A permanently abandoned write can exist without printable text.
    // A delayed result must not settle that row.
    db.with_connection(|conn| {
        conn.execute(
            "UPDATE history_stretches SET next_attempt_at = ?1",
            [super::store::PAYER_ABANDONED],
        )
    })
    .unwrap();
    let abandoned = row(&db);
    assert!(!commit(&db, "harness", "session", &sent, &written(), 20).unwrap());
    assert_eq!(row(&db), abandoned);
}

#[test]
fn first_failure_and_first_text_update_pristine_rows_but_a_late_failure_cannot() {
    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    let pristine = seed(&db, "original");
    assert!(commit(
        &db,
        "harness",
        "session",
        &pristine,
        &WriteOutcome::FailedAttempt,
        60
    )
    .unwrap());
    let failed = row(&db);
    assert_eq!(failed.attempts, 1);
    assert_eq!(failed.next_attempt_at, Some(300_060));
    assert!(commit(&db, "harness", "session", &failed, &written(), 300_060).unwrap());
    let text = row(&db);
    assert_eq!(
        text.forms.each_ref().map(|f| f.as_deref()),
        [
            Some("Longest"),
            Some("Lighter"),
            Some("Short"),
            Some("Line")
        ]
    );
    assert_eq!(text.form_tokens, [Some(4), Some(3), Some(2), Some(1)]);
    assert_eq!(text.model.as_deref(), Some("provider/model"));
    assert_eq!(text.written_at, Some(300_060));
    assert_eq!((text.attempts, text.next_attempt_at), (0, None));
    assert!(!commit(
        &db,
        "harness",
        "session",
        &failed,
        &WriteOutcome::FailedAttempt,
        300_061
    )
    .unwrap());
    assert_eq!(row(&db), text);

    let fresh = seed_after_delete(&db, "other");
    assert!(commit(&db, "harness", "session", &fresh, &written(), 500_000).unwrap());
}

fn seed_after_delete(db: &ContextDb, fingerprint: &str) -> HistoryStretch {
    db.with_connection(|conn| conn.execute("DELETE FROM history_stretches", []).unwrap());
    seed(db, fingerprint)
}

#[test]
fn a_recut_only_accepts_the_result_for_identical_input() {
    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    let original = seed(&db, "input-A");
    let recut = seed_after_delete(&db, "input-B");
    for outcome in [written(), WriteOutcome::FailedAttempt] {
        assert!(!commit(&db, "harness", "session", &original, &outcome, 10).unwrap());
        assert_eq!(row(&db), recut);
    }
    seed_after_delete(&db, "input-A");
    assert!(commit(&db, "harness", "session", &original, &written(), 20).unwrap());
    assert!(row(&db).has_text());
}

#[test]
fn no_accepted_send_does_not_charge_an_attempt_and_the_oldest_row_blocks() {
    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    let pristine = seed(&db, "input");
    assert!(commit(
        &db,
        "harness",
        "session",
        &pristine,
        &WriteOutcome::NotAnAttempt,
        20
    )
    .unwrap());
    let oldest = row(&db);
    assert_eq!(
        (oldest.attempts, oldest.next_attempt_at),
        (0, Some(300_020))
    );
    let newer = HistoryStretch {
        stretch_index: 2,
        ..oldest.clone()
    };
    let run = [oldest, newer];
    assert!(matches!(
        oldest_owed(&run, 300_019, true),
        Selection::Wait(300_020)
    ));
    assert!(
        matches!(oldest_owed(&run, 300_020, true), Selection::Due(row) if row.stretch_index == 1)
    );
}

#[test]
fn accepted_failures_keep_retrying_at_the_six_hour_ceiling() {
    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    let mut stretch = seed(&db, "input");
    let mut now = 1;
    for delay in [5, 10, 20, 40, 80, 160, 320, 360, 360, 360] {
        assert!(commit(
            &db,
            "harness",
            "session",
            &stretch,
            &WriteOutcome::FailedAttempt,
            now
        )
        .unwrap());
        stretch = row(&db);
        assert_eq!(stretch.next_attempt_at, Some(now + delay * 60_000));
        now = stretch.next_attempt_at.unwrap();
    }
    assert_eq!(stretch.attempts, 10);
    let run = [stretch];
    assert!(matches!(oldest_owed(&run, now - 1, true), Selection::Wait(at) if at == now));
    assert!(matches!(oldest_owed(&run, now, true), Selection::Due(row) if row.attempts == 10));
}

fn marked(index: i64, at: i64) -> HistoryStretch {
    HistoryStretch {
        stretch_index: index,
        forms: [Some("Long".into()), None, None, Some("Line".into())],
        next_attempt_at: Some(at),
        ..HistoryStretch::default()
    }
}

#[test]
fn an_unwritten_row_and_its_backoff_take_priority_over_a_rewrite() {
    let run = [
        marked(1, 10),
        HistoryStretch {
            stretch_index: 2,
            next_attempt_at: Some(30),
            ..HistoryStretch::default()
        },
    ];
    assert!(matches!(oldest_owed(&run, 29, true), Selection::Wait(30)));
    assert!(matches!(oldest_owed(&run, 30, true), Selection::Due(row) if row.stretch_index == 2));
}

#[test]
fn the_oldest_due_marked_row_is_rewritten_or_the_earliest_deadline_is_waited_for() {
    let run = [
        HistoryStretch {
            next_attempt_at: None,
            ..marked(1, 10)
        },
        marked(2, 30),
        marked(3, 20),
        marked(4, 25),
    ];
    assert!(matches!(oldest_owed(&run, 25, true), Selection::Due(row) if row.stretch_index == 3));
    assert!(matches!(oldest_owed(&run, 19, true), Selection::Wait(20)));
    assert!(matches!(oldest_owed(&run, 30, true), Selection::Due(row) if row.stretch_index == 2));
    assert!(matches!(oldest_owed(&run[..1], 30, true), Selection::Empty));
}

#[test]
fn a_rewrite_gives_up_on_the_sixth_charged_failure_without_erasing_text() {
    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    seed(&db, "input");
    seed_marked(&db, "input");
    assert_eq!(crate::summary::mark_stretch_rewrites(&db, 10).unwrap(), 1);
    let mut expected = row(&db);
    let log = crate::test_log::capture();
    let message = "ck-mc: history stretch rewrite gave up; keeping the old text";
    let mut now = 10;
    for attempts in 1..=5 {
        assert!(commit(
            &db,
            "harness",
            "session",
            &row(&db),
            &WriteOutcome::FailedAttempt,
            now
        )
        .unwrap());
        now += 300_000 << (attempts - 1);
        expected.attempts = attempts;
        expected.next_attempt_at = Some(now);
        assert_eq!(row(&db), expected);
    }
    assert!(commit(
        &db,
        "harness",
        "session",
        &row(&db),
        &WriteOutcome::NotAnAttempt,
        now
    )
    .unwrap());
    now += 300_000;
    expected.next_attempt_at = Some(now);
    assert_eq!(row(&db), expected);
    assert_eq!(log.count(message), 0);

    assert!(commit(
        &db,
        "harness",
        "session",
        &row(&db),
        &WriteOutcome::FailedAttempt,
        now
    )
    .unwrap());
    expected.attempts = 0;
    expected.next_attempt_at = None;
    assert_eq!(row(&db), expected);
    assert!(!commit(
        &db,
        "harness",
        "session",
        &row(&db),
        &WriteOutcome::FailedAttempt,
        now + 1
    )
    .unwrap());
    let logs = log.text();
    assert_eq!(log.count(message), 1, "{logs}");
    let line = logs.lines().find(|line| line.contains(message)).unwrap();
    for field in [
        "WARN",
        "session=session",
        "harness=harness",
        "stretch_index=1",
        "attempts=6",
    ] {
        assert!(line.contains(field), "missing {field}: {line}");
    }
}

mod older_build {
    use super::HistoryStretch;

    // These definitions are copied from the last build before rewrite support.
    pub(super) enum Selection<'a> {
        Empty,
        Wait(i64),
        Due(&'a HistoryStretch),
    }

    pub(crate) fn unwritten(stretch: &HistoryStretch) -> bool {
        !stretch.has_text()
    }

    pub(super) fn oldest_unwritten(run: &[HistoryStretch], now: i64) -> Selection<'_> {
        match run.iter().find(|stretch| unwritten(stretch)) {
            None => Selection::Empty,
            Some(stretch) => match stretch.next_attempt_at {
                Some(at) if at > now => Selection::Wait(at),
                _ => Selection::Due(stretch),
            },
        }
    }
}

#[test]
fn the_older_build_never_selects_or_arms_a_timer_for_a_marked_text() {
    use older_build::{oldest_unwritten, Selection};

    let run = [
        marked(1, 10),
        HistoryStretch {
            stretch_index: 2,
            next_attempt_at: Some(30),
            ..HistoryStretch::default()
        },
    ];
    assert!(matches!(oldest_unwritten(&run[..1], 9), Selection::Empty));
    assert!(matches!(oldest_unwritten(&run[..1], 10), Selection::Empty));
    assert!(matches!(oldest_unwritten(&run, 29), Selection::Wait(30)));
    assert!(matches!(oldest_unwritten(&run, 30), Selection::Due(row) if row.stretch_index == 2));
}

fn seed_marked(db: &ContextDb, input: &str) -> HistoryStretch {
    db.with_connection(|conn| {
        conn.execute(
            "UPDATE history_stretches SET p1='Old long', p2='Old middle',
             p3='Old short', p4='Old line', p1_tokens=7, p2_tokens=6, p3_tokens=5,
             p4_tokens=4, model='old/model', written_at=1, attempts=2, next_attempt_at=10
             WHERE input_fingerprint = ?1",
            [input],
        )
        .unwrap()
    });
    row(db)
}

#[test]
fn a_rewrite_replaces_text_and_retry_state_and_refuses_a_second_result() {
    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    assert_eq!(crate::summary::mark_stretch_rewrites(&db, 0).unwrap(), 0);
    seed(&db, "input");
    let before = seed_marked(&db, "input");
    assert!(commit(&db, "harness", "session", &before, &written(), 10).unwrap());
    let after = row(&db);
    assert_eq!(
        after.forms,
        ["Longest", "Lighter", "Short", "Line"].map(|s| Some(s.into()))
    );
    assert_eq!(after.form_tokens, [Some(4), Some(3), Some(2), Some(1)]);
    assert_eq!(after.model.as_deref(), Some("provider/model"));
    assert_eq!(after.written_at, Some(10));
    assert_eq!((after.attempts, after.next_attempt_at), (0, None));
    for outcome in [
        written(),
        WriteOutcome::FailedAttempt,
        WriteOutcome::NotAnAttempt,
    ] {
        assert!(!commit(&db, "harness", "session", &before, &outcome, 11).unwrap());
        assert_eq!(row(&db), after);
    }
}

#[test]
fn failed_and_undelivered_rewrites_keep_the_old_bytes_and_back_off() {
    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    assert_eq!(crate::summary::mark_stretch_rewrites(&db, 0).unwrap(), 0);
    seed(&db, "input");
    let mut expected = seed_marked(&db, "input");
    assert!(commit(
        &db,
        "harness",
        "session",
        &expected,
        &WriteOutcome::FailedAttempt,
        10
    )
    .unwrap());
    expected.attempts = 3;
    expected.next_attempt_at = Some(20 * 60_000 + 10);
    assert_eq!(row(&db), expected);

    let retry = expected.next_attempt_at.unwrap();
    let undelivered_wait = 40 * 60_000;
    assert_eq!(
        save(
            &db,
            "harness",
            "session",
            &expected,
            &WriteOutcome::NotAnAttempt,
            retry,
            undelivered_wait
        )
        .unwrap(),
        Saved::Rewrite
    );
    expected.next_attempt_at = Some(retry + undelivered_wait);
    assert_eq!(row(&db), expected);
}

#[test]
fn a_marked_recut_does_not_take_a_rewrite_for_different_input() {
    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    assert_eq!(crate::summary::mark_stretch_rewrites(&db, 0).unwrap(), 0);
    seed(&db, "input-A");
    let sent = seed_marked(&db, "input-A");
    seed_after_delete(&db, "input-B");
    let recut = seed_marked(&db, "input-B");
    assert_eq!(sent.first_sequence, recut.first_sequence);
    assert_eq!(sent.last_sequence, recut.last_sequence);
    for outcome in [
        written(),
        WriteOutcome::FailedAttempt,
        WriteOutcome::NotAnAttempt,
    ] {
        assert!(!commit(&db, "harness", "session", &sent, &outcome, 11).unwrap());
        assert_eq!(row(&db), recut);
    }
}
