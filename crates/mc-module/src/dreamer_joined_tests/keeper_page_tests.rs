use super::keeper_proposals_tests::{reader, Fixture, PROJECT, WRITER};
use crate::context_db::ContextDb;
use crate::memory_profile::visibility::Reader;
use crate::memory_tool;
use chrono::NaiveDate;
use mc_dreamer::dreamer::tasks::keeper::lines::{Line, Lines};
use mc_dreamer::dreamer::tasks::keeper::mirror::WatchedFile;
use mc_dreamer::dreamer::tasks::keeper::{
    daily_list, offers,
    page::*,
    proposals::{self, Access, Policy},
};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior};
use serde_json::{json, Value};

pub(super) fn day(day: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(2026, 12, day).unwrap()
}

pub(super) fn policy(date: u32) -> Policy<'static> {
    Policy {
        today: day(date),
        now: day(date)
            .and_hms_opt(8, 0, 0)
            .unwrap()
            .and_utc()
            .timestamp_millis(),
        lines: None,
    }
}

pub(super) fn call_as(
    f: &mut Fixture,
    input: &Value,
    reader: &Reader,
    policy: Option<&Policy<'_>>,
) -> Result<String, String> {
    memory_tool::call_with_keeper(&mut f.conn, &WRITER, input, None, reader, policy)
        .map(|reply| reply.text)
}

fn read_page(f: &mut Fixture, offset: usize, date: u32) -> String {
    call_as(f, &next_call(offset), &reader(), Some(&policy(date))).unwrap()
}

/// A memory and its open proposal, with the list item the review of `date`
/// left for it.
fn proposed(f: &Fixture, date: u32, id: i64, kind: &str, confidence: i64, fields: Value) -> i64 {
    f.memory(id, "swe:architecture", &format!("Memory text {id}."));
    let mut fields = fields;
    fields["confidence"] = json!(confidence);
    let number = f.proposal(id, kind, fields, &[]);
    item(f, date, id, number, kind);
    number
}

pub(super) fn item(f: &Fixture, date: u32, id: i64, number: i64, kind: &str) {
    f.conn
        .execute(
            "INSERT INTO keeper_list_items(project_id,pass_date,kind,payload_json) VALUES (?1,?2,'proposal',?3)",
            rusqlite::params![
                PROJECT,
                day(date).to_string(),
                json!({"id":id,"proposal_id":number,"verdict":kind,"confidence":89,"reason":"Judged."}).to_string()
            ],
        )
        .unwrap();
    f.conn
        .execute(
            "INSERT INTO keeper_list_item_memories(item_id,memory_id) VALUES (?1,?2)",
            [f.conn.last_insert_rowid(), id],
        )
        .unwrap();
}

/// The `[memory, proposal]` pairs a page shows, in its order.
pub(super) fn shown(page: &str) -> Vec<(i64, i64)> {
    page.lines()
        .filter_map(|line| line.strip_prefix("ids "))
        .map(|line| {
            let (ids, _) = line.split_once(':').unwrap();
            let ids: Vec<i64> = serde_json::from_str(ids).unwrap();
            (ids[0], ids[1])
        })
        .collect()
}

/// 130 open proposals from the reviews of the 8th, 9th and 10th, and the
/// order a reader must meet them in.
fn backlog(f: &Fixture) -> Vec<(i64, i64)> {
    let mut all = Vec::new();
    for id in 1..=130 {
        let date = 8 + (id % 3) as u32;
        let confidence = 60 + (id * 7) % 40;
        let number = proposed(f, date, id, "retire", confidence, json!({}));
        all.push((date, confidence, number, id));
    }
    all.sort_by_key(|&(date, confidence, number, _)| {
        (
            std::cmp::Reverse(date),
            std::cmp::Reverse(confidence),
            number,
        )
    });
    all.into_iter()
        .map(|(_, _, number, id)| (id, number))
        .collect()
}

#[test]
fn pages_show_every_open_proposal_once_newest_review_first() {
    let mut f = Fixture::new();
    let expected = backlog(&f);
    let mut met: Vec<(i64, i64)> = Vec::new();
    for (offset, count) in [(0, 40), (40, 40), (80, 40), (120, 10)] {
        let page = read_page(&mut f, offset, 11);
        assert!(page.len() <= PAGE_BYTES);
        assert!(
            page.starts_with(&format!(
                "130 open keeper proposals in this project. Showing {}–{}, newest review first.\n",
                offset + 1,
                offset + count
            )),
            "{page}"
        );
        let ids = shown(&page);
        assert_eq!(ids.len(), count);
        met.extend(ids);
        let next = format!(
            "Next page, if you answered nothing since this one: {}\n",
            next_call(offset + count)
        );
        assert_eq!(page.contains(&next), offset + count < 130, "{page}");
        assert_eq!(page.contains("This is the last page."), offset == 120);
        assert_eq!(
            page.contains("read from offset 0 again"),
            offset + count < 130
        );
    }
    assert_eq!(met, expected);
    let first = read_page(&mut f, 0, 11);
    let heading = |date: &str| first.find(&format!("\nReviewed on {date}:\n"));
    assert!(heading("2026-12-10").is_some());
    assert!(heading("2026-12-08").is_none());
    let past = read_page(&mut f, 130, 11);
    assert_eq!(
        past,
        format!(
            "This project has 130 open keeper proposals, but none at offset 130. Read from the start: {}",
            read_call()
        )
    );
}

#[test]
fn answering_each_page_and_reading_from_the_start_skips_and_repeats_nothing() {
    let mut f = Fixture::new();
    let expected = backlog(&f);
    let mut met: Vec<(i64, i64)> = Vec::new();
    let mut left: Vec<(i64, i64)> = Vec::new();
    loop {
        let page = read_page(&mut f, 0, 11);
        let ids = shown(&page);
        let new: Vec<_> = ids
            .iter()
            .copied()
            .filter(|ids| !left.contains(ids))
            .collect();
        assert_eq!(
            ids.len() - new.len(),
            left.len(),
            "the open ones show again"
        );
        if new.is_empty() {
            break;
        }
        met.extend(&new);
        // Accept half, decline the rest, and leave the page's first one open.
        left.push(new[0]);
        for (at, (memory, number)) in new.iter().enumerate().skip(1) {
            let input = if at % 2 == 0 {
                proposals::accept_call(*memory, *number)
            } else {
                proposals::keep_call(*memory, *number)
            };
            call_as(&mut f, &input, &reader(), Some(&policy(11))).unwrap();
        }
    }
    let mut met_once = met.clone();
    met_once.sort_unstable();
    met_once.dedup();
    assert_eq!(met_once.len(), met.len());
    assert_eq!(met, expected);
    for (memory, number) in left {
        let input = proposals::keep_call(memory, number);
        call_as(&mut f, &input, &reader(), Some(&policy(11))).unwrap();
    }
    assert_eq!(
        read_page(&mut f, 0, 11),
        "This project has no open keeper proposals."
    );
}

#[test]
fn each_verdict_shows_what_it_would_change() {
    let mut f = Fixture::new();
    f.memory(19, "swe:constraints", "The surviving\n  rule.");
    let rewrite = proposed(
        &f,
        10,
        1,
        "rewrite",
        95,
        json!({"new_text":"Better text.","note":"Old name."}),
    );
    let merge = proposed(
        &f,
        10,
        2,
        "merge",
        94,
        json!({"into":19,"new_text":"One text for both."}),
    );
    let end = proposed(
        &f,
        10,
        3,
        "end",
        93,
        json!({"until":"The rollout is over","until_date":"2026-12-24"}),
    );
    let retire = proposed(&f, 10, 4, "retire", 92, json!({}));
    f.conn
        .execute(
            "UPDATE keeper_proposals SET evidence_json=?2 WHERE proposal_id=?1",
            rusqlite::params![
                retire,
                json!({"proof":"code","evidence":[
                    {"kind":"file","ref":"main/a.rs:4","shows":"the flag is gone"},
                    {"kind":"memory","ref":"12"}]})
                .to_string()
            ],
        )
        .unwrap();
    let page = read_page(&mut f, 0, 11);
    let expected = format!(
        "4 open keeper proposals in this project. Showing 1–4, newest review first.
Accept one: {{\"action\":\"accept\",\"content\":\"\",\"category\":\"\",\"ids\":[memory, proposal]}}. For rewrite and shorten, and for a merge with a new text, content may hold your own text instead.
Decline one: {{\"action\":\"keep\",\"content\":\"\",\"category\":\"\",\"ids\":[memory, proposal]}}
[+N characters] marks a text that was cut; ctx_memory get with the memory's id shows all of it.
This is the last page.

Reviewed on 2026-12-10:
ids [1, {rewrite}]: rewrite, confidence 95, ARCHITECTURE
  note: Old name.
  memory: Memory text 1.
  new text: Better text.
ids [2, {merge}]: merge, confidence 94, ARCHITECTURE
  note: Judged.
  memory: Memory text 2.
  merge into 19: The surviving rule.
  new text of 19: One text for both.
ids [3, {end}]: end, confidence 93, ARCHITECTURE
  note: Judged.
  memory: Memory text 3.
  ends when: The rollout is over
  end date: 2026-12-24
ids [4, {retire}]: retire, confidence 92, ARCHITECTURE
  note: Judged.
  memory: Memory text 4.
  reasons: code; file main/a.rs:4: the flag is gone; memory 12"
    );
    assert_eq!(page, expected);
}

#[test]
fn a_memory_the_session_may_not_see_hides_its_proposal() {
    let mut f = Fixture::new();
    f.memory(19, "swe:architecture", "The private survivor.");
    f.memory(20, "swe:architecture", "Another project's survivor.");
    let private = proposed(&f, 10, 1, "merge", 95, json!({"into":19}));
    let foreign = proposed(&f, 10, 2, "merge", 95, json!({"into":20}));
    let own = proposed(&f, 10, 3, "retire", 95, json!({}));
    let seen = proposed(&f, 10, 4, "retire", 95, json!({}));
    f.conn
        .execute_batch(
            "UPDATE memories SET sensitive=1 WHERE id IN (3,19);
             UPDATE memories SET owner_id='another-project' WHERE id=20;",
        )
        .unwrap();
    let page = call_as(&mut f, &read_call(), &Reader::default(), Some(&policy(11))).unwrap();
    assert_eq!(shown(&page), [(4, seen)]);
    assert!(
        page.starts_with("1 open keeper proposal in this project."),
        "{page}"
    );
    assert!(!page.contains("survivor"), "{page}");
    let page = read_page(&mut f, 0, 11);
    assert_eq!(shown(&page), [(1, private), (3, own), (4, seen)]);
    for number in [private, foreign, own, seen] {
        assert_eq!(
            f.status(number),
            "open",
            "a page hides it and closes nothing"
        );
    }
}

#[test]
fn proposals_an_answer_would_refuse_are_not_shown_and_outdated_ones_are_closed() {
    use sha2::{Digest, Sha256};
    let mut f = Fixture::new();
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("proof.txt");
    std::fs::write(&path, "original bytes").unwrap();
    let watched = |line: &str| WatchedFile {
        line: line.into(),
        path: "proof.txt".into(),
        sha256: format!("{:x}", Sha256::digest(b"original bytes")),
    };
    let lines = Lines {
        live: Vec::new(),
        shown: vec![Line {
            name: "main".into(),
            worktree: crate::dreamer::git_path::canonicalize_for_git(folder.path()).unwrap(),
            commit: "abc".into(),
        }],
    };
    let updated = proposed(&f, 10, 1, "retire", 95, json!({}));
    let archived = proposed(&f, 10, 2, "retire", 95, json!({}));
    let deleted = proposed(&f, 10, 3, "retire", 95, json!({}));
    let moved = proposed(&f, 10, 4, "retire", 95, json!({}));
    let expired = proposed(
        &f,
        10,
        5,
        "end",
        95,
        json!({"until":"Later","until_date":"2026-12-10"}),
    );
    let protected = proposed(&f, 10, 6, "retire", 95, json!({}));
    f.memory(7, "swe:architecture", "Supported by a file.");
    let file = f.proposal(7, "retire", json!({}), &[watched("main")]);
    item(&f, 10, 7, file, "retire");
    let good = proposed(&f, 10, 8, "retire", 50, json!({}));
    f.conn
        .execute_batch(
            "UPDATE memories SET content='New text.', revision=revision+1 WHERE id=1;
             UPDATE memories SET status='archived' WHERE id=2;
             DELETE FROM memories WHERE id=3;
             UPDATE keeper_proposals SET memory_revision=0 WHERE memory_id=4;
             UPDATE memories SET safety_critical=1 WHERE id=6;",
        )
        .unwrap();
    let with_files = Policy {
        lines: Some(&lines),
        ..policy(11)
    };
    let before = call_as(&mut f, &read_call(), &reader(), Some(&with_files)).unwrap();
    assert_eq!(shown(&before), [(7, file), (8, good)], "{before}");
    assert!(before.starts_with("2 open keeper proposals"), "{before}");
    assert_eq!(f.status(updated), "superseded");
    assert_eq!(f.status(archived), "superseded");
    assert_eq!(
        f.scalar::<i64>(
            "SELECT COUNT(*) FROM keeper_proposals WHERE proposal_id=?1",
            [deleted]
        ),
        0
    );
    // `accept` refuses these two without closing them, so a page does too.
    assert_eq!(f.status(moved), "open");
    assert_eq!(f.status(protected), "open");
    assert_eq!(f.status(expired), "superseded");
    let judged = |f: &Fixture, id: i64| {
        f.scalar::<i64>(
            "SELECT last_revision FROM keeper_memory_state WHERE memory_id=?1",
            [id],
        )
    };
    assert_eq!(judged(&f, 5), 0, "the memory is due for another look");
    assert_eq!(judged(&f, 7), 1);

    std::fs::write(&path, "changed bytes").unwrap();
    // Without the project's branches nothing proves the file changed.
    let unknown = read_page(&mut f, 0, 11);
    assert_eq!(shown(&unknown), [(7, file), (8, good)]);
    assert_eq!(f.status(file), "open");
    let after = call_as(&mut f, &read_call(), &reader(), Some(&with_files)).unwrap();
    assert_eq!(shown(&after), [(8, good)]);
    assert_eq!(f.status(file), "superseded");
}

#[test]
fn a_computer_that_does_not_run_the_keeper_lists_no_proposals() {
    let mut f = Fixture::new();
    proposed(&f, 10, 1, "retire", 95, json!({}));
    let before = f.conn.total_changes();
    assert_eq!(
        call_as(&mut f, &read_call(), &reader(), None).unwrap_err(),
        proposals::OTHER_COMPUTER
    );
    assert_eq!(f.conn.total_changes(), before);
    let headless = crate::memory_writes::Writer {
        project: "",
        ..WRITER
    };
    let refused = memory_tool::call_with_keeper(
        &mut f.conn,
        &headless,
        &read_call(),
        None,
        &reader(),
        Some(&policy(11)),
    );
    assert!(refused.unwrap_err().contains("no keeper project"));
}

#[test]
fn a_huge_proposal_is_cut_and_a_full_page_ends_early_without_a_gap() {
    let mut f = Fixture::new();
    let long = "📄".repeat(9_000);
    let mut expected: Vec<(i64, i64)> = Vec::new();
    for id in 1..=12 {
        f.memory(id, "swe:architecture", &format!("{id} {long}"));
        f.memory(
            100 + id,
            "swe:architecture",
            &format!("{id} survivor {long}"),
        );
        let number = f.proposal(
            id,
            "merge",
            json!({"into":100 + id,"new_text":format!("{id} new {long}"),"note":long}),
            &[],
        );
        item(&f, 10, id, number, "merge");
        expected.push((id, number));
    }
    let mut met: Vec<(i64, i64)> = Vec::new();
    let mut offset = 0;
    while met.len() < expected.len() {
        let page = read_page(&mut f, offset, 11);
        assert!(page.len() <= PAGE_BYTES, "{}", page.len());
        let ids = shown(&page);
        assert!(!ids.is_empty() && ids.len() < 12);
        offset += ids.len();
        if offset < 12 {
            assert!(page.contains(&next_call(offset).to_string()));
        }
        met.extend(ids);
        assert!(page.contains(&format!("{}… [+8200 characters]", "📄".repeat(10))));
    }
    assert_eq!(met, expected);

    // Characters that JSON writes as six bytes count against the limit every
    // tool answer has, not only against the page's own.
    let mut f = Fixture::new();
    for id in 1..=40 {
        f.memory(
            id,
            "swe:architecture",
            &format!("{id}{}", "\u{1}".repeat(900)),
        );
        let number = f.proposal(id, "retire", json!({"note":"\u{1}".repeat(900)}), &[]);
        item(&f, 10, id, number, "retire");
    }
    let page = read_page(&mut f, 0, 11);
    assert!(crate::tool_output::fits(&page));
    assert!(!shown(&page).is_empty());
}

pub(super) fn listed_in(db: &ContextDb, date: u32) -> Option<Vec<i64>> {
    daily_list::seal(db, PROJECT, day(date), true).unwrap();
    let event = db
        .with_connection(|conn| daily_list::by_key(conn, &format!("{PROJECT}:{}", day(date))))
        .unwrap()?;
    let body: Value = serde_json::from_str(&event.body).unwrap();
    Some(
        body["proposals"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["proposal_id"].as_i64().unwrap())
            .collect(),
    )
}

#[test]
fn a_proposal_shown_on_a_page_waits_seven_days_before_the_daily_list_brings_it_again() {
    let mut f = Fixture::new();
    let db = f.db();
    let first = proposed(&f, 9, 1, "retire", 90, json!({}));
    assert_eq!(listed_in(&db, 9), Some(vec![first]));
    let read: Vec<i64> = (2..=41)
        .map(|id| proposed(&f, 10, id, "retire", 90, json!({})))
        .collect();
    let unread = proposed(&f, 10, 42, "retire", 10, json!({}));

    // The page has room for the forty most confident of the newest review.
    let page = read_page(&mut f, 0, 10);
    assert_eq!(
        shown(&page)
            .into_iter()
            .map(|(_, number)| number)
            .collect::<Vec<_>>(),
        read
    );
    let last = |f: &Fixture, number: i64| {
        f.scalar::<Option<String>>(
            "SELECT last_listed_date FROM keeper_proposals WHERE proposal_id=?1",
            [number],
        )
    };
    assert_eq!(last(&f, read[0]).as_deref(), Some("2026-12-10"));
    assert_eq!(last(&f, unread), None);
    // Reading must not close the date's own list, and reading twice on one
    // date records it once.
    let items = |f: &Fixture| f.scalar::<i64>("SELECT COUNT(*) FROM keeper_list_items", []);
    let before = items(&f);
    read_page(&mut f, 0, 10);
    assert_eq!(items(&f), before);
    assert_eq!(listed_in(&db, 10), Some(vec![unread]));

    // Reading a proposal the daily list showed earlier starts its week again.
    let page = read_page(&mut f, 40, 12);
    assert_eq!(shown(&page), [(42, unread), (1, first)]);
    assert_eq!(items(&f), before + 2);
    assert_eq!(
        f.scalar::<i64>(
            "SELECT COUNT(*) FROM keeper_list_item_memories WHERE memory_id=1",
            []
        ),
        2,
        "the new item can be found through its memory too"
    );
    for date in [11, 13, 16] {
        assert_eq!(listed_in(&db, date), None, "December {date}");
    }
    assert_eq!(listed_in(&db, 17), Some(read));
    assert_eq!(listed_in(&db, 18), None);
    assert_eq!(listed_in(&db, 19), Some(vec![unread, first]));
}

#[test]
fn a_busy_store_still_serves_the_page_and_records_nothing() {
    let mut f = Fixture::new();
    let mut expected: Vec<(i64, i64)> = Vec::new();
    for id in 1..=60 {
        let fields = if id % 10 == 0 {
            json!({"until":"Later","until_date":"2026-12-10"})
        } else {
            json!({"until":"Later"})
        };
        let number = proposed(&f, 10, id, "end", 90, fields);
        if id % 10 != 0 {
            expected.push((id, number));
        }
    }
    let db = f.db();
    f.conn.busy_timeout(std::time::Duration::ZERO).unwrap();
    let before = f.conn.total_changes();
    db.with_connection(|conn| {
        let writer = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .unwrap();
        let first = read_page(&mut f, 0, 11);
        assert_eq!(shown(&first), expected[..40]);
        // Four outdated proposals stay open among the first 44, so the next
        // page starts after them.
        let next = next_call(44);
        assert!(first.contains(&next.to_string()), "{first}");
        let second = read_page(&mut f, 44, 11);
        assert_eq!(shown(&second), expected[40..]);
        drop(writer);
    });
    assert_eq!(f.conn.total_changes(), before);
    // Once the store is free, the same read closes the outdated ones.
    let first = read_page(&mut f, 0, 11);
    assert_eq!(shown(&first), expected[..40]);
    assert!(first.contains(&next_call(40).to_string()));
    assert_eq!(
        f.scalar::<i64>(
            "SELECT COUNT(*) FROM keeper_proposals WHERE status='superseded'",
            []
        ),
        4
    );
}

/// A page can end several proposals before the last one it looked at. An
/// outdated proposal behind that end belongs to the next page.
#[test]
fn a_busy_page_that_ends_early_leaves_no_gap_behind_it() {
    let mut f = Fixture::new();
    let mut expected: Vec<(i64, i64)> = Vec::new();
    for id in 1..=40 {
        // JSON writes this character as six bytes, so an answer holds far
        // fewer proposals than the page's own limit lets it collect.
        let mut fields = json!({"until":"Later","note":"\u{1}".repeat(900)});
        if id % 3 == 0 {
            fields["until_date"] = json!("2026-12-10");
        }
        f.memory(
            id,
            "swe:architecture",
            &format!("{id}{}", "\u{1}".repeat(900)),
        );
        let number = f.proposal(id, "end", fields, &[]);
        item(&f, 10, id, number, "end");
        if id % 3 != 0 {
            expected.push((id, number));
        }
    }
    let db = f.db();
    f.conn.busy_timeout(std::time::Duration::ZERO).unwrap();
    db.with_connection(|conn| {
        let writer = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .unwrap();
        let mut met: Vec<(i64, i64)> = Vec::new();
        let mut next = Some(read_call());
        while let Some(call) = next {
            let page = call_as(&mut f, &call, &reader(), Some(&policy(11))).unwrap();
            let ids = shown(&page);
            assert!(!ids.is_empty() && met.len() < expected.len(), "{page}");
            met.extend(ids);
            next = page
                .lines()
                .find_map(|line| {
                    line.strip_prefix("Next page, if you answered nothing since this one: ")
                })
                .map(|call| serde_json::from_str(call).unwrap());
        }
        assert_eq!(met, expected);
        drop(writer);
    });
}

/// The proposals met by following the printed next-page calls to the end.
fn walk(f: &mut Fixture, policy: &Policy<'_>) -> Vec<(i64, i64)> {
    let mut met = Vec::new();
    let mut next = Some(read_call());
    for _ in 0..200 {
        let Some(call) = next else {
            return met;
        };
        let page = call_as(f, &call, &reader(), Some(policy)).unwrap();
        met.extend(shown(&page));
        next = page
            .lines()
            .find_map(|line| {
                line.strip_prefix("Next page, if you answered nothing since this one: ")
            })
            .map(|call| serde_json::from_str(call).unwrap());
        assert_eq!(
            next.is_some(),
            page.contains("Pages differ in length") && page.contains("in fixed steps"),
            "{page}"
        );
    }
    panic!("the printed calls never end");
}

#[test]
fn the_printed_calls_meet_every_answerable_proposal_once_past_outdated_and_held_back_ones() {
    use sha2::{Digest, Sha256};
    let folder = tempfile::tempdir().unwrap();
    for name in ["same.txt", "changed.txt"] {
        std::fs::write(folder.path().join(name), "original bytes").unwrap();
    }
    let watched = |name: &str| {
        [WatchedFile {
            line: "main".into(),
            path: name.into(),
            sha256: format!("{:x}", Sha256::digest(b"original bytes")),
        }]
    };
    let lines = Lines {
        live: Vec::new(),
        shown: vec![Line {
            name: "main".into(),
            worktree: crate::dreamer::git_path::canonicalize_for_git(folder.path()).unwrap(),
            commit: "abc".into(),
        }],
    };
    std::fs::write(folder.path().join("changed.txt"), "changed bytes").unwrap();
    let policy = Policy {
        lines: Some(&lines),
        ..policy(11)
    };
    for locked in [false, true] {
        let mut f = Fixture::new();
        let mut expected = Vec::new();
        for id in 1..=300_i64 {
            let text = ["a", "ü", "📄"][id as usize % 3].repeat((id as usize * 137) % 1_500);
            f.memory(id, "swe:architecture", &format!("{id} {text}"));
            let mut fields = json!({"until":"Later","note":text,"confidence":60 + (id * 7) % 40});
            if id % 7 == 0 {
                fields["until_date"] = json!("2026-12-10");
            }
            let changed = id % 11 == 0;
            let files = watched(if changed { "changed.txt" } else { "same.txt" });
            let number = f.proposal(id, "end", fields, &files);
            item(&f, 8 + (id % 3) as u32, id, number, "end");
            if id % 7 != 0 && !changed {
                expected.push((id, number));
            }
        }
        // Pairs that contradict each other: the newer one is listed, unless
        // it is outdated.
        for at in 0..6 {
            let (one, two) = (400 + 2 * at, 401 + 2 * at);
            let newer_is_outdated = at % 2 == 1;
            for id in [one, two] {
                f.memory(id, "swe:architecture", &format!("Paired {id}."));
            }
            let older = f.proposal(one, "merge", json!({"into":two,"confidence":70 + at}), &[]);
            item(&f, 9, one, older, "merge");
            let (kind, fields) = if newer_is_outdated {
                ("end", json!({"until":"Later","until_date":"2026-12-10"}))
            } else {
                ("merge", json!({ "into": one }))
            };
            let newer = f.proposal(two, kind, fields, &[]);
            item(&f, 10, two, newer, kind);
            expected.push(if newer_is_outdated {
                (one, older)
            } else {
                (two, newer)
            });
        }
        let db = f.db();
        f.conn.busy_timeout(std::time::Duration::ZERO).unwrap();
        let mut met = if locked {
            let before = f.conn.total_changes();
            let met = db.with_connection(|conn| {
                let writer = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .unwrap();
                let met = walk(&mut f, &policy);
                drop(writer);
                met
            });
            assert_eq!(f.conn.total_changes(), before);
            met
        } else {
            walk(&mut f, &policy)
        };
        met.sort_unstable();
        expected.sort_unstable();
        assert_eq!(met, expected, "locked: {locked}");
    }
}

/// The category is matched as every other category is, in any case, and the
/// session then opens what a page needs: the keeper's data and the files
/// behind the proposals. A plain list needs neither.
#[test]
fn a_page_is_asked_for_in_any_case_and_reads_the_files_behind_it() {
    let mut f = Fixture::new();
    let number = proposed(&f, 10, 1, "retire", 95, json!({}));
    for name in ["keeper-proposals", "Keeper-Proposals", "KEEPER-PROPOSALS"] {
        let mut input = read_call();
        input["category"] = json!(name);
        assert!(memory_tool::uses_keeper(&input), "{name}");
        assert!(memory_tool::checks_keeper_files(&input), "{name}");
        let page = call_as(&mut f, &input, &reader(), Some(&policy(11))).unwrap();
        assert_eq!(shown(&page), [(1, number)], "{name}");
    }
    for input in [
        json!({"action":"list","category":"","content":"","ids":[]}),
        json!({"action":"get","category":"keeper-proposals","content":"","ids":[1]}),
    ] {
        assert!(!memory_tool::uses_keeper(&input), "{input}");
        assert!(!memory_tool::checks_keeper_files(&input), "{input}");
    }
}

#[test]
fn a_session_whose_memory_pack_is_missing_reads_no_proposals() {
    let mut f = Fixture::new();
    proposed(&f, 10, 1, "retire", 95, json!({}));
    for (shape, context) in crate::memory_profile::desk_tests::unwritable_contexts() {
        let authority = crate::memory_levels::Authority::from_context(&context).unwrap();
        let writer = crate::memory_writes::Writer {
            authority: Some(&authority),
            ..WRITER
        };
        let refused = memory_tool::call_with_keeper(
            &mut f.conn,
            &writer,
            &read_call(),
            None,
            &reader(),
            Some(&policy(11)),
        );
        assert_eq!(
            refused.err().as_deref(),
            Some("Error: This session's memory pack is not on this computer; no proposals were listed."),
            "{shape}"
        );
    }
}

#[test]
fn the_word_for_proposals_can_never_be_a_packs_category() {
    let is_tag = crate::memory_profile::is_category_tag;
    assert!(is_tag("PROPOSALS"), "a pack may use the plain word");
    assert!(!is_tag(CATEGORY) && !is_tag(&CATEGORY.to_uppercase()));
    let mut f = Fixture::new();
    proposed(&f, 10, 1, "retire", 95, json!({}));
    f.conn
        .execute("UPDATE memories SET origin_category='PROPOSALS'", [])
        .unwrap();
    let mut plain = read_call();
    plain["category"] = json!("proposals");
    let memories = call_as(&mut f, &plain, &reader(), Some(&policy(11))).unwrap();
    assert!(
        memories.starts_with("Memories at project level, category proposals: 1 active."),
        "{memories}"
    );
}

/// A page as it was read when everything, the files included, was looked at
/// in one transaction. It asks the same questions in the same order.
fn in_one_transaction(f: &mut Fixture, offset: usize, policy: &Policy<'_>, locked: bool) -> String {
    let (who, reader) = (WRITER, reader());
    let access = Access {
        reader: &reader,
        categories: who.categories(),
    };
    let tx = if locked {
        f.conn.transaction().unwrap()
    } else {
        f.conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .unwrap()
    };
    let candidates = offers::candidates(&tx, PROJECT, policy.now, Some(access)).unwrap();
    let offers = offers::choose(&candidates, policy);
    if !locked {
        for (proposal, why) in &offers.outdated {
            proposals::supersede(&tx, proposal, *why).unwrap();
        }
    }
    let dates: Vec<Option<String>> = offers
        .offered
        .iter()
        .map(|candidate| {
            tx.query_row(
                "SELECT i.pass_date FROM keeper_list_item_memories m JOIN keeper_list_items i USING(item_id)
                  WHERE m.memory_id=?1 AND i.project_id=?2 AND i.kind='proposal'
                    AND json_extract(i.payload_json,'$.proposal_id')=?3
                  ORDER BY i.item_id LIMIT 1",
                rusqlite::params![candidate.proposal.memory, PROJECT, candidate.proposal.number],
                |row| row.get(0),
            )
            .optional()
            .unwrap()
        })
        .collect();
    let mut open: Vec<Open<'_>> = offers
        .offered
        .iter()
        .zip(&dates)
        .map(|(candidate, reviewed)| Open {
            proposal: &candidate.proposal,
            checked: &candidate.checked,
            reviewed,
        })
        .collect();
    open.sort_by_key(|open| {
        (
            std::cmp::Reverse(open.reviewed.clone()),
            std::cmp::Reverse(open.checked.verdict.confidence),
            open.proposal.number,
        )
    });
    let mut counts = Counts {
        offered: open.len(),
        held_back: offers.held_back.len(),
    };
    let (mut shown, mut passed, mut bytes) = (Vec::new(), Vec::new(), 0);
    for next in open.into_iter().skip(offset) {
        if shown.len() == PAGE_PROPOSALS || bytes > PAGE_BYTES {
            break;
        }
        if let Some(outdated) = offers::outdated(next.checked, policy) {
            counts.offered -= 1;
            if locked {
                passed.push(shown.len());
            } else {
                proposals::supersede(&tx, next.proposal, outdated).unwrap();
            }
            continue;
        }
        bytes += describe(&next).len();
        shown.push(next);
    }
    let text = loop {
        let left_over = passed.iter().filter(|at| **at <= shown.len()).count();
        let text = render(&shown, offset, left_over, &counts);
        if shown.len() <= 1 || (text.len() <= PAGE_BYTES && crate::tool_output::fits(&text)) {
            break text;
        }
        shown.pop();
    };
    if !locked {
        let numbers: Vec<i64> = shown.iter().map(|open| open.proposal.number).collect();
        if !numbers.is_empty() {
            daily_list::mark_read(&tx, PROJECT, &numbers, policy.today).unwrap();
        }
        tx.commit().unwrap();
    }
    text
}

/// Everything the keeper's lists and answers leave in the store.
fn keeper_rows(f: &Fixture) -> Vec<String> {
    [
        "SELECT json_array(proposal_id,memory_id,memory_revision,status,last_listed_date) FROM keeper_proposals ORDER BY proposal_id",
        "SELECT json_array(item_id,pass_date,list_date,payload_json) FROM keeper_list_items ORDER BY item_id",
        "SELECT json_array(item_id,memory_id) FROM keeper_list_item_memories ORDER BY item_id,memory_id",
        "SELECT json_array(memory_id,last_revision,last_verdict) FROM keeper_memory_state ORDER BY memory_id",
        "SELECT json_array(list_date,sealed) FROM keeper_daily_lists ORDER BY list_date",
    ]
    .iter()
    .flat_map(|sql| {
        f.conn
            .prepare(sql)
            .unwrap()
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
    })
    .collect()
}

/// A checkout with one line, `main`, whose files hold `text`.
fn worktree(files: &[&str], text: &str) -> (tempfile::TempDir, Lines) {
    let folder = tempfile::tempdir().unwrap();
    for name in files {
        std::fs::write(folder.path().join(name), text).unwrap();
    }
    let lines = Lines {
        live: Vec::new(),
        shown: vec![Line {
            name: "main".into(),
            worktree: crate::dreamer::git_path::canonicalize_for_git(folder.path()).unwrap(),
            commit: "abc".into(),
        }],
    };
    (folder, lines)
}

fn watched(name: &str, text: &str) -> WatchedFile {
    use sha2::{Digest, Sha256};
    WatchedFile {
        line: "main".into(),
        path: name.into(),
        sha256: format!("{:x}", Sha256::digest(text)),
    }
}

/// Two stores with the same generated proposals get the same calls. One reads
/// its pages as the module does, the other in one transaction. Every page and
/// everything they leave in the store is the same.
#[test]
fn generated_pages_are_what_one_transaction_would_read_and_record() {
    use mc_dreamer::dreamer::tasks::keeper::proposals::tests::proposed_by;
    const FILES: [&str; 4] = ["a.txt", "b.txt", "c.txt", "d.txt"];
    let mut random = 0x2545_f491_4f6c_dd1d_u64;
    let mut next = |below: usize| {
        random ^= random << 13;
        random ^= random >> 7;
        random ^= random << 17;
        (random % below as u64) as usize
    };
    let (mut closed, mut held_back, mut listed) = (0, 0, 0);
    for _ in 0..12 {
        let (folder, lines) = worktree(&FILES, "original");
        let policy = |date: u32| Policy {
            lines: Some(&lines),
            ..policy(date)
        };
        let mut pair = [Fixture::new(), Fixture::new()];
        let memories = 20 + next(60) as i64;
        let runs: Vec<usize> = (0..memories).map(|_| next(3)).collect();
        let proposed: Vec<(i64, &str, Value, &str)> = (1..=memories)
            .map(|id| {
                let into = 1 + (id + next(memories as usize - 1) as i64) % memories;
                let mut fields = json!({"confidence": 60 + next(5), "note": "n".repeat(next(900))});
                let kind = match next(6) {
                    0 | 1 if into != id => {
                        fields["into"] = json!(into);
                        if next(2) == 0 {
                            fields["new_text"] = json!(format!("Text of both {id}."));
                        }
                        "merge"
                    }
                    2 => "retire",
                    3 => {
                        fields["new_text"] = json!(format!("Better {id}."));
                        "rewrite"
                    }
                    _ => {
                        fields["until"] = json!("Later");
                        if next(4) == 0 {
                            fields["until_date"] = json!("2026-12-10");
                        }
                        "end"
                    }
                };
                (id, kind, fields, FILES[next(FILES.len())])
            })
            .collect();
        for f in &pair {
            for id in 1..=memories {
                f.memory(id, "swe:architecture", &format!("Memory text {id}."));
            }
            for run in 0..3 {
                let ids: Vec<i64> = (1..=memories)
                    .filter(|id| runs[*id as usize - 1] == run)
                    .collect();
                proposed_by(f, &format!("run-{run}"), &ids);
            }
            for (id, kind, fields, file) in &proposed {
                let number = f.proposal(*id, kind, fields.clone(), &[watched(file, "original")]);
                item(f, 8 + (*id % 3) as u32, *id, number, kind);
            }
        }
        for round in 0..12 {
            match next(4) {
                // A file of some proposals changes, or changes back.
                0 => {
                    let text = ["original", "changed"][next(2)];
                    std::fs::write(folder.path().join(FILES[next(4)]), text).unwrap();
                }
                1 => {
                    let id = 1 + next(memories as usize) as i64;
                    let number: Option<i64> = pair[0]
                        .conn
                        .query_row(
                            "SELECT proposal_id FROM keeper_proposals WHERE memory_id=?1 AND status='open'",
                            [id],
                            |row| row.get(0),
                        )
                        .optional()
                        .unwrap();
                    if let Some(number) = number {
                        let call = if next(2) == 0 {
                            proposals::accept_call(id, number)
                        } else {
                            proposals::keep_call(id, number)
                        };
                        let answers = pair
                            .each_mut()
                            .map(|f| call_as(f, &call, &reader(), Some(&policy(11))));
                        assert_eq!(answers[0], answers[1]);
                    }
                }
                _ => {}
            }
            let offset = if next(2) == 0 {
                0
            } else {
                next(memories as usize)
            };
            let date = 11 + round / 4;
            let locked = next(4) == 0;
            let [ours, old] = &mut pair;
            let page = if locked {
                let db = ours.db();
                ours.conn.busy_timeout(std::time::Duration::ZERO).unwrap();
                db.with_connection(|conn| {
                    let _writer = conn
                        .transaction_with_behavior(TransactionBehavior::Immediate)
                        .unwrap();
                    call_as(ours, &next_call(offset), &reader(), Some(&policy(date))).unwrap()
                })
            } else {
                call_as(ours, &next_call(offset), &reader(), Some(&policy(date))).unwrap()
            };
            assert_eq!(page, in_one_transaction(old, offset, &policy(date), locked));
            assert_eq!(keeper_rows(ours), keeper_rows(old));
            held_back += usize::from(page.contains("held back"));
        }
        let count = |sql: &str| pair[0].scalar::<i64>(sql, []);
        closed += count("SELECT COUNT(*) FROM keeper_proposals WHERE status='superseded'");
        listed += count("SELECT COUNT(*) FROM keeper_proposals WHERE last_listed_date IS NOT NULL");
    }
    assert!(
        closed > 50 && held_back > 20 && listed > 50,
        "{closed} {held_back} {listed}"
    );
}

/// Runs `act` each time this thread is about to check a watched file, until
/// the guard is dropped.
struct WhileChecking;

impl WhileChecking {
    fn run(act: impl FnMut() + 'static) -> Self {
        mc_dreamer::dreamer::tasks::keeper::mirror::BEFORE_CHECK.set(Some(Box::new(act)));
        Self
    }
}

impl Drop for WhileChecking {
    fn drop(&mut self) {
        mc_dreamer::dreamer::tasks::keeper::mirror::BEFORE_CHECK.set(None);
    }
}

/// The store the way the module's own calls take it: a connection everybody
/// shares, taken for one step at a time.
struct SharedStore(std::sync::Arc<ContextDb>);

impl Store for SharedStore {
    fn with<T>(&mut self, work: impl FnOnce(&mut Connection) -> T) -> T {
        self.0.with_connection(work)
    }
}

/// While a page looks at the files behind its proposals, another chat can
/// save a memory, through the shared connection as well as from another
/// process. That changes nothing the page shows, so no file is read twice.
#[test]
fn others_can_write_while_a_page_checks_its_files() {
    use std::sync::atomic::{AtomicI64, Ordering};
    use std::sync::Arc;
    let (_folder, lines) = worktree(&["proof.txt"], "original");
    let policy = Policy {
        lines: Some(&lines),
        ..policy(11)
    };
    for shared in [true, false] {
        let f = Fixture::new();
        let mut expected = Vec::new();
        for id in 1..=3 {
            f.memory(id, "swe:architecture", &format!("Memory text {id}."));
            let number = f.proposal(id, "retire", json!({}), &[watched("proof.txt", "original")]);
            item(&f, 10, id, number, "retire");
            expected.push((id, number));
        }
        let store = Arc::new(f.db());
        let writer = if shared {
            Arc::clone(&store)
        } else {
            Arc::new(f.db())
        };
        writer
            .with_connection(|conn| conn.busy_timeout(std::time::Duration::ZERO))
            .unwrap();
        let saved = Arc::new(AtomicI64::new(0));
        let guard = WhileChecking::run({
            let saved = Arc::clone(&saved);
            move || {
                let id = 100 + saved.fetch_add(1, Ordering::SeqCst);
                writer
                    .with_connection(|conn| {
                        conn.execute(
                            "INSERT INTO memories(id,level,owner_id,category,origin_category,content,normalized_hash,
                               first_seen_at,created_at,updated_at,last_seen_at)
                             VALUES (?1,'project','another-project','swe:naming','NAMING',?1,?1,1,1,1,1)",
                            [id],
                        )
                    })
                    .expect("the store is free");
            }
        });
        let who = WRITER;
        let (page, memories) = read(
            &mut SharedStore(store),
            PROJECT,
            0,
            &policy,
            Access {
                reader: &reader(),
                categories: who.categories(),
            },
        )
        .unwrap();
        drop(guard);
        assert_eq!(shown(&page), expected);
        assert_eq!(memories.len(), expected.len(), "one memory per proposal");
        assert_eq!(saved.load(Ordering::SeqCst), 3, "one check per proposal");
        assert_eq!(
            f.scalar::<i64>(
                "SELECT COUNT(*) FROM keeper_proposals WHERE last_listed_date='2026-12-11'",
                []
            ),
            3
        );
    }
}

/// What happens to the proposals while their files are read shows on the
/// page, and only what the page shows counts as shown.
#[test]
fn a_page_shows_the_proposals_as_they_are_after_its_files_were_checked() {
    type Change = fn(&Connection);
    let changes: [Change; 5] = [
        // One is declined.
        |conn| {
            conn.execute_batch("UPDATE keeper_proposals SET status='declined' WHERE memory_id=2")
                .unwrap()
        },
        // One is closed because its memory got another text.
        |conn| {
            conn.execute_batch("UPDATE memories SET content='New.', revision=revision+1 WHERE id=1")
                .unwrap()
        },
        // One is no longer the keeper's to change.
        |conn| {
            conn.execute_batch("UPDATE memories SET safety_critical=1 WHERE id=3")
                .unwrap()
        },
        // A newer one contradicts one of them.
        |conn| {
            conn.execute_batch(
                "INSERT INTO keeper_proposals(project_id,memory_id,memory_revision,survivor_id,
                     survivor_revision,verdict_kind,payload_json,evidence_json)
                 SELECT project_id,5,1,1,1,'merge',
                     '{\"id\":5,\"verdict\":\"merge\",\"confidence\":99,\"note\":\"New.\",\"into\":1}','{}'
                   FROM keeper_proposals WHERE memory_id=1",
            )
            .unwrap()
        },
        // Something a page doesn't show.
        |conn| {
            conn.execute_batch("UPDATE memories SET retrieval_count=9 WHERE id=1")
                .unwrap()
        },
    ];
    let (_folder, lines) = worktree(&["proof.txt"], "original");
    let policy = Policy {
        lines: Some(&lines),
        ..policy(11)
    };
    for (at, change) in changes.into_iter().enumerate() {
        let [mut ours, mut after] = [(); 2].map(|()| {
            let f = Fixture::new();
            for id in 1..=5 {
                f.memory(id, "swe:architecture", &format!("Memory text {id}."));
            }
            for id in 1..=4 {
                let file = watched("proof.txt", if id == 4 { "other" } else { "original" });
                let number = f.proposal(id, "retire", json!({}), &[file]);
                item(&f, 10, id, number, "retire");
            }
            f
        });
        change(&after.conn);
        let expected = in_one_transaction(&mut after, 0, &policy, false);

        let other = ours.db();
        let mut change = Some(change);
        let guard = WhileChecking::run(move || {
            if let Some(change) = change.take() {
                other.with_connection(|conn| change(conn));
            }
        });
        let page = call_as(&mut ours, &read_call(), &reader(), Some(&policy)).unwrap();
        drop(guard);
        assert_eq!(page, expected, "change {at}");
        assert_eq!(keeper_rows(&ours), keeper_rows(&after), "change {at}");
    }
}

/// Proposals that change every time their files are read still end in a page,
/// and it shows them as they are.
#[test]
fn a_page_of_proposals_that_never_stop_changing_still_ends() {
    let (_folder, lines) = worktree(&["proof.txt"], "original");
    let policy = Policy {
        lines: Some(&lines),
        ..policy(11)
    };
    let mut f = Fixture::new();
    f.memory(1, "swe:architecture", "Memory text.");
    let number = f.proposal(1, "retire", json!({}), &[watched("proof.txt", "original")]);
    item(&f, 10, 1, number, "retire");
    let other = f.db();
    other
        .with_connection(|conn| conn.busy_timeout(std::time::Duration::ZERO))
        .unwrap();
    let changes = std::rc::Rc::new(std::cell::Cell::new(0));
    let guard = WhileChecking::run({
        let changes = changes.clone();
        move || {
            let changed = other.with_connection(|conn| {
                conn.execute(
                    "UPDATE keeper_proposals SET payload_json=json_set(payload_json,'$.note','Note '||?1)",
                    [changes.get() + 1],
                )
            });
            // The last look happens while the store waits.
            if changed.is_ok() {
                changes.set(changes.get() + 1);
            }
        }
    });
    let page = call_as(&mut f, &read_call(), &reader(), Some(&policy)).unwrap();
    drop(guard);
    assert_eq!(changes.get(), RETRIES as i64 + 1);
    assert!(
        page.contains(&format!("  note: Note {}\n", changes.get())),
        "{page}"
    );
    assert_eq!(
        f.scalar::<String>("SELECT last_listed_date FROM keeper_proposals", []),
        "2026-12-11"
    );
}

/// What a page does while the store waits depends on what it shows, not on
/// how many proposals the project has open.
#[test]
fn a_pages_write_does_not_grow_with_the_open_proposals() {
    let written = |open: i64| -> Vec<String> {
        let mut f = Fixture::new();
        for id in 1..=open {
            proposed(&f, 10, id, "retire", 90, json!({}));
        }
        let work = crate::sql_work::SqlWork::watch(&mut f.conn);
        assert_eq!(shown(&read_page(&mut f, 0, 11)).len(), PAGE_PROPOSALS);
        let statements = work.take().statements;
        let from = statements
            .iter()
            .position(|sql| sql.starts_with("BEGIN IMMEDIATE"))
            .unwrap();
        statements[from..].to_vec()
    };
    let few = written(PAGE_PROPOSALS as i64);
    assert!(few.len() <= 5 + 3 * PAGE_PROPOSALS, "{}", few.len());
    assert_eq!(few, written(216));
}
