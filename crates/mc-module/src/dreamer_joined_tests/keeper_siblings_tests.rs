use super::keeper_proposals_tests::{call_memory, Fixture, PROJECT};
use crate::memory_writes::person;
use mc_dreamer::dreamer::tasks::keeper::proposals::{accept_call, keep_call, tests::proposed_by};
use rusqlite::params;
use serde_json::json;

const TARGET: i64 = 1;
const PLAIN: i64 = 2;
const WITH_TEXT: i64 = 3;
fn memories() -> Fixture {
    let f = Fixture::new();
    f.memory(TARGET, "swe:architecture", "The cache lives in memory.");
    f.memory(PLAIN, "swe:architecture", "The cache is in memory.");
    f.memory(WITH_TEXT, "swe:architecture", "The cache holds 40 rows.");
    f
}

fn rewrite(f: &Fixture, text: &str) -> i64 {
    f.proposal(TARGET, "rewrite", json!({ "new_text": text }), &[])
}

fn merge(f: &Fixture, source: i64, text: Option<&str>) -> i64 {
    let mut fields = json!({ "into": TARGET });
    if let Some(text) = text {
        fields["new_text"] = json!(text);
    }
    f.proposal(source, "merge", fields, &[])
}

fn accept(f: &mut Fixture, memory: i64, number: i64) -> Result<String, String> {
    call_memory(f, accept_call(memory, number)).map(|reply| reply.text)
}

const ORDERS: [[usize; 3]; 6] = [
    [0, 1, 2],
    [0, 2, 1],
    [1, 0, 2],
    [1, 2, 0],
    [2, 0, 1],
    [2, 1, 0],
];

fn assert_all_merged(f: &Fixture, numbers: &[(i64, i64)]) {
    for (_, number) in numbers {
        assert_eq!(f.status(*number), "accepted");
    }
    for source in [PLAIN, WITH_TEXT] {
        assert_eq!(f.row(source).status, "archived");
        assert_eq!(f.row(source).superseded_by_memory_id, Some(TARGET));
    }
    assert_eq!(f.row(TARGET).status, "active");
    assert_eq!(f.row(TARGET).merged_from.as_deref(), Some("[2,3]"));
    assert_eq!(f.row(TARGET).revision, 4);
}

#[test]
fn one_runs_rewrite_and_merges_into_a_memory_can_be_accepted_in_any_order() {
    for order in ORDERS {
        let mut f = memories();
        proposed_by(&f, "night", &[TARGET, PLAIN, WITH_TEXT]);
        let numbers = [
            (TARGET, rewrite(&f, "The cache is a table on disk.")),
            (PLAIN, merge(&f, PLAIN, None)),
            (WITH_TEXT, merge(&f, WITH_TEXT, None)),
        ];
        for index in order {
            let (memory, number) = numbers[index];
            accept(&mut f, memory, number).unwrap_or_else(|error| panic!("{order:?}: {error}"));
            // An accepted proposal cannot be accepted again, and that try
            // leaves the others as they are.
            let again = accept(&mut f, memory, number).unwrap_err();
            assert!(
                again.contains("is not the open proposal")
                    || again.contains("is not an active, unprotected"),
                "{again}"
            );
        }
        assert_all_merged(&f, &numbers);
        assert_eq!(f.row(TARGET).content, "The cache is a table on disk.");
    }
}

#[test]
fn a_text_written_for_the_earlier_text_is_accepted_only_with_both_parts() {
    let both = "The cache is a table on disk and holds 40 rows.";
    for order in ORDERS {
        let mut f = memories();
        proposed_by(&f, "night", &[TARGET, PLAIN, WITH_TEXT]);
        let numbers = [
            (TARGET, rewrite(&f, "The cache is a table on disk.")),
            (PLAIN, merge(&f, PLAIN, None)),
            (
                WITH_TEXT,
                merge(
                    &f,
                    WITH_TEXT,
                    Some("The cache lives in memory and holds 40 rows."),
                ),
            ),
        ];
        let mut texts = 0;
        for index in order {
            let (memory, number) = numbers[index];
            let has_text = memory != PLAIN;
            if !has_text || texts == 0 {
                accept(&mut f, memory, number).unwrap();
            } else {
                let kept = f.row(TARGET);
                let (_, earlier) = numbers[if index == 0 { 2 } else { 0 }];
                let error = accept(&mut f, memory, number).unwrap_err();
                assert!(
                    error.contains(&format!("the text that proposal {earlier} of the same"))
                        && error.contains("one text that keeps both"),
                    "{order:?}: {error}"
                );
                assert_eq!(f.status(number), "open");
                assert_eq!(f.row(TARGET), kept);
                let mut input = accept_call(memory, number);
                input["content"] = json!(both);
                call_memory(&mut f, input).unwrap();
            }
            texts += usize::from(has_text);
        }
        assert_all_merged(&f, &numbers);
        assert_eq!(f.row(TARGET).content, both, "{order:?}");
    }
}

#[test]
fn an_edit_made_while_accepting_leaves_the_runs_other_proposals_open() {
    let mut f = memories();
    proposed_by(&f, "night", &[TARGET, PLAIN]);
    let first = rewrite(&f, "The cache is a table on disk.");
    let second = merge(&f, PLAIN, None);
    let mut input = accept_call(TARGET, first);
    input["content"] = json!("The cache is one table on disk.");
    call_memory(&mut f, input).unwrap();
    accept(&mut f, PLAIN, second).unwrap();
    assert_eq!(f.row(TARGET).content, "The cache is one table on disk.");
    assert_eq!(f.row(PLAIN).superseded_by_memory_id, Some(TARGET));
}

#[test]
fn any_other_change_of_the_target_still_closes_the_runs_proposals() {
    for change in ["agent", "person", "archive"] {
        // Also after the run's own accept opened the others again.
        for after_accept in [false, true] {
            let mut f = memories();
            proposed_by(&f, "night", &[TARGET, PLAIN, WITH_TEXT]);
            let first = merge(&f, PLAIN, None);
            let others = [rewrite(&f, "New text."), merge(&f, WITH_TEXT, None)];
            if after_accept {
                accept(&mut f, PLAIN, first).unwrap();
                assert_eq!(others.map(|number| f.status(number)), ["open", "open"]);
                // The proposals are still there, so nothing is due for
                // another look.
                assert_eq!(judged(&f), [(1, 2), (2, 1), (3, 1)]);
            }
            match change {
                "person" => {
                    let revision = f.row(TARGET).revision;
                    person::edit(
                        &mut f.conn,
                        &person::OwnerRef {
                            level: "project".into(),
                            owner_id: PROJECT.into(),
                        },
                        person::Target {
                            id: TARGET,
                            revision,
                        },
                        &person::Edit {
                            content: Some("Person's edit.".into()),
                            ..Default::default()
                        },
                    )
                    .unwrap();
                }
                "archive" => {
                    call_memory(
                        &mut f,
                        json!({"action":"archive","content":"Gone.","category":"","ids":[TARGET]}),
                    )
                    .unwrap();
                }
                _ => {
                    call_memory(&mut f, json!({"action":"update","content":"Agent's text.","category":"","ids":[TARGET]}))
                        .unwrap();
                }
            }
            for (memory, number) in [(TARGET, others[0]), (WITH_TEXT, others[1])] {
                assert_eq!(f.status(number), "superseded", "{change}, {after_accept}");
                assert!(accept(&mut f, memory, number).is_err());
            }
            assert_eq!(judged(&f)[0], (1, 0));
            assert_eq!(judged(&f)[2], (3, 0));
        }
    }
}

fn judged(f: &Fixture) -> Vec<(i64, i64)> {
    f.conn
        .prepare("SELECT memory_id,last_revision FROM keeper_memory_state ORDER BY memory_id")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

#[test]
fn accepting_a_proposal_of_one_run_closes_those_of_another() {
    let mut f = memories();
    // The merge was proposed by both runs; the open one is the later run's.
    proposed_by(&f, "first", &[TARGET, PLAIN, WITH_TEXT]);
    proposed_by(&f, "second", &[PLAIN]);
    let rewrite = rewrite(&f, "New text.");
    let later = merge(&f, PLAIN, None);
    let same = merge(&f, WITH_TEXT, None);
    accept(&mut f, TARGET, rewrite).unwrap();
    assert_eq!(f.status(later), "superseded");
    assert_eq!(f.status(same), "open");
    assert!(accept(&mut f, PLAIN, later)
        .unwrap_err()
        .contains("is not the open proposal"));
}

#[test]
fn a_merge_without_a_new_text_leaves_other_runs_proposals_about_the_target_open() {
    let mut f = memories();
    f.memory(4, "swe:architecture", "The cache is a map.");
    proposed_by(&f, "first", &[TARGET, PLAIN]);
    proposed_by(&f, "second", &[WITH_TEXT]);
    proposed_by(&f, "third", &[4]);
    let rewrite = rewrite(&f, "New text.");
    let plain = merge(&f, PLAIN, None);
    let later = merge(&f, WITH_TEXT, None);
    let with_text = merge(&f, 4, Some("The cache is a map in memory."));
    accept(&mut f, WITH_TEXT, later).unwrap();
    for number in [rewrite, plain, with_text] {
        assert_eq!(f.status(number), "open");
    }
    // Nothing they were judged on changed, so none is due for another look.
    assert_eq!(judged(&f), [(1, 2), (2, 1), (3, 1), (4, 1)]);
    accept(&mut f, PLAIN, plain).unwrap();
    // This one changes the text, so another run's proposal closes.
    accept(&mut f, TARGET, rewrite).unwrap();
    assert_eq!(f.status(with_text), "superseded");
    assert_eq!(f.row(TARGET).content, "New text.");
    assert_eq!(f.row(TARGET).merged_from.as_deref(), Some("[2,3]"));
}

/// A keep leaves the text alone, but its mark raises the revision on a
/// computer that shares memories, and that closes what names the memory.
#[test]
fn keeping_the_target_leaves_every_merge_into_it_open() {
    for shares in [true, false] {
        for declines in [true, false] {
            let mut f = memories();
            f.memory(4, "swe:architecture", "The cache is a map.");
            if shares {
                mc_db::replica_writer::test_support::mark_sent(&f.conn);
            }
            proposed_by(&f, "first", &[TARGET, PLAIN]);
            proposed_by(&f, "second", &[WITH_TEXT]);
            proposed_by(&f, "third", &[4]);
            let plain = merge(&f, PLAIN, None);
            let with_text = merge(&f, WITH_TEXT, Some("The cache holds 40 rows in memory."));
            let answered = merge(&f, 4, None);
            call_memory(&mut f, keep_call(4, answered)).unwrap();
            let call = if declines {
                let number = rewrite(&f, "New text.");
                keep_call(TARGET, number)
            } else {
                json!({"action":"keep","content":"","category":"","ids":[TARGET]})
            };
            call_memory(&mut f, call).unwrap();
            assert_eq!(f.row(TARGET).revision, if shares { 2 } else { 1 });
            assert_eq!(f.status(answered), "declined");
            for number in [plain, with_text] {
                assert_eq!(f.status(number), "open", "{shares} {declines}");
            }
            // None of them is due for another look because of the keep.
            assert_eq!(judged(&f)[1..3], [(PLAIN, 1), (WITH_TEXT, 1)]);
            accept(&mut f, PLAIN, plain).unwrap();
            assert_eq!(f.row(TARGET).merged_from.as_deref(), Some("[2]"));
        }
    }
}

#[test]
fn an_accepted_merge_moves_the_end_and_an_undo_brings_the_old_one_back() {
    let (sooner, later) = (3_000_000_000_000_i64, 4_000_000_000_000_i64);
    let end = |f: &Fixture, id: i64| -> Option<i64> {
        f.scalar("SELECT expires_at FROM memories WHERE id=?1", [id])
    };
    for text in [None, Some("The cache is one map in memory.")] {
        for (ends, expected) in [
            ([Some(sooner), Some(later)], Some(later)),
            ([Some(later), Some(sooner)], Some(later)),
            ([Some(sooner), None], None),
            ([None, Some(later)], None),
        ] {
            let mut f = memories();
            for (id, end) in [TARGET, PLAIN].into_iter().zip(ends) {
                f.conn
                    .execute(
                        "UPDATE memories SET expires_at=?2 WHERE id=?1",
                        params![id, end],
                    )
                    .unwrap();
            }
            proposed_by(&f, "night", &[PLAIN]);
            let number = merge(&f, PLAIN, text);
            accept(&mut f, PLAIN, number).unwrap();
            assert_eq!(end(&f, TARGET), expected, "{ends:?}, {text:?}");
            let owner = person::OwnerRef {
                level: "project".into(),
                owner_id: PROJECT.into(),
            };
            for (id, old) in [TARGET, PLAIN].into_iter().zip(ends) {
                let revision = f.row(id).revision;
                let entry = person::entry(&f.conn, id, revision).unwrap().unwrap();
                let target = person::Target { id, revision };
                person::undo(&mut f.conn, &owner, target, &entry).unwrap();
                assert_eq!(end(&f, id), old, "{ends:?}, {text:?}");
                assert_eq!(f.row(id).status, "active");
            }
        }
    }
}

#[test]
fn an_end_set_on_the_target_closes_other_runs_merges_into_it() {
    let mut f = memories();
    proposed_by(&f, "first", &[TARGET]);
    proposed_by(&f, "second", &[PLAIN]);
    let end = f.proposal(TARGET, "end", json!({"until":"The rollout is over"}), &[]);
    let other = merge(&f, PLAIN, None);
    accept(&mut f, TARGET, end).unwrap();
    assert_eq!(f.status(other), "superseded");
}

#[test]
fn proposals_that_would_remove_the_target_close_when_something_was_merged_into_it() {
    for (kind, fields) in [("retire", json!({})), ("merge", json!({"into": 4}))] {
        let mut f = memories();
        f.memory(4, "swe:architecture", "All the caches.");
        proposed_by(&f, "night", &[TARGET, PLAIN]);
        let removal = f.proposal(TARGET, kind, fields.clone(), &[]);
        let into = merge(&f, PLAIN, None);
        accept(&mut f, PLAIN, into).unwrap();
        assert_eq!(f.status(removal), "superseded", "{kind}");

        // The same when the two are from different runs.
        let mut f = memories();
        f.memory(4, "swe:architecture", "All the caches.");
        proposed_by(&f, "first", &[TARGET]);
        proposed_by(&f, "second", &[PLAIN]);
        let removal = f.proposal(TARGET, kind, fields.clone(), &[]);
        let into = merge(&f, PLAIN, None);
        accept(&mut f, PLAIN, into).unwrap();
        assert_eq!(f.status(removal), "superseded", "{kind}");

        let mut f = memories();
        f.memory(4, "swe:architecture", "All the caches.");
        proposed_by(&f, "night", &[TARGET, PLAIN]);
        let removal = f.proposal(TARGET, kind, fields, &[]);
        let into = merge(&f, PLAIN, None);
        accept(&mut f, TARGET, removal).unwrap();
        assert_eq!(f.status(into), "superseded", "{kind}");
    }
}

#[test]
fn a_merge_whose_own_memory_is_gone_is_refused_and_the_others_stay_open() {
    let mut f = memories();
    proposed_by(&f, "night", &[TARGET, PLAIN, WITH_TEXT]);
    let rewrite = rewrite(&f, "New text.");
    let gone = merge(&f, PLAIN, None);
    let other = merge(&f, WITH_TEXT, None);
    call_memory(
        &mut f,
        json!({"action":"archive","content":"Gone.","category":"","ids":[PLAIN]}),
    )
    .unwrap();
    assert!(accept(&mut f, PLAIN, gone)
        .unwrap_err()
        .contains("is not an active, unprotected"));
    accept(&mut f, TARGET, rewrite).unwrap();
    accept(&mut f, WITH_TEXT, other).unwrap();
    assert_eq!(f.status(gone), "superseded");
    assert_eq!(f.row(TARGET).merged_from.as_deref(), Some("[3]"));
}

#[test]
fn a_proposal_recorded_at_another_revision_of_the_target_stays_closed() {
    let mut f = memories();
    proposed_by(&f, "night", &[TARGET, PLAIN, WITH_TEXT]);
    let first = merge(&f, PLAIN, None);
    let others = [rewrite(&f, "New text."), merge(&f, WITH_TEXT, None)];
    f.conn
        .execute(
            "UPDATE keeper_proposals SET memory_revision=0, survivor_revision=survivor_revision-1
              WHERE proposal_id<>?1",
            [first],
        )
        .unwrap();
    accept(&mut f, PLAIN, first).unwrap();
    assert_eq!(
        others.map(|number| f.status(number)),
        ["superseded", "superseded"]
    );
}
