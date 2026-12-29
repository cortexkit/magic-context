use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use cortexkit_role_compaction::part::{Part, PartBody};
use cortexkit_role_compaction::read::{Entry, Role};
use mc_module::context_db::ContextDb;
use mc_module::import::wire::{ListMismatchCause, Refusal, RunParams};
use mc_module::import::{chat_copy, list::ImportList, list::ListNewest, positions, tags};
use mc_module::move_renumber::HostMessage;
use mc_module::search::messages::{self, Query, Reach};
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

fn legacy() -> Connection {
    let db = Connection::open_in_memory().unwrap();
    legacy_schema(&db);
    db
}

fn legacy_schema(db: &Connection) {
    db.execute_batch(&include_str!("../testdata/context-schema.sql").replace(":applied_at", "0"))
        .unwrap();
    db.execute_batch("PRAGMA foreign_keys=ON").unwrap();
}

fn with_destination(test: impl FnOnce(&mut Connection)) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mc.db");
    legacy_schema(&Connection::open(&path).unwrap());
    let db = ContextDb::open(&path).unwrap();
    db.with_connection(|db| {
        db.execute_batch("PRAGMA foreign_keys=ON").unwrap();
        test(db);
    });
}

fn run(source: &str, target: &str) -> RunParams {
    serde_json::from_value(json!({
        "import_id":"test", "project_id":"project", "agent_id":"agent",
        "source":{"harness": source, "session":"old"},
        "destination":{"harness": target, "session":"new", "runner":"runner", "session_ref":"ref"},
        "list":{"served_by":"destination", "id":"list", "messages":3, "bytes":0, "sha256":"0".repeat(64)},
        "floor":100,
    })).unwrap()
}

fn list(rows: Value) -> ImportList {
    let messages: Vec<HostMessage> = serde_json::from_value(rows).unwrap();
    ImportList {
        newest: messages.last().map(|row| ListNewest {
            mid: row.mid.clone(),
            ordinal: row.entry.unwrap(),
            digest: None,
        }),
        messages,
        tag_floor: None,
    }
}

fn oc_list() -> ImportList {
    list(json!([
        {"mid":"a", "source_mid":"old-a", "entry":1, "parts":[{"part":"text-a", "kind":"text"}]},
        {"mid":"b", "source_mid":"old-b", "entry":2, "parts":[{"part":"text-b", "kind":"text"}]},
        {"mid":"c", "source_mid":"old-c", "entry":3, "parts":[{"part":"tail", "kind":"text"}],
         "numbers":[{"part":0,"number":101}]}
    ]))
}

fn oc_summary(db: &Connection, sequence: i64, start: (i64, &str), end: (i64, &str)) -> i64 {
    db.execute(
        "INSERT INTO compartments(session_id,harness,sequence,start_message,end_message,
        start_message_id,end_message_id,title,content,created_at)
        VALUES ('old','opencode2',?1,?2,?3,?4,?5,'Title','Summary',3)",
        params![sequence, start.0, end.0, start.1, end.1],
    )
    .unwrap();
    db.last_insert_rowid()
}

fn string(db: &Connection, sql: &str) -> String {
    db.query_row(sql, [], |row| row.get(0)).unwrap()
}

fn number(db: &Connection, sql: &str) -> i64 {
    db.query_row(sql, [], |row| row.get(0)).unwrap()
}

fn copy(
    db: &mut Connection,
    snapshot: &Connection,
    request: &RunParams,
    list: &ImportList,
) -> Result<(), Refusal> {
    let positions = positions::build(snapshot, &request.source, list, None)?;
    let tags = tags::build(Some(snapshot), &request.source, &positions, request.floor)?;
    chat_copy::copy(db, Some(snapshot), request, &positions, &tags, 42).unwrap();
    Ok(())
}

#[test]
fn import_maps_retained_legacy_text_without_inventing_a_timestamp() {
    let snapshot = legacy();
    snapshot
        .execute_batch(
            "INSERT INTO message_history_fts(session_id,message_ordinal,message_id,role,content)
        VALUES ('old',1,'old-a','user','legacy searchable text');",
        )
        .unwrap();
    let list = list(json!([
        {"mid":"a", "source_mid":"old-a", "entry":1, "pi":{"type":"message","role":"user"}}
    ]));
    let run = run("oh-my-pi", "oh-my-pi");
    let positions = positions::build(&snapshot, &run.source, &list, None).unwrap();
    let tags = tags::build(Some(&snapshot), &run.source, &positions, run.floor).unwrap();
    with_destination(|db| {
        chat_copy::copy(db, Some(&snapshot), &run, &positions, &tags, 42).unwrap();
        assert_eq!(
            string(
                db,
                "SELECT f.content||':'||typeof(m.message_time_ms)
            FROM message_fts_rowid_map m JOIN message_history_fts f ON f.rowid=m.fts_rowid
              AND f.session_id=m.session_id AND f.message_ordinal=m.message_ordinal
            WHERE m.session_id='new' AND m.message_ordinal=1 AND f.message_id='a'"
            ),
            "legacy searchable text:null"
        );
    });
}

#[test]
fn copies_omp_payload_using_destination_part_keys_and_fresh_ids() {
    let snapshot = legacy();
    snapshot.execute_batch("INSERT INTO compartments(id,session_id,harness,sequence,start_message,end_message,
              start_message_id,end_message_id,start_block_index,end_block_index,title,content,rebase_status,created_at)
          VALUES (600,'old','omp',8,20,20,'old-a','old-a',2,1,'Title','Summary','stale',3);
        INSERT INTO tags(id,session_id,harness,tag_number,type,message_id,status,drop_mode,
            caveman_depth,entry_fingerprint,tool_owner_message_id,token_count,input_token_count)
          VALUES (700,'old','omp',11,'message','old-b:p2','active','truncated',7,'old-key','bad-owner',31,13),
                 (701,'old','omp',12,'tool','old-b'||char(0)||'invoke','dropped','skeleton_real',9,'old-key','old-b',17,12),
                 (702,'old','omp',13,'message','old-b:p1','dropped','full',3,'old-key',NULL,8,7),
                 (703,'old','omp',14,'file','old-b:file4','active','full',0,NULL,NULL,8,7),
                 (704,'old','omp',15,'message','old-b:p0','active','full',0,NULL,NULL,8,7);
        INSERT INTO pending_ops(session_id,harness,tag_id,operation) VALUES
          ('old','omp',11,'drop'),('old','omp',14,'drop'),('old','opencode2',15,'drop');
        INSERT INTO compartment_events(id,session_id,harness,compartment_id,kind,at_compartment,fields_json,created_at)
          VALUES (601,'old','omp',600,'incident',8,
                  '{\"message_id\":\"old-b\",\"range\":{\"start_ordinal\":20,\"end_ordinal\":21},\"end_message_id\":\"gone\",\"text\":\"old-b\"}',9),
                 (602,'old','omp',NULL,'standalone',4,'{ \"text\": \"verbatim\" }',10);
        INSERT INTO compartment_chunk_embeddings(id,compartment_id,session_id,harness,project_path,
            window_index,start_ordinal,end_ordinal,chunk_hash,model_id,dims,vector,created_at)
          VALUES (603,600,'old','omp','old-project',1,20,20,'hash','vec-model',1,X'001F',10);
        UPDATE compartment_history_versions SET generation='source-incarnation',version=28,rewrite_version=17,seeded=1;
        UPDATE session_meta SET counter=105,tags_version=44,cleared_reasoning_through_tag=12,prior_boundary_ordinal=22,
            nudge_anchor_message_id='old-b',cached_m0_last_baseline_end_message_id='old-a' WHERE session_id='old';
        INSERT INTO session_meta_chunks VALUES ('old','opaque','-1',NULL),('old','opaque','0',X'00FF'),
            ('old','memory_block_ids','0',X'3131'),('old','stripped_placeholder_ids','0',X'3131');
        INSERT INTO notes(id,session_id,harness,project_path,type,status,content,anchor_ordinal,anchor_block_id,
            created_at,updated_at,policy_version) VALUES
          (604,'old','omp','old-project','session','active','anchored',21,'old-b#2',5,6,9),
          (605,'old','omp','old-project','session','active','missing',500,'old-b#1',7,8,1),
          (606,'old','omp','old-project','smart','active','ignored',21,'old-b#2',9,10,1);
        INSERT INTO message_history_fts(rowid,session_id,message_ordinal,message_id,role,content) VALUES
          (810,'old',20,'old-a','user','original text'),(811,'old',21,'old-b','assistant','tail text'),
          (812,'old',50,'not-installed','user','absent text');
        INSERT INTO message_fts_rowid_map VALUES ('old',20,810,111),('old',21,811,222),('old',50,812,333);
        INSERT INTO message_history_source VALUES
          ('old','old-a',20,'rev1','hash1','user','omp',15),('old','old-b',21,'rev2','hash2','assistant','omp',16),
          ('old','not-installed',50,'gone','gone','user','omp',17);
        INSERT INTO message_history_index VALUES ('old',21,50,12,'omp');
        INSERT INTO user_memory_candidates(content,session_id,created_at) VALUES ('ignored','old',11);
        INSERT INTO session_render_cache VALUES ('old','old-render',X'00');
        INSERT INTO source_contents(tag_id,session_id,content,created_at,harness) VALUES (11,'old','old text',7,'omp');
    ").unwrap();
    let list = list(json!([
        {"mid":"a", "source_mid":"old-a", "entry":4,"pi":{"type":"message","role":"user"},
         "parts":[{"part":"body-a","kind":"text"}],"source_parts":[2]},
        {"mid":"b", "source_mid":"old-b", "entry":5,"pi":{"type":"message","role":"assistant"},
         "parts":[{"part":"other-b","kind":"text","text_ordinal":0},
                  {"part":"body-b","kind":"text","text_ordinal":2},
                  {"part":"tool-b","kind":"tool_call","call_id":"invoke"},{"part":"file-b","kind":"file"}],
         "source_parts":[0,2,3,4], "numbers":[{"part":0,"number":115},{"part":1,"number":111},{"part":2,"number":112}]}
    ]));
    let run = run("oh-my-pi", "oh-my-pi");
    let positions = positions::build(&snapshot, &run.source, &list, None).unwrap();
    let tags = tags::build(Some(&snapshot), &run.source, &positions, run.floor).unwrap();
    assert_eq!(tags.tags_unresolved, 2);
    assert_eq!(
        chat_copy::queued_drops(Some(&snapshot), &run.source, &tags).unwrap(),
        HashSet::from([700, 703])
    );
    with_destination(|db| {
        chat_copy::copy(db, Some(&snapshot), &run, &positions, &tags, 42).unwrap();
        assert_eq!(string(db, "SELECT sequence||':'||start_message||':'||end_message||':'||start_message_id||':'||end_message_id||':'||start_block_index||':'||ifnull(end_block_index,'NULL')||':'||rebase_status FROM compartments"), "1:4:4:a:a:0:NULL:ok");
        assert_ne!(number(db, "SELECT id FROM compartments"), 600);
        assert_eq!(string(db, "SELECT e.kind||':'||e.at_compartment||':'||json_extract(e.fields_json,'$.message_id')||':'||json_extract(e.fields_json,'$.range.end_ordinal')||':'||json_extract(e.fields_json,'$.text') FROM compartment_events e JOIN compartments c ON e.compartment_id=c.id WHERE e.id!=601 AND json_type(e.fields_json,'$.end_message_id') IS NULL"), "incident:8:b:5:old-b");
        assert_eq!(
            string(
                db,
                "SELECT fields_json FROM compartment_events WHERE compartment_id IS NULL"
            ),
            "{ \"text\": \"verbatim\" }"
        );
        assert_eq!(string(db, "SELECT e.project_path||':'||e.start_ordinal||':'||e.end_ordinal||':'||hex(e.vector) FROM compartment_chunk_embeddings e JOIN compartments c ON c.id=e.compartment_id WHERE e.id!=603"), "project:4:4:001F");
        assert_eq!(string(db, "SELECT version||':'||rewrite_version||':'||seeded FROM compartment_history_versions WHERE generation!='source-incarnation'"), "28:17:1");
        assert_eq!(string(db, "SELECT group_concat(message_id||':'||tag_number||':'||status||':'||drop_mode||':'||ifnull(tool_owner_message_id,'NULL')||':'||caveman_depth,';') FROM (SELECT * FROM tags WHERE entry_fingerprint IS NULL AND id NOT IN (700,701,702,703,704) ORDER BY tag_number)"), "body-b:111:dropped:full:NULL:0;tool-b:112:dropped:skeleton_real:b:0;other-b:115:active:full:NULL:0");
        assert_eq!(string(db, "SELECT counter||':'||tags_version||':'||cleared_reasoning_through_tag||':'||nudge_anchor_message_id||':'||ifnull(cached_m0_last_baseline_end_message_id,'') FROM session_meta WHERE prior_boundary_ordinal=1"), "0:0:0::");
        assert_eq!(string(db, "SELECT group_concat(column_name||':'||chunk||':'||hex(body),';') FROM (SELECT * FROM session_meta_chunks ORDER BY chunk)"), "opaque:-1:;opaque:0:00FF");
        assert_eq!(
            number(
                db,
                "SELECT revision FROM session_meta_collection_revisions WHERE column_name='opaque'"
            ),
            2
        );
        assert_eq!(string(db, "SELECT project_path||':'||anchor_ordinal||':'||anchor_block_id||':'||policy_version FROM notes WHERE content='anchored' AND id!=604"), "project:5:b#body-b:9");
        assert_eq!(number(db, "SELECT count(*) FROM notes WHERE anchor_ordinal IS NULL AND anchor_block_id IS NULL AND content='missing'"), 1);
        assert_eq!(number(db, "SELECT count(*) FROM notes"), 2);
        assert_eq!(string(db, "SELECT group_concat(message_id||':'||message_time_ms||':'||content,';') FROM (SELECT * FROM message_history_fts f JOIN message_fts_rowid_map m ON m.fts_rowid=f.rowid AND m.message_ordinal=f.message_ordinal AND m.session_id=f.session_id WHERE f.rowid NOT IN (810,811,812) ORDER BY m.message_ordinal)"), "a:111:original text;b:222:tail text");
        assert_eq!(string(db, "SELECT message_id||':'||source_version||':'||normalized_content_hash||':'||role FROM message_history_source WHERE message_ordinal=5"), "b:rev2:hash2:assistant");
        assert_eq!(number(db, "SELECT count(*) FROM message_history_source"), 2);
        assert_eq!(string(db, "SELECT last_indexed_ordinal||':'||dirty_floor_ordinal||':'||updated_at FROM message_history_index"), "5:1:12");
        assert_eq!(string(db, "SELECT session_id||':'||harness||':'||project_path||':'||updated_at FROM session_projects"), "new:oh-my-pi:project:42");
        for table in [
            "pending_ops",
            "session_agent",
            "source_contents",
            "session_render_cache",
        ] {
            assert_eq!(
                number(db, &format!("SELECT count(*) FROM {table}")),
                0,
                "{table}"
            );
        }
        assert_eq!(
            number(
                db,
                "SELECT count(*) FROM sqlite_schema WHERE name='user_memory_candidates'"
            ),
            0
        );
    });
}

#[test]
fn never_copies_a_trailing_summary_or_its_event() {
    let snapshot = legacy();
    oc_summary(&snapshot, 4, (1, "old-a"), (2, "old-b"));
    let omitted = oc_summary(&snapshot, 9, (3, "old-c"), (4, "not-installed"));
    snapshot
        .execute(
            "INSERT INTO compartment_events(session_id,harness,compartment_id,kind,created_at)
                      VALUES ('old','opencode2',?1,'trailing',0)",
            [omitted],
        )
        .unwrap();
    with_destination(|db| {
        copy(db, &snapshot, &run("opencode2", "opencode2"), &oc_list()).unwrap();
        assert_eq!(number(db, "SELECT count(*) FROM compartments"), 1);
        assert_eq!(number(db, "SELECT max(end_message) FROM compartments"), 2);
        assert_eq!(number(db, "SELECT count(*) FROM compartment_events"), 0);
        assert_eq!(
            number(db, "SELECT version FROM compartment_history_versions"),
            2
        );
    });
}

/// Import a chat with one summary the list covers and, if asked, one past its
/// end. Returns the version row the new store then has.
fn copied_version(left_out: bool, prepare: &str) -> String {
    let snapshot = legacy();
    oc_summary(&snapshot, 4, (1, "old-a"), (2, "old-b"));
    if left_out {
        oc_summary(&snapshot, 9, (3, "old-c"), (4, "not-installed"));
    }
    snapshot.execute_batch(prepare).unwrap();
    let mut version = String::new();
    with_destination(|db| {
        let run = run("opencode2", "opencode2");
        copy(db, &snapshot, &run, &oc_list()).unwrap();
        version = string(
            db,
            "SELECT version||':'||rewrite_version||':'||seeded FROM compartment_history_versions",
        );
    });
    version
}

const COUNTED: &str =
    "UPDATE compartment_history_versions SET version=28,rewrite_version=17,seeded=1";
const UNCOUNTED: &str = "DELETE FROM compartment_history_versions";

#[test]
fn history_version_is_the_sources_with_a_summary_left_out() {
    assert_eq!(copied_version(true, COUNTED), "28:17:1");
}

#[test]
fn history_version_is_the_sources_with_no_summary_left_out() {
    assert_eq!(copied_version(false, COUNTED), "28:17:1");
}

#[test]
fn history_version_without_a_source_row() {
    // The new store counts the one summary it receives, unless another was
    // left out: that chat starts over.
    assert_eq!(copied_version(false, UNCOUNTED), "1:0:0");
    assert_eq!(copied_version(true, UNCOUNTED), "0:0:0");
}

#[test]
fn refuses_a_misnumbered_summary_before_copying_any_summary_or_project_link() {
    let snapshot = legacy();
    oc_summary(&snapshot, 2, (1, "a"), (1, "a"));
    oc_summary(&snapshot, 7, (2, "b"), (4, "d"));
    // The list has the summary's last message before its first one, so
    // neither the stored numbers nor the ids say which rows it covers.
    let list = list(
        json!([{"mid":"a","entry":1}, {"mid":"d","entry":2}, {"mid":"b","entry":3}, {"mid":"x","entry":4}]),
    );
    with_destination(|db| {
        let result = copy(db, &snapshot, &run("opencode2", "opencode2"), &list);
        assert!(
            matches!(result, Err(Refusal::ListMismatch { ref detail, .. }) if detail.cause == ListMismatchCause::OrdinalUnanchored),
            "{result:?}"
        );
        assert_eq!(number(db, "SELECT count(*) FROM compartments"), 0);
        assert_eq!(number(db, "SELECT count(*) FROM session_projects"), 0);
    });
}

#[test]
fn copies_a_summary_over_a_message_the_list_leaves_out() {
    let snapshot = legacy();
    oc_summary(&snapshot, 2, (1, "a"), (1, "a"));
    oc_summary(&snapshot, 7, (2, "b"), (4, "d"));
    // "c" (ordinal 3) is a message the runner's list doesn't carry, such as an
    // empty user message; both summaries still copy.
    let list = list(json!([{"mid":"a","entry":1}, {"mid":"b","entry":2}, {"mid":"d","entry":4}]));
    with_destination(|db| {
        let result = copy(db, &snapshot, &run("opencode2", "opencode2"), &list);
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(number(db, "SELECT count(*) FROM compartments"), 2);
    });
}

fn event_fixture() -> Connection {
    let db = legacy();
    let parent = oc_summary(&db, 1, (1, "old-a"), (2, "old-b"));
    db.execute("WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<221)
                INSERT INTO compartment_events(session_id,harness,compartment_id,kind,fields_json,created_at)
                SELECT 'old','opencode2',?1,printf('event-%03d',i),json_object('text',printf('event %d',i)),i FROM n",
                [parent]).unwrap();
    db
}

fn canonical(db: &Connection) -> Vec<u8> {
    let mut result = Vec::new();
    for sql in [
        "SELECT json_array(session_id,harness,sequence,start_message,end_message,start_message_id,end_message_id,title,content,created_at)
           FROM compartments WHERE session_id='new' ORDER BY sequence",
        "SELECT json_array(e.session_id,e.harness,c.sequence,e.kind,e.fields_json,e.created_at)
           FROM compartment_events e LEFT JOIN compartments c ON e.compartment_id=c.id
           WHERE e.session_id='new' ORDER BY e.kind",
        "SELECT json_array(session_id,version,rewrite_version,seeded) FROM compartment_history_versions WHERE session_id='new'",
        "SELECT json_array(session_id,harness,project_path,updated_at) FROM session_projects WHERE session_id='new'",
    ] {
        let mut statement = db.prepare(sql).unwrap();
        for row in statement.query_map([], |row| row.get::<_, String>(0)).unwrap() {
            result.extend(row.unwrap().bytes());
            result.push(b'\n');
        }
    }
    result
}

#[test]
fn interrupted_copy_clears_only_its_payload_and_retries_without_duplicates() {
    let (run, list) = (run("opencode2", "opencode2"), oc_list());
    let mut expected = Vec::new();
    with_destination(|db| {
        copy(db, &event_fixture(), &run, &list).unwrap();
        expected = canonical(db);
    });

    with_destination(|db| {
        db.execute_batch("INSERT INTO session_projects VALUES ('other','opencode2','project',9);
            INSERT INTO compartment_events(session_id,harness,kind,created_at) VALUES ('other','opencode2','untouched',8);
            INSERT INTO notes(type,session_id,harness,project_path,content,created_at,updated_at)
                VALUES ('smart','new','opencode2','project','project note',12,13);
            CREATE TRIGGER stop_copy BEFORE INSERT ON compartment_events WHEN NEW.kind='event-151'
                BEGIN SELECT RAISE(ABORT,'interrupted'); END;").unwrap();
        let snapshot = event_fixture();
        let positions = positions::build(&snapshot, &run.source, &list, None).unwrap();
        let tags = tags::build(Some(&snapshot), &run.source, &positions, run.floor).unwrap();
        let stopped =
            chat_copy::copy(db, Some(&snapshot), &run, &positions, &tags, 42).unwrap_err();
        assert!(stopped.to_string().contains("interrupted"), "{stopped}");
        assert_eq!(
            number(
                db,
                "SELECT count(*) FROM compartment_events WHERE session_id='new'"
            ),
            100
        );
        db.execute_batch("DROP TRIGGER stop_copy").unwrap();

        chat_copy::clear_partial(db, &run.destination).unwrap();
        assert_eq!(number(db, "SELECT count(*) FROM compartment_events WHERE session_id='other' AND kind='untouched'"), 1);
        assert_eq!(number(db, "SELECT count(*) FROM session_projects WHERE session_id='other' AND project_path='project'"), 1);
        assert_eq!(
            string(
                db,
                "SELECT content FROM notes WHERE type='smart' AND session_id='new'"
            ),
            "project note"
        );
        chat_copy::copy(db, Some(&snapshot), &run, &positions, &tags, 42).unwrap();
        assert_eq!(
            canonical(db),
            expected,
            "resumed copy changed the payload or duplicated rows"
        );
    });
}

#[test]
fn commits_at_most_one_hundred_source_rows_at_a_time() {
    with_destination(|db| {
        let counts = Arc::new(Mutex::new((0_usize, Vec::new())));
        let update = Arc::clone(&counts);
        db.update_hook(Some(move |_, _database: &str, table: &str, _| {
            if matches!(table, "compartments" | "compartment_events") {
                update.lock().unwrap().0 += 1;
            }
        }))
        .unwrap();
        let commit = Arc::clone(&counts);
        db.commit_hook(Some(move || {
            let mut state = commit.lock().unwrap();
            let written = std::mem::take(&mut state.0);
            if written != 0 {
                state.1.push(written);
            }
            false
        }))
        .unwrap();
        copy(
            db,
            &event_fixture(),
            &run("opencode2", "opencode2"),
            &oc_list(),
        )
        .unwrap();
        let counts = counts.lock().unwrap();
        assert_eq!(counts.1.iter().sum::<usize>(), 222);
        assert!(counts.1.iter().all(|&n| n <= 100), "{:?}", counts.1);
    });
}

fn fixture_score_identity(id: i64, session: &str, sequence: i64, entry: i64, mid: &str) -> String {
    // Both fixture summaries are tiered with null tiers, base score 50, and
    // identical title and creation time. Use their canonical rescore bytes.
    let bytes = format!("mc-rescore-source-v1\0I{id};S{}:{session};I3;S5:Title;N;I0;N;N;N;N;N;I{sequence};I{entry};I{entry};S{}:{mid};S{}:{mid};N;N;I50;",
        session.len(), mid.len(), mid.len());
    format!("{:x}", Sha256::digest(bytes))
}

fn add_revision(db: &Connection, parent: i64, identity: &str, score: i64) -> i64 {
    db.execute("INSERT INTO compartment_score_revisions(compartment_id,session_id,source_identity,
        old_importance,new_importance,rubric_version,prompt_hash,model,seed_ids,job_id,batch_id,attempt_id,completed_at,reason)
        VALUES (?1,'old',?2,50,?3,1,'prompt','model','[]',?3,'batch','attempt',5,'fixture')",
        params![parent, identity, score]).unwrap();
    db.last_insert_rowid()
}

fn latest_fixture_scores(db: &Connection, session: &str) -> Vec<i64> {
    let mut statement = db.prepare("SELECT c.id,c.sequence,c.start_message,c.start_message_id,c.importance,
            r.source_identity,r.new_importance FROM compartments c
        LEFT JOIN compartment_score_selections s ON c.session_id=s.session_id AND c.id=s.compartment_id
            AND s.sequence=(SELECT max(sequence) FROM compartment_score_selections WHERE compartment_id=c.id)
        LEFT JOIN compartment_score_revisions r ON r.id=s.revision_id AND r.compartment_id=c.id AND r.session_id=c.session_id
        WHERE c.session_id=?1 ORDER BY c.sequence").unwrap();
    let rows = statement
        .query_map([session], |row| {
            let current = fixture_score_identity(
                row.get(0)?,
                session,
                row.get(1)?,
                row.get(2)?,
                &row.get::<_, String>(3)?,
            );
            if row.get::<_, Option<String>>(5)?.as_deref() == Some(current.as_str()) {
                row.get(6)
            } else {
                row.get(4)
            }
        })
        .unwrap();
    rows.collect::<rusqlite::Result<_>>().unwrap()
}

#[test]
fn score_selection_keeps_current_scores_and_never_activates_stale_revisions() {
    let snapshot = legacy();
    let first = oc_summary(&snapshot, 3, (1, "old-a"), (1, "old-a"));
    let second = oc_summary(&snapshot, 7, (2, "old-b"), (2, "old-b"));
    let stale = add_revision(&snapshot, first, "formerly current", 40);
    let current = add_revision(
        &snapshot,
        first,
        &fixture_score_identity(first, "old", 3, 1, "old-a"),
        88,
    );
    let prior = add_revision(
        &snapshot,
        second,
        &fixture_score_identity(second, "old", 7, 2, "old-b"),
        66,
    );
    let newest_stale = add_revision(&snapshot, second, "changed since", 99);
    for (n, parent, revision) in [
        (1, first, stale),
        (3, second, prior),
        (7, first, current),
        (8, second, newest_stale),
    ] {
        snapshot.execute("INSERT INTO compartment_score_selections(session_id,compartment_id,sequence,revision_id,
            origin,job_id,batch_id,attempt_id) VALUES ('old',?1,?2,?3,'publication',?2,'batch','attempt')",
            params![parent, n, revision]).unwrap();
    }
    assert_eq!(latest_fixture_scores(&snapshot, "old"), [88, 50]);
    with_destination(|db| {
        copy(db, &snapshot, &run("opencode2", "opencode2"), &oc_list()).unwrap();
        assert_eq!(latest_fixture_scores(db, "new"), [88, 50]);
        assert_eq!(
            number(db, "SELECT count(*) FROM compartment_score_revisions"),
            4
        );
        assert_eq!(number(db, "SELECT count(*) FROM compartment_score_revisions WHERE source_identity LIKE 'stale:%'"), 2);
        assert_eq!(string(db, "SELECT group_concat(sequence||':'||new_importance,';') FROM (
            SELECT s.sequence,r.new_importance FROM compartment_score_selections s
            JOIN compartment_score_revisions r ON r.id=s.revision_id AND r.compartment_id=s.compartment_id AND r.session_id=s.session_id
            ORDER BY s.sequence)"), "1:40;3:66;7:88;8:99");
    });
}

#[test]
fn a_chat_that_was_indexed_in_node_brings_its_search_rows() {
    // The old plugin bound numbers as JavaScript doubles there, and an FTS
    // column keeps them as they come.
    let snapshot = legacy();
    snapshot.execute_batch("INSERT INTO message_history_fts(rowid,session_id,message_ordinal,message_id,role,content)
            VALUES (901,'old',1.0,'source-id','user','lantern paper from Kyoto');
        INSERT INTO message_fts_rowid_map VALUES ('old',1,901,20);
        INSERT INTO message_history_source VALUES ('old','source-id',1,'v','hash','user','pi',20);
        INSERT INTO message_history_index VALUES ('old',1,0,20,'pi');").unwrap();
    let list = list(json!([
        {"mid":"imported-id", "source_mid":"source-id", "entry":1, "pi":{"type":"message","role":"user"},
         "parts":[{"part":"body", "kind":"text"}],"source_parts":[1], "numbers":[{"part":0,"number":101}]}
    ]));
    with_destination(|db| {
        copy(db, &snapshot, &run("pi", "pi"), &list).unwrap();
        assert_eq!(
            string(
                db,
                "SELECT typeof(message_ordinal)||':'||message_id||':'||content FROM message_history_fts"
            ),
            "integer:imported-id:lantern paper from Kyoto"
        );
        assert_eq!(
            string(
                db,
                "SELECT last_indexed_ordinal||':'||dirty_floor_ordinal FROM message_history_index"
            ),
            "1:0"
        );
    });
}

#[test]
fn omp_search_only_chat_is_indexed_again_and_keeps_its_note() {
    let snapshot = legacy();
    snapshot.execute_batch("INSERT INTO message_history_fts(rowid,session_id,message_ordinal,message_id,role,content)
            VALUES (900,'old',90,'source-id','user','legacy zirconium');
        INSERT INTO message_fts_rowid_map VALUES ('old',90,900,20);
        INSERT INTO message_history_source VALUES ('old','source-id',90,'stale-version','hash','user','omp',20);
        INSERT INTO message_history_index VALUES ('old',90,90,20,'omp');
        INSERT INTO notes(session_id,harness,content,created_at,updated_at,anchor_ordinal,anchor_block_id)
            VALUES ('old','omp','keep the note',20,20,90,'source-id#1');").unwrap();
    let list = list(json!([
        {"mid":"imported-id", "source_mid":"source-id", "entry":1, "pi":{"type":"message","role":"user"},
         "parts":[{"part":"body", "kind":"text"}],"source_parts":[1], "numbers":[{"part":0,"number":101}]}
    ]));
    with_destination(|db| {
        copy(db, &snapshot, &run("oh-my-pi", "oh-my-pi"), &list).unwrap();
        assert_eq!(number(db, "SELECT count(*) FROM message_history_fts"), 1);
        assert_eq!(
            string(
                db,
                "SELECT last_indexed_ordinal||':'||dirty_floor_ordinal FROM message_history_index"
            ),
            "1:1"
        );
        assert_eq!(
            string(
                db,
                "SELECT content||':'||anchor_block_id FROM notes WHERE anchor_ordinal IS NULL"
            ),
            "keep the note:imported-id#body"
        );
        let entry = Entry::new(
            1,
            "imported-id",
            Role::User,
            20,
            vec![Part::new(
                "body",
                PartBody::Text {
                    text: "fresh zirconium".into(),
                },
            )],
        );
        messages::index(db, "oh-my-pi", "new", &[entry]).unwrap();
        let hits = messages::search(
            db,
            &mc_module::storage_name::StorageName::own("oh-my-pi", "new"),
            &Query {
                text: "zirconium",
                limit: 5,
                probes: &[],
                dates: None,
                visible: None,
            },
            i64::MAX,
            false,
            &Reach::Mapped,
        );
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].message_id, "imported-id");
        assert_eq!(hits[0].content, "fresh zirconium");
    });
}

#[test]
fn merged_search_text_replaces_stale_source_hash_and_version() {
    let snapshot = legacy();
    oc_summary(&snapshot, 1, (1, "old-a"), (1, "old-a"));
    snapshot.execute_batch("INSERT INTO message_history_fts(rowid,session_id,message_ordinal,message_id,role,content) VALUES
          (810,'old',1,'old-a','user','original text'),(811,'old',2,'old-fragment','assistant','extra text');
        INSERT INTO message_fts_rowid_map VALUES ('old',1,810,111),('old',2,811,222);
        INSERT INTO message_history_source VALUES
          ('old','old-a',1,'rev1','hash1','user','opencode2',15),
          ('old','old-fragment',2,'rev2','hash2','assistant','opencode2',16);
        INSERT INTO message_history_index VALUES ('old',2,1,12,'opencode2');").unwrap();
    let list = list(json!([
        {"mid":"a", "source_mid":"old-a", "entry":1},
        {"mid":"fragment", "source_mid":"old-fragment", "entry":null, "merged_into":1},
        {"mid":"b", "entry":2}
    ]));
    with_destination(|db| {
        copy(db, &snapshot, &run("opencode2", "opencode2"), &list).unwrap();
        let content = "original text\nextra text";
        assert_eq!(
            string(db, "SELECT content FROM message_history_fts"),
            content
        );
        assert_eq!(number(db, "SELECT count(*) FROM message_history_fts"), 1);
        assert_eq!(
            string(
                db,
                "SELECT message_id||':'||source_version||':'||normalized_content_hash||':'||role
            FROM message_history_source"
            ),
            format!("a::{:x}:user", Sha256::digest(content))
        );
        assert_eq!(string(db, "SELECT f.message_id||':'||m.message_time_ms FROM message_fts_rowid_map m
            JOIN message_history_fts f ON m.fts_rowid=f.rowid AND m.message_ordinal=f.message_ordinal"), "a:111");
        assert_eq!(
            number(db, "SELECT last_indexed_ordinal FROM message_history_index"),
            0
        );
    });
}

#[test]
fn converted_open_code_queue_can_name_an_inherited_tag() {
    let snapshot = legacy();
    snapshot.execute_batch("INSERT INTO tags(id,session_id,harness,tag_number,type,message_id)
        VALUES (700,'old','opencode',9,'message','old-a:p0');
        INSERT INTO pending_ops(session_id,harness,tag_id,operation) VALUES ('old','opencode2',9,'drop');").unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("opencode.db");
    Connection::open(&path)
        .unwrap()
        .execute_batch(
            "CREATE TABLE message(id TEXT,session_id TEXT,time_created INTEGER, data TEXT);
        INSERT INTO message(id, session_id, time_created) VALUES ('old-a','old',10);",
        )
        .unwrap();
    let list = list(json!([
        {"mid":"old-a", "entry":1, "parts":[{"part":"text", "kind":"text"}],
         "numbers":[{"part":0,"number":101}]}
    ]));
    let run = run("opencode2", "opencode2");
    let positions = positions::build(&snapshot, &run.source, &list, Some(&path)).unwrap();
    let tags = tags::build(Some(&snapshot), &run.source, &positions, run.floor).unwrap();
    with_destination(|db| {
        chat_copy::copy(db, Some(&snapshot), &run, &positions, &tags, 42).unwrap();
        assert_eq!(
            string(
                db,
                "SELECT message_id||':'||tag_number||':'||status||':'||harness FROM tags"
            ),
            "text:101:dropped:opencode2"
        );
    });
}
