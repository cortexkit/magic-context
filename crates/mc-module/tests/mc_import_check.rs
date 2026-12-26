use std::{
    fs,
    io::{Seek, SeekFrom, Write},
    path::PathBuf,
    sync::Arc,
    time::Duration,
};

use cortexkit_role_compaction::wire::Refusal;
use mc_module::context_db::ContextDb;
use mc_module::import::check::check;
use mc_module::import::wire::{CheckParams, CheckReply, Request};
use rusqlite::{Connection, ErrorCode, OpenFlags};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

struct Stores {
    _root: tempfile::TempDir,
    old: PathBuf,
    module_path: PathBuf,
    module: Arc<ContextDb>,
}

impl Stores {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let module_path = root.path().join("mc.db");
        let module = Arc::new(ContextDb::create_for_tests(&module_path).unwrap());
        Self {
            old: root.path().join("context.db"),
            _root: root,
            module_path,
            module,
        }
    }

    fn legacy(&self, schema: u32, wal: bool) -> Connection {
        let conn = Connection::open(&self.old).unwrap();
        if wal {
            conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;")
                .unwrap();
        }
        let fixture = match schema {
            95 => include_str!("../testdata/context-schema-95.sql"),
            105 => include_str!("../testdata/context-schema.sql"),
            _ => panic!("unsupported fixture"),
        };
        conn.execute_batch(&fixture.replace(":applied_at", "0"))
            .unwrap();
        conn
    }

    fn legacy_digests(&self) -> [Option<[u8; 32]>; 2] {
        [&self.old, &self.old.with_file_name("context.db-wal")].map(|path| match fs::read(path) {
            Ok(bytes) => Some(Sha256::digest(bytes).into()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => panic!("{}: {error}", path.display()),
        })
    }

    async fn call(&self, params: CheckParams) -> Result<CheckReply, Refusal> {
        let before = self.legacy_digests();
        let result = check(params, &self.old, self.module.clone()).await;
        assert_eq!(
            self.legacy_digests(),
            before,
            "check changed the old store or WAL"
        );
        result
    }
}

fn request() -> CheckParams {
    let Request::Check(params) = Request::decode(include_bytes!(
        "../testdata/mc-import-v1/check.request.json"
    ))
    .unwrap() else {
        panic!("wrong sample method");
    };
    params
}

fn assert_reply(reply: CheckReply, floor: u64, summaries: u64) {
    assert_eq!(
        serde_json::to_value(reply).unwrap(),
        json!({ "ok": true, "floor": floor, "summaries": summaries })
    );
}

fn assert_refusal(refusal: Refusal, code: &str, detail: Option<Value>) {
    assert_eq!(refusal.code, code);
    assert_eq!(refusal.detail, detail);
}

#[tokio::test]
async fn floor_is_session_wide_and_fresh_but_summaries_follow_the_harness_map() {
    for schema in [95, 105] {
        let stores = Stores::new();
        let writer = stores.legacy(schema, true);
        let params = request();
        let session = &params.source.session;
        writer
            .execute(
                "INSERT INTO tags (session_id, harness, tag_number) VALUES
                (?1, 'opencode', 11), (?1, 'opencode2', 32), (?1, 'pi', 73),
                ('other-chat', 'opencode2', 500)",
                [session],
            )
            .unwrap();
        writer.execute(
            "INSERT INTO compartments (session_id, harness, sequence, start_message, end_message, title, content, created_at)
             VALUES (?1, 'opencode', 1, 1, 3, 'one', 'one', 5),
                    (?1, 'opencode2', 2, 4, 6, 'two', 'two', 5),
                    (?1, 'pi', 3, 7, 9, 'unmapped', 'unmapped', 5),
                    ('other-chat', 'opencode2', 1, 1, 3, 'unrelated', 'unrelated', 5)",
            [session],
        ).unwrap();

        writer.execute_batch("BEGIN IMMEDIATE").unwrap();
        writer
            .execute(
                "INSERT INTO tags (session_id, harness, tag_number) VALUES (?1, 'omp', 95)",
                [session],
            )
            .unwrap();
        assert!(stores.legacy_digests()[1].is_some());
        assert_reply(stores.call(params.clone()).await.unwrap(), 73, 2);
        writer.execute_batch("COMMIT").unwrap();
        assert_reply(stores.call(params).await.unwrap(), 95, 2);

        let recorded: (i64, i64) = stores.module.with_connection(|conn| {
            conn.query_row(
                "SELECT (SELECT count(*) FROM mc_import_records), (SELECT count(*) FROM mc_import_replies)",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            ).unwrap()
        });
        assert_eq!(recorded, (0, 0), "a check must not store a record or reply");
    }
}

#[tokio::test]
async fn none_store_and_session_without_rows_both_give_zero() {
    let stores = Stores::new();
    let params = request();
    assert_reply(stores.call(params.clone()).await.unwrap(), 0, 0);
    let writer = stores.legacy(95, true);
    writer.execute(
        "INSERT INTO tags (session_id, harness, tag_number) VALUES ('other-chat', 'opencode2', 50)",
        [],
    ).unwrap();
    drop(writer);
    assert!(stores.legacy_digests()[1].is_none());
    assert_reply(stores.call(params).await.unwrap(), 0, 0);
}

#[tokio::test]
async fn the_check_does_not_walk_the_whole_store() {
    let stores = Stores::new();
    let writer = stores.legacy(95, true);
    let params = request();
    writer
        .execute(
            "INSERT INTO tags (session_id, harness, tag_number) VALUES (?1, 'opencode2', 32)",
            [&params.source.session],
        )
        .unwrap();
    let (page, page_size): (i64, i64) = writer
        .query_row(
            "SELECT rootpage, (SELECT page_size FROM pragma_page_size)
               FROM sqlite_master WHERE type = 'table' AND name = 'notes'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    drop(writer);

    // Damage a table the check has no use for: a walk over every page of the
    // store finds it, and the check's own reads don't.
    let mut file = fs::OpenOptions::new()
        .write(true)
        .open(&stores.old)
        .unwrap();
    file.seek(SeekFrom::Start(((page - 1) * page_size) as u64))
        .unwrap();
    file.write_all(&vec![0xff; page_size as usize]).unwrap();
    drop(file);
    assert_reply(stores.call(params).await.unwrap(), 32, 0);

    let walk = Connection::open(&stores.old)
        .unwrap()
        .query_row("PRAGMA quick_check", [], |row| row.get::<_, String>(0));
    assert!(!walk.is_ok_and(|found| found == "ok"));
}

#[tokio::test]
async fn stored_harness_name_outside_the_listing_map_is_not_found() {
    let stores = Stores::new();
    let mut params = request();
    params.source.harness = "omp".into();
    assert_refusal(
        stores.call(params).await.unwrap_err(),
        "not_found",
        Some(json!({ "harness": "omp" })),
    );
}

#[tokio::test]
async fn check_reports_done_across_keys_and_a_tombstone_only_until_the_chat_is_gone() {
    let stores = Stores::new();
    let params = request();
    stores.module.with_connection(|conn| {
        conn.execute(
            "INSERT INTO mc_import_records
                (source_harness, source_session, destination_harness, destination_session,
                 state, import_id, agent_id, session_ref, completed_at_ms)
             VALUES ('opencode2', ?1, 'pi', 'destination', 'done', 'older-import', 'older-agent', 'opaque/ref', 5)",
            [&params.source.session],
        ).unwrap();
        conn.execute(
            "INSERT INTO retire_chats (session, agent_id, state, state_at)
             VALUES ('destination', 'older-agent', 'deleted', 6)",
            [],
        ).unwrap();
    });
    let mut other_harness = params.clone();
    other_harness.source.harness = "pi".into();
    assert_reply(stores.call(other_harness).await.unwrap(), 0, 0);
    assert_refusal(
        stores.call(params.clone()).await.unwrap_err(),
        "already_imported",
        Some(
            json!({ "import_id": "older-import", "agent_id": "older-agent", "session_ref": "opaque/ref" }),
        ),
    );
    stores.module.with_connection(|conn| {
        conn.execute_batch(
            "UPDATE mc_import_records SET state = 'retired',
             import_id = NULL, agent_id = NULL, session_ref = NULL;",
        )
        .unwrap();
    });
    let retire = |state: &str| {
        stores.module.with_connection(|conn| {
            conn.execute("UPDATE retire_chats SET state = ?1", [state])
                .unwrap()
        })
    };
    for state in ["deleting", "parked"] {
        retire(state);
        assert_refusal(
            stores.call(params.clone()).await.unwrap_err(),
            "chat_retired",
            None,
        );
    }
    retire("deleted");
    assert_reply(stores.call(params).await.unwrap(), 0, 0);
}

#[tokio::test]
async fn a_missing_split_refuses_check() {
    let stores = Stores::new();
    fs::hard_link(&stores.module_path, &stores.old).unwrap();
    assert_refusal(
        stores.call(request()).await.unwrap_err(),
        "store_unavailable",
        Some(json!({ "cause": "split_missing" })),
    );
}

#[tokio::test]
async fn an_unreadable_store_or_missing_legacy_table_refuses_check() {
    let stores = Stores::new();
    let params = request();
    fs::write(&stores.old, "not SQLite").unwrap();
    assert_refusal(
        stores.call(params.clone()).await.unwrap_err(),
        "store_unavailable",
        Some(json!({ "cause": "unreadable" })),
    );

    fs::remove_file(&stores.old).unwrap();
    let writer = stores.legacy(95, false);
    writer.execute_batch("DROP TABLE compartments").unwrap();
    assert_refusal(
        stores.call(params).await.unwrap_err(),
        "store_unavailable",
        Some(json!({ "cause": "unreadable" })),
    );
}

#[tokio::test]
async fn sqlite_busy_is_not_reported_as_unreadable() {
    let stores = Stores::new();
    let writer = stores.legacy(95, false);
    let params = request();
    writer.execute_batch("BEGIN EXCLUSIVE").unwrap();
    let probe = Connection::open_with_flags(&stores.old, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    probe.busy_timeout(Duration::ZERO).unwrap();
    let error = probe
        .query_row("SELECT max(version) FROM schema_migrations", [], |_| Ok(()))
        .unwrap_err();
    assert_eq!(error.sqlite_error_code(), Some(ErrorCode::DatabaseBusy));
    assert_refusal(
        stores.call(params.clone()).await.unwrap_err(),
        "busy",
        Some(json!({ "retry_after_ms": 2000 })),
    );
    writer.execute_batch("ROLLBACK").unwrap();
    assert_reply(stores.call(params).await.unwrap(), 0, 0);
}
