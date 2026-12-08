use std::future::{ready, Ready};

use base64::{engine::general_purpose::STANDARD, Engine};
use mc_module::client::ClientError;
use mc_module::import::list::{read, ImportList, ListFormat, ListNewest};
use mc_module::import::wire::{Destination, ListRef, Refusal, ServedBy};
use mc_module::move_in::MoveRequest;
use mc_module::move_renumber::{HostMessage, PartNumber};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

macro_rules! recording {
    ($name:literal) => {
        include_bytes!(concat!("../testdata/broca-harness-move-onto-1204/", $name))
    };
}

const SEALED: &[u8] = recording!("sealed-list.json");
const RECORDED: [(u64, &[u8]); 3] = [
    (0, recording!("harness_move.list_page.first.reply.json")),
    (316, recording!("harness_move.list_page.middle.reply.json")),
    (632, recording!("harness_move.list_page.last.reply.json")),
];

const THALAMUS: &[u8] = br#"{
    "source_runner_entries": false,
    "tag_floor": 40,
    "messages": [
        {"entry": 1, "mid": "first", "source_mid": "first",
         "parts": [{"part":"step-id","kind":"step_start"},
                   {"part":"text-id","kind":"text"},
                   {"part":"empty-id","kind":"text","empty":true},
                   {"part":"tool-id","kind":"tool_call","call_id":"call-1"},
                   {"part":"reason-id","kind":"reasoning","signed":true}],
         "numbers": [{"part":1,"number":41},{"part":3,"number":42}]},
        {"entry": 2, "mid": "last", "source_mid": "last",
         "parts": [{"part":"file-id","kind":"file"}], "numbers": []}
    ],
    "newest": {"entry": 2, "mid": "last"}
}"#;

const OMP: &[u8] = br#"{
    "session": {"runner":"broca","harness":"runner","session":"head"},
    "source_runner_entries": false,
    "tag_floor": 100,
    "messages": [
        {"entry": 1,"mid":"omp-a","source_mid":"entry-a","source_entry":4,
         "pi":{"type":"message","role":"assistant"},
         "parts":[{"part":"text-0","kind":"text"},
                  {"part":"reason-1","kind":"reasoning"},
                  {"part":"tool-2","kind":"tool_call","call_id":"tool-1"}],
         "numbers":[{"part":0,"number":101},{"part":2,"number":102}],
         "source_parts":[0,3,4]},
        {"entry":null,"mid":"marker","pi":{"type":"model_change"}}
    ],
    "newest": {"ordinal":1,"mid":"omp-a","digest":"recorded-cursor-digest"}
}"#;

fn destination(format: ListFormat) -> Destination {
    let (runner, harness) = match format {
        ListFormat::Thalamus => ("thalamus", "opencode2"),
        ListFormat::ModelRunner => ("broca", "runner"),
    };
    Destination {
        runner: runner.into(),
        harness: harness.into(),
        session: "head".into(),
        session_ref: "opaque:head".into(),
    }
}

fn reference(bytes: &[u8], messages: u64) -> ListRef {
    ListRef {
        served_by: ServedBy::Destination,
        id: "synthetic-list".into(),
        messages,
        bytes: bytes.len() as u64,
        sha256: format!("{:x}", Sha256::digest(bytes)),
    }
}

fn page_call<'a>(
    list_id: &'a str,
    bytes: &'a [u8],
    cuts: &'a [usize],
) -> impl FnMut(Value) -> Ready<Result<Vec<u8>, ClientError>> + 'a {
    let mut offset = 0;
    let mut ends = cuts.iter().copied().chain([bytes.len()]);
    move |request| {
        assert_eq!(
            request,
            json!({"list_id": list_id, "offset": offset, "limit": 1_048_576})
        );
        let end = ends.next().expect("read requested an extra page");
        let page = json!({
            "list_id": list_id,
            "offset": offset,
            "data_base64": STANDARD.encode(&bytes[offset..end]),
            "next_offset": (end < bytes.len()).then_some(end),
        });
        offset = end;
        ready(Ok(serde_json::to_vec(&page).unwrap()))
    }
}

async fn synthetic(bytes: &[u8], messages: u64, format: ListFormat) -> Result<ImportList, Refusal> {
    let list = reference(bytes, messages);
    read(
        &destination(format),
        &list,
        format,
        page_call(&list.id, bytes, &[7]),
    )
    .await
}

#[tokio::test]
async fn recorded_move_pages_decode_the_same_with_new_row_members() {
    let installed: Value =
        serde_json::from_slice(recording!("session.import.sealed.reply.json")).unwrap();
    let mut list = installed["result"]["list"].clone();
    list["served_by"] = json!("destination");
    let list: ListRef = serde_json::from_value(list).unwrap();
    let mut recorded = RECORDED.into_iter();
    let format = ListFormat::ModelRunner;
    let before = read(&destination(format), &list, format, |request| {
        let (offset, page) = recorded.next().expect("extra page after recorded list");
        assert_eq!(
            request,
            json!({"list_id": list.id, "offset": offset, "limit": 1_048_576})
        );
        ready(Ok(page.to_vec()))
    })
    .await
    .unwrap();
    assert!(recorded.next().is_none());

    // Keep every recorded byte except the inserted members so the two
    // decodes differ only in the new part descriptors and numbers.
    let after_bytes = std::str::from_utf8(SEALED).unwrap().replacen(
        r#""source_mid":"old_msg_u1""#,
        r#""source_mid":"old_msg_u1","parts":[{"part":"text-key","kind":"text"}],"numbers":[{"part":0,"number":41}]"#,
        1,
    );
    let mut numbered_list = reference(after_bytes.as_bytes(), list.messages);
    numbered_list.id = list.id;
    let after = read(
        &destination(format),
        &numbered_list,
        format,
        page_call(&numbered_list.id, after_bytes.as_bytes(), &[316, 632]),
    )
    .await
    .unwrap();
    assert_eq!(before.newest, after.newest);
    assert_eq!(before.tag_floor, after.tag_floor);
    assert_eq!(before.messages.len(), 6);
    assert_eq!(before.messages[2].source_entry, Some(None));
    assert_eq!(before.messages[3].merged_into, Some(2));
    assert!(before.messages.iter().all(|row| {
        row.numbers.is_empty() && row.parts.is_empty() && row.source_parts.is_none()
    }));
    assert_eq!(
        after.messages[0].numbers,
        [PartNumber {
            part: 0,
            number: 41
        }]
    );

    let original = serde_json::to_value(before.messages).unwrap();
    let strip_inserted = |rows: Vec<HostMessage>| {
        let mut rows = serde_json::to_value(rows).unwrap();
        let row = rows[0].as_object_mut().unwrap();
        assert!(row.remove("parts").is_some());
        assert!(row.remove("numbers").is_some());
        rows
    };
    assert_eq!(strip_inserted(after.messages), original);
    let move_after: MoveRequest = serde_json::from_str(&after_bytes).unwrap();
    assert_eq!(strip_inserted(move_after.messages.unwrap()), original);
}

#[tokio::test]
async fn thalamus_uses_whole_part_positions_and_opaque_edit_keys() {
    let list = synthetic(THALAMUS, 2, ListFormat::Thalamus).await.unwrap();
    assert_eq!(list.tag_floor, Some(40));
    assert_eq!(
        list.newest,
        Some(ListNewest {
            ordinal: 2,
            mid: "last".into(),
            digest: None,
        })
    );
    let row = &list.messages[0];
    assert_eq!(
        row.numbers,
        [
            PartNumber {
                part: 1,
                number: 41
            },
            PartNumber {
                part: 3,
                number: 42
            }
        ]
    );
    let descriptors: Vec<_> = row
        .parts_with_source_positions()
        .unwrap()
        .map(|(i, part)| {
            (
                i,
                part.part.as_str(),
                part.kind.as_str(),
                part.empty,
                part.call_id.as_deref(),
                part.signed,
            )
        })
        .collect();
    assert_eq!(
        descriptors,
        [
            (0, "step-id", "step_start", false, None, false),
            (1, "text-id", "text", false, None, false),
            (2, "empty-id", "text", true, None, false),
            (3, "tool-id", "tool_call", false, Some("call-1"), false),
            (4, "reason-id", "reasoning", false, None, true),
        ]
    );
    assert!(list.messages[1].numbers.is_empty());
    assert_eq!(list.messages[1].parts[0].kind, "file");
}

#[tokio::test]
async fn omp_numbers_use_destination_positions_but_tags_see_source_positions() {
    let list = synthetic(OMP, 2, ListFormat::ModelRunner).await.unwrap();
    assert_eq!(
        list.newest,
        Some(ListNewest {
            ordinal: 1,
            mid: "omp-a".into(),
            digest: Some("recorded-cursor-digest".into()),
        })
    );
    let row = &list.messages[0];
    assert_eq!(row.source_mid.as_deref(), Some("entry-a"));
    assert_eq!(row.source_entry, Some(Some(4)));
    assert_eq!(row.pi.as_ref().unwrap().role.as_deref(), Some("assistant"));
    let kept: Vec<_> = row
        .parts_with_source_positions()
        .unwrap()
        .map(|(index, part)| (index, part.part.as_str()))
        .collect();
    assert_eq!(kept, [(0, "text-0"), (3, "reason-1"), (4, "tool-2")]);
    assert_eq!(
        row.numbers,
        [
            PartNumber {
                part: 0,
                number: 101
            },
            PartNumber {
                part: 2,
                number: 102
            }
        ]
    );
    assert_eq!(row.parts[row.numbers[1].part].part, "tool-2");
    assert!(list.messages[1].numbers.is_empty());
    assert_eq!(list.messages[1].entry, None);

    let mut incomplete = row.clone();
    incomplete.source_parts.as_mut().unwrap().pop();
    assert!(incomplete.parts_with_source_positions().is_none());
}

fn assert_unreadable(result: Result<ImportList, Refusal>, message: &str) {
    let refusal = result.unwrap_err();
    let frame = serde_json::to_value(refusal).unwrap();
    assert_eq!(frame["code"], "list_unreadable");
    assert!(
        frame["message"].as_str().unwrap().contains(message),
        "{frame}"
    );
    assert!(frame.get("detail").is_none());
}

#[tokio::test]
async fn import_checks_length_and_hash_before_parsing() {
    let format = ListFormat::Thalamus;
    let dest = destination(format);
    let mut list = reference(THALAMUS, 2);
    list.bytes += 1;
    let result = read(&dest, &list, format, page_call(&list.id, THALAMUS, &[12])).await;
    assert_unreadable(result, "bytes, not the");

    // Same byte length, but an invalid first byte. Integrity must fail
    // before JSON decoding can report the syntax error.
    let list = reference(THALAMUS, 2);
    let mut corrupt = THALAMUS.to_vec();
    corrupt[0] = b'!';
    let result = read(&dest, &list, format, page_call(&list.id, &corrupt, &[12])).await;
    assert_unreadable(result, "SHA-256 differs");
}

#[tokio::test]
async fn a_disappearing_list_or_malformed_page_is_list_unreadable() {
    let format = ListFormat::Thalamus;
    let dest = destination(format);
    let list = reference(THALAMUS, 2);
    let mut first_page = page_call(&list.id, THALAMUS, &[12]);
    let result = read(&dest, &list, format, |request| {
        match request["offset"].as_u64() {
            Some(0) => first_page(request),
            Some(12) => ready(Err(ClientError::refused("harness_move_list_gone", "gone"))),
            _ => panic!("unexpected page {request}"),
        }
    })
    .await;
    assert_unreadable(result, "no longer has list");

    let result = read(&dest, &list, format, |_| {
        ready(Ok(serde_json::to_vec(&json!({
            "list_id": list.id, "offset": 0, "data_base64": "!", "next_offset": null,
        }))
        .unwrap()))
    })
    .await;
    assert_unreadable(result, "not base64");
}

#[tokio::test]
async fn newest_cursor_is_selected_by_runner_and_empty_lists_are_valid() {
    for (bytes, format) in [
        (THALAMUS, ListFormat::ModelRunner),
        (OMP, ListFormat::Thalamus),
        (
            br#"{"messages":[],"newest":{"entry":1,"mid":"m","digest":"d"}}"#,
            ListFormat::Thalamus,
        ),
        (
            br#"{"messages":[],"newest":{"ordinal":1,"mid":"m"}}"#,
            ListFormat::ModelRunner,
        ),
        (
            br#"{"messages":[{"entry":1,"mid":"m"}]}"#,
            ListFormat::Thalamus,
        ),
        (
            br#"{"messages":[{"entry":1,"mid":"m","numbers":[{"part":"key","number":41}]}]}"#,
            ListFormat::Thalamus,
        ),
        (
            br#"{"messages":[{"entry":1,"mid":"m","source_parts":null}]}"#,
            ListFormat::ModelRunner,
        ),
    ] {
        assert_unreadable(synthetic(bytes, 2, format).await, "sealed list");
    }
    for format in [ListFormat::Thalamus, ListFormat::ModelRunner] {
        let empty = synthetic(br#"{"messages":[]}"#, 0, format).await.unwrap();
        assert!(empty.messages.is_empty());
        assert!(empty.newest.is_none());
    }
}
