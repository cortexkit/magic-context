//! Check the sealed bytes recorded by the runners, then use them with a
//! generated 0.49 store and the module's actual import view builder.

use std::{future::ready, sync::Arc};

use base64::{engine::general_purpose::STANDARD, Engine as _};
use cortexkit_role_compaction::{
    read::SessionRef,
    rules::{EditCost, ProviderRules, SignedParts},
    setup::{ModelRef, SetupRequest},
    view::EditOp,
    wire::Refusal,
};
use mc_module::{
    agent_data::Journal,
    context_db::ContextDb,
    import::{
        list::{self, ImportList, ListFormat},
        run::{RunEngine, RunList},
        view,
        wire::{Destination, ListRef, Reply, RunDone, RunParams, RunReply, WorkReply},
    },
    pass::Settings,
    route::{Project, Route},
    store::Store,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

macro_rules! thalamus {
    ($name:literal) => {
        include_bytes!(concat!("../testdata/thalamus-import-samples-v2.1/", $name))
    };
}

macro_rules! thalamus_v22_pi {
    ($name:literal) => {
        include_bytes!(concat!(
            "../testdata/thalamus-import-samples-v2.2/pi/",
            $name
        ))
    };
}

macro_rules! broca {
    ($name:literal) => {
        include_bytes!(concat!("../testdata/move-row-numbers-v2/", $name))
    };
}

macro_rules! broca_v1 {
    ($name:literal) => {
        include_str!(concat!(
            "../testdata/broca-omp-import-samples-v2/move-row-numbers-v1/",
            $name
        ))
    };
}

macro_rules! broca_v3 {
    ($name:literal) => {
        include_bytes!(concat!("../testdata/move-row-numbers-v3/", $name))
    };
}

async fn verified_list(
    destination: &Destination,
    format: ListFormat,
    install: &[u8],
    sealed: &[u8],
    pages: &[&[u8]],
) -> (ListRef, ImportList) {
    let reply: Value = serde_json::from_slice(install).unwrap();
    let mut list = match format {
        ListFormat::Thalamus => reply["result"]["installed"]["list"].clone(),
        ListFormat::ModelRunner => reply["result"]["list"].clone(),
    };
    list["served_by"] = "destination".into();
    let list: ListRef = serde_json::from_value(list).unwrap();
    assert_eq!(list.bytes, sealed.len() as u64);
    assert_eq!(list.sha256, format!("{:x}", Sha256::digest(sealed)));
    let mut offset = 0;
    let mut captured = Vec::new();
    let mut pages = pages.iter();
    let decoded = list::read(destination, &list, format, |params| {
        assert_eq!(params["list_id"], list.id);
        assert_eq!(params["offset"], offset);
        let frame = pages.next().expect("only the recorded pages");
        let page: Value = serde_json::from_slice(frame).unwrap();
        offset = page["next_offset"].as_u64().unwrap_or(list.bytes);
        captured.extend(
            STANDARD
                .decode(page["data_base64"].as_str().unwrap())
                .unwrap(),
        );
        ready(Ok(frame.to_vec()))
    })
    .await
    .unwrap();
    assert!(pages.next().is_none());
    assert_eq!(sealed, captured);
    assert_eq!(decoded.messages.len() as u64, list.messages);
    (list, decoded)
}

fn destination(runner: &str, harness: &str) -> Destination {
    Destination {
        runner: runner.into(),
        harness: harness.into(),
        session: "target".into(),
        session_ref: "fixture:target".into(),
    }
}

async fn first_view(
    destination: Destination,
    source: &str,
    floor: u64,
    reference: ListRef,
    list: ImportList,
    seed: &str,
) -> Result<RunDone, Refusal> {
    let (done, _) = import(destination, source, floor, reference, list, seed).await?;
    Ok(done)
}

/// The first and last message of an imported summary, by number and by id.
type Range = (i64, i64, String, String);

async fn import(
    destination: Destination,
    source: &str,
    floor: u64,
    reference: ListRef,
    list: ImportList,
    seed: &str,
) -> Result<(RunDone, Vec<Range>), Refusal> {
    let dir = tempfile::tempdir().unwrap();
    let db = Arc::new(ContextDb::create_for_tests(&dir.path().join("mc.db")).unwrap());
    let old_store_path = dir.path().join("context.db");
    let old = rusqlite::Connection::open(&old_store_path).unwrap();
    old.execute_batch(&include_str!("../testdata/context-schema.sql").replace(":applied_at", "0"))
        .unwrap();
    old.execute_batch(seed).unwrap();
    drop(old);
    let session_store = dir.path().join("sessions.db");
    drop(Store::open(&session_store).unwrap());
    let engine = Arc::new(RunEngine {
        old_store_path,
        module: db.clone(),
        session_store,
        journal: Arc::new(Journal::in_memory()),
        copies: Default::default(),
    });
    let route = Route {
        session: SessionRef::new(
            &destination.runner,
            &destination.harness,
            &destination.session,
        ),
        project: Some(Project {
            id: "recorded-shape".into(),
            root: String::new(),
        }),
        workdir: None,
        paying_agent: None,
        chat_scope: None,
        agent_id: Some("fixture".into()),
    };
    let request: RunParams = serde_json::from_value(json!({
        "import_id":"recorded-list", "source":{"harness":source,"session":"old"},
        "destination":destination,"project_id":"recorded-shape","agent_id":"fixture","floor":floor,"list":reference
    })).unwrap();
    let setup = SetupRequest::new(
        "head",
        ModelRef::new("test", "fixture"),
        64_000,
        0,
        ProviderRules::new(SignedParts::None, EditCost::Suffix),
        vec![],
        1,
    );
    let bytes = engine
        .run(
            request,
            "recorded-list-digest".into(),
            || async {
                Ok(RunList {
                    list,
                    opencode_db: None,
                })
            },
            {
                let db = db.clone();
                move |input| view::build(db, &Settings::default().into(), &route, &setup, input)
            },
        )
        .await?;
    let Reply {
        result: WorkReply::Done { done },
    } = serde_json::from_slice::<Reply<RunReply>>(&bytes).unwrap()
    else {
        panic!("completed import reply")
    };
    let ranges = db.with_connection(|conn| {
        conn.prepare(
            "SELECT start_message, end_message, start_message_id, end_message_id
               FROM compartments ORDER BY sequence",
        )
        .unwrap()
        .query_map([], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
    });
    Ok((done, ranges))
}

fn tail(done: RunDone) -> Vec<EditOp> {
    done.view
        .edits
        .into_iter()
        .map(|edit| edit.op)
        .filter(|op| matches!(op, EditOp::Drop { .. } | EditOp::Replace { .. }))
        .collect()
}

fn assert_v1_bytes(recorded: &[u8], earlier: &str) {
    let edit_metadata = regex::Regex::new(r#","edit_id":"[^"]+","digest":"[^"]+""#).unwrap();
    let stripped = edit_metadata.replace_all(std::str::from_utf8(recorded).unwrap(), "");
    // Both Oh My Pi captures already include the journal entry kinds. Only
    // native edit metadata is new; check equality without reserializing.
    assert_eq!(stripped, earlier);
}

#[tokio::test]
async fn recorded_model_runner_opencode_builds_native_drop() {
    let sealed = broca!("after.sealed.json");
    assert_v1_bytes(sealed, broca_v1!("after.sealed.json"));
    let destination = destination("broca", "runner");
    let (reference, list) = verified_list(
        &destination,
        ListFormat::ModelRunner,
        broca!("after.import.reply.json"),
        sealed,
        &[
            broca!("after.page-01.reply.json"),
            broca!("after.page-02.reply.json"),
            broca!("after.page-03.reply.json"),
        ],
    )
    .await;
    // The recorder converted a Claude Code chat to the OpenCode 2 export
    // format. Use those source ids in a synthetic 0.49 OpenCode 2 store;
    // Claude Code itself is not a legacy import source.
    let done = first_view(
        destination,
        "opencode2",
        40,
        reference,
        list,
        "INSERT INTO tags(session_id,harness,tag_number,type,message_id,status,drop_mode)
         VALUES ('old','opencode2',7,'message','old_u1:p0','dropped','full');",
    )
    .await
    .unwrap();
    assert_eq!(
        tail(done),
        [EditOp::Drop {
            mid: "msg_u1".into(),
            part: Some("0".into())
        }]
    );
}

#[tokio::test]
async fn recorded_model_runner_omp_does_not_drop_text_without_an_ordinal() {
    let sealed = broca!("omp.sealed.json");
    assert_v1_bytes(sealed, broca_v1!("omp.sealed.json"));
    let destination = destination("broca", "runner");
    let (reference, list) = verified_list(
        &destination,
        ListFormat::ModelRunner,
        broca!("omp.import.reply.json"),
        sealed,
        &[
            broca!("omp.page-01.reply.json"),
            broca!("omp.page-02.reply.json"),
            broca!("omp.page-03.reply.json"),
            broca!("omp.page-04.reply.json"),
        ],
    )
    .await;
    let done = first_view(
        destination,
        "oh-my-pi",
        40,
        reference,
        list,
        "INSERT INTO tags(session_id,harness,tag_number,type,message_id,status,drop_mode)
         VALUES ('old','omp',7,'message','00000003:p0','dropped','full');",
    )
    .await
    .unwrap();
    assert_eq!(done.tags_unresolved, 1);
    assert!(tail(done).is_empty());
}

#[tokio::test]
async fn recorded_model_runner_omp_parts_builds_native_replacement() {
    let sealed = broca!("omp-parts.sealed.json");
    assert_v1_bytes(sealed, broca_v1!("omp-parts.sealed.json"));
    let destination = destination("broca", "runner");
    let (reference, list) = verified_list(
        &destination,
        ListFormat::ModelRunner,
        broca!("omp-parts.import.reply.json"),
        sealed,
        &[
            broca!("omp-parts.page-01.reply.json"),
            broca!("omp-parts.page-02.reply.json"),
            broca!("omp-parts.page-03.reply.json"),
            broca!("omp-parts.page-04.reply.json"),
        ],
    )
    .await;
    for row in &list.messages[2..] {
        assert_eq!(row.parts.len(), 1);
        assert!(row.parts[0].edit_id.is_none());
        assert!(row.parts[0].digest.is_none());
    }
    let done = first_view(
        destination,
        "oh-my-pi",
        40,
        reference,
        list,
        "INSERT INTO tags(session_id,harness,tag_number,type,message_id,status,drop_mode) VALUES
         ('old','omp',7,'message','00000001:p0','dropped','full'),
         ('old','omp',8,'tool','00000002'||char(0)||'answered','dropped','truncated'),
         ('old','omp',9,'message','00000004:p0','dropped','full');",
    )
    .await
    .unwrap();
    assert_eq!(done.tags_unresolved, 2);
    assert_eq!(
        tail(done),
        [EditOp::Replace {
            mid: "00000002".into(),
            part: "1".into(),
            field: "output".into(),
            value: json!(mc_module::lanes::placeholder(43)),
            expect: "dad19849427ad11c32729eebf25d16f7a057c6438c4e87ea4945b9611c1a1dd6".into()
        }]
    );
}

#[tokio::test]
async fn recorded_model_runner_v3_binds_omp_text_ordinals() {
    let text_ordinal = regex::bytes::Regex::new(r#","text_ordinal":[0-9]+"#).unwrap();
    for (v2, v3) in [
        (
            broca!("after.sealed.json").as_slice(),
            broca_v3!("after.sealed.json").as_slice(),
        ),
        (
            broca!("omp.sealed.json").as_slice(),
            broca_v3!("omp.sealed.json").as_slice(),
        ),
        (
            broca!("omp-parts.sealed.json").as_slice(),
            broca_v3!("omp-parts.sealed.json").as_slice(),
        ),
    ] {
        assert_eq!(text_ordinal.replace_all(v3, &b""[..]), v2);
    }

    let destination = destination("broca", "runner");
    let (reference, list) = verified_list(
        &destination,
        ListFormat::ModelRunner,
        broca_v3!("omp-parts.import.reply.json"),
        broca_v3!("omp-parts.sealed.json"),
        &[
            broca_v3!("omp-parts.page-01.reply.json"),
            broca_v3!("omp-parts.page-02.reply.json"),
            broca_v3!("omp-parts.page-03.reply.json"),
            broca_v3!("omp-parts.page-04.reply.json"),
        ],
    )
    .await;
    let assistant = &list.messages[1];
    assert_eq!(
        assistant.source_parts.as_deref(),
        Some(&[Some(1), Some(2)][..])
    );
    assert_eq!(assistant.parts[0].text_ordinal, Some(0));
    assert_eq!(assistant.parts[1].text_ordinal, None);
    assert_eq!(list.messages[2].parts[0].text_ordinal, None);
    assert!(list.messages[3].parts[0].empty);
    assert_eq!(list.messages[3].parts[0].text_ordinal, Some(0));
    let done = first_view(
        destination.clone(),
        "oh-my-pi",
        40,
        reference,
        list,
        "INSERT INTO tags(session_id,harness,tag_number,type,message_id,status,drop_mode) VALUES
         ('old','omp',7,'message','00000002:p0','dropped','full'),
         ('old','omp',8,'message','00000002:p1','dropped','full'),
         ('old','omp',9,'message','00000004:p0','dropped','full');",
    )
    .await
    .unwrap();
    assert_eq!(done.tags_unresolved, 2);
    assert_eq!(
        tail(done),
        [EditOp::Drop {
            mid: "00000002".into(),
            part: Some("0".into())
        }]
    );

    let (reference, list) = verified_list(
        &destination,
        ListFormat::ModelRunner,
        broca_v3!("omp.import.reply.json"),
        broca_v3!("omp.sealed.json"),
        &[
            broca_v3!("omp.page-01.reply.json"),
            broca_v3!("omp.page-02.reply.json"),
            broca_v3!("omp.page-03.reply.json"),
            broca_v3!("omp.page-04.reply.json"),
        ],
    )
    .await;
    let user = &list.messages[1];
    assert_eq!(
        (user.parts[0].kind.as_str(), user.parts[0].text_ordinal),
        ("text", Some(0))
    );
    assert_eq!(
        (user.parts[1].kind.as_str(), user.parts[1].text_ordinal),
        ("file", None)
    );
    assert_eq!(list.messages[0].parts[0].text_ordinal, None);
    let done = first_view(
        destination,
        "oh-my-pi",
        40,
        reference,
        list,
        "INSERT INTO tags(session_id,harness,tag_number,type,message_id,status,drop_mode) VALUES
         ('old','omp',7,'message','00000003:p0','dropped','full'),
         ('old','omp',8,'message','00000005:p0','dropped','full');",
    )
    .await
    .unwrap();
    assert_eq!(done.tags_unresolved, 1);
    assert_eq!(
        tail(done),
        [EditOp::Drop {
            mid: "00000003".into(),
            part: Some("0".into())
        }]
    );
}

#[tokio::test]
async fn recorded_model_runner_v31_drops_only_the_addressed_omp_parts() {
    macro_rules! recording {
        ($name:literal) => {
            include_bytes!(concat!("../testdata/move-row-numbers-v3.1/", $name))
        };
    }
    let destination = destination("broca", "runner");
    let (reference, list) = verified_list(
        &destination,
        ListFormat::ModelRunner,
        recording!("omp-text-ordinals.import.reply.json"),
        recording!("omp-text-ordinals.sealed.json"),
        &[
            recording!("omp-text-ordinals.page-01.reply.json"),
            recording!("omp-text-ordinals.page-02.reply.json"),
            recording!("omp-text-ordinals.page-03.reply.json"),
            recording!("omp-text-ordinals.page-04.reply.json"),
        ],
    )
    .await;
    let raw = std::str::from_utf8(recording!("source.jsonl")).unwrap();
    let plain: Value = serde_json::from_str(raw.lines().nth(1).unwrap()).unwrap();
    assert_eq!(plain["message"]["content"], "Open a file.");

    let [plain, assistant, image] = list.messages.as_slice() else {
        panic!("expected one row for each of the three source messages");
    };
    fn parts(row: &mc_module::move_renumber::HostMessage) -> Vec<(&str, Option<usize>)> {
        row.parts
            .iter()
            .map(|part| (part.kind.as_str(), part.text_ordinal))
            .collect()
    }
    assert_eq!(parts(plain), [("text", Some(0))]);
    assert_eq!(
        parts(assistant),
        [
            ("reasoning", None),
            ("text", Some(0)),
            ("text", Some(1)),
            ("text", Some(2)),
        ]
    );
    assert!(assistant.parts[2].empty);
    assert_eq!(
        (
            assistant.parts[2].edit_id.as_ref(),
            assistant.parts[2].digest.as_ref()
        ),
        (None, None)
    );
    assert_eq!(parts(image), [("file", None), ("text", Some(0))]);

    let done = first_view(
        destination,
        "oh-my-pi",
        40,
        reference,
        list,
        "INSERT INTO tags(session_id,harness,tag_number,type,message_id,status,drop_mode) VALUES
         ('old','omp',7,'message','plain:p0','dropped','full'),
         ('old','omp',8,'message','thinking:p1','dropped','full'),
         ('old','omp',9,'message','thinking:p2','dropped','full'),
         ('old','omp',10,'message','image:p0','dropped','full'),
         ('old','omp',11,'file','image:file0','dropped','full');",
    )
    .await
    .unwrap();
    // Neither the empty assistant text nor the user image has a destination
    // tag number. The image has an edit id and can still be dropped; the
    // empty text has no edit id and cannot be dropped.
    assert_eq!(done.tags_unresolved, 2);
    let drop = |mid: &str, part: &str| EditOp::Drop {
        mid: mid.into(),
        part: Some(part.into()),
    };
    assert_eq!(
        tail(done),
        [
            drop("plain", "0"),
            drop("thinking", "3"),
            drop("image", "0"),
            drop("image", "1")
        ]
    );
}

#[tokio::test]
async fn recorded_thalamus_v21_builds_native_drops_without_numbering_omitted_parts() {
    let destination = destination("thalamus-harness", "opencode2");
    let (reference, list) = verified_list(
        &destination,
        ListFormat::Thalamus,
        thalamus!("install.reply.json"),
        thalamus!("list.json"),
        &[thalamus!("list-page.reply.json")],
    )
    .await;
    let errored = &list.messages[1];
    assert_eq!(errored.mid, "msg_sample_error");
    assert_eq!(errored.source_parts, Some(vec![None, None]));
    assert_eq!(errored.parts[1].part, "msg_sample_error:stored:1");
    assert_eq!(errored.parts[1].edit_id.as_deref(), Some("1"));
    assert!(errored.parts[1].digest.is_some());
    assert!(errored.numbers.is_empty());
    let stored = &list.messages[3];
    assert_eq!(stored.mid, "msg_sample_stored");
    assert_eq!(stored.source_parts, Some(vec![None, Some(0)]));
    assert_eq!(stored.parts[0].part, "msg_sample_stored:stored:0");
    assert_eq!(stored.parts[0].edit_id.as_deref(), Some("0"));
    assert!(stored.parts[0].digest.is_some());
    assert!(list.messages[0].source_parts.is_none());
    assert!(list.messages[5].source_parts.is_none());

    let done = first_view(
        destination,
        "opencode2",
        100,
        reference,
        list,
        "INSERT INTO tags(session_id,harness,tag_number,type,message_id,status,drop_mode) VALUES
         ('old','opencode2',7,'message','msg_sample_user:p0','dropped','full'),
         ('old','opencode2',8,'message','msg_sample_error:p1','dropped','full'),
         ('old','opencode2',9,'message','msg_sample_stored:p0','dropped','full');",
    )
    .await
    .unwrap();
    assert_eq!(done.tag_checkpoint, 105);
    assert_eq!(done.tags_unresolved, 1);
    assert_eq!(
        tail(done),
        [
            EditOp::Drop {
                mid: "msg_sample_user".into(),
                part: Some("text".into())
            },
            EditOp::Drop {
                mid: "msg_sample_stored".into(),
                part: Some("1".into())
            },
            // Signed reasoning is stripped independently of legacy tags.
            EditOp::Drop {
                mid: "msg_sample_stored".into(),
                part: Some("0".into())
            },
        ]
    );
}

#[tokio::test]
async fn recorded_thalamus_v22_pi_binds_text_ordinals() {
    let destination = destination("thalamus-harness", "pi");
    let (reference, list) = verified_list(
        &destination,
        ListFormat::Thalamus,
        thalamus_v22_pi!("install.reply.json"),
        thalamus_v22_pi!("list.json"),
        &[thalamus_v22_pi!("list-page.reply.json")],
    )
    .await;
    assert_eq!(list.messages.len(), 6);
    assert_eq!(list.tag_floor, Some(100));
    let [user, answer, image, gap, summary, custom] = list.messages.as_slice() else {
        panic!("expected the six recorded Pi rows");
    };
    assert_eq!((user.mid.as_str(), user.parts.len()), ("sample-user", 1));
    assert_eq!(
        (user.parts[0].kind.as_str(), user.parts[0].text_ordinal),
        ("text", Some(0))
    );
    assert_eq!(user.numbers.len(), 1);
    assert!(user.source_parts.is_none());
    assert_eq!(
        (answer.mid.as_str(), answer.parts.len()),
        ("sample-answer", 3)
    );
    assert_eq!(answer.parts[0].kind.as_str(), "reasoning");
    assert_eq!(answer.parts[0].text_ordinal, None);
    assert_eq!(
        (answer.parts[1].kind.as_str(), answer.parts[1].text_ordinal),
        ("text", Some(0))
    );
    assert_eq!(
        (answer.parts[2].kind.as_str(), answer.parts[2].text_ordinal),
        ("text", Some(1))
    );
    assert!(answer.source_parts.is_none());
    assert_eq!((image.mid.as_str(), image.parts.len()), ("sample-image", 2));
    assert_eq!(image.parts[0].kind.as_str(), "file");
    assert_eq!(image.parts[0].text_ordinal, None);
    assert_eq!(
        (image.parts[1].kind.as_str(), image.parts[1].text_ordinal),
        ("text", Some(0))
    );
    assert!(image.source_parts.is_none());
    assert_eq!((gap.mid.as_str(), gap.parts.len()), ("sample-gap", 3));
    assert_eq!(gap.source_parts, Some(vec![Some(0), Some(1), Some(3)]));
    assert_eq!(gap.parts[0].kind.as_str(), "reasoning");
    assert_eq!(
        (gap.parts[1].kind.as_str(), gap.parts[1].text_ordinal),
        ("text", Some(0))
    );
    assert_eq!(
        (gap.parts[2].kind.as_str(), gap.parts[2].text_ordinal),
        ("text", Some(2))
    );
    // The branch summary and custom message carry text without an ordinal.
    // Pi 0.49 did not tag opaque rows, so no legacy p-tag can address them.
    assert_eq!(summary.pi.as_ref().unwrap().kind.as_str(), "branch_summary");
    assert_eq!(summary.parts[0].kind.as_str(), "text");
    assert_eq!(summary.parts[0].text_ordinal, None);
    assert_eq!(custom.pi.as_ref().unwrap().kind.as_str(), "custom_message");
    assert_eq!(custom.parts[0].kind.as_str(), "text");
    assert_eq!(custom.parts[0].text_ordinal, None);

    let done = first_view(
        destination,
        "pi",
        100,
        reference,
        list,
        "INSERT INTO tags(session_id,harness,tag_number,type,message_id,status,drop_mode) VALUES
         ('old','pi',7,'message','sample-user:p0','dropped','full'),
         ('old','pi',8,'message','sample-answer:p1','dropped','full'),
         ('old','pi',9,'message','sample-image:p0','dropped','full'),
         ('old','pi',10,'file','sample-image:file0','dropped','full'),
         ('old','pi',11,'message','sample-gap:p1','dropped','full'),
         ('old','pi',12,'message','sample-gap:p2','dropped','full'),
         ('old','pi',13,'message','sample-summary:p0','dropped','full'),
         ('old','pi',14,'message','sample-custom:p0','dropped','full');",
    )
    .await
    .unwrap();
    assert_eq!(done.tag_checkpoint, 108);
    // The gap p1 tag, the two opaque-row tags and the unnumbered image file
    // have no numbered text to bind. The file still drops by native edit id.
    assert_eq!(done.tags_unresolved, 4);
    assert_eq!(
        tail(done),
        [
            EditOp::Drop {
                mid: "sample-user".into(),
                part: Some("0".into())
            },
            EditOp::Drop {
                mid: "sample-answer".into(),
                part: Some("2".into())
            },
            EditOp::Drop {
                mid: "sample-image".into(),
                part: Some("0".into())
            },
            EditOp::Drop {
                mid: "sample-image".into(),
                part: Some("1".into())
            },
            EditOp::Drop {
                mid: "sample-gap".into(),
                part: Some("3".into())
            },
        ]
    );
}

/// A chat that the released Pi plugin wrote itself, with the list that
/// Third-Party Harnesses made of its session file.
#[tokio::test]
async fn a_chat_of_the_released_pi_plugin_goes_on_behind_its_two_summaries() {
    let destination = destination("thalamus-harness", "pi");
    let mut install: Value = serde_json::from_slice(include_bytes!(
        "../testdata/thalamus-import-pi-049-v1/install.json"
    ))
    .unwrap();
    // The list was recorded with the numbers from 41 on. In an import the
    // numbers begin above the old store's highest one, which is 59.
    let mut listed: Value = serde_json::from_slice(include_bytes!(
        "../testdata/thalamus-import-pi-049-v1/list.json"
    ))
    .unwrap();
    for message in listed["messages"].as_array_mut().unwrap() {
        for assigned in message["numbers"].as_array_mut().unwrap() {
            assigned["number"] = (assigned["number"].as_u64().unwrap() + 19).into();
        }
    }
    listed["tag_floor"] = 59.into();
    let sealed = serde_json::to_vec(&listed).unwrap();
    install["installed"]["list"]["bytes"] = sealed.len().into();
    install["installed"]["list"]["sha256"] = format!("{:x}", Sha256::digest(&sealed)).into();
    let page = json!({
        "list_id": install["installed"]["list"]["id"],
        "offset": 0,
        "next_offset": null,
        "data_base64": STANDARD.encode(&sealed),
    });
    let (reference, list) = verified_list(
        &destination,
        ListFormat::Thalamus,
        &serde_json::to_vec(&json!({"result": install})).unwrap(),
        &sealed,
        &[&serde_json::to_vec(&page).unwrap()],
    )
    .await;
    assert_eq!(list.messages.len(), 61);
    let old_store = include_str!("../testdata/thalamus-import-pi-049-v1/old-store.sql")
        .replace("01a2b0aa-9880-7166-898f-b18e5fae4aa8", "old");
    let (done, ranges) = import(destination, "pi", 59, reference, list, &old_store)
        .await
        .unwrap();
    assert_eq!(
        ranges,
        [
            (1, 21, "98f09cd9".into(), "af3153ab".into()),
            (22, 45, "b75f824b".into(), "73fba5db".into()),
        ]
    );
    assert_eq!((done.summaries, done.summaries_left_out), (2, 0));
    assert_eq!((done.tail_messages, done.alignment_warnings), (16, 0));
    assert_eq!((done.tags_unresolved, done.tags_left_out), (0, 0));
    assert_eq!(done.tag_checkpoint, 119);
    let cut = done.view.edits.iter().find_map(|edit| match &edit.op {
        EditOp::Cut { through } => Some(through.as_str()),
        _ => None,
    });
    assert_eq!(cut, Some("73fba5db"));
    let head = serde_json::to_string(&done.view).unwrap();
    for part in ["Paper lantern shop, part 1", "Paper lantern shop, part 2"] {
        assert!(head.contains(part), "{part}");
    }
}
