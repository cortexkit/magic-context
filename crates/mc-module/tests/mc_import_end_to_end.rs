//! Exercise all four import requests against generated SQLite stores. The
//! fixture supplies Thalamus's OpenCode 2 and Pi listings, Model Runner's
//! Oh My Pi listing, and Thalamus's installed-chat list pages.

use std::{
    fs,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

use base64::{engine::general_purpose::STANDARD, Engine as _};
use cortexkit_role_compaction::{
    read::{Cursor, SessionRef},
    rules::{EditCost, ProviderRules, SignedParts},
    setup::{ModelRef, SetupRequest},
    view::EditOp,
    wire::Refusal,
};
use mc_module::context_db::open_connection;
use mc_module::{
    agent_data::Journal,
    context_db::ContextDb,
    import::{
        check,
        list::{self, ListFormat},
        project, projects,
        run::{RunEngine, RunList},
        scan::{self, Feed, ListingPages},
        service::{Backend, Caller, ReplyKey, Service, StoredReply, WriteRequest},
        snapshot, view,
        wire::{
            CheckParams, CheckReply, ProjectDone, ProjectParams, ProjectsReply, Reply, Request,
            RunDone, RunParams, ScanParams, ScanReason, ScanReply, StoreState, WorkReply,
        },
    },
    pass::Settings,
    route::{Project, Route},
    store::Store,
};
use rusqlite::{params, Connection, OptionalExtension};
use serde::de::DeserializeOwned;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

#[cfg(feature = "context-db-timing")]
#[path = "support/mc_import_turns.rs"]
mod concurrent;

const LONG_CHAT: u64 = 100_000;
const CHAT: &str = "oc2-chat";
const TARGET: &str = "destination-chat";

struct Fixture {
    dir: tempfile::TempDir,
    folders: [PathBuf; 2],
    old: Connection,
    backend: Arc<FixtureBackend>,
    service: Service,
}

impl Fixture {
    fn new(schema: u32, messages: u64) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let folders = [root.join("project-a"), root.join("project-b")];
        for folder in &folders {
            fs::create_dir(folder).unwrap();
        }
        let old_path = root.join("context.db");
        let mut old = Connection::open(&old_path).unwrap();
        let sql = match schema {
            95 => include_str!("../testdata/context-schema-95.sql"),
            105 => include_str!("../testdata/context-schema.sql"),
            _ => panic!("unsupported fixture schema {schema}"),
        };
        old.execute_batch(&sql.replace(":applied_at", "0")).unwrap();
        old.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;")
            .unwrap();
        seed(&mut old, &folders, i64::try_from(messages).unwrap());

        let opencode = root.join("opencode.db");
        Connection::open(&opencode)
            .unwrap()
            .execute_batch(
                "CREATE TABLE session (id TEXT PRIMARY KEY, parent_id TEXT, time_updated INTEGER NOT NULL);
                 CREATE TABLE session_v2 (id TEXT PRIMARY KEY, parent_id TEXT, time_updated INTEGER NOT NULL);
                 INSERT INTO session VALUES ('only-oc1', NULL, 1);
                 INSERT INTO session_v2 VALUES ('oc2-chat', NULL, 60);",
            )
            .unwrap();

        let engine = Arc::new(RunEngine {
            old_store_path: old_path,
            module: Arc::new(ContextDb::create_for_tests(&root.join("mc.db")).unwrap()),
            session_store: root.join("sessions.db"),
            journal: Arc::new(Journal::in_memory()),
            copies: Default::default(),
        });
        drop(Store::open(&engine.session_store).unwrap());
        let backend = Arc::new(FixtureBackend {
            engine,
            folder: folders[0].clone(),
            listings: Listings { messages, opencode },
            list: sealed_list(messages, messages),
            list_reads: AtomicUsize::new(0),
        });
        let service = Service::new(backend.clone());
        Self {
            dir,
            folders,
            old,
            backend,
            service,
        }
    }

    fn db(&self) -> Connection {
        open_connection(&self.dir.path().join("mc.db"), Default::default()).unwrap()
    }

    fn old_hashes(&self) -> [[u8; 32]; 2] {
        // The open writer keeps the WAL present and the fixture has committed
        // payload in it, so neither hash can silently stand for a missing file.
        ["context.db", "context.db-wal"].map(|name| {
            let bytes = fs::read(self.dir.path().join(name)).unwrap();
            assert!(!bytes.is_empty(), "empty fixture file: {name}");
            Sha256::digest(bytes).into()
        })
    }

    async fn call(&self, request: &Request) -> Vec<u8> {
        let before = self.old_hashes();
        let bytes = serde_json::to_vec(request).unwrap();
        let method = serde_json::from_slice::<Value>(&bytes).unwrap()["method"].clone();
        let reply = self.service.handle(Caller::Prefrontal, &bytes).await;
        assert_eq!(
            self.old_hashes(),
            before,
            "{method} changed the old main file or WAL"
        );
        reply.unwrap_or_else(|error| panic!("{method}: {error:?}"))
    }

    async fn done<T: DeserializeOwned>(&self, request: &Request) -> (Vec<u8>, T) {
        tokio::time::timeout(Duration::from_secs(300), async {
            loop {
                let bytes = self.call(request).await;
                match decode::<WorkReply<T>>(&bytes) {
                    WorkReply::Done { done } => return (bytes, done),
                    WorkReply::Running { retry_after_ms, .. } => {
                        tokio::time::sleep(Duration::from_millis(retry_after_ms)).await;
                    }
                }
            }
        })
        .await
        .expect("import did not settle")
    }

    fn project(&self, index: usize) -> Request {
        Request::Project(ProjectParams {
            import_id: format!("knowledge-{index}"),
            project_id: format!("project-{index}"),
            folders: vec![self.folders[index].to_str().unwrap().into()],
            old_projects: Vec::new(),
        })
    }

    fn run(&self, floor: u64, raw: bool) -> Request {
        let messages = if raw {
            1
        } else {
            self.backend.listings.messages
        };
        let list = if raw {
            sealed_list(1, 0)
        } else {
            self.backend.list.clone()
        };
        Request::Run(
            serde_json::from_value(json!({
                "import_id":"chat-import", "project_id":"project-0", "agent_id":"alfonso",
                "source":source(raw),
                "destination":{
                    "harness": if raw { "pi" } else { "opencode2" },
                    "session": if raw { "raw-destination" } else { TARGET },
                    "runner":"thalamus", "session_ref":"opaque-session-ref"
                },
                "list":{"served_by":"destination","id":"installed","messages":messages,
                        "bytes":list.len(),"sha256":format!("{:x}", Sha256::digest(&list))},
                "floor": floor,
            }))
            .unwrap(),
        )
    }

    /// Every operation reads the same private copy of the old store.
    fn assert_one_copy(&self) {
        assert_eq!(copies_on_disk(self.dir.path()), 1);
    }

    /// Drop everything that holds the module's state, as its end does. The
    /// private copy goes with it.
    fn stop(self) {
        let Self {
            dir,
            backend,
            service,
            ..
        } = self;
        drop((service, backend));
        assert_eq!(copies_on_disk(dir.path()), 0);
    }
}

fn copies_on_disk(dir: &Path) -> usize {
    fs::read_dir(dir)
        .unwrap()
        .filter(|entry| {
            let name = entry.as_ref().unwrap().file_name();
            name.to_string_lossy().starts_with("mc-import-snapshot-")
        })
        .count()
}

fn decode<T: DeserializeOwned>(bytes: &[u8]) -> T {
    serde_json::from_slice::<Reply<T>>(bytes).unwrap().result
}

fn scalar<T: rusqlite::types::FromSql>(db: &Connection, sql: &str) -> T {
    db.query_row(sql, [], |row| row.get(0)).unwrap()
}

fn source(raw: bool) -> Value {
    if raw {
        json!({"harness":"pi","session":"pi-chat"})
    } else {
        json!({"harness":"opencode2","session":CHAT})
    }
}

fn check_request(raw: bool) -> Request {
    Request::Check(
        serde_json::from_value(json!({
            "import_id":"chat-import", "project_id":"project-0", "agent_id":"alfonso",
            "source":source(raw),
        }))
        .unwrap(),
    )
}

fn seed(old: &mut Connection, folders: &[PathBuf; 2], messages: i64) {
    let tx = old.transaction().unwrap();
    for (folder, (memory, sessions)) in folders.iter().zip([
        (
            "Project A constraint",
            [(CHAT, "opencode2"), ("only-oc1", "opencode")],
        ),
        (
            "Project B constraint",
            [("pi-chat", "pi"), ("omp-chat", "omp")],
        ),
    ]) {
        let hash = format!("{:x}", md5::compute(folder.to_str().unwrap()));
        let key = format!("dir:{}", &hash[..12]);
        tx.execute(
            "INSERT INTO memories(project_path, category, content, normalized_hash,
                     first_seen_at, created_at, updated_at, last_seen_at)
                     VALUES (?1, 'CONSTRAINTS', ?2, ?2, 1, 1, 1, 1)",
            params![key, memory],
        )
        .unwrap();
        for (session, harness) in sessions {
            tx.execute(
                "INSERT INTO session_projects(session_id,harness,project_path,updated_at)
                         VALUES (?1,?2,?3,1)",
                params![session, harness, key],
            )
            .unwrap();
        }
    }
    tx.execute_batch(
        "INSERT INTO user_memories(content, promoted_at, created_at, updated_at)
                       VALUES ('User preference one',1,1,1), ('User preference two',1,1,1);
                     INSERT INTO tags(session_id,harness,tag_number,type,message_id)
                       VALUES ('only-oc1','opencode',1,'message','old-v1:p0'),
                              ('omp-chat','omp',7,'message','old-omp:p0');
                     INSERT INTO notes(session_id,harness,content,created_at,updated_at)
                       VALUES ('oc2-chat','opencode2','A session note',1,1);",
    )
    .unwrap();
    tx.execute(
        "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<?1)
             INSERT INTO tags(session_id,harness,tag_number,type,message_id)
             SELECT ?2,'opencode2',i,'message',printf('m%d:p0',i) FROM n",
        params![messages, CHAT],
    )
    .unwrap();
    tx.execute(
        "INSERT INTO pending_ops(session_id,harness,tag_id,operation)
             SELECT session_id,harness,tag_number,'drop' FROM tags WHERE session_id=?1 AND tag_number=?2",
        params![CHAT, messages],
    )
    .unwrap();
    // Cover the earlier messages with summaries and leave the last message raw.
    let width = if messages >= 1_000 { 1_000 } else { 1 };
    for (i, start) in (1..messages).step_by(width).enumerate() {
        let end = (start + width as i64 - 1).min(messages - 1);
        tx.execute("INSERT INTO compartments(session_id,harness,sequence,start_message,end_message,
                     start_message_id,end_message_id,title,content,p1,created_at)
                     VALUES (?1,'opencode2',?2,?3,?4,?5,?6,'Imported title','Imported history','Imported history',1)",
                     params![CHAT, i as i64 + 1, start, end, format!("m{start}"), format!("m{end}")]).unwrap();
    }
    tx.execute("WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<?1)
             INSERT INTO message_history_fts(session_id,message_ordinal,message_id,role,content)
             SELECT ?2,i,printf('m%d',i),'user',printf('Searchable text for fixture message %d',i) FROM n",
             params![messages, CHAT]).unwrap();
    tx.execute(
        "INSERT INTO message_fts_rowid_map(session_id,message_ordinal,fts_rowid,message_time_ms)
                SELECT session_id,message_ordinal,rowid,message_ordinal FROM message_history_fts",
        [],
    )
    .unwrap();
    tx.commit().unwrap();
}

struct Listings {
    messages: u64,
    opencode: PathBuf,
}

#[async_trait::async_trait]
impl ListingPages for Listings {
    async fn page(&self, feed: Feed, after: Option<&str>, _: u16) -> Result<Value, Refusal> {
        assert_eq!(after, None, "each fixture feed fits on one provider page");
        let body = match feed {
            Feed::Opencode2 => json!({
                "source":{"state":"ok","location":self.opencode,"skipped":0},
                "sessions":[{"session":CHAT,"title":"Archived work","folder":"/work-a",
                    "created_at_ms":1,"updated_at_ms":60,"message_count":self.messages,
                    "subagent":"no","writer_version":"2.4.5","supported":true,
                    "unsupported":null,"installed":null}], "next":null
            }),
            Feed::Pi => json!({
                "source":{"state":"ok","location":"/listing/pi/sessions","skipped":0},
                "sessions":[{"session":"pi-chat","title":"Raw chat","folder":"/work-b",
                    "created_at_ms":2,"updated_at_ms":30,"message_count":1,
                    "subagent":"no","writer_version":null,"supported":true,
                    "unsupported":null,"installed":null}], "next":null
            }),
            Feed::OhMyPi => json!({"chats":[
                {"session":"omp-chat","path":"/listing/omp/a.jsonl","sha256":"f9","bytes":480,
                 "folder":"/work-b","created_at_ms":3,"updated_at_ms":40,"message_count":1,
                 "subagent":"no","supported":true}
            ]}),
        };
        Ok(body)
    }
}

fn sealed_list(messages: u64, floor: u64) -> Arc<[u8]> {
    let rows: Vec<_> = (1..=messages)
        .map(|i| {
            json!({
                "mid":format!("m{i}"), "source_mid":format!("m{i}"), "entry":i,
                "parts":[{"part":"text","kind":"text","edit_id":"text"}], "numbers":[{"part":0,"number":floor+i}],
            })
        })
        .collect();
    serde_json::to_vec(
        &json!({"messages":rows, "source_runner_entries":false, "tag_floor":floor,
            "newest":{"entry": messages, "mid":format!("m{messages}")}
        }),
    )
    .unwrap()
    .into()
}

struct FixtureBackend {
    engine: Arc<RunEngine>,
    folder: PathBuf,
    listings: Listings,
    list: Arc<[u8]>,
    list_reads: AtomicUsize,
}

// Daemon requests cannot reach these handlers without a production Backend.
// Assemble them here so the requests still use real decoding, replay, SQL,
// and view building, without starting a daemon or the listing providers.
#[async_trait::async_trait]
impl Backend for FixtureBackend {
    async fn scan(&self, params: ScanParams) -> Result<ScanReply, Refusal> {
        scan::scan(
            params,
            &self.listings,
            &self.engine.old_store_path,
            self.engine.module.clone(),
        )
        .await
    }

    async fn projects(&self) -> Result<ProjectsReply, Refusal> {
        projects::projects(
            &self.listings,
            &self.engine.old_store_path,
            self.engine.module.clone(),
        )
        .await
    }

    async fn check(&self, params: CheckParams) -> Result<CheckReply, Refusal> {
        check::check(
            params,
            &self.engine.old_store_path,
            self.engine.module.clone(),
        )
        .await
    }

    async fn load_reply(
        &self,
        request: &WriteRequest,
        key: &ReplyKey,
    ) -> Result<Option<StoredReply>, Refusal> {
        if let WriteRequest::Run(request) = request {
            return self.engine.load_reply(request).await;
        }
        Ok(self
            .engine
            .module
            .with_connection(|db| {
                db.query_row(
                    "SELECT request_digest, reply FROM mc_import_replies
             WHERE op=?1 AND import_id=?2 AND key_scope=?3 AND key_session=?4",
                    params![key.op, key.import_id, key.scope, key.session],
                    |row| {
                        Ok(StoredReply {
                            digest: row.get(0)?,
                            bytes: row.get(1)?,
                        })
                    },
                )
                .optional()
            })
            .unwrap())
    }

    async fn project(&self, params: &ProjectParams) -> Result<ProjectDone, Refusal> {
        project::project(
            params.clone(),
            &self.engine.old_store_path,
            self.engine.module.clone(),
            &self.engine.copies,
        )
        .await
    }

    async fn run(&self, request: &RunParams, digest: &str) -> Result<Vec<u8>, Refusal> {
        let raw = request.source.harness == "pi";
        let body = if raw {
            sealed_list(1, 0)
        } else {
            self.list.clone()
        };
        let dest = &request.destination;
        let route = Route {
            session: SessionRef::new(&dest.runner, &dest.harness, &dest.session),
            project: Some(Project {
                id: request.project_id.clone(),
                root: self.folder.to_str().unwrap().into(),
            }),
            workdir: None,
            paying_agent: None,
            chat_scope: None,
            agent_id: Some(request.agent_id.clone()),
        };
        let mut setup = SetupRequest::new(
            "head",
            ModelRef::new("fixture", "no-model"),
            110_000,
            10_000,
            ProviderRules::new(SignedParts::None, EditCost::Suffix),
            vec![],
            1,
        );
        setup.newest = Some(Cursor::new(
            request.list.messages,
            format!("m{}", request.list.messages),
            "fixture-digest",
        ));
        let db = self.engine.module.clone();
        self.engine
            .run(
                request.clone(),
                digest.into(),
                || async {
                    self.list_reads.fetch_add(1, Ordering::Relaxed);
                    let list = list::read(dest, &request.list, ListFormat::Thalamus, |page| {
                        let offset = page["offset"].as_u64().unwrap() as usize;
                        let limit = page["limit"].as_u64().unwrap() as usize;
                        let end = (offset + limit).min(body.len());
                        std::future::ready(Ok(serde_json::to_vec(&json!({
                            "list_id": page["list_id"], "offset": offset,
                            "data_base64": STANDARD.encode(&body[offset..end]),
                            "next_offset": (end < body.len()).then_some(end),
                        }))
                        .unwrap()))
                    })
                    .await
                    .unwrap_or_else(|error| panic!("sealed fixture list was refused: {error:?}"));
                    Ok(RunList {
                        list,
                        opencode_db: None,
                    })
                },
                move |input| view::build(db, &Settings::default().into(), &route, &setup, input),
            )
            .await
    }

    async fn store_project_reply(
        &self,
        key: &ReplyKey,
        reply: &StoredReply,
    ) -> Result<(), Refusal> {
        self.engine
            .module
            .with_connection(|db| {
                db.execute(
            "INSERT INTO mc_import_replies(op,import_id,key_scope,key_session,request_digest,reply)
             VALUES (?1,?2,?3,?4,?5,?6)",
            params![key.op, key.import_id, key.scope, key.session, reply.digest, reply.bytes],
        )
            })
            .unwrap();
        Ok(())
    }
}

#[tokio::test]
async fn both_legacy_schemas_drive_all_four_ops_without_writes() {
    for schema in [95, 105] {
        for writer_held in [false, true] {
            let fixture = Fixture::new(schema, 2);
            if writer_held {
                fixture
                    .old
                    .execute_batch(
                        "BEGIN IMMEDIATE;
                     INSERT INTO tags(session_id,harness,tag_number,type,message_id)
                     VALUES ('oc2-chat','opencode2',999,'message','uncommitted:p0');",
                    )
                    .unwrap();
            }
            let scan_request = Request::Scan(ScanParams::default());
            let scan: ScanReply = decode(&fixture.call(&scan_request).await);
            assert_eq!(scan.store.state, StoreState::Plugin);
            assert_eq!(scan.store.schema, Some(i64::from(schema)));
            assert_eq!(scan.opencode1_chats, Some(1));
            assert_eq!(
                scan.chats
                    .iter()
                    .map(|chat| chat.session.as_str())
                    .collect::<Vec<_>>(),
                [CHAT, "omp-chat", "pi-chat"]
            );
            assert_eq!(
                scan.chats[0]
                    .history
                    .as_ref()
                    .map(|h| (h.summaries, h.highest_tag)),
                Some((1, 2))
            );
            assert_eq!(
                scan.chats[1].history.as_ref().map(|h| h.highest_tag),
                Some(7)
            );
            assert!(scan.chats[2].history.is_none());
            assert!(scan.next.is_none());

            let check: CheckReply = decode(&fixture.call(&check_request(false)).await);
            assert_eq!((check.floor, check.summaries), (2, 1));
            let raw_check: CheckReply = decode(&fixture.call(&check_request(true)).await);
            assert_eq!((raw_check.floor, raw_check.summaries), (0, 0));
            let mut db = fixture.db();
            assert_eq!(
                scalar::<u32>(&db, "SELECT count(*) FROM mc_import_replies"),
                0
            );

            let (_, a): (_, ProjectDone) = fixture.done(&fixture.project(0)).await;
            let (_, b): (_, ProjectDone) = fixture.done(&fixture.project(1)).await;
            assert_eq!((a.memories, a.user_memories, a.notes), (1, 2, 0));
            assert_eq!(
                (b.memories, b.user_memories, b.already_present.user_memories),
                (1, 0, 2)
            );
            assert_eq!(
                scalar::<String>(
                    &db,
                    "SELECT group_concat(owner_id || ':' || content, ';')
                FROM (SELECT * FROM memories WHERE level='project' ORDER BY owner_id)"
                ),
                "project-0:Project A constraint;project-1:Project B constraint"
            );
            assert_eq!(
                scalar::<u32>(
                    &db,
                    "SELECT count(*) FROM memories WHERE level='global' AND owner_id='self'"
                ),
                2
            );
            fixture.assert_one_copy();

            let (_, run): (_, RunDone) = fixture.done(&fixture.run(check.floor, false)).await;
            assert_eq!(
                (run.summaries, run.summaries_left_out, run.tail_messages),
                (1, 0, 1)
            );
            assert_eq!((run.queued_drops_applied, run.tag_checkpoint), (1, 4));
            assert!(run.view.edits.iter().any(|edit| matches!(&edit.op,
                EditOp::Cut { through, .. } if through == "m1")));
            assert!(run.view.edits.iter().any(|edit| matches!(&edit.op,
                EditOp::Drop { mid, part: Some(part) } if mid == "m2" && part == "text")));
            assert_eq!(
                scalar::<String>(
                    &db,
                    "SELECT content FROM notes WHERE session_id='destination-chat'"
                ),
                "A session note"
            );
            assert_eq!(scalar::<u32>(&db, "SELECT count(*) FROM pending_ops"), 0);
            let found = mc_module::search::run(
                &mut db,
                &mc_module::search::Scope {
                    harness: "opencode2",
                    session: TARGET,
                    project: Some("project-0"),
                    workspace: None,
                    agent: None,
                    memory_reader: Default::default(),
                    cutoff: i64::MAX,
                    visible_messages: None,
                    visible_summaries: Vec::new(),
                    seen: &Default::default(),
                    memory_enabled: false,
                    git_commits_enabled: false,
                    git_repository: None,
                    semantic: None,
                },
                &json!({"query":"Imported history", "sources":["message"]}),
            )
            .unwrap();
            assert!(
                found.contains("range=1-1 match=fts title=Imported title"),
                "{found}"
            );

            let (_, raw): (_, RunDone) = fixture.done(&fixture.run(raw_check.floor, true)).await;
            assert_eq!(
                (raw.summaries, raw.tail_messages, raw.tag_checkpoint),
                (0, 1, 1)
            );
            assert!(!raw
                .view
                .edits
                .iter()
                .any(|edit| matches!(edit.op, EditOp::Cut { .. } | EditOp::Drop { .. })));
            fixture.assert_one_copy();

            let scan: ScanReply = decode(&fixture.call(&scan_request).await);
            assert_eq!(scan.chats[0].reason, Some(ScanReason::Imported));
            assert_eq!(
                scan.chats[0].imported.as_ref().unwrap().session_ref,
                "opaque-session-ref"
            );
            assert_eq!(scan.chats[2].reason, Some(ScanReason::Imported));
            if writer_held {
                fixture.old.execute_batch("ROLLBACK").unwrap();
            }
            fixture.stop();
        }
    }
}

#[tokio::test]
async fn identical_repeats_return_stored_bytes_without_redoing_work() {
    let fixture = Fixture::new(105, 2);
    let project = fixture.project(0);
    let run = fixture.run(2, false);
    let (project_reply, _): (_, ProjectDone) = fixture.done(&project).await;
    let (run_reply, _): (_, RunDone) = fixture.done(&run).await;

    let db = fixture.db();
    let sessions = Connection::open(&fixture.backend.engine.session_store).unwrap();
    let versions = || [&db, &sessions].map(|conn| scalar::<i64>(conn, "PRAGMA data_version"));
    let before = versions();
    // The identical project request can only succeed by replay: probing its
    // original folder again now fails. A run replay likewise must not page.
    fs::remove_dir(&fixture.folders[0]).unwrap();
    let reads_before = fixture.backend.list_reads.load(Ordering::Relaxed);
    assert_eq!(reads_before, 1);
    assert_eq!(fixture.call(&project).await, project_reply);
    assert_eq!(fixture.call(&run).await, run_reply);
    assert_eq!(
        fixture.backend.list_reads.load(Ordering::Relaxed),
        reads_before
    );
    assert_eq!(versions(), before, "a repeat committed a store change");
}

#[ignore = "reports scale observations; not a timing gate"]
#[tokio::test]
async fn report_import_limits_on_a_generated_100k_message_chat() {
    for schema in [95, 105] {
        let fixture = Fixture::new(schema, LONG_CHAT);
        let old_hashes = fixture.old_hashes();
        let started = Instant::now();
        let backup = snapshot::take(
            &fixture.backend.engine.old_store_path,
            &fixture.backend.engine.module,
        )
        .unwrap()
        .unwrap();
        let snapshot_time = started.elapsed();
        let snapshot_bytes = fs::metadata(backup.path()).unwrap().len();
        drop(backup);
        assert_eq!(fixture.old_hashes(), old_hashes);

        let gate = fixture.backend.engine.journal.gate().clone();
        let (stop, observe) = std::sync::mpsc::channel::<()>();
        // Watch the public gate, not the request deadline: a running reply
        // can return long before the import releases the source/destination.
        let observer = std::thread::spawn(move || {
            let mut first_held = None;
            let mut longest = Duration::ZERO;
            loop {
                let now = Instant::now();
                if gate.check_any_runner("opencode2", CHAT).is_err() {
                    let start = *first_held.get_or_insert(now);
                    longest = longest.max(now - start);
                } else {
                    first_held = None;
                }
                if !matches!(
                    observe.recv_timeout(Duration::from_millis(1)),
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout)
                ) {
                    return longest;
                }
            }
        });
        let started = Instant::now();
        #[cfg(feature = "context-db-timing")]
        let meter = mc_module::import::timing::Meter::for_path(fixture.dir.path().join("mc.db"));
        let request = fixture.run(LONG_CHAT, false);
        let run = fixture.done(&request);
        #[cfg(feature = "context-db-timing")]
        let ((_, imported), turns): ((_, RunDone), usize) =
            concurrent::alongside(&fixture, run).await;
        #[cfg(not(feature = "context-db-timing"))]
        let (_, imported): (_, RunDone) = run.await;
        let run_time = started.elapsed();
        stop.send(()).unwrap();
        let longest_hold = observer.join().unwrap();

        assert_eq!(
            (
                imported.summaries,
                imported.tail_messages,
                imported.tag_checkpoint,
                imported.queued_drops_applied,
            ),
            (100, 1, 2 * LONG_CHAT, 1)
        );
        let conn = fixture.db();
        assert_eq!(
            scalar::<i64>(
                &conn,
                "SELECT count(*) FROM tags WHERE session_id='destination-chat'"
            ),
            LONG_CHAT as i64
        );
        assert_eq!(
            scalar::<i64>(
                &conn,
                "SELECT count(*) FROM message_history_fts WHERE session_id='destination-chat'"
            ),
            LONG_CHAT as i64
        );
        fixture.assert_one_copy();
        #[cfg(feature = "context-db-timing")]
        {
            let samples = meter.samples();
            assert!(samples.len() >= 2_000, "the meter missed copy transactions");
            let (phase, longest) = samples.iter().max_by_key(|(_, elapsed)| *elapsed).unwrap();
            println!("schema={schema} copy_transactions={} longest_write_transaction_ms={:.3} phase={phase:?} concurrent_turns={turns}", samples.len(), longest.as_secs_f64()*1000.0);
            assert!(
                *longest <= Duration::from_millis(250),
                "single import write transaction exceeded 250 ms"
            );
        }
        println!("schema={schema} messages={LONG_CHAT} summaries={} tag_rows={LONG_CHAT} search_rows={LONG_CHAT} \
                  longest_observed_chat_hold_ms={:.3} snapshot_ms={:.3} snapshot_bytes={snapshot_bytes} run_poll_ms={:.3}",
            imported.summaries, longest_hold.as_secs_f64()*1000.0,
            snapshot_time.as_secs_f64()*1000.0, run_time.as_secs_f64()*1000.0);
        drop(conn);
        fixture.stop();
    }
}

#[tokio::test]
async fn projects_without_folder_ids_bring_memories_by_old_projects() {
    let fixture = Fixture::new(105, 2);
    // The fixture listings name `/work-a` and `/work-b`, which don't exist on
    // disk, so neither project has an offered `folder`.
    let listed: ProjectsReply = decode(&fixture.call(&Request::Projects(Default::default())).await);
    assert!(listed.projects.is_empty(), "{listed:?}");
    assert_eq!(listed.projects_without_folder.len(), 2);
    assert_eq!(listed.without_folder.memories, 2);
    let row_a = listed
        .projects_without_folder
        .iter()
        .find(|row| row.folders.iter().any(|folder| folder == "/work-a"))
        .expect("a row for /work-a")
        .clone();
    assert_eq!(row_a.memories, 1);
    assert!(row_a
        .missing_folders
        .iter()
        .all(|f| row_a.folders.contains(f)));
    assert!(row_a
        .unreachable_folders
        .iter()
        .all(|f| row_a.folders.contains(f)));
    assert!(row_a
        .missing_folders
        .iter()
        .all(|f| !row_a.unreachable_folders.contains(f)));

    let by_id = Request::Project(ProjectParams {
        import_id: "import-by-id".into(),
        project_id: "project-by-id".into(),
        folders: Vec::new(),
        old_projects: vec![row_a.id.clone()],
    });
    let (first_bytes, first): (_, ProjectDone) = fixture.done(&by_id).await;
    assert_eq!(first.memories, 1, "{first:?}");
    // Repeating the same request replays the stored bytes.
    assert_eq!(fixture.call(&by_id).await, first_bytes);

    // Changing only `old_projects` under the same import and project ids is a
    // request conflict.
    let mut changed = by_id.clone();
    if let Request::Project(params) = &mut changed {
        params.old_projects.push("dir:000000000000".into());
    }
    let error = fixture
        .service
        .handle(Caller::Prefrontal, &serde_json::to_vec(&changed).unwrap())
        .await
        .unwrap_err();
    assert_eq!(error.code, "request_conflict");

    // The copied project is no longer listed as having work left to bring,
    // while the other one still is.
    let after: ProjectsReply = decode(&fixture.call(&Request::Projects(Default::default())).await);
    assert!(after.projects.is_empty());
    assert_eq!(after.projects_without_folder.len(), 1);
    assert_ne!(after.projects_without_folder[0].id, row_a.id);
    assert_eq!(after.without_folder.memories, 1);
    fixture.assert_one_copy();
}
