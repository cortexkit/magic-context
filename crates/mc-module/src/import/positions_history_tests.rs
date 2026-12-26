//! Stored ordinals read through the message history Magic Context 0.49
//! recorded (`message_history_source`): a converted OpenCode 1 chat whose
//! summaries are already in the runner list's numbering, and an OpenCode 2
//! chat whose list numbers rows 0.49 didn't.

use super::*;
use serde_json::json;

const SESSION: &str = "s";

/// One summary: sequence, first and last ordinal, first and last id.
type Stored<'a> = (i64, i64, i64, &'a str, &'a str);

/// Each summary as (first, last, first id, last id).
type Mapped = Vec<(i64, i64, String, String)>;

fn list(rows: &[(&str, Option<u64>)]) -> ImportList {
    let messages = rows
        .iter()
        .map(|(mid, entry)| json!({"mid": mid, "entry": entry}))
        .collect::<Vec<_>>();
    let (mid, ordinal) = rows
        .iter()
        .rev()
        .find_map(|(mid, entry)| entry.map(|entry| ((*mid).to_owned(), entry)))
        .unwrap();
    ImportList {
        messages: serde_json::from_value(json!(messages)).unwrap(),
        tag_floor: None,
        newest: Some(super::super::list::ListNewest {
            ordinal,
            mid,
            digest: None,
        }),
    }
}

/// A 0.49 store with `summaries` under `harness` and `recorded` as the
/// ordinals 0.49 gave its messages (under `opencode2`, as a chat moved to
/// OpenCode 2 records them).
fn snapshot(harness: &str, summaries: &[Stored<'_>], recorded: &[(&str, i64)]) -> Connection {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(
        "CREATE TABLE compartments (id INTEGER, session_id TEXT, harness TEXT, sequence INTEGER,
           start_message INTEGER, end_message INTEGER, start_message_id TEXT, end_message_id TEXT);
         CREATE TABLE tags (session_id TEXT, harness TEXT);
         CREATE TABLE message_history_source (session_id TEXT, harness TEXT,
           message_ordinal INTEGER, message_id TEXT);",
    )
    .unwrap();
    for (sequence, start, end, start_id, end_id) in summaries {
        db.execute(
            "INSERT INTO compartments VALUES (?1, ?2, ?3, ?1, ?4, ?5, ?6, ?7)",
            params![sequence, SESSION, harness, start, end, start_id, end_id],
        )
        .unwrap();
    }
    for (mid, ordinal) in recorded {
        db.execute(
            "INSERT INTO message_history_source VALUES (?1, 'opencode2', ?2, ?3)",
            params![SESSION, ordinal, mid],
        )
        .unwrap();
    }
    db
}

/// An OpenCode 1 store holding `messages` in this order.
fn opencode1(dir: &tempfile::TempDir, messages: &[&str]) -> std::path::PathBuf {
    let path = dir.path().join("opencode.db");
    let db = Connection::open(&path).unwrap();
    db.execute_batch(
        "CREATE TABLE message (id TEXT, session_id TEXT, time_created INTEGER, data TEXT);",
    )
    .unwrap();
    for (at, mid) in messages.iter().enumerate() {
        db.execute(
            "INSERT INTO message(id, session_id, time_created) VALUES (?1, ?2, ?3)",
            params![mid, SESSION, at as i64],
        )
        .unwrap();
    }
    path
}

fn mapped(positions: &Positions<'_>) -> Mapped {
    positions
        .summaries
        .iter()
        .map(|s| {
            (
                s.start_message,
                s.end_message,
                s.start_message_id.clone(),
                s.end_message_id.clone(),
            )
        })
        .collect()
}

fn row(first: i64, last: i64, first_id: &str, last_id: &str) -> (i64, i64, String, String) {
    (first, last, first_id.into(), last_id.into())
}

fn source() -> Source {
    Source {
        harness: "opencode2".into(),
        session: SESSION.into(),
    }
}

/// Map a converted OpenCode 1 chat whose OpenCode 1 store holds `v1`.
fn converted(
    v1: &[&str],
    list: &ImportList,
    summaries: &[Stored<'_>],
    recorded: &[(&str, i64)],
) -> Result<Mapped, Refusal> {
    let dir = tempfile::tempdir().unwrap();
    let database = opencode1(&dir, v1);
    let db = snapshot("opencode", summaries, recorded);
    let positions = build(&db, &source(), list, Some(&database))?;
    Ok(mapped(&positions))
}

#[track_caller]
fn assert_refused(result: Result<Mapped, Refusal>, cause: ListMismatchCause, text: &str) {
    match result {
        Err(Refusal::ListMismatch { message, detail }) => {
            assert_eq!(detail.cause, cause, "{message}");
            assert!(message.contains(text), "{message}");
        }
        other => panic!("expected {cause:?}, got {other:?}"),
    }
}

// OpenCode 1 holds a row `c` that OpenCode 2 dropped, and nothing in the old
// store says that it is a finished summary. The plugin's numbering counts it, so from m3 on it is one ahead of the stored ordinals,
// which 0.49 recorded in the list's numbering.
const V1: [&str; 6] = ["m1", "m2", "c", "m3", "m4", "m5"];
const LISTED: [(&str, Option<u64>); 5] = [
    ("m1", Some(1)),
    ("m2", Some(2)),
    ("m3", Some(3)),
    ("m4", Some(4)),
    ("m5", Some(5)),
];
const RECORDED: [(&str, i64); 5] = [("m1", 1), ("m2", 2), ("m3", 3), ("m4", 4), ("m5", 5)];

#[test]
fn a_converted_summary_in_list_numbering_anchors_by_its_recorded_ids() {
    assert_eq!(
        converted(
            &V1,
            &list(&LISTED),
            &[(1, 1, 2, "m1", "m2"), (2, 3, 5, "m3", "m5")],
            &RECORDED,
        )
        .unwrap(),
        [row(1, 2, "m1", "m2"), row(3, 5, "m3", "m5")]
    );
}

#[test]
fn a_converted_summary_without_recorded_history_anchors_by_its_own_ids() {
    let summaries = [(1, 1, 2, "m1", "m2"), (2, 3, 5, "m3", "m5")];
    assert_eq!(
        converted(&V1, &list(&LISTED), &summaries, &[]).unwrap(),
        [row(1, 2, "m1", "m2"), row(3, 5, "m3", "m5")]
    );
    // An id that isn't listed proves nothing: the plugin's refusal stands.
    let summaries = [
        (1, 1, 2, "m1", "m2"),
        (2, 3, 4, "m3", "gone"),
        (3, 5, 5, "m5", "m5"),
    ];
    assert_refused(
        converted(&V1, &list(&LISTED), &summaries, &[]),
        ListMismatchCause::OrdinalUnanchored,
        "Summary 2 boundary ids",
    );
}

#[test]
fn a_converted_boundary_on_a_dropped_row_moves_to_the_next_listed_row() {
    // `f` is a finished summary OpenCode 2 dropped and 0.49 never numbered;
    // the plugin's numbering counts it. 0.49 did record the compaction row
    // `c`, which the list leaves out, and a summary starts on it.
    let v1 = ["m1", "f", "m2", "c", "m3", "m4"];
    let listed = [
        ("m1", Some(1)),
        ("m2", Some(2)),
        ("m3", Some(3)),
        ("m4", Some(4)),
    ];
    let recorded = [("m1", 1), ("m2", 2), ("c", 3), ("m3", 4), ("m4", 5)];
    assert_eq!(
        converted(
            &v1,
            &list(&listed),
            &[(1, 1, 2, "m1", "m2"), (2, 3, 5, "c", "m4")],
            &recorded,
        )
        .unwrap(),
        [row(1, 2, "m1", "m2"), row(3, 4, "m3", "m4")]
    );
}

// The conversion split m3's system-added text into a `synthetic` row `s3`
// after it. 0.49 numbered `s3` and stored its ordinal as the end of the
// summary whose end id names m3.
const SPLIT_V1: [&str; 5] = ["m1", "c", "m3", "m4", "m5"];
const SPLIT_LISTED: [(&str, Option<u64>); 5] = [
    ("m1", Some(1)),
    ("m3", Some(2)),
    ("s3", Some(3)),
    ("m4", Some(4)),
    ("m5", Some(5)),
];
const SPLIT_RECORDED: [(&str, i64); 5] = [("m1", 1), ("m3", 2), ("s3", 3), ("m4", 4), ("m5", 5)];

#[test]
fn a_converted_summary_ending_on_its_split_row_covers_that_row() {
    assert_eq!(
        converted(
            &SPLIT_V1,
            &list(&SPLIT_LISTED),
            &[
                (1, 1, 1, "m1", "m1"),
                (2, 2, 3, "m3", "m3"),
                (3, 4, 5, "m4", "m5")
            ],
            &SPLIT_RECORDED,
        )
        .unwrap(),
        [
            row(1, 1, "m1", "m1"),
            row(2, 3, "m3", "s3"),
            row(4, 5, "m4", "m5")
        ]
    );
}

#[test]
fn a_converted_stored_end_on_the_next_ordinary_row_ends_at_its_id() {
    // The stored end 3 names m4, the row right after the end id's m3. Only a
    // row the conversion split off m3 belongs to m3; m4 is a message of its
    // own, so the summary's ids and ordinals disagree. The ids decide, and m4
    // stays uncovered.
    let v1 = ["m1", "c", "m3", "m4", "m5"];
    let listed = [
        ("m1", Some(1)),
        ("m3", Some(2)),
        ("m4", Some(3)),
        ("m5", Some(4)),
    ];
    let recorded = [("m1", 1), ("m3", 2), ("m4", 3), ("m5", 4)];
    assert_eq!(
        converted(
            &v1,
            &list(&listed),
            &[
                (1, 1, 1, "m1", "m1"),
                (2, 2, 3, "m3", "m3"),
                (3, 4, 4, "m5", "m5"),
            ],
            &recorded,
        )
        .unwrap(),
        [
            row(1, 1, "m1", "m1"),
            row(2, 2, "m3", "m3"),
            row(4, 4, "m5", "m5")
        ]
    );
}

#[test]
fn a_converted_gap_between_summaries_stays_uncovered() {
    // m3 lies between two summaries whose stored ordinals leave it out.
    assert_eq!(
        converted(
            &V1,
            &list(&LISTED),
            &[(1, 1, 2, "m1", "m2"), (2, 4, 5, "m4", "m5")],
            &RECORDED,
        )
        .unwrap(),
        [row(1, 2, "m1", "m2"), row(4, 5, "m4", "m5")]
    );
}

#[test]
fn converted_summaries_out_of_order_still_refuse() {
    assert_refused(
        converted(
            &V1,
            &list(&LISTED),
            &[(1, 1, 2, "m1", "m2"), (2, 2, 5, "m2", "m5")],
            &RECORDED,
        ),
        ListMismatchCause::OrdinalUnanchored,
        "Summary 2 does not follow the preceding range.",
    );
}

// An OpenCode 2 chat: the list numbers a `model-switched` row `sw` that 0.49
// didn't, and the newest message `n` arrived after 0.49 last recorded.
const OC2_LISTED: [(&str, Option<u64>); 6] = [
    ("m1", Some(1)),
    ("m2", Some(2)),
    ("sw", Some(3)),
    ("m3", Some(4)),
    ("m4", Some(5)),
    ("n", Some(6)),
];
const OC2_RECORDED: [(&str, i64); 4] = [("m1", 1), ("m2", 2), ("m3", 3), ("m4", 4)];

#[test]
fn an_opencode2_ordinal_after_an_unnumbered_row_lands_on_its_recorded_message() {
    let list = list(&OC2_LISTED);
    let db = snapshot("opencode2", &[(1, 1, 2, "m1", "m2")], &OC2_RECORDED);
    let positions = build(&db, &source(), &list, None).unwrap();
    assert_eq!(mapped(&positions), [row(1, 2, "m1", "m2")]);
    // An event range over 0.49's m3..m4 and a note anchored on its m3.
    assert_eq!(positions.range("opencode2", 3, 4), Some((4, 5)));
    assert_eq!(positions.ordinal("opencode2", 3), Some(4));
    // 0.49 never numbered past m4, so ordinal 5 names no message: it must not
    // land on m4's entry or on the newest message.
    assert_eq!(positions.ordinal("opencode2", 5), None);
    assert_eq!(positions.ordinal("opencode2", 6), None);
    assert_eq!(positions.range("opencode2", 4, 6), Some((5, 5)));
}

#[test]
fn an_opencode2_chat_with_only_notes_still_translates_its_ordinals() {
    let list = list(&OC2_LISTED);
    let db = snapshot("opencode2", &[], &OC2_RECORDED);
    let positions = build(&db, &source(), &list, None).unwrap();
    assert_eq!(positions.ordinal("opencode2", 3), Some(4));
    assert_eq!(positions.ordinal("opencode2", 5), None);
}

#[test]
fn an_opencode2_chat_whose_history_matches_the_list_keeps_identity() {
    let listed = [
        ("m1", Some(1)),
        ("m2", Some(2)),
        ("m3", Some(3)),
        ("n", Some(4)),
    ];
    let list = list(&listed);
    let recorded = [("m1", 1), ("m2", 2), ("m3", 3)];
    let db = snapshot("opencode2", &[(1, 1, 2, "m1", "m2")], &recorded);
    let positions = build(&db, &source(), &list, None).unwrap();
    assert_eq!(positions.range("opencode2", 3, 4), Some((3, 4)));
    assert_eq!(positions.ordinal("opencode2", 4), Some(4));
}

/// The rows OpenCode 1 holds beside the person's and the agent's messages, and
/// what the plugin's own rule says about each: only `summary: true` together
/// with `finish: "stop"` has no number.
#[test]
fn only_a_finished_summary_of_the_old_store_has_no_number() {
    let list = list(&LISTED);
    let summaries: [Stored<'_>; 2] = [(0, 1, 2, "m1", "m2"), (1, 3, 5, "m3", "m5")];
    for (data, has_number) in [
        (
            r#"{"role":"assistant","summary":true,"finish":"stop"}"#,
            false,
        ),
        (
            r#"{"role":"assistant","summary":true,"finish":"stop","error":{"name":"x"}}"#,
            false,
        ),
        (
            r#"{"role":"assistant","summary":true,"finish":"length"}"#,
            true,
        ),
        (r#"{"role":"assistant","summary":true}"#, true),
        (
            r#"{"role":"assistant","summary":false,"finish":"stop"}"#,
            true,
        ),
        (
            r#"{"role":"user","summary":{"title":"t","diffs":[]},"finish":"stop"}"#,
            true,
        ),
        (r#"{"role":"assistant","finish":"stop"}"#, true),
        ("not json", true),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let database = opencode1(&dir, &V1);
        Connection::open(&database)
            .unwrap()
            .execute("UPDATE message SET data = ?1 WHERE id = 'c'", [data])
            .unwrap();
        // Nothing recorded the numbers: a chat nobody opened since 0.49 began
        // to keep them.
        let db = snapshot("opencode", &summaries, &[]);
        let positions = build(&db, &source(), &list, Some(&database)).unwrap();
        assert_eq!(
            mapped(&positions),
            [row(1, 2, "m1", "m2"), row(3, 5, "m3", "m5")],
            "{data}"
        );
        // A bare number, such as a note's anchor or a search passage, has a
        // place only while the plugin's numbering fits. With a number for `c`
        // it doesn't, and the summaries lie where their ids are.
        let expected = (!has_number).then_some(5);
        assert_eq!(positions.ordinal("opencode", 5), expected, "{data}");
    }
}
