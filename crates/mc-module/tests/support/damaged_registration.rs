use std::collections::BTreeSet;
use std::io::{Seek, SeekFrom, Write};

use mc_module::context_db::ContextDb;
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
    let size: u32 = conn
        .pragma_query_value(None, "page_size", |r| r.get(0))
        .unwrap();
    drop(conn);
    let mut file = fs::OpenOptions::new().write(true).open(path).unwrap();
    file.seek(SeekFrom::Start(u64::from(page - 1) * u64::from(size)))
        .unwrap();
    file.write_all(&[0; 8]).unwrap();
    drop(file);
    let conn = mc_base::sqlite_checkpoint::immutable(path).unwrap();
    conn.query_row("SELECT count(*) FROM sqlite_schema", [], |_| Ok(()))
        .unwrap();
}

async fn assert_damaged(file: &str, damage: impl FnOnce(&Path), early: bool) {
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
        before = Some((files(dir), fs::read(path).unwrap()));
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
        "Magic Context can't go on with any chat, because the database with its memories, notes and summaries is damaged. Run `ck doctor`."
    } else {
        "Magic Context can't go on with any chat, because one of its databases is damaged. Run `ck doctor`."
    };
    assert_eq!(health["summary"], summary);
    let code = if early {
        "SQLITE_NOTADB"
    } else {
        "SQLITE_CORRUPT"
    };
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
    assert_eq!(refused["code"], "module_warming", "{refused}");
    assert_eq!(
        refused["detail"]["reason"], "declared_not_ready",
        "{refused}"
    );

    let (names, bytes) = before.unwrap();
    let (_, next) = fixture.health().await;
    assert_eq!(next, health, "the process keeps reporting the first damage");
    assert_eq!(fs::read(dir.join(file)).unwrap(), reported);
    assert_eq!(files(&dir), reported_names);
    if early {
        assert_eq!(fs::read(dir.join(file)).unwrap(), bytes);
        assert_eq!(reported_names, names);
    } else {
        // Ordinary startup may publish the catalog before the later read
        // reports damage. It still must not create another store or sidecar.
        let mut reported_names = reported_names;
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
            true,
        )
        .await;
    }
}

#[tokio::test]
async fn damaged_pages_found_after_the_header_register_not_ready() {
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
        false,
    )
    .await;
    assert_damaged(
        "sessions.db",
        |path| {
            drop(Store::open(path).unwrap());
            destroy_page(path, "view_decisions_at");
        },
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
async fn damaged_page_in_a_migration_registers_not_ready() {
    assert_damaged(
        "mc.db",
        |path| {
            drop(ContextDb::create(path).unwrap());
            mc_module::context_db::rollback_context_125(path).unwrap();
            mc_module::context_db::rollback_context_124(path).unwrap();
            destroy_page(path, "memory_stage_attempts");
        },
        false,
    )
    .await;
}
