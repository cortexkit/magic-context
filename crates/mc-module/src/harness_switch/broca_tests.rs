use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use cortexkit_role_compaction::rules::SignedParts;
use cortexkit_role_compaction::view::EditOp;
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::{
    dump, list, outcome_module, wire, Child, ClientError, Module, Refusal, Router, RunnerClient,
    SessionRef,
};
use super::{AppliedViewAnswer, ApplyViewAnswer, ApplyViewRequest, ReadPage, ReadRequest};
use super::{RunResult, RunResultRequest, SendReply, SendRequest, MOVE_CHECK, MOVE_RUN, SERIAL};
use crate::context_db::ContextDb;
use crate::harness_switch::{Chat, ListRef};
use crate::move_in::{inspect_runner_list, move_in, MoveRequest, Moved};
use crate::move_renumber::{Numbering, RunnerMoveObstacles};
use crate::store::{Durable, Store};

macro_rules! recording {
    ($name:literal) => {
        include_bytes!(concat!(
            "../../testdata/broca-harness-move-onto-1204/",
            $name
        ))
    };
}

const SEALED: &[u8] = recording!("sealed-list.json");
const PAGE_REQUESTS: [&[u8]; 3] = [
    recording!("harness_move.list_page.first.request.json"),
    recording!("harness_move.list_page.middle.request.json"),
    recording!("harness_move.list_page.last.request.json"),
];
const PAGE_REPLIES: [&[u8]; 3] = [
    recording!("harness_move.list_page.first.reply.json"),
    recording!("harness_move.list_page.middle.reply.json"),
    recording!("harness_move.list_page.last.reply.json"),
];

fn request() -> MoveRequest {
    serde_json::from_slice(SEALED).unwrap()
}

fn list_ref() -> ListRef {
    let reply: Value =
        serde_json::from_slice(recording!("session.import.sealed.reply.json")).unwrap();
    let mut list = reply["result"]["list"].clone();
    list["served_by"] = json!("destination");
    serde_json::from_value(list).unwrap()
}

#[derive(Clone, Default)]
struct Replay(Arc<ReplayState>);

impl std::ops::Deref for Replay {
    type Target = ReplayState;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

#[derive(Default)]
struct ReplayState {
    replies: Mutex<VecDeque<Result<Vec<u8>, ClientError>>>,
    calls: Mutex<Vec<(SessionRef, Value)>>,
}

impl Replay {
    fn pages(reads: usize) -> Self {
        Self(Arc::new(ReplayState {
            replies: Mutex::new(
                (0..reads)
                    .flat_map(|_| PAGE_REPLIES.map(|body| Ok(body.to_vec())))
                    .collect(),
            ),
            ..ReplayState::default()
        }))
    }

    fn refusal(body: &[u8]) -> Self {
        Self(Arc::new(ReplayState {
            replies: Mutex::new(VecDeque::from([Err(
                crate::transport::runner_refusal_from_wire_for_test(list::LIST_PAGE, body),
            )])),
            ..ReplayState::default()
        }))
    }
}

impl RunnerClient for Replay {
    async fn harness_move_list_page(
        &self,
        chat: &SessionRef,
        request: Value,
    ) -> Result<Vec<u8>, ClientError> {
        let frame = serde_json::from_slice(&wire::encode(list::LIST_PAGE, &request)).unwrap();
        self.calls.lock().unwrap().push((chat.clone(), frame));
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

impl Router for Replay {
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

#[test]
fn sealed_list_decodes_and_numbers_every_row_kind() {
    let request = request();
    let rows = request.messages.as_deref().unwrap();
    let numbered =
        Numbering::runner_for_move(rows, &request.newest, request.translates_ids()).unwrap();
    assert_eq!(list_ref().messages as usize, rows.len());
    assert_eq!(request.newest.ordinal, 4);
    assert_eq!(request.newest.mid, "msg_a2");
    assert_eq!(numbered.runner_cut(1), Some((1, "msg_u1")));
    // The added result extends its owner's coverage; neither the folded nor
    // the dropped row advances the summary cut past that result.
    for source in [2, 3, 4, 5] {
        assert_eq!(
            numbered.runner_cut(source),
            Some((3, "g34a4a4a64c59a788.9"))
        );
    }
}

#[tokio::test]
async fn recorded_pages_join_to_the_sealed_import() {
    let replay = Replay::pages(1);
    let chat = request().session;
    let list_ref = list_ref();
    let bytes = list::read(&replay, &chat, &list_ref).await.unwrap();
    assert_eq!(bytes, SEALED);
    assert_eq!(bytes.len() as u64, list_ref.bytes);
    assert_eq!(format!("{:x}", Sha256::digest(&bytes)), list_ref.sha256);
    assert!(replay.replies.lock().unwrap().is_empty());

    let calls = replay.calls.lock().unwrap();
    assert_eq!(calls.len(), PAGE_REQUESTS.len());
    for ((route, frame), body) in calls.iter().zip(PAGE_REQUESTS) {
        assert_eq!(route, &chat);
        let recorded: Value = serde_json::from_slice(body).unwrap();
        assert_eq!(recorded["params"]["limit"], 316);
        assert_eq!(frame["params"]["limit"], 1_048_576);
        // The sender asks for its maximum page size. Preserve the only
        // differing value, then compare the entire remaining wire body.
        let mut expected = recorded;
        expected["params"]["limit"] = json!(1_048_576);
        assert_eq!(frame, &expected);
    }
}

#[tokio::test]
async fn missing_released_and_started_lists_are_gone() {
    for (name, body) in [
        (
            "unknown",
            recording!("harness_move.list_page.unknown.error.json").as_slice(),
        ),
        (
            "released",
            recording!("harness_move.list_page.released.error.json").as_slice(),
        ),
        (
            "started",
            recording!("harness_move.list_page.started.error.json").as_slice(),
        ),
    ] {
        let refusal = list::read(&Replay::refusal(body), &request().session, &list_ref())
            .await
            .unwrap_err();
        assert_eq!(refusal.code, "list_gone", "{name}: {refusal:?}");
        assert_eq!(refusal.detail, None, "{name}");
    }
}

#[tokio::test]
async fn wrong_reader_is_forbidden_with_the_runner_code() {
    let replay = Replay::refusal(recording!("compaction-runner.wrong_reader.error.json"));
    let refusal = list::read(&replay, &request().session, &list_ref())
        .await
        .unwrap_err();
    assert_eq!(refusal.code, "list_forbidden");
    assert_eq!(
        refusal.detail,
        Some(json!({"cause": "compaction_not_permitted"}))
    );
}

const SOURCE_HARNESS: &str = "claude-code";
const SOURCE_SESSION: &str = "synthetic-old-session";
const SOURCE_RUNNER: &str = "thalamus";
const ADDED_MID: &str = "g34a4a4a64c59a788.9";

fn source() -> Chat {
    Chat {
        harness: SOURCE_HARNESS.into(),
        session: SOURCE_SESSION.into(),
        runner: SOURCE_RUNNER.into(),
    }
}

fn destination() -> Chat {
    Chat {
        harness: "runner".into(),
        session: "head".into(),
        runner: "broca".into(),
    }
}

#[test]
fn recorded_identity_and_setup_fields_are_accepted_literally() {
    let source = source();
    let mut destination = destination();
    let request = list::parse(SEALED, &source, &destination).unwrap();
    assert_eq!(request.session, destination.session_ref());
    assert_eq!(request.output_reserve, 0);
    assert_eq!(request.rules.signed_parts, SignedParts::None);
    // The sample's harness is not an alias for the harness of a live Broca chat.
    destination.harness = "broca".into();
    let refusal = list::parse(SEALED, &source, &destination).unwrap_err();
    assert_eq!(refusal.code, "list_mismatch");
}

struct Fixture(tempfile::TempDir);

impl Fixture {
    fn new(ranges: &[(i64, i64)], highest_tag: i64) -> Self {
        let fixture = Self(tempfile::tempdir().unwrap());
        ContextDb::create_for_tests(&fixture.path("context.db")).unwrap();
        let conn = fixture.context();
        let indexed: Vec<_> = request()
            .messages
            .unwrap()
            .into_iter()
            .filter_map(|row| Some((row.source_entry.flatten()? as i64, row.source_mid.unwrap())))
            .collect();
        assert_eq!(
            indexed.iter().map(|row| row.0).collect::<Vec<_>>(),
            [1, 2, 3, 4, 5]
        );

        // The list supplies source ids and ordinals, not summaries or text.
        // Seed history independently of the destination coordinates.
        let mid_at = |ordinal| &indexed.iter().find(|row| row.0 == ordinal).unwrap().1;
        for (sequence, &(start, end)) in (1_i64..).zip(ranges) {
            conn.execute(
                "INSERT INTO compartments(session_id,harness,sequence,start_message,end_message,start_message_id,end_message_id,title,content,p1,created_at)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?8,?8,1)",
                params![SOURCE_SESSION, SOURCE_HARNESS, sequence, start, end, mid_at(start), mid_at(end), format!("Summary of source {start} through {end}")],
            ).unwrap();
        }
        for ((ordinal, mid), text) in indexed.iter().zip([
            "question",
            "targettext",
            "foldedtext",
            "droppedtext",
            "newest",
        ]) {
            conn.execute(
                "INSERT INTO message_history_source(session_id,harness,message_id,message_ordinal,source_version,normalized_content_hash,role,updated_at)
                 VALUES (?1,?2,?3,?4,'fixture-digest','hash','user',1)",
                params![SOURCE_SESSION, SOURCE_HARNESS, mid, ordinal],
            ).unwrap();
            conn.execute(
                "INSERT INTO message_history_fts(rowid,session_id,message_id,message_ordinal,role,content)
                 VALUES (?1,?2,?3,?1,'user',?4)",
                params![ordinal, SOURCE_SESSION, mid, text],
            ).unwrap();
            conn.execute(
                "INSERT INTO message_fts_rowid_map(session_id,message_ordinal,fts_rowid,message_time_ms)
                 VALUES (?1,?2,?2,?2)", params![SOURCE_SESSION, ordinal],
            ).unwrap();
        }
        for (ordinal, tag) in [(1, 10), (3, 20), (4, highest_tag)] {
            conn.execute(
                "INSERT INTO tags(session_id,harness,message_id,type,tag_number) VALUES (?1,?2,?3,'text',?4)",
                params![SOURCE_SESSION, SOURCE_HARNESS, mid_at(ordinal), tag],
            ).unwrap();
        }
        conn.execute(
            "INSERT INTO notes(session_id,harness,type,content,anchor_block_id,anchor_ordinal,created_at,updated_at)
             VALUES (?1,?2,'session','Note on dropped source message',?3,4,1,1)",
            params![SOURCE_SESSION, SOURCE_HARNESS, format!("{}#0", mid_at(4))],
        ).unwrap();
        Store::open(&fixture.path("sessions.db"))
            .unwrap()
            .save(
                &source().session_ref(),
                &Durable {
                    version: 3,
                    preset: Some("head".into()),
                    ..Durable::default()
                },
            )
            .unwrap();
        fixture
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.path().join(name)
    }

    fn context(&self) -> Connection {
        crate::retire::metadata::test_guard::open(self.path("context.db")).unwrap()
    }

    fn dump(&self) -> Vec<String> {
        ["context.db", "sessions.db"]
            .into_iter()
            .flat_map(|name| dump(&self.path(name)))
            .collect()
    }

    fn inspect(&self, request: &MoveRequest) -> RunnerMoveObstacles {
        inspect_runner_list(
            &ContextDb::open_for_move(&self.path("context.db")).unwrap(),
            &Store::open_for_move(&self.path("sessions.db")).unwrap(),
            request,
        )
        .unwrap()
    }

    fn run(&self, request: &MoveRequest) -> Result<Moved, String> {
        move_in(
            ContextDb::open_for_move(&self.path("context.db"))?,
            &Store::open_for_move(&self.path("sessions.db"))?,
            &crate::pass::Settings::default().into(),
            request,
        )
    }

    fn service(&self, replay: Replay) -> Module<Replay> {
        Module::with_journal(
            replay,
            crate::pass::Settings::default(),
            Some(ContextDb::open(&self.path("context.db")).unwrap()),
            Some(Store::open(&self.path("sessions.db")).unwrap()),
            Arc::new(crate::agent_data::Journal::in_memory()),
            false,
        )
    }
}

async fn replay_outcome(module: &Module<Replay>, method: &str) -> Result<Value, Refusal> {
    outcome_module(
        module,
        method,
        &json!({
            "switch_id": "recorded-broca-move",
            "source": source(),
            "destination": destination(),
            "list": list_ref(),
        }),
    )
    .await
}

const MOVABLE: &[(i64, i64)] = &[(1, 1), (2, 4)];

#[test]
fn recorded_list_moves_history_and_retries_without_writes() {
    let request = request();
    let fixture = Fixture::new(MOVABLE, 30);
    let before = fixture.dump();
    let report = fixture.inspect(&request);
    assert!(report.details.is_empty(), "{:?}", report.details);
    assert!(
        report.counts.values().all(|count| *count == 0),
        "{:?}",
        report.counts
    );
    assert_eq!(report.unmapped_search_rows, 0);
    assert_eq!(fixture.dump(), before);

    let moved = fixture.run(&request).unwrap();
    assert_eq!(moved.view.version, 1);
    let view = serde_json::to_value(&moved.view).unwrap();
    assert_eq!(view["edits"][0]["message"]["id"], "magic-context:m0");
    assert_eq!(view["edits"][1]["message"]["id"], "magic-context:m1");
    let checksum = view["checksum"].as_str().unwrap();
    assert_eq!(checksum.len(), 64);
    assert!(checksum.bytes().all(|byte| byte.is_ascii_hexdigit()));
    assert_eq!(moved.view.edits.len(), 3);
    assert!(matches!(&moved.view.edits[2].op, EditOp::Cut { through } if through == ADDED_MID));
    assert_eq!(moved.tag_checkpoint, 40);
    assert!(moved.warnings.is_empty());
    assert_eq!(moved.source_state_kept, Some(true));
    assert_eq!(moved.fallback_ranges, 0);
    assert_eq!(moved.consolidated_blocks, 0);
    assert!(!moved.source_advanced && moved.late_source_rows.is_empty());
    assert_history(&fixture, 30);

    let bytes = serde_json::to_vec(&moved).unwrap();
    let after = fixture.dump();
    let again = fixture.run(&request).unwrap();
    assert_eq!(serde_json::to_vec(&again).unwrap(), bytes);
    assert_eq!(fixture.dump(), after);
}

fn assert_history(fixture: &Fixture, dropped_tag: i64) {
    let conn = fixture.context();
    let summaries: Vec<(i64, i64, String, String, String, String)> = conn.prepare(
        "SELECT start_message,end_message,start_message_id,end_message_id,session_id,harness FROM compartments ORDER BY sequence",
    ).unwrap().query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)))
        .unwrap().collect::<Result<_, _>>().unwrap();
    assert_eq!(
        summaries,
        [(1, 1, "msg_u1", "msg_u1"), (2, 3, "msg_a1", ADDED_MID)].map(
            |(start, end, first, last)| (
                start,
                end,
                first.into(),
                last.into(),
                "head".into(),
                "runner".into()
            )
        )
    );
    let tags: Vec<(i64, String, String, String)> = conn
        .prepare("SELECT tag_number,message_id,session_id,harness FROM tags ORDER BY tag_number")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        tags,
        [
            (10, "old_msg_u1"),
            (20, "old_folded"),
            (dropped_tag, "old_msg_idle")
        ]
        .map(|(tag, mid)| (tag, mid.into(), "head".into(), "runner".into()))
    );
    let note: (i64, String, String, String) = conn
        .query_row(
            "SELECT anchor_ordinal, anchor_block_id, session_id, harness FROM notes",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap();
    assert_eq!(
        note,
        (3, "old_msg_idle#0".into(), "head".into(), "runner".into())
    );

    let search: Vec<(i64, String, String)> = conn.prepare(
        "SELECT f.message_ordinal, f.message_id, f.content
         FROM message_history_fts f JOIN message_history_source s USING (session_id,message_id,message_ordinal)
         JOIN message_fts_rowid_map m ON m.session_id=f.session_id AND m.message_ordinal=f.message_ordinal AND m.fts_rowid=f.rowid
         WHERE f.session_id='head' AND s.harness='runner' ORDER BY f.message_ordinal",
    ).unwrap().query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap().collect::<Result<_, _>>().unwrap();
    assert_eq!(
        search,
        [
            (1, "msg_u1", "question"),
            (2, "msg_a1", "targettext\nfoldedtext"),
            (4, "msg_a2", "newest")
        ]
        .map(|(entry, mid, content)| (entry, mid.into(), content.into()))
    );
    for table in [
        "message_history_source",
        "message_history_fts",
        "message_fts_rowid_map",
    ] {
        let count: i64 = conn
            .query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 3, "{table}");
    }
    for (term, expected) in [("foldedtext", Some("msg_a1")), ("droppedtext", None)] {
        use rusqlite::OptionalExtension;
        let found: Option<String> = conn
            .query_row(
                "SELECT message_id FROM message_history_fts WHERE message_history_fts MATCH ?1",
                [term],
                |r| r.get(0),
            )
            .optional()
            .unwrap();
        assert_eq!(found.as_deref(), expected, "{term}");
    }
}

#[test]
fn stored_tag_above_the_recorded_floor_wins() {
    let request = request();
    let fixture = Fixture::new(MOVABLE, 50);
    assert_eq!(request.tag_floor, Some(40));
    let moved = fixture.run(&request).unwrap();
    assert_eq!(moved.tag_checkpoint, 50);
}

#[tokio::test(start_paused = true)]
async fn a_summary_only_of_the_dropped_row_shares_the_entry_before() {
    let _serial = SERIAL.lock().await;
    let request = request();
    let fixture = Fixture::new(&[(1, 1), (2, 3), (4, 4)], 30);
    let replay = Replay::pages(1);
    let module = fixture.service(replay.clone());
    let before = fixture.dump();
    let report = fixture.inspect(&request);
    assert!(report.details.is_empty(), "{:?}", report.details);
    let check = replay_outcome(&module, MOVE_CHECK).await.unwrap();
    assert_eq!(
        check,
        json!({"state": "done", "ok": true, "messages": 4, "summaries": 3, "hidden_unsummarized": 0})
    );
    assert_eq!(fixture.dump(), before);
    assert!(replay.replies.lock().unwrap().is_empty());

    fixture.run(&request).unwrap();
    let summaries: Vec<(i64, i64, String, String)> = fixture
        .context()
        .prepare("SELECT start_message,end_message,start_message_id,end_message_id FROM compartments ORDER BY sequence")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        summaries,
        [
            (1, 1, "msg_u1", "msg_u1"),
            (2, 3, "msg_a1", ADDED_MID),
            (3, 3, ADDED_MID, ADDED_MID)
        ]
        .map(|(start, end, first, last)| (start, end, first.into(), last.into()))
    );
}

#[tokio::test(start_paused = true)]
async fn service_checks_and_moves_the_recorded_pages_like_the_direct_mover() {
    let _serial = SERIAL.lock().await;
    let request = request();
    let direct = Fixture::new(MOVABLE, 30).run(&request).unwrap();
    let fixture = Fixture::new(MOVABLE, 30);
    let replay = Replay::pages(2);
    let module = fixture.service(replay.clone());
    let before = fixture.dump();
    let check = replay_outcome(&module, MOVE_CHECK).await.unwrap();
    assert_eq!(
        check,
        json!({"state": "done", "ok": true, "messages": 4, "summaries": 2, "hidden_unsummarized": 0})
    );
    assert_eq!(fixture.dump(), before);

    let run = replay_outcome(&module, MOVE_RUN).await.unwrap();
    let direct = serde_json::to_value(direct).unwrap();
    // The service wraps an installation result, while the direct mover also
    // reports whether it kept the old runner state.
    assert_eq!(direct["source_state_kept"], true);
    assert_eq!(
        run,
        json!({"state": "done", "view": direct["view"], "tag_checkpoint": direct["tag_checkpoint"]})
    );
    assert_history(&fixture, 30);

    assert!(replay.replies.lock().unwrap().is_empty());
    let calls = replay.calls.lock().unwrap();
    assert_eq!(calls.len(), 6);
    for ((route, frame), expected) in calls.iter().zip(PAGE_REQUESTS.iter().cycle()) {
        let recorded: Value = serde_json::from_slice(expected).unwrap();
        assert_eq!(route, &destination().session_ref());
        assert_eq!(frame["params"]["offset"], recorded["params"]["offset"]);
    }
}

/// Model Runner's recorded page replies (wire-level, bare, as the
/// compaction-runner route answers: W1.1) pass the real client's decoder
/// unchanged.
#[test]
fn closing_1205_model_runner_recorded_pages_through_the_real_decoder() {
    for (name, body) in ["first", "middle", "last"].into_iter().zip(PAGE_REPLIES) {
        let decoded = crate::transport::decode_list_page(body);
        assert_eq!(decoded.as_deref().ok(), Some(body), "{name}: {decoded:?}");
    }
}
