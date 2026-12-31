use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use cortexkit_restore::folder::{Handoff, Restored, RestoredStatus};
use cortexkit_role_compaction::read::SessionRef;
use rusqlite::{params, types::Value, Connection};
use serde_json::json;

use crate::context_db::ContextDb;
use crate::store::{Durable, Store};
use crate::summary::head::Baseline;

use super::super::startup::{open_at_with_lost, Boundary};
use super::Boundary as Kept;

const NOW: i64 = 1234567;
const HARNESS: &str = "pi";
const PROJECT: &str = "pj-restore";

#[path = "evidence_tests.rs"]
mod evidence_tests;
#[path = "history_tests.rs"]
mod history_tests;
#[path = "note_tests.rs"]
mod note_tests;
#[path = "record_tests.rs"]
mod record_tests;
#[path = "sharing_tests.rs"]
mod sharing_tests;

struct Fixture {
    _dir: tempfile::TempDir,
    backup: PathBuf,
    undo: PathBuf,
}

/// A folder that is reached through a link, like macOS's temporary folder and
/// a data folder that was moved to another disk.
fn behind_a_link(dir: &Path) -> PathBuf {
    let real = dir.join("real");
    fs::create_dir(&real).unwrap();
    #[cfg(unix)]
    let real = {
        let link = dir.join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        link
    };
    real
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = behind_a_link(dir.path());
        let undo = root.join("undo");
        let backup = root.join("backup");
        for folder in [&backup, &undo] {
            fs::create_dir(folder).unwrap();
            drop(ContextDb::create_for_tests(&folder.join("mc.db")).unwrap());
            drop(Store::open(&folder.join("sessions.db")).unwrap());
        }
        let f = Self {
            _dir: dir,
            backup,
            undo,
        };
        Restored::write(
            &f.backup,
            &Handoff::new(crate::MODULE_ID, vec![])
                .with_restore_run("rr_keep_fixture")
                .with_undo(f.undo.to_str().unwrap()),
            NOW as u64,
        )
        .unwrap();
        f
    }

    fn open(
        &self,
        lost: &BTreeSet<String>,
        reached: impl Fn(Boundary),
    ) -> Result<(ContextDb, Store), String> {
        open_at_with_lost(
            &self.backup.join("mc.db"),
            || Ok(self.backup.join("sessions.db")),
            crate::MODULE_ID,
            || NOW,
            reached,
            lost,
        )
    }

    fn finish(&self) -> (ContextDb, Store) {
        self.open(&BTreeSet::new(), |_| ()).unwrap()
    }
}

fn db(folder: &Path) -> Connection {
    crate::sqlite_checkpoint::open_context(&folder.join("mc.db"), Default::default()).unwrap()
}

fn memory(conn: &Connection, id: i64, scope: (&str, &str), text: &str, updated: i64) {
    conn.execute(
        "INSERT INTO memories(id, level, owner_id, category, origin_category, content, normalized_hash,
             importance, first_seen_at, created_at, updated_at, last_seen_at)
         VALUES (?1, ?2, ?3, 'swe:architecture', 'ARCHITECTURE', ?4, ?5, 65, 1, 2, ?6, 3)",
        params![id, scope.0, scope.1, text, crate::memory_writes::normalized_hash(text), updated],
    ).unwrap();
}

fn summary(conn: &Connection, chat: &str, sequence: i64) {
    conn.execute(
        "INSERT INTO compartments(session_id, sequence, start_message, end_message, start_message_id, end_message_id,
             title, content, p1, importance, created_at, harness)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'Summary', 'The old chat summary.', 'p1', 60, 100, ?7)",
        params![chat, sequence, sequence * 10, sequence * 10 + 9, format!("a{sequence}"), format!("b{sequence}"), HARNESS],
    ).unwrap();
}

fn state() -> Durable {
    Durable {
        version: 74,
        newest_applied: 73,
        cut: Some(11),
        reminder_counter: 97,
        numbers_unknown_tags: BTreeSet::from([9, 15]),
        queued: BTreeSet::from([("message-1".into(), "part-2".into())]),
        baseline: Some(Arc::new(Baseline {
            m0: "Applied long baseline. ".repeat(300).into(),
            through_sequence: 1,
            ..Default::default()
        })),
        ..Default::default()
    }
}

fn seed(f: &Fixture) {
    let old = db(&f.undo);
    let backup = db(&f.backup);
    memory(&old, 1, ("project", PROJECT), "Old local memory", 30);
    memory(&old, 2, ("project", PROJECT), "Common memory", 40);
    memory(&old, 3, ("workspace", "ws-restore"), "Workspace memory", 50);
    memory(
        &backup,
        1,
        ("project", PROJECT),
        "Unrelated backup memory",
        60,
    );
    memory(&backup, 7, ("project", PROJECT), "Common memory", 70);
    backup
        .execute("UPDATE memories SET created_at = 60 WHERE id = 1", [])
        .unwrap();
    old.execute_batch(
        "UPDATE memories SET overrides_memory_id = 2, overrides_revision = 1, merged_from = '[2,3]' WHERE id = 1;
         INSERT INTO memory_successor_links(source_id, successor_id, decision_key) VALUES (2,1,'restore-test');
         INSERT INTO notes (type,status,content,harness,session_id,project_path,created_at,updated_at) VALUES
          ('session','active','A chat note','pi','chat-local','pj-restore',4,5),
          ('smart','active','Common project note','pi',NULL,'pj-restore',4,5),
          ('smart','active','Local project note','pi',NULL,'pj-restore',7,8);
         INSERT INTO primers (project_path, question, answer, created_at, updated_at)
            VALUES ('pj-restore','What happened?','This happened.',8,9);
         INSERT INTO chat_storage_names VALUES ('chat-local','pi','chat-before-switch','opencode2');
         INSERT INTO session_agent VALUES ('runner','pi','chat-local','fon_alder','head',1);
         INSERT INTO session_projects(session_id,harness,project_path,updated_at) VALUES ('chat-local','pi','pj-restore',1);
         INSERT INTO mc_import_records(source_harness,source_session,destination_harness,destination_session,state,completed_at_ms)
            VALUES ('pi','import-original','pi','chat-local','done',10);
         INSERT INTO mc_import_origins (namespace, source_table, source_key, destination_key, import_id) VALUES ('pj-restore','memories','old:memory','1','import-test');",
    ).unwrap();
    backup.execute_batch(
        "INSERT INTO notes (type, status, content, harness, project_path, created_at, updated_at)
         VALUES ('smart','active','Common project note','pi','pj-restore',4,25);",
    ).unwrap();
    // The trigger uses the wall clock, but independently seeded stores
    // represent the same starting rows in the restart comparison.
    for db in [&old, &backup] {
        db.execute("UPDATE replica_outbox SET created_at = ?1", [NOW])
            .unwrap();
    }
    let store = Store::open(&f.undo.join("sessions.db")).unwrap();
    for chat in ["chat-local", "quick"] {
        summary(&old, chat, 1);
        store
            .save(&SessionRef::new("runner", HARNESS, chat), &state())
            .unwrap();
    }
    store.with_connection_for_restore(|db| {
        db.execute(
            "INSERT INTO view_decisions VALUES ('runner','pi','chat-local',73,1,'{}')",
            [],
        )
        .unwrap();
    });
}

fn table(conn: &Connection, name: &str) -> Vec<Vec<Value>> {
    let mut statement = conn.prepare(&format!("SELECT * FROM {name}")).unwrap();
    let columns = statement.column_count();
    let mut rows = statement
        .query_map([], |row| {
            (0..columns).map(|i| row.get::<_, Value>(i)).collect()
        })
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    rows.sort_by_cached_key(|row| format!("{row:?}"));
    rows
}

#[test]
fn distinct_memories_created_together_are_both_carried() {
    let f = Fixture::new();
    let old = db(&f.undo);
    let scope = ("project", PROJECT);
    memory(&old, 1, scope, "Always keep A", 2);
    memory(&old, 2, scope, "Never drop B", 2);
    drop(old);
    memory(&db(&f.backup), 1, ("project", "other"), "Backup row", 4);
    let (context, _) = f.finish();
    context.with_connection(|db| {
        let rows: Vec<String> = db
            .prepare("SELECT content FROM memories ORDER BY id")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(super::Notice::read(db).unwrap().unwrap().memories, 0);
        assert_eq!(rows, ["Backup row", "Always keep A", "Never drop B"]);
    });
}

#[test]
fn the_carry_pass_updates_its_exact_lookup_only_for_live_copies() {
    let f = Fixture::new();
    let old = db(&f.undo);
    let scope = ("project", PROJECT);
    memory(&old, 1, scope, "Repeated local text", 2);
    old.execute(
        "UPDATE memories SET normalized_hash='older hash' WHERE id=1",
        [],
    )
    .unwrap();
    memory(&old, 2, scope, "Repeated local text", 2);
    memory(&old, 3, scope, "Archived then written again", 2);
    old.execute(
        "UPDATE memories SET status='archived', normalized_hash='archived hash' WHERE id=3",
        [],
    )
    .unwrap();
    memory(&old, 4, scope, "Archived then written again", 2);
    drop(old);
    let (context, _) = f.finish();
    context.with_connection(|db| {
        let rows: Vec<(String, String)> = db
            .prepare("SELECT content, status FROM memories ORDER BY id")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(
            rows,
            [
                ("Repeated local text".into(), "active".into()),
                ("Archived then written again".into(), "archived".into()),
                ("Archived then written again".into(), "active".into()),
            ]
        );
    });
}

#[test]
fn observations_still_claimed_for_removal_are_not_carried() {
    check_observation_claims(false);
}

#[test]
fn a_plan_written_by_an_older_restore_still_skips_claimed_observations() {
    check_observation_claims(true);
}

fn check_observation_claims(older_plan: bool) {
    let f = Fixture::new();
    db(&f.undo).execute_batch(r#"
        INSERT INTO memory_observations (id, content, session_id, project_id, created_at)
            VALUES (1,'Changed after review','chat','pj-restore',4),
                   (2,'Approved for removal','chat','pj-restore',5);
        INSERT INTO project_removal_groups(removal_id,computer,group_id,scope,state,next_item,work_json)
            VALUES ('r','old','memories_local','this_computer','deleting',1,
              '[{"kind":"memory_observations","id":1,"revision":"checked"},
                {"kind":"memory_observations","id":2,"revision":"checked"}]');
    "#).unwrap();
    if older_plan {
        let cut = std::panic::catch_unwind(|| {
            let _ = f.open(&BTreeSet::new(), |boundary| {
                if boundary == Boundary::Kept(Kept::List) {
                    std::panic::panic_any(Kept::List);
                }
            });
        })
        .unwrap_err();
        assert_eq!(cut.downcast_ref::<Kept>(), Some(&Kept::List));
        let changed = db(&f.backup)
            .execute(
                "UPDATE context_store_meta SET value=json_set(value,'$.observations',json('[1,2]'))
             WHERE key='restore:run:rr_keep_fixture:kept'",
                [],
            )
            .unwrap();
        assert_eq!(changed, 1);
    }
    let (context, _) = f.finish();
    context.with_connection(|db| {
        assert!(table(db, "project_removal_groups").is_empty());
        let carried: Vec<String> = db
            .prepare("SELECT content FROM memory_observations ORDER BY id")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(carried, ["Changed after review"]);
    });
}

#[test]
fn restore_queues_new_primers_but_not_overlap_or_removals() {
    let f = Fixture::new();
    let old = db(&f.undo);
    old.execute_batch(
        "INSERT INTO primers(id,project_path,question,answer,created_at,updated_at,global_id) VALUES
             (1,'pj-restore','Which?','Local answer',1,1,NULL),
             (2,'pj-restore','Which?','Backup answer',2,2,NULL),
             (3,'pj-restore','Which?','Removed answer',3,3,NULL),
             (4,'pj-restore','Which?','Deleted answer',4,4,'store.p4');
         INSERT INTO project_removal_groups(removal_id,computer,group_id,scope,state,next_item,work_json)
             VALUES ('r','old','primers_local','this_computer','deleting',0,
               '[{\"kind\":\"primers\",\"id\":3,\"revision\":\"checked\"}]');",
    ).unwrap();
    db(&f.backup)
        .execute_batch(
            "INSERT INTO primers(project_path,question,answer,created_at,updated_at)
             VALUES ('pj-restore','Which?','Backup answer',2,2);
         INSERT INTO replica_ids(kind,global_id,deleted_at) VALUES ('primer','store.p4',5);
         UPDATE replica_state SET joined_at=1, box_id='joined';",
        )
        .unwrap();
    let (context, _) = f.finish();
    context.with_connection(|db| {
        assert_eq!(table(db, "primers").len(), 2);
        db.execute_batch(
            "INSERT INTO primers(project_path,question,answer,created_at,updated_at)
            VALUES ('pj-restore','When?','Fresh answer',6,6);",
        )
        .unwrap();
        let queued: Vec<String> = db
            .prepare(
                "SELECT answer FROM primers p JOIN replica_outbox r
            ON r.kind='primer' AND r.local_id=p.id WHERE r.state='pending' ORDER BY p.id",
            )
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        // Seeding the backup queued its answer. Restore must not queue it again.
        assert_eq!(queued, ["Backup answer", "Local answer", "Fresh answer"]);
    });
}

#[test]
fn carried_shared_primer_keeps_its_pending_send_under_the_new_id() {
    let f = Fixture::new();
    db(&f.undo).execute_batch(
        "INSERT INTO replica_applying(applying) VALUES (1);
         INSERT INTO primers(id,project_path,question,answer,created_at,updated_at,global_id,revision) VALUES
             (1,'pj-restore','Which?','Edited answer',1,2,'store.primer',2),
             (2,'pj-restore','When?','Unjoined local answer',1,2,NULL,1);
         DELETE FROM replica_applying;
         INSERT INTO replica_ids(kind,global_id,local_id,revision,seq,owner,subject)
             VALUES ('primer','store.primer',1,1,7,'pj-restore','dreamer.pj-restore');
         INSERT INTO replica_outbox(kind,local_id,revision,base_revision,change,created_at,state,global_id,actor,epoch,sender,frozen) VALUES
             ('primer',1,1,0,'create',1,'published','store.primer','dreamer',3,'store','{}'),
             ('primer',1,2,1,'update',2,'sending','store.primer','dreamer',3,'store','{\"answer\":\"Edited answer\"}'),
             ('primer',1,3,2,'delete',3,'pending','store.primer','dreamer',3,'store','{}');",
    ).unwrap();
    db(&f.backup)
        .execute_batch(
            "INSERT INTO primers(id,project_path,question,answer,created_at,updated_at)
         VALUES (10,'pj-restore','Which?','Unrelated backup answer',8,8);",
        )
        .unwrap();
    let (context, _) = f.finish();
    context.with_connection(|db| {
        let rows: Vec<String> = db.prepare(
            "SELECT json_array(p.id,r.local_id,r.revision,r.seq,o.local_id,o.change,o.state,o.base_revision,o.epoch,o.sender,json(o.frozen))
             FROM primers p JOIN replica_ids r USING(global_id)
             JOIN replica_outbox o ON o.kind='primer' AND o.local_id=p.id
             WHERE p.global_id='store.primer'",
        ).unwrap().query_map([], |r| r.get(0)).unwrap().collect::<Result<_, _>>().unwrap();
        assert_eq!(rows, [r#"[11,11,1,7,11,"update","sending",1,3,"store",{"answer":"Edited answer"}]"#]);
        assert!(db.query_row("SELECT NOT EXISTS(SELECT 1 FROM replica_outbox WHERE kind='primer' AND local_id=12)", [], |r| r.get::<_, bool>(0)).unwrap());
    });
}

fn kept_tables(f: &Fixture) -> BTreeMap<String, Vec<Vec<Value>>> {
    let context = db(&f.backup);
    let sessions = Connection::open(f.backup.join("sessions.db")).unwrap();
    let mut result = BTreeMap::new();
    for name in [
        "compartments",
        "notes",
        "primers",
        "memories",
        "memory_successor_links",
        "memory_conflict_links",
        "replica_ids",
        "replica_outbox",
        "session_moved_numbers",
        "session_agent",
        "session_projects",
        "chat_storage_names",
        "mc_import_records",
        "mc_import_origins",
        "mc_import_replies",
        "context_store_meta",
    ] {
        result.insert(name.to_owned(), table(&context, name));
    }
    let mut tables = crate::store::session_tables(&sessions).unwrap();
    tables.push("state_texts".into());
    for name in tables {
        result.insert(name.clone(), table(&sessions, &name));
    }
    result
}

#[test]
fn kept_chat_retains_the_applied_head_summaries_notes_and_drop_state() {
    let f = Fixture::new();
    seed(&f);
    let key = SessionRef::new("runner", HARNESS, "chat-local");
    let (context, store) = f.finish();
    let restored = store
        .load(&key)
        .expect("the runner can load its saved state");
    assert_eq!(
        serde_json::to_value(restored).unwrap(),
        serde_json::to_value(state()).unwrap()
    );
    context.with_connection(|db| {
        let summary: String = db
            .query_row(
                "SELECT content FROM compartments WHERE session_id = 'chat-local'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(summary, "The old chat summary.");
        let note: String = db
            .query_row(
                "SELECT content FROM notes WHERE session_id = 'chat-local'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(note, "A chat note");
    });
    store.with_connection_for_restore(|db| {
        assert_eq!(
            table(db, "state_texts").len(),
            1,
            "both chats refer to the applied long text"
        );
        assert_eq!(
            table(db, "view_decisions"),
            [vec![
                Value::Text("runner".into()),
                Value::Text(HARNESS.into()),
                Value::Text("chat-local".into()),
                73.into(),
                1.into(),
                Value::Text("{}".into()),
            ]]
        );
    });
}

#[test]
fn quick_chat_without_context_is_kept_but_a_chat_in_either_backup_store_wins() {
    let f = Fixture::new();
    let old = Store::open(&f.undo.join("sessions.db")).unwrap();
    let backup = Store::open(&f.backup.join("sessions.db")).unwrap();
    let quick = SessionRef::new("runner", HARNESS, "session-only");
    let has_context = SessionRef::new("runner", HARNESS, "exists-in-mc-db");
    let has_session = SessionRef::new("runner", HARNESS, "exists-in-sessions-db");
    for key in [&quick, &has_context, &has_session] {
        old.save(key, &state()).unwrap();
    }
    backup.save(&has_session, &Durable::default()).unwrap();
    summary(&db(&f.backup), &has_context.session, 1);
    summary(&db(&f.undo), &has_session.session, 1);
    drop((old, backup));
    let (context, store) = f.finish();
    assert_eq!(store.load(&quick).unwrap().newest_applied, 73);
    assert!(store.load(&has_context).is_none());
    assert_eq!(store.load(&has_session).unwrap().newest_applied, 0);
    context.with_connection(|db| {
        assert!(!db
            .prepare("SELECT 1 FROM compartments WHERE session_id=?1")
            .unwrap()
            .exists([&has_session.session])
            .unwrap());
    });
}

#[test]
fn carried_waiting_wrapup_is_stopped_without_changing_the_applied_view() {
    let f = Fixture::new();
    let old = Store::open(&f.undo.join("sessions.db")).unwrap();
    let key = SessionRef::new("runner", HARNESS, "waits");
    let mut before = state();
    before.wrapup_target = Some(crate::session::wrapup::Target {
        until: 11,
        last_mid: "message-11".into(),
        switch: false,
        host: false,
    });
    before.wrapup_retry = Some(Default::default());
    old.save(&key, &before).unwrap();
    drop(old);
    let (_, store) = f.finish();
    let after = store.load(&key).unwrap();
    assert!(after.wrapup_target.is_none());
    assert!(after.wrapup_retry.is_none());
    assert_eq!(after.baseline, before.baseline);
    assert_eq!(after.newest_applied, before.newest_applied);
}

#[test]
fn kept_second_turn_facts_wait_without_a_move_reservation_or_an_old_send() {
    let f = Fixture::new();
    let source = db(&f.undo);
    source.execute_batch(
        "INSERT INTO memory_publications(publication_id,project_path,source_session_id,commit_order,committed_at)
            VALUES ('local-pub','pj-restore','facts-only',1,20);
         INSERT INTO memory_stage_attempts(stage_key,project_path,publication_id,run_attempt,stage,
              session_id,harness,child_session_id,carrier,state,request_json,started_at)
            VALUES ('first-turn','pj-restore','local-pub',1,'turn_one','facts-only','pi','child','runner','published','{}',1);
         INSERT INTO memory_pending_facts(project_path,publication_id,fact_index,category,content,
              anchor_known,state,fact_attempts,reserved_stage_key,mapping_json)
            VALUES ('pj-restore','local-pub',0,'Decisions','Old in-flight fact',1,'in_flight',1,'old-second-turn','{}'),
                   ('pj-restore','local-pub',1,'Decisions','Old waiting fact',1,'retryable',0,NULL,'{}');",
    ).unwrap();
    drop(source);
    let (context, _) = f.finish();
    let facts = context.with_connection(|db| {
        let mut query = db
            .prepare(
                "SELECT state, reserved_stage_key FROM memory_pending_facts ORDER BY fact_index",
            )
            .unwrap();
        query
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
            })
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
    });
    assert_eq!(
        facts,
        [("retryable".into(), None), ("retryable".into(), None)]
    );
}

#[test]
fn kept_chat_cannot_change_a_memory_that_inherited_its_old_number() {
    let f = Fixture::new();
    seed(&f);
    let (context, _) = f.finish();
    context.with_connection(|db| {
        crate::memory_profile::visibility::install_sql(db).unwrap();
        let writer = crate::memory_writes::Writer {
            harness: HARNESS,
            session: "chat-local",
            project: PROJECT,
            authority: None,
            line: None,
        };
        let answer = crate::memory_tool::run(
            db,
            &writer,
            &json!({"action":"update","ids":[1],"content":"Wrong row"}),
        );
        assert!(
            answer.is_err(),
            "the two meanings must not be silently conflated: {answer:?}"
        );
        let content: String = db
            .query_row("SELECT content FROM memories WHERE id=1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(content, "Unrelated backup memory");
    });
}

#[test]
fn kept_memories_and_notes_take_backup_duplicates_and_remap_other_rows() {
    let f = Fixture::new();
    seed(&f);
    let (context, _) = f.finish();
    context.with_connection(|db| {
        let local: (i64, String, String, String, i64, i64, i64, i64, i64) = db.query_row(
            "SELECT id,level,owner_id,category,importance,first_seen_at,created_at,updated_at,overrides_memory_id
             FROM memories WHERE content='Old local memory'", [], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?,r.get(5)?,r.get(6)?,r.get(7)?,r.get(8)?)),
        ).unwrap();
        assert!(local.0 > 7);
        assert_eq!((local.1.as_str(), local.2.as_str(), local.3.as_str(), local.4, local.5, local.6, local.7, local.8),
            ("project", PROJECT, "swe:architecture", 65, 1, 2, 30, 7));
        assert_eq!(table(db, "memory_successor_links"), [vec![7.into(), local.0.into(), Value::Text("restore-test".into())]]);
        let duplicate = |table, text| db.query_row(&format!("SELECT count(*), max(updated_at) FROM {table} WHERE content=?1"), [text], |r| Ok((r.get::<_, i64>(0)?,r.get::<_, i64>(1)?))).unwrap();
        assert_eq!(duplicate("memories", "Common memory"), (1, 70));
        assert_eq!(duplicate("notes", "Common project note"), (1, 25));
        assert_eq!(duplicate("notes", "Local project note"), (1, 8));
        assert_eq!(table(db, "primers").len(), 1);
    });
}

#[test]
fn kept_chat_retains_its_owner_storage_name_and_import_bookkeeping() {
    let f = Fixture::new();
    seed(&f);
    // What a cut import had begun at the runner can't be gone on with here.
    db(&f.undo)
        .execute(
            "INSERT INTO mc_import_records(source_harness,source_session,destination_harness,destination_session,state)
             VALUES ('pi','import-cut','pi','chat-local','in_progress')",
            [],
        )
        .unwrap();
    let (context, _) = f.finish();
    context.with_connection(|db| {
        let agent: String = db.query_row("SELECT agent_id FROM session_agent WHERE session='chat-local'", [], |r| r.get(0)).unwrap();
        assert_eq!(agent, "fon_alder");
        let storage: (String, String) = db.query_row("SELECT storage_harness,storage_session_id FROM chat_storage_names WHERE session_id='chat-local'", [], |r| Ok((r.get(0)?,r.get(1)?))).unwrap();
        assert_eq!(storage, ("opencode2".into(), "chat-before-switch".into()));
        let import: String = db.query_row("SELECT state FROM mc_import_records WHERE source_session='import-original'", [], |r| r.get(0)).unwrap();
        assert_eq!(import, "done");
        let imports: i64 = db.query_row("SELECT count(*) FROM mc_import_records", [], |r| r.get(0)).unwrap();
        assert_eq!(imports, 1);
        let origin: String = db.query_row("SELECT m.content FROM mc_import_origins o JOIN memories m ON m.id=CAST(o.destination_key AS INTEGER) WHERE o.source_key='old:memory'", [], |r| r.get(0)).unwrap();
        assert_eq!(origin, "Old local memory");
    });
}

#[test]
fn approved_undo_deletions_omit_closed_chats_and_claimed_rows_without_replaying_work() {
    let f = Fixture::new();
    seed(&f);
    name_test_agents(&f);
    db(&f.undo).execute_batch(
        r#"INSERT INTO retire_chats(session,agent_id,state,state_at) VALUES ('chat-local','fon_alder','deleting',1);
           INSERT INTO project_removal_groups(removal_id,computer,group_id,scope,state,next_item,work_json) VALUES
             ('removal','old','memories_local','this_computer','deleting',1,'[{"kind":"memories","id":3},{"kind":"memories","id":1}]'),
             ('removal','old','notes','this_computer','deleting',0,'[{"kind":"notes","id":3}]');"#,
    ).unwrap();
    let (context, store) = f.finish();
    assert!(store
        .load(&SessionRef::new("runner", HARNESS, "chat-local"))
        .is_none());
    assert!(store
        .load(&SessionRef::new("runner", HARNESS, "elm-chat"))
        .is_some());
    context.with_connection(|db| {
        let absent = |sql| !db.prepare(sql).unwrap().exists([]).unwrap();
        assert!(absent(
            "SELECT 1 FROM memories WHERE content IN ('Old local memory','Alder''s memory')"
        ));
        assert!(!absent(
            "SELECT 1 FROM memories WHERE content='Workspace memory'"
        ));
        assert!(absent(
            "SELECT 1 FROM notes WHERE content='Local project note'"
        ));
        assert!(absent("SELECT 1 FROM retire_chats"));
        assert!(absent("SELECT 1 FROM project_removal_groups"));
    });
}

#[test]
fn approved_backup_deletions_prevent_undo_from_bringing_back_the_closed_chat() {
    let f = Fixture::new();
    seed(&f);
    db(&f.backup)
        .execute(
            "INSERT INTO project_removal_chats VALUES ('finished','backup','chat-local','done')",
            [],
        )
        .unwrap();
    let (context, store) = f.finish();
    assert!(store
        .load(&SessionRef::new("runner", HARNESS, "chat-local"))
        .is_none());
    assert!(store
        .load(&SessionRef::new("runner", HARNESS, "quick"))
        .is_some());
    context.with_connection(|db| {
        assert!(!db
            .prepare("SELECT 1 FROM compartments WHERE session_id='chat-local'")
            .unwrap()
            .exists([])
            .unwrap());
        assert_eq!(
            table(db, "project_removal_chats"),
            [vec![
                Value::Text("finished".into()),
                Value::Text("backup".into()),
                Value::Text("chat-local".into()),
                Value::Text("done".into())
            ]]
        );
    });
}

/// The rows of `sessions` without the number for the next reminder, and those
/// numbers.
fn split_reminder_numbers(rows: &[Vec<Value>]) -> (Vec<Vec<Value>>, Vec<u64>) {
    let mut numbers = Vec::new();
    let rows = rows
        .iter()
        .map(|row| {
            row.iter()
                .map(|value| {
                    let Value::Text(text) = value else {
                        return value.clone();
                    };
                    let Some((start, rest)) = text.split_once("\"reminder_counter\":") else {
                        return value.clone();
                    };
                    let (number, end) = rest.split_once(',').unwrap();
                    numbers.push(number.parse().unwrap());
                    Value::Text(format!("{start}{end}"))
                })
                .collect()
        })
        .collect();
    assert!(!numbers.is_empty());
    (rows, numbers)
}

#[test]
fn kept_rows_match_exactly_after_a_cut_between_each_pair_of_commits() {
    let original = Fixture::new();
    seed(&original);
    drop(original.finish());
    let expected = kept_tables(&original);
    for boundary in [
        Kept::List,
        Kept::Memories,
        Kept::ProjectNotes,
        Kept::ContextChat(0),
        Kept::SessionChat(0),
        Kept::ContextChat(1),
        Kept::SessionChat(1),
        Kept::Done,
    ] {
        let f = Fixture::new();
        seed(&f);
        let cut = std::panic::catch_unwind(|| {
            let _ = f.open(&BTreeSet::new(), |reached| {
                if reached == Boundary::Kept(boundary) {
                    std::panic::panic_any(boundary);
                }
            });
        })
        .unwrap_err();
        assert_eq!(cut.downcast_ref::<Kept>(), Some(&boundary));
        assert!(matches!(
            Restored::status(&f.backup).unwrap(),
            RestoredStatus::Pending { progress: Some(_) }
        ));
        drop(f.finish());
        let actual = kept_tables(&f);
        assert_eq!(
            actual.keys().collect::<Vec<_>>(),
            expected.keys().collect::<Vec<_>>()
        );
        for (name, rows) in &expected {
            let actual = &actual[name];
            if name == "sessions" {
                // The repeated start may raise the number for the next
                // reminder of a chat that was already carried over.
                let ((actual, now), (rows, before)) =
                    (split_reminder_numbers(actual), split_reminder_numbers(rows));
                assert_eq!(actual, rows, "table {name}, cut at {boundary:?}");
                assert!(
                    now.iter().zip(&before).all(|(now, before)| now >= before),
                    "{now:?} after {before:?}, cut at {boundary:?}"
                );
            } else {
                assert_eq!(actual, rows, "table {name}, cut at {boundary:?}");
            }
        }
    }
}

fn name_test_agents(f: &Fixture) {
    let old = db(&f.undo);
    memory(&old, 4, ("agent", "fon_alder"), "Alder's memory", 30);
    memory(&old, 5, ("agent", "fon_elm"), "Elm's memory", 30);
    old.execute_batch(
        "INSERT INTO memory_observations (content, session_id, agent_id, created_at)
           VALUES ('seen by fon_alder', 'chat-local', 'fon_alder', 5), ('seen by fon_elm', 'elm-chat', 'fon_elm', 5);",
    )
    .unwrap();
    old.execute(
        "INSERT INTO session_agent VALUES ('runner','pi','elm-chat','fon_elm','head',1)",
        [],
    )
    .unwrap();
    Store::open(&f.undo.join("sessions.db"))
        .unwrap()
        .save(&SessionRef::new("runner", HARNESS, "elm-chat"), &state())
        .unwrap();
}

#[tokio::test(start_paused = true)]
async fn keeps_every_other_fonso_and_all_when_run_did_not_answer_running() {
    use cortexkit_restore::plan::{LostHere, Plan, PlanModule};
    use cortexkit_restore::run::restore_document_sha256;
    use cortexkit_restore::What;
    let mut plan = Plan::default();
    plan.backup.commit_hash = "a".repeat(64);
    plan.modules.push(PlanModule {
        module: "entorhinal".into(),
        lost_here: vec![LostHere::from_all(What::FONSOS, vec!["fon_alder".into()], None).unwrap()],
        ..Default::default()
    });
    let digest = restore_document_sha256(&plan.canonical_bytes().unwrap());
    let response = |state| {
        json!({
            "op": "restore.run", "state": state, "run": "rr_fixture", "plan": plan,
            "plan_sha256": digest, "step": {"module": crate::MODULE_ID, "phase": "start"}
        })
    };
    let handoff = Handoff::new(crate::MODULE_ID, vec![]).with_restore_run("rr_fixture");
    let ask = |answer: serde_json::Value| {
        super::run::ask(&handoff, crate::MODULE_ID, move |run, limit| {
            assert_eq!(run, "rr_fixture");
            assert_eq!(limit, std::time::Duration::from_secs(10));
            std::future::ready(Ok::<_, &'static str>(Ok(answer.clone())))
        })
    };
    let mut no_ids = response("running");
    no_ids["plan"]["modules"][0]["lost_here"][0] = json!({
        "what":"fonsos", "count":201, "ids_sha256":"a".repeat(64)
    });
    let mut other_run = response("running");
    other_run["run"] = json!("rr_other");
    let mut other_step = response("running");
    other_step["step"]["phase"] = json!("place");
    for (lost, alder_kept) in [
        (ask(response("running")).await, false),
        (ask(other_run).await, true),
        (ask(other_step).await, true),
        (ask(response("stopped")).await, true),
        (ask(response("expired")).await, true),
        (ask(no_ids).await, true),
        (
            super::run::ask(&handoff, crate::MODULE_ID, |_, _| {
                std::future::pending::<Result<super::run::Answer, &'static str>>()
            })
            .await,
            true,
        ),
        (
            super::run::ask(&handoff, crate::MODULE_ID, |_, _| {
                std::future::ready(Ok::<_, &'static str>(Err("run_unknown".to_owned())))
            })
            .await,
            true,
        ),
    ] {
        let f = Fixture::new();
        seed(&f);
        name_test_agents(&f);
        let (context, store) = f.open(&lost.unwrap(), |_| ()).unwrap();
        assert_eq!(
            store
                .load(&SessionRef::new("runner", HARNESS, "chat-local"))
                .is_some(),
            alder_kept
        );
        for chat in ["elm-chat", "quick"] {
            assert!(store
                .load(&SessionRef::new("runner", HARNESS, chat))
                .is_some());
        }
        context.with_connection(|db| {
            let agent = |id| {
                db.prepare("SELECT 1 FROM memories WHERE level='agent' AND owner_id=?1")
                    .unwrap()
                    .exists([id])
                    .unwrap()
            };
            assert_eq!(agent("fon_alder"), alder_kept);
            assert!(agent("fon_elm"));
            let seen: String = db
                .query_row(
                    "SELECT group_concat(content) FROM (SELECT content FROM memory_observations ORDER BY content)",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(seen.contains("fon_alder"), alder_kept, "{seen}");
            assert!(seen.contains("fon_elm"), "{seen}");
        });
    }
}

/// The person confirmed the backup of one computer. A folder of another one is
/// refused before a store is opened, on an empty computer (without an undo
/// folder) as well.
#[tokio::test]
async fn a_backup_of_another_computer_than_the_confirmed_one_is_refused() {
    use cortexkit_restore::folder::Computer;
    use cortexkit_restore::plan::Plan;
    use cortexkit_restore::run::restore_document_sha256;
    let computer = |id: &str| {
        serde_json::from_value::<Computer>(json!({"machine_id": id, "name": "Study"})).unwrap()
    };
    for (from, confirmed, here, with_undo, taken) in [
        (Some("m-study"), Some("m-study"), false, true, true),
        (Some("m-study"), Some("m-study"), false, false, true),
        (None, None, false, true, true),
        (Some("m-kitchen"), Some("m-study"), false, true, false),
        (Some("m-kitchen"), Some("m-study"), false, false, false),
        (None, Some("m-study"), false, true, false),
        (Some("m-study"), None, false, true, false),
        (Some("m-study"), Some("m-study"), true, true, false),
    ] {
        let case = format!("{from:?} {confirmed:?} {here} {with_undo}");
        let f = Fixture::new();
        seed(&f);
        let mut handoff =
            Handoff::new(crate::MODULE_ID, vec![]).with_restore_run("rr_keep_fixture");
        if with_undo {
            handoff = handoff.with_undo(f.undo.to_str().unwrap());
        }
        if let Some(from) = from {
            handoff = handoff.with_computer(computer(from));
        }
        Restored::write(&f.backup, &handoff, NOW as u64).unwrap();

        let mut plan = Plan::default();
        plan.this_computer = here;
        plan.lost = confirmed
            .map(|id| serde_json::from_value(json!({"machine_id": id, "name": "Study"})).unwrap());
        plan.backup.commit_hash = "a".repeat(64);
        let answer = json!({
            "op": "restore.run", "state": "running", "run": "rr_keep_fixture", "plan": plan,
            "plan_sha256": restore_document_sha256(&plan.canonical_bytes().unwrap()),
            "step": {"module": crate::MODULE_ID, "phase": "start"}
        });
        let context = f.backup.join("mc.db");
        let pending = super::super::pending(&context, crate::MODULE_ID)
            .unwrap()
            .unwrap();
        let answer = super::run::ask(pending.handoff(), crate::MODULE_ID, |_, _| {
            std::future::ready(Ok::<_, &'static str>(Ok(answer.clone())))
        })
        .await;
        let before = files(&f.backup);
        let opened = pending.finish(&context, answer, || false);
        assert_eq!(opened.is_ok(), taken, "{case}");
        if taken {
            continue;
        }
        let error = opened.err().unwrap();
        assert!(
            error.to_string().contains("folder_unreadable"),
            "{case}: {error}"
        );
        assert!(
            matches!(
                Restored::status(&f.backup).unwrap(),
                RestoredStatus::Refused { code } if code == "folder_unreadable"
            ),
            "{case}"
        );
        let mut after = files(&f.backup);
        after.remove(cortexkit_restore::folder::REFUSED_NAME);
        assert_eq!(after, before, "{case}: the stores stay as they were");
        // The next start doesn't try again.
        assert!(super::super::pending(&context, crate::MODULE_ID).is_err());
    }
}

fn files(folder: &Path) -> BTreeMap<String, Vec<u8>> {
    fs::read_dir(folder)
        .unwrap()
        .map(|file| {
            let path = file.unwrap().path();
            (
                path.file_name().unwrap().to_string_lossy().into_owned(),
                fs::read(&path).unwrap(),
            )
        })
        .collect()
}

#[test]
fn undo_bytes_do_not_change_for_an_old_context_and_committed_session_wal() {
    let f = Fixture::new();
    let old_path = f.undo.join("mc.db");
    fs::remove_file(&old_path).unwrap();
    let mut old = db(&f.undo);
    old.execute_batch(&crate::context_db::FRESH_SCHEMA.replace(":applied_at", "0"))
        .unwrap();
    crate::context_migrations::upgrade_through(
        &mut old,
        i64::from(crate::context_db::PLUGIN_SCHEMA_VERSION),
        106,
    )
    .unwrap();
    memory(&old, 1, ("project", PROJECT), "Old-schema memory", 30);
    drop(old);
    let store = Store::open(&f.undo.join("sessions.db")).unwrap();
    store
        .with_connection_for_restore(|db| {
            db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0")
        })
        .unwrap();
    let key = SessionRef::new("runner", HARNESS, "wal-chat");
    store.save(&key, &state()).unwrap();
    store
        .with_connection_for_restore(|db| {
            db.set_db_config(
                rusqlite::config::DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE,
                true,
            )
        })
        .unwrap();
    drop(store);
    let before = files(&f.undo);
    assert!(before.contains_key("sessions.db-wal"));
    let (context, restored) = f
        .open(&BTreeSet::new(), |boundary| {
            if boundary != Boundary::Kept(Kept::List) {
                return;
            }
            let file = f.undo.join("sessions.db");
            let linked = fs::read_dir(&f.backup)
                .unwrap()
                .filter_map(|entry| {
                    let candidate = entry.unwrap().path().join("sessions.db");
                    candidate.is_file().then_some(candidate)
                })
                .any(|candidate| crate::storage_paths::same_store_file(&file, &candidate).unwrap());
            assert!(linked, "a current WAL store should not copy its main file");
        })
        .unwrap();
    assert_eq!(files(&f.undo), before);
    assert!(restored.load(&key).is_some());
    context.with_connection(|conn| {
        assert!(conn
            .prepare("SELECT 1 FROM memories WHERE content='Old-schema memory'")
            .unwrap()
            .exists([])
            .unwrap())
    });
}

#[test]
fn unreadable_undo_context_blocks_session_carry_without_ownership() {
    let f = Fixture::new();
    seed(&f);
    fs::write(f.undo.join("mc.db"), b"not SQLite").unwrap();
    let before = files(&f.undo);
    let (_, store) = f.finish();
    assert!(store
        .load(&SessionRef::new("runner", HARNESS, "chat-local"))
        .is_none());
    assert_eq!(files(&f.undo), before);
}

/// Only a store in an older format is copied as a whole. When the disk has no
/// room for that, `ck` puts the old files back and names the reason.
#[test]
fn a_restore_without_room_for_an_older_store_is_refused_before_it_copies() {
    let f = Fixture::new();
    seed(&f);
    Connection::open(f.undo.join("sessions.db"))
        .unwrap()
        .pragma_update(None, "user_version", crate::store::SCHEMA_VERSION - 1)
        .unwrap();
    let before = files(&f.undo);
    super::space::FREE.set(Some(1_000));
    let error = f.open(&BTreeSet::new(), |_| ()).err();
    super::space::FREE.set(None);
    let error = error.expect("there is no room for a copy");
    assert!(error.contains("no_room"), "{error}");
    let refused = fs::read_to_string(f.backup.join("restored-refused.json")).unwrap();
    let refused: serde_json::Value = serde_json::from_str(&refused).unwrap();
    assert_eq!(refused["code"], "no_room");
    assert_eq!(refused["values"]["free_bytes"], 1_000);
    assert!(
        refused["values"]["needs_bytes"].as_u64() > Some(1_000),
        "{refused}"
    );
    assert_eq!(files(&f.undo), before);
    assert!(fs::read_dir(&f.backup).unwrap().all(|entry| {
        let name = entry.unwrap().file_name();
        !name.to_string_lossy().starts_with(super::space::PREFIX)
    }));
}

/// A computer that broke down leaves damaged files with their logs beside
/// them. That must not keep the backup from coming back.
#[test]
fn damaged_undo_stores_with_a_log_beside_them_do_not_stop_the_restore() {
    for damaged in ["mc.db", "sessions.db"] {
        let f = Fixture::new();
        seed(&f);
        fs::write(f.undo.join(damaged), vec![b'x'; 8192]).unwrap();
        fs::write(f.undo.join(format!("{damaged}-wal")), b"half a log").unwrap();
        let before = files(&f.undo);
        let (context, store) = f.finish();
        let kept: i64 = context.with_connection(|db| {
            db.query_row(
                "SELECT count(*) FROM compartments WHERE session_id = 'chat-local'",
                [],
                |row| row.get(0),
            )
            .unwrap()
        });
        assert_eq!(kept, i64::from(damaged == "sessions.db"), "{damaged}");
        assert!(
            store
                .load(&SessionRef::new("runner", HARNESS, "chat-local"))
                .is_none(),
            "{damaged}"
        );
        assert_eq!(files(&f.undo), before, "{damaged}");
    }
}

#[test]
fn missing_undo_folder_refuses_before_opening_either_store() {
    let f = Fixture::new();
    fs::remove_dir_all(&f.undo).unwrap();
    let before = files(&f.backup);
    let error = f
        .open(&BTreeSet::new(), |_| panic!("a store was opened"))
        .err()
        .expect("an absent undo folder must refuse");
    assert!(error.contains(crate::causes::KEPT_NOT_WRITTEN), "{error}");
    let mut after = files(&f.backup);
    let refused = after.remove("restored-refused.json").unwrap();
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&refused).unwrap(),
        json!({"code": "kept_not_written", "causes": [{"code": "kept_not_written", "group": "disk"}]}),
    );
    assert_eq!(after, before);
}

/// The backup knows that this shared memory was deleted, on whichever
/// computer that was.
#[test]
fn a_kept_project_with_only_own_chats_stays_on_this_computer() {
    use crate::personal::projects;

    let f = Fixture::new();
    let mark = |conn: &Connection, project: &str| {
        conn.execute(
            "INSERT INTO context_store_meta(key, value) VALUES (?1, 'unmanaged')",
            [format!("{}{project}", projects::PREFIX)],
        )
        .unwrap();
    };
    let backup = db(&f.backup);
    mark(&backup, "pj-known-to-both");
    let undo = db(&f.undo);
    for project in ["pj-own", "pj-known-to-both"] {
        mark(&undo, project);
    }
    memory(&undo, 1, ("project", "pj-own"), "Only for me", 5);
    memory(&undo, 2, ("project", PROJECT), "For my other computers", 5);
    drop((backup, undo));

    let (context, _) = f.finish();
    context.with_connection(|conn| {
        assert!(projects::held(conn, "pj-own").unwrap());
        // Until the registry answers, nobody may take the project for a personal one.
        assert!(!projects::unmanaged(conn, "pj-own"));
        assert!(projects::unmanaged(conn, "pj-known-to-both"));
        assert!(!projects::held(conn, PROJECT).unwrap());
    });
}

#[test]
fn a_memory_that_the_backup_knows_as_deleted_stays_deleted() {
    let f = Fixture::new();
    seed(&f);
    db(&f.undo)
        .execute("UPDATE memories SET global_id = 'abc-1' WHERE id = 1", [])
        .unwrap();
    db(&f.backup)
        .execute(
            "INSERT INTO replica_ids (kind, global_id, deleted_at) VALUES ('memory', 'abc-1', 5)",
            [],
        )
        .unwrap();
    let (context, _store) = f.finish();
    context.with_connection(|db| {
        let texts: Vec<String> = db
            .prepare("SELECT content FROM memories ORDER BY content")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(
            texts,
            [
                "Common memory",
                "Unrelated backup memory",
                "Workspace memory"
            ]
        );
    });
}

/// The service can stop the module at any moment of a long restore. That says
/// nothing against the backup, so the next start goes on with it.
#[test]
fn a_stopped_restore_is_not_refused_and_goes_on_at_the_next_start() {
    let mut chats = BTreeSet::new();
    // Enumerate stop checks from the same starting state. A resumed run
    // skips finished chats, so its check count cannot locate the next cut.
    for stops in 0..50 {
        let f = Fixture::new();
        seed(&f);
        let asked = std::cell::Cell::new(0);
        let pending = crate::restore::pending(&f.backup.join("mc.db"), crate::MODULE_ID)
            .unwrap()
            .expect("the restore is still open");
        let finished = pending.finish(&f.backup.join("mc.db"), Ok(BTreeSet::new()), || {
            asked.set(asked.get() + 1);
            asked.get() > stops
        });
        match finished {
            Ok(_) => {
                assert_eq!(chats, BTreeSet::from([0, 1, 2]));
                return;
            }
            Err(error) => assert!(
                error.to_string().contains("the next start can continue"),
                "{error}"
            ),
        }
        assert!(matches!(
            Restored::status(&f.backup).unwrap(),
            RestoredStatus::Pending { .. }
        ));
        chats.insert(
            Connection::open(f.backup.join("sessions.db"))
                .unwrap()
                .query_row("SELECT count(*) FROM sessions", [], |row| {
                    row.get::<_, i64>(0)
                })
                .unwrap(),
        );
        let (_, store) = f.finish();
        for chat in ["chat-local", "quick"] {
            assert!(store
                .load(&SessionRef::new("runner", HARNESS, chat))
                .is_some());
        }
    }
    panic!("the restore never ends");
}

/// Taking the backup itself for the previous stores would copy it into itself.
#[test]
fn a_backup_that_names_itself_as_the_previous_stores_is_refused_untouched() {
    let f = Fixture::new();
    seed(&f);
    Restored::write(
        &f.backup,
        &Handoff::new(crate::MODULE_ID, vec![])
            .with_restore_run("rr_keep_fixture")
            .with_undo(f.backup.to_str().unwrap()),
        NOW as u64,
    )
    .unwrap();
    let stores = || {
        let mut all = files(&f.backup);
        all.retain(|name, _| name.contains(".db"));
        all
    };
    let before = stores();
    let error = f
        .open(&BTreeSet::new(), |_| panic!("opened a store"))
        .err()
        .unwrap();
    assert!(error.contains("overlap"), "{error}");
    assert_eq!(stores(), before);
    assert_eq!(
        Restored::status(&f.backup).unwrap(),
        RestoredStatus::Refused {
            code: "kept_not_written".into()
        }
    );
}

/// Overwrite the first page of `table`, as a damaged disk would.
fn damage(path: &Path, table: &str) {
    use std::io::{Seek, SeekFrom, Write};
    let (page, size): (i64, i64) = Connection::open(path)
        .unwrap()
        .query_row(
            "SELECT rootpage, (SELECT page_size FROM pragma_page_size) FROM sqlite_schema WHERE name = ?1",
            [table],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    let mut file = fs::OpenOptions::new().write(true).open(path).unwrap();
    file.seek(SeekFrom::Start(((page - 1) * size) as u64))
        .unwrap();
    file.write_all(&vec![0xff; size as usize]).unwrap();
}

/// The search index is made anew, so damage there costs nothing. Damaged
/// memories would stop the copy in the middle, so that store is left out.
#[test]
fn only_damage_in_what_is_copied_leaves_an_undo_store_out() {
    for (table, kept) in [
        ("message_history_fts_data", 1),
        ("dream_task_runs", 1),
        ("dream_schedules", 1),
        ("git_commits", 1),
        ("tags", 1),
        ("memories", 0),
    ] {
        let f = Fixture::new();
        seed(&f);
        damage(&f.undo.join("mc.db"), table);
        let here =
            super::super::here::rows(Ok(&f.undo.join("mc.db")), Ok(&f.undo.join("sessions.db")));
        assert_eq!(
            here.iter()
                .any(|row| row.what.as_str() == cortexkit_restore::What::UNREADABLE),
            kept == 0,
            "{table}"
        );
        let (context, store) = f.finish();
        context.with_connection(|db| {
            let summaries: i64 = db
                .query_row(
                    "SELECT count(*) FROM compartments WHERE session_id = 'chat-local'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(summaries, kept, "{table}");
        });
        assert_eq!(
            store
                .load(&SessionRef::new("runner", HARNESS, "chat-local"))
                .is_some(),
            kept != 0,
            "{table}"
        );
    }
}

#[test]
fn damaged_chats_are_reported_and_only_their_saved_state_stays_out() {
    let f = Fixture::new();
    seed(&f);
    let (context, sessions) = (f.undo.join("mc.db"), f.undo.join("sessions.db"));
    let unreadable = || {
        super::super::here::rows(Ok(&context), Ok(&sessions))
            .iter()
            .filter(|row| row.what.as_str() == cortexkit_restore::What::UNREADABLE)
            .count()
    };
    assert_eq!(unreadable(), 0);
    damage(&sessions, "sessions");
    assert_eq!(unreadable(), 1);
    let (context, store) = f.finish();
    assert!(store
        .load(&SessionRef::new("runner", HARNESS, "chat-local"))
        .is_none());
    let summaries: i64 = context.with_connection(|db| {
        db.query_row(
            "SELECT count(*) FROM compartments WHERE session_id = 'chat-local'",
            [],
            |row| row.get(0),
        )
        .unwrap()
    });
    assert_eq!(summaries, 1);
}

/// An upgrade adds a column at the end, and a new store has it where its
/// table was written down.
#[test]
fn rows_are_copied_by_the_names_of_their_columns() {
    let f = Fixture::new();
    seed(&f);
    Connection::open(f.undo.join("sessions.db"))
        .unwrap()
        .execute_batch(
            "CREATE TABLE other (state TEXT NOT NULL, session TEXT NOT NULL, harness TEXT NOT NULL,
                 runner TEXT NOT NULL, PRIMARY KEY (runner, harness, session));
             INSERT INTO other SELECT state, session, harness, runner FROM sessions;
             DROP TABLE sessions; ALTER TABLE other RENAME TO sessions;",
        )
        .unwrap();
    db(&f.undo)
        .execute_batch(
            "CREATE TABLE other (first_seen_at INTEGER, role TEXT, agent_id TEXT, session TEXT, harness TEXT, runner TEXT);
             INSERT INTO other SELECT first_seen_at, role, agent_id, session, harness, runner FROM session_agent;
             DROP TABLE session_agent; ALTER TABLE other RENAME TO session_agent;",
        )
        .unwrap();
    let (context, store) = f.finish();
    let kept = store
        .load(&SessionRef::new("runner", HARNESS, "chat-local"))
        .unwrap();
    assert_eq!(kept.version, state().version);
    context.with_connection(|db| {
        let agent: String = db
            .query_row(
                "SELECT agent_id FROM session_agent WHERE harness = 'pi' AND session = 'chat-local'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(agent, "fon_alder");
    });
}

#[test]
fn a_keep_write_failure_refuses_and_the_next_start_opens_nothing() {
    let f = Fixture::new();
    seed(&f);
    db(&f.backup)
        .execute_batch(
            "CREATE TRIGGER deny_carried_summary BEFORE INSERT ON compartments
         BEGIN SELECT RAISE(ABORT, 'cannot write carried summary'); END;",
        )
        .unwrap();
    let error = f.open(&BTreeSet::new(), |_| ()).err().unwrap();
    assert!(error.contains("cannot write carried summary"), "{error}");
    assert_eq!(
        Restored::status(&f.backup).unwrap(),
        RestoredStatus::Refused {
            code: "kept_not_written".into()
        }
    );
    db(&f.backup)
        .execute("DROP TRIGGER deny_carried_summary", [])
        .unwrap();
    let before = files(&f.backup);
    let error = f
        .open(&BTreeSet::new(), |_| {
            panic!("a refusal must not open either store")
        })
        .err()
        .unwrap();
    assert!(error.contains("kept_not_written"));
    assert_eq!(files(&f.backup), before);
}

#[test]
#[ignore = "measures the cost of a seeded restore on the build host"]
fn measure_keeping_1000_chats_20_summaries_and_5000_memories() {
    let f = Fixture::new();
    let mut old = db(&f.undo);
    let tx = old.transaction().unwrap();
    for id in 1..=5_000 {
        memory(
            &tx,
            id,
            ("project", &format!("pj-{}", id % 100)),
            &format!("Memory {id}"),
            30,
        );
    }
    let store = Store::open(&f.undo.join("sessions.db")).unwrap();
    for id in 0..1_000 {
        let session = format!("chat-{id}");
        for sequence in 1..=20 {
            summary(&tx, &session, sequence);
        }
        tx.execute("INSERT INTO session_projects(session_id,harness,project_path,updated_at) VALUES (?1,?2,?3,1)", params![session,HARNESS,format!("pj-{}",id % 100)]).unwrap();
        store
            .save(&SessionRef::new("runner", HARNESS, session), &state())
            .unwrap();
    }
    tx.commit().unwrap();
    drop((old, store));
    let started = std::time::Instant::now();
    let (db, sessions) = f.finish();
    eprintln!(
        "Keeping 1,000 chats with 20 summaries each, and 5,000 memories in 100 projects: {:?}",
        started.elapsed()
    );
    db.with_connection(|db| {
        for (table, expected) in [("compartments", 20_000), ("memories", 5_000)] {
            assert_eq!(
                db.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r
                    .get::<_, i64>(0))
                    .unwrap(),
                expected
            );
        }
    });
    assert_eq!(
        sessions.with_connection_for_restore(|db| db
            .query_row("SELECT count(*) FROM sessions", [], |r| r.get::<_, i64>(0))
            .unwrap()),
        1_000
    );
}
