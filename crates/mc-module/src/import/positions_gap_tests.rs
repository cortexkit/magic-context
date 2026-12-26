//! A summary that covers a message the runner's import list leaves out. The
//! list carries only what the model is sent, so an empty user message has no
//! row; the rows around it keep their stored ordinals.

use super::*;
use serde_json::json;

const SESSION: &str = "s";

/// One summary: sequence, first and last ordinal, first and last id.
type Stored<'a> = (i64, i64, i64, &'a str, &'a str);

/// A list of `m1..=m{newest}` at entries equal to their numbers, without the
/// rows numbered in `omitted`.
fn list_without(newest: u64, omitted: &[u64]) -> ImportList {
    let rows: Vec<_> = (1..=newest)
        .filter(|n| !omitted.contains(n))
        .map(|n| (format!("m{n}"), Some(n)))
        .collect();
    list(&rows)
}

fn list(rows: &[(String, Option<u64>)]) -> ImportList {
    let messages = rows
        .iter()
        .map(|(mid, entry)| json!({"mid": mid, "entry": entry}))
        .collect::<Vec<_>>();
    let (mid, ordinal) = rows
        .iter()
        .rev()
        .find_map(|(mid, entry)| entry.map(|entry| (mid.clone(), entry)))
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

fn snapshot(summaries: &[Stored<'_>]) -> Connection {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(
        "CREATE TABLE compartments (id INTEGER, session_id TEXT, harness TEXT, sequence INTEGER,
           start_message INTEGER, end_message INTEGER, start_message_id TEXT, end_message_id TEXT);
         CREATE TABLE tags (session_id TEXT, harness TEXT);",
    )
    .unwrap();
    for (sequence, start, end, start_id, end_id) in summaries {
        db.execute(
            "INSERT INTO compartments VALUES (?1, ?2, 'opencode2', ?1, ?3, ?4, ?5, ?6)",
            params![sequence, SESSION, start, end, start_id, end_id],
        )
        .unwrap();
    }
    db
}

/// Each summary as (first, last, first id, last id, covers rows).
type Mapped = Vec<(i64, i64, String, String, bool)>;

fn mapped(summaries: &[SummaryPosition]) -> Mapped {
    summaries
        .iter()
        .map(|s| {
            (
                s.start_message,
                s.end_message,
                s.start_message_id.clone(),
                s.end_message_id.clone(),
                s.covered_rows.is_some(),
            )
        })
        .collect()
}

/// Map an OpenCode 2 chat's stored summaries onto `list`, which uses the
/// stored ordinals as its entries.
fn native(list: &ImportList, summaries: &[Stored<'_>]) -> Result<Mapped, Refusal> {
    let source = Source {
        harness: "opencode2".into(),
        session: SESSION.into(),
    };
    let positions = build(&snapshot(summaries), &source, list, None)?;
    Ok(mapped(&positions.summaries))
}

fn row(first: i64, last: i64, first_id: &str, last_id: &str) -> (i64, i64, String, String, bool) {
    (first, last, first_id.into(), last_id.into(), true)
}

fn detached() -> (i64, i64, String, String, bool) {
    (0, 0, String::new(), String::new(), false)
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

#[test]
fn a_summary_starting_on_an_unlisted_message_starts_at_the_next_listed_row() {
    let list = list_without(6, &[3]);
    assert_eq!(
        native(&list, &[(1, 3, 5, "m3", "m5")]).unwrap(),
        [row(4, 5, "m4", "m5")]
    );
}

#[test]
fn a_summary_ending_on_an_unlisted_message_ends_at_the_previous_listed_row() {
    // The later summary keeps the first from being dropped as trailing
    // history the list has not reached.
    let list = list_without(6, &[4]);
    assert_eq!(
        native(&list, &[(1, 2, 4, "m2", "m4"), (2, 5, 6, "m5", "m6")]).unwrap(),
        [row(2, 3, "m2", "m3"), row(5, 6, "m5", "m6")]
    );
}

#[test]
fn a_summary_keeps_its_range_around_an_unlisted_interior_message() {
    let list = list_without(6, &[3, 4]);
    assert_eq!(
        native(&list, &[(1, 2, 5, "m2", "m5")]).unwrap(),
        [row(2, 5, "m2", "m5")]
    );
}

#[test]
fn a_summary_of_only_unlisted_messages_keeps_its_text_detached() {
    let list = list_without(6, &[2, 3]);
    assert_eq!(
        native(&list, &[(1, 2, 3, "m2", "m3"), (2, 4, 6, "m4", "m6")]).unwrap(),
        [detached(), row(4, 6, "m4", "m6")]
    );
}

#[test]
fn a_summary_of_only_unlisted_messages_after_a_mapped_one_refuses() {
    // The copy writes detached summaries first, which would move this one
    // ahead of the history it follows.
    let list = list_without(6, &[2, 3]);
    assert_refused(
        native(
            &list,
            &[
                (1, 1, 1, "m1", "m1"),
                (2, 2, 3, "m2", "m3"),
                (3, 4, 6, "m4", "m6"),
            ],
        ),
        ListMismatchCause::InteriorGap,
        "Summary 2 covers an ordinal with no listed row.",
    );
}

#[test]
fn a_summary_whose_ids_are_listed_at_other_ordinals_sits_at_its_ids() {
    // Ordinal 2 has no row, but its stored id is listed at entry 3: the list
    // is numbered differently from the stored history.
    let rows = [("m1", 1), ("m2", 3), ("m3", 4), ("m4", 5)]
        .map(|(mid, entry)| (mid.to_owned(), Some(entry)));
    assert_eq!(
        native(&list(&rows), &[(1, 2, 4, "m2", "m3")]).unwrap(),
        [row(3, 4, "m2", "m3")]
    );
    // The same for an end on an unlisted ordinal whose id is listed earlier.
    let rows = [("m1", 1), ("m2", 2), ("m3", 3), ("m5", 5)]
        .map(|(mid, entry)| (mid.to_owned(), Some(entry)));
    assert_eq!(
        native(
            &list(&rows),
            &[(1, 1, 4, "m1", "m3"), (2, 5, 5, "m5", "m5")],
        )
        .unwrap(),
        [row(1, 3, "m1", "m3"), row(5, 5, "m5", "m5")]
    );
}

#[test]
fn a_summary_behind_a_missing_row_ends_at_its_own_last_message() {
    // m3 is missing and the rows after it moved up one: entry 4 now holds m5.
    let rows = [("m1", 1), ("m2", 2), ("m4", 3), ("m5", 4), ("m6", 5)]
        .map(|(mid, entry)| (mid.to_owned(), Some(entry)));
    assert_eq!(
        native(
            &list(&rows),
            &[(1, 2, 4, "m2", "m4"), (2, 5, 5, "m6", "m6")],
        )
        .unwrap(),
        [row(2, 3, "m2", "m4"), row(5, 5, "m6", "m6")]
    );
}

#[test]
fn a_boundary_listed_nowhere_at_a_listed_ordinal_still_refuses() {
    // Entry 2 is m2, and the id that the summary begins with isn't listed:
    // neither the numbers nor the ids say where it lies.
    let list = list_without(6, &[]);
    assert_refused(
        native(&list, &[(1, 2, 4, "gone", "m4"), (2, 5, 6, "m5", "m6")]),
        ListMismatchCause::OrdinalUnanchored,
        "Summary 1 boundary ids",
    );
}

/// Map summaries through the OpenCode 1 plugin's numbering of `converted`,
/// the session's full message order with entries from `list`.
fn plugin(
    list: &ImportList,
    converted: &[(&str, Option<u64>)],
    summaries: &[Stored<'_>],
) -> Result<Mapped, Refusal> {
    let mut out = Positions::empty(&list.messages);
    let newest = validate_list(list, &mut out)?;
    let converted: Vec<HostMessage> = serde_json::from_value(json!(converted
        .iter()
        .map(|(mid, entry)| json!({"mid": mid, "entry": entry}))
        .collect::<Vec<_>>()))
    .unwrap();
    let numbering = Numbering::opencode(&converted, &newest).map_err(numbering_error)?;
    let summaries = summaries
        .iter()
        .map(|(sequence, start, end, start_id, end_id)| StoredSummary {
            id: *sequence,
            range: (
                *sequence,
                *start,
                *end,
                (*start_id).into(),
                (*end_id).into(),
            ),
        })
        .collect();
    let positions = translate_summaries(
        &out,
        "opencode",
        &Mapping::Plugin(numbering),
        summaries,
        &[],
        &HashSet::new(),
        &mut false,
    )?;
    Ok(mapped(&positions))
}

const CONVERTED: [(&str, Option<u64>); 6] = [
    ("m1", Some(1)),
    ("m2", Some(2)),
    ("m3", None),
    ("m4", Some(4)),
    ("m5", Some(5)),
    ("m6", Some(6)),
];

#[test]
fn a_plugin_summary_starting_on_an_unlisted_message_starts_at_the_next_listed_row() {
    let list = list_without(6, &[3]);
    assert_eq!(
        plugin(&list, &CONVERTED, &[(1, 3, 5, "m3", "m5")]).unwrap(),
        [row(4, 5, "m4", "m5")]
    );
    assert_eq!(
        plugin(&list, &CONVERTED, &[(1, 1, 3, "m1", "m3")]).unwrap(),
        [row(1, 2, "m1", "m2")]
    );
    assert_eq!(
        plugin(&list, &CONVERTED, &[(1, 3, 3, "m3", "m3")]).unwrap(),
        [detached()]
    );
}

#[test]
fn a_plugin_summary_still_refuses_a_listed_row_without_an_entry_or_a_moved_boundary() {
    // m3 is listed but has no entry: the list places it, and not where the
    // plugin's numbering needs a row.
    let mut rows: Vec<_> = (1..=6).map(|n| (format!("m{n}"), Some(n))).collect();
    rows[2].1 = None;
    assert_refused(
        plugin(&list(&rows), &CONVERTED, &[(1, 3, 5, "m3", "m5")]),
        ListMismatchCause::InteriorGap,
        "covers an ordinal with no listed row",
    );
    // The stored start names a listed row other than the plugin's message 3.
    assert_refused(
        plugin(&list_without(6, &[3]), &CONVERTED, &[(1, 3, 5, "m4", "m5")]),
        ListMismatchCause::OrdinalUnanchored,
        "Summary 1 boundary ids",
    );
}
