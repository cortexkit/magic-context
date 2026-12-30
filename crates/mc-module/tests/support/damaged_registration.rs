use std::collections::BTreeSet;
use std::io::{Seek, SeekFrom, Write};

use mc_module::context_db::ContextDb;
use mc_module::damaged_store::{Sign, StoreFile};
use mc_module::store::Store;
use rusqlite::Connection;

use super::*;

fn files(path: &Path) -> BTreeSet<std::ffi::OsString> {
    fs::read_dir(path)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect()
}

fn destroy_page(path: &Path, object: &str) {
    let conn = Connection::open(path).unwrap();
    let page: u32 = conn
        .query_row(
            "SELECT rootpage FROM sqlite_schema WHERE name = ?1",
            [object],
            |r| r.get(0),
        )
        .unwrap();
    assert!(page > 1, "the corruption must not hit the schema or header");
    damage_page(path, conn, page);
    let conn = mc_base::sqlite_checkpoint::immutable(path).unwrap();
    conn.query_row("SELECT count(*) FROM sqlite_schema", [], |_| Ok(()))
        .unwrap();
}

fn damage_page(path: &Path, conn: Connection, page: u32) {
    let size: u32 = conn
        .pragma_query_value(None, "page_size", |r| r.get(0))
        .unwrap();
    drop(conn);
    let mut file = fs::OpenOptions::new().write(true).open(path).unwrap();
    file.seek(SeekFrom::Start(u64::from(page - 1) * u64::from(size)))
        .unwrap();
    file.write_all(&[0; 8]).unwrap();
}

fn log_of(path: &Path) -> PathBuf {
    path.with_file_name(format!(
        "{}-wal",
        path.file_name().unwrap().to_str().unwrap()
    ))
}

/// Leave `path` as a power cut does after `change`: a closed file from before
/// it, and the log that alone holds it.
fn cut_power_after(path: &Path, change: &str) {
    let live = path.with_file_name("live.db");
    fs::write(&live, fs::read(path).unwrap()).unwrap();
    let conn = Connection::open(&live).unwrap();
    conn.execute_batch(&format!(
        "PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0; {change}"
    ))
    .unwrap();
    fs::write(path, fs::read(&live).unwrap()).unwrap();
    fs::write(log_of(path), fs::read(log_of(&live)).unwrap()).unwrap();
    drop(conn);
    fs::remove_file(live).unwrap();
}

/// The question that `ck restore` asks every running module, from an ordinary
/// program on this computer.
async fn restore_here(fixture: &Fixture) -> Value {
    let mut client = connect(&fixture.connection).await;
    let open = ClientControlRequest::RouteOpen {
        busy_refusals: None,
        role_versions: None,
        target: RouteTarget::ManagementSurface {
            module_id: PROVIDER.into(),
        },
        identity: BindIdentity::new("", "restore"),
        consumer_identity: None,
        consumer_capabilities: None,
        admission_facts: None,
        scope: None,
    };
    let opened = client_request(&mut client, 7, open).await;
    let (channel, epoch) = match serde_json::from_slice(&opened.body) {
        Ok(ClientControlResponse::RouteOpen {
            route_channel,
            route_epoch,
            ..
        }) => (route_channel, route_epoch),
        _ => panic!("{}", String::from_utf8_lossy(&opened.body)),
    };
    let body = br#"{"method":"restore.here","params":{}}"#.to_vec();
    let answer = route_call(&mut client, channel, epoch, 8, body).await;
    serde_json::from_slice(&answer.body).unwrap()
}

async fn assert_damaged(file: &str, damage: impl FnOnce(&Path), code: &str, early: bool) {
    let mut before = None;
    let fixture = Fixture::boot(true, None, |dir| {
        let path = dir.join(file);
        // The lifetime serving lock is independent of SQLite and is normally
        // already here after the first healthy start.
        fs::write(dir.join("mc.db.serving.lock"), []).unwrap();
        if !early {
            if file == "mc.db" {
                drop(Store::open(&dir.join("sessions.db")).unwrap());
            } else {
                drop(ContextDb::create(&dir.join("mc.db")).unwrap());
            }
        }
        damage(&path);
        before = Some((
            files(dir),
            fs::read(&path).unwrap(),
            fs::read(log_of(&path)).ok(),
        ));
    })
    .await;

    let health = timeout(HANG_GUARD, async {
        loop {
            let (_, health) = fixture.health().await;
            if health["frame"] == "Response" {
                break health;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("ck-mc did not register:\n{}", fixture.captured_logs()));
    assert_eq!(health["status"], "failing", "{file}: {health}");
    let summary = if file == "mc.db" {
        "Magic Context can't go on with any chat, because the database with its memories, notes and summaries is damaged. To choose a backup and see first what it would change, run `ck restore`. If you have no backup, send a report with `ck doctor --issue`."
    } else {
        "Magic Context can't go on with any chat, because one of its databases is damaged. To choose a backup and see first what it would change, run `ck restore`. If you have no backup, send a report with `ck doctor --issue`."
    };
    assert_eq!(health["summary"], summary);
    let detail = health["detail"].as_str().unwrap();
    assert!(
        detail.starts_with(file) && detail.contains(code),
        "{health}"
    );
    assert!(!detail.contains('/'), "{health}");

    let dir = fixture.directory.join("magic-context");
    let reported = fs::read(dir.join(file)).unwrap();
    let reported_names = files(&dir);

    let (_, route) = fixture.open_route(COMPACTION_ROLE, HARNESS, "test").await;
    let refused: Value = serde_json::from_str(&route.unwrap_err()).unwrap();
    assert_eq!(refused["code"], "store_damaged", "{refused}");
    assert_eq!(refused["message"], summary, "{refused}");
    let here = restore_here(&fixture).await;
    let rows = here["here_now"]
        .as_array()
        .unwrap_or_else(|| panic!("{file}: {here}"));
    assert!(here["refused"].is_null(), "{file}: {here}");
    if early {
        assert!(
            rows.iter().any(|row| row["what"] == "unreadable"),
            "{file}: {here}"
        );
    }

    let (names, bytes, log) = before.unwrap();
    let (_, next) = fixture.health().await;
    assert_eq!(next, health, "the process keeps reporting the first damage");
    assert_eq!(fs::read(dir.join(file)).unwrap(), reported);
    assert_eq!(files(&dir), reported_names);
    let mut reported_names = reported_names;
    if let Some(log) = log {
        // Whoever repairs the file later needs both as the power cut left
        // them. The start may add to the log before it meets the damage.
        assert_eq!(fs::read(dir.join(file)).unwrap(), bytes);
        assert!(fs::read(log_of(&dir.join(file))).unwrap().starts_with(&log));
        // SQLite's index of the log is made anew at each start.
        reported_names.remove(std::ffi::OsStr::new(&format!("{file}-shm")));
    }
    if early {
        assert_eq!(fs::read(dir.join(file)).unwrap(), bytes);
        assert_eq!(reported_names, names);
    } else {
        // Ordinary startup may publish the catalog before the later read
        // reports damage. It still must not create another store or sidecar.
        reported_names.remove(std::ffi::OsStr::new("engram-catalog.json"));
        assert_eq!(reported_names, names);
    }
}

#[tokio::test]
async fn damaged_headers_register_without_replacing_either_store() {
    for file in ["mc.db", "sessions.db"] {
        assert_damaged(
            file,
            |path| fs::write(path, b"this is not SQLite").unwrap(),
            "SQLITE_NOTADB",
            true,
        )
        .await;
    }
}

#[tokio::test]
async fn a_log_beside_a_damaged_store_stays_with_it() {
    for (file, page, change) in [
        (
            "mc.db",
            "project_removal_chats_started",
            "INSERT INTO schema_migrations_meta (key, value) VALUES ('in the log', 'only')",
        ),
        (
            "sessions.db",
            "view_decisions_at",
            "INSERT INTO sessions (runner, harness, session, state)
             VALUES ('r', 'h', 'only in the log', '{}')",
        ),
    ] {
        let healthy = |path: &Path| {
            if file == "mc.db" {
                drop(ContextDb::create(path).unwrap());
            } else {
                drop(Store::open(path).unwrap());
            }
        };
        assert_damaged(
            file,
            |path| {
                healthy(path);
                destroy_page(path, page);
                cut_power_after(path, change);
            },
            "SQLITE_CORRUPT",
            false,
        )
        .await;
        assert_damaged(
            file,
            |path| {
                healthy(path);
                cut_power_after(path, change);
                let mut store = fs::OpenOptions::new().write(true).open(path).unwrap();
                store.write_all(&[b'x'; 100]).unwrap();
            },
            "SQLITE_NOTADB",
            false,
        )
        .await;
    }
}

#[tokio::test]
async fn damaged_sessions_schema_leaves_no_new_files() {
    assert_damaged(
        "sessions.db",
        |path| {
            // A healthy context store is already present, so the file check
            // catches only files that should not be created by session startup.
            drop(ContextDb::create(&path.with_file_name("mc.db")).unwrap());
            // Create a rollback-mode database directly so no sessions.db.lock
            // exists yet. Small pages put the schema records on separate leaves.
            let conn = Connection::open(path).unwrap();
            conn.execute_batch("PRAGMA page_size = 512; PRAGMA user_version = 1;")
                .unwrap();
            for i in 0..32 {
                conn.execute_batch(&format!("CREATE TABLE sample_{i} (key TEXT, value TEXT);"))
                    .unwrap();
            }
            let page: u32 = conn
                .query_row(
                    "SELECT pageno FROM dbstat('main')
                     WHERE name = 'sqlite_schema' AND pagetype = 'leaf' AND pageno > 1 LIMIT 1",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            damage_page(path, conn, page);
            let conn = mc_base::sqlite_checkpoint::immutable(path).unwrap();
            let version: u32 = conn
                .pragma_query_value(None, "user_version", |row| row.get(0))
                .unwrap();
            assert_eq!(version, 1);
            let error = conn
                .query_row("SELECT count(*) FROM sqlite_schema", [], |_| Ok(()))
                .unwrap_err();
            assert_eq!(
                error.sqlite_error_code(),
                Some(rusqlite::ErrorCode::DatabaseCorrupt)
            );
        },
        "SQLITE_CORRUPT",
        true,
    )
    .await;
}

#[tokio::test]
async fn damaged_pages_found_after_the_header_refuse_every_call() {
    assert_damaged(
        "mc.db",
        |path| {
            drop(ContextDb::create(path).unwrap());
            // Loading unfinished project removals must succeed before a chat
            // is served: otherwise the module could use a chat being erased.
            destroy_page(path, "project_removal_chats_started");
            let conn = mc_base::sqlite_checkpoint::immutable(path).unwrap();
            let err = conn
                .query_row(
                    "SELECT session FROM project_removal_chats WHERE state = 'started'",
                    [],
                    |_| Ok(()),
                )
                .unwrap_err();
            assert_eq!(
                err.sqlite_error_code(),
                Some(rusqlite::ErrorCode::DatabaseCorrupt)
            );
        },
        "SQLITE_CORRUPT",
        false,
    )
    .await;
    assert_damaged(
        "sessions.db",
        |path| {
            drop(Store::open(path).unwrap());
            destroy_page(path, "view_decisions_at");
        },
        "SQLITE_CORRUPT",
        false,
    )
    .await;
}

#[tokio::test]
async fn damaged_history_rewrite_page_does_not_stop_a_new_chat() {
    let fixture = Fixture::boot(true, None, |dir| {
        let path = dir.join("mc.db");
        drop(ContextDb::create(&path).unwrap());
        destroy_page(&path, "history_stretches");
    })
    .await;
    fixture.await_registration(true).await;
    let logs = fixture.captured_logs();
    assert!(
        logs.contains("existing history texts were not marked for rewriting; module continues"),
        "startup must have met the destroyed page while marking rewrites:\n{logs}"
    );

    let (_, route) = fixture
        .open_route(COMPACTION_ROLE, HARNESS, "new-chat")
        .await;
    let (mut client, channel, epoch) = route.unwrap();
    let setup = SetupRequest::new(
        "head",
        ModelRef::new("test", "model"),
        1_000_000,
        128_000,
        ProviderRules::new(SignedParts::None, EditCost::Suffix),
        vec![],
        1,
    );
    let reply = timeout(
        HANG_GUARD,
        route_call(
            &mut client,
            channel,
            epoch,
            101,
            wire::encode(ops::COMPACTION_SETUP, &setup),
        ),
    )
    .await
    .expect("a new chat does not wait on history rewrite housekeeping");
    assert_eq!(
        reply.header.ty,
        FrameType::Response,
        "{}",
        String::from_utf8_lossy(&reply.body)
    );
}

#[tokio::test]
async fn damaged_child_scope_rows_refuse_every_call() {
    assert_damaged(
        "mc.db",
        |path| {
            let db = ContextDb::create(path).unwrap();
            db.with_connection(|conn| {
                conn.execute(
                    "INSERT INTO schema_migrations_meta (key, value) VALUES (?1, '[]')",
                    [format!(
                        "{}{PROVIDER}",
                        mc_db::metadata_keys::child_scopes::KEY_PREFIX
                    )],
                )
                .unwrap();
            });
            drop(db);
            destroy_page(path, "schema_migrations_meta");
        },
        "SQLITE_CORRUPT",
        false,
    )
    .await;
}

#[tokio::test]
async fn an_unreadable_text_that_the_start_needs_refuses_every_call() {
    use mc_db::metadata_keys::child_scopes::{BINDINGS_PREFIX, KEY_PREFIX, LINKS_PREFIX};
    for prefix in [KEY_PREFIX, BINDINGS_PREFIX, LINKS_PREFIX] {
        // A byte that JSON doesn't allow, and one that isn't text at all.
        for text in ["CAST(x'5b7b01' AS TEXT)", "CAST(x'5b22ff225d' AS TEXT)"] {
            assert_damaged(
                "mc.db",
                |path| {
                    ContextDb::create(path).unwrap().with_connection(|conn| {
                        conn.execute(
                            &format!("INSERT INTO schema_migrations_meta (key, value) VALUES (?1, {text})"),
                            [format!("{prefix}{PROVIDER}")],
                        )
                        .unwrap();
                    });
                },
                "a saved text is unreadable",
                false,
            )
            .await;
        }
    }
}

#[tokio::test]
async fn an_emptied_context_store_refuses_every_call() {
    assert_damaged(
        "mc.db",
        |path| {
            let sessions = path.with_file_name("sessions.db");
            drop(Store::open(&sessions).unwrap());
            Connection::open(&sessions)
                .unwrap()
                .execute(
                    "INSERT INTO sessions (runner, harness, session, state)
                     VALUES ('r', 'h', 's', '{}')",
                    [],
                )
                .unwrap();
            fs::write(path, b"").unwrap();
        },
        "the file is empty",
        true,
    )
    .await;
}

#[tokio::test]
async fn damaged_closed_chats_refuse_module_start() {
    use mc_module::{
        agent_data::Journal, child_scopes::ChildScopes, module::Module, pass::Settings,
        transport::SubcRunnerClient,
    };

    let dir = ScratchDir::new("mc-closed-chats-damage");
    let path = dir.join("mc.db");
    let db = ContextDb::create(&path).unwrap();
    db.with_connection(|conn| {
        conn.execute(
            "INSERT INTO retire_chats (session, agent_id, state, state_at)
             VALUES ('closed-chat', 'retired-agent', 'deleted', 1)",
            [],
        )
        .unwrap();
    });
    drop(db);
    destroy_page(&path, "retire_chats");

    // The full start reads this table earlier to check for unfinished deletions.
    // Enter at module construction so that an earlier refusal cannot mask a
    // regression in reading the list of chats that must not be served.
    let result = Module::with_journal_for_start(
        SubcRunnerClient::new(
            dir.join("unused-connection.json"),
            Arc::new(ChildScopes::new(PROVIDER)),
        ),
        Settings::default(),
        ContextDb::open(&path).unwrap(),
        Store::open(&dir.join("sessions.db")).unwrap(),
        Arc::new(Journal::in_memory()),
        false,
    );
    let Err(error) = result else {
        panic!("the module started without knowing which chats were closed");
    };
    let damage = error
        .damage()
        .unwrap_or_else(|| panic!("expected typed closed-chat damage: {error}"));
    assert_eq!(damage.store, StoreFile::Context);
    assert_eq!(damage.sign, Sign::Sqlite(rusqlite::ffi::SQLITE_CORRUPT));
    assert!(
        error
            .to_string()
            .contains("the chats a retire closed could not be read"),
        "{error}"
    );
}

#[tokio::test]
async fn damaged_page_in_a_migration_refuses_every_call() {
    assert_damaged(
        "mc.db",
        |path| {
            drop(ContextDb::create(path).unwrap());
            mc_module::context_db::rewind_126_for_tests(path);
            mc_module::context_db::rollback_context_125(path).unwrap();
            mc_module::context_db::rollback_context_124(path).unwrap();
            destroy_page(path, "memory_stage_attempts");
        },
        "SQLITE_CORRUPT",
        false,
    )
    .await;
}
