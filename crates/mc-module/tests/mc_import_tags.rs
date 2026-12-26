use std::{future::ready, path::Path};

use mc_module::import::{
    list, positions, tags,
    wire::{Destination, ListMismatchCause, ListRef, Refusal, Source},
};
use mc_module::move_renumber::{HostMessage, PiRow};
use rusqlite::{params, Connection};
use serde_json::{json, Value};

const SESSION: &str = "fixture-source-session";
type ResolvedAddress<'a> = (i64, &'static str, &'a str, &'a str, Option<u64>);

fn snapshot() -> Connection {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(&include_str!("../testdata/context-schema.sql").replace(":applied_at", "0"))
        .unwrap();
    db
}

fn source(harness: &str) -> Source {
    Source {
        harness: harness.into(),
        session: SESSION.into(),
    }
}

fn tag(
    db: &Connection,
    harness: &str,
    old: i64,
    kind: &str,
    key: &str,
    tool_owner: Option<&str>,
) -> i64 {
    db.execute(
        "INSERT INTO tags (session_id, harness, tag_number, type, message_id, tool_owner_message_id,
                           status, drop_mode)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'dropped', 'full')",
        params![SESSION, harness, old, kind, key, tool_owner],
    )
    .unwrap();
    db.last_insert_rowid()
}

fn list(rows: Value) -> list::ImportList {
    let messages: Vec<HostMessage> = serde_json::from_value(rows).unwrap();
    let newest = messages.last().map(|row| list::ListNewest {
        ordinal: row.entry.unwrap(),
        mid: row.mid.clone(),
        digest: None,
    });
    list::ImportList {
        messages,
        tag_floor: None,
        newest,
    }
}

fn build(
    db: &Connection,
    harness: &str,
    list: &list::ImportList,
    floor: u64,
    opencode1: Option<&Path>,
) -> Result<tags::TagPlan, Refusal> {
    let source = source(harness);
    let positions = positions::build(db, &source, list, opencode1)?;
    tags::build(Some(db), &source, &positions, floor)
}

fn resolved<'a>(list: &'a list::ImportList, plan: &tags::TagPlan) -> Vec<ResolvedAddress<'a>> {
    plan.resolved
        .iter()
        .map(|tag| {
            let row = &list.messages[tag.row];
            (
                tag.id,
                tag.harness,
                row.mid.as_str(),
                row.parts[tag.part].part.as_str(),
                tag.number,
            )
        })
        .collect()
}

fn assert_numbers_mismatch(result: Result<tags::TagPlan, Refusal>, floor: u64) {
    match result.unwrap_err() {
        Refusal::NumbersMismatch { detail, .. } => assert_eq!(detail.floor, floor),
        other => panic!("expected numbers_mismatch, got {other:?}"),
    }
}

#[test]
fn tag_resolution_uses_owner_call_and_whole_part_positions() {
    let db = snapshot();
    let text = tag(&db, "opencode2", 7, "message", "old:a:p3", None);
    let file = tag(&db, "opencode2", 8, "file", "old:a:file4", None);
    let first_call = tag(&db, "opencode2", 9, "tool", "shared", Some("old:a"));
    let second_call = tag(&db, "opencode2", 10, "tool", "b\0shared", None);
    tag(&db, "opencode2", 11, "tool", "c\0shared", None);
    tag(&db, "opencode2", 12, "message", "missing:p0", None);
    tag(&db, "opencode2", 13, "file", "b:file2", None);
    let list = list(json!([
        {"mid":"a", "source_mid":"old:a", "entry":1, "parts":[
            {"part":"step", "kind":"step_start"},
            {"part":"why", "kind":"reasoning"},
            {"part":"call-a", "kind":"tool_call", "call_id":"shared"},
            {"part":"answer", "kind":"text"},
            {"part":"picture", "kind":"file"}
        ], "numbers":[{"part":2,"number":40},{"part":3,"number":43}]},
        {"mid":"b", "entry":2, "parts":[{"part":"call-b", "kind":"tool_call", "call_id":"shared"}],
         "numbers":[{"part":0,"number":47}]},
        {"mid":"c", "entry":3, "parts":[{"part":"result", "kind":"tool_result", "call_id":"shared"},
                                           {"part":"text", "kind":"text"}],
         "numbers":[{"part":1,"number":50}]}
    ]));

    let plan = build(&db, "opencode2", &list, 20, None).unwrap();
    assert_eq!((plan.floor, plan.tag_checkpoint), (20, 50));
    assert_eq!((plan.tags_left_out, plan.tags_unresolved), (1, 3));
    assert_eq!(
        resolved(&list, &plan),
        [
            (text, "opencode2", "a", "answer", Some(43)),
            (file, "opencode2", "a", "picture", None),
            (first_call, "opencode2", "a", "call-a", Some(40)),
            (second_call, "opencode2", "b", "call-b", Some(47)),
        ],
    );
}

#[test]
fn mixed_open_code_prefers_v2_payload_but_floor_spans_all_harnesses() {
    let db = snapshot();
    tag(&db, "opencode", 1, "message", "m:p0", None);
    tag(&db, "opencode", 2, "file", "m:file1", None);
    let unique = tag(&db, "opencode", 3, "message", "m:p2", None);
    let winner = tag(&db, "opencode2", 4, "message", "m:p0", None);
    let unnumbered = tag(&db, "opencode2", 5, "file", "m:file1", None);
    tag(&db, "pi", 100, "message", "m:p2", None);
    db.execute(
        "INSERT INTO tags (session_id, tag_number) VALUES ('other-session', 200)",
        [],
    )
    .unwrap();
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("opencode.db");
    let oc1 = Connection::open(&path).unwrap();
    oc1.execute_batch(
        "CREATE TABLE message (id TEXT, session_id TEXT, time_created INTEGER, data TEXT)",
    )
    .unwrap();
    oc1.execute(
        "INSERT INTO message(id, session_id, time_created) VALUES ('m', ?1, 1)",
        [SESSION],
    )
    .unwrap();

    let list = list(json!([
        {"mid":"m", "entry":1, "parts":[{"part":"a","kind":"text"},
             {"part":"b","kind":"file"}, {"part":"c","kind":"text"}],
         "numbers":[{"part":0,"number":101},{"part":2,"number":102}]}
    ]));
    let plan = build(&db, "opencode2", &list, 10, Some(&path)).unwrap();
    assert_eq!((plan.floor, plan.tag_checkpoint), (100, 102));
    assert_eq!((plan.tags_left_out, plan.tags_unresolved), (2, 1));
    assert_eq!(
        resolved(&list, &plan),
        [
            (winner, "opencode2", "m", "a", Some(101)),
            (unnumbered, "opencode2", "m", "b", None),
            (unique, "opencode", "m", "c", Some(102)),
        ]
    );
}

/// The person went back to OpenCode 1 after OpenCode 2 had converted the chat:
/// the tags given last say what was dropped in the end.
#[test]
fn the_tags_of_the_program_that_tagged_last_win() {
    let db = snapshot();
    let before = tag(&db, "opencode", 1, "message", "m:p0", None);
    let on_v2 = tag(&db, "opencode2", 2, "message", "m:p0", None);
    let only_v2 = tag(&db, "opencode2", 3, "file", "m:file1", None);
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("opencode.db");
    Connection::open(&path)
        .unwrap()
        .execute_batch(&format!(
            "CREATE TABLE message (id TEXT, session_id TEXT, time_created INTEGER, data TEXT);
             INSERT INTO message(id, session_id, time_created) VALUES ('m', '{SESSION}', 1), ('n', '{SESSION}', 2);"
        ))
        .unwrap();
    let list = list(json!([
        {"mid":"m", "entry":1, "parts":[{"part":"a","kind":"text"},{"part":"b","kind":"file"}],
         "numbers":[{"part":0,"number":101},{"part":1,"number":102}]},
        {"mid":"n", "entry":2, "parts":[{"part":"c","kind":"text"}],
         "numbers":[{"part":0,"number":103}]}
    ]));

    let plan = build(&db, "opencode2", &list, 10, Some(&path)).unwrap();
    assert_eq!(
        resolved(&list, &plan),
        [
            (on_v2, "opencode2", "m", "a", Some(101)),
            (only_v2, "opencode2", "m", "b", Some(102)),
        ]
    );

    let later = tag(&db, "opencode", 4, "message", "n:p0", None);
    let plan = build(&db, "opencode2", &list, 10, Some(&path)).unwrap();
    assert_eq!(
        resolved(&list, &plan),
        [
            (before, "opencode", "m", "a", Some(101)),
            (later, "opencode", "n", "c", Some(103)),
            (only_v2, "opencode2", "m", "b", Some(102)),
        ]
    );
}

#[test]
fn refuses_number_at_effective_floor_and_reports_it() {
    let db = snapshot();
    let list = list(json!([
        {"mid":"u", "entry":1, "parts":[{"part":"a","kind":"text"}],
         "numbers":[{"part":0,"number":41}]}
    ]));
    // The request floor alone permits 41 until a tag arrives after check.
    assert_eq!(
        build(&db, "opencode2", &list, 40, None)
            .unwrap()
            .tag_checkpoint,
        41
    );
    tag(&db, "pi", 41, "message", "elsewhere:p0", None);
    assert_numbers_mismatch(build(&db, "opencode2", &list, 40, None), 41);
    assert_numbers_mismatch(build(&db, "opencode2", &list, 45, None), 45);
}

#[test]
fn refuses_duplicate_or_ambiguous_numbers_and_part_addresses() {
    let db = snapshot();
    let valid = json!([
        {"mid":"a", "entry":1, "parts":[{"part":"text", "kind":"text"},
             {"part":"tool", "kind":"tool_call", "call_id":"run"}],
         "numbers":[{"part":0,"number":41},{"part":1,"number":42}]},
        {"mid":"b", "entry":2, "parts":[{"part":"text", "kind":"text"}],
         "numbers":[{"part":0,"number":43}]}
    ]);
    for (row, field, replacement) in [
        (
            0,
            "numbers",
            json!([{"part":0,"number":41},{"part":1,"number":41}]),
        ),
        (1, "numbers", json!([{"part":0,"number":41}])),
        (
            1,
            "numbers",
            json!([{"part":0,"number":43},{"part":0,"number":44}]),
        ),
        (1, "numbers", json!([{"part":1,"number":43}])),
        (0, "source_parts", json!([2, 2])),
        (
            0,
            "parts",
            json!([{"part":"same","kind":"text"},{"part":"same","kind":"text"}]),
        ),
    ] {
        let mut malformed = valid.clone();
        malformed[row][field] = replacement;
        assert_numbers_mismatch(build(&db, "opencode2", &list(malformed), 40, None), 40);
    }
    let mut incomplete = valid;
    incomplete[0]["source_parts"] = json!([1]);
    assert!(matches!(
        build(&db, "opencode2", &list(incomplete), 40, None).unwrap_err(),
        Refusal::ListMismatch { detail, .. } if detail.cause == ListMismatchCause::InvalidMessages
    ));
}

#[test]
fn null_source_positions_use_only_assigned_numbers_without_claiming_old_tags() {
    let db = snapshot();
    tag(&db, "opencode2", 7, "reasoning", "m:p0", None);
    let kept = tag(&db, "opencode2", 8, "message", "m:p2", None);
    let call = tag(&db, "opencode2", 9, "tool", "m\0rerun", None);
    tag(&db, "opencode2", 10, "tool", "other\0rerun", None);
    let mut rows = json!([
        {"mid":"m", "entry":1, "parts":[{"part":"new-reasoning","kind":"reasoning","empty":true},
             {"part":"text","kind":"text"}, {"part":"new-call","kind":"tool_call","call_id":"rerun"}],
         "source_parts":[null,2,null], "numbers":[{"part":0,"number":51},{"part":1,"number":52},{"part":2,"number":53}]},
        {"mid":"other", "entry":2, "parts":[{"part":"file","kind":"file"}]}
    ]);
    let listed = list(rows.clone());
    let plan = build(&db, "opencode2", &listed, 50, None).unwrap();
    assert_eq!((plan.floor, plan.tag_checkpoint), (50, 53));
    assert_eq!(plan.tags_unresolved, 2);
    assert_eq!(
        resolved(&listed, &plan),
        [
            (kept, "opencode2", "m", "text", Some(52)),
            (call, "opencode2", "m", "new-call", Some(53)),
        ]
    );

    rows[0]["numbers"][0]["number"] = 50.into();
    assert_numbers_mismatch(build(&db, "opencode2", &list(rows.clone()), 50, None), 50);
    rows[0]["numbers"].as_array_mut().unwrap().remove(0);
    let plan = build(&db, "opencode2", &list(rows), 50, None).unwrap();
    assert_eq!((plan.tag_checkpoint, plan.tags_unresolved), (53, 2));
}

#[test]
fn omitted_numbers_are_valid_in_history_and_raw_tail() {
    let db = snapshot();
    db.execute(
        "INSERT INTO compartments (session_id, harness, sequence, start_message, end_message,
           start_message_id, end_message_id, title, content, created_at)
         VALUES (?1, 'opencode2', 1, 1, 1, 'a', 'a', 'title', 'summary', 1)",
        [SESSION],
    )
    .unwrap();
    let mut rows = json!([
        {"mid":"a", "entry":1, "parts":[{"part":"text", "kind":"text"}]},
        {"mid":"b", "entry":2, "parts":[{"part":"text", "kind":"text"},
             {"part":"picture", "kind":"file"}, {"part":"thought", "kind":"reasoning", "signed":true},
             {"part":"call", "kind":"tool_call", "call_id":"omitted-call"}]}
    ]);
    let plan = build(&db, "opencode2", &list(rows.clone()), 40, None).unwrap();
    assert_eq!(plan.tag_checkpoint, 40);
    rows[0]["numbers"] = json!([{"part":0,"number":39}]);
    assert_numbers_mismatch(build(&db, "opencode2", &list(rows), 40, None), 40);
}

#[test]
fn empty_list_uses_floor_and_leaves_tags_out() {
    let db = snapshot();
    tag(&db, "opencode2", 45, "message", "old:p0", None);
    let list = list(json!([]));
    let source = source("opencode2");
    let positions = positions::build(&db, &source, &list, None).unwrap();
    let plan = tags::build(Some(&db), &source, &positions, 40).unwrap();
    assert_eq!((plan.floor, plan.tag_checkpoint), (45, 45));
    assert_eq!((plan.tags_left_out, plan.tags_unresolved), (1, 0));
    assert!(plan.resolved.is_empty());

    let plan = tags::build(None, &source, &positions, 40).unwrap();
    assert_eq!((plan.floor, plan.tag_checkpoint), (40, 40));
    assert_eq!((plan.tags_left_out, plan.tags_unresolved), (0, 0));
    assert!(plan.resolved.is_empty());
}

macro_rules! recording {
    ($name:literal) => {
        include_bytes!(concat!(
            "../testdata/broca-omp-import-samples-v2/move-row-numbers-v1/",
            $name
        ))
    };
}

async fn decode_recording(import_reply: &[u8], pages: &[&[u8]]) -> list::ImportList {
    let import_reply: Value = serde_json::from_slice(import_reply).unwrap();
    let mut list_ref = import_reply["result"]["list"].clone();
    list_ref["served_by"] = json!("destination");
    let list_ref: ListRef = serde_json::from_value(list_ref).unwrap();
    let destination = Destination {
        runner: "broca".into(),
        harness: "runner".into(),
        session: "fixture-destination-session".into(),
        session_ref: "fixture-ref".into(),
    };
    let mut pages = pages.iter();
    let list = list::read(
        &destination,
        &list_ref,
        list::ListFormat::ModelRunner,
        |_| ready(Ok(pages.next().unwrap().to_vec())),
    )
    .await
    .unwrap();
    assert!(pages.next().is_none());
    list
}

#[tokio::test]
async fn recorded_lists_before_and_after_the_number_writer() {
    let db = snapshot();
    let text = tag(&db, "opencode2", 7, "message", "old_a1:p1", None);
    let before = decode_recording(
        recording!("before.import.reply.json"),
        &[
            recording!("before.page-01.reply.json"),
            recording!("before.page-02.reply.json"),
        ],
    )
    .await;
    let before_plan = build(&db, "opencode2", &before, 40, None).unwrap();
    assert_eq!((before_plan.floor, before_plan.tag_checkpoint), (40, 40));
    assert_eq!(
        (before_plan.tags_left_out, before_plan.tags_unresolved),
        (0, 1)
    );
    assert!(before_plan.resolved.is_empty());

    let after = decode_recording(
        recording!("after.import.reply.json"),
        &[
            recording!("after.page-01.reply.json"),
            recording!("after.page-02.reply.json"),
        ],
    )
    .await;
    let after_plan = build(&db, "opencode2", &after, 40, None).unwrap();
    assert_eq!((after_plan.floor, after_plan.tag_checkpoint), (40, 43));
    assert_eq!(
        (after_plan.tags_left_out, after_plan.tags_unresolved),
        (0, 0)
    );
    assert_eq!(
        resolved(&after, &after_plan),
        [(text, "opencode2", "msg_a1", "1", Some(42))]
    );
}

fn assert_recorded_pi_rows(list: &list::ImportList, kinds: &[(&str, Option<&str>, bool)]) {
    // Model Runner writes each Oh My Pi row's journal entry kind, which Pi
    // numbering needs to align the list with the plugin's message numbers.
    let expected: Vec<_> = kinds
        .iter()
        .map(|&(kind, role, has_tool_call_id)| {
            Some(PiRow {
                kind: kind.into(),
                role: role.map(str::to_owned),
                has_tool_call_id,
            })
        })
        .collect();
    let recorded: Vec<_> = list.messages.iter().map(|row| row.pi.clone()).collect();
    assert_eq!(recorded, expected);
}

#[tokio::test]
async fn recorded_omp_list_resolves_an_unnumbered_file_after_compaction() {
    let db = snapshot();
    let file = tag(&db, "omp", 13, "file", "00000003:file1", None);
    let list = decode_recording(
        recording!("omp.import.reply.json"),
        &[
            recording!("omp.page-01.reply.json"),
            recording!("omp.page-02.reply.json"),
            recording!("omp.page-03.reply.json"),
        ],
    )
    .await;
    assert_recorded_pi_rows(
        &list,
        &[
            ("compaction", None, false),
            ("message", Some("user"), false),
            ("message", Some("assistant"), false),
            ("message", Some("user"), false),
        ],
    );
    let plan = build(&db, "oh-my-pi", &list, 40, None).unwrap();
    assert_eq!((plan.floor, plan.tag_checkpoint), (40, 44));
    assert_eq!((plan.tags_left_out, plan.tags_unresolved), (0, 1));
    assert_eq!(
        resolved(&list, &plan),
        [(file, "omp", "00000003", "1", None)]
    );
}

#[tokio::test]
async fn recorded_omp_parts_keep_source_positions_and_skip_removed_thinking() {
    let db = snapshot();
    tag(&db, "omp", 7, "message", "00000002:p0", None);
    tag(&db, "omp", 8, "message", "00000002:p1", None);
    let tool = tag(&db, "omp", 9, "tool", "answered", Some("00000002"));
    tag(&db, "omp", 10, "message", "00000004:p0", None);
    let list = decode_recording(
        recording!("omp-parts.import.reply.json"),
        &[
            recording!("omp-parts.page-01.reply.json"),
            recording!("omp-parts.page-02.reply.json"),
            recording!("omp-parts.page-03.reply.json"),
        ],
    )
    .await;
    assert_recorded_pi_rows(
        &list,
        &[
            ("message", Some("user"), false),
            ("message", Some("assistant"), false),
            ("message", Some("toolResult"), true),
            ("message", Some("assistant"), false),
        ],
    );
    let plan = build(&db, "oh-my-pi", &list, 40, None).unwrap();
    assert_eq!((plan.floor, plan.tag_checkpoint), (40, 43));
    assert_eq!((plan.tags_left_out, plan.tags_unresolved), (0, 3));
    assert_eq!(
        resolved(&list, &plan),
        [(tool, "omp", "00000002", "1", Some(43))]
    );
}

#[test]
fn derived_pi_parts_keep_text_ordinal_gaps_and_ignore_opaque_text() {
    let db = snapshot();
    tag(&db, "pi", 1, "message", "a:p0", None);
    let text = tag(&db, "pi", 2, "message", "a:p1", None);
    tag(&db, "pi", 3, "message", "b:p0", None);
    let list = list(json!([
        {"mid":"a", "entry":1, "pi":{"type":"message","role":"assistant"},
         "parts":[{"part":"text", "kind":"text", "text_ordinal":1}],
         "source_parts":[2], "numbers":[{"part":0,"number":41}]},
        {"mid":"b", "entry":2, "pi":{"type":"message","role":"bashExecution"},
         "parts":[{"part":"execution", "kind":"text"}]}
    ]));
    let plan = build(&db, "pi", &list, 40, None).unwrap();
    assert_eq!(plan.tags_unresolved, 2);
    assert_eq!(
        resolved(&list, &plan),
        [(text, "pi", "a", "text", Some(41))]
    );
}
