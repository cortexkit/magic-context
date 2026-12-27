use std::sync::mpsc;
use std::time::Duration;

use sha2::{Digest, Sha256};

use crate::context_db::ContextDb;
use crate::summary::validate::ValidatedCompartment;

use super::cut::cut_with;
use super::{cut_history_stretches, fingerprint, writer_input};

const HARNESS: &str = "opencode";
const SESSION: &str = "cut";

fn row(sequence: u64, body: &str) -> ValidatedCompartment {
    ValidatedCompartment {
        sequence,
        start_message: 10 * sequence,
        end_message: 10 * sequence + 9,
        title: "Title".into(),
        content: "Full form".into(),
        p1: Some("Full form".into()),
        p2: Some(body.into()),
        importance: Some(75),
        start_message_id: String::new(),
        end_message_id: String::new(),
        p3: None,
        p4: None,
        episode_type: None,
    }
}

fn store() -> (tempfile::TempDir, ContextDb) {
    let temp = tempfile::tempdir().unwrap();
    let db = ContextDb::create(&temp.path().join("context.db")).unwrap();
    (temp, db)
}

fn append(db: &ContextDb, rows: &[ValidatedCompartment]) {
    db.append_compartments(HARNESS, SESSION, rows, 1).unwrap();
}

fn cut(db: &ContextDb, target: u64, now: i64) {
    cut_with(db, HARNESS, SESSION, target, now, |s| {
        mc_tokenizer::estimate_tokens(s) as u64
    })
    .unwrap();
}

#[test]
fn stale_discard_does_not_delete_a_recut_row() {
    let (_temp, db) = store();
    append(&db, &[row(1, "Original input"), row(2, "Closer")]);
    cut(&db, 1, 2);
    let stale = crate::summary::stretch::history_stretches(&db, HARNESS, SESSION)
        .unwrap()
        .remove(0);
    db.with_connection(|conn| {
        conn.execute_batch("UPDATE compartments SET p2 = 'New input' WHERE sequence = 1;")
            .unwrap();
    });
    assert!(!stale.matches_input(&db.compartments(HARNESS, SESSION).unwrap()));

    // A concurrent repair lands after the guard has captured the old cut,
    // before it can acquire its write transaction to discard it.
    db.with_connection(|conn| conn.execute_batch("DELETE FROM history_stretches").unwrap());
    cut(&db, 1, 3);
    let recut = crate::summary::stretch::history_stretches(&db, HARNESS, SESSION).unwrap();
    assert_eq!(recut[0].stretch_index, stale.stretch_index);
    assert_ne!(recut[0].input_fingerprint, stale.input_fingerprint);
    assert!(!super::store::discard_stale_history_stretches(&db, HARNESS, SESSION, &stale).unwrap());
    assert_eq!(
        crate::summary::stretch::history_stretches(&db, HARNESS, SESSION).unwrap(),
        recut
    );
}

#[test]
fn stale_discard_rechecks_input_repaired_before_the_delete() {
    let (_temp, db) = store();
    append(&db, &[row(1, "Original input"), row(2, "Closer")]);
    cut(&db, 1, 2);
    db.with_connection(|conn| {
        conn.execute_batch("UPDATE compartments SET p2 = 'Changed input' WHERE sequence = 1;")
            .unwrap();
    });
    let stale = crate::summary::stretch::history_stretches(&db, HARNESS, SESSION)
        .unwrap()
        .remove(0);
    assert!(!stale.matches_input(&db.compartments(HARNESS, SESSION).unwrap()));
    db.with_connection(|conn| {
        conn.execute_batch("UPDATE compartments SET p2 = 'Original input' WHERE sequence = 1;")
            .unwrap();
    });
    assert!(!super::store::discard_stale_history_stretches(&db, HARNESS, SESSION, &stale).unwrap());
    assert_eq!(
        crate::summary::stretch::history_stretches(&db, HARNESS, SESSION).unwrap(),
        [stale]
    );
}

#[test]
fn joined_writer_input_decides_borders_and_saved_counts() {
    let (_temp, db) = store();
    let first = "## 10-19 · importance 75 · Title\nalpha";
    let second = "## 20-29 · importance 75 · Title\nbeta";
    let third = "## 30-39 · importance 75 · Title\ngamma";
    let joined = format!("{first}\n\n{second}");
    let sum = mc_tokenizer::estimate_tokens(first) + mc_tokenizer::estimate_tokens(second);
    let joined_tokens = mc_tokenizer::estimate_tokens(&joined);
    assert!(joined_tokens > sum);
    append(&db, &[row(1, "alpha"), row(2, "beta"), row(3, "gamma")]);
    cut(&db, sum as u64, 2);
    let saved = crate::summary::stretch::history_stretches(&db, HARNESS, SESSION).unwrap();
    assert_eq!(saved.len(), 2);
    for (i, expected) in [first, second].into_iter().enumerate() {
        let n = i as i64 + 1;
        let stretch = &saved[i];
        assert_eq!(stretch.stretch_index, n);
        assert_eq!((stretch.first_sequence, stretch.last_sequence), (n, n));
        assert_eq!(
            (stretch.first_message, stretch.last_message),
            (10 * n, 10 * n + 9)
        );
        assert_eq!(stretch.members, 1);
        assert_eq!(
            stretch.input_tokens,
            mc_tokenizer::estimate_tokens(expected) as u64
        );
        assert_eq!(
            stretch.input_fingerprint,
            format!("{:x}", Sha256::digest(expected))
        );
    }
    assert_eq!(
        writer_input(&db.compartments(HARNESS, SESSION).unwrap()),
        format!("{joined}\n\n{third}")
    );
}

#[test]
fn a_later_move_carries_detached_history_and_the_stretch_over_mapped_rows() {
    use crate::{
        move_in::{inspect_runner_list, move_in, MoveRequest},
        pass::Settings,
        store::Store,
    };
    use serde_json::json;

    let (temp, db) = store();
    let mut summaries = (1..=16)
        .map(|sequence| ValidatedCompartment {
            start_message: 0,
            end_message: 0,
            ..row(sequence, &"Detached text ".repeat(300))
        })
        .collect::<Vec<_>>();
    summaries.extend((1..=3).map(|n| ValidatedCompartment {
        start_message: n,
        end_message: n,
        start_message_id: format!("m{n}"),
        end_message_id: format!("m{n}"),
        ..row(16 + n, "Mapped summary body")
    }));
    db.append_compartments("oh-my-pi", SESSION, &summaries, 1)
        .unwrap();
    cut_with(&db, "oh-my-pi", SESSION, 2, 2, |input| {
        input.matches("## ").count() as u64
    })
    .unwrap();
    let stretches = crate::summary::stretch::history_stretches(&db, "oh-my-pi", SESSION).unwrap();
    assert_eq!(stretches.len(), 1);
    let cut = &stretches[0];
    assert_eq!(
        (cut.first_sequence, cut.last_sequence, cut.members),
        (17, 18, 2)
    );
    assert_eq!((cut.first_message, cut.last_message), (1, 2));

    let request: MoveRequest = serde_json::from_value(json!({
        "session":{"runner":"runner","harness":"pi","session":"moved"},
        "source_harness":"oh-my-pi","source_session":SESSION,"source_runner_entries":true,
        "preset":"head","model":{"provider":"test","model":"test"},
        "context_window":110000,"output_reserve":10000,
        "rules":cortexkit_role_compaction::rules::ProviderRules::new(
            cortexkit_role_compaction::rules::SignedParts::None,
            cortexkit_role_compaction::rules::EditCost::Suffix),
        "now":10,"newest":{"ordinal":4,"mid":"m4","digest":"tip"},
        "messages":(1..=4).map(|n| json!({"entry":n,"source_entry":n,"mid":format!("m{n}")})).collect::<Vec<_>>()
    })).unwrap();
    let state = Store::open(&temp.path().join("sessions.db")).unwrap();
    let report = inspect_runner_list(&db, &state, &request).unwrap();
    assert!(report.details.is_empty(), "{:?}", report.details);
    move_in(db, &state, &Settings::default().into(), &request).unwrap();
    let db = ContextDb::open(&temp.path().join("context.db")).unwrap();
    assert_eq!(
        crate::summary::stretch::history_stretches(&db, "pi", "moved").unwrap(),
        stretches
    );
    let moved = db.compartments("pi", "moved").unwrap();
    assert_eq!(moved.len(), 19);
    assert!(moved[..16]
        .iter()
        .all(|row| row.start_message == 0 && row.end_message == 0));
}

/// A switch to another harness can leave two summaries on the same messages.
/// A border between them puts each in its own stretch, by its sequence.
#[test]
fn a_border_between_summaries_of_the_same_messages_keeps_both() {
    for (start, end) in [(20, 20), (12, 13)] {
        let (_temp, db) = store();
        let at = |sequence, start, end, body| ValidatedCompartment {
            start_message: start,
            end_message: end,
            ..row(sequence, body)
        };
        append(
            &db,
            &[
                at(1, 1, start - 1, "alpha"),
                at(2, start, end, "beta"),
                at(3, start, end, "gamma"),
                at(4, end + 1, end + 9, &"delta ".repeat(40)),
            ],
        );
        let input = |range: std::ops::Range<usize>| {
            writer_input(&db.compartments(HARNESS, SESSION).unwrap()[range])
        };
        // Two summaries fit in a stretch, a third doesn't.
        let target = mc_tokenizer::estimate_tokens(&input(0..2)) as u64;
        cut(&db, target, 2);
        let saved = crate::summary::stretch::history_stretches(&db, HARNESS, SESSION).unwrap();
        let ranges: Vec<_> = saved
            .iter()
            .map(|s| {
                (
                    (s.first_sequence, s.last_sequence),
                    (s.first_message, s.last_message),
                    s.members,
                )
            })
            .collect();
        let (start, end) = (start as i64, end as i64);
        assert_eq!(ranges[0], ((1, 2), (1, end), 2));
        assert_eq!(ranges[1].0 .0, 3);
        assert_eq!(ranges[1].1 .0, start);
        assert_eq!(saved[0].input_fingerprint, fingerprint(&input(0..2)));
        let summaries = db.compartments(HARNESS, SESSION).unwrap();
        assert!(saved
            .iter()
            .all(|stretch| stretch.matches_input(&summaries)));
    }
}

#[test]
fn exact_candidate_and_oversized_summary_close_only_with_lookahead() {
    let (_temp, db) = store();
    let target = mc_tokenizer::estimate_tokens("## 10-19 · importance 75 · Title\nalpha") as u64;
    append(&db, &[row(1, "alpha")]);
    cut(&db, target, 2);
    assert!(
        crate::summary::stretch::history_stretches(&db, HARNESS, SESSION)
            .unwrap()
            .is_empty()
    );
    append(&db, &[row(2, &"oversized ".repeat(300))]);
    cut(&db, target, 3);
    let saved = crate::summary::stretch::history_stretches(&db, HARNESS, SESSION).unwrap();
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0].input_tokens, target);
    assert_eq!(saved[0].created_at, 3);
    db.with_connection(|conn| {
        conn.execute("UPDATE history_stretches SET p4 = 'kept', attempts = 7", [])
            .unwrap();
    });
    let saved = crate::summary::stretch::history_stretches(&db, HARNESS, SESSION).unwrap();
    cut(&db, target, 4);
    assert_eq!(
        crate::summary::stretch::history_stretches(&db, HARNESS, SESSION).unwrap(),
        saved
    );
    append(&db, &[row(3, "tail")]);
    cut(&db, target, 5);
    let extended = crate::summary::stretch::history_stretches(&db, HARNESS, SESSION).unwrap();
    assert_eq!(&extended[..1], &saved);
    assert_eq!(extended.len(), 2);
    assert_eq!(
        (extended[1].first_sequence, extended[1].last_sequence),
        (2, 2)
    );
    assert!(extended[1].input_tokens > target);
}

#[test]
fn the_bundled_target_does_not_close_on_an_empty_summary() {
    let (_temp, db) = store();
    let large = row(1, &"word ".repeat(36_000));
    let empty = ValidatedCompartment {
        title: String::new(),
        content: String::new(),
        p1: None,
        p2: None,
        ..row(2, "")
    };
    append(&db, &[large, empty]);
    cut_history_stretches(&db, HARNESS, SESSION, 2).unwrap();
    assert!(
        crate::summary::stretch::history_stretches(&db, HARNESS, SESSION)
            .unwrap()
            .is_empty()
    );
    append(&db, &[row(3, "closer")]);
    cut_history_stretches(&db, HARNESS, SESSION, 3).unwrap();
    let saved = crate::summary::stretch::history_stretches(&db, HARNESS, SESSION).unwrap();
    assert_eq!(saved.len(), 1);
    assert_eq!(
        (
            saved[0].first_sequence,
            saved[0].last_sequence,
            saved[0].members
        ),
        (1, 1, 1)
    );
    assert!(saved[0].input_tokens > crate::memory_profile::history_settings().target_tokens);
    assert!(!saved[0].has_text());
}

#[test]
fn lighter_input_uses_legacy_renderer_and_skips_no_content() {
    let (_temp, db) = store();
    let flat = format!("  {}z  ", "x".repeat(1200));
    let legacy = ValidatedCompartment {
        content: flat.clone(),
        ..row(1, "not the legacy body")
    };
    let empty = ValidatedCompartment {
        title: String::new(),
        content: String::new(),
        p1: None,
        p2: None,
        ..row(2, "")
    };
    let untiered = ValidatedCompartment {
        content: flat,
        p1: Some(String::new()),
        ..row(3, "not the untiered body")
    };
    append(
        &db,
        &[
            legacy,
            empty,
            untiered,
            row(4, "   <raw>&   "),
            row(5, "tail"),
        ],
    );
    db.with_connection(|conn| {
        conn.execute("UPDATE compartments SET legacy = 1 WHERE sequence = 1", [])
            .unwrap();
        conn.execute("UPDATE compartments SET legacy = 0 WHERE sequence = 3", [])
            .unwrap();
    });
    let truncated = format!("{}…", "x".repeat(1200));
    let expected = format!("## 10-19 · importance 75 · Title\n{truncated}\n\n## 30-39 · importance 75 · Title\n{truncated}\n\n## 40-49 · importance 75 · Title\n<raw>&");
    let rows = db.compartments(HARNESS, SESSION).unwrap();
    assert_eq!(writer_input(&rows[..4]), expected);
    let target = mc_tokenizer::estimate_tokens(&expected) as u64;
    cut(&db, target, 2);
    let saved = crate::summary::stretch::history_stretches(&db, HARNESS, SESSION).unwrap();
    assert_eq!(saved.len(), 1);
    assert_eq!(
        (
            saved[0].first_sequence,
            saved[0].last_sequence,
            saved[0].members
        ),
        (1, 4, 3)
    );
    assert_eq!(saved[0].input_tokens, target);
    assert_eq!(saved[0].input_fingerprint, fingerprint(&expected));
}

#[test]
fn concurrent_append_does_not_wait_for_the_first_cut_to_count() {
    // The full fixture, including a deliberately blocked SQLite append,
    // took 0.77 s on Linux (19.25 s at 25× on Windows Arm). This limit only
    // breaks a hang; success requires the commit before the cutter resumes.
    const HANG_GUARD: Duration = Duration::from_secs(1200);
    let (_temp, db) = store();
    let rows: Vec<_> = (1..=4_000).map(|i| row(i, "generated history")).collect();
    append(&db, &rows);
    let (counting, counting_started) = mpsc::channel();
    let (resume, resumed) = mpsc::channel();
    let (finished, appended) = mpsc::channel();
    std::thread::scope(|scope| {
        let db = &db;
        let cutter = scope.spawn(move || {
            let mut first = true;
            cut_with(db, HARNESS, SESSION, 200, 2, |input| {
                if std::mem::take(&mut first) {
                    counting.send(()).unwrap();
                    resumed.recv().unwrap();
                }
                input.len() as u64
            })
            .unwrap();
        });
        let result = counting_started.recv_timeout(HANG_GUARD).map(|()| {
            scope.spawn(move || {
                let result = db.append_compartments(HARNESS, SESSION, &[row(4_001, "new")], 3);
                let _ = finished.send(result);
            });
            appended.recv_timeout(HANG_GUARD)
        });
        // Release the cutter even on failure, so both threads can be joined.
        let _ = resume.send(());
        result
            .expect("the cutter never entered the counter")
            .expect("append waited for the cutter's counter")
            .expect("append failed while the counter was held");
        cutter.join().unwrap();
    });
    assert_eq!(db.compartments(HARNESS, SESSION).unwrap().len(), 4_001);
}

#[test]
fn changed_member_and_deleted_or_smaller_closer_stop_stale_cut() {
    for change in ["member", "deleted", "smaller", "revert"] {
        let (_temp, db) = store();
        append(&db, &[row(1, "alpha"), row(2, &"large ".repeat(100))]);
        let mut first = true;
        cut_with(&db, HARNESS, SESSION, 120, 2, |input| {
            if std::mem::take(&mut first) {
                match change {
                    "member" => db.with_connection(|conn| {
                        conn.execute(
                            "UPDATE compartments SET p2 = 'changed' WHERE sequence = 1",
                            [],
                        )
                        .unwrap();
                    }),
                    "deleted" => db.with_connection(|conn| {
                        conn.execute("DELETE FROM compartments WHERE sequence = 2", [])
                            .unwrap();
                    }),
                    "smaller" => db.with_connection(|conn| {
                        conn.execute(
                            "UPDATE compartments SET p2 = 'small' WHERE sequence = 2",
                            [],
                        )
                        .unwrap();
                    }),
                    "revert" => db.delete_compartments_from(HARNESS, SESSION, 1).unwrap(),
                    _ => unreachable!(),
                }
            }
            input.len() as u64
        })
        .unwrap();
        assert!(
            crate::summary::stretch::history_stretches(&db, HARNESS, SESSION)
                .unwrap()
                .is_empty(),
            "{change}"
        );
        match change {
            "deleted" => append(&db, &[row(2, &"new closer ".repeat(100))]),
            "smaller" => append(&db, &[row(3, &"new closer ".repeat(100))]),
            "revert" => append(
                &db,
                &[row(1, "new member"), row(2, &"new closer ".repeat(100))],
            ),
            _ => {}
        }
        cut_with(&db, HARNESS, SESSION, 120, 3, |input| input.len() as u64).unwrap();
        let stretches = crate::summary::stretch::history_stretches(&db, HARNESS, SESSION).unwrap();
        assert_eq!(stretches.len(), 1, "{change}");
        let members = if change == "smaller" { 2 } else { 1 };
        let rows = db.compartments(HARNESS, SESSION).unwrap();
        assert_eq!(
            (stretches[0].first_sequence, stretches[0].last_sequence),
            (1, members as i64)
        );
        assert_eq!(
            stretches[0].input_fingerprint,
            fingerprint(&writer_input(&rows[..members]))
        );
    }
}

#[test]
fn cut_stops_if_another_cutter_advanced_the_stored_border() {
    let (_temp, db) = store();
    append(&db, &[row(1, "alpha"), row(2, "beta"), row(3, "gamma")]);
    let mut first = true;
    cut_with(&db, HARNESS, SESSION, 50, 2, |input| {
        if std::mem::take(&mut first) {
            cut_with(&db, HARNESS, SESSION, 100, 3, |input| input.len() as u64).unwrap();
        }
        input.len() as u64
    })
    .unwrap();
    let saved = crate::summary::stretch::history_stretches(&db, HARNESS, SESSION).unwrap();
    assert_eq!(saved.len(), 1);
    assert_eq!(
        (
            saved[0].first_sequence,
            saved[0].last_sequence,
            saved[0].created_at
        ),
        (1, 2, 3)
    );
}

#[test]
fn fingerprint_guard_deletes_only_the_mismatching_suffix_and_recut_works() {
    let (_temp, db) = store();
    append(&db, &(1..=5).map(|i| row(i, "body")).collect::<Vec<_>>());
    let target = 16;
    cut(&db, target, 2);
    let old = crate::summary::stretch::history_stretches(&db, HARNESS, SESSION).unwrap();
    assert_eq!(old.len(), 4);
    assert!(
        !crate::summary::stretch::guard_history_stretch_fingerprints(&db, HARNESS, SESSION)
            .unwrap()
    );
    db.with_connection(|conn| {
        conn.execute(
            "UPDATE compartments SET p2 = 'revised' WHERE sequence = 2",
            [],
        )
        .unwrap();
        // A write SQL statement accepts this value, but the summary reader cannot decode it.
        conn.execute(
            "UPDATE compartments SET title = x'ff' WHERE sequence = 4",
            [],
        )
        .unwrap();
    });
    assert!(
        crate::summary::stretch::guard_history_stretch_fingerprints(&db, HARNESS, SESSION).is_err()
    );
    assert_eq!(
        crate::summary::stretch::history_stretches(&db, HARNESS, SESSION).unwrap(),
        old
    );
    db.with_connection(|conn| {
        conn.execute(
            "UPDATE compartments SET title = 'Title' WHERE sequence = 4",
            [],
        )
        .unwrap();
    });
    assert!(
        crate::summary::stretch::guard_history_stretch_fingerprints(&db, HARNESS, SESSION).unwrap()
    );
    assert_eq!(
        crate::summary::stretch::history_stretches(&db, HARNESS, SESSION).unwrap(),
        &old[..1]
    );
    cut(&db, target, 3);
    let new = crate::summary::stretch::history_stretches(&db, HARNESS, SESSION).unwrap();
    assert_eq!(new.len(), 4);
    assert_eq!(new[0], old[0]);
    assert_ne!(new[1].input_fingerprint, old[1].input_fingerprint);
    assert_eq!(new[2].input_fingerprint, old[2].input_fingerprint);
    assert_eq!(new[2].created_at, 3);
    assert!(
        !crate::summary::stretch::guard_history_stretch_fingerprints(&db, HARNESS, SESSION)
            .unwrap()
    );
}
