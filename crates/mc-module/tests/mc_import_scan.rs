use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use cortexkit_role_compaction::wire::Refusal;
use mc_module::context_db::ContextDb;
use mc_module::import::scan::{scan, Feed, ListingPages};
use mc_module::import::wire::{
    ListingPosition, ListingStatus, Reply, Request, ScanChat, ScanCursor, ScanParams, ScanReason,
    ScanReply, StoreState, Subagent,
};
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

const OC_PAGE: &str = r#"{
  "source": {"state":"ok","location":"/listing/opencode.db","skipped":0},
  "sessions": [
    {"session":"oc-early","title":"Old writer","folder":"/work","created_at_ms":1,
     "updated_at_ms":20,"message_count":3,"subagent":"no","writer_version":"2.3.8",
     "supported":false,"unsupported":{"code":"unproven_version","entry":null},"installed":null},
    {"session":"mixed","title":"Mixed history","folder":"/work","created_at_ms":2,
     "updated_at_ms":80,"message_count":9,"subagent":"no","writer_version":"2.4.5",
     "supported":true,"unsupported":null,"installed":null}
  ], "next":"oc-tail"
}"#;

const OC_TAIL: &str = r#"{
  "source": {"state":"ok","location":"/listing/opencode.db","skipped":0},
  "sessions": [
    {"session":"oc-new","title":"New writer","folder":"/work","created_at_ms":3,
     "updated_at_ms":95,"message_count":12,"subagent":"no","writer_version":"2.4.5",
     "supported":true,"unsupported":null,"installed":null}
  ], "next":null
}"#;

const PI_PAGE: &str = r#"{
  "source": {"state":"ok","location":"/listing/pi/sessions","skipped":1},
  "sessions": [
    {"session":"pi-z","title":"Pi with a parent","folder":"/pi","created_at_ms":7,
     "updated_at_ms":80,"message_count":4,"subagent":"maybe","writer_version":null,
     "supported":true,"unsupported":null,"installed":null},
    {"session":"pi-a","title":"Pi with a tag","folder":"/pi","created_at_ms":8,
     "updated_at_ms":80,"message_count":6,"subagent":"no","writer_version":null,
     "supported":true,"unsupported":null,"installed":null},
    {"session":"pi-child","title":"Pi child","folder":"/pi","created_at_ms":9,
     "updated_at_ms":120,"message_count":1,"subagent":"maybe","writer_version":null,
     "supported":true,"unsupported":null,"installed":null}
  ], "next":null
}"#;

const OMP_PAGE: &str = r#"{
  "chats": [
    {"session":"omp-chat","path":"/listing/omp/a.jsonl","sha256":"f9","bytes":480,
     "folder":"/omp","created_at_ms":3,"updated_at_ms":80,"message_count":8,
     "subagent":"no","supported":true},
    {"session":"omp-child","path":"/listing/omp/b.jsonl","sha256":"a2","bytes":409,
     "folder":"/omp","created_at_ms":4,"updated_at_ms":101,"message_count":9,
     "subagent":"yes","supported":true}
  ], "next_after":"/listing/omp/b.jsonl"
}"#;

const OMP_TAIL: &str = r#"{
  "chats": [
    {"session":"omp-bad","path":"/listing/omp/c.jsonl","sha256":"a4","bytes":123,
     "folder":"/omp","created_at_ms":5,"updated_at_ms":70,"message_count":3,
     "subagent":"no","supported":false,"unsupported":{"code":"blob_missing","entry":"m1"}}
  ]
}"#;

// The recorded Thalamus reply is embedded so tests can replay it without the external corpus.
const MEDIA_LIST_REPLY: &str = r#"{
  "result": {
    "next": null,
    "sessions": [
      {
        "created_at_ms": 100,
        "folder": "/fixture/open-code",
        "installed": null,
        "message_count": 1,
        "session": "ses_00000000000000000000000000000001",
        "subagent": "no",
        "supported": false,
        "title": "Split fixture",
        "unsupported": {
          "code": "opencode_media_blob",
          "entry": "msg_media"
        },
        "updated_at_ms": 100,
        "writer_version": "2.6.2"
      }
    ],
    "source": {
      "location": "/tmp/.tmpDMtYHr/opencode/opencode.db",
      "skipped": 0,
      "state": "ok"
    }
  }
}
"#;

type RecordedPages = HashMap<(Feed, Option<String>), Value>;

#[derive(Default)]
struct Recorded {
    pages: Mutex<RecordedPages>,
}

impl Recorded {
    fn listings() -> Self {
        let out = Self::default();
        for (feed, after, page) in [
            (Feed::Opencode2, None, OC_PAGE),
            (Feed::Opencode2, Some("oc-tail"), OC_TAIL),
            (Feed::Pi, None, PI_PAGE),
            (Feed::OhMyPi, None, OMP_PAGE),
            (Feed::OhMyPi, Some("/listing/omp/b.jsonl"), OMP_TAIL),
        ] {
            out.set(feed, after, serde_json::from_str(page).unwrap());
        }
        out
    }

    fn set(&self, feed: Feed, after: Option<&str>, body: Value) {
        self.pages
            .lock()
            .unwrap()
            .insert((feed, after.map(str::to_owned)), body);
    }

    fn remove(&self, feed: Feed, after: Option<&str>) -> Value {
        self.pages
            .lock()
            .unwrap()
            .remove(&(feed, after.map(str::to_owned)))
            .unwrap()
    }
}

#[async_trait::async_trait]
impl ListingPages for Recorded {
    async fn page(&self, feed: Feed, after: Option<&str>, limit: u16) -> Result<Value, Refusal> {
        assert_eq!(limit, 500);
        self.pages
            .lock()
            .unwrap()
            .get(&(feed, after.map(str::to_owned)))
            .cloned()
            .ok_or_else(|| Refusal::new("unavailable", "Listing unavailable.", None))
    }
}

struct Stores {
    _root: tempfile::TempDir,
    old: PathBuf,
    module: Arc<ContextDb>,
}

impl Stores {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let module = ContextDb::create_for_tests(&root.path().join("mc.db")).unwrap();
        Self {
            old: root.path().join("context.db"),
            _root: root,
            module: Arc::new(module),
        }
    }

    fn legacy(&self, schema: u32) -> Connection {
        let conn = Connection::open(&self.old).unwrap();
        let fixture = match schema {
            95 => include_str!("../testdata/context-schema-95.sql"),
            105 => include_str!("../testdata/context-schema.sql"),
            _ => panic!("unsupported fixture"),
        };
        conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;")
            .unwrap();
        conn.execute_batch(&fixture.replace(":applied_at", "0"))
            .unwrap();
        conn
    }

    async fn page(
        &self,
        listing: &Recorded,
        cursor: Option<ScanCursor>,
        limit: Option<u16>,
    ) -> ScanReply {
        // Exercise the real wire decoder between pages, not an in-memory cursor.
        let req = serde_json::to_vec(&Request::Scan(ScanParams { cursor, limit })).unwrap();
        let Request::Scan(params) = Request::decode(&req).unwrap() else {
            unreachable!()
        };
        scan(params, listing, &self.old, self.module.clone())
            .await
            .unwrap()
    }
}

fn sessions(reply: &ScanReply) -> Vec<&str> {
    reply
        .chats
        .iter()
        .map(|chat| chat.session.as_str())
        .collect()
}

fn chat<'a>(reply: &'a ScanReply, session: &str) -> &'a ScanChat {
    reply
        .chats
        .iter()
        .find(|row| row.session == session)
        .unwrap_or_else(|| panic!("missing {session}"))
}

#[tokio::test]
async fn opencode_media_listing_regenerates_scan_sample() {
    assert_eq!(
        format!("{:x}", Sha256::digest(MEDIA_LIST_REPLY.as_bytes())),
        "83c56b0beb3651301d60cece62f137095833d35491b0a2ab6f548c8f19e4acfe",
        "embedded listing must match Thalamus's media-list.reply.json"
    );
    let Reply { result } = serde_json::from_str::<Reply<Value>>(MEDIA_LIST_REPLY).unwrap();
    let listing = Recorded::default();
    listing.set(Feed::Opencode2, None, result);
    listing.set(
        Feed::Pi,
        None,
        json!({"source":{"state":"none","location":"/listing/pi/sessions","skipped":0},"sessions":[],"next":null}),
    );
    listing.set(Feed::OhMyPi, None, json!({"chats":[]}));

    let result = Stores::new().page(&listing, None, None).await;
    assert_eq!(result.listings.thalamus, ListingStatus::Ok);
    let [chat] = result.chats.as_slice() else {
        panic!("expected one chat: {result:?}");
    };
    assert!(!chat.importable);
    assert_eq!(chat.reason, Some(ScanReason::Unsupported));
    assert_eq!(chat.code.as_deref(), Some("opencode_media_blob"));

    let bytes = serde_json::to_vec(&Reply { result }).unwrap();
    assert_eq!(
        std::str::from_utf8(&bytes).unwrap(),
        include_str!("../testdata/mc-import-media-v1/scan.reply.json")
    );
    assert_eq!(
        format!("{:x}  scan.reply.json\n", Sha256::digest(bytes)),
        include_str!("../testdata/mc-import-media-v1/SHA256SUMS")
    );
}

#[tokio::test]
async fn an_opencode_location_this_computer_cannot_use_leaves_the_count_unknown() {
    let stores = Stores::new();
    let legacy = stores.legacy(105);
    legacy
        .execute(
            "INSERT INTO tags (session_id, harness, tag_number) VALUES ('unlisted-main', 'opencode', 1)",
            [],
        )
        .unwrap();
    let listing = Recorded::default();
    // `ok` with a relative location: the listing answered but named no store
    // this computer can open, which is not the same as saying there is none.
    listing.set(
        Feed::Opencode2,
        None,
        json!({"source":{"state":"ok","location":"listing/opencode.db","skipped":0},"sessions":[],"next":null}),
    );
    listing.set(
        Feed::Pi,
        None,
        json!({"source":{"state":"none","location":"/listing/pi/sessions","skipped":0},"sessions":[],"next":null}),
    );
    listing.set(Feed::OhMyPi, None, json!({"chats":[]}));
    assert_eq!(
        stores.page(&listing, None, None).await.opencode1_chats,
        None
    );

    listing.set(
        Feed::Opencode2,
        None,
        json!({"source":{"state":"none","location":"listing/opencode.db","skipped":0},"sessions":[],"next":null}),
    );
    assert_eq!(
        stores.page(&listing, None, None).await.opencode1_chats,
        Some(1)
    );
}

#[tokio::test]
async fn opencode2_listing_outage_regenerates_scan_sample() {
    let stores = Stores::new();
    let legacy = stores.legacy(105);
    legacy
        .execute(
            "INSERT INTO tags (session_id, harness, tag_number) VALUES ('unlisted-main', 'opencode', 1)",
            [],
        )
        .unwrap();
    let listing = Recorded::default();
    listing.set(
        Feed::Pi,
        None,
        json!({"source":{"state":"none","location":"/listing/pi/sessions","skipped":0},"sessions":[],"next":null}),
    );
    listing.set(Feed::OhMyPi, None, json!({"chats":[]}));

    let result = stores.page(&listing, None, None).await;
    assert_eq!(result.opencode1_chats, None);
    let mut bytes = serde_json::to_vec_pretty(&Reply { result }).unwrap();
    bytes.push(b'\n');
    assert_eq!(
        std::str::from_utf8(&bytes).unwrap(),
        include_str!("../testdata/mc-import-v1/scan.listing_unavailable.reply.json")
    );
}

fn populate_legacy(conn: &Connection) {
    conn.execute_batch(
        "INSERT INTO compartments (session_id, harness, sequence, start_message, end_message, title, content, created_at)
             VALUES ('mixed', 'opencode', 1, 1, 3, 'one', 'one', 5),
                    ('mixed', 'opencode2', 2, 4, 6, 'two', 'two', 5),
                    ('omp-chat', 'omp', 1, 1, 3, 'omp', 'omp', 5);
         INSERT INTO tags (session_id, harness, tag_number) VALUES
            ('mixed', 'opencode', 11), ('mixed', 'opencode2', 32), ('mixed', 'pi', 50),
            ('pi-a', 'pi', 10), ('pi-z', 'omp', 90), ('oc-early', 'opencode', 41),
            ('legacy-tags', 'opencode', 1), ('mixed-not-listed', 'opencode', 2);
         INSERT INTO session_projects (session_id, harness, project_path, updated_at) VALUES
            ('legacy-project-only', 'opencode', 'dir:a', 3), ('mixed-not-listed', 'pi', 'dir:a', 3);
         INSERT INTO session_meta (session_id, harness, is_subagent) VALUES ('pi-child', 'pi', 1);",
    ).unwrap();
}

fn old_bytes(stores: &Stores) -> [Vec<u8>; 2] {
    [&stores.old, &stores.old.with_file_name("context.db-wal")]
        .map(|path| Sha256::digest(std::fs::read(path).unwrap()).to_vec())
}

const BACKGROUND_HOLDER: &str = "ses_mc_bg_1234567890abcdef1234567890abcdef";

fn drill_listing(path: &std::path::Path, sessions: Vec<Value>) -> Recorded {
    let listing = Recorded::default();
    listing.set(
        Feed::Opencode2,
        None,
        json!({"source":{"state":"ok","location":path,"skipped":0},"sessions":sessions,"next":null}),
    );
    listing.set(
        Feed::Pi,
        None,
        json!({"source":{"state":"none","location":"/listing/pi/sessions","skipped":0},"sessions":[],"next":null}),
    );
    listing.set(Feed::OhMyPi, None, json!({"chats":[]}));
    listing
}

fn drill_chat(session: &str, title: &str, updated_at_ms: i64, messages: u64) -> Value {
    json!({"session":session,"title":title,"folder":"/work","created_at_ms":1,
        "updated_at_ms":updated_at_ms,"message_count":messages,"subagent":"no","supported":true})
}

#[tokio::test]
async fn unavailable_opencode2_listing_makes_opencode1_chats_unknown() {
    let stores = Stores::new();
    let legacy = stores.legacy(95);
    legacy
        .execute(
            "INSERT INTO tags (session_id, harness, tag_number) VALUES ('unlisted-main', 'opencode', 1)",
            [],
        )
        .unwrap();
    let listing = Recorded::listings();
    listing.remove(Feed::Opencode2, None);

    let reply = stores.page(&listing, None, None).await;
    assert_eq!(reply.listings.thalamus, ListingStatus::Unavailable);
    assert_eq!(reply.opencode1_chats, None);
    let wire = serde_json::to_value(&reply).unwrap();
    assert!(wire.as_object().unwrap().contains_key("opencode1_chats"));
    assert_eq!(wire["opencode1_chats"], Value::Null);
}

#[tokio::test]
async fn drill_counts_only_unconverted_main_chats() {
    let stores = Stores::new();
    let legacy = stores.legacy(95);
    legacy
        .execute_batch(
            "INSERT INTO tags (session_id, harness, tag_number) VALUES
           ('listed-main', 'opencode', 5), ('unlisted-main', 'opencode', 1),
           ('converted-child', 'opencode', 2), ('listed-child', 'opencode', 3);
         INSERT INTO session_meta (session_id, harness, is_subagent) VALUES
           ('legacy-marked-child', 'opencode', -1);",
        )
        .unwrap();
    let path = stores.old.with_file_name("opencode.db");
    let host = Connection::open(&path).unwrap();
    host.execute_batch(
        "PRAGMA journal_mode=WAL;
         CREATE TABLE session (id TEXT PRIMARY KEY, parent_id TEXT, time_updated INTEGER NOT NULL DEFAULT 1);
         CREATE TABLE session_v2 (id TEXT PRIMARY KEY, parent_id TEXT, time_updated INTEGER NOT NULL DEFAULT 1);
         INSERT INTO session (id, parent_id) VALUES ('listed-main', NULL), ('unlisted-main', NULL),
           ('converted-child', 'listed-main'), ('listed-child', 'listed-main');
         INSERT INTO session_v2 SELECT * FROM session;",
    )
    .unwrap();
    let listing = drill_listing(
        &path,
        vec![
            drill_chat("listed-main", "Ordinary chat", 50, 3),
            drill_chat("listed-child", "Child with a host parent", 60, 2),
        ],
    );

    let all_converted = stores.page(&listing, None, None).await;
    assert_eq!(all_converted.opencode1_chats, Some(0));
    assert_eq!(sessions(&all_converted), ["listed-main"]);
    let main = chat(&all_converted, "listed-main");
    assert_eq!((main.title.as_str(), main.messages), ("Ordinary chat", 3));
    assert!(main.importable);
    assert_eq!(main.history.as_ref().unwrap().highest_tag, 5);

    legacy
        .execute_batch(
            "INSERT INTO tags (session_id, harness, tag_number) VALUES
           ('unconverted-main', 'opencode', 1), ('unconverted-child', 'opencode', 2);",
        )
        .unwrap();
    host.execute_batch(
        "INSERT INTO session (id, parent_id) VALUES ('unconverted-main', NULL),
           ('unconverted-child', 'unconverted-main');",
    )
    .unwrap();
    let partial = stores.page(&listing, None, None).await;
    assert_eq!(partial.opencode1_chats, Some(1));
    assert_eq!(sessions(&partial), ["listed-main"]);
}

#[tokio::test]
async fn drill_marks_chats_that_continued_on_opencode1_as_unsupported() {
    let stores = Stores::new();
    let legacy = stores.legacy(95);
    legacy
        .execute_batch(
            "INSERT INTO tags (session_id, harness, tag_number) VALUES
           ('stale', 'opencode', 5), ('also-stale-unlisted', 'opencode', 4),
           ('current', 'opencode', 3), ('unconverted', 'opencode', 2), ('tied', 'opencode', 1);",
        )
        .unwrap();
    let path = stores.old.with_file_name("opencode.db");
    let host = Connection::open(&path).unwrap();
    host.execute_batch(
        "CREATE TABLE session (id TEXT PRIMARY KEY, parent_id TEXT, time_updated INTEGER NOT NULL);
         CREATE TABLE session_v2 (id TEXT PRIMARY KEY, parent_id TEXT, time_updated INTEGER NOT NULL);
         CREATE TABLE message (id TEXT PRIMARY KEY, session_id TEXT NOT NULL, time_created INTEGER NOT NULL);
         CREATE INDEX message_session_time_created_id_idx ON message (session_id, time_created, id);
         CREATE TABLE session_message (id TEXT PRIMARY KEY, session_id TEXT NOT NULL, time_created INTEGER NOT NULL);
         CREATE INDEX session_message_session_time_created_id_idx ON session_message (session_id, time_created, id);
         INSERT INTO session VALUES ('stale', NULL, 60), ('also-stale-unlisted', NULL, 80),
           ('current', NULL, 50), ('unconverted', NULL, 90), ('tied', NULL, 50);
         INSERT INTO session_v2 VALUES ('stale', NULL, 50), ('also-stale-unlisted', NULL, 70),
           ('current', NULL, 50), ('tied', NULL, 50);
         INSERT INTO message VALUES ('copied-stale', 'stale', 50), ('later-v1', 'stale', 60),
           ('prior-id', 'current', 50), ('copied-tied', 'tied', 40), ('later-tied', 'tied', 50);
         INSERT INTO session_message VALUES ('copied-stale', 'stale', 50),
           ('converted-id', 'current', 50), ('copied-tied', 'tied', 40);",
    ).unwrap();
    let listing = drill_listing(
        &path,
        vec![
            drill_chat("stale", "Incomplete conversion", 50, 1),
            drill_chat(
                "tied",
                "Later message despite matching session times",
                50,
                1,
            ),
            drill_chat("current", "Complete conversion", 50, 1),
        ],
    );

    let reply = stores.page(&listing, None, None).await;
    for session in ["stale", "tied"] {
        let stale = chat(&reply, session);
        assert!(!stale.importable, "{session}");
        assert_eq!(stale.reason, Some(ScanReason::Unsupported));
        assert_eq!(stale.code.as_deref(), Some("opencode1_after_conversion"));
    }
    let current = chat(&reply, "current");
    assert!(current.importable);
    assert_eq!(current.history.as_ref().unwrap().highest_tag, 3);
    assert_eq!(reply.opencode1_chats, Some(1));
}

#[tokio::test]
async fn drill_reads_opencode_sessions_without_checking_unrelated_message_pages() {
    use std::io::{Seek, SeekFrom, Write};

    let stores = Stores::new();
    let legacy = stores.legacy(95);
    legacy.execute_batch(
        "INSERT INTO tags (session_id, harness, tag_number) VALUES ('converted', 'opencode', 1);",
    ).unwrap();
    let path = stores.old.with_file_name("opencode.db");
    let message_page_offset = {
        let host = Connection::open(&path).unwrap();
        let mode: String = host
            .query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0))
            .unwrap();
        assert_eq!(mode, "wal");
        host.execute_batch(
            "CREATE TABLE session_v2 (id TEXT PRIMARY KEY, parent_id TEXT);
             INSERT INTO session_v2 VALUES ('converted', NULL);
             CREATE TABLE session_message (data TEXT);
             INSERT INTO session_message VALUES ('irrelevant to the scan');",
        )
        .unwrap();
        let root_page: i64 = host
            .query_row(
                "SELECT rootpage FROM sqlite_schema WHERE name = 'session_message'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let page_size: i64 = host
            .query_row("PRAGMA page_size", [], |row| row.get(0))
            .unwrap();
        assert!(root_page > 1);
        u64::try_from((root_page - 1) * page_size).unwrap()
    };
    let wal = path.with_file_name("opencode.db-wal");
    assert!(!wal.exists());
    assert_eq!(&std::fs::read(&path).unwrap()[18..20], &[2, 2]);

    // Break the message table so a whole-file check fails but session reads still work.
    let mut file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
    file.seek(SeekFrom::Start(message_page_offset)).unwrap();
    file.write_all(&[0]).unwrap();
    drop(file);

    let listing = drill_listing(&path, Vec::new());
    let reply = stores.page(&listing, None, None).await;
    assert_eq!(reply.store.state, StoreState::Plugin);
    assert_eq!(reply.opencode1_chats, Some(0));
    assert!(!wal.exists());

    std::fs::remove_file(path).unwrap();
    assert_eq!(
        stores.page(&listing, None, None).await.opencode1_chats,
        None
    );
}

#[tokio::test]
async fn drill_unreadable_opencode_store_falls_back_without_proven_subagents_or_holder() {
    let stores = Stores::new();
    let legacy = stores.legacy(95);
    legacy
        .execute_batch(
            "INSERT INTO tags (session_id, harness, tag_number) VALUES
           ('listed-main', 'opencode', 1), ('unlisted-main', 'opencode', 2);
         INSERT INTO session_meta (session_id, harness, is_subagent) VALUES
           ('legacy-marked-child', 'opencode', 1);",
        )
        .unwrap();
    legacy
        .execute(
            "INSERT INTO tags (session_id, harness, tag_number) VALUES (?1, 'opencode', 3)",
            [BACKGROUND_HOLDER],
        )
        .unwrap();
    let path = stores.old.with_file_name("opencode.db");
    std::fs::write(&path, b"not SQLite").unwrap();
    let listing = drill_listing(
        &path,
        vec![drill_chat("listed-main", "Ordinary chat", 50, 3)],
    );
    let reply = stores.page(&listing, None, None).await;
    assert_eq!(reply.store.state, StoreState::Plugin);
    assert_eq!(reply.opencode1_chats, None);
    assert_eq!(sessions(&reply), ["listed-main"]);
}

#[tokio::test]
async fn drill_background_holder_is_never_listed_but_the_same_title_is_allowed() {
    let stores = Stores::new();
    let path = stores.old.with_file_name("opencode.db");
    let host = Connection::open(&path).unwrap();
    host.execute_batch(
        "CREATE TABLE session_v2 (id TEXT PRIMARY KEY, parent_id TEXT, metadata TEXT);
         INSERT INTO session_v2 (id) VALUES ('ordinary');",
    )
    .unwrap();
    host.execute(
        "INSERT INTO session_v2 (id, metadata) VALUES (?1, ?2)",
        [
            BACKGROUND_HOLDER,
            r#"{"magic_context":"background-holder"}"#,
        ],
    )
    .unwrap();
    let listing = drill_listing(
        &path,
        vec![
            drill_chat(BACKGROUND_HOLDER, "Renamed holder", 60, 0),
            drill_chat("ordinary", "Magic Context background runs", 50, 0),
        ],
    );
    let reply = stores.page(&listing, None, Some(1)).await;
    assert_eq!(reply.store.state, StoreState::None);
    assert_eq!(sessions(&reply), ["ordinary"]);
    assert!(chat(&reply, "ordinary").importable);
    assert!(reply.next.is_none());

    drop(host);
    std::fs::remove_file(path).unwrap();
    let unavailable = stores.page(&listing, None, Some(1)).await;
    assert_eq!(sessions(&unavailable), ["ordinary"]);
    assert!(unavailable.next.is_none());
}

#[tokio::test]
async fn recorded_pages_merge_history_at_both_schemas_without_writes() {
    for schema in [95, 105] {
        let stores = Stores::new();
        let conn = stores.legacy(schema);
        populate_legacy(&conn);
        conn.execute_batch("BEGIN IMMEDIATE; INSERT INTO tags (session_id, harness, tag_number) VALUES ('mixed', 'opencode', 999);").unwrap();
        let before = old_bytes(&stores);
        let listing = Recorded::listings();
        for after in [None, Some("oc-tail")] {
            let mut page = listing.remove(Feed::Opencode2, after);
            page["source"]["state"] = json!("none");
            listing.set(Feed::Opencode2, after, page);
        }
        let first = stores.page(&listing, None, Some(2)).await;
        assert_eq!(first.store.state, StoreState::Plugin);
        assert_eq!(first.store.schema, Some(i64::from(schema)));
        assert_eq!(first.listings.thalamus, ListingStatus::Ok);
        assert_eq!(first.listings.model_runner, ListingStatus::Ok);
        assert_eq!(first.opencode1_chats, Some(2));
        assert_eq!(sessions(&first), ["oc-new", "omp-chat"]);
        assert!(chat(&first, "oc-new").history.is_none());
        let omp = chat(&first, "omp-chat");
        assert_eq!(omp.harness, "oh-my-pi");
        assert_eq!(
            (
                omp.folder.as_str(),
                omp.created_ms,
                omp.updated_ms,
                omp.messages
            ),
            ("/omp", 3, 80, 8)
        );
        let history = omp.history.as_ref().unwrap();
        assert_eq!((history.summaries, history.highest_tag), (1, 0));

        let second = stores.page(&listing, first.next, Some(2)).await;
        assert_eq!(sessions(&second), ["mixed", "pi-a"]);
        let mixed = chat(&second, "mixed");
        assert!(mixed.importable);
        let history = mixed.history.as_ref().unwrap();
        assert_eq!((history.summaries, history.highest_tag), (2, 50));
        let history = chat(&second, "pi-a").history.as_ref().unwrap();
        assert_eq!((history.summaries, history.highest_tag), (0, 10));

        let last = stores.page(&listing, second.next, None).await;
        assert_eq!(sessions(&last), ["pi-z", "omp-bad", "oc-early"]);
        assert_eq!(last.opencode1_chats, Some(2));
        assert!(last.next.is_none());
        assert_eq!(chat(&last, "pi-z").subagent, Subagent::Maybe);
        assert!(chat(&last, "pi-z").history.is_none());
        for (session, refusal) in [
            ("omp-bad", "blob_missing"),
            ("oc-early", "unproven_version"),
        ] {
            let row = chat(&last, session);
            assert!(!row.importable);
            assert_eq!(row.reason, Some(ScanReason::Unsupported));
            assert_eq!(row.code.as_deref(), Some(refusal));
        }
        assert_eq!(before, old_bytes(&stores));
    }
}

#[tokio::test]
async fn listing_skips_unrelated_pages_but_import_still_checks_the_whole_store() {
    use mc_module::import::{
        check, snapshot,
        wire::{CheckParams, Refusal as ImportRefusal, Source},
    };
    use std::io::{Seek, SeekFrom, Write};

    let stores = Stores::new();
    let conn = stores.legacy(95);
    populate_legacy(&conn);
    conn.execute_batch("CREATE TABLE unrelated(n); INSERT INTO unrelated VALUES(1);")
        .unwrap();
    let offset: i64 = conn.query_row(
        "SELECT (rootpage - 1) * page_size FROM sqlite_schema, pragma_page_size WHERE name='unrelated'",
        [], |row| row.get(0),
    ).unwrap();
    drop(conn);
    assert!(offset > 0);
    // Break only the unrelated table. A whole-store check will notice this
    // page, but the queries for listing chats have no reason to visit it.
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .open(&stores.old)
        .unwrap();
    file.seek(SeekFrom::Start(offset as u64)).unwrap();
    file.write_all(&[0]).unwrap();
    drop(file);
    let before = std::fs::read(&stores.old).unwrap();
    let no_sidecars = || {
        for suffix in ["db-wal", "db-shm", "db-journal"] {
            assert!(!stores.old.with_extension(suffix).exists());
        }
    };
    no_sidecars();
    let listing = Recorded::listings();
    let first = stores.page(&listing, None, Some(2)).await;
    assert_eq!(first.store.state, StoreState::Plugin);
    assert_eq!(sessions(&first), ["oc-new", "omp-chat"]);
    let second = stores.page(&listing, first.next, Some(2)).await;
    assert_eq!(
        chat(&second, "mixed").history.as_ref().unwrap().summaries,
        2
    );
    no_sidecars();

    let params = CheckParams {
        import_id: "test-import".into(),
        source: Source {
            harness: "opencode2".into(),
            session: "mixed".into(),
        },
        project_id: None,
        agent_id: None,
    };
    let refused = check::check(params, &stores.old, stores.module.clone())
        .await
        .unwrap_err();
    assert_eq!(refused.code, "busy");
    assert!(matches!(
        snapshot::take(&stores.old, &stores.module),
        Err(ImportRefusal::Busy { .. })
    ));
    assert_eq!(std::fs::read(&stores.old).unwrap(), before);
    no_sidecars();
}

#[tokio::test]
async fn opencode1_chat_proof_is_recomputed_for_each_page() {
    let stores = Stores::new();
    let legacy = stores.legacy(95);
    populate_legacy(&legacy);
    let path = stores.old.with_file_name("opencode.db");
    Connection::open(&path)
        .unwrap()
        .execute_batch("CREATE TABLE session_v2 (id TEXT PRIMARY KEY, parent_id TEXT)")
        .unwrap();
    let listing = Recorded::listings();
    for after in [None, Some("oc-tail")] {
        let mut page = listing.remove(Feed::Opencode2, after);
        page["source"]["location"] = json!(path);
        listing.set(Feed::Opencode2, after, page);
    }

    let first = stores.page(&listing, None, Some(2)).await;
    assert_eq!(first.opencode1_chats, Some(2));
    std::fs::remove_file(path).unwrap();
    let second = stores.page(&listing, first.next, Some(2)).await;
    assert_eq!(second.opencode1_chats, None);
}

#[tokio::test]
async fn unavailable_listing_keeps_its_position_even_on_an_empty_page() {
    let stores = Stores::new();
    let conn = stores.legacy(95);
    populate_legacy(&conn);
    let listing = Recorded::listings();
    let first = stores.page(&listing, None, Some(3)).await;
    assert_eq!(sessions(&first), ["oc-new", "omp-chat", "mixed"]);
    let first_cursor = first.next.unwrap();
    assert!(matches!(
        first_cursor.model_runner,
        ListingPosition::After { .. }
    ));

    let omitted = listing.remove(Feed::OhMyPi, Some("/listing/omp/b.jsonl"));
    let second = stores
        .page(&listing, Some(first_cursor.clone()), None)
        .await;
    assert_eq!(second.listings.model_runner, ListingStatus::Unavailable);
    assert_eq!(sessions(&second), ["pi-a", "pi-z", "oc-early"]);
    let second_cursor = second.next.unwrap();
    assert_eq!(first_cursor.model_runner, second_cursor.model_runner);
    assert_eq!(second_cursor.thalamus, ListingPosition::Exhausted {});

    let third = stores
        .page(&listing, Some(second_cursor.clone()), None)
        .await;
    assert!(third.chats.is_empty());
    assert_eq!(third.next.as_ref(), Some(&second_cursor));
    listing.set(Feed::OhMyPi, Some("/listing/omp/b.jsonl"), omitted);

    let last = stores.page(&listing, third.next, None).await;
    assert_eq!(last.listings.model_runner, ListingStatus::Ok);
    assert_eq!(sessions(&last), ["omp-bad"]);
    assert!(last.next.is_none());
}

#[tokio::test]
async fn unreadable_old_store_keeps_rows_and_unknown_harness_is_unsupported() {
    let stores = Stores::new();
    std::fs::write(&stores.old, b"not SQLite").unwrap();
    let listing = Recorded::listings();
    let mut pi: Value = serde_json::from_str(PI_PAGE).unwrap();
    pi["sessions"].as_array_mut().unwrap().pop();
    listing.set(Feed::Pi, None, pi);
    let mut runner: Value = serde_json::from_str(OMP_TAIL).unwrap();
    runner["chats"][0]["harness"] = json!("future-harness");
    listing.set(Feed::OhMyPi, Some("/listing/omp/b.jsonl"), runner);

    let reply = stores.page(&listing, None, None).await;
    assert_eq!(reply.store.state, StoreState::Unreadable);
    assert_eq!(reply.store.schema, None);
    assert_eq!(reply.opencode1_chats, None);
    assert!(reply.chats.iter().all(|chat| chat.history.is_none()));
    assert_eq!(
        sessions(&reply),
        ["oc-new", "omp-chat", "mixed", "pi-a", "pi-z", "omp-bad", "oc-early"]
    );
    let unknown = chat(&reply, "omp-bad");
    assert!(!unknown.importable);
    assert_eq!(unknown.reason, Some(ScanReason::Unsupported));
    assert_eq!(unknown.code.as_deref(), Some("harness_unknown"));
}

#[tokio::test]
async fn identical_requests_see_new_chats_and_finished_imports() {
    let stores = Stores::new();
    let listing = Recorded::listings();
    let first = stores.page(&listing, None, None).await;
    assert_eq!(first.store.state, StoreState::None);
    assert!(chat(&first, "mixed").importable);

    let mut new_page: Value = serde_json::from_str(OC_TAIL).unwrap();
    let mut new_chat = new_page["sessions"][0].clone();
    new_chat["session"] = json!("just-started");
    new_chat["updated_at_ms"] = json!(124);
    new_page["sessions"].as_array_mut().unwrap().push(new_chat);
    listing.set(Feed::Opencode2, Some("oc-tail"), new_page);
    let second = stores.page(&listing, None, None).await;
    assert_eq!(sessions(&second)[0], "just-started");
    assert_eq!(second.chats.len(), first.chats.len() + 1);

    stores.module.with_connection(|conn| conn.execute_batch(
        "INSERT INTO mc_import_records (source_harness, source_session, destination_harness,
             destination_session, state, agent_id, session_ref) VALUES
          ('opencode2', 'mixed', 'opencode2', 'target-session', 'in_progress', 'agent:1', 'opaque /#ref'),
          ('pi', 'pi-z', 'pi', 'staged-pi', 'finishing', 'agent:2', 'unpublished');",
    ).unwrap());
    let in_flight = stores.page(&listing, None, None).await;
    assert!(chat(&in_flight, "mixed").importable);
    assert!(chat(&in_flight, "pi-z").importable);

    stores.module.with_connection(|conn| conn.execute(
        "UPDATE mc_import_records SET state = 'done', completed_at_ms = 166 WHERE source_session = 'mixed'", [],
    ).unwrap());
    let done = stores.page(&listing, None, None).await;
    let row = chat(&done, "mixed");
    assert!(!row.importable);
    assert_eq!(row.reason, Some(ScanReason::Imported));
    let receipt = row.imported.as_ref().unwrap();
    assert_eq!(
        (
            receipt.agent_id.as_str(),
            receipt.session_ref.as_str(),
            receipt.at_ms
        ),
        ("agent:1", "opaque /#ref", 166)
    );

    for state in ["deleting", "deleted", "parked"] {
        stores.module.with_connection(|conn| conn.execute(
            "INSERT INTO retire_chats (session, agent_id, state, state_at) VALUES ('target-session', 'agent:1', ?1, 200)
             ON CONFLICT(session) DO UPDATE SET state = excluded.state", [state],
        ).unwrap());
        let closed = stores.page(&listing, None, None).await;
        let row = chat(&closed, "mixed");
        assert!(!row.importable);
        assert_eq!(row.reason, Some(ScanReason::Retired), "{state}");
        assert!(row.imported.is_none());
    }
    stores.module.with_connection(|conn| {
        conn.execute_batch(
            "DELETE FROM retire_chats;
         UPDATE mc_import_records SET state = 'retired', agent_id = NULL, session_ref = NULL
             WHERE source_session = 'mixed';",
        )
        .unwrap()
    });
    let tombstoned = stores.page(&listing, None, None).await;
    let row = chat(&tombstoned, "mixed");
    assert!(!row.importable);
    assert_eq!(row.reason, Some(ScanReason::Retired));
    assert!(row.imported.is_none());
    stores.module.with_connection(|conn| {
        assert_eq!(
            conn.query_row("SELECT count(*) FROM mc_import_replies", [], |row| row
                .get::<_, i64>(0))
                .unwrap(),
            0
        );
    });
}

#[tokio::test]
async fn newer_activity_can_skip_an_unseen_chat_but_does_not_repeat_a_returned_chat() {
    let stores = Stores::new();
    let listing = Recorded::listings();
    listing.set(
        Feed::Pi,
        None,
        json!({"source":{"state":"none","location":"/listing/opencode.db","skipped":0},"sessions":[],"next":null}),
    );
    listing.set(Feed::OhMyPi, None, json!({"chats":[]}));
    let first = stores.page(&listing, None, Some(1)).await;
    assert_eq!(sessions(&first), ["oc-new"]);

    let mut oc: Value = serde_json::from_str(OC_PAGE).unwrap();
    oc["sessions"][1]["updated_at_ms"] = json!(100);
    listing.set(Feed::Opencode2, None, oc);
    let mut oc_tail: Value = serde_json::from_str(OC_TAIL).unwrap();
    oc_tail["sessions"][0]["updated_at_ms"] = json!(105);
    listing.set(Feed::Opencode2, Some("oc-tail"), oc_tail);

    let continued = stores.page(&listing, first.next, None).await;
    assert_eq!(sessions(&continued), ["oc-early"]);
    assert!(continued.next.is_none());
    let fresh = stores.page(&listing, None, None).await;
    assert_eq!(sessions(&fresh), ["oc-new", "mixed", "oc-early"]);
}

#[tokio::test]
async fn unreadable_thalamus_feed_makes_the_provider_unavailable() {
    let stores = Stores::new();
    let listing = Recorded::listings();
    listing.set(
        Feed::Pi,
        None,
        json!({"source":{"state":"unreadable","location":"/listing/opencode.db","skipped":0},"sessions":[],"next":null}),
    );
    let outage = stores.page(&listing, None, None).await;
    assert_eq!(outage.listings.thalamus, ListingStatus::Unavailable);
    assert_eq!(sessions(&outage), ["omp-chat", "omp-bad"]);
    assert_eq!(outage.next.unwrap().thalamus, ListingPosition::Start {});
}

#[tokio::test]
async fn malformed_keyset_is_refused_before_any_listing_call() {
    struct Uncalled;
    #[async_trait::async_trait]
    impl ListingPages for Uncalled {
        async fn page(&self, _: Feed, _: Option<&str>, _: u16) -> Result<Value, Refusal> {
            panic!("a malformed cursor must not call a listing");
        }
    }
    let stores = Stores::new();
    let cursor = ScanCursor {
        thalamus: ListingPosition::After {
            cursor: r#"{"last":[1,"pi"]}"#.into(),
        },
        model_runner: ListingPosition::Start {},
    };
    let refusal = scan(
        ScanParams {
            cursor: Some(cursor),
            limit: None,
        },
        &Uncalled,
        &stores.old,
        stores.module.clone(),
    )
    .await
    .unwrap_err();
    assert_eq!(refusal.code, "invalid_params");
}

#[tokio::test]
async fn encoded_cursor_stays_under_one_kib_after_fifty_pages() {
    let stores = Stores::new();
    let listing = Recorded::default();
    listing.set(
        Feed::Pi,
        None,
        json!({"source":{"state":"none","location":"/listing/pi/sessions","skipped":0},"sessions":[],"next":null}),
    );
    let rows = |harness: &str| {
        (0..300)
            .map(|id| {
                json!({"session": format!("{harness}-00000000-0000-4000-8000-{id:012}"),
                    "folder": "/projects/example", "created_at_ms": 1, "updated_at_ms": id,
                    "message_count": 30, "subagent": "no", "supported": true})
            })
            .collect::<Vec<_>>()
    };
    listing.set(
        Feed::Opencode2,
        None,
        json!({"source":{"state":"ok","location":"/listing/opencode.db","skipped":0},"sessions":rows("opencode2"),"next":null}),
    );
    listing.set(Feed::OhMyPi, None, json!({"chats":rows("oh-my-pi")}));

    let mut cursor = None;
    for _ in 0..50 {
        let reply = stores.page(&listing, cursor, Some(10)).await;
        assert_eq!(reply.chats.len(), 10);
        cursor = reply.next;
    }
    let cursor = cursor.expect("both providers still have chats");
    assert!(matches!(cursor.thalamus, ListingPosition::After { .. }));
    assert!(matches!(cursor.model_runner, ListingPosition::After { .. }));
    let encoded = serde_json::to_value(cursor).unwrap();
    let bytes = encoded.as_str().unwrap().len();
    eprintln!("cursor after 50 pages: {bytes} bytes");
    assert!(bytes < 1024, "cursor reached {bytes} bytes after 50 pages");
}

#[tokio::test]
async fn default_page_on_five_thousand_chats_per_provider() {
    let stores = Stores::new();
    let mut conn = stores.legacy(105);
    let listing = Recorded::default();
    let tx = conn.transaction().unwrap();
    let mut insert = tx
        .prepare("INSERT INTO tags (session_id, harness, tag_number) VALUES (?1, ?2, 1)")
        .unwrap();
    for (feed, harness, total) in [
        (Feed::Opencode2, "opencode", 2_500),
        (Feed::Pi, "pi", 2_500),
        (Feed::OhMyPi, "omp", 5_000),
    ] {
        for offset in (0..total).step_by(500) {
            let rows: Vec<_> = (offset..offset + 500).map(|id| {
                let session = format!("{harness}-{id:05}");
                insert.execute(params![session, harness]).unwrap();
                json!({"session": session, "folder": "/projects/example", "title": "Recorded chat",
                    "created_at_ms": 1, "updated_at_ms": id, "message_count": 30,
                    "subagent": "no", "supported": true})
            }).collect();
            let next = (offset + 500 < total).then(|| (offset + 500).to_string());
            let after = (offset != 0).then(|| offset.to_string());
            let page = if feed == Feed::OhMyPi {
                json!({"chats": rows, "next_after": next})
            } else {
                json!({"source":{"state":"ok","location":"/listing/opencode.db","skipped":0}, "sessions": rows, "next": next})
            };
            listing.set(feed, after.as_deref(), page);
        }
    }
    drop(insert);
    tx.commit().unwrap();

    let started = Instant::now();
    let page = stores.page(&listing, None, None).await;
    eprintln!(
        "10,000 listing rows, 10,000 legacy tags, default page: {:?}",
        started.elapsed()
    );
    assert_eq!(page.store.state, StoreState::Plugin);
    assert_eq!(page.opencode1_chats, None);
    assert_eq!(page.chats.len(), 200);
    assert_eq!(
        (page.chats[0].updated_ms, page.chats[199].updated_ms),
        (4_999, 4_800)
    );
    assert!(page
        .chats
        .iter()
        .all(|chat| chat.history.as_ref().is_some_and(|h| h.highest_tag == 1)));
    assert!(page.next.is_some());
}
