use super::*;
use serde_json::{json, Value};

const FORWARD: &str = include_str!("../../testdata/harness-change-move/forward.json");
const REVERSE: &str = include_str!("../../testdata/harness-change-move/reverse.json");
const REFUSE: &str = include_str!("../../testdata/harness-change-move/refuse.json");
const SOURCE: &str = "oc-synthetic";
const RUNNER: &str = "thalamus-harness";

fn request(text: &str) -> MoveRequest {
    serde_json::from_str(text).unwrap()
}

struct Fixture(tempfile::TempDir);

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
                &crate::store::Durable {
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
        Connection::open(self.path("context.db")).unwrap()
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

    fn copy(&self) -> Self {
        let copied = Self(tempfile::tempdir().unwrap());
        for (file, bytes) in ["context.db", "sessions.db"].into_iter().zip(self.bytes()) {
            std::fs::write(copied.path(file), bytes).unwrap();
        }
        copied
    }

    fn refuses_unchanged(&self, request: &MoveRequest, message: &str) {
        let before = self.bytes();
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
fn runner_move_translated_requires_a_new_session_id() {
    let fixture = Fixture::new();
    let mut req = request(FORWARD);
    req.session.session = SOURCE.into();
    fixture.refuses_unchanged(&req, "translated_move_requires_new_session:");
}

#[test]
fn runner_move_requires_coverage_of_every_hidden_destination_entry() {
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
    let moved = fixture.run(&same_id()).unwrap();
    assert_eq!(through(&moved), Some("oc-3"));

    let fixture = Fixture::new();
    fixture
        .context()
        .execute_batch(
            "UPDATE compartments SET start_message=4,start_message_id='oc-4' WHERE sequence=2",
        )
        .unwrap();
    fixture.refuses_unchanged(
        &request(FORWARD),
        "summaries_do_not_reach_newest: destination entry 4",
    );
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
        ("SELECT message_id || ':' || message_ordinal || ':' || source_version FROM message_history_source WHERE session_id='cc-synthetic' AND harness='claude-code'", "cc-d:5:old-content-digest"),
        ("SELECT rowid || ':' || message_id || ':' || message_ordinal FROM message_history_fts WHERE message_history_fts MATCH 'sapphire' AND session_id='cc-synthetic'", "10:cc-d:5"),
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
fn runner_move_rehearsal_counts_independent_obstacles_before_any_write() {
    let fixture = Fixture::new();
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
    let report = crate::move_in::inspect_runner_list(&db, &request(FORWARD)).unwrap();
    assert_eq!(
        report.counts,
        [
            ("history_stretch_unmapped".to_owned(), 1),
            ("primer_candidate_collision".to_owned(), 1),
            ("primer_message_unmapped".to_owned(), 1),
            ("summaries_do_not_reach_newest".to_owned(), 2),
            ("summary_covers_no_runner_entry".to_owned(), 1),
        ]
        .into()
    );
    assert_eq!(report.details.len(), 5);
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
        db.history_stretches("claude-code", "cc-synthetic")
            .unwrap()
            .len(),
        1
    );
    assert!(!db
        .guard_history_stretch_fingerprints("claude-code", "cc-synthetic")
        .unwrap());
    db.with_connection(|conn| {
        // A later summary closes a new stretch. The writer should start at
        // the surviving anchor, not reuse the discarded text.
        let target = crate::memory_profile::history_settings().target_tokens as usize;
        conn.execute("UPDATE compartments SET p2=?1 WHERE session_id='cc-synthetic' AND sequence=2", ["more transcript history ".repeat(target)])?;
        conn.execute_batch("INSERT INTO compartments(session_id,harness,sequence,start_message,end_message,start_message_id,end_message_id,title,content,p1,created_at)
            VALUES ('cc-synthetic','claude-code',3,7,7,'next','next','New summary','New work','New work',10);")
    }).unwrap();
    crate::summary::stretch::cut_history_stretches(&db, "claude-code", "cc-synthetic", 11).unwrap();
    let stretches = db.history_stretches("claude-code", "cc-synthetic").unwrap();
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
    let stretches = db.history_stretches("claude-code", "cc-synthetic").unwrap();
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
    assert_eq!(
        fixture.run(&request(FORWARD)).unwrap_err(),
        "simulated process exit after commit"
    );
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
    assert_eq!(
        fixture.run(&request(FORWARD)).unwrap_err(),
        "simulated process exit after commit"
    );
    fixture.refuses_unchanged(&request(REFUSE), "renumber_conflict:");
    fixture.run(&request(FORWARD)).unwrap();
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

#[test]
fn runner_move_resumes_each_forward_and_reverse_write_boundary() {
    let _clock = writer::fixed_clock(writer::Clock::Stop, 1);
    for reverse in [false, true] {
        let start = || {
            let fixture = Fixture::new();
            fixture.carry_rows();
            fixture.score();
            fixture.stretch(1, 1, 1, 2, true);
            fixture.stretch(2, 2, 3, 6, false);
            if reverse {
                fixture.run(&request(FORWARD)).unwrap();
            }
            fixture
        };
        let req = request(if reverse { REVERSE } else { FORWARD });
        let seed = start();
        let uncut = seed.copy();
        let reply = serde_json::to_value(uncut.run(&req).unwrap()).unwrap();
        let end = images(&uncut);
        let mut tested = 0;
        for boundary in 0..256 {
            let fixture = seed.copy();
            CRASH_AFTER.with_borrow_mut(|crash| *crash = Some(boundary));
            let result = fixture.run(&req);
            CRASH_AFTER.with_borrow_mut(|crash| *crash = None);
            match result {
                Ok(_) => break,
                Err(error) => assert_eq!(
                    error, "simulated process exit after commit",
                    "boundary {boundary}"
                ),
            }
            let resumed = fixture.run(&req);
            let key = fence_key(&req.session.harness, &req.session.session);
            let fenced = crate::move_batches::record(&fixture.context(), &key).unwrap();
            assert!(fenced.is_some(), "boundary {boundary}, retry: {resumed:?}");
            match resumed {
                Ok(moved) => assert_eq!(serde_json::to_value(moved).unwrap(), reply),
                Err(error) => assert!(
                    error.starts_with("session_already_moved:"),
                    "boundary {boundary}: {error}"
                ),
            }
            for (db, rows) in images(&fixture).iter().enumerate() {
                for ((table, actual), (expected_table, expected)) in rows.iter().zip(&end[db]) {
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
                assert_eq!(rows.len(), end[db].len());
            }
            tested += 1;
        }
        assert!(
            (15..256).contains(&tested),
            "reverse={reverse} boundaries={tested}"
        );
        eprintln!("reverse={reverse}: resumed at all {tested} write boundaries");
    }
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
