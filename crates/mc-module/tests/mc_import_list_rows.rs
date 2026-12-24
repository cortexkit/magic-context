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

macro_rules! thalamus_v1 {
    ($name:literal) => {
        include_bytes!(concat!("../testdata/thalamus-import-samples-v1/", $name))
    };
}

macro_rules! thalamus_v2 {
    ($name:literal) => {
        include_bytes!(concat!("../testdata/thalamus-import-samples-v2/", $name))
    };
}

macro_rules! thalamus_opencode1 {
    ($name:literal) => {
        include_bytes!(concat!("../testdata/thalamus-import-opencode1-v1/", $name))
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

fn thalamus_ref(install: &[u8]) -> ListRef {
    let response: Value = serde_json::from_slice(install).unwrap();
    serde_json::from_value(response["result"]["installed"]["list"].clone()).unwrap()
}

async fn thalamus_page(list: &ListRef, page: &[u8]) -> Result<ImportList, Refusal> {
    let mut page = Some(page);
    read(
        &destination(ListFormat::Thalamus),
        list,
        ListFormat::Thalamus,
        |request| {
            assert_eq!(
                request,
                json!({"list_id": list.id, "offset": 0, "limit": 1_048_576})
            );
            ready(Ok(page.take().expect("only one recorded page").to_vec()))
        },
    )
    .await
}

#[tokio::test]
async fn recorded_thalamus_v2_pi_list_matches_its_page_and_install_digest() {
    let list = thalamus_ref(thalamus_v2!("install.reply.json"));
    let bytes = thalamus_v2!("list.json");
    assert_eq!(list.bytes, bytes.len() as u64);
    assert_eq!(list.sha256, format!("{:x}", Sha256::digest(bytes)));
    let page: Value = serde_json::from_slice(thalamus_v2!("list-page.reply.json")).unwrap();
    assert_eq!(
        STANDARD
            .decode(page["data_base64"].as_str().unwrap())
            .unwrap(),
        bytes
    );

    let paged = thalamus_page(&list, thalamus_v2!("list-page.reply.json"))
        .await
        .unwrap();
    let raw = read(
        &destination(ListFormat::Thalamus),
        &list,
        ListFormat::Thalamus,
        page_call(&list.id, bytes, &[113]),
    )
    .await
    .unwrap();
    assert_eq!(paged.newest, raw.newest);
    assert_eq!(paged.tag_floor, Some(100));
    assert_eq!(
        serde_json::to_value(&paged.messages).unwrap(),
        serde_json::to_value(raw.messages).unwrap()
    );
    assert_eq!(paged.messages.len(), list.messages as usize);
    let [user, assistant, tool_result] = paged.messages.as_slice() else {
        panic!("expected three Pi rows")
    };
    assert_eq!((user.entry, user.mid.as_str()), (Some(1), "demo-user"));
    assert_eq!(user.parts[0].part, "demo-user:0");
    assert!(user.parts[0].edit_id.is_none());
    assert!(user.parts[0].digest.is_none());
    assert_eq!(assistant.source_parts, Some(vec![Some(0), Some(2)]));
    assert!(assistant.parts[0].signed);
    assert_eq!(assistant.parts[1].call_id.as_deref(), Some("demo-call"));
    let pi = tool_result.pi.as_ref().unwrap();
    assert_eq!(pi.role.as_deref(), Some("toolResult"));
    assert!(pi.has_tool_call_id);
    assert!(tool_result.parts.is_empty());
    assert_eq!(
        paged.newest,
        Some(ListNewest {
            ordinal: 3,
            mid: "demo-result".into(),
            digest: None
        })
    );
}

/// A chat that only OpenCode 1 had is converted on the way in. Its list looks
/// like that of any other chat.
#[tokio::test]
async fn a_chat_converted_from_opencode_1_has_an_ordinary_list() {
    let list = thalamus_ref(thalamus_opencode1!("install.reply.json"));
    let read = thalamus_page(&list, thalamus_opencode1!("list-page.reply.json"))
        .await
        .unwrap();
    assert_eq!(read.messages.len(), 4);
    assert_eq!(read.tag_floor, Some(4821));
    for (at, message) in (1u64..).zip(&read.messages) {
        assert_eq!(message.entry, Some(at));
        assert_eq!(message.source_mid.as_deref(), Some(message.mid.as_str()));
        assert_eq!(message.parts.len(), 1);
    }
    assert_eq!(
        read.newest.map(|newest| (newest.ordinal, newest.mid)),
        Some((4, read.messages[3].mid.clone()))
    );
}

#[tokio::test]
async fn thalamus_v2_nullable_stored_parts_keep_call_identity_but_not_positions() {
    use mc_module::import::{positions, tags, wire::Source};
    let mut body: Value = serde_json::from_slice(thalamus_v2!("list.json")).unwrap();
    // The recorded Pi chat has only integer positions. Model an uncertain
    // draft with the same envelope and native part numbering.
    body["messages"][0]["source_parts"] = json!([null]);
    body["messages"][0]["parts"][0]["part"] = "demo-user:stored:0".into();
    body["messages"][0]["parts"][0]["edit_id"] = "101".into();
    body["messages"][0]["parts"][0]["digest"] = "native-text-digest".into();
    body["messages"][1]["source_parts"] = json!([0, null]);
    body["messages"][1]["parts"][1]["part"] = "demo-assistant:stored:1".into();
    body["messages"][1]["parts"][1]["edit_id"] = "102".into();
    body["messages"][1]["parts"][1]["digest"] = "native-tool-digest".into();
    let bytes = serde_json::to_vec(&body).unwrap();
    let list = synthetic(&bytes, 3, ListFormat::Thalamus).await.unwrap();

    let mut db = rusqlite::Connection::open_in_memory().unwrap();
    db.execute_batch(&include_str!("../testdata/context-schema.sql").replace(":applied_at", "0"))
        .unwrap();
    db.execute_batch(
        "INSERT INTO tags(id, session_id, harness, tag_number, type, message_id) VALUES
        (1,'old','pi',1,'message','demo-user:p0'),
        (2,'old','pi',2,'tool','demo-assistant'||char(0)||'demo-call'),
        (3,'old','pi',3,'tool','demo-user'||char(0)||'demo-call');",
    )
    .unwrap();
    let source = Source {
        harness: "pi".into(),
        session: "old".into(),
    };
    let positions = positions::build(&mut db, &source, &list, None).unwrap();
    let plan = tags::build(Some(&db), &source, &positions, 100).unwrap();
    assert_eq!(plan.tag_checkpoint, 102);
    assert_eq!(plan.tags_unresolved, 2);
    assert_eq!(plan.resolved.len(), 1);
    let resolved = &plan.resolved[0];
    assert_eq!((resolved.id, resolved.number), (2, Some(102)));
    assert_eq!(
        list.messages[resolved.row].parts[resolved.part].part,
        "demo-assistant:stored:1"
    );
    let part = &list.messages[resolved.row].parts[resolved.part];
    assert_eq!(part.edit_id.as_deref(), Some("102"));
    assert!(part
        .digest
        .as_ref()
        .unwrap()
        .with_str(|digest| digest == "native-tool-digest"));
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
            (Some(0), "step-id", "step_start", false, None, false),
            (Some(1), "text-id", "text", false, None, false),
            (Some(2), "empty-id", "text", true, None, false),
            (
                Some(3),
                "tool-id",
                "tool_call",
                false,
                Some("call-1"),
                false
            ),
            (Some(4), "reason-id", "reasoning", false, None, true),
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
    assert_eq!(
        kept,
        [
            (Some(0), "text-0"),
            (Some(3), "reason-1"),
            (Some(4), "tool-2")
        ]
    );
    assert_eq!(serde_json::to_string(&row.source_parts).unwrap(), "[0,3,4]");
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
async fn sealed_numbers_without_kept_part_descriptors_are_refused() {
    let list = thalamus_ref(thalamus_v1!("install.reply.json"));
    assert_unreadable(
        thalamus_page(&list, thalamus_v1!("list-page.reply.json")).await,
        "no kept-part descriptors",
    );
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
