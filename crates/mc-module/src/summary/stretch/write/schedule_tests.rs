use cortexkit_role_compaction::read::SessionRef;
use rusqlite::params;

use super::*;
use crate::summary::stretch::print::Run;
use crate::summary::validate::ValidatedCompartment;

fn summary(sequence: u64) -> ValidatedCompartment {
    // About 4,500 tokens each: forty of them are far over the 25,000-token
    // budget used when the window is unknown.
    let text = format!(
        "Changed {sequence}: {}",
        "inspected the history and kept the decision. ".repeat(400)
    );
    ValidatedCompartment {
        sequence,
        start_message: (sequence - 1) * 10 + 1,
        end_message: sequence * 10,
        start_message_id: format!("m{}", (sequence - 1) * 10 + 1),
        end_message_id: format!("m{}", sequence * 10),
        // Titles of about a thousand tokens: forty of them do not fit
        // either, so the oldest summaries are not shown at all.
        title: format!(
            "Change {sequence}: {}",
            "a decision about the history ".repeat(170)
        ),
        content: text.clone(),
        importance: Some(1),
        p1: Some(text.clone()),
        p2: Some(text),
        p3: None,
        p4: None,
        episode_type: None,
    }
}

fn stored(db: &ContextDb, owner: &SessionRef) -> Vec<StoredCompartment> {
    db.with_connection(|conn| ContextDb::read_compartments(conn, &owner.harness, &owner.session))
        .unwrap()
}

/// Store one closed stretch over the first `members` summaries, with the
/// fingerprint of their current writer input.
fn seed(db: &ContextDb, owner: &SessionRef, summaries: usize, members: usize) {
    let rows: Vec<_> = (1..=summaries as u64).map(summary).collect();
    db.append_compartments(&owner.harness, &owner.session, &rows, 1)
        .unwrap();
    let input = writer_input(&stored(db, owner)[..members]);
    db.with_connection(|conn| {
        conn.execute(
            "INSERT INTO history_stretches (session_id, harness, stretch_index,
                first_sequence, last_sequence, first_message, last_message,
                members, input_tokens, input_fingerprint, created_at)
             VALUES (?1, ?2, 1, 1, ?3, 1, ?4, ?3, 1, ?5, 1)",
            params![
                owner.session,
                owner.harness,
                members as i64,
                members as i64 * 10,
                fingerprint(&input)
            ],
        )
        .unwrap()
    });
}

/// With an unknown window (a history budget of 0) the writer and the
/// renderer both use the fallback budget, so the writer writes the stretch
/// the renderer will print.
#[test]
fn an_unknown_window_writes_the_run_the_renderer_prints() {
    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    let owner = SessionRef::new("runner", "harness", "unknown-window");
    seed(&db, &owner, 40, 10);
    let summaries = stored(&db, &owner);
    let plan = Plan {
        model: "test/model".into(),
        budget: 0,
        summaries: Summaries::default(),
    };
    let checked = check(&db, &owner, &plan, 1).unwrap();
    let counter = Counter::for_model(Some(&plan.model));
    let stretches =
        crate::summary::stretch::history_stretches(&db, &owner.harness, &owner.session).unwrap();
    let index = Summaries::default();
    let printed = Run::new(
        &stretches,
        &summaries,
        0.0,
        counter,
        index.undated_counts(),
        false,
    )
    .due;
    assert!(!printed.is_empty());
    let Checked::Due { stretch, .. } = checked else {
        panic!("the writer owes the stretch the renderer will print")
    };
    assert_eq!(*stretch, printed[0]);
}

/// A stretch whose summaries changed after it was cut gets no writer input:
/// its text would describe history that is no longer there.
#[test]
fn a_stretch_whose_summaries_changed_has_no_current_input() {
    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    let owner = SessionRef::new("runner", "harness", "changed");
    seed(&db, &owner, 3, 2);
    let stretch = crate::summary::stretch::history_stretches(&db, &owner.harness, &owner.session)
        .unwrap()
        .remove(0);
    let mut summaries = stored(&db, &owner);
    let input = current_input(&stretch, &summaries).expect("the input it was cut from");
    assert_eq!(input, writer_input(&summaries[..2]));
    summaries[1].title = "A rewritten summary".into();
    assert_eq!(current_input(&stretch, &summaries), None);
}

#[test]
fn a_marked_stretch_waits_until_its_history_run_includes_it() {
    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    let owner = SessionRef::new("runner", "harness", "marked");
    seed(&db, &owner, 40, 10);
    cut_history_stretches(&db, &owner.harness, &owner.session, 1).unwrap();
    assert_eq!(crate::summary::mark_stretch_rewrites(&db, 0).unwrap(), 0);
    db.with_connection(|conn| {
        conn.execute(
            "UPDATE history_stretches SET p1='Old text', p4='Old line', next_attempt_at=1",
            [],
        )
        .unwrap();
    });
    let mut plan = Plan {
        model: "test/model".into(),
        budget: 1_000_000,
        summaries: Summaries::default(),
    };
    assert!(matches!(
        check(&db, &owner, &plan, 1).unwrap(),
        Checked::Empty
    ));
    plan.budget = 0;
    assert!(matches!(
        check(&db, &owner, &plan, 1).unwrap(),
        Checked::Due { stretch, .. } if stretch.stretch_index == 1 && stretch.has_text()
    ));
}

#[test]
fn a_newer_epoch_leaves_marked_rows_alone_but_does_not_block_first_writes() {
    first_writes_only(Some("3"));
}

#[test]
fn an_unreadable_epoch_leaves_marked_rows_alone_but_does_not_block_first_writes() {
    first_writes_only(Some("future-format"));
}

#[test]
fn without_startup_admission_a_mark_is_neither_selected_nor_saved() {
    first_writes_only(None);
}

fn first_writes_only(epoch: Option<&str>) {
    use super::super::child::WriteOutcome;
    use super::super::store::commit;

    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    let owner = SessionRef::new("runner", "harness", "older-writer");
    seed(&db, &owner, 40, 10);
    cut_history_stretches(&db, &owner.harness, &owner.session, 1).unwrap();
    db.with_connection(|conn| {
        conn.execute(
            "UPDATE history_stretches SET p1='Old text', p4='Old line', next_attempt_at=1",
            [],
        )
        .unwrap();
        if let Some(epoch) = epoch {
            conn.execute(
                "INSERT INTO context_store_meta VALUES ('stretch_prompt_epoch', ?1)",
                [epoch],
            )
            .unwrap();
        }
    });
    if epoch.is_some() {
        assert_eq!(crate::summary::mark_stretch_rewrites(&db, 2).unwrap(), 0);
    }
    let plan = Plan {
        model: "test/model".into(),
        budget: 0,
        summaries: Summaries::default(),
    };
    let rows =
        || crate::summary::stretch::history_stretches(&db, &owner.harness, &owner.session).unwrap();
    let before = rows();
    assert!(
        matches!(check(&db, &owner, &plan, 2).unwrap(), Checked::Empty),
        "a process without rewrite admission selected a marked text"
    );
    assert!(!commit(
        &db,
        &owner.harness,
        &owner.session,
        &before[0],
        &WriteOutcome::FailedAttempt,
        2
    )
    .unwrap());
    assert_eq!(rows(), before);

    db.with_connection(|conn| {
        conn.execute("UPDATE history_stretches SET p1=NULL, p4=NULL, next_attempt_at=NULL WHERE stretch_index=1", []).unwrap();
    });
    let Checked::Due { stretch, .. } = check(&db, &owner, &plan, 3).unwrap() else {
        panic!("the unwritten row remains eligible");
    };
    assert_eq!(stretch.stretch_index, before[0].stretch_index);
    assert!(commit(
        &db,
        &owner.harness,
        &owner.session,
        &stretch,
        &WriteOutcome::FailedAttempt,
        3
    )
    .unwrap());
}

/// The computer sleeps ten hours: the wall clock moves and tokio's does not.
#[tokio::test(start_paused = true)]
async fn the_clock_counts_the_hours_the_computer_slept() {
    use std::sync::atomic::{AtomicI64, Ordering};
    const START: i64 = 1_800_000_000_000;
    const TEN_HOURS: i64 = 10 * 60 * 60_000;
    let wall = Arc::new(AtomicI64::new(START));
    let read = Arc::clone(&wall);
    let clock = Clock::new(move || read.load(Ordering::SeqCst));
    let within_a_minute = || {
        tokio::time::timeout(
            CLOCK_CHECK + Duration::from_secs(1),
            clock.reach(START + TEN_HOURS),
        )
    };
    assert!(within_a_minute().await.is_err());
    wall.store(START + TEN_HOURS, Ordering::SeqCst);
    assert_eq!(clock.now(), START + TEN_HOURS);
    assert!(within_a_minute().await.is_ok());

    // A wait under way notices it too.
    wall.store(START, Ordering::SeqCst);
    let slept = async {
        tokio::time::sleep(Duration::from_secs(150)).await;
        wall.store(START + TEN_HOURS, Ordering::SeqCst);
    };
    let started = tokio::time::Instant::now();
    tokio::join!(clock.reach(START + TEN_HOURS), slept);
    assert!(started.elapsed() <= Duration::from_secs(150) + CLOCK_CHECK);
}
