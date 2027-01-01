use super::*;
use crate::context_db::open_connection;
use crate::pass::Settings;
use crate::store::Durable;
use serde_json::{json, Value};

#[path = "guarded_tests.rs"]
mod guarded_tests;

#[path = "indirect_guard_tests.rs"]
mod indirect_guard_tests;
#[path = "resume_race_tests.rs"]
mod resume_race_tests;
#[path = "retire_tests.rs"]
mod retire_tests;
#[path = "row_identity_tests.rs"]
mod row_identity_tests;
#[path = "search_progress_tests.rs"]
mod search_progress_tests;
#[path = "stretch_rekey_tests.rs"]
mod stretch_rekey_tests;
#[path = "text_budget_tests.rs"]
mod text_budget_tests;

#[path = "thalamus_agy_tests.rs"]
mod thalamus_agy_tests;
#[path = "thalamus_fixture_tests.rs"]
mod thalamus_fixture;
#[path = "thalamus_reverse_fixture_tests.rs"]
mod thalamus_reverse_fixture;
#[path = "thalamus_reverse_tests.rs"]
mod thalamus_reverse_tests;
#[path = "thalamus_tests.rs"]
mod thalamus_tests;

const FORWARD: &str = include_str!("../../testdata/harness-change-move/forward.json");
const REVERSE: &str = include_str!("../../testdata/harness-change-move/reverse.json");
const REFUSE: &str = include_str!("../../testdata/harness-change-move/refuse.json");
const SOURCE: &str = "oc-synthetic";
const RUNNER: &str = "thalamus-harness";

fn request(text: &str) -> MoveRequest {
    serde_json::from_str(text).unwrap()
}

#[test]
fn final_move_warning_reports_the_hold_and_actual_search_deletes_once() {
    let fixture = Fixture::new();
    let req = request(FORWARD);
    CRASH_PHASE.with_borrow_mut(|phase| *phase = Some("stage/ready"));
    assert!(fixture.run(&req).unwrap_err().starts_with(MOVE_INCOMPLETE));
    let conn = fixture.context();
    conn.execute_batch("INSERT INTO message_history_fts(rowid,session_id,message_id,message_ordinal,role,content) VALUES
      (1,'oc-synthetic','oc-1',1,'user','late indexed text'),
      (2,'oc-synthetic','oc-2',2,'user','more late text');
      INSERT INTO message_fts_rowid_map(session_id,message_ordinal,fts_rowid) VALUES
      ('oc-synthetic',1,1),('oc-synthetic',2,2);").unwrap();

    let (reply, logs) = crate::test_log::logged(|| fixture.run(&req));
    let reply = reply.unwrap();
    assert!(!reply.source_advanced && reply.late_source_rows.is_empty());
    let warning = "the old worker left rows while the chat was moving";
    let warnings = logs
        .lines()
        .filter(|line| line.contains(warning))
        .collect::<Vec<_>>();
    assert_eq!(warnings.len(), 1, "{logs}");
    assert!(
        warnings[0].contains("removed_search_row_count=2") && warnings[0].contains("hold_ms="),
        "{}",
        warnings[0]
    );

    let (retry, logs) = crate::test_log::logged(|| fixture.run(&req));
    assert!(!retry.unwrap().source_advanced);
    assert!(!logs.contains(warning), "{logs}");
}

struct Fixture(tempfile::TempDir);

#[test]
fn switch_keeps_summary_postings_and_word_hits() {
    let fixture = Fixture::new();
    let conn = fixture.context();
    let shadows = |conn: &Connection| {
        [
            "SELECT json_array(id,hex(block)) FROM compartments_fts_data ORDER BY id",
            "SELECT json_array(id,hex(sz)) FROM compartments_fts_docsize ORDER BY id",
            "SELECT json_array(segid,hex(term),pgno) FROM compartments_fts_idx ORDER BY segid,term",
        ]
        .map(|sql| rows(conn, sql, &[]))
    };
    let before = shadows(&conn);
    let hits = super::summary_word_hits(&conn, "opencode2", SOURCE, "details");
    assert_eq!(hits, 2);
    drop(conn);

    fixture.run(&request(FORWARD)).unwrap();
    let conn = fixture.context();
    assert_eq!(
        shadows(&conn),
        before,
        "a switch must not rewrite any FTS shadow rows"
    );
    assert_eq!(
        super::summary_word_hits(&conn, "claude-code", "cc-synthetic", "details"),
        hits
    );
    super::summary_word_integrity(&conn);
}

fn many_notes(conn: &Connection, count: i64) {
    conn.execute(
        "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<?1)
         INSERT INTO notes(id,session_id,harness,content,created_at,updated_at)
         SELECT 1000+2*i,'oc-synthetic','opencode2','planned note',1,1 FROM n",
        [count],
    )
    .unwrap();
}

#[test]
fn thousands_of_rows_use_few_saved_steps_and_leave_a_late_gap_at_source() {
    let _clock = writer::fixed_clock(writer::Clock::Stop, 1);
    let fixture = Fixture::new();
    many_notes(&fixture.context(), 4096);
    let path = fixture.path("context.db");
    at_next_commit("rekey/notes", move || {
        // This id is between two discovered ids in a later unit. A plain
        // range would pick it up even though it arrived after discovery.
        open_connection(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE)
            .unwrap()
            .execute_batch(
                "INSERT INTO notes(id,session_id,harness,content,created_at,updated_at)
             VALUES(1601,'oc-synthetic','opencode2','late note',1,1);",
            )
            .unwrap();
    });
    let reply = fixture.run(&request(FORWARD)).unwrap();
    assert_eq!(reply.late_source_rows.get("notes"), Some(&1));
    let conn = fixture.context();
    assert_eq!(
        conn.query_row(
            "SELECT content FROM notes WHERE session_id='oc-synthetic'",
            [],
            |r| r.get::<_, String>(0)
        )
        .unwrap(),
        "late note"
    );
    assert_eq!(
        conn.query_row(
            "SELECT count(*) FROM notes WHERE session_id='cc-synthetic'",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        4096
    );
    let key = runner::progress_key("opencode2", SOURCE);
    let progress = crate::move_batches::record(&conn, &key).unwrap().unwrap();
    let steps = progress["batches"].as_u64().unwrap();
    assert!(steps <= 96, "saved {steps} steps for 4096 rows");
    super::summary_word_integrity(&conn);
}

impl Fixture {
    fn new() -> Self {
        let fixture = Self(tempfile::tempdir().unwrap());
        ContextDb::create_for_tests(&fixture.path("context.db")).unwrap();
        let conn = fixture.context();
        for (start, end, sequence) in [(1, 2, 1), (3, 6, 2)] {
            conn.execute(
                "INSERT INTO compartments(session_id,harness,sequence,start_message,end_message,start_message_id,end_message_id,title,content,p1,p2,created_at)
                 VALUES (?1,'opencode2',?2,?3,?4,?5,?6,'Carried summary','Details','Details','Summary tier two',1)",
                params![SOURCE, sequence, start, end, format!("oc-{start}"), format!("oc-{end}")],
            ).unwrap();
        }
        conn.execute("UPDATE compartment_history_versions SET generation='fixture-generation' WHERE session_id=?1", [SOURCE]).unwrap();
        conn.execute(
            "UPDATE replica_state SET store_id='12345678901234567890123456789012' WHERE id=1",
            [],
        )
        .unwrap();
        Store::open(&fixture.path("sessions.db"))
            .unwrap()
            .save(
                &SessionRef::new(RUNNER, "opencode2", SOURCE),
                &Durable {
                    version: 3,
                    preset: Some("head".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        fixture
    }

    fn path(&self, name: &str) -> std::path::PathBuf {
        self.0.path().join(name)
    }

    fn context(&self) -> Connection {
        crate::retire::metadata::test_guard::open(self.path("context.db")).unwrap()
    }

    fn run(&self, request: &MoveRequest) -> Result<Moved, String> {
        let context = self.path("context.db");
        let sessions = self.path("sessions.db");
        let (db, store) = if request.translates_ids() {
            (
                ContextDb::open_for_move(&context)?,
                Store::open_for_move(&sessions)?,
            )
        } else {
            (ContextDb::open(&context)?, Store::open(&sessions)?)
        };
        move_in(
            db,
            &store,
            &crate::pass::Settings::default().into(),
            request,
        )
    }

    fn bytes(&self) -> [Vec<u8>; 2] {
        ["context.db", "sessions.db"].map(|name| {
            let path = self.path(name);
            Connection::open(&path)
                .unwrap()
                .execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")
                .unwrap();
            std::fs::read(path).unwrap()
        })
    }

    fn record_cut(&self, cut: u64) {
        let store = Store::open_for_move(&self.path("sessions.db")).unwrap();
        let key = SessionRef::new(RUNNER, "opencode2", SOURCE);
        let mut state = store.load(&key).unwrap();
        state.cut = Some(cut);
        state.newest_applied = state.version;
        store.save(&key, &state).unwrap();
    }

    fn inspect(&self, request: &MoveRequest) -> crate::move_renumber::RunnerMoveObstacles {
        crate::move_in::inspect_runner_list(
            &ContextDb::open_for_move(&self.path("context.db")).unwrap(),
            &Store::open_for_move(&self.path("sessions.db")).unwrap(),
            request,
        )
        .unwrap()
    }

    fn from_bytes(bytes: &[Vec<u8>; 2]) -> Self {
        let copied = Self(tempfile::tempdir().unwrap());
        for (file, bytes) in ["context.db", "sessions.db"].into_iter().zip(bytes) {
            std::fs::write(copied.path(file), bytes).unwrap();
        }
        copied
    }

    fn refuses_unchanged(&self, request: &MoveRequest, message: &str) {
        let before = self.bytes();
        let report = self.inspect(request);
        assert!(
            report
                .details
                .iter()
                .any(|error| error.starts_with(message)),
            "first pass missed {message}: {:?}",
            report.details
        );
        let refused = self.run(request).unwrap_err();
        assert!(
            refused.starts_with(message),
            "expected {message}, got {refused}"
        );
        for (i, after) in self.bytes().iter().enumerate() {
            assert!(
                after == &before[i],
                "refusal {refused} changed database {i}"
            );
        }
    }

    fn fence(&self, harness: &str, session: &str) -> Value {
        crate::move_batches::record(&self.context(), &fence_key(harness, session))
            .unwrap()
            .unwrap()
    }

    fn stretch(&self, index: i64, sequence: i64, from: i64, to: i64, valid: bool) {
        use crate::summary::stretch::{fingerprint, summaries, writer_input};
        let conn = self.context();
        let members = summaries(&conn, "opencode2", SOURCE, sequence, sequence).unwrap();
        let fingerprint = if valid {
            fingerprint(&writer_input(&members))
        } else {
            "stale".into()
        };
        conn.execute(
            "INSERT INTO history_stretches(session_id,harness,stretch_index,first_sequence,last_sequence,first_message,last_message,members,input_tokens,input_fingerprint,created_at,p1,p4,written_at)
             VALUES (?1,'opencode2',?2,?3,?3,?4,?5,1,100,?6,1,'Paid full stretch','Paid short stretch',1)",
            params![SOURCE, index, sequence, from, to, fingerprint],
        ).unwrap();
    }

    fn score(&self) {
        let conn = self.context();
        conn.execute_batch(
            "PRAGMA foreign_keys=ON;
             INSERT INTO compartment_score_revisions(id,session_id,compartment_id,source_identity,old_importance,new_importance,rubric_version,prompt_hash,model,seed_ids,job_id,batch_id,attempt_id,completed_at,reason)
               VALUES (1,'oc-synthetic',1,'content',50,60,1,'prompt','model','[]','job','batch','attempt',1,'test');
             INSERT INTO compartment_score_selections(session_id,compartment_id,sequence,revision_id,origin,job_id,batch_id,attempt_id)
               VALUES ('oc-synthetic',1,1,1,'publication','job','batch','attempt'), ('oc-synthetic',1,2,1,'undo',null,null,null);",
        ).unwrap();
    }

    fn carry_rows(&self) {
        self.context().execute_batch(
            "CREATE TRIGGER fixture_replica_clock AFTER INSERT ON replica_outbox BEGIN
                 UPDATE replica_outbox SET created_at=1 WHERE id=NEW.id;
             END;
             UPDATE compartments SET p1_embedding=zeroblob(4),p1_embedding_model_id='synthetic';
             INSERT INTO compartment_chunk_embeddings(compartment_id,session_id,harness,project_path,start_ordinal,end_ordinal,chunk_hash,model_id,dims,vector,created_at)
               SELECT id,session_id,harness,'synthetic-project',start_message,end_message,'hash','model',1,zeroblob(4),1 FROM compartments;
             INSERT INTO compartment_events(session_id,harness,compartment_id,kind,created_at)
               VALUES ('oc-synthetic','opencode2',1,'Carried event',1);
             INSERT INTO session_projects(session_id,harness,project_path,updated_at) VALUES ('oc-synthetic','opencode2','synthetic-project',1);
             INSERT INTO notes(session_id,harness,type,content,anchor_block_id,anchor_ordinal,created_at,updated_at)
               VALUES ('oc-synthetic','opencode2','session','Carried note','oc-2#0',2,1,1);
             INSERT INTO session_facts(session_id,harness,category,content,created_at,updated_at)
               VALUES ('oc-synthetic','opencode2','architecture','Carried fact',1,1);
             INSERT INTO memory_publications(publication_id,project_path,source_session_id) VALUES ('publication','synthetic-project','oc-synthetic');
             INSERT INTO memory_fact_blocks(publication_id,source_session_id,start_ordinal,end_ordinal,role,parts_json,joined_text)
               VALUES ('publication','oc-synthetic',1,2,'user','[]','Original text');
             INSERT INTO memory_stage_attempts(stage_key,project_path,publication_id,run_attempt,stage,session_id,harness,carrier,state,request_json,started_at)
               VALUES ('stage','synthetic-project','publication',1,'classify','oc-synthetic','opencode2','ck-mc:thalamus-harness','published','{}',1);
             INSERT INTO primer_candidates(project_path,session_id,harness,question,normalized_question,source_compartment_start,source_compartment_end,source_start_message_id,source_end_message_id,source_message_time,created_at)
               VALUES ('synthetic-project','oc-synthetic','opencode2','How?','how',1,2,'oc-1','oc-2',1,1);
             INSERT INTO primers(project_path,question,source_candidate_provenance,created_at,updated_at)
               VALUES ('synthetic-project','How?','[{\"session_id\":\"oc-synthetic\",\"harness\":\"opencode2\",\"source_compartment_start\":1,\"source_compartment_end\":2,\"source_start_message_id\":\"oc-1\",\"source_end_message_id\":\"oc-2\"},{\"session_id\":\"oc-synthetic-next\",\"harness\":\"opencode2\",\"source_start_message_id\":\"oc-1\"}]',1,1);
             INSERT INTO message_history_source(session_id,harness,message_id,message_ordinal,source_version,normalized_content_hash,role,updated_at)
               VALUES ('oc-synthetic','opencode2','oc-4',4,'old-content-digest','hash','user',1),
                      ('oc-synthetic','opencode2','oc-5',5,'removed','hash','user',1);
             INSERT INTO message_history_fts(rowid,session_id,message_id,message_ordinal,role,content)
               VALUES (10,'oc-synthetic','oc-4',4,'user','portable sapphire'),(11,'oc-synthetic','oc-5',5,'user','merged message');
             INSERT INTO message_fts_rowid_map(session_id,message_ordinal,fts_rowid,message_time_ms)
               VALUES ('oc-synthetic',4,10,1),('oc-synthetic',5,11,2);
             INSERT INTO schema_migrations_meta(key,value)
               VALUES ('message_index_skip:[\"oc-synthetic\",\"oc-6\"]','{\"ordinal\":6}');",
        ).unwrap();
    }

    fn colliding_blocks(&self, role: &str, third: bool) {
        let conn = self.context();
        for (ordinal, role, text) in [
            (4, "user", "first"),
            (5, role, "second"),
            (7, "user", "first"),
        ]
        .into_iter()
        .take(if third { 3 } else { 2 })
        {
            conn.execute("INSERT INTO memory_fact_blocks(publication_id,source_session_id,start_ordinal,end_ordinal,role,parts_json,joined_text)
                           VALUES ('publication',?1,?2,?2,?3,?4,?5)", params![SOURCE,ordinal,role,json!([text]).to_string(),text]).unwrap();
            let block = conn.last_insert_rowid();
            conn.execute("INSERT INTO memory_pending_facts(project_path,publication_id,fact_index,category,content)
                           VALUES ('synthetic-project','publication',?1,'fact','Evidence')", [ordinal]).unwrap();
            conn.execute(
                "INSERT INTO memory_fact_block_links(fact_id,block_id) VALUES (?1,?2)",
                params![conn.last_insert_rowid(), block],
            )
            .unwrap();
        }
    }
}

fn same_id() -> MoveRequest {
    let mut list: Value = serde_json::from_str(FORWARD).unwrap();
    list["messages"] = json!((1..=6)
        .map(|i| json!({"entry":i,"source_entry":i,"mid":format!("oc-{i}")}))
        .collect::<Vec<_>>());
    list["newest"]["mid"] = "oc-6".into();
    serde_json::from_value(list).unwrap()
}

#[test]
fn runner_move_with_unchanged_message_ids_covers_list_tags() {
    let fixture = Fixture::new();
    let mut req = same_id();
    req.tag_floor = Some(0);
    req.messages.as_mut().unwrap()[4].numbers =
        vec![crate::move_renumber::PartNumber { part: 0, number: 8 }];
    assert_eq!(fixture.run(&req).unwrap().tag_checkpoint, 8);
}

#[test]
fn translated_runner_move_leaves_pi_settled_at_rows_at_the_source_id() {
    use crate::retire::tests::fixture_tests::{pi_settled_at_rows, seed_pi_settled_at};

    let fixture = Fixture::new();
    let conn =
        crate::sqlite_checkpoint::open_context(&fixture.path("context.db"), Default::default())
            .unwrap();
    let expected = seed_pi_settled_at(&conn, SOURCE);
    let req = request(FORWARD);
    assert!(req.translates_ids() && req.session.session != SOURCE);
    let moved = fixture.run(&req).unwrap();
    assert!(!moved.source_advanced && moved.late_source_rows.is_empty());
    assert_eq!(pi_settled_at_rows(&conn), expected);
}

#[test]
fn runner_move_refuses_bad_source_mid_without_a_write() {
    Fixture::new().refuses_unchanged(&request(REFUSE), "ordinal_mismatch:");
}

#[test]
fn runner_move_checks_duplicate_ids_independently_on_both_sides() {
    let fixture = Fixture::new();
    let mut req = request(FORWARD);
    let rows = req.messages.as_mut().unwrap();
    rows[1].source_mid = Some("oc-1".into());
    fixture.refuses_unchanged(
        &req,
        "invalid_messages: source message oc-1 is listed twice",
    );
    let mut req = request(FORWARD);
    req.messages.as_mut().unwrap()[1].mid = "cc-a".into();
    fixture.refuses_unchanged(&req, "invalid_messages: message cc-a is listed twice");
    let mut req = request(FORWARD);
    req.messages.as_mut().unwrap()[2].source_mid = Some("oc-not-present".into());
    fixture.refuses_unchanged(
        &req,
        "invalid_messages: cc-b-result has source_mid but no source entry",
    );
}

#[test]
fn runner_only_request_with_translated_messages_is_refused_without_writes() {
    let fixture = Fixture::new();
    let mut req = request(FORWARD);
    req.session.session = SOURCE.into();
    req.session.harness = "opencode2".into();
    let before = fixture.bytes();
    assert_eq!(
        fixture.run(&req).unwrap_err(),
        format!("invalid_request: {RUNNER_ONLY_GUIDANCE}")
    );
    assert!(fixture.bytes() == before);
}

#[test]
fn runner_move_requires_coverage_above_the_cut() {
    let fixture = Fixture::new();
    fixture
        .context()
        .execute_batch(
            "UPDATE compartments SET end_message=3,end_message_id='oc-3' WHERE sequence=2",
        )
        .unwrap();
    fixture.refuses_unchanged(
        &request(FORWARD),
        "summaries_do_not_reach_newest: destination entry 5",
    );
    fixture.refuses_unchanged(
        &same_id(),
        "summaries_do_not_reach_newest: destination entry 4",
    );
    assert_eq!(
        fixture.inspect(&request(FORWARD)).counts["summaries_do_not_reach_newest"],
        1
    );
    assert_eq!(
        fixture.inspect(&same_id()).counts["summaries_do_not_reach_newest"],
        2
    );
}

fn leave_interior_gap(fixture: &Fixture) {
    fixture
        .context()
        .execute_batch(
            "UPDATE compartments SET start_message=4,start_message_id='oc-4' WHERE sequence=2",
        )
        .unwrap();
}

fn leave_source_five_unsummarized(fixture: &Fixture) {
    fixture.context().execute_batch(
        "UPDATE compartments SET end_message=4,end_message_id='oc-4' WHERE sequence=2;
         INSERT INTO compartments(session_id,harness,sequence,start_message,end_message,start_message_id,end_message_id,title,content,p1,created_at)
         SELECT session_id,harness,3,6,6,'oc-6','oc-6',title,content,p1,created_at
         FROM compartments WHERE sequence=2;",
    ).unwrap();
}

#[test]
fn runner_move_refuses_an_unsummarized_visible_merge_contributor() {
    let fixture = Fixture::new();
    leave_source_five_unsummarized(&fixture);
    let req = request(FORWARD);
    // At source cut 4 the merge target is already below the projected cut,
    // but its unsummarized contributor remains visible in the source.
    for cut in [3, 4] {
        fixture.record_cut(cut);
        fixture.refuses_unchanged(&req, "summaries_do_not_reach_newest: destination entry 5");
        let report = fixture.inspect(&req);
        assert_eq!(report.counts["summaries_do_not_reach_newest"], 1);
        assert_eq!(report.hidden_unsummarized, 0);
    }
    fixture.record_cut(5);
    let report = fixture.inspect(&req);
    assert!(report.details.is_empty(), "{:?}", report.details);
    assert_eq!(report.hidden_unsummarized, 1);
    assert_eq!(through(&fixture.run(&req).unwrap()), Some("cc-d"));
    assert_eq!(fixture.fence("opencode2", SOURCE)["hidden_unsummarized"], 1);
}

#[test]
fn runner_move_refuses_the_same_visible_row_when_it_is_not_merged() {
    let fixture = Fixture::new();
    leave_source_five_unsummarized(&fixture);
    fixture.record_cut(3);
    let mut req = request(FORWARD);
    let rows = req.messages.as_mut().unwrap();
    let five = rows
        .iter_mut()
        .find(|r| r.source_entry == Some(Some(5)))
        .unwrap();
    five.merged_into = None;
    five.entry = Some(6);
    let six = rows
        .iter_mut()
        .find(|r| r.source_entry == Some(Some(6)))
        .unwrap();
    six.entry = Some(7);
    req.newest.ordinal = 7;
    fixture.refuses_unchanged(&req, "summaries_do_not_reach_newest: destination entry 6");
    assert_eq!(
        fixture.inspect(&req).counts["summaries_do_not_reach_newest"],
        1
    );
}

#[test]
fn runner_move_keeps_hidden_gap_and_renders_the_same_head() {
    let fixture = Fixture::new();
    leave_interior_gap(&fixture);
    fixture.record_cut(5);
    // Keep ordinals but translate every id. The rendered headings include
    // ordinals, so they can be byte-identical only if the positions agree.
    let mut req = request(FORWARD);
    req.messages = Some(
        (1..=6)
            .map(|n| {
                serde_json::from_value(json!({
                    "source_mid": format!("oc-{n}"), "source_entry": n,
                    "mid": format!("dst-{n}"), "entry": n,
                }))
                .unwrap()
            })
            .collect(),
    );
    req.newest = Cursor::new(6, "dst-6", "synthetic");
    let route = Route {
        session: SessionRef::new(RUNNER, "opencode2", SOURCE),
        project: req.project.clone(),
        workdir: None,
        paying_agent: None,
        chat_scope: None,
        agent_id: None,
    };
    let setup = SetupRequest::new(
        req.preset.clone(),
        req.model.clone(),
        req.context_window,
        req.output_reserve,
        req.rules.clone(),
        Vec::new(),
        req.now,
    )
    .with_newest(Cursor::new(6, "oc-6", "synthetic"));
    let db = ContextDb::open_for_move(&fixture.path("context.db")).unwrap();
    let mut source = Session::new(
        &route,
        &setup,
        preset::features("head").unwrap(),
        Some(Arc::new(db)),
    );
    source.load_summaries();
    let source_view = source
        .first_view_after_move(&crate::pass::Settings::default(), Some((5, "oc-5")))
        .unwrap();
    let head_bytes = |view: &cortexkit_role_compaction::view::View| {
        let head: Vec<_> = view
            .edits
            .iter()
            .map(|edit| &edit.op)
            .filter(|op| crate::summary::head::is_head(op))
            .collect();
        assert!(!head.is_empty());
        serde_json::to_vec(&head).unwrap()
    };
    let report = fixture.inspect(&req);
    let moved = fixture.run(&req).unwrap();
    assert!(report.details.is_empty(), "{:?}", report.details);
    assert_eq!(report.hidden_unsummarized, 1);
    assert_eq!(head_bytes(&moved.view), head_bytes(&source_view));
    assert_eq!(through(&moved), Some("dst-5"));
    let store = Store::open_for_move(&fixture.path("sessions.db")).unwrap();
    assert_eq!(store.load(&req.session).unwrap().cut, Some(5));
    assert_eq!(fixture.fence("opencode2", SOURCE)["hidden_unsummarized"], 1);
    let conn = fixture.context();
    let mut sql = conn
        .prepare(
            "SELECT start_message, end_message, start_message_id, end_message_id
        FROM compartments WHERE session_id=?1 AND harness=?2 ORDER BY sequence",
        )
        .unwrap();
    let mapped: Vec<(_, _, String, String)> = sql
        .query_map(params![req.session.session, req.session.harness], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get(2)?,
                r.get(3)?,
            ))
        })
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        mapped,
        [
            (1, 2, "dst-1".into(), "dst-2".into()),
            (4, 6, "dst-4".into(), "dst-6".into())
        ]
    );
}

#[test]
fn runner_move_refuses_gap_visible_above_recorded_cut() {
    let fixture = Fixture::new();
    leave_interior_gap(&fixture);
    fixture.record_cut(2);
    let req = request(FORWARD);
    fixture.refuses_unchanged(&req, "summaries_do_not_reach_newest: destination entry 4");
    let report = fixture.inspect(&req);
    assert_eq!(report.hidden_unsummarized, 0);
    assert_eq!(report.counts["summaries_do_not_reach_newest"], 1);
    // The added tool result shifts source 3 to destination 4. A cut at 3
    // in the source hides the gap even though its destination ordinal is 4.
    fixture.record_cut(3);
    assert_eq!(fixture.inspect(&req).hidden_unsummarized, 1);
    assert_eq!(through(&fixture.run(&req).unwrap()), Some("cc-d"));
}

#[test]
fn runner_move_splits_a_gap_at_the_recorded_cut() {
    let fixture = Fixture::new();
    fixture
        .context()
        .execute_batch(
            "UPDATE compartments SET start_message=5,start_message_id='oc-5' WHERE sequence=2",
        )
        .unwrap();
    let req = request(FORWARD);
    fixture.record_cut(3);
    let report = fixture.inspect(&req);
    assert_eq!(report.hidden_unsummarized, 1);
    assert_eq!(report.counts["summaries_do_not_reach_newest"], 1);
    fixture.refuses_unchanged(&req, "summaries_do_not_reach_newest: destination entry 5");
    fixture.record_cut(4);
    let report = fixture.inspect(&req);
    assert!(report.details.is_empty(), "{:?}", report.details);
    assert_eq!(report.hidden_unsummarized, 2);
    assert_eq!(through(&fixture.run(&req).unwrap()), Some("cc-d"));
}

#[test]
fn runner_move_classifies_a_gap_before_the_first_summary() {
    for cut in [Some(5), Some(0), None] {
        let fixture = Fixture::new();
        fixture
            .context()
            .execute_batch(
                "UPDATE compartments SET start_message=2,start_message_id='oc-2' WHERE sequence=1",
            )
            .unwrap();
        if let Some(cut) = cut {
            fixture.record_cut(cut);
        }
        let req = request(FORWARD);
        let report = fixture.inspect(&req);
        if cut == Some(0) {
            assert_eq!(report.hidden_unsummarized, 0);
            assert_eq!(report.counts["summaries_do_not_reach_newest"], 1);
            fixture.refuses_unchanged(&req, "summaries_do_not_reach_newest: destination entry 1");
        } else {
            assert!(report.details.is_empty(), "{:?}", report.details);
            assert_eq!(report.hidden_unsummarized, 1);
            assert_eq!(through(&fixture.run(&req).unwrap()), Some("cc-d"));
            assert_eq!(fixture.fence("opencode2", SOURCE)["hidden_unsummarized"], 1);
        }
    }
}

#[test]
fn runner_move_counts_a_hidden_gap_once_with_overlapping_summaries() {
    let fixture = Fixture::new();
    leave_interior_gap(&fixture);
    fixture.context().execute_batch(
        "INSERT INTO compartments(session_id,harness,sequence,start_message,end_message,start_message_id,end_message_id,title,content,p1,created_at)
         SELECT session_id,harness,0,1,1,'oc-1','oc-1',title,content,p1,created_at
         FROM compartments WHERE sequence=1;",
    ).unwrap();
    let req = request(FORWARD);
    let report = fixture.inspect(&req);
    assert!(report.details.is_empty(), "{:?}", report.details);
    assert_eq!(report.hidden_unsummarized, 1);
    assert_eq!(through(&fixture.run(&req).unwrap()), Some("cc-d"));
    let mapped: String = fixture.context().query_row(
        "SELECT group_concat(mapped_range, ';') FROM (
           SELECT start_message || ':' || end_message || ':' || start_message_id || ':' || end_message_id AS mapped_range
           FROM compartments WHERE session_id='cc-synthetic' ORDER BY sequence
         )", [], |row| row.get(0),
    ).unwrap();
    assert_eq!(mapped, "1:1:cc-a:cc-a;1:3:cc-a:cc-b-result;5:6:cc-d:cc-d.2");
}

#[test]
fn runner_move_keeps_gaps_without_a_recorded_cut_in_both_entry_points() {
    for source_runner in [Some(RUNNER), None] {
        for missing_row in [false, true] {
            let fixture = Fixture::new();
            leave_interior_gap(&fixture);
            let sessions = fixture.path("sessions.db");
            if missing_row {
                Connection::open(&sessions)
                    .unwrap()
                    .execute("DELETE FROM sessions", [])
                    .unwrap();
            }
            let store = Store::open_for_move(&sessions).unwrap();
            if source_runner.is_some() {
                // A cut on a different runner must not supply a cut for this one.
                store
                    .save(
                        &SessionRef::new("other-runner", "opencode2", SOURCE),
                        &Durable {
                            cut: Some(0),
                            ..Durable::default()
                        },
                    )
                    .unwrap();
            }
            let req = request(FORWARD);
            let db = || ContextDb::open_for_move(&fixture.path("context.db")).unwrap();
            let report = inspect_runner_list_at(&db(), &store, &req, source_runner).unwrap();
            assert!(report.details.is_empty(), "{:?}", report.details);
            assert_eq!(report.hidden_unsummarized, 1);
            let config = crate::pass::Settings::default().into();
            let moved = match source_runner {
                Some(runner) => move_in_from_runner(db(), &store, &config, &req, runner),
                None => move_in(db(), &store, &config, &req),
            }
            .unwrap();
            assert_eq!(through(&moved), Some("cc-d"));
            assert_eq!(fixture.fence("opencode2", SOURCE)["hidden_unsummarized"], 1);
        }
    }
}

#[test]
fn runner_move_owner_end_accepts_a_hidden_gap_with_exact_next_start() {
    let fixture = Fixture::new();
    leave_interior_gap(&fixture);
    fixture
        .context()
        .execute_batch("UPDATE compartments SET end_message_id='oc-1' WHERE sequence=1")
        .unwrap();
    fixture.record_cut(3);
    let req = request(FORWARD);
    let report = fixture.inspect(&req);
    assert!(report.details.is_empty(), "{:?}", report.details);
    assert_eq!(report.hidden_unsummarized, 1);
    fixture.run(&req).unwrap();
    let end: String = fixture
        .context()
        .query_row(
            "SELECT end_message_id FROM compartments WHERE sequence=1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(end, "cc-b-result");
}

#[test]
fn runner_move_owner_end_refuses_a_gap_with_shifted_next_start() {
    let fixture = Fixture::new();
    leave_interior_gap(&fixture);
    fixture
        .context()
        .execute_batch(
            "UPDATE compartments SET end_message_id='oc-1' WHERE sequence=1;
         UPDATE compartments SET start_message_id='oc-3' WHERE sequence=2",
        )
        .unwrap();
    fixture.record_cut(3);
    let req = request(FORWARD);
    assert_eq!(fixture.inspect(&req).counts["ordinal_mismatch"], 2);
    fixture.refuses_unchanged(&req, "ordinal_mismatch: summary 1");
}

#[test]
fn runner_name_change_with_same_ids_clamps_the_latest_and_maps_the_added_end() {
    let fixture = Fixture::new();
    let mut list: Value = serde_json::from_str(FORWARD).unwrap();
    for row in list["messages"].as_array_mut().unwrap() {
        if let Some(mid) = row.as_object_mut().unwrap().remove("source_mid") {
            row["mid"] = mid;
        }
    }
    list["newest"]["mid"] = "oc-6".into();
    let req = serde_json::from_value(list).unwrap();
    assert_eq!(through(&fixture.run(&req).unwrap()), Some("oc-4"));
    let end: String = fixture
        .context()
        .query_row(
            "SELECT end_message_id FROM compartments WHERE sequence=1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(end, "cc-b-result");
}

#[test]
fn runner_move_refuses_an_invalid_merge_target_without_writes() {
    for entry in [0, 3, 7] {
        let fixture = Fixture::new();
        let mut req = request(FORWARD);
        req.messages.as_mut().unwrap()[5].merged_into = Some(entry);
        fixture.refuses_unchanged(&req, "invalid_messages: oc-5 cannot merge");
    }
}

#[test]
fn runner_move_counts_an_added_results_entry_as_covered() {
    let fixture = Fixture::new();
    let mut req = request(FORWARD);
    req.messages.as_mut().unwrap().truncate(3);
    let end = req.messages.as_mut().unwrap();
    end.push(
        serde_json::from_value(
            json!({"source_mid":"oc-3","source_entry":3,"mid":"cc-c","entry":4}),
        )
        .unwrap(),
    );
    req.newest = Cursor::new(4, "cc-c", "synthetic");
    fixture
        .context()
        .execute_batch("DELETE FROM compartments WHERE sequence=2")
        .unwrap();
    assert_eq!(through(&fixture.run(&req).unwrap()), Some("cc-b-result"));
    let end: (i64, String) = fixture
        .context()
        .query_row(
            "SELECT end_message,end_message_id FROM compartments",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(end, (3, "cc-b-result".into()));
}

fn through(moved: &Moved) -> Option<&str> {
    moved.view.edits.iter().find_map(|edit| match &edit.op {
        cortexkit_role_compaction::view::EditOp::Cut { through } => Some(through.as_str()),
        _ => None,
    })
}

#[test]
fn runner_move_translates_search_summary_and_primer_ids_without_losing_rows() {
    let fixture = Fixture::new();
    fixture.carry_rows();
    let moved = fixture.run(&request(FORWARD)).unwrap();
    assert_eq!(through(&moved), Some("cc-d"));
    assert_eq!(moved.tag_checkpoint, 42);
    let conn = fixture.context();
    let actual: String = conn.query_row(
        "SELECT group_concat(id || ':' || start_message || ':' || end_message || ':' || start_message_id || ':' || end_message_id, '|')
         FROM (SELECT * FROM compartments WHERE session_id='cc-synthetic' AND harness='claude-code' ORDER BY sequence)", [], |r| r.get(0),
    ).unwrap();
    assert_eq!(actual, "1:1:3:cc-a:cc-b-result|2:4:6:cc-c:cc-d.2");
    for (sql, expected) in [
        ("SELECT message_id || ':' || message_ordinal || ':' || source_version FROM message_history_source WHERE session_id='cc-synthetic' AND harness='claude-code'", "cc-d:5:"),
        ("SELECT rowid || ':' || message_id || ':' || message_ordinal FROM message_history_fts WHERE message_history_fts MATCH 'sapphire' AND session_id='cc-synthetic'", "10:cc-d:5"),
        ("SELECT content FROM message_history_fts WHERE message_history_fts MATCH 'merged' AND session_id='cc-synthetic'", "portable sapphire\nmerged message"),
        ("SELECT fts_rowid || ':' || message_ordinal FROM message_fts_rowid_map WHERE session_id='cc-synthetic'", "10:5"),
        ("SELECT key FROM schema_migrations_meta WHERE key LIKE 'message_index_skip:%'", "message_index_skip:[\"cc-synthetic\",\"cc-d.2\"]"),
        ("SELECT source_start_message_id || ':' || source_end_message_id || ':' || source_compartment_end FROM primer_candidates WHERE session_id='cc-synthetic'", "cc-a:cc-b-result:3"),
        ("SELECT json_extract(source_candidate_provenance,'$[0].session_id') || ':' || json_extract(source_candidate_provenance,'$[0].source_end_message_id') || ':' || json_extract(source_candidate_provenance,'$[1].source_start_message_id') FROM primers", "cc-synthetic:cc-b-result:oc-1"),
        ("SELECT anchor_block_id || ':' || anchor_ordinal FROM notes WHERE session_id='cc-synthetic'", "oc-2#0:3"),
        ("SELECT project_path FROM session_projects WHERE session_id='cc-synthetic' AND harness='claude-code'", "synthetic-project"),
        ("SELECT count(*) || ':' || sum(length(vector)) FROM compartment_chunk_embeddings WHERE session_id='cc-synthetic' AND harness='claude-code'", "2:8"),
        ("SELECT kind FROM compartment_events WHERE compartment_id=1 AND session_id='cc-synthetic' AND harness='claude-code'", "Carried event"),
        ("SELECT content FROM session_facts WHERE session_id='cc-synthetic' AND harness='claude-code'", "Carried fact"),
        ("SELECT source_session_id || ':' || start_ordinal || ':' || end_ordinal FROM memory_fact_blocks WHERE publication_id='publication'", "cc-synthetic:1:3"),
        ("SELECT session_id || ':' || harness || ':' || state FROM memory_stage_attempts WHERE stage_key='stage'", "cc-synthetic:claude-code:published"),
    ] {
        let actual: String = conn.query_row(sql, [], |r| r.get(0)).unwrap();
        assert_eq!(actual, expected, "{sql}");
    }
    for table in [
        "compartments",
        "notes",
        "primer_candidates",
        "message_history_source",
        "message_history_fts",
        "message_fts_rowid_map",
    ] {
        let left: i64 = conn
            .query_row(
                &format!("SELECT count(*) FROM {table} WHERE session_id=?1"),
                [SOURCE],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(left, 0, "{table}");
    }
}

#[test]
fn runner_move_preflights_unmappable_and_colliding_primer_ids() {
    let fixture = Fixture::new();
    fixture.carry_rows();
    let conn = fixture.context();
    conn.execute_batch("UPDATE primer_candidates SET source_compartment_start=NULL, source_compartment_end=NULL,source_start_message_id='absent'").unwrap();
    fixture.refuses_unchanged(&request(FORWARD), "primer_message_unmapped:");
    conn.execute_batch(
        "UPDATE primer_candidates SET source_compartment_start=3, source_compartment_end=5,source_start_message_id='oc-3',source_end_message_id='oc-5';
         INSERT INTO primer_candidates(project_path,session_id,harness,question,normalized_question,source_compartment_start,source_compartment_end,source_start_message_id,source_end_message_id,source_message_time,created_at)
           VALUES ('synthetic-project','oc-synthetic','opencode2','Different question','different question',3,4,'oc-3','oc-4',1,1);",
    ).unwrap();
    fixture.refuses_unchanged(&request(FORWARD), "primer_candidate_collision:");
}

#[test]
fn runner_move_preserves_citations_and_reads_consolidated_evidence() {
    for (role, third, expected) in [
        ("user", false, "first / second"),
        ("tool", true, "first / tool: second"),
    ] {
        let fixture = Fixture::new();
        fixture.carry_rows();
        fixture.colliding_blocks(role, third);
        fixture.context().execute_batch(
            "INSERT INTO memory_observations(content,session_id,source_start_ordinal,source_end_ordinal,created_at)
              VALUES ('cited','oc-synthetic',5,5,1);
             INSERT INTO compartment_chunk_embeddings(compartment_id,session_id,harness,project_path,start_ordinal,end_ordinal,chunk_hash,model_id,dims,vector,created_at)
              VALUES (1,'oc-synthetic','opencode2','synthetic-project',5,5,'citation','another-model',1,zeroblob(4),1);",
        ).unwrap();
        let mut req = request(FORWARD);
        if third {
            req.messages.as_mut().unwrap().push(serde_json::from_value(json!({"source_entry":7,"source_mid":"oc-7","mid":"oc-7","entry":null,"merged_into":5})).unwrap());
        }
        let store = Store::open_for_move(&fixture.path("sessions.db")).unwrap();
        let report = crate::move_in::inspect_runner_list(
            &ContextDb::open_for_move(&fixture.path("context.db")).unwrap(),
            &store,
            &req,
        )
        .unwrap();
        assert!(report.details.is_empty(), "{:?}", report.details);
        let moved = fixture.run(&req).unwrap();
        let absorbed = if third { 2 } else { 1 };
        assert_eq!(moved.consolidated_blocks, absorbed);
        assert_eq!(moved.fallback_ranges, 2 + absorbed);
        assert_eq!(report.consolidated_blocks, moved.consolidated_blocks);
        assert_eq!(report.fallback_ranges, moved.fallback_ranges);
        let conn = fixture.context();
        let ids = rows(
            &conn,
            "SELECT id FROM memory_fact_blocks WHERE start_ordinal=5 ORDER BY id",
            &[],
        );
        assert_eq!(ids, ["Integer(2)"]);
        for fact in 1..=absorbed as i64 + 1 {
            let blocks = crate::summary::two_pass::turn_two::fact_blocks(&conn, fact).unwrap();
            assert_eq!(blocks.len(), 1);
            assert_eq!(blocks[0].0, "cc-synthetic");
            assert_eq!(blocks[0].1.joined_text, expected);
            assert_eq!((blocks[0].1.start_ordinal, blocks[0].1.end_ordinal), (5, 5));
        }
        let observation: i64 = conn.query_row("SELECT source_start_ordinal FROM memory_observations WHERE session_id='cc-synthetic'", [], |row| row.get(0)).unwrap();
        let embedded: i64 = conn.query_row("SELECT start_ordinal FROM compartment_chunk_embeddings WHERE chunk_hash='citation'", [], |row| row.get(0)).unwrap();
        assert_eq!((observation, embedded), (5, 5));
    }
}

#[test]
fn runner_move_fallback_uses_the_previous_entry_or_the_first_entry() {
    let fixture = Fixture::new();
    fixture.context().execute_batch("INSERT INTO memory_observations(content,session_id,source_start_ordinal,source_end_ordinal,created_at)
      VALUES ('before first','oc-synthetic',1,1,1),('between','oc-synthetic',5,5,1)").unwrap();
    let mut req = request(FORWARD);
    let messages = req.messages.as_mut().unwrap();
    messages[0].entry = None;
    messages[5].merged_into = None;
    for row in &mut messages[1..] {
        row.entry = row.entry.map(|entry| entry - 1);
    }
    req.newest.ordinal -= 1;
    let moved = fixture.run(&req).unwrap();
    assert_eq!(moved.fallback_ranges, 2);
    let conn = fixture.context();
    let positions = rows(&conn, "SELECT source_start_ordinal,source_end_ordinal FROM memory_observations WHERE session_id='cc-synthetic' ORDER BY id", &[]);
    assert_eq!(
        positions,
        ["Integer(1)|Integer(1)", "Integer(4)|Integer(4)"]
    );
}

#[test]
fn runner_move_carries_pending_rescore_global_provenance_and_classification_position() {
    let fixture = Fixture::new();
    fixture.context().execute_batch(
        "INSERT INTO rescore_snapshots(id,scope,scope_key,project_path,target_sessions,items,cutoff,rubric_version,model_profile,seed_policy,cost_estimate,created_at)
           VALUES ('snap','session','oc-synthetic','p','[]','[]',1,1,'profile','policy','estimate',1);
         INSERT INTO rescore_jobs(id,snapshot_id,originating_harness,project_path,model_profile,cutoff,rubric_version,heartbeat_at,state,created_at,updated_at)
           VALUES ('job','snap','opencode2','p','profile',1,1,1,'paused',1,1);
         INSERT INTO rescore_items(id,job_id,target_session_id,compartment_id,source_identity,state)
           VALUES ('pending','job','oc-synthetic',1,'src','pending'),('completed','job','oc-synthetic',2,'src','completed');
         INSERT INTO memory_classification_items(project_path,memory_id,saved_revision,source_session_id,tool_call_part_id,save_ordinal)
           VALUES ('p',88,1,'oc-synthetic','old-part',4);
         INSERT INTO memories(level,owner_id,category,origin_category,content,normalized_hash,source_session_id,first_seen_at,created_at,updated_at,last_seen_at,metadata_json)
           VALUES ('global','self','swe:project-rules','PROJECT_RULES','Synthetic','hash','oc-synthetic',1,1,1,1,
             '{\"source_candidate_provenance\":[{\"session_id\":\"oc-synthetic\",\"source_compartment_start\":5,\"source_compartment_end\":5,\"source_start_message_id\":\"oc-5\",\"source_end_message_id\":\"oc-5\"}]}');"
    ).unwrap();
    fixture.run(&request(FORWARD)).unwrap();
    let conn = fixture.context();
    for (sql, expected) in [
        ("SELECT target_session_id FROM rescore_items WHERE id='pending'", "cc-synthetic"),
        ("SELECT target_session_id FROM rescore_items WHERE id='completed'", "oc-synthetic"),
        ("SELECT source_session_id||':'||save_ordinal FROM memory_classification_items", "cc-synthetic:5"),
        ("SELECT json_extract(json_extract(metadata_json,'$.source_candidate_provenance'),'$[0].session_id')||':'||json_extract(json_extract(metadata_json,'$.source_candidate_provenance'),'$[0].source_start_message_id') FROM memories", "cc-synthetic:cc-d"),
    ] {
        let got: String = conn.query_row(sql, [], |row| row.get(0)).unwrap();
        assert_eq!(got, expected, "{sql}");
    }
}

#[test]
fn runner_move_rehearsal_counts_independent_obstacles_before_any_write() {
    let fixture = Fixture::new();
    fixture.record_cut(2);
    fixture.carry_rows();
    let conn = fixture.context();
    conn.execute_batch(
        "UPDATE compartments SET start_message=5,end_message=5,start_message_id='oc-5',end_message_id='oc-5' WHERE sequence=2;
         UPDATE primer_candidates SET source_compartment_start=3, source_compartment_end=5,source_start_message_id='oc-3',source_end_message_id='oc-5';
         INSERT INTO primer_candidates(project_path,session_id,harness,question,normalized_question,source_compartment_start,source_compartment_end,source_start_message_id,source_end_message_id,source_message_time,created_at)
           VALUES ('synthetic-project','oc-synthetic','opencode2','Another question','another question',3,4,'oc-3','oc-4',1,1),
                  ('synthetic-project','oc-synthetic','opencode2','Unknown origin','unknown origin',NULL,NULL,'lost','',1,1);",
    ).unwrap();
    fixture.stretch(1, 1, 1, 80, true);
    let before = fixture.bytes();
    let db = ContextDb::open_for_move(&fixture.path("context.db")).unwrap();
    let store = Store::open_for_move(&fixture.path("sessions.db")).unwrap();
    let report = crate::move_in::inspect_runner_list(&db, &store, &request(FORWARD)).unwrap();
    assert_eq!(
        report.counts,
        [
            ("history_stretch_unmapped".to_owned(), 1),
            ("primer_candidate_collision".to_owned(), 1),
            ("primer_message_unmapped".to_owned(), 1),
            ("summaries_do_not_reach_newest".to_owned(), 2),
            // Summary 2 shares the entry of the message its own was joined to.
            ("summary_covers_no_runner_entry".to_owned(), 0),
        ]
        .into()
    );
    assert_eq!(report.details.len(), 4);
    assert!(report
        .details
        .iter()
        .any(|text| text.contains("candidate 1")
            && text.contains("candidate 2")
            && text.contains("cc-c..cc-d")));
    assert!(fixture.bytes() == before);
}

#[test]
fn runner_same_id_move_preserves_append_only_score_selections() {
    let fixture = Fixture::new();
    fixture.score();
    fixture.run(&same_id()).unwrap();
    let conn = fixture.context();
    let actual: String = conn.query_row(
        "SELECT group_concat(sequence || ':' || origin || ':' || revision_id, '|') FROM
           (SELECT * FROM compartment_score_selections WHERE session_id='cc-synthetic' ORDER BY sequence)", [], |r| r.get(0),
    ).unwrap();
    assert_eq!(actual, "1:publication:1|2:undo:1");
    let owners: String = conn
        .query_row(
            "SELECT session_id FROM compartment_score_revisions WHERE id=1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(owners, "cc-synthetic");
    assert!(!conn
        .prepare("PRAGMA foreign_key_check")
        .unwrap()
        .exists([])
        .unwrap());
    let error = conn
        .execute(
            "UPDATE compartment_score_selections SET sequence=3 WHERE sequence=1",
            [],
        )
        .unwrap_err();
    assert!(error.to_string().contains("append-only"), "{error}");
}

#[test]
fn runner_same_id_move_renumbers_stretches_when_positions_change() {
    let fixture = Fixture::new();
    fixture.stretch(1, 1, 1, 2, true);
    let mut list: Value = serde_json::from_str(FORWARD).unwrap();
    for row in list["messages"].as_array_mut().unwrap() {
        if let Some(mid) = row.as_object_mut().unwrap().remove("source_mid") {
            row["mid"] = mid;
        }
    }
    list["newest"]["mid"] = "oc-6".into();
    let req = serde_json::from_value(list).unwrap();
    fixture.run(&req).unwrap();
    assert_paid_stretch(&fixture);
}

#[test]
fn runner_move_keeps_a_paid_stretch_with_a_missing_interior_ordinal() {
    let fixture = Fixture::new();
    fixture.stretch(1, 2, 3, 6, true);
    let mut request = request(FORWARD);
    request
        .messages
        .as_mut()
        .unwrap()
        .retain(|row| row.source_entry != Some(Some(5)));

    let report = fixture.inspect(&request);
    assert!(report.details.is_empty(), "{:?}", report.details);
    fixture.run(&request).unwrap();

    let db = ContextDb::open(&fixture.path("context.db")).unwrap();
    let summaries = db.compartments("claude-code", "cc-synthetic").unwrap();
    let stretches =
        crate::summary::stretch::history_stretches(&db, "claude-code", "cc-synthetic").unwrap();
    let [stretch] = stretches.as_slice() else {
        panic!("expected one moved stretch");
    };
    assert_eq!((stretch.first_message, stretch.last_message), (4, 6));
    assert!(stretch.matches_input(&summaries));
    assert_eq!(stretch.forms[0].as_deref(), Some("Paid full stretch"));
    assert_eq!(stretch.written_at, Some(1));
}

#[test]
fn runner_move_keeps_valid_paid_stretches_and_discards_the_stale_suffix() {
    let fixture = Fixture::new();
    fixture.stretch(1, 1, 1, 2, true);
    // The stale stretch is also unmappable. It and everything after it
    // would be removed by the writer regardless of the move.
    fixture.stretch(2, 2, 3, 80, false);
    fixture.stretch(3, 2, 3, 6, true);
    fixture.run(&request(FORWARD)).unwrap();
    assert_paid_stretch(&fixture);
    let db = ContextDb::open(&fixture.path("context.db")).unwrap();
    assert_eq!(
        crate::summary::stretch::history_stretches(&db, "claude-code", "cc-synthetic")
            .unwrap()
            .len(),
        1
    );
    assert!(
        !crate::summary::stretch::guard_history_stretch_fingerprints(
            &db,
            "claude-code",
            "cc-synthetic"
        )
        .unwrap()
    );
    db.with_connection(|conn| {
        // A later summary closes a new stretch. The writer should start at
        // the surviving anchor, not reuse the discarded text.
        let target = crate::memory_profile::history_settings().target_tokens as usize;
        conn.execute("UPDATE compartments SET p2=?1 WHERE session_id='cc-synthetic' AND sequence=2", ["more transcript history ".repeat(target)])?;
        conn.execute_batch("INSERT INTO compartments(session_id,harness,sequence,start_message,end_message,start_message_id,end_message_id,title,content,p1,created_at)
            VALUES ('cc-synthetic','claude-code',3,7,7,'next','next','New summary','New work','New work',10);")
    }).unwrap();
    crate::summary::stretch::cut_history_stretches(&db, "claude-code", "cc-synthetic", 11).unwrap();
    let stretches =
        crate::summary::stretch::history_stretches(&db, "claude-code", "cc-synthetic").unwrap();
    assert_eq!(stretches.len(), 2);
    assert_eq!(
        (stretches[1].first_message, stretches[1].last_message),
        (4, 6)
    );
    assert!(!stretches[1].has_text());
}

fn assert_paid_stretch(fixture: &Fixture) {
    use crate::summary::render::HistoryCounts;
    use crate::summary::stretch::print::{render_fold, Run};
    let db = ContextDb::open(&fixture.path("context.db")).unwrap();
    let summaries = db.compartments("claude-code", "cc-synthetic").unwrap();
    let stretches =
        crate::summary::stretch::history_stretches(&db, "claude-code", "cc-synthetic").unwrap();
    let stretch = &stretches[0];
    assert_eq!((stretch.first_message, stretch.last_message), (1, 3));
    assert!(
        stretch.matches_input(&summaries),
        "the renderer's guard must accept the moved stretch"
    );
    assert_eq!(stretch.forms[0].as_deref(), Some("Paid full stretch"));
    assert_eq!(stretch.written_at, Some(1));
    let counter = crate::count::Counter::for_model(None);
    let run = Run::with_due_stretches_for_test(&stretches, 400.0).checked(&summaries);
    let rendered = render_fold(&summaries, counter, &HistoryCounts::default(), run);
    assert!(rendered.block.contains("Paid "), "{}", rendered.block);
    assert_eq!(rendered.printed_stretches.len(), 1);
}

#[test]
fn runner_move_refuses_an_unmappable_valid_stretch_without_writing() {
    let fixture = Fixture::new();
    fixture.stretch(1, 1, 1, 80, true);
    fixture.refuses_unchanged(&request(FORWARD), "ordinal_unmapped: history stretch 1");
}

#[test]
fn runner_move_does_not_rekey_a_deleted_stretch_rowid_reused_by_another_chat() {
    let fixture = Fixture::new();
    fixture.stretch(1, 1, 1, 2, true);
    fixture.stretch(2, 2, 3, 80, false);
    CRASH_PHASE.with_borrow_mut(|phase| *phase = Some("renumber/history_stretches/discard"));
    assert!(fixture
        .run(&request(FORWARD))
        .unwrap_err()
        .starts_with(MOVE_INCOMPLETE));
    let conn = fixture.context();
    conn.execute_batch(
        "INSERT INTO history_stretches(rowid,session_id,harness,stretch_index,first_sequence,last_sequence,first_message,last_message,members,input_tokens,input_fingerprint,created_at)
           VALUES (2,'another-chat','opencode2',1,1,1,1,2,1,10,'other',1);"
    ).unwrap();
    fixture.run(&request(FORWARD)).unwrap();
    let unchanged: String = conn.query_row("SELECT session_id || ':' || harness || ':' || input_fingerprint FROM history_stretches WHERE rowid=2", [], |r| r.get(0)).unwrap();
    assert_eq!(unchanged, "another-chat:opencode2:other");
}

#[test]
fn runner_move_binds_resumption_to_the_source_ids() {
    let fixture = Fixture::new();
    CRASH_PHASE.with_borrow_mut(|phase| *phase = Some("stage/ready"));
    assert!(fixture
        .run(&request(FORWARD))
        .unwrap_err()
        .starts_with(MOVE_INCOMPLETE));
    fixture.refuses_unchanged(&request(REFUSE), "renumber_conflict:");
    fixture.run(&request(FORWARD)).unwrap();
}

#[test]
fn runner_move_allows_a_corrected_list_when_only_staging_was_interrupted() {
    let fixture = Fixture::new();
    CRASH_PHASE.with_borrow_mut(|phase| *phase = Some("stage/batch"));
    let req = request(FORWARD);
    assert_eq!(
        fixture.run(&req).unwrap_err(),
        "simulated process exit after commit"
    );
    let mut corrected = request(FORWARD);
    corrected.messages.as_mut().unwrap()[3].mid = "cc-c-corrected".into();
    fixture.run(&corrected).unwrap();
    let start: String = fixture
        .context()
        .query_row(
            "SELECT start_message_id FROM compartments WHERE sequence=2",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(start, "cc-c-corrected");
}

#[test]
fn runner_move_rehearsal_checks_restart_records_and_other_coordinate_tables() {
    let fixture = Fixture::new();
    let mut invalid = request(FORWARD);
    invalid.preset = "unknown".into();
    fixture.refuses_unchanged(&invalid, "unknown preset");
    invalid.preset = "head".into();
    invalid.messages = None;
    fixture.refuses_unchanged(&invalid, "invalid_messages:");

    let req = request(FORWARD);
    let conn = fixture.context();
    conn.execute_batch("INSERT INTO compression_depth(session_id,harness,message_ordinal,depth) VALUES ('oc-synthetic','opencode2',100,1);").unwrap();
    fixture.refuses_unchanged(&req, "ordinal_unmapped: a compression depth");
    conn.execute_batch("DELETE FROM compression_depth; INSERT INTO notes(session_id,harness,content,anchor_ordinal,created_at,updated_at) VALUES ('oc-synthetic','opencode2','note',100,1,1);").unwrap();
    fixture.refuses_unchanged(&req, "ordinal_unmapped: note anchor");
    conn.execute_batch("DELETE FROM notes").unwrap();

    CRASH_PHASE.with_borrow_mut(|phase| *phase = Some("stage/ready"));
    assert!(fixture.run(&req).unwrap_err().starts_with(MOVE_INCOMPLETE));
    conn.execute(
        "UPDATE schema_migrations_meta SET value=json_set(value,'$.next',10000) WHERE key=?1",
        [runner::progress_key("opencode2", SOURCE)],
    )
    .unwrap();
    let before = fixture.bytes();
    let db = ContextDb::open_for_move(&fixture.path("context.db")).unwrap();
    let store = Store::open_for_move(&fixture.path("sessions.db")).unwrap();
    let report = crate::move_in::inspect_runner_list(&db, &store, &req).unwrap();
    assert!(report.details[0].starts_with("move_progress_invalid: cursor is past its batches"));
    assert!(fixture
        .run(&req)
        .unwrap_err()
        .contains("move_progress_invalid: cursor is past its batches"));
    assert!(fixture.bytes() == before);
}

#[test]
fn runner_move_discards_another_sources_abandoned_stage_for_the_destination() {
    let fixture = Fixture::new();
    fixture.context().execute_batch("INSERT INTO compartments(session_id,harness,sequence,start_message,end_message,start_message_id,end_message_id,title,content,p1,created_at)
      SELECT 'other-source',harness,sequence,start_message,end_message,start_message_id,end_message_id,title,content,p1,created_at FROM compartments WHERE session_id='oc-synthetic'").unwrap();
    CRASH_PHASE.with_borrow_mut(|phase| *phase = Some("stage/start"));
    assert_eq!(
        fixture.run(&request(FORWARD)).unwrap_err(),
        "simulated process exit after commit"
    );
    let mut req = request(FORWARD);
    req.source_session = Some("other-source".into());
    fixture.run(&req).unwrap();
    assert!(crate::move_batches::record(
        &fixture.context(),
        &runner::progress_key("opencode2", SOURCE)
    )
    .unwrap()
    .is_none());
    let source_count: i64 = fixture
        .context()
        .query_row(
            "SELECT count(*) FROM compartments WHERE session_id='oc-synthetic'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(source_count, 2);
}

#[test]
fn runner_move_refuses_an_incoming_fence_for_another_runner() {
    let fixture = Fixture::new();
    let incoming = json!({"state":"moved","source_runner_entries":true,"runner":"other-runner","harness":"opencode2","session":SOURCE});
    fixture
        .context()
        .execute(
            "INSERT INTO schema_migrations_meta(key,value) VALUES (?1,?2)",
            params![fence_key("opencode2", SOURCE), incoming.to_string()],
        )
        .unwrap();
    fixture.refuses_unchanged(&request(FORWARD), "session_already_moved:");
}

#[test]
fn first_runner_move_does_not_nest_the_legacy_plugin_fence() {
    let fixture = Fixture::new();
    let incoming = json!({"state":"moved","harness":"opencode2","session":SOURCE});
    fixture
        .context()
        .execute(
            "INSERT INTO schema_migrations_meta(key,value) VALUES (?1,?2)",
            params![fence_key("opencode2", SOURCE), incoming.to_string()],
        )
        .unwrap();
    fixture.run(&request(FORWARD)).unwrap();
    assert!(fixture
        .fence("claude-code", "cc-synthetic")
        .get("previous_move")
        .is_none());
}

#[test]
fn runner_move_changes_a_skip_key_even_without_an_ordinal() {
    let fixture = Fixture::new();
    fixture.carry_rows();
    let conn = fixture.context();
    let value = r#"{"reason":"too large"}"#;
    conn.execute(
        "UPDATE schema_migrations_meta SET value=?1 WHERE key LIKE 'message_index_skip:%'",
        [value],
    )
    .unwrap();
    fixture.run(&request(FORWARD)).unwrap();
    let found: (String, String) = conn
        .query_row(
            "SELECT key,value FROM schema_migrations_meta WHERE key LIKE 'message_index_skip:%'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(
        found,
        (
            "message_index_skip:[\"cc-synthetic\",\"cc-d.2\"]".into(),
            value.into()
        )
    );
}

#[test]
fn runner_move_finished_retry_returns_the_saved_reply_without_writes() {
    let fixture = Fixture::new();
    let req = request(FORWARD);
    let first = serde_json::to_string(&fixture.run(&req).unwrap()).unwrap();
    let saved = fixture.bytes();
    let mut later = request(FORWARD);
    // The request may be resent a day later without rendering the head again.
    later.now += 86_400_000;
    let second = serde_json::to_string(&fixture.run(&later).unwrap()).unwrap();
    assert_eq!(first, second);
    assert!(fixture.bytes() == saved);
    let mut changed = request(FORWARD);
    changed.messages.as_mut().unwrap()[5].merged_into = Some(4);
    fixture.refuses_unchanged(&changed, "session_already_moved:");
    changed = request(FORWARD);
    changed.session.runner = "wrong-runner".into();
    fixture.refuses_unchanged(&changed, "session_already_moved:");

    let stdout = format!("{second}\n");
    if let Some(path) = std::env::var_os("MC_CAPTURE_MOVE_RETRY_REPLY") {
        std::fs::write(path, &stdout).unwrap();
    } else {
        assert_eq!(
            stdout,
            include_str!("../../testdata/harness-change-move-samples-v1/retry-reply.json")
        );
    }
}

#[test]
fn move_receipt_is_not_part_of_the_serving_state_or_retained_after_clear() {
    #[derive(serde::Deserialize)]
    struct OldState {
        version: u64,
        cut: Option<u64>,
    }
    let fixture = Fixture::new();
    let req = request(FORWARD);
    fixture.run(&req).unwrap();
    let store = Store::open_for_move(&fixture.path("sessions.db")).unwrap();
    let moved_state = store.load(&req.session).unwrap();
    assert!(moved_state.move_reply.is_some());
    // The older state reader uses Serde's permissive struct decoding.
    let old: OldState =
        serde_json::from_value(serde_json::to_value(&moved_state).unwrap()).unwrap();
    assert_eq!((old.version, old.cut), (1, Some(5)));
    let route = Route {
        session: req.session.clone(),
        project: None,
        workdir: None,
        paying_agent: None,
        chat_scope: None,
        agent_id: None,
    };
    let setup = SetupRequest::new(
        req.preset.clone(),
        req.model.clone(),
        req.context_window,
        req.output_reserve,
        req.rules.clone(),
        Vec::new(),
        req.now,
    )
    .with_newest(req.newest.clone());
    let mut session = Session::new(&route, &setup, preset::features(&req.preset).unwrap(), None);
    session.restore(moved_state.clone());
    store.save(&req.session, &session.durable()).unwrap();
    assert!(store.load(&req.session).unwrap().move_reply.is_none());
    fixture.refuses_unchanged(&req, "session_already_moved:");
    store.save(&req.session, &moved_state).unwrap();
    store.clear_session(&req.session).unwrap();
    assert!(store.load(&req.session).is_none());
}

fn rows(conn: &Connection, sql: &str, args: &[&dyn rusqlite::ToSql]) -> Vec<String> {
    let mut stmt = conn.prepare(sql).unwrap();
    let len = stmt.column_count();
    let mut rows = stmt
        .query_map(args, |r| {
            Ok((0..len)
                .map(|i| format!("{:?}", r.get_ref(i).unwrap()))
                .collect::<Vec<_>>()
                .join("|"))
        })
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    rows.sort_unstable();
    rows
}

fn images(fixture: &Fixture) -> Vec<Vec<(String, Vec<String>)>> {
    ["context.db", "sessions.db"]
        .iter()
        .map(|name| {
            let conn = Connection::open(fixture.path(name)).unwrap();
            let tables = conn
                .prepare("SELECT name, wr FROM pragma_table_list WHERE schema='main' ORDER BY name")
                .unwrap()
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, bool>(1)?)))
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap();
            tables
                .into_iter()
                .map(|(table, without_rowid)| {
                    // This metadata is keyed by its text key, not SQLite's
                    // internal rowid. Restaging can reuse those rowids differently.
                    let id = if without_rowid || table == "schema_migrations_meta" {
                        ""
                    } else {
                        "rowid,"
                    };
                    let quoted = crate::move_batches::quoted(&table);
                    (
                        table,
                        rows(&conn, &format!("SELECT {id}* FROM {quoted}"), &[]),
                    )
                })
                .collect()
        })
        .collect()
}

fn chat_rows(fixture: &Fixture, session: &str) -> Vec<(String, Vec<String>)> {
    let conn = fixture.context();
    let mut statement = conn.prepare(
        "SELECT m.name, p.name, l.wr FROM sqlite_master m JOIN pragma_table_info(m.name) p
         JOIN pragma_table_list l ON l.name=m.name AND l.schema='main'
         WHERE m.type='table' AND p.name IN ('session_id','source_session_id') ORDER BY m.name,p.name",
    ).unwrap();
    let records = statement
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, bool>(2)?,
            ))
        })
        .unwrap();
    records
        .map(|record| {
            let (table, owner, without_rowid) = record.unwrap();
            let quoted = crate::move_batches::quoted(&table);
            let id = if without_rowid { "" } else { "rowid," };
            (
                table,
                rows(
                    &conn,
                    &format!("SELECT {id}* FROM {quoted} WHERE {owner}=?1"),
                    &[&session],
                ),
            )
        })
        .collect()
}

#[test]
fn runner_move_does_not_change_any_row_of_other_or_similarly_named_chats() {
    let fixture = Fixture::new();
    fixture.carry_rows();
    let conn = fixture.context();
    let store = Store::open_for_move(&fixture.path("sessions.db")).unwrap();
    let names = ["other-chat", "oc-synthetic-next", "prefix-oc-synthetic"];
    let mut snapshots = Vec::new();
    for session in names {
        conn.execute("INSERT INTO compartments(session_id,harness,sequence,start_message,end_message,start_message_id,end_message_id,title,content,p1,created_at)
                      VALUES (?1,'opencode2',1,1,1,'oc-2','oc-2','Unrelated','Own content','Own content',1)", [session]).unwrap();
        conn.execute("INSERT INTO session_projects(session_id,harness,project_path,updated_at) VALUES (?1,'opencode2','synthetic-project',1)", [session]).unwrap();
        conn.execute("INSERT INTO notes(session_id,harness,type,content,anchor_ordinal,created_at,updated_at) VALUES (?1,'opencode2','session','Unrelated note',1,1,1)", [session]).unwrap();
        conn.execute("INSERT INTO message_history_fts(session_id,message_id,message_ordinal,role,content) VALUES (?1,'oc-2',1,'user','Unrelated message')", [session]).unwrap();
        let key = SessionRef::new(RUNNER, "opencode2", session);
        store
            .save(
                &key,
                &crate::store::Durable {
                    version: 74,
                    ..Default::default()
                },
            )
            .unwrap();
        let state_rows = rows(
            &Connection::open(fixture.path("sessions.db")).unwrap(),
            "SELECT rowid,* FROM sessions WHERE session=?1",
            &[&session],
        );
        snapshots.push((session, chat_rows(&fixture, session), state_rows));
    }
    drop(conn);
    fixture.run(&request(FORWARD)).unwrap();
    for (session, context, state) in snapshots {
        assert_eq!(chat_rows(&fixture, session), context, "{session}");
        assert_eq!(
            rows(
                &Connection::open(fixture.path("sessions.db")).unwrap(),
                "SELECT rowid,* FROM sessions WHERE session=?1",
                &[&session]
            ),
            state,
            "{session}"
        );
    }
}

fn assert_runner_move_resumes_write_boundaries(reverse: bool, shard: usize) {
    const SHARDS: usize = 2;
    let _clock = writer::fixed_clock(writer::Clock::Stop, 1);
    let seed = Fixture::new();
    seed.carry_rows();
    seed.colliding_blocks("tool", false);
    seed.score();
    seed.stretch(1, 1, 1, 2, true);
    seed.stretch(2, 2, 3, 6, false);
    many_notes(&seed.context(), 68);
    if reverse {
        seed.run(&request(FORWARD)).unwrap();
    }
    let req = request(if reverse { REVERSE } else { FORWARD });
    // Checkpoint the seed once. Every independent run starts from the same
    // two database files, with no sidecars or connections shared across runs.
    let bytes = seed.bytes();
    let uncut = Fixture::from_bytes(&bytes);

    samples();
    let reply = serde_json::to_value(uncut.run(&req).unwrap()).unwrap();
    let commits = samples();
    let total = commits.len();
    assert_eq!(
        commits
            .iter()
            .filter(|(phase, _)| phase == "rekey/notes")
            .count(),
        2
    );
    let boundaries = (total * shard / SHARDS)..(total * (shard + 1) / SHARDS);
    super::summary_word_integrity(&uncut.context());
    let expected_images = images(&uncut);

    for boundary in boundaries.clone() {
        let fixture = Fixture::from_bytes(&bytes);
        CRASH_AFTER.with_borrow_mut(|crash| *crash = Some(boundary));
        let result = fixture.run(&req);
        CRASH_AFTER.with_borrow_mut(|crash| *crash = None);
        let error = result.unwrap_err();
        assert!(
            error.ends_with("simulated process exit after commit"),
            "boundary {boundary}: {error}"
        );
        let (harness, source) = (
            req.source_harness.as_deref().unwrap(),
            req.source_session.as_deref().unwrap(),
        );
        let old_key = fence_key(harness, source);
        let target_key = fence_key(&req.session.harness, &req.session.session);
        let conn = fixture.context();
        let old = crate::move_batches::record(&conn, &old_key).unwrap();
        let target = crate::move_batches::record(&conn, &target_key).unwrap();
        if error.starts_with(MOVE_INCOMPLETE) {
            let old = old.unwrap();
            assert_eq!(old["state"], "moving");
            assert_eq!(old["prepared"]["reply"], reply);
            assert_eq!(target.unwrap()["state"], "moving");
        } else if let Some(target) = target {
            assert_eq!(target["state"], "moved");
            assert!(old.unwrap().get("prepared").is_none());
        } else if let Some(old) = old {
            assert_ne!(old["state"], "moving");
            assert!(old.get("prepared").is_none());
        }
        drop(conn);
        let resumed = fixture.run(&req);
        let key = fence_key(&req.session.harness, &req.session.session);
        let fenced = crate::move_batches::record(&fixture.context(), &key).unwrap();
        assert!(fenced.is_some(), "boundary {boundary}, retry: {resumed:?}");
        let moved = resumed.unwrap_or_else(|error| panic!("boundary {boundary}: {error}"));
        assert_eq!(serde_json::to_value(moved).unwrap(), reply);
        assert!(fixture.fence(harness, source).get("prepared").is_none());
        super::summary_word_integrity(&fixture.context());
        for (db, rows) in images(&fixture).iter().enumerate() {
            for ((table, actual), (expected_table, expected)) in
                rows.iter().zip(&expected_images[db])
            {
                assert_eq!(table, expected_table);
                assert_eq!(
                    actual.len(),
                    expected.len(),
                    "{table}: reverse={reverse} boundary={boundary}"
                );
                for (actual, expected) in actual.iter().zip(expected) {
                    assert_eq!(
                        actual, expected,
                        "{table}: reverse={reverse} boundary={boundary}"
                    );
                }
            }
            assert_eq!(rows.len(), expected_images[db].len());
        }
    }
    eprintln!("reverse={reverse}: resumed at write boundaries {boundaries:?} of {total}");
}

#[test]
fn runner_move_resumes_forward_write_boundaries_1() {
    assert_runner_move_resumes_write_boundaries(false, 0);
}

#[test]
fn runner_move_resumes_forward_write_boundaries_2() {
    assert_runner_move_resumes_write_boundaries(false, 1);
}

#[test]
fn runner_move_resumes_reverse_write_boundaries_1() {
    assert_runner_move_resumes_write_boundaries(true, 0);
}

#[test]
fn runner_move_resumes_reverse_write_boundaries_2() {
    assert_runner_move_resumes_write_boundaries(true, 1);
}

#[test]
fn runner_move_records_the_chain_in_the_final_fence() {
    let fixture = Fixture::new();
    fixture.run(&request(FORWARD)).unwrap();
    let a = fixture.fence("opencode2", SOURCE);
    assert!(a.get("previous_move").is_none());
    let mut bad = request(REVERSE);
    bad.session.session = SOURCE.into();
    fixture.refuses_unchanged(&bad, "session_already_moved:");
    fixture.run(&request(REVERSE)).unwrap();
    assert_eq!(fixture.fence("opencode2", SOURCE), a);
    let b = fixture.fence("claude-code", "cc-synthetic");
    assert_eq!(b["previous_move"], a);
    let mut continued: Value = serde_json::from_str(REVERSE).unwrap();
    continued["source_harness"] = "opencode2".into();
    continued["source_session"] = "oc-return-synthetic".into();
    continued["session"]["session"] = "cc-final".into();
    continued["session"]["harness"] = "claude-code".into();
    continued["messages"] = json!((1..=5).map(|i| json!({"entry":i,"source_entry":i,"mid":format!("final-{i}"),"source_mid":format!("return-{i}")})).collect::<Vec<_>>());
    continued["newest"]["mid"] = "final-5".into();
    let continued = serde_json::from_value(continued).unwrap();
    fixture.run(&continued).unwrap();
    let d = fixture.fence("claude-code", "cc-final");
    assert_eq!(d["previous_move"], b);
    assert_eq!(d["previous_move"]["previous_move"], a);
    assert_eq!(
        frozen_setup_fence_reader(&d, RUNNER, "claude-code", "cc-final"),
        Some("final-4")
    );
    assert_eq!(
        frozen_setup_fence_reader(&d, RUNNER, "opencode2", "oc-return-synthetic"),
        None
    );
    let mut without_chain = d.clone();
    without_chain
        .as_object_mut()
        .unwrap()
        .remove("previous_move");
    for (runner, harness, session) in [
        (RUNNER, "claude-code", "cc-final"),
        (RUNNER, "opencode2", "oc-return-synthetic"),
        ("other-runner", "claude-code", "cc-final"),
    ] {
        assert_eq!(
            frozen_setup_fence_reader(&d, runner, harness, session),
            frozen_setup_fence_reader(&without_chain, runner, harness, session)
        );
    }
}

// The fence decision from Session::load_move_floor at 9afe8e4bb3.
// Keep it independent of the current mover's decoding.
fn frozen_setup_fence_reader<'a>(
    record: &'a Value,
    runner: &str,
    harness: &str,
    session: &str,
) -> Option<&'a str> {
    let names_this_session = record["state"] == "moved"
        && record["session"] == session
        && record["harness"] == harness
        && record["runner"]
            .as_str()
            .is_none_or(|owner| owner == runner);
    if !names_this_session {
        return None;
    }
    record["cut"].as_str()
}
