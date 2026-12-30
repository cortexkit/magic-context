use cortexkit_role_compaction::read::SessionRef;
use rusqlite::params;

use super::*;
use crate::summary::stretch::print::Run;
use crate::summary::validate::ValidatedCompartment;

#[test]
fn a_fold_can_print_later_stretches_after_a_lost_first_write() {
    use super::super::child::{Text, WriteOutcome};
    use super::super::store::commit;
    use crate::summary::render::HistoryCounts;
    use crate::summary::stretch::{history_stretches, print::render_fold};

    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    let owner = SessionRef::new("runner", "harness", "long");
    let rows: Vec<_> = (1..=2000)
        .map(|i| ValidatedCompartment {
            sequence: i,
            start_message: (i - 1) * 100 + 1,
            end_message: i * 100,
            start_message_id: format!("m{}", (i - 1) * 100 + 1),
            end_message_id: format!("m{}", i * 100),
            title: format!("Change {i}: indexing a new batch of documents"),
            content: "The worker indexed the batch and saved it. ".repeat(36),
            importance: Some(1),
            p1: Some("The worker indexed the batch and saved it. ".repeat(36)),
            p2: Some("The worker indexed the batch. ".repeat(24)),
            p3: Some("Indexing succeeded. ".repeat(8)),
            p4: Some("Indexed the batch.".into()),
            episode_type: None,
        })
        .collect();
    db.append_compartments(&owner.harness, &owner.session, &rows, 1)
        .unwrap();
    let plan = Plan {
        model: "test/model".into(),
        budget: 25000,
        summaries: Summaries::default(),
    };
    let mut writes = 0;
    while let Checked::Due { stretch, .. } = check(&db, &owner, &plan, 1).unwrap() {
        writes += 1;
        assert!(writes < 100);
        let outcome = if writes == 1 {
            assert_eq!(stretch.stretch_index, 1);
            WriteOutcome::PayerAbandoned
        } else {
            assert_ne!(stretch.stretch_index, 1, "never repeat the abandoned write");
            WriteOutcome::Written(Text {
                forms: [
                    Some("The worker indexed several batches in order.".into()),
                    None,
                    None,
                    Some("Indexing succeeded.".into()),
                ],
                form_tokens: [Some(10), None, None, Some(4)],
                model: "test/model".into(),
                child: None,
            })
        };
        assert!(commit(&db, &owner.harness, &owner.session, &stretch, &outcome, 1).unwrap());
    }
    assert!(writes > 1, "the fixture owes later stretches");
    let cuts = history_stretches(&db, &owner.harness, &owner.session).unwrap();
    let summaries = stored(&db, &owner);
    let counter = Counter::for_model(Some(&plan.model));
    let run = Run::new(
        &cuts,
        &summaries,
        plan.budget as f64,
        counter,
        plan.summaries.undated_counts(),
        false,
    )
    .checked(&summaries);
    let history = render_fold(&summaries, counter, &HistoryCounts::default(), run);
    assert!(
        history.printed_stretches.len() > 1,
        "the fold can print past the abandoned write"
    );
    assert!(history
        .block
        .contains("These summaries were not summarized again."));
    assert!(history.block.contains("1970-01-01"));
}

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

#[test]
fn losing_the_payer_after_a_summary_edit_does_not_save_replacement_titles_on_the_old_cut() {
    use super::super::{
        child::WriteOutcome,
        store::{commit, PAYER_ABANDONED},
    };
    use crate::summary::stretch::history_stretches;

    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    let owner = SessionRef::new("runner", "harness", "edited");
    seed(&db, &owner, 4, 2);
    let sent = history_stretches(&db, &owner.harness, &owner.session)
        .unwrap()
        .remove(0);
    db.with_connection(|conn| {
        conn.execute(
            "UPDATE compartments SET title = 'New title' WHERE sequence = 1",
            [],
        )
    })
    .unwrap();

    assert!(commit(
        &db,
        &owner.harness,
        &owner.session,
        &sent,
        &WriteOutcome::PayerAbandoned,
        2
    )
    .unwrap());
    let saved = history_stretches(&db, &owner.harness, &owner.session)
        .unwrap()
        .remove(0);
    assert_eq!(saved.next_attempt_at, Some(PAYER_ABANDONED));
    assert!(!saved.has_text());
}

#[test]
fn startup_fills_legacy_abandonment_once_and_an_input_edit_replaces_it() {
    use super::super::store::{oldest_owed, Selection, PAYER_ABANDONED};
    use crate::summary::stretch::{history_stretches, mark_stretch_rewrites};

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("context.db");
    let db = ContextDb::create_for_tests(&path).unwrap();
    let owner = SessionRef::new("runner", "harness", "legacy");
    seed(&db, &owner, 4, 2);
    db.with_connection(|conn| {
        conn.execute(
            "UPDATE history_stretches SET next_attempt_at = ?1",
            [PAYER_ABANDONED],
        )
    })
    .unwrap();
    let cuts = history_stretches(&db, &owner.harness, &owner.session).unwrap();
    let mut with_gap = cuts.clone();
    with_gap.push(HistoryStretch::default());
    assert!(matches!(oldest_owed(&with_gap, 2, true), Selection::Empty));

    mark_stretch_rewrites(&db, 2).unwrap();
    let saved = history_stretches(&db, &owner.harness, &owner.session).unwrap();
    assert!(saved[0].has_text());
    assert_eq!(saved[0].model.as_deref(), Some(super::super::local::SOURCE));
    assert_eq!(saved[0].written_at, Some(2));
    assert!(matches!(oldest_owed(&saved, 3, true), Selection::Empty));
    drop(db);

    let db = ContextDb::open(&path).unwrap();
    mark_stretch_rewrites(&db, 3).unwrap();
    assert_eq!(
        history_stretches(&db, &owner.harness, &owner.session).unwrap(),
        saved
    );
    db.with_connection(|conn| {
        conn.execute(
            "UPDATE compartments SET title = 'Replacement' WHERE sequence = 1",
            [],
        )
    })
    .unwrap();
    crate::summary::stretch::guard_history_stretch_fingerprints(
        &db,
        &owner.harness,
        &owner.session,
    )
    .unwrap();
    assert!(history_stretches(&db, &owner.harness, &owner.session)
        .unwrap()
        .is_empty());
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
