use super::super::HistoryStretch;
use super::child::{Text, WriteOutcome};
use super::store::{commit, oldest_unwritten, Selection};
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
    db.history_stretches("harness", "session")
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
    })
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
        oldest_unwritten(&run, 300_019),
        Selection::Wait(300_020)
    ));
    assert!(
        matches!(oldest_unwritten(&run, 300_020), Selection::Due(row) if row.stretch_index == 1)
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
    assert!(matches!(oldest_unwritten(&run, now - 1), Selection::Wait(at) if at == now));
    assert!(matches!(oldest_unwritten(&run, now), Selection::Due(row) if row.attempts == 10));
}
