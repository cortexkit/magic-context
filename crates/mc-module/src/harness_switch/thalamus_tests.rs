use std::collections::VecDeque;
use std::path::Path;
use std::sync::{Arc, Mutex};

use cortexkit_role_compaction::view::View;
use cortexkit_role_llm_runner::wire::read_reply;
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::{
    dump, list, wire, Child, ClientError, Module, Refusal, Router, RunnerClient, SessionRef,
};
use super::{AppliedViewAnswer, ApplyViewAnswer, ApplyViewRequest, ReadPage, ReadRequest};
use super::{RunResult, RunResultRequest, SendReply, SendRequest, MOVE_CHECK, MOVE_RUN, SERIAL};
use crate::context_db::ContextDb;
use crate::harness_switch::{handle, Chat, ListRef};
use crate::move_in::{inspect_runner_list, move_in, MoveRequest, Moved};
use crate::move_renumber::Numbering;
use crate::store::{Durable, Store};

macro_rules! recording {
    ($name:literal) => {
        include_bytes!(concat!(
            "../../testdata/thalamus-harness-switch-ops-v3/",
            $name
        ))
    };
}

const FIRST: &[u8] = recording!("list-page.reply.json");
const LAST: &[u8] = recording!("list-page-last.reply.json");
const FIRST_MID: &str = "99112bf2855ddba9e837836edd0b6d7a7e738aced1db1d3da31b905df014f2f3";
const LAST_MID: &str = "62193fe4ef3569628be07293fe28390fb50025b67212469f589614309a9d2ebc";

fn source() -> Chat {
    Chat {
        runner: "thalamus-harness".into(),
        harness: "opencode2".into(),
        session: "s1".into(),
    }
}

fn destination() -> Chat {
    Chat {
        runner: "thalamus-harness".into(),
        harness: "claude-code".into(),
        session: "ses_1234567890abcdef1234567890abcdef".into(),
    }
}

fn list_ref() -> ListRef {
    let reply: Value = read_reply(recording!("translate.reply.json")).unwrap();
    let mut list = reply["list"].clone();
    list["served_by"] = json!("source");
    serde_json::from_value(list).unwrap()
}

// The replies as the runner sent them, at the wire. The fake runner client
// below passes each through the real client's decoder, so these recordings
// reach the reader as they would from Thalamus.
fn inner(body: &[u8]) -> Vec<u8> {
    let page: Value = read_reply(body).unwrap();
    serde_json::to_vec(&page).unwrap()
}

#[derive(Default)]
struct Replay {
    replies: Mutex<VecDeque<Result<Vec<u8>, ClientError>>>,
    calls: Mutex<Vec<Value>>,
}

impl Replay {
    fn new(replies: impl IntoIterator<Item = Result<Vec<u8>, ClientError>>) -> Arc<Self> {
        Arc::new(Self {
            replies: Mutex::new(replies.into_iter().collect()),
            ..Self::default()
        })
    }

    fn payloads(reads: usize) -> Arc<Self> {
        Self::new((0..reads).flat_map(|_| [Ok(FIRST.to_vec()), Ok(LAST.to_vec())]))
    }
}

impl RunnerClient for Arc<Replay> {
    async fn harness_move_list_page(
        &self,
        chat: &SessionRef,
        request: Value,
    ) -> Result<Vec<u8>, ClientError> {
        assert_eq!(chat, &source().session_ref());
        let frame = serde_json::from_slice(&wire::encode(list::LIST_PAGE, &request)).unwrap();
        self.calls.lock().unwrap().push(frame);
        // What the real client does with a reply body.
        self.replies
            .lock()
            .unwrap()
            .pop_front()
            .expect("extra page request")
            .and_then(|reply| crate::transport::decode_list_page(&reply))
    }

    async fn read(&self, _: &SessionRef, _: ReadRequest) -> Result<ReadPage, ClientError> {
        unreachable!()
    }
    async fn apply_view(
        &self,
        _: &SessionRef,
        _: ApplyViewRequest,
    ) -> Result<ApplyViewAnswer, ClientError> {
        unreachable!()
    }
    async fn applied_view(&self, _: &SessionRef) -> Result<AppliedViewAnswer, ClientError> {
        unreachable!()
    }
    async fn send(&self, _: &SessionRef, _: SendRequest) -> Result<SendReply, ClientError> {
        unreachable!()
    }
    async fn send_child(&self, _: &Child, _: SendRequest) -> Result<SendReply, ClientError> {
        unreachable!()
    }
    async fn child_result(&self, _: &Child, _: RunResultRequest) -> Result<RunResult, ClientError> {
        unreachable!()
    }
}

impl Router for Arc<Replay> {
    async fn select(
        &self,
        _: cortexkit_role_routing::select::SelectRequest,
    ) -> Result<cortexkit_role_routing::select::SelectAnswer, crate::routing::RouteError> {
        unreachable!()
    }
    async fn report(&self, _: cortexkit_role_routing::report::ReportRequest) {
        unreachable!()
    }
}

async fn read_list(replay: &Arc<Replay>) -> Result<Vec<u8>, Refusal> {
    list::read(replay, &source().session_ref(), &list_ref()).await
}

/// Both recorded pages, through the real decoder, join to the list.
#[tokio::test]
async fn reader_takes_both_recorded_pages() {
    let replay = Replay::new([Ok(FIRST.to_vec()), Ok(LAST.to_vec())]);
    let bytes = read_list(&replay).await.unwrap();
    assert_eq!(bytes.len() as u64, list_ref().bytes);
    assert!(replay.replies.lock().unwrap().is_empty());
}

/// The page in a `{"result": …}` envelope is refused at the decoder: on
/// the compaction-runner route a successful answer's body is the op's
/// answer object itself (W1.1), so an envelope is not a page.
#[test]
fn a_page_in_a_result_envelope_is_refused_by_the_decoder() {
    let page: Value = serde_json::from_slice(FIRST).unwrap();
    let enveloped = serde_json::to_vec(&json!({ "result": page })).unwrap();
    let error = crate::transport::decode_list_page(&enveloped).unwrap_err();
    assert_eq!(error.code.as_deref(), Some("invalid_reply"));
    assert_eq!(
        crate::transport::decode_list_page(FIRST).unwrap(),
        FIRST.to_vec()
    );
}

#[tokio::test]
async fn inner_pages_match_the_translate_list_and_recorded_requests() {
    let replay = Replay::payloads(1);
    let bytes = read_list(&replay).await.unwrap();
    let reference = list_ref();
    assert_eq!(reference.bytes, 841);
    assert_eq!(bytes.len() as u64, reference.bytes);
    assert_eq!(format!("{:x}", Sha256::digest(&bytes)), reference.sha256);
    let request = list::parse(&bytes, &source(), &destination()).unwrap();
    assert_eq!(request.tag_floor, Some(2));
    let rows = request.messages.as_deref().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows.len() as u64, reference.messages);
    for (row, (entry, source_mid, mid)) in rows
        .iter()
        .zip([(1, "m0003", FIRST_MID), (2, "m0004", LAST_MID)])
    {
        assert_eq!(row.entry, Some(entry));
        assert_eq!(row.source_entry, Some(Some(entry)));
        assert_eq!(row.source_mid.as_deref(), Some(source_mid));
        assert_eq!(row.mid, mid);
        assert!(!row.added && row.merged_into.is_none());
    }
    let numbering =
        Numbering::runner_for_move(rows, &request.newest, request.translates_ids()).unwrap();
    assert_eq!(numbering.runner_cut(1), Some((1, FIRST_MID)));
    assert_eq!(request.newest.mid, LAST_MID);

    let mut first: Value = serde_json::from_slice(recording!("list-page.request.json")).unwrap();
    let last: Value = serde_json::from_slice(recording!("list-page-last.request.json")).unwrap();
    assert_eq!(first["params"]["limit"], 73);
    assert_eq!(last["params"]["limit"], 1_048_576);
    first["params"]["limit"] = json!(1_048_576);
    assert_eq!(*replay.calls.lock().unwrap(), [first, last]);
}

/// Every list-page refusal Thalamus recorded, fed to the service as the
/// runner's error frame: the outcome and words the caller gets, nothing
/// written to either store, and no hold left.
#[tokio::test(start_paused = true)]
async fn recorded_refusals_map_to_gone_forbidden_or_unreadable() {
    let _serial = SERIAL.lock().await;
    let gone = "no longer has list";
    let wrong_runner = "the request names the wrong runner for it, and repeating it will not help";
    let not_served = "did not serve the page of list";
    let cases: [(&str, &[u8], &str, Option<&str>, &str); 7] = [
        (
            "gone",
            recording!("list-gone.reply.json"),
            list::LIST_GONE,
            None,
            gone,
        ),
        (
            "consumed",
            recording!("list-consumed.reply.json"),
            list::LIST_GONE,
            None,
            gone,
        ),
        (
            "aborted",
            recording!("list-aborted.reply.json"),
            list::LIST_GONE,
            None,
            gone,
        ),
        (
            "forbidden",
            recording!("list-forbidden.reply.json"),
            list::LIST_FORBIDDEN,
            Some("compaction_not_permitted"),
            "does not let this module read list",
        ),
        (
            "invalid-limit",
            recording!("list-invalid-limit.reply.json"),
            list::LIST_UNREADABLE,
            Some("invalid_params"),
            not_served,
        ),
        (
            "invalid-offset",
            recording!("list-invalid-offset.reply.json"),
            list::LIST_UNREADABLE,
            Some("invalid_params"),
            not_served,
        ),
        (
            "served by the destination",
            recording!("broca-list-page.reply.json"),
            list::LIST_UNREADABLE,
            Some("harness_move_served_by_destination"),
            wrong_runner,
        ),
    ];
    let bytes = read_list(&Replay::payloads(1)).await.unwrap();
    let request = list::parse(&bytes, &source(), &destination()).unwrap();
    for (name, body, code, cause, words) in cases {
        let refused = || {
            Err(crate::transport::runner_refusal_from_wire_for_test(
                list::LIST_PAGE,
                body,
            ))
        };
        let refusal = read_list(&Replay::new([refused()])).await.unwrap_err();
        assert_eq!(refusal.code, code, "{name}: {refusal:?}");
        assert_eq!(
            refusal.detail,
            cause.map(|code| json!({"cause": code})),
            "{name}"
        );
        assert!(refusal.message.contains(words), "{name}: {refusal:?}");

        let dir = fixture(&request);
        let path = dir.path();
        let module = service(path, Replay::new([refused()]));
        let before = snapshot(path);
        let through = settle(&module, MOVE_CHECK).await.unwrap_err();
        assert_eq!(
            (through.code, through.detail),
            (refusal.code, refusal.detail),
            "{name}"
        );
        assert_eq!(snapshot(path), before, "{name}");
        let gate = module.journal().gate();
        for chat in [source(), destination()] {
            assert!(!gate.switch_held(&chat.harness, &chat.session), "{name}");
            assert_eq!(gate.check(&chat.session_ref()), Ok(()), "{name}");
        }
    }
}

/// The pinned recording is exactly Thalamus's v3 set: every file matches
/// its sums line, and the sums file is the one Thalamus published.
#[test]
fn the_pinned_recording_is_thalamus_v3() {
    let root =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/thalamus-harness-switch-ops-v3");
    let sums = std::fs::read(root.join("SHA256SUMS")).unwrap();
    assert_eq!(
        format!("{:x}", Sha256::digest(&sums)),
        "882edcb8ca2c4230686857e2a2e0d5da171e6e24619e6bd001f05b2f2f0bc232"
    );
    let sums = String::from_utf8(sums).unwrap();
    let mut named = 0;
    for line in sums.lines() {
        let (digest, name) = line.split_once("  ").unwrap();
        let bytes = std::fs::read(root.join(name)).unwrap();
        assert_eq!(format!("{:x}", Sha256::digest(&bytes)), digest, "{name}");
        named += 1;
    }
    assert_eq!(named, 96);
    assert_eq!(std::fs::read_dir(&root).unwrap().count(), named + 1);
}

fn fixture(request: &MoveRequest) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let context = dir.path().join("context.db");
    ContextDb::create_for_tests(&context).unwrap();
    let conn = Connection::open(context).unwrap();
    let source = source().session_ref();
    let rows = request.messages.as_deref().unwrap();
    // Summarize the carried prefix while leaving the newest entry visible.
    conn.execute(
        "INSERT INTO compartments(session_id,harness,sequence,start_message,end_message,start_message_id,end_message_id,title,content,p1,created_at)
         VALUES (?1,?2,1,1,1,?3,?3,'Carried summary','Fixture text','Fixture text',1)",
        params![source.session, source.harness, rows[0].source_mid],
    ).unwrap();
    for (row, text) in rows.iter().zip(["carried prefix", "newest message"]) {
        let ordinal = i64::try_from(row.source_entry.flatten().unwrap()).unwrap();
        let mid = row.source_mid.as_deref().unwrap();
        conn.execute(
            "INSERT INTO message_history_source(session_id,harness,message_id,message_ordinal,source_version,normalized_content_hash,role,updated_at)
             VALUES (?1,?2,?3,?4,'fixture-digest','hash','user',1)",
            params![source.session, source.harness, mid, ordinal],
        ).unwrap();
        conn.execute(
            "INSERT INTO message_history_fts(rowid,session_id,message_id,message_ordinal,role,content)
             VALUES (?1,?2,?3,?1,'user',?4)",
            params![ordinal, source.session, mid, text],
        ).unwrap();
        conn.execute(
            "INSERT INTO message_fts_rowid_map(session_id,message_ordinal,fts_rowid,message_time_ms)
             VALUES (?1,?2,?2,?2)", params![source.session, ordinal],
        ).unwrap();
    }
    // A prior tag can be higher than the floor exported by the runner.
    conn.execute(
        "INSERT INTO tags(session_id,harness,message_id,type,tag_number) VALUES (?1,?2,?3,'text',42)",
        params![source.session, source.harness, rows[0].source_mid],
    ).unwrap();
    conn.execute(
        "INSERT INTO notes(session_id,harness,type,content,anchor_ordinal,created_at,updated_at)
         VALUES (?1,?2,'session','Carried note',1,1,1)",
        params![source.session, source.harness],
    )
    .unwrap();
    Store::open(&dir.path().join("sessions.db"))
        .unwrap()
        .save(
            &source,
            &Durable {
                version: 3,
                preset: Some("head".into()),
                ..Durable::default()
            },
        )
        .unwrap();
    dir
}

fn snapshot(path: &Path) -> Vec<String> {
    ["context.db", "sessions.db"]
        .into_iter()
        .flat_map(|name| dump(&path.join(name)))
        .collect()
}

fn run_direct(path: &Path, request: &MoveRequest) -> Moved {
    move_in(
        ContextDb::open_for_move(&path.join("context.db")).unwrap(),
        &Store::open_for_move(&path.join("sessions.db")).unwrap(),
        &crate::pass::Settings::default().into(),
        request,
    )
    .unwrap()
}

fn service(path: &Path, replay: Arc<Replay>) -> Module<Arc<Replay>> {
    Module::with_journal(
        replay,
        crate::pass::Settings::default(),
        Some(ContextDb::open(&path.join("context.db")).unwrap()),
        Some(Store::open(&path.join("sessions.db")).unwrap()),
        Arc::new(crate::agent_data::Journal::in_memory()),
        false,
    )
}

async fn settle(module: &Module<Arc<Replay>>, method: &str) -> Result<Value, Refusal> {
    let frame = wire::encode(
        method,
        &json!({
            "switch_id": "recorded-thalamus-move",
            "source": source(),
            "destination": destination(),
            "list": list_ref(),
        }),
    );
    // A `running` result on the paused clock is not the final answer.
    loop {
        let answer = handle(module, &frame).await?;
        if answer["state"] != "running" {
            return Ok(answer);
        }
    }
}

fn assert_shape(recorded: &Value, actual: &Value) {
    assert_eq!(
        std::mem::discriminant(recorded),
        std::mem::discriminant(actual)
    );
    match (recorded, actual) {
        (Value::Object(recorded), Value::Object(actual)) => {
            assert_eq!(recorded.len(), actual.len());
            for (field, value) in recorded {
                assert_shape(
                    value,
                    actual
                        .get(field)
                        .unwrap_or_else(|| panic!("missing {field}")),
                );
            }
        }
        (Value::Array(recorded), Value::Array(actual)) => {
            assert_eq!(recorded.len(), actual.len());
            for (recorded, actual) in recorded.iter().zip(actual) {
                assert_shape(recorded, actual);
            }
        }
        _ => {}
    }
}

#[tokio::test(start_paused = true)]
async fn recorded_pages_reach_the_real_mover_through_the_service() {
    let _serial = SERIAL.lock().await;
    let bytes = read_list(&Replay::payloads(1)).await.unwrap();
    let request = list::parse(&bytes, &source(), &destination()).unwrap();
    let dir = fixture(&request);
    let path = dir.path();
    let before = snapshot(path);

    let report = inspect_runner_list(
        &ContextDb::open_for_move(&path.join("context.db")).unwrap(),
        &Store::open_for_move(&path.join("sessions.db")).unwrap(),
        &request,
    )
    .unwrap();
    assert!(report.details.is_empty(), "{:?}", report.details);
    assert!(report.counts.values().all(|count| *count == 0));
    assert_eq!(snapshot(path), before);
    let direct = run_direct(path, &request);
    assert!(direct.warnings.is_empty());
    let moved = snapshot(path);
    assert_eq!(
        serde_json::to_vec(&run_direct(path, &request)).unwrap(),
        serde_json::to_vec(&direct).unwrap()
    );
    assert_eq!(snapshot(path), moved);

    let (method, install) = wire::decode(recording!("install-view.request.json")).unwrap();
    assert_eq!(method, "harness_move.install_view");
    let view: View = serde_json::from_value(install["view"].clone()).unwrap();
    let checkpoint: u64 = serde_json::from_value(install["tag_checkpoint"].clone()).unwrap();
    assert_eq!(checkpoint, 42);
    assert_eq!(direct.tag_checkpoint, checkpoint);
    assert_eq!(serde_json::to_value(view).unwrap(), install["view"]);
    let direct_view = serde_json::to_value(&direct.view).unwrap();
    assert_shape(&install["view"], &direct_view);
    assert_ne!(
        install["view"], direct_view,
        "the recording has different summary text"
    );

    let dir = fixture(&request);
    let path = dir.path();
    let pages = Replay::payloads(2);
    let module = service(path, Arc::clone(&pages));
    let before = snapshot(path);
    let check = settle(&module, MOVE_CHECK).await.unwrap();
    assert_eq!(
        check,
        json!({"state": "done", "ok": true, "messages": 2, "summaries": 1})
    );
    assert_eq!(snapshot(path), before);
    let run = settle(&module, MOVE_RUN).await.unwrap();
    assert_eq!(
        run,
        json!({"state": "done", "view": direct_view, "tag_checkpoint": checkpoint})
    );
    assert_eq!(pages.calls.lock().unwrap().len(), 4);
    assert!(pages.replies.lock().unwrap().is_empty());
    let kept = snapshot(path);
    assert_eq!(
        super::super::result_bytes(&settle(&module, MOVE_RUN).await.unwrap()),
        super::super::result_bytes(&run)
    );
    assert_eq!(snapshot(path), kept);
    assert_eq!(pages.calls.lock().unwrap().len(), 4);
}

/// Every refusal the compaction contract names for `harness_move.list_page`
/// (W5.8), fed to the service as the runner's error frame: each ends as one
/// closed outcome with the runner's code kept, nothing is written to either
/// store, and no hold stays.
#[tokio::test(start_paused = true)]
async fn each_list_page_refusal_of_the_contract_maps_to_one_outcome() {
    let _serial = SERIAL.lock().await;
    let bytes = read_list(&Replay::payloads(1)).await.unwrap();
    let request = list::parse(&bytes, &source(), &destination()).unwrap();
    for (code, outcome, cause) in [
        (
            "invalid_params",
            list::LIST_UNREADABLE,
            Some("invalid_params"),
        ),
        ("harness_move_list_gone", list::LIST_GONE, None),
        (
            "harness_move_served_by_destination",
            list::LIST_UNREADABLE,
            Some("harness_move_served_by_destination"),
        ),
        (
            "compaction_not_permitted",
            list::LIST_FORBIDDEN,
            Some("compaction_not_permitted"),
        ),
        (
            "unknown_method",
            list::LIST_UNREADABLE,
            Some("unknown_method"),
        ),
    ] {
        let body = serde_json::to_vec(&json!({"code": code, "message": "refused"})).unwrap();
        let error = crate::transport::runner_refusal_from_wire_for_test(list::LIST_PAGE, &body);
        let dir = fixture(&request);
        let path = dir.path();
        let module = service(path, Replay::new([Err(error)]));
        let before = snapshot(path);
        let refusal = settle(&module, MOVE_CHECK).await.unwrap_err();
        assert_eq!(refusal.code, outcome, "{code}: {refusal:?}");
        assert_eq!(
            refusal.detail,
            cause.map(|cause| json!({"cause": cause})),
            "{code}"
        );
        assert_eq!(snapshot(path), before, "{code}");
        let gate = module.journal().gate();
        for chat in [source(), destination()] {
            assert!(!gate.switch_held(&chat.harness, &chat.session), "{code}");
        }
    }
}
