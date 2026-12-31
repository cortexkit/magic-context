use std::fs;
use std::path::{Path, PathBuf};

use cortexkit_restore::answer::codes;
use cortexkit_restore::folder::{
    FolderEntry, Handoff, Restored, RestoredStatus, REFUSED_NAME, RESTORED_NAME,
};
use cortexkit_role_compaction::read::SessionRef;
use rusqlite::{params, Connection};
use serde_json::{json, Value};

use super::startup::{open_at, Boundary};
use crate::causes::STORE_UNREADABLE;
use crate::context_db::ContextDb;
use crate::store::{Durable, Store};

const NOW: i64 = 1_798_286_430_000;
const MODULE: &str = crate::MODULE_ID;

#[test]
fn restored_open_app_moves_become_switched_in_the_startup_transaction() {
    for state in ["running", "ready", "failed"] {
        let f = Fixture::new();
        let conn = crate::retire::metadata::test_guard::open(f.context()).unwrap();
        conn.execute("INSERT INTO app_moves (move_id,state,step,apps,after_switch,old_store,created_at_ms,updated_at_ms)
                      VALUES ('open',?1,'projects','[]',0,'{}',1,1),('finished','given_up','removing','[]',0,'{}',1,1)", [state]).unwrap();
        let status = |id| {
            conn.query_row(
                "SELECT state,updated_at_ms FROM app_moves WHERE move_id=?1",
                [id],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
            )
            .unwrap()
        };
        conn.execute_batch("CREATE TRIGGER stop_takeover BEFORE INSERT ON context_store_meta
            WHEN new.key LIKE 'restore:document:%' BEGIN SELECT RAISE(ABORT,'rehearsed interruption'); END;").unwrap();
        {
            let db = ContextDb::open(&f.context()).unwrap();
            assert!(
                super::dreams::take_over(&db, "restore:document:synthetic", NOW, || None).is_err()
            );
        }
        assert_eq!(status("open"), (state.into(), 1));
        conn.execute_batch("DROP TRIGGER stop_takeover").unwrap();
        f.handoff();
        let _stores = f
            .start(NOW, |boundary| {
                if boundary == Boundary::ContextTakenOver {
                    assert_eq!(status("open"), ("switched".into(), NOW));
                }
            })
            .unwrap();
        assert_eq!(status("open"), ("switched".into(), NOW));
        assert_eq!(status("finished"), ("given_up".into(), 1));
    }
}

pub(super) struct Fixture(tempfile::TempDir);

impl Fixture {
    pub(super) fn new() -> Self {
        let fixture = Self(tempfile::tempdir().unwrap());
        drop(ContextDb::create_for_tests(&fixture.context()).unwrap());
        drop(Store::open(&fixture.sessions()).unwrap());
        fixture
    }

    pub(super) fn dir(&self) -> &Path {
        self.0.path()
    }

    pub(super) fn context(&self) -> PathBuf {
        self.dir().join("mc.db")
    }

    pub(super) fn sessions(&self) -> PathBuf {
        self.dir().join("sessions.db")
    }

    fn marker(&self) -> PathBuf {
        self.dir().join(RESTORED_NAME)
    }

    fn handoff(&self) {
        // A restore made by hand uses the digest of the bytes, not a run id.
        Restored::write(self.dir(), &Handoff::new(MODULE, vec![]), 1).unwrap();
    }

    fn start(&self, now: i64, at: impl Fn(Boundary)) -> Result<(ContextDb, Store), String> {
        open_at(&self.context(), || Ok(self.sessions()), MODULE, || now, at)
    }

    fn refused(&self, expected: &str) {
        assert_eq!(
            Restored::status(self.dir()).unwrap(),
            RestoredStatus::Refused {
                code: expected.to_owned()
            }
        );
        assert!(self.marker().exists());
        // Only this module's list says what its own codes mean.
        let own = [STORE_UNREADABLE, "kept_not_written", "fonso_not_made_here"];
        let refused: serde_json::Value = serde_json::from_slice(
            &std::fs::read(self.dir().join(cortexkit_restore::folder::REFUSED_NAME)).unwrap(),
        )
        .unwrap();
        let causes = own
            .contains(&expected)
            .then(|| serde_json::json!([{"code": expected, "group": "disk"}]));
        assert_eq!(refused.get("causes"), causes.as_ref(), "{refused}");
    }
}

#[test]
fn preflight_refusals_leave_both_stores_and_the_marker_byte_for_byte() {
    for (error, expected) in [
        ("format", codes::FOLDER_UNREADABLE),
        ("module", codes::OTHER_MODULE),
        ("malformed", codes::FOLDER_UNREADABLE),
        ("mc.db", codes::UPDATE_REQUIRED),
        ("sessions.db", codes::UPDATE_REQUIRED),
        ("newer context without formats", codes::UPDATE_REQUIRED),
        ("newer sessions without formats", codes::UPDATE_REQUIRED),
        ("corrupt context", STORE_UNREADABLE),
        ("corrupt sessions", STORE_UNREADABLE),
        ("missing context", STORE_UNREADABLE),
        ("missing sessions", STORE_UNREADABLE),
    ] {
        let f = Fixture::new();
        let mut entry = FolderEntry::new("magic-context/store", "store");
        match error {
            "mc.db" => {
                entry.formats.insert(
                    error.into(),
                    u64::from(crate::context_db::SCHEMA_VERSION) + 1,
                );
            }
            "sessions.db" => {
                entry
                    .formats
                    .insert(error.into(), u64::from(crate::store::SCHEMA_VERSION) + 1);
            }
            "newer context without formats" => {
                Connection::open(f.context())
                    .unwrap()
                    .execute(
                        "UPDATE schema_migrations SET version = ?1 WHERE version = ?2",
                        [
                            crate::context_db::SCHEMA_VERSION + 1,
                            crate::context_db::SCHEMA_VERSION,
                        ],
                    )
                    .unwrap();
            }
            "newer sessions without formats" => Connection::open(f.sessions())
                .unwrap()
                .pragma_update(None, "user_version", crate::store::SCHEMA_VERSION + 1)
                .unwrap(),
            "corrupt context" => fs::write(f.context(), b"not SQLite").unwrap(),
            "corrupt sessions" => {
                old_context(&f);
                fs::write(f.sessions(), b"not SQLite").unwrap();
            }
            "missing context" => fs::remove_file(f.context()).unwrap(),
            "missing sessions" => fs::remove_file(f.sessions()).unwrap(),
            _ => (),
        }
        let module = if error == "module" { "other" } else { MODULE };
        Restored::write(f.dir(), &Handoff::new(module, vec![entry]), 1).unwrap();
        if error == "format" {
            let text = fs::read_to_string(f.marker()).unwrap();
            fs::write(
                f.marker(),
                text.replace("engram-restore/v1", "engram-restore/v2"),
            )
            .unwrap();
        } else if error == "malformed" {
            fs::write(f.marker(), b"{").unwrap();
        }
        let paths = [f.context(), f.sessions(), f.marker()];
        // A store that is missing must not be there afterwards, either.
        let before = paths.each_ref().map(|path| fs::read(path).ok());
        assert!(f
            .start(NOW, |_| panic!("refused {error} opened the stores"))
            .is_err());
        f.refused(expected);
        assert_eq!(
            paths.each_ref().map(|path| fs::read(path).ok()),
            before,
            "{error}"
        );
        for path in &paths[..2] {
            for suffix in ["-wal", "-shm"] {
                assert!(!super::read_only::sidecar(path, suffix).exists());
            }
        }
    }
}

#[test]
fn damaged_restored_store_returns_typed_damage_after_marking_the_refusal() {
    use mc_db::startup_error::{Sign, StartupError, StoreFile};

    for store in [StoreFile::Context, StoreFile::Sessions] {
        let f = Fixture::new();
        fs::write(f.dir().join(store.name()), b"not SQLite").unwrap();
        let entry = FolderEntry::new("magic-context/store", "store");
        Restored::write(f.dir(), &Handoff::new(MODULE, vec![entry]), 1).unwrap();
        let result = super::startup::finish_at(
            Restored::take(f.dir()).unwrap().unwrap(),
            &f.context(),
            || Ok(f.sessions()),
            || NOW,
            |_| panic!("a damaged restore was opened for writing"),
            || false,
            &Default::default(),
        );
        assert!(
            matches!(result, Err(StartupError::Damaged(damage, _)) if damage.store == store && damage.sign == Sign::Sqlite(rusqlite::ffi::SQLITE_NOTADB))
        );
        f.refused(STORE_UNREADABLE);
    }
}

#[tokio::test]
async fn a_log_from_before_the_start_is_kept_until_the_start_has_succeeded() {
    use rusqlite::config::DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE as KEEPS;

    for found in [false, true] {
        let f = Fixture::new();
        if found {
            for (store, change) in [
                (
                    f.context(),
                    "INSERT INTO schema_migrations_meta (key, value) VALUES ('k', 'v')",
                ),
                (
                    f.sessions(),
                    "INSERT INTO sessions (runner, harness, session, state) VALUES ('r', 'h', 's', '{}')",
                ),
            ] {
                let live = f.dir().join("live.db");
                fs::copy(&store, &live).unwrap();
                let conn = Connection::open(&live).unwrap();
                conn.execute_batch(&format!("PRAGMA journal_mode=WAL; {change}"))
                    .unwrap();
                fs::copy(&live, &store).unwrap();
                fs::copy(
                    f.dir().join("live.db-wal"),
                    super::read_only::sidecar(&store, "-wal"),
                )
                .unwrap();
            }
        }
        let (db, store) = f.start(NOW, |_| ()).unwrap();
        let keeps = |db: &ContextDb, store: &Store| {
            [
                db.with_connection(|conn| conn.db_config(KEEPS)).unwrap(),
                store
                    .with_connection_for_restore(|conn| conn.db_config(KEEPS))
                    .unwrap(),
            ]
        };
        assert_eq!(keeps(&db, &store), [found; 2]);
        let module = crate::module::Module::with_journal_for_start(
            crate::transport::SubcRunnerClient::new(
                f.dir().join("unused-connection.json"),
                std::sync::Arc::new(crate::child_scopes::ChildScopes::new(MODULE)),
            ),
            crate::pass::Settings::default(),
            db,
            store,
            std::sync::Arc::new(crate::agent_data::Journal::in_memory()),
            false,
        )
        .unwrap();
        assert_eq!(
            keeps(module.store_db().unwrap(), &module.serving_store().unwrap()),
            [false; 2],
            "a module that serves must merge its log when it stops"
        );
    }
}

fn save_chat(f: &Fixture) {
    Connection::open(f.sessions())
        .unwrap()
        .execute(
            "INSERT INTO sessions (runner, harness, session, state) VALUES ('r', 'h', 's', '{}')",
            [],
        )
        .unwrap();
}

#[test]
fn an_empty_context_store_is_damage_once_a_chat_was_saved() {
    let f = Fixture::new();
    save_chat(&f);
    fs::write(f.context(), b"").unwrap();
    let sessions = fs::read(f.sessions()).unwrap();
    for _ in 0..2 {
        let error = f.start(NOW, |_| ()).err().unwrap();
        assert_eq!(error, "mc.db: the file is empty");
        assert!(fs::read(f.context()).unwrap().is_empty());
        assert_eq!(fs::read(f.sessions()).unwrap(), sessions);
    }
}

#[test]
fn an_empty_context_store_without_a_chat_is_a_first_start_again() {
    for sessions in [Some(&b""[..]), None] {
        let f = Fixture::new();
        fs::write(f.context(), b"").unwrap();
        match sessions {
            Some(bytes) => fs::write(f.sessions(), bytes).unwrap(),
            None => fs::remove_file(f.sessions()).unwrap(),
        }
        let (db, _store) = f.start(NOW, |_| ()).unwrap();
        db.with_connection(|conn| {
            assert_eq!(
                crate::context_db::live_schema_version(conn).unwrap(),
                i64::from(crate::context_db::SCHEMA_VERSION)
            );
        });
    }
}

#[test]
fn an_empty_sessions_store_beside_summaries_is_named_in_the_log() {
    for summaries in [false, true] {
        let f = Fixture::new();
        if summaries {
            crate::retire::metadata::test_guard::open(f.context())
                .unwrap()
                .execute(
                    "INSERT INTO compartments (session_id, sequence, start_message, end_message, title, content, created_at)
                     VALUES ('s', 1, 1, 2, 'A title', 'A summary', 1)",
                    [],
                )
                .unwrap();
        }
        fs::write(f.sessions(), b"").unwrap();
        let (started, log) = crate::test_log::logged(|| f.start(NOW, |_| ()));
        started.unwrap();
        assert_eq!(log.contains("sessions.db was empty"), summaries, "{log}");
        let (again, log) = crate::test_log::logged(|| f.start(NOW, |_| ()));
        again.unwrap();
        assert!(!log.contains("sessions.db was empty"), "{log}");
    }
}

fn seed_night(conn: &Connection) {
    conn.execute_batch(
        r#"INSERT INTO dream_schedules (level, owner_id, task, schedule, next_due_at) VALUES
             ('project', 'p', 'due', '0 * * * *', 1),
             ('project', 'p', 'running', '0 * * * *', 2),
             ('project', 'p', 'future', '0 * * * *', 1900000000000),
             ('project', 'p', 'disabled', '', NULL);
         INSERT INTO dream_schedules (level, owner_id, task, schedule, next_due_at, last_status) VALUES
             ('project', 'p', 'waiting', '0 * * * *', 1798286490000, 'waiting');
         INSERT INTO dream_locks (level, owner_id, task, holder, acquired_at, expires_at)
             VALUES ('project', 'p', 'running', 'the other computer', 1, 1900000000000);
         INSERT INTO dream_task_runs (level, owner_id, task, kind, profile, started_at, input_tokens, batches_json)
             VALUES ('project', 'p', 'running', 'classify-memories', 'swe', 1, 21,
              '[{"scheduled_run":{"schedule":"0 * * * *","due_at":2,"holder":"the other computer"}},{"model":"test"}]');
         INSERT INTO dream_task_runs (level, owner_id, task, kind, profile, started_at, ended_at, outcome, batches_json)
             VALUES ('project', 'p', 'resumes', 'classify-memories', 'swe', 1, 5, 'interrupted',
              '[{"scheduled_run":{"schedule":"0 * * * *","due_at":2,"resume_at":1798286490000,"disposition":"resume"}}]');"#,
    ).unwrap();
}

fn seed_chat(store: &Store, name: &str, wrapup: bool) -> SessionRef {
    use crate::app_read::summarizer::{Saved, Wrapup};
    use crate::session::wrapup::Target;
    let key = SessionRef::new("runner", "opencode2", name);
    let mut state = Durable {
        version: 44,
        ..Default::default()
    };
    if wrapup {
        state.wrapup_target = Some(Target {
            until: 11,
            last_mid: "m10".into(),
            switch: false,
            host: false,
        });
        state.wrapup_retry = Some(Default::default());
        state.summarizer_status = Some(Saved {
            wrapup: Some(Wrapup::new(1, 1, 10)),
            ..Default::default()
        });
    }
    store.save(&key, &state).unwrap();
    key
}

fn seed(f: &Fixture) {
    seed_night(&Connection::open(f.context()).unwrap());
    let store = Store::open(&f.sessions()).unwrap();
    seed_chat(&store, "waits", true);
    seed_chat(&store, "sleeps", false);
    f.handoff();
}

fn dump(conn: &Connection, sql: &str) -> Vec<String> {
    conn.prepare(sql)
        .unwrap()
        .query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

fn taken_over_rows(f: &Fixture) -> Vec<Vec<String>> {
    let context = Connection::open(f.context()).unwrap();
    let sessions = Connection::open(f.sessions()).unwrap();
    vec![
        dump(&context, "SELECT json_array(task, next_due_at,last_status,last_error) FROM dream_schedules ORDER BY task"),
        dump(&context, "SELECT json_array(id,ended_at,outcome,error,input_tokens,batches_json) FROM dream_task_runs ORDER BY id"),
        dump(&context, "SELECT holder FROM dream_locks ORDER BY holder"),
        dump(&context, "SELECT json_array(key,value) FROM context_store_meta ORDER BY key"),
        dump(&sessions, "SELECT state FROM sessions ORDER BY session"),
    ]
}

#[test]
fn an_old_done_receipt_sets_the_reminder_floor_without_taking_over_the_night_again() {
    let f = Fixture::new();
    let run = Handoff::new(MODULE, vec![]).with_restore_run("rr_legacy_receipt");
    let context = Connection::open(f.context()).unwrap();
    // The older process finished its takeover and served work before the same
    // handoff was presented again. The new schedules, lock and run must stay.
    seed_night(&context);
    context.execute(
        "INSERT INTO context_store_meta(key,value) VALUES ('restore:run:rr_legacy_receipt','done'), (?1,?2)",
        params![mc_db::restored_notices::SINCE, NOW.to_string()],
    ).unwrap();
    drop(context);
    let store = Store::open(&f.sessions()).unwrap();
    let chat = seed_chat(&store, "needs-a-reminder", false);
    drop(store);
    let before = taken_over_rows(&f);

    Restored::write(f.dir(), &run, 1).unwrap();
    let (db, store) = f.start(NOW + 7_200_000, |_| ()).unwrap();

    let after = taken_over_rows(&f);
    assert_eq!(after[0], before[0], "the schedules must not move again");
    assert_eq!(
        after[1], before[1],
        "a running task must not be closed again"
    );
    assert_eq!(
        after[2], before[2],
        "a live process's lock must not be removed"
    );
    assert_eq!(store.load(&chat).unwrap().reminder_counter, NOW as u64);
    let receipt: String = db
        .with_connection(|conn| {
            conn.query_row(
                "SELECT value FROM context_store_meta WHERE key = 'restore:run:rr_legacy_receipt'",
                [],
                |row| row.get(0),
            )
        })
        .unwrap();
    assert_eq!(receipt, NOW.to_string());
}

#[test]
fn restart_after_each_restore_boundary_matches_an_uninterrupted_takeover() {
    let reference = Fixture::new();
    seed(&reference);
    drop(reference.start(NOW, |_| ()).unwrap());
    let expected = taken_over_rows(&reference);
    for boundary in [
        Boundary::ContextOpened,
        Boundary::StoresOpened,
        Boundary::ContextTakenOver,
        Boundary::SessionsTakenOver,
        Boundary::BackupMovesSettled,
        Boundary::BaselinesRecorded,
        Boundary::ReleasesRecorded,
    ] {
        let f = Fixture::new();
        seed(&f);
        let cut = std::panic::catch_unwind(|| {
            let _ = f.start(NOW, |reached| {
                if boundary == reached {
                    std::panic::panic_any(boundary);
                }
            });
        })
        .unwrap_err();
        assert_eq!(cut.downcast_ref::<Boundary>(), Some(&boundary));
        let progress = match Restored::status(f.dir()).unwrap() {
            RestoredStatus::Pending { progress } => progress,
            other => panic!("cut at {boundary:?} reported {other:?}"),
        };
        assert_eq!(
            progress.is_some(),
            matches!(
                boundary,
                Boundary::ContextTakenOver
                    | Boundary::SessionsTakenOver
                    | Boundary::BackupMovesSettled
                    | Boundary::BaselinesRecorded
                    | Boundary::ReleasesRecorded
            )
        );
        drop(f.start(NOW, |_| ()).unwrap());
        assert_eq!(
            Restored::status(f.dir()).unwrap(),
            RestoredStatus::TakenOver
        );
        assert_eq!(taken_over_rows(&f), expected, "cut at {boundary:?}");
    }
}

#[test]
fn a_bad_backup_row_gets_no_baseline_and_an_ordinary_restart_writes_nothing() {
    let f = Fixture::new();
    let db = crate::sqlite_checkpoint::open_context(&f.context(), Default::default()).unwrap();
    db.execute_batch(
        "INSERT INTO compartments(session_id,sequence,start_message,end_message,start_message_id,end_message_id,title,content,p1,importance,created_at,harness)
         VALUES ('good',1,1,2,'a','b','a title','a summary','short',60,1,'pi'),
                ('unreadable',1,1,2,'a','b','a title','a summary',x'fe',60,1,'pi');"
    ).unwrap();
    drop(db);
    f.handoff();
    let (context, store) = f.start(NOW, |_| ()).unwrap();
    context.with_connection(|db| {
        use crate::agent_data::restored_baseline::read;
        assert!(read(db, "pi", "good")
            .unwrap()
            .unwrap()
            .starts_with("project-neutral-v1:"));
        assert_eq!(read(db, "pi", "unreadable").unwrap(), None);
    });
    drop((context, store));
    // The usual session-store open writes its user_version pragma even when
    // no restore is pending. Compare its rows and the take-over metadata.
    let rows = taken_over_rows(&f);
    let paths = [f.context(), crate::agent_data::journal::path(&f.context())];
    let before = paths.each_ref().map(|path| fs::read(path).ok());
    drop(
        f.start(NOW + 100, |_| panic!("a finished restore ran again"))
            .unwrap(),
    );
    assert_eq!(paths.each_ref().map(|path| fs::read(path).ok()), before);
    assert_eq!(taken_over_rows(&f), rows);
}

#[test]
#[ignore = "synthetic restore timing; run explicitly"]
fn measure_takeover_of_1500_restored_chats() {
    let f = Fixture::new();
    let mut db = crate::sqlite_checkpoint::open_context(&f.context(), Default::default()).unwrap();
    let tx = db.transaction().unwrap();
    {
        let mut insert = tx.prepare(
            "INSERT INTO compartments(session_id,sequence,start_message,end_message,start_message_id,end_message_id,title,content,p1,importance,created_at,harness)
             VALUES (?1,?2,?3,?4,?5,?6,'A synthetic summary',?7,'Short summary',60,1,'pi')"
        ).unwrap();
        let body = "A synthetic summary used to measure a restored chat. ".repeat(12);
        for chat in 0..1500 {
            let name = format!("invented-{chat}");
            for sequence in 1..=if chat < 20 { 2000 } else { 1 } {
                insert
                    .execute(params![
                        name,
                        sequence,
                        sequence * 10,
                        sequence * 10 + 9,
                        format!("a{sequence}"),
                        format!("b{sequence}"),
                        body
                    ])
                    .unwrap();
            }
        }
    }
    tx.commit().unwrap();
    drop(db);
    f.handoff();
    let started = std::time::Instant::now();
    let (context, _) = f.start(NOW, |_| ()).unwrap();
    let elapsed = started.elapsed();
    context.with_connection(|db| {
        assert_eq!(
            db.query_row(
                "SELECT count(*) FROM context_store_meta WHERE key LIKE 'restored_baseline:%'",
                [],
                |row| row.get::<_, i64>(0)
            )
            .unwrap(),
            1500
        );
    });
    eprintln!("take-over of 1500 chats / 41480 summaries: {elapsed:?}");
}

#[test]
fn a_second_start_does_not_skip_the_cron_slot_chosen_by_the_first_start() {
    let f = Fixture::new();
    seed(&f);
    let cut = std::panic::catch_unwind(|| {
        f.start(NOW, |reached| {
            if reached == Boundary::ContextTakenOver {
                std::panic::panic_any(reached);
            }
        })
    });
    assert!(cut.is_err());
    let before = taken_over_rows(&f);
    drop(f.start(NOW + 7_200_000, |_| ()).unwrap());
    let after = taken_over_rows(&f);
    assert_eq!(after[..3], before[..3]);
    assert!(before[3].iter().all(|row| after[3].contains(row)));
}

fn old_context(f: &Fixture) {
    // Build the old store from the base schema rather than just relabeling
    // a current store that already has the tables the migrations would add.
    let version = 106;
    fs::remove_file(f.context()).unwrap();
    let mut conn =
        crate::sqlite_checkpoint::open_context(&f.context(), Default::default()).unwrap();
    conn.execute_batch(&crate::context_db::FRESH_SCHEMA.replace(":applied_at", "0"))
        .unwrap();
    crate::context_migrations::upgrade_through(
        &mut conn,
        i64::from(crate::context_db::PLUGIN_SCHEMA_VERSION),
        version,
    )
    .unwrap();
    assert!(conn.prepare("SELECT * FROM dream_schedules").is_err());
}

#[test]
fn restore_upgrades_an_old_store_before_writing_either_takeover() {
    let f = Fixture::new();
    old_context(&f);
    Connection::open(f.sessions())
        .unwrap()
        .pragma_update(None, "user_version", 7)
        .unwrap();
    f.handoff();
    let (db, _store) = f
        .start(NOW, |step| {
            if matches!(step, Boundary::ContextOpened | Boundary::StoresOpened) {
                assert!(matches!(
                    Restored::status(f.dir()).unwrap(),
                    RestoredStatus::Pending { progress: Some(_) }
                ));
            }
        })
        .unwrap();
    assert_eq!(
        db.with_connection(|db| crate::context_db::live_schema_version(db).unwrap()),
        i64::from(crate::context_db::SCHEMA_VERSION)
    );
    assert_eq!(
        Restored::status(f.dir()).unwrap(),
        RestoredStatus::TakenOver
    );
}

#[test]
fn a_refusal_that_cannot_be_read_still_stops_the_start() {
    let f = Fixture::new();
    seed(&f);
    fs::write(f.dir().join(REFUSED_NAME), b"{").unwrap();
    let paths = [f.context(), f.sessions(), f.marker()];
    let before = paths.each_ref().map(|path| fs::read(path).unwrap());
    assert!(f
        .start(NOW, |_| panic!("opened the stores behind a refusal"))
        .is_err());
    assert_eq!(paths.each_ref().map(|path| fs::read(path).unwrap()), before);
    assert_eq!(fs::read(f.dir().join(REFUSED_NAME)).unwrap(), b"{");
}

#[test]
fn a_run_keeps_its_receipt_and_distinct_manual_documents_get_their_own() {
    let f = Fixture::new();
    seed(&f);
    let run = Handoff::new(MODULE, vec![]).with_restore_run("rr_same_run");
    Restored::write(f.dir(), &run, 1).unwrap();
    drop(f.start(NOW, |_| ()).unwrap());
    let expected = taken_over_rows(&f);
    Restored::write(f.dir(), &run, 2).unwrap();
    drop(f.start(NOW + 7_200_000, |_| ()).unwrap());
    assert_eq!(taken_over_rows(&f), expected);

    let by_hand = Handoff::new(MODULE, vec![]);
    Restored::write(f.dir(), &by_hand, 3).unwrap();
    drop(f.start(NOW + 7_200_000, |_| ()).unwrap());
    let after_first = taken_over_rows(&f);
    assert_ne!(after_first[0], expected[0]);
    Restored::write(f.dir(), &by_hand, 4).unwrap();
    drop(f.start(NOW + 14_400_000, |_| ()).unwrap());
    assert_ne!(taken_over_rows(&f)[0], after_first[0]);
}

#[test]
fn a_failed_takeover_stays_refused_on_the_next_start_even_if_the_fault_is_gone() {
    let f = Fixture::new();
    seed(&f);
    Connection::open(f.sessions())
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER refuse_wrapups BEFORE UPDATE ON sessions
           BEGIN SELECT RAISE(ABORT, 'sessions cannot be written'); END;",
        )
        .unwrap();
    let marker = fs::read(f.marker()).unwrap();
    assert!(f
        .start(NOW, |boundary| assert_ne!(
            boundary,
            Boundary::SessionsTakenOver
        ))
        .is_err());
    f.refused(STORE_UNREADABLE);
    assert_eq!(fs::read(f.marker()).unwrap(), marker);

    // The failed transaction could succeed now, but this process is no
    // longer free to retry: CortexKit needs to put the old state back.
    Connection::open(f.sessions())
        .unwrap()
        .execute_batch("DROP TRIGGER refuse_wrapups")
        .unwrap();
    let paths = [
        f.context(),
        f.sessions(),
        f.marker(),
        f.dir().join(REFUSED_NAME),
    ];
    let before = paths.each_ref().map(|path| fs::read(path).unwrap());
    let error = open_at(
        &f.context(),
        || panic!("a refused restore tried to resolve the session store"),
        MODULE,
        || NOW + 7_200_000,
        |_| panic!("a refused restore tried to open a store"),
    )
    .err()
    .expect("a refused restore cannot serve");
    assert!(error.contains(STORE_UNREADABLE), "{error}");
    f.refused(STORE_UNREADABLE);
    assert_eq!(paths.each_ref().map(|path| fs::read(path).unwrap()), before);
    assert_eq!(Store::saved_wrapups(&f.sessions()).unwrap().len(), 1);
}

#[test]
fn a_refusal_is_honored_even_without_a_handoff_document() {
    let f = Fixture::new();
    f.handoff();
    Restored::take(f.dir())
        .unwrap()
        .unwrap()
        .refuse(codes::UPDATE_REQUIRED)
        .unwrap();
    fs::remove_file(f.marker()).unwrap();
    let error = f
        .start(NOW, |_| panic!("a refused restore opened the stores"))
        .err()
        .expect("the refusal alone stops startup");
    assert!(error.contains(codes::UPDATE_REQUIRED), "{error}");
    assert!(!f.marker().exists());
}

#[test]
fn due_and_interrupted_nights_use_the_next_cron_slot_but_other_schedules_stay() {
    let f = Fixture::new();
    seed(&f);
    let (db, _store) = f.start(NOW, |_| ()).unwrap();
    db.with_connection(|conn| {
        assert!(crate::dreamer::store::due(conn, NOW + 120_000)
            .unwrap()
            .is_empty());
        let next = crate::dreamer::cron::next_due("0 * * * *", NOW).unwrap();
        let at_next = crate::dreamer::store::due(conn, next).unwrap();
        assert_eq!(
            at_next.into_iter().map(|row| row.task).collect::<Vec<_>>(),
            ["due", "running", "waiting"]
        );
        // The restart had saved a time for this run, a minute from now.
        assert_eq!(
            dump(
                conn,
                "SELECT json_array(ended_at, json_extract(batches_json,'$[0].scheduled_run.disposition'),
                    json_extract(batches_json,'$[0].scheduled_run.resume_at'))
                 FROM dream_task_runs WHERE task='resumes'",
            ),
            [r#"[5,"not_resumable",null]"#]
        );
        let journal = dump(
            conn,
            "SELECT json_array(outcome,ended_at,error,input_tokens,
                json_extract(batches_json,'$[0].scheduled_run.disposition'),
                json_extract(batches_json,'$[1].model')) FROM dream_task_runs WHERE task='running'",
        );
        assert_eq!(
            serde_json::from_str::<Value>(&journal[0]).unwrap(),
            json!([
                "interrupted",
                NOW,
                "Interrupted when this computer restored a backup.",
                21,
                "not_resumable",
                "test",
            ])
        );
        let future: i64 = conn
            .query_row(
                "SELECT next_due_at FROM dream_schedules WHERE task='future'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(future, 1_900_000_000_000);
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM dream_locks", [], |row| row
                .get::<_, i64>(0))
                .unwrap(),
            0
        );
        let off: Option<i64> = conn
            .query_row(
                "SELECT next_due_at FROM dream_schedules WHERE task='disabled'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(off, None);
    });
}

#[test]
fn a_nightly_answer_interrupted_by_restore_is_not_due_before_the_next_slot() {
    let f = Fixture::new();
    seed(&f);
    let (db, _store) = f.start(NOW, |_| ()).unwrap();
    let slot = crate::dreamer::cron::next_due("0 * * * *", NOW).unwrap();
    db.with_connection(|conn| -> rusqlite::Result<()> {
        let run: (String, i64, String) = conn.query_row(
            "SELECT outcome, ended_at, json_extract(batches_json, '$[0].scheduled_run.disposition')
             FROM dream_task_runs WHERE task = 'running'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        assert_eq!(run, ("interrupted".into(), NOW, "not_resumable".into()));
        assert!(!crate::dreamer::store::due(conn, slot - 1)?
            .iter()
            .any(|due| due.task == "running"));
        assert!(crate::dreamer::store::due(conn, slot)?
            .iter()
            .any(|due| due.task == "running"));
        Ok(())
    })
    .unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_restored_wrapup_does_not_start_but_the_same_wrapup_on_ordinary_start_does() {
    use crate::app_read::summarizer::Projection;
    use std::sync::Arc;
    let key = SessionRef::new("runner", "opencode2", "waits");
    for restored in [false, true] {
        let f = Fixture::new();
        seed(&f);
        if !restored {
            fs::remove_file(f.marker()).unwrap();
        }
        let (db, store) = f.start(NOW, |_| ()).unwrap();
        if restored {
            let saved = store.load(&key).unwrap();
            assert!(saved.wrapup_target.is_none());
            assert!(saved.wrapup_retry.is_none());
            let projection = Projection {
                saved: saved.summarizer_status.unwrap(),
                ..Default::default()
            };
            let answer = projection.row(NOW);
            assert_eq!(answer["summarizer"]["wrapup"]["ended"], "stopped");
            assert_eq!(answer["summarizer"]["wrapup"]["reason"], "backup_restored");
        }
        let client = crate::transport::SubcRunnerClient::new(
            f.dir().join("not-a-daemon"),
            Arc::new(crate::child_scopes::ChildScopes::new(MODULE)),
        );
        let module = crate::module::Module::new(
            client,
            crate::pass::Settings::default(),
            Some(db),
            Some(store),
        );
        module.resume_saved_wrapups().await;
        assert_eq!(module.has_worker(&key.harness, &key.session), !restored);
        assert!(!module.has_worker(&key.harness, "sleeps"));
    }
}

#[test]
fn a_restored_chat_never_names_a_new_reminder_like_an_old_one() {
    let first_start = NOW as u64;
    let chats = [
        ("reminded", 7),
        ("first-came-later", 0),
        // It went on after an earlier restore.
        ("restored-before", first_start + 5),
    ];
    let key = |chat| SessionRef::new("runner", "opencode2", chat);
    let counters = |restored: bool| {
        let f = Fixture::new();
        seed(&f);
        let store = Store::open(&f.sessions()).unwrap();
        for (chat, reminder_counter) in chats {
            let state = Durable {
                version: 44,
                reminder_counter,
                ..Default::default()
            };
            store.save(&key(chat), &state).unwrap();
        }
        drop(store);
        if !restored {
            fs::remove_file(f.marker()).unwrap();
        }
        let (_, store) = f.start(NOW, |_| ()).unwrap();
        chats.map(|(chat, _)| store.load(&key(chat)).unwrap().reminder_counter)
    };
    assert_eq!(counters(false), chats.map(|(_, counter)| counter));
    // The backup can lack a reminder 8, and the other chat's first one, that
    // the runner has already seen.
    assert_eq!(counters(true), [first_start, first_start, first_start + 5]);
}

#[test]
fn the_reminder_floor_stays_above_the_previous_stores_highest_counter() {
    let f = Fixture::new();
    let undo = Fixture::new();
    let key = SessionRef::new("runner", "opencode2", "already-restored-once");
    let old_max = i64::MAX as u64 + 100;
    let other = SessionRef::new("runner", "opencode2", "another-restored-chat");
    for (path, chat, reminder_counter) in
        [(f.sessions(), &key, 7), (undo.sessions(), &other, old_max)]
    {
        let store = Store::open(&path).unwrap();
        store
            .save(
                chat,
                &Durable {
                    version: 44,
                    reminder_counter,
                    ..Default::default()
                },
            )
            .unwrap();
    }
    Restored::write(
        f.dir(),
        &Handoff::new(MODULE, vec![])
            .with_restore_run("rr_counter")
            .with_undo(undo.dir().to_str().unwrap()),
        NOW as u64,
    )
    .unwrap();
    let cut = std::panic::catch_unwind(|| {
        let _ = f.start(NOW, |reached| {
            if reached == Boundary::SessionsTakenOver {
                std::panic::panic_any(reached);
            }
        });
    })
    .unwrap_err();
    assert_eq!(
        cut.downcast_ref::<Boundary>(),
        Some(&Boundary::SessionsTakenOver)
    );
    let restored = Store::open(&f.sessions()).unwrap();
    assert_eq!(restored.load(&key).unwrap().reminder_counter, old_max + 1);
    drop(restored);
    let previous = Store::open(&undo.sessions()).unwrap();
    let mut previous_chat = previous.load(&other).unwrap();
    previous_chat.reminder_counter += 200;
    previous.save(&other, &previous_chat).unwrap();
    drop(previous);
    let (_, store) = f.start(NOW + 1000, |_| ()).unwrap();
    assert_eq!(store.load(&key).unwrap().reminder_counter, old_max + 1);
}

#[test]
fn the_reminder_high_water_reads_every_chat_and_keeps_unsigned_precision() {
    let f = Fixture::new();
    let store = Store::open(&f.sessions()).unwrap();
    let highest = i64::MAX as u64 + 101;
    for (chat, reminder_counter) in [("a", 8), ("b", highest), ("c", highest - 1), ("d", 900)] {
        store
            .save(
                &SessionRef::new("runner", "opencode2", chat),
                &Durable {
                    version: 44,
                    reminder_counter,
                    ..Default::default()
                },
            )
            .unwrap();
    }

    assert_eq!(
        store
            .with_connection_for_restore(|conn| super::wrapups::reminder_high_water(conn))
            .unwrap(),
        Some(highest)
    );
}

#[test]
fn a_waiting_wrapup_without_saved_progress_still_records_why_it_stopped() {
    let f = Fixture::new();
    let store = Store::open(&f.sessions()).unwrap();
    let key = seed_chat(&store, "old-wrapup", true);
    let mut old = store.load(&key).unwrap();
    old.summarizer_status = None;
    store.save(&key, &old).unwrap();
    drop(store);
    f.handoff();
    let (_, store) = f.start(NOW, |_| ()).unwrap();
    let saved = store.load(&key).unwrap();
    let projection = crate::app_read::summarizer::Projection {
        saved: saved.summarizer_status.unwrap(),
        ..Default::default()
    };
    assert_eq!(
        projection.row(NOW)["summarizer"]["wrapup"]["reason"],
        "backup_restored"
    );
}

/// It ended before the backup, for a reason of its own.
#[test]
fn a_wrapup_that_had_stopped_before_the_backup_keeps_its_state() {
    let f = Fixture::new();
    let store = Store::open(&f.sessions()).unwrap();
    let key = seed_chat(&store, "gave-up", true);
    let mut saved = store.load(&key).unwrap();
    saved.wrapup_retry.as_mut().unwrap().stop();
    store.save(&key, &saved).unwrap();
    drop(store);
    f.handoff();
    let state = || {
        dump(
            &Connection::open(f.sessions()).unwrap(),
            "SELECT state FROM sessions",
        )
    };
    let before = state();
    drop(f.start(NOW, |_| ()).unwrap());
    // Only the number for its next reminder moves on.
    let expected: Vec<_> = before
        .iter()
        .map(|state| {
            state.replace(
                "\"reminder_counter\":0,",
                &format!("\"reminder_counter\":{NOW},"),
            )
        })
        .collect();
    assert_ne!(expected, before);
    assert_eq!(state(), expected);
}

#[test]
fn a_summary_already_under_way_stays_in_the_store_for_its_chat() {
    let f = Fixture::new();
    let conn = Connection::open(f.context()).unwrap();
    conn.execute(
        "INSERT INTO memory_stage_attempts(stage_key, project_path, publication_id, run_attempt,
            stage, session_id, harness, carrier, state, request_json, started_at)
          VALUES (?1, 'p', 'p1', 1, 'turn_one', 'sleeps', 'opencode2', 'any', 'dispatched', '{}', 1)",
        params!["in-flight"],
    ).unwrap();
    let read =
        "SELECT json_array(stage_key, state, request_json, started_at) FROM memory_stage_attempts";
    let before = dump(&conn, read);
    drop(conn);
    f.handoff();
    let (db, _) = f.start(NOW, |_| ()).unwrap();
    assert_eq!(db.with_connection(|conn| dump(conn, read)), before);
}

#[tokio::test(start_paused = true)]
async fn an_already_approved_deletion_finishes_in_the_first_round_after_restore() {
    use std::sync::Arc;
    let f = Fixture::new();
    let key = seed_chat(&Store::open(&f.sessions()).unwrap(), "approved", false);
    let conn = Connection::open(f.context()).unwrap();
    conn.execute(
        "INSERT INTO session_agent(runner,harness,session,agent_id,role,first_seen_at)
           VALUES (?1,?2,?3,'old-agent','head',1)",
        params![key.runner, key.harness, key.session],
    )
    .unwrap();
    assert!(crate::retire::rows::begin_delete(&conn, &key.session, "old-agent", 1).unwrap());
    drop(conn);
    f.handoff();
    let (db, store) = f.start(NOW, |_| ()).unwrap();
    assert!(store.load(&key).is_some());
    let client = crate::transport::SubcRunnerClient::new(
        f.dir().join("not-a-daemon"),
        Arc::new(crate::child_scopes::ChildScopes::new(MODULE)),
    );
    let module = crate::start::start(db, &f.context(), false, |db, journal| {
        crate::module::Module::with_journal(
            client,
            crate::pass::Settings::default(),
            Some(db),
            Some(store),
            journal,
            false,
        )
    })
    .unwrap();
    let host = module.retire_host().unwrap();
    let round =
        crate::retire::Retire::new(crate::retire::tests::support_tests::nothing_listed(), host);
    round.check().await;
    let state = module
        .store_db()
        .unwrap()
        .with_connection(|db| crate::retire::rows::decided(db, &key.session).unwrap());
    assert_eq!(state.unwrap().0, "deleted");
    let sessions = Connection::open(f.sessions()).unwrap();
    assert!(dump(
        &sessions,
        "SELECT state FROM sessions WHERE session='approved'"
    )
    .is_empty());
}
