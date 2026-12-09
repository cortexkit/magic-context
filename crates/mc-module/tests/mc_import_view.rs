use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};

use cortexkit_role_compaction::{
    notice::Conditions,
    part::{Part, PartBody, ToolPart, ToolStatus},
    read::{Cursor, Entry, Head, ReadPage, ReadRequest, Role, Select, SessionRef},
    ride::{RideAnswer, RideCause, RideRequest},
    rules::{EditCost, ProviderRules, SignedParts},
    setup::{ModelRef, SetupRequest},
    view::{AppliedViewAnswer, ApplyViewAnswer, ApplyViewRequest, EditOp, View},
    wire::Refusal,
};
use cortexkit_role_llm_runner::{
    run::{RunResult, RunResultRequest},
    send::{SendReply, SendRequest},
};
use cortexkit_role_routing::{
    report::ReportRequest,
    select::{SelectAnswer, SelectRequest},
};
use mc_module::{
    agent_data::Journal,
    client::{Child, ClientError, RunnerClient},
    config::{Config, Loader},
    context_db::ContextDb,
    import::{
        list::{ImportList, ListNewest},
        run::{RunEngine, RunList},
        view,
        wire::{Reply, RunDone, RunParams, RunReply, WorkReply},
    },
    module::Module,
    move_in::{inspect_runner_list, move_in, MoveRequest},
    move_renumber::HostMessage,
    pass::Settings,
    route::{Project, Route},
    routing::{RouteError, Router},
    search::messages::{self, Query, Reach},
    store::Store,
};
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

type PartDigests = BTreeMap<String, BTreeMap<String, cortexkit_role_compaction::Digest>>;

struct Fixture {
    dir: tempfile::TempDir,
    engine: Arc<RunEngine>,
    route: Route,
}

impl Fixture {
    fn new(harness: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let engine = Arc::new(RunEngine {
            old_store_path: root.join("context.db"),
            module: Arc::new(ContextDb::create_for_tests(&root.join("mc.db")).unwrap()),
            session_store: root.join("sessions.db"),
            journal: Arc::new(Journal::in_memory()),
        });
        Store::open(&engine.session_store).unwrap();
        let route = Route {
            session: SessionRef::new("runner", harness, "target"),
            project: Some(Project {
                id: "destination-project".into(),
                root: root.to_str().unwrap().into(),
            }),
            workdir: None,
            agent_id: Some("agent".into()),
        };
        Self { dir, engine, route }
    }

    fn db(&self) -> Connection {
        Connection::open(self.dir.path().join("mc.db")).unwrap()
    }

    fn legacy(&self, seed: &str) {
        let db = Connection::open(&self.engine.old_store_path).unwrap();
        db.execute_batch(
            &include_str!("../testdata/context-schema.sql").replace(":applied_at", "0"),
        )
        .unwrap();
        db.execute_batch(seed).unwrap();
    }

    fn project_settings(&self) -> Config {
        let root = self.dir.path();
        let user = root.join("user.json");
        std::fs::write(
            &user,
            r#"{"memory":{"enabled":true},"history_budget_percentage":0.4}"#,
        )
        .unwrap();
        let project = root.join(".cortexkit");
        std::fs::create_dir(&project).unwrap();
        std::fs::write(
            project.join("magic-context.json"),
            r#"{"memory":{"enabled":false,"injection_budget_tokens":733},"history_budget_percentage":0.12}"#,
        )
        .unwrap();
        Config::Files(Loader::with_user_path(user))
    }

    async fn run(&self, config: Config, rows: Value) -> RunDone {
        self.run_with_digests(config, rows, PartDigests::new())
            .await
            .unwrap()
    }

    async fn run_with_digests(
        &self,
        config: Config,
        rows: Value,
        digests: PartDigests,
    ) -> Result<RunDone, Refusal> {
        self.run_with_list(config, rows, 110_000, |messages| {
            for row in messages {
                for part in &mut row.parts {
                    part.edit_id = Some(part.part.clone());
                    part.digest = digests
                        .get(&row.mid)
                        .and_then(|parts| parts.get(&part.part))
                        .cloned();
                }
            }
        })
        .await
    }

    async fn run_with_list(
        &self,
        config: Config,
        rows: Value,
        window: u64,
        prepare: impl FnOnce(&mut [HostMessage]),
    ) -> Result<RunDone, Refusal> {
        let mut messages: Vec<HostMessage> = serde_json::from_value(rows).unwrap();
        prepare(&mut messages);
        let newest = messages.iter().rev().find_map(|row| {
            Some(ListNewest {
                mid: row.mid.clone(),
                ordinal: row.entry?,
                digest: None,
            })
        });
        let mut setup = setup(
            newest
                .as_ref()
                .map(|n| Cursor::new(n.ordinal, &n.mid, "digest")),
        );
        setup.context_window = window;
        let request: RunParams = serde_json::from_value(json!({
            "import_id":"test", "project_id":"destination-project", "agent_id":"agent",
            "source":{"harness": self.route.session.harness, "session":"old"},
            "destination":{"harness":self.route.session.harness,"session":"target","runner":"runner","session_ref":"opaque"},
            "list":{"served_by":"destination","id":"list","messages":messages.len(),"bytes":0,"sha256":"0".repeat(64)},
            "floor":100,
        })).unwrap();
        let digest = format!(
            "{:x}",
            Sha256::digest(serde_json::to_vec(&request).unwrap())
        );
        let db = self.engine.module.clone();
        let route = self.route.clone();
        let bytes = self
            .engine
            .run(
                request,
                digest,
                || async {
                    Ok(RunList {
                        list: ImportList {
                            messages,
                            newest,
                            tag_floor: None,
                        },
                        opencode_db: None,
                    })
                },
                move |input| view::build(db, &config, &route, &setup, input),
            )
            .await?;
        let reply: Reply<RunReply> = serde_json::from_slice(&bytes).unwrap();
        let WorkReply::Done { done } = reply.result else {
            panic!("expected a completed import");
        };
        Ok(done)
    }
}

fn setup(newest: Option<Cursor>) -> SetupRequest {
    let mut setup = SetupRequest::new(
        "head",
        ModelRef::new("test", "fixture"),
        110_000,
        10_000,
        ProviderRules::new(SignedParts::None, EditCost::Suffix),
        vec![],
        1,
    );
    setup.newest = newest;
    setup
}

fn tail(view: &View) -> Vec<EditOp> {
    view.edits
        .iter()
        .filter_map(|edit| match &edit.op {
            EditOp::Replace { .. } | EditOp::Drop { .. } => Some(edit.op.clone()),
            _ => None,
        })
        .collect()
}

fn drop(mid: &str, part: &str) -> EditOp {
    EditOp::Drop {
        mid: mid.into(),
        part: Some(part.into()),
    }
}

fn tool(part: &str, call_id: &str, number: u64) -> Part {
    Part::new(
        part,
        PartBody::Tool(
            ToolPart::new(call_id, "read", json!({}), ToolStatus::Completed)
                .with_output("original tool output")
                .with_output_bytes(20),
        ),
    )
    .with_tag(number)
}

fn replaced(mid: &str, part: &Part, number: u64) -> EditOp {
    EditOp::Replace {
        mid: mid.into(),
        part: part.id.clone(),
        field: "output".into(),
        value: json!(format!("[dropped §{number}§]")),
        expect: part.digest.clone(),
    }
}

#[tokio::test]
async fn applies_pending_queued_drops_even_for_unnumbered_parts() {
    let f = Fixture::new("opencode2");
    f.legacy("INSERT INTO tags(id,session_id,harness,tag_number,type,message_id,status,drop_mode) VALUES
        (41,'old','opencode2',1,'message','old-b:p0','dropped','full'),
        (42,'old','opencode2',2,'file','old-b:file1','active','full'),
        (43,'old','opencode2',3,'tool','old-b'||char(0)||'invoke','dropped','skeleton_real'),
        (44,'old','opencode2',4,'tool','old-b'||char(0)||'other','dropped','truncated'),
        (45,'old','opencode2',5,'tool','old-b'||char(0)||'edit','dropped','edit_marker'),
        (46,'old','opencode2',6,'tool','old-b'||char(0)||'queued','dropped','skeleton_real'),
        (47,'old','opencode2',7,'file','old-b:file6','dropped','truncated'),
        (48,'old','opencode2',8,'message','old-a:p0','dropped','full'),
        (49,'old','opencode2',9,'file','old-c:file1','dropped','full');
        INSERT INTO pending_ops(session_id,harness,tag_id,operation) VALUES
        ('old','opencode2',2,'drop'),('old','opencode2',6,'drop');
        INSERT INTO compartments(session_id,harness,sequence,start_message,end_message,
          start_message_id,end_message_id,title,content,p1,created_at)
        VALUES ('old','opencode2',1,1,1,'old-a','old-a','Title','Imported history','Imported history',3);");
    let edited = tool("a-edited", "edit", 105);
    let truncated = tool("b-truncated", "other", 104);
    let skeleton = tool("c-skeleton", "invoke", 103);
    let digests = PartDigests::from([(
        "b".into(),
        [&edited, &truncated, &skeleton]
            .into_iter()
            .map(|part| (part.id.clone(), part.digest.clone()))
            .collect(),
    )]);
    let done = f.run_with_digests(Settings::default().into(), json!([
        {"mid":"a", "source_mid":"old-a", "entry":1, "parts":[{"part":"covered", "kind":"text"}]},
        {"mid":"b", "source_mid":"old-b", "entry":2,
         "parts":[{"part":"z-text","kind":"text"}, {"part":"m-queued-file","kind":"file"},
                  {"part":"c-skeleton","kind":"tool_call","call_id":"invoke"},
                  {"part":"b-truncated","kind":"tool_call","call_id":"other"},
                  {"part":"a-edited","kind":"tool_call","call_id":"edit"},
                  {"part":"d-queued-tool","kind":"tool_call","call_id":"queued"},
                  {"part":"f-unnumbered","kind":"file"}],
         "numbers":[{"part":0,"number":101},{"part":2,"number":103},{"part":3,"number":104},
                    {"part":4,"number":105},{"part":5,"number":106}]},
        {"mid":"c", "source_mid":"old-c", "entry":3, "parts":[
          {"part":"newest", "kind":"text"}, {"part":"a-next-row", "kind":"file"}],
         "numbers":[{"part":0,"number":111}]}
    ]), digests).await.unwrap();
    assert_eq!(done.summaries, 1);
    assert_eq!(done.tag_checkpoint, 111);
    assert_eq!(cut(&done.view), Some("a"));
    assert_eq!(done.queued_drops_applied, 2);
    assert_eq!(
        done.tags_unresolved, 4,
        "unnumbered parts can be dropped without inheriting their old numbers"
    );
    assert_eq!(
        tail(&done.view),
        [
            replaced("b", &edited, 105),
            replaced("b", &truncated, 104),
            replaced("b", &skeleton, 103),
            drop("b", "d-queued-tool"),
            drop("b", "f-unnumbered"),
            drop("b", "m-queued-file"),
            drop("b", "z-text"),
            drop("c", "a-next-row"),
        ]
    );
    let db = f.db();
    let state: String = db.query_row(
        "SELECT status || ':' || drop_mode FROM tags WHERE session_id='target' AND tag_number=106",
        [], |row| row.get(0),
    ).unwrap();
    assert_eq!(state, "dropped:full");
    for table in ["pending_ops", "session_agent"] {
        let rows: i64 = db
            .query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(rows, 0, "{table}");
    }
}

#[tokio::test]
async fn strips_kept_signed_thinking_and_drop_wins_over_replacement() {
    let f = Fixture::new("opencode2");
    f.legacy(
        "INSERT INTO tags(session_id,harness,tag_number,type,message_id,status,drop_mode)
        VALUES ('old','opencode2',1,'reasoning','a:p1','dropped','truncated');",
    );
    let signed = Part::new(
        "signed-tagged",
        PartBody::Reasoning {
            text: Some("tagged thinking".into()),
            text_bytes: Some(15),
        },
    )
    .with_seal(cortexkit_role_compaction::part::Seal::Signed);
    let digests = PartDigests::from([("a".into(), [(signed.id, signed.digest)].into())]);
    let done = f
        .run_with_digests(
            Settings::default().into(),
            json!([
                {"mid":"a", "entry":1, "parts":[
                    {"part":"signed-kept", "kind":"reasoning", "signed":true},
                    {"part":"signed-tagged", "kind":"thinking", "signed":true},
                    {"part":"unsigned-kept", "kind":"thinking"},
                    {"part":"text", "kind":"text"}],
                 "numbers":[{"part":1,"number":101},{"part":3,"number":102}]}
            ]),
            digests,
        )
        .await
        .unwrap();
    assert_eq!(cut(&done.view), None);
    assert_eq!(
        tail(&done.view),
        [drop("a", "signed-kept"), drop("a", "signed-tagged")]
    );
}

#[tokio::test]
async fn replacement_requires_and_uses_the_installed_part_digest() {
    let rows = json!([
        {"mid":"a", "entry":1, "parts":[{"part":"text", "kind":"text"}],
         "numbers":[{"part":0,"number":101}]},
        {"mid":"b", "entry":2,
         "parts":[{"part":"call-part", "kind":"tool_call", "call_id":"call-id"}],
         "numbers":[{"part":0,"number":102}]}
    ]);
    let fixture = || {
        let f = Fixture::new("opencode2");
        f.legacy(
            "INSERT INTO tags(session_id,harness,tag_number,type,message_id,status,drop_mode)
            VALUES ('old','opencode2',7,'tool','b'||char(0)||'call-id','dropped','truncated');",
        );
        f
    };
    for digests in [
        PartDigests::new(),
        PartDigests::from([("b".into(), [("call-part".into(), "".into())].into())]),
    ] {
        let f = fixture();
        let refusal = f
            .run_with_digests(Settings::default().into(), rows.clone(), digests)
            .await
            .err()
            .unwrap();
        assert!(refusal
            .message
            .contains("Missing destination digest for message b, part call-part"));
        assert!(Store::open(&f.engine.session_store)
            .unwrap()
            .load(&f.route.session)
            .is_none());
    }
    // The list key used for legacy alignment is not the renderer's part id.
    let part = tool("102", "call-id", 102);
    let done = fixture()
        .run_with_list(Settings::default().into(), rows, 110_000, |messages| {
            messages[1].parts[0].edit_id = Some(part.id.clone());
            messages[1].parts[0].digest = Some(part.digest.clone());
        })
        .await
        .unwrap();
    assert_eq!(tail(&done.view), vec![replaced("b", &part, 102)]);
    let entries = [
        text(1, "a", "raw question"),
        Entry::new(2, "b", Role::Assistant, 2, vec![part]),
    ];
    cortexkit_compaction_view::render::apply(&entries, &done.view).unwrap();
}

#[tokio::test]
async fn derived_thalamus_list_builds_edits_and_preserves_unaddressable_drops_as_unresolved() {
    let f = Fixture::new("pi");
    f.legacy("INSERT INTO tags(id, session_id, harness, tag_number, type, message_id, status, drop_mode) VALUES
        (11,'old','pi',1,'message','demo-user:p0','dropped','full'),
        (12,'old','pi',2,'reasoning','demo-assistant:p0','active','full'),
        (13,'old','pi',3,'tool','demo-assistant'||char(0)||'demo-call','dropped','truncated');
        INSERT INTO pending_ops(session_id,harness,tag_id,operation) VALUES ('old','pi',2,'drop');");
    let recorded: Value = serde_json::from_slice(include_bytes!(
        "../testdata/thalamus-import-samples-v2/list.json"
    ))
    .unwrap();
    let part = tool("102", "demo-call", 102);
    // Give the tool an edit id and the user text a source ordinal, but no
    // edit id. The unresolved text drop must not be copied as applied.
    let done = f
        .run_with_list(
            Settings::default().into(),
            recorded["messages"].clone(),
            110_000,
            |messages| {
                messages[0].parts[0].text_ordinal = Some(0);
                messages[1].parts[1].edit_id = Some(part.id.clone());
                messages[1].parts[1].digest = Some(part.digest.clone());
            },
        )
        .await
        .unwrap();
    assert_eq!(done.tags_unresolved, 2);
    assert_eq!(done.queued_drops_applied, 0);
    assert_eq!(
        tail(&done.view),
        vec![replaced("demo-assistant", &part, 102)]
    );
    let copied: i64 = f
        .db()
        .query_row(
            "SELECT count(*) FROM tags WHERE session_id='target'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        copied, 1,
        "unaddressable drops must not be copied as applied"
    );
}

#[tokio::test]
async fn derived_pi_and_omp_views_drop_the_text_proven_by_ordinal() {
    for (harness, stored) in [("pi", "pi"), ("oh-my-pi", "omp")] {
        let f = Fixture::new(harness);
        f.legacy(&format!(
            "INSERT INTO tags(session_id, harness, tag_number, type, message_id, status, drop_mode) VALUES
             ('old','{stored}',1,'message','user:p0','dropped','full'),
             ('old','{stored}',2,'message','assistant:p1','dropped','full');"
        ));
        let done = f
            .run_with_list(
                Settings::default().into(),
                json!([
                    {"mid":"user", "entry":1, "pi":{"type":"message","role":"user"},
                     "parts":[{"part":"image","kind":"file","edit_id":"image"},
                              {"part":"question","kind":"text","edit_id":"question","text_ordinal":0}],
                     "source_parts":[0,1], "numbers":[{"part":1,"number":101}]},
                    {"mid":"assistant", "entry":2, "pi":{"type":"message","role":"assistant"},
                     "parts":[{"part":"thinking","kind":"reasoning","edit_id":"thinking"},
                              {"part":"first","kind":"text","edit_id":"first","text_ordinal":0},
                              {"part":"second","kind":"text","edit_id":"second","text_ordinal":1}],
                     "source_parts":[0,1,2], "numbers":[{"part":1,"number":102},{"part":2,"number":103}]}
                ]),
                110_000,
                |_| {},
            )
            .await
            .unwrap();
        assert_eq!(
            tail(&done.view),
            [drop("user", "question"), drop("assistant", "second")],
            "{harness} must not drop the earlier image or first text"
        );
        assert_eq!(done.tags_unresolved, 0, "{harness}");
    }
}

#[tokio::test]
async fn no_history_or_head_seals_a_raw_view_at_the_effective_floor() {
    let f = Fixture::new("opencode2");
    f.legacy(
        "INSERT INTO tags(session_id,harness,tag_number,type,message_id)
        VALUES ('old','opencode2',120,'file','not-listed:file0');",
    );
    let done = f
        .run(
            Settings {
                memory_enabled: false,
                ..Settings::default()
            }
            .into(),
            json!([
                {"mid":"a", "entry":1,"parts":[{"part":"file","kind":"file"}]}
            ]),
        )
        .await;
    assert_eq!(done.view, View::seal(1, vec![]));
    assert_eq!(done.tail_messages, 1);
    assert_eq!(done.summaries, 0);
    assert_eq!(done.tag_checkpoint, 120);
}

fn cut(view: &View) -> Option<&str> {
    view.edits.iter().find_map(|edit| match &edit.op {
        EditOp::Cut { through } => Some(through.as_str()),
        _ => None,
    })
}

fn move_request() -> MoveRequest {
    serde_json::from_value(json!({
        "session": {"runner":"other-runner","harness":"pi","session":"moved"},
        "source_harness":"oh-my-pi", "source_session":"target", "source_runner_entries":true,
        "preset":"head","model":ModelRef::new("test","fixture"),"context_window":110000,
        "output_reserve":10000,"rules":ProviderRules::new(SignedParts::None, EditCost::Suffix),
        "now":10,"newest":Cursor::new(1,"a","digest"),
        "messages":[{"mid":"a", "entry":1, "source_entry":1}]
    }))
    .unwrap()
}

fn seed_detached(f: &Fixture, sequence: i64) {
    f.db().execute("INSERT INTO compartments(session_id,harness,sequence,start_message,end_message,
             start_message_id,end_message_id,title,content,p1,created_at)
        VALUES ('target','oh-my-pi',?1,0,0,'','','Before reset','Detached history','Detached history',3);", [sequence]).unwrap();
}

#[test]
fn detached_history_does_not_block_a_later_harness_switch() {
    let f = Fixture::new("oh-my-pi");
    seed_detached(&f, 1);
    let store = Store::open(&f.engine.session_store).unwrap();
    let request = move_request();
    let report = inspect_runner_list(&f.engine.module, &store, &request).unwrap();
    assert!(
        report.counts.values().all(|count| *count == 0),
        "{:?}",
        report.details
    );
    let moved = move_in(
        ContextDb::open(&f.dir.path().join("mc.db")).unwrap(),
        &store,
        &Settings::default().into(),
        &request,
    )
    .unwrap();
    assert_eq!(cut(&moved.view), None);
    assert!(head_text(&moved.view).contains("Detached history"));
    let rows = f.engine.module.compartments("pi", "moved").unwrap();
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(
        (row.sequence, row.start_message, row.end_message),
        (1, 0, 0)
    );
    assert!(row.start_message_id.is_empty() && row.end_message_id.is_empty());
}

#[test]
fn move_precheck_rejects_detached_history_after_mapped_history() {
    let f = Fixture::new("oh-my-pi");
    seed_detached(&f, 2);
    f.db()
        .execute_batch(
            "INSERT INTO compartments(session_id,harness,sequence,start_message,end_message,
             start_message_id,end_message_id,title,content,p1,created_at)
        VALUES ('target','oh-my-pi',1,1,1,'a','a','Mapped','Mapped','Mapped',3);",
        )
        .unwrap();
    let store = Store::open(&f.engine.session_store).unwrap();
    let report = inspect_runner_list(&f.engine.module, &store, &move_request()).unwrap();
    assert!(
        report
            .details
            .iter()
            .any(|message| message == "Detached summary 2 follows a summary that covers messages."),
        "{:?}",
        report.details
    );
}

fn head_text(view: &View) -> String {
    view.edits
        .iter()
        .filter_map(|edit| match &edit.op {
            EditOp::Insert { message, .. } => Some(message.texts.join("\n")),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[tokio::test]
async fn omp_before_list_history_has_no_cut_and_uses_project_settings() {
    let f = Fixture::new("oh-my-pi");
    f.legacy(
        "INSERT INTO compartments(session_id,harness,sequence,start_message,end_message,
          start_message_id,end_message_id,title,content,p1,created_at)
        VALUES ('old','omp',1,1,9,'before-reset-a','before-reset-b',
          'Before the reset','Old history kept','Old history kept',3),
          ('old','omp',2,10,20,'before-reset-c','before-reset-d',
          'Still before the reset','Second old summary','Second old summary',4);",
    );
    let done = f
        .run(
            f.project_settings(),
            json!([
                {"mid":"a", "entry":1, "pi":{"type":"message","role":"user"},
                 "parts":[{"part":"text", "kind":"text"}], "numbers":[{"part":0,"number":101}]}
            ]),
        )
        .await;
    assert_eq!(cut(&done.view), None);
    assert_eq!(done.tail_messages, 1);
    assert_eq!(done.summaries, 2);
    let head = head_text(&done.view);
    assert!(head.find("Old history kept").unwrap() < head.find("Second old summary").unwrap());
    assert!(tail(&done.view).is_empty());
    let stored = Store::open(&f.engine.session_store)
        .unwrap()
        .load(&f.route.session)
        .unwrap();
    let baseline = stored.baseline.unwrap();
    let shape = baseline.shape.as_ref().unwrap();
    assert!(!shape.memory_enabled);
    assert_eq!(shape.memory_budget_tokens, 733);
    assert_eq!(shape.history_budget_percentage_bp, Some(1200));
    let client = setup_installed(
        &f,
        vec![text(1, "a", "First raw entry")],
        &done.view,
        Config::Files(Loader::with_user_path(f.dir.path().join("user.json"))),
    )
    .await;
    let selects = client.0.reads.lock().unwrap();
    assert!(matches!(
        selects.first(),
        Some(Select::After {
            after_ordinal: None,
            ..
        })
    ));
    assert!(!selects
        .iter()
        .any(|select| matches!(select, Select::Mids { .. })));
    assert!(client.0.offered.lock().unwrap().is_empty());
    let rows = f.engine.module.compartments("oh-my-pi", "target").unwrap();
    assert_eq!(rows.len(), 2);
    assert!(rows
        .iter()
        .all(|row| row.start_message == 0 && row.end_message == 0));
}

fn cursor(entry: &Entry) -> Cursor {
    Cursor::new(entry.ordinal, &entry.mid, entry.digest.clone())
}

struct Runner {
    entries: Vec<Entry>,
    installed: View,
    read_back: Mutex<Vec<View>>,
    offered: Mutex<Vec<View>>,
    reads: Mutex<Vec<Select>>,
}

#[derive(Clone)]
struct Client(Arc<Runner>);

impl RunnerClient for Client {
    async fn read(&self, _: &SessionRef, request: ReadRequest) -> Result<ReadPage, ClientError> {
        self.0.reads.lock().unwrap().push(request.select.clone());
        let entries = match request.select {
            Select::After {
                after_ordinal,
                limit,
            } => self
                .0
                .entries
                .iter()
                .filter(|entry| entry.ordinal > after_ordinal.unwrap_or(0))
                .take(limit.unwrap_or(u64::MAX) as usize)
                .cloned()
                .collect(),
            Select::Mids { mids } => self
                .0
                .entries
                .iter()
                .filter(|entry| mids.contains(&entry.mid))
                .cloned()
                .collect(),
            other => panic!("unexpected read selector: {other:?}"),
        };
        let mut head = Head::new();
        head.newest = self.0.entries.last().map(cursor);
        head.applied_view = Some(self.0.installed.applied());
        Ok(ReadPage::new(entries, head))
    }

    async fn apply_view(
        &self,
        _: &SessionRef,
        request: ApplyViewRequest,
    ) -> Result<ApplyViewAnswer, ClientError> {
        self.0.offered.lock().unwrap().push(request.view);
        Ok(ApplyViewAnswer::Accepted)
    }

    async fn applied_view(&self, _: &SessionRef) -> Result<AppliedViewAnswer, ClientError> {
        let mut reply = AppliedViewAnswer::new();
        reply.view = Some(self.0.installed.clone());
        self.0
            .read_back
            .lock()
            .unwrap()
            .push(self.0.installed.clone());
        Ok(reply)
    }

    async fn send(&self, _: &SessionRef, _: SendRequest) -> Result<SendReply, ClientError> {
        panic!("Setup must not send a model request")
    }

    async fn send_child(&self, _: &Child, _: SendRequest) -> Result<SendReply, ClientError> {
        panic!("Setup must not start a child run")
    }

    async fn child_result(&self, _: &Child, _: RunResultRequest) -> Result<RunResult, ClientError> {
        panic!("no child run was started")
    }
}

impl Router for Client {
    async fn select(&self, _: SelectRequest) -> Result<SelectAnswer, RouteError> {
        panic!("Setup must not select a child runner")
    }

    async fn report(&self, _: ReportRequest) {
        panic!("no child run was started")
    }
}

fn text(ordinal: u64, mid: &str, content: &str) -> Entry {
    let mut part = Part::new(
        "text",
        PartBody::Text {
            text: content.into(),
        },
    );
    part.tag = Some(100 + ordinal);
    Entry::new(ordinal, mid, Role::User, ordinal, vec![part])
}

async fn setup_installed(f: &Fixture, entries: Vec<Entry>, view: &View, config: Config) -> Client {
    let mut request = setup(entries.last().map(cursor));
    request.applied_view = Some(view.applied());
    let client = Client(Arc::new(Runner {
        entries,
        installed: view.clone(),
        read_back: Mutex::new(vec![]),
        offered: Mutex::new(vec![]),
        reads: Mutex::new(vec![]),
    }));
    let module = Module::new(
        client.clone(),
        config,
        Some(ContextDb::open(&f.dir.path().join("mc.db")).unwrap()),
        Some(Store::open(&f.engine.session_store).unwrap()),
    );
    module.setup(f.route.clone(), request).unwrap();
    module.idle_foreground(&f.route.session).await.unwrap();
    module.search_idle(&f.route.session).await.unwrap();
    client
}

#[tokio::test]
async fn first_setup_adopts_imported_version_and_checksum_without_rebuilding() {
    let f = Fixture::new("opencode2");
    f.legacy(
        "INSERT INTO compartments(session_id,harness,sequence,start_message,end_message,
          start_message_id,end_message_id,title,content,p1,created_at)
        VALUES ('old','opencode2',1,1,1,'a','a','Title','Imported history','Imported history',3);",
    );
    let done = f
        .run(
            f.project_settings(),
            json!([
                {"mid":"a", "entry":1, "parts":[{"part":"text", "kind":"text"}]},
                {"mid":"b", "entry":2, "parts":[{"part":"text", "kind":"text"}],
                 "numbers":[{"part":0,"number":102}]}
            ]),
        )
        .await;
    let entries = vec![text(1, "a", "covered"), text(2, "b", "raw tail")];
    let client = setup_installed(
        &f,
        entries,
        &done.view,
        Config::Files(Loader::with_user_path(f.dir.path().join("user.json"))),
    )
    .await;
    assert_eq!(
        client.0.read_back.lock().unwrap().as_slice(),
        std::slice::from_ref(&done.view)
    );
    assert!(client.0.offered.lock().unwrap().is_empty());
    let stored = Store::open(&f.engine.session_store)
        .unwrap()
        .load(&f.route.session)
        .unwrap();
    assert_eq!(stored.version, done.view.version);
    assert_eq!(stored.newest_applied, done.view.version);
}

#[tokio::test]
async fn over_limit_ride_fits_the_imported_history_in_a_smaller_window() {
    let f = Fixture::new("opencode2");
    f.legacy("");
    let old = Connection::open(&f.engine.old_store_path).unwrap();
    let counter = mc_module::count::Counter::for_model(Some("test/fixture"));
    let unit = "Preserve the sorted index and validate the session before publishing diagnostics. ";
    let body = unit.repeat((8_000 / counter.count(unit)) as usize);
    let covered = 30;
    for n in 1..=covered {
        old.execute(
            "INSERT INTO compartments(session_id,harness,sequence,start_message,end_message,
              start_message_id,end_message_id,title,content,p1,p2,p3,p4,created_at)
              VALUES ('old','opencode2',?1,?1,?1,?2,?2,?3,?4,?4,'Brief summary','Brief summary','Brief summary',3)",
            params![n as i64, format!("m{n}"), format!("History {n}"), body],
        ).unwrap();
    }
    let settings = Settings {
        history_budget_percentage: 0.5,
        memory_enabled: false,
        ..Settings::default()
    };
    let entries: Vec<_> = (1..=covered + 1)
        .map(|n| text(n, &format!("m{n}"), "raw conversation"))
        .collect();
    let rows = Value::Array(entries.iter().map(|entry| json!({
        "mid": entry.mid, "entry": entry.ordinal, "parts":[{"part":"text", "kind":"text"}],
        "numbers":[{"part":0,"number":100+entry.ordinal}]
    })).collect());
    let imported = f
        .run_with_list(settings.clone().into(), rows, 1_000_000, |_| {})
        .await
        .unwrap();
    let head_tokens = |view: &View| {
        view.edits
            .iter()
            .filter_map(|edit| match &edit.op {
                EditOp::Insert { message, .. } => Some(
                    message
                        .texts
                        .iter()
                        .map(|text| counter.count(text))
                        .sum::<u64>(),
                ),
                _ => None,
            })
            .sum::<u64>()
    };
    let stored_rows = || {
        f.db().query_row(
        "SELECT json_group_array(json_array(id, sequence, start_message, end_message, start_message_id,
            end_message_id, title, content, p1, p2, p3, p4))
         FROM (SELECT * FROM compartments WHERE session_id='target' ORDER BY sequence)",
        [], |row| row.get::<_, String>(0),
    ).unwrap()
    };
    let before = stored_rows();
    let large = head_tokens(&imported.view);
    assert!(
        large > 200_000,
        "the installed head must be too big for the new window ({large})"
    );
    let mut request = setup(entries.last().map(cursor));
    request.model = ModelRef::new("test", "smaller");
    request.context_window = 200_000;
    request.applied_view = Some(imported.view.applied());
    let client = Client(Arc::new(Runner {
        entries: entries.clone(),
        installed: imported.view.clone(),
        read_back: Mutex::default(),
        offered: Mutex::default(),
        reads: Mutex::default(),
    }));
    let module = Module::new(
        client.clone(),
        settings,
        Some(ContextDb::open(&f.dir.path().join("mc.db")).unwrap()),
        Some(Store::open(&f.engine.session_store).unwrap()),
    );
    module.setup(f.route.clone(), request.clone()).unwrap();
    module.idle_foreground(&f.route.session).await.unwrap();
    assert_eq!(
        *client.0.read_back.lock().unwrap(),
        vec![imported.view.clone()]
    );
    assert!(
        client.0.offered.lock().unwrap().is_empty(),
        "Setup adopts the installed view"
    );

    let conditions = Conditions::new(
        request.model,
        request.context_window,
        request.output_reserve,
        request.rules,
    );
    let mut ride = RideRequest::new(vec![RideCause::OverLimit], 10_000, conditions)
        .with_request_tokens(large + 20);
    ride.applied_view = Some(imported.view.applied());
    let RideAnswer::View { view } = module.ride(&f.route.session, ride).await.unwrap() else {
        panic!("the first over-limit request must get a fitting view");
    };
    assert!(view.version > imported.view.version);
    assert_eq!(cut(&view), cut(&imported.view));
    cortexkit_compaction_view::render::apply(&entries, &view).unwrap();
    assert!(
        head_tokens(&view) + 20 <= 190_000,
        "rebuilt head must leave room for the raw tail and request framing"
    );
    assert_eq!(
        stored_rows(),
        before,
        "rendering the smaller head must not rewrite the imported summaries"
    );
}

#[tokio::test]
async fn omp_offset_import_is_searchable_once_per_message_after_setup() {
    let f = Fixture::new("oh-my-pi");
    f.legacy("INSERT INTO compartments(session_id,harness,sequence,start_message,end_message,
          start_message_id,end_message_id,title,content,p1,created_at) VALUES
        ('old','omp',1,1,20,'before-reset-a','before-reset-b','Before reset','Old history','Old history',3),
        ('old','omp',2,21,24,'a','d','After reset','Recent history','Recent history',4);");
    let ids = ["a", "b", "c", "d", "e"];
    let db = Connection::open(&f.engine.old_store_path).unwrap();
    for (i, mid) in (1_i64..).zip(ids) {
        let ordinal = 20 + i;
        db.execute("INSERT INTO message_history_fts(rowid,session_id,message_ordinal,message_id,role,content)
                    VALUES (?1,'old',?1,?2,'user',?3)", params![ordinal, mid, format!("zirconium {mid}")]).unwrap();
        db.execute(
            "INSERT INTO message_fts_rowid_map VALUES ('old',?1,?1,10)",
            [ordinal],
        )
        .unwrap();
        db.execute(
            "INSERT INTO message_history_source VALUES ('old',?2,?1,'fixture-v1','hash','user','omp',11)",
            params![ordinal, mid],
        )
        .unwrap();
    }
    db.execute(
        "INSERT INTO message_history_index VALUES ('old',25,0,12,'omp')",
        [],
    )
    .unwrap();
    std::mem::drop(db);
    let entries = (1..)
        .zip(ids)
        .map(|(i, mid)| text(i, mid, &format!("zirconium {mid}")))
        .collect::<Vec<_>>();
    let rows = entries.iter().map(|entry| json!({
        "mid":entry.mid, "entry":entry.ordinal, "pi":{"type":"message","role":"user"},
        "parts":[{"part":"text", "kind":"text"}], "numbers":[{"part":0,"number":100+entry.ordinal}]
    })).collect::<Vec<_>>();
    let done = f.run(Settings::default().into(), json!(rows)).await;
    assert_eq!(cut(&done.view), Some("d"));
    assert_eq!(done.summaries, 2);
    let before: i64 = f
        .db()
        .query_row(
            "SELECT last_indexed_ordinal FROM message_history_index WHERE session_id='target'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let client = setup_installed(&f, entries, &done.view, Settings::default().into()).await;
    assert!(client.0.offered.lock().unwrap().is_empty());
    let db = f.db();
    let hits = messages::search(
        &db,
        "target",
        &Query {
            text: "zirconium",
            limit: 10,
            probes: &[],
            dates: None,
            visible: None,
        },
        i64::MAX,
        false,
        &Reach::Mapped,
    );
    let mut matched = hits
        .into_iter()
        .map(|hit| hit.message_id)
        .collect::<Vec<_>>();
    matched.sort();
    assert_eq!(matched, ids);
    assert_eq!(before, 5);
    let summaries = f.engine.module.compartments("oh-my-pi", "target").unwrap();
    assert_eq!(summaries.len(), 2);
    assert_eq!(
        (summaries[1].start_message, summaries[1].end_message),
        (1, 4)
    );
}
