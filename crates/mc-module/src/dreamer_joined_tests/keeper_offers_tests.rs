use std::collections::BTreeSet;

use rusqlite::TransactionBehavior;
use serde_json::{json, Value};

use super::keeper_page_tests::{call_as, day, item, listed_in, policy, shown};
use super::keeper_proposals_tests::{reader, Fixture, PROJECT};
use mc_dreamer::dreamer::tasks::keeper::page::read_call;
use mc_dreamer::dreamer::tasks::keeper::proposals::tests::proposed_by;
use mc_dreamer::dreamer::tasks::keeper::proposals::{accept_call, keep_call};

/// Store what one night proposed, with its receipts and list items. Creates
/// the memories that don't exist yet.
fn night(f: &Fixture, run: &str, date: u32, proposed: &[(i64, &str, Value)]) -> Vec<i64> {
    let named = proposed
        .iter()
        .flat_map(|(id, _, fields)| [Some(*id), fields["into"].as_i64()]);
    for id in named.flatten() {
        let known: bool = f.scalar("SELECT EXISTS(SELECT 1 FROM memories WHERE id=?1)", [id]);
        if !known {
            f.memory(id, "swe:architecture", &format!("Memory text {id}."));
        }
    }
    let ids: Vec<i64> = proposed.iter().map(|(id, _, _)| *id).collect();
    proposed_by(f, run, &ids);
    proposed
        .iter()
        .map(|(id, kind, fields)| {
            let number = f.proposal(*id, kind, fields.clone(), &[]);
            item(f, date, *id, number, kind);
            number
        })
        .collect()
}

fn merge(id: i64, into: i64) -> (i64, &'static str, Value) {
    (id, "merge", json!({ "into": into }))
}

fn merge_with_text(id: i64, into: i64, text: &str) -> (i64, &'static str, Value) {
    (id, "merge", json!({"into": into, "new_text": text}))
}

fn text(id: i64, kind: &'static str, text: &str) -> (i64, &'static str, Value) {
    (id, kind, json!({ "new_text": text }))
}

fn retire(id: i64) -> (i64, &'static str, Value) {
    (id, "retire", json!({}))
}

fn page(f: &mut Fixture, date: u32) -> String {
    call_as(f, &read_call(), &reader(), Some(&policy(date))).unwrap()
}

/// What the page lists, checked against its two counts.
fn on_page(f: &mut Fixture, date: u32, held_back: usize) -> Vec<(i64, i64)> {
    let page = page(f, date);
    let ids = shown(&page);
    let count = match ids.len() {
        1 => "1 open keeper proposal in".to_owned(),
        count => format!("{count} open keeper proposals in"),
    };
    assert!(page.starts_with(&count), "{page}");
    let line = format!("\n{held_back} more held back: ");
    assert_eq!(page.contains(&line), held_back > 0, "{page}");
    assert_eq!(page.contains("held back"), held_back > 0, "{page}");
    ids
}

/// The numbers offered on `date`, which the daily list and the page must
/// agree on. Only for proposals no list showed before.
fn offered(f: &mut Fixture, date: u32, held_back: usize) -> BTreeSet<i64> {
    let daily: BTreeSet<i64> = listed_in(&f.db(), date).unwrap().into_iter().collect();
    let count: i64 = f.scalar(
        "SELECT json_extract(body,'$.open.count') FROM keeper_daily_lists
          WHERE project_id=?1 AND list_date=?2",
        [PROJECT, &day(date).to_string()],
    );
    let listed: BTreeSet<i64> = on_page(f, date, held_back)
        .into_iter()
        .map(|(_, number)| number)
        .collect();
    assert_eq!(daily, listed);
    assert_eq!(count, listed.len() as i64);
    listed
}

fn answer(f: &mut Fixture, input: &Value) -> Result<String, String> {
    call_as(f, input, &reader(), Some(&policy(11)))
}

fn last_listed(f: &Fixture, number: i64) -> Option<String> {
    f.scalar(
        "SELECT last_listed_date FROM keeper_proposals WHERE proposal_id=?1",
        [number],
    )
}

#[test]
fn of_a_pair_merged_both_ways_only_the_newer_is_offered_until_it_is_answered() {
    let pair = |f: &Fixture| {
        let older = night(f, "first", 9, &[merge(1, 2)])[0];
        (older, night(f, "second", 10, &[merge(2, 1)])[0])
    };
    let mut f = Fixture::new();
    let (older, newer) = pair(&f);
    assert_eq!(offered(&mut f, 10, 1), [newer].into());
    assert_eq!(f.status(older), "open");
    assert_eq!(last_listed(&f, older), None);
    assert_eq!(last_listed(&f, newer).as_deref(), Some("2026-12-10"));
    // Still held back a day later, and still not marked.
    assert_eq!(listed_in(&f.db(), 11), None);
    assert_eq!(last_listed(&f, older), None);

    // Declining the newer one brings the older one back to both lists.
    answer(&mut f, &keep_call(2, newer)).unwrap();
    assert_eq!(offered(&mut f, 12, 0), [older].into());
    answer(&mut f, &accept_call(1, older)).unwrap();

    // Accepting the newer one closes the older one.
    let mut f = Fixture::new();
    let (older, newer) = pair(&f);
    answer(&mut f, &accept_call(2, newer)).unwrap();
    assert_eq!(f.status(older), "superseded");
    assert_eq!(
        page(&mut f, 11),
        "This project has no open keeper proposals."
    );

    // Nobody has to answer the newer one first.
    let mut f = Fixture::new();
    let (older, newer) = pair(&f);
    assert_eq!(on_page(&mut f, 11, 1), [(2, newer)]);
    answer(&mut f, &accept_call(1, older)).unwrap();
    assert_eq!(f.status(newer), "superseded");
}

#[test]
fn a_merge_into_a_memory_that_another_proposal_removes_is_not_offered_with_it() {
    for one_run in [false, true] {
        for removal in [retire(2), merge(2, 3)] {
            for removal_is_newer in [false, true] {
                let mut f = Fixture::new();
                let mut both = [removal.clone(), merge(1, 2)];
                if removal_is_newer {
                    both.reverse();
                }
                let numbers = if one_run {
                    night(&f, "night", 10, &both)
                } else {
                    let mut numbers = night(&f, "first", 9, &both[..1]);
                    numbers.extend(night(&f, "second", 10, &both[1..]));
                    numbers
                };
                assert_eq!(offered(&mut f, 10, 1), [numbers[1]].into());
                answer(&mut f, &accept_call(both[1].0, numbers[1])).unwrap();
                assert_eq!(f.status(numbers[0]), "superseded");
            }
        }
    }
}

#[test]
fn a_chain_is_resolved_from_its_newest_proposal() {
    // Each of the three contradicts the two others.
    let mut f = Fixture::new();
    let first = night(&f, "first", 8, &[merge(1, 2)])[0];
    let second = night(&f, "second", 9, &[merge(2, 3)])[0];
    let third = night(&f, "third", 10, &[merge(3, 1)])[0];
    assert_eq!(offered(&mut f, 10, 2), [third].into());
    answer(&mut f, &keep_call(3, third)).unwrap();
    assert_eq!(offered(&mut f, 11, 1), [second].into());
    answer(&mut f, &keep_call(2, second)).unwrap();
    assert_eq!(offered(&mut f, 12, 0), [first].into());

    // The oldest contradicts only the one in the middle, which isn't offered.
    let mut f = Fixture::new();
    let first = night(&f, "first", 8, &[merge(1, 2)])[0];
    night(&f, "second", 9, &[merge(2, 3)]);
    let third = night(&f, "third", 10, &[merge(3, 4)])[0];
    assert_eq!(offered(&mut f, 10, 1), [first, third].into());
}

#[test]
fn two_runs_changes_of_one_memory_are_not_offered_together() {
    let end = || (1, "end", json!({"until":"The rollout is over"}));
    let pairs = [
        (text(1, "rewrite", "One."), merge_with_text(2, 1, "Two.")),
        (merge_with_text(2, 1, "Two."), text(1, "shorten", "One.")),
        (
            merge_with_text(2, 1, "Two."),
            merge_with_text(3, 1, "Three."),
        ),
        (merge(2, 1), text(1, "rewrite", "One.")),
        (merge(2, 1), end()),
    ];
    for (older, newer) in pairs {
        let mut f = Fixture::new();
        let first = night(&f, "first", 9, std::slice::from_ref(&older))[0];
        let second = night(&f, "second", 10, std::slice::from_ref(&newer))[0];
        assert_eq!(offered(&mut f, 10, 1), [second].into());
        answer(&mut f, &accept_call(newer.0, second)).unwrap();
        assert_eq!(f.status(first), "superseded");
    }
    // A merge without a new text leaves the memory as the older review saw
    // it, so that review's proposal comes back after the merge is accepted.
    for older in [text(1, "rewrite", "One."), end()] {
        let mut f = Fixture::new();
        let first = night(&f, "first", 9, &[older])[0];
        let second = night(&f, "second", 10, &[merge(2, 1)])[0];
        assert_eq!(offered(&mut f, 10, 1), [second].into());
        answer(&mut f, &accept_call(2, second)).unwrap();
        assert_eq!(offered(&mut f, 11, 0), [first].into());
        answer(&mut f, &accept_call(1, first)).unwrap();
    }
}

#[test]
fn one_runs_proposals_about_one_surviving_memory_are_all_offered() {
    let mut f = Fixture::new();
    let numbers = night(
        &f,
        "night",
        10,
        &[
            text(1, "rewrite", "One text."),
            merge(2, 1),
            merge_with_text(3, 1, "Another text."),
        ],
    );
    assert_eq!(offered(&mut f, 10, 0), numbers.into_iter().collect());
}

/// Without a receipt nobody knows whether proposals were judged together, and
/// accepting one then closes the others.
#[test]
fn proposals_of_an_unknown_run_count_as_judged_apart() {
    let mut f = Fixture::new();
    let numbers = night(
        &f,
        "night",
        10,
        &[
            text(1, "rewrite", "One text."),
            merge_with_text(2, 1, "Another text."),
        ],
    );
    f.db()
        .with_connection(|conn| {
            conn.execute("DELETE FROM keeper_receipts", [])
                .map_err(|error| error.to_string())
        })
        .unwrap();
    assert_eq!(offered(&mut f, 10, 1), [numbers[1]].into());
    answer(&mut f, &accept_call(2, numbers[1])).unwrap();
    assert_eq!(f.status(numbers[0]), "superseded");
}

/// The promise of every list: whoever accepts all of it is never refused, and
/// in whatever order that happens, every memory that others were merged into
/// ends when the last of them would have.
#[test]
fn everything_a_list_offers_can_be_accepted_in_any_order() {
    const ORDERS: [[usize; 3]; 6] = [
        [0, 1, 2],
        [0, 2, 1],
        [1, 0, 2],
        [1, 2, 0],
        [2, 0, 1],
        [2, 1, 0],
    ];
    let (early, middle, late) = (2_000_000_000_000, 3_000_000_000_000, 4_000_000_000_000_i64);
    // Each memory that others are merged into, its end, the ends of those
    // others, and the end it is left with.
    type Ended = (i64, Option<i64>);
    let merges: [(Ended, &[Ended], Option<i64>); 6] = [
        // One run proposed the first two, another run the third.
        (
            (1, Some(middle)),
            &[(2, Some(late)), (3, Some(early)), (13, Some(middle))],
            Some(late),
        ),
        // Three runs proposed one each.
        (
            (40, Some(middle)),
            &[(41, Some(early)), (42, Some(late)), (43, Some(middle))],
            Some(late),
        ),
        (
            (44, Some(late)),
            &[(45, Some(middle)), (46, Some(early))],
            Some(late),
        ),
        ((47, Some(middle)), &[(48, Some(late)), (49, None)], None),
        ((50, None), &[(51, Some(late)), (52, Some(early))], None),
        // The same run also gives it an end condition, without a date.
        ((4, Some(middle)), &[(5, Some(late))], Some(late)),
    ];
    // As listed, in reverse, and in each of the six orders of three merges.
    for order in 0..8 {
        let mut f = Fixture::new();
        let end = |id: i64| (id, "end", json!({"until":"The rollout is over"}));
        let first = night(
            &f,
            "first",
            8,
            &[
                text(1, "rewrite", "New text 1."),
                merge(2, 1),
                merge(3, 1),
                end(4),
                merge(5, 4),
                retire(6),
                merge_with_text(7, 8, "New text 8."),
                text(9, "shorten", "New text 9."),
                merge(10, 11),
                merge(21, 20),
                merge(22, 23),
                text(25, "rewrite", "New text 25."),
                merge(41, 40),
                merge(45, 44),
                merge(48, 47),
                merge(51, 50),
            ],
        );
        let second = night(
            &f,
            "second",
            9,
            &[
                merge(12, 11),
                merge(13, 1),
                merge(8, 15),
                retire(16),
                merge_with_text(17, 9, "Other text 9."),
                merge(24, 23),
                text(31, "shorten", "New text 31."),
                merge(42, 40),
                merge(46, 44),
                merge(49, 47),
                merge(52, 50),
            ],
        );
        let third = night(
            &f,
            "third",
            10,
            &[
                merge(11, 18),
                retire(15),
                merge(20, 21),
                merge(26, 25),
                text(29, "rewrite", "New text 29."),
                merge(30, 29),
                end(28),
                merge(43, 40),
            ],
        );
        for (own, sources, _) in merges {
            for (id, end) in [own].iter().chain(sources) {
                f.conn
                    .execute(
                        "UPDATE memories SET expires_at=?2 WHERE id=?1",
                        rusqlite::params![id, end],
                    )
                    .unwrap();
            }
        }
        let held_back = [
            first[0], first[7], first[8], first[9], first[11], second[0], second[2],
        ];
        let expected: BTreeSet<i64> = [first, second, third]
            .concat()
            .into_iter()
            .filter(|number| !held_back.contains(number))
            .collect();
        let mut listed = on_page(&mut f, 10, held_back.len());
        assert_eq!(
            listed
                .iter()
                .map(|(_, number)| *number)
                .collect::<BTreeSet<_>>(),
            expected
        );
        match order {
            0 => {}
            1 => listed.reverse(),
            // The three merges of one group have consecutive ids, so this
            // puts them in every order.
            _ => listed.sort_by_key(|(memory, _)| ORDERS[order - 2][*memory as usize % 3]),
        }
        for (memory, number) in &listed {
            answer(&mut f, &accept_call(*memory, *number))
                .unwrap_or_else(|error| panic!("order {order}, {memory}: {error}"));
        }
        for (_, number) in &listed {
            assert_eq!(f.status(*number), "accepted");
        }
        for ((survivor, _), _, expected) in merges {
            let end: Option<i64> =
                f.scalar("SELECT expires_at FROM memories WHERE id=?1", [survivor]);
            assert_eq!(end, expected, "order {order}, memory {survivor}");
        }
    }
}

#[test]
fn a_newer_proposal_that_nobody_can_accept_holds_nothing_back() {
    let setup = || {
        let f = Fixture::new();
        let older = night(&f, "first", 9, &[text(1, "rewrite", "One.")])[0];
        let fields = json!({"until":"Later","until_date":"2026-12-10"});
        let newer = night(&f, "second", 10, &[merge_with_text(2, 1, "Two.")])[0];
        let ended = night(&f, "third", 10, &[merge(4, 3)])[0];
        let ends = night(&f, "fourth", 10, &[(3, "end", fields)])[0];
        f.conn
            .execute("UPDATE memories SET safety_critical=1 WHERE id=2", [])
            .unwrap();
        (f, older, newer, ended, ends)
    };
    let (mut f, older, newer, ended, ends) = setup();
    let daily = listed_in(&f.db(), 11).unwrap();
    assert!(daily.contains(&older) && daily.contains(&ended) && !daily.contains(&ends));
    let mut listed = on_page(&mut f, 11, 0);
    listed.sort_unstable();
    assert_eq!(listed, [(1, older), (4, ended)]);
    assert_eq!(f.status(newer), "open");
    assert_eq!(f.status(ends), "superseded");

    // The same while another connection writes, but nothing is closed.
    let (mut f, older, _, ended, ends) = setup();
    let db = f.db();
    f.conn.busy_timeout(std::time::Duration::ZERO).unwrap();
    let mut listed = db.with_connection(|conn| {
        let writer = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .unwrap();
        let listed = on_page(&mut f, 11, 0);
        drop(writer);
        listed
    });
    listed.sort_unstable();
    assert_eq!(listed, [(1, older), (4, ended)]);
    assert_eq!(f.status(ends), "open");
}
