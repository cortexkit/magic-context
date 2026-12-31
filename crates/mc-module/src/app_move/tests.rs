use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use cortexkit_role_compaction::wire::Refusal;
use rusqlite::{params, Connection};
use serde_json::{json, Value};

use crate::client::ClientError;
use crate::context_db::ContextDb;
use crate::import::scan::{Feed, ListingPages};
use crate::legacy_projects::key::{directory_key, with_git, GIT_TIMEOUT};

use super::engine::Engine;
use super::personal::{self, Personal};
use super::state;
use super::unmanaged::{Ensured, Removed, Unmanaged};
use crate::agent_data::gate::import_holds::{ImportClaim, ImportGuard};
use crate::agent_data::Journal;

mod chats;
mod entorhinal;
mod lists;
mod preservation;
mod rehearsal;
mod retries;
mod rules;
mod samples;
mod second;
mod settings;

const ID: &str = "mv_synthetic";

/// Takes a chat's name as the served module does.
fn hold(
    journal: &Journal,
    source: (String, String),
    move_id: &str,
    claim: ImportClaim,
) -> Result<Option<ImportGuard>, Refusal> {
    journal
        .admit_import(source, move_id, || Ok(((), Some(claim))))
        .map(|(_, guard)| guard)
        .map_err(|error| {
            if error.code == "chat_held" {
                super::busy()
            } else {
                error
            }
        })
}

/// The store as the module serves it: a held chat's saves are refused.
fn fenced_store(path: &Path, journal: &Journal) -> Arc<crate::store::Store> {
    let store = crate::store::Store::open(path).unwrap();
    let gate = Arc::clone(journal.gate());
    store.set_save_fence(Box::new(move |key| gate.save_allowed(key)));
    Arc::new(store)
}

struct Fake {
    journal: Arc<Journal>,
    db: PathBuf,
    chats: Mutex<BTreeMap<&'static str, Vec<Value>>>,
    created: Mutex<BTreeSet<String>>,
    ensured: Mutex<Vec<String>>,
    removed: Mutex<Vec<String>>,
    removal_reply: Mutex<Option<Removed>>,
    busy_checkpoint: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    before_chat_commit: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    listing_refused: AtomicBool,
    personal: Mutex<Option<Arc<PersonalCall>>>,
    interrupted: Mutex<Option<&'static str>>,
    deny_backend: AtomicBool,
}

type PersonalCall = dyn Fn(&str, &Value) -> Result<Vec<u8>, ClientError> + Send + Sync;

#[async_trait::async_trait]
impl Personal for Fake {
    async fn personal(&self, method: &str, params: &Value) -> Result<Vec<u8>, ClientError> {
        assert!(
            !self.deny_backend.load(Ordering::SeqCst),
            "called the runner: {method}"
        );
        let response = self.personal.lock().unwrap().clone();
        if let Some(response) = response {
            response(method, params)
        } else {
            Err(ClientError::refused(
                "not_in_app",
                "The synthetic chat is missing.",
            ))
        }
    }

    fn hold(
        &self,
        source: (String, String),
        move_id: &str,
        claim: ImportClaim,
    ) -> Result<Option<ImportGuard>, Refusal> {
        hold(&self.journal, source, move_id, claim)
    }

    fn chat_checkpoint(&self, stage: &str) -> Result<(), Refusal> {
        if stage == "before_checkpoint" {
            let action = self.before_chat_commit.lock().unwrap().take();
            if let Some(action) = action {
                action();
            }
        }
        let mut interrupted = self.interrupted.lock().unwrap();
        if *interrupted == Some(stage) {
            interrupted.take();
            return Err(Refusal::new("internal", "Synthetic interruption.", None));
        }
        Ok(())
    }
}

#[async_trait::async_trait]
impl ListingPages for Fake {
    async fn page(&self, feed: Feed, after: Option<&str>, _limit: u16) -> Result<Value, Refusal> {
        assert!(
            !self.deny_backend.load(Ordering::SeqCst),
            "asked an app to list chats"
        );
        assert!(after.is_none());
        let chats = self.chats.lock().unwrap();
        let sessions = chats.get(feed.request_harness()).ok_or_else(|| {
            self.listing_refused.store(true, Ordering::SeqCst);
            Refusal::new("not_ready", "The listing is not available yet.", None)
        })?;
        Ok(json!({"source":{"state":"ok","location":self.db},"sessions":sessions,"next":null}))
    }
}

#[async_trait::async_trait]
impl Unmanaged for Fake {
    fn before_project_checkpoint(&self) -> Result<(), Refusal> {
        if let Some(at_checkpoint) = self.busy_checkpoint.lock().unwrap().take() {
            at_checkpoint();
            return Err(super::busy());
        }
        Ok(())
    }
    async fn ensure(&self, path: &str) -> Result<Ensured, Refusal> {
        assert!(
            !self.deny_backend.load(Ordering::SeqCst),
            "asked for a project"
        );
        if !Path::new(path).is_dir() {
            return Err(Refusal::new(
                "root_not_found",
                "The synthetic folder is missing.",
                None,
            ));
        }
        let name = Path::new(path).file_name().unwrap().to_str().unwrap();
        self.ensured.lock().unwrap().push(name.to_owned());
        if name == "home" {
            return Err(Refusal::new(
                "unmanaged_folder_excluded",
                "This folder can't have a project.",
                Some(json!({"reason":"home"})),
            ));
        }
        let project_id = format!("pj-{name}");
        let unmanaged = name != "managed";
        let created = unmanaged && self.created.lock().unwrap().insert(project_id.clone());
        Ok(Ensured {
            project_id,
            path: path.into(),
            unmanaged,
            created,
        })
    }

    async fn remove(&self, projects: &[String]) -> Result<Removed, Refusal> {
        assert!(
            !self.deny_backend.load(Ordering::SeqCst),
            "asked to remove projects"
        );
        self.removed.lock().unwrap().extend_from_slice(projects);
        Ok(self
            .removal_reply
            .lock()
            .unwrap()
            .take()
            .unwrap_or_else(|| Removed {
                removed: projects.to_vec(),
                kept: Vec::new(),
            }))
    }
}

struct Fixture {
    dir: tempfile::TempDir,
    db: Arc<ContextDb>,
    old: PathBuf,
    fake: Arc<Fake>,
    store: Arc<crate::store::Store>,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(ContextDb::create(&dir.path().join("mc.db")).unwrap());
        let old = dir.path().join("context.db");
        let journal = Arc::new(Journal::in_memory());
        let store = fenced_store(&dir.path().join("sessions.db"), &journal);
        let fake = Arc::new(Fake {
            journal,
            db: dir.path().join("opencode.db"),
            chats: Mutex::new(BTreeMap::from([("opencode2", vec![]), ("pi", vec![])])),
            created: Mutex::default(),
            ensured: Mutex::default(),
            removed: Mutex::default(),
            removal_reply: Mutex::default(),
            busy_checkpoint: Mutex::default(),
            before_chat_commit: Mutex::default(),
            listing_refused: AtomicBool::default(),
            personal: Mutex::default(),
            interrupted: Mutex::default(),
            deny_backend: AtomicBool::default(),
        });
        Self {
            dir,
            db,
            old,
            fake,
            store,
        }
    }

    fn legacy(&self) -> Connection {
        let conn = crate::retire::metadata::test_guard::open(&self.old).unwrap();
        conn.execute_batch(&crate::context_db::FRESH_SCHEMA.replace(":applied_at", "0"))
            .unwrap();
        conn
    }

    fn engine(&self) -> Arc<Engine> {
        let mut engine = Engine::new(
            self.db.clone(),
            self.store.clone(),
            self.old.clone(),
            self.fake.clone(),
        );
        engine.auto_start = false;
        Arc::new(engine)
    }

    fn dest(&self) -> Connection {
        crate::retire::metadata::test_guard::open(&self.db.path).unwrap()
    }

    fn folder(&self, name: &str) -> PathBuf {
        let folder = self.dir.path().join(name);
        std::fs::create_dir(&folder).unwrap();
        folder
    }

    fn listed(&self, app: &'static str, session: &str, folder: &Path, unsupported: bool) {
        self.fake.chats.lock().unwrap().get_mut(app).unwrap().push(json!({
            "session":session,"title":format!("Chat {session}"),"folder":folder,"created_at_ms":1,
            "updated_at_ms":2,"message_count":12,"subagent":"no","supported":!unsupported,
            "unsupported":if unsupported { json!({"code":"future_layout"}) } else { Value::Null },
        }));
    }

    fn bind(&self, old: &Connection, app: &'static str, session: &str, folder: &Path, key: &str) {
        old.execute("INSERT INTO session_projects(session_id,harness,project_path,updated_at) VALUES (?1,?2,?3,1)",
            params![session, app, key]).unwrap();
        self.listed(app, session, folder, false);
    }

    fn seed_one(&self, old: &Connection, name: &str, id: i64) -> String {
        let folder = self.folder(name);
        let key = directory_key(&folder);
        self.bind(old, "pi", name, &folder, &key);
        memory(old, id, &key, name, "active");
        key
    }
}

fn memory(conn: &Connection, id: i64, key: &str, text: &str, status: &str) {
    conn.execute("INSERT INTO memories(id,project_path,category,content,normalized_hash,status,
        first_seen_at,created_at,updated_at,last_seen_at) VALUES (?1,?2,'CONSTRAINTS',?3,?3,?4,1,1,1,1)",
        params![id,key,text,status]).unwrap();
}

fn git(path: &Path, args: &[&str]) {
    let result = std::process::Command::new("git")
        .current_dir(path)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", path.join("unconfigured-git"))
        .args([
            "-c",
            "commit.gpgsign=false",
            "-c",
            "user.name=Synthetic",
            "-c",
            "user.email=synthetic@example.test",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(result.status.success(), "git {args:?}: {result:?}");
}

async fn request(engine: &Arc<Engine>, method: &str, params: Value) -> Result<Value, Refusal> {
    let body = serde_json::to_vec(&json!({"method":format!("app_move.{method}"),"params":params}))
        .unwrap();
    let bytes = engine.handle(&body).await?;
    let value: Value = serde_json::from_slice(&bytes).unwrap();
    Ok(value["result"].clone())
}

async fn start(engine: &Arc<Engine>) -> Value {
    request(
        engine,
        "start",
        json!({"move_id":ID,"apps":["opencode2","pi"]}),
    )
    .await
    .unwrap()
}

async fn ask(engine: &Arc<Engine>, method: &str) -> Value {
    request(engine, method, json!({"move_id":ID}))
        .await
        .unwrap()
}

async fn run(engine: &Arc<Engine>) -> Value {
    tokio::time::timeout(std::time::Duration::from_secs(30), engine.resume())
        .await
        .unwrap();
    ask(engine, "status").await["move"].clone()
}

fn count(db: &Connection, sql: &str) -> i64 {
    db.query_row(sql, [], |row| row.get(0)).unwrap()
}

fn tally(status: &Value, want: &str) -> (u64, u64, u64) {
    let row = status["account"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["kind"] == want)
        .unwrap();
    (
        row["old"].as_u64().unwrap(),
        row["brought"].as_u64().unwrap(),
        row["left"].as_u64().unwrap(),
    )
}

#[tokio::test]
async fn move_accounts_for_shared_projects_person_and_every_left_chat() {
    let f = Fixture::new();
    let old = f.legacy();
    let managed = f.seed_one(&old, "managed", 1);
    let a = f.folder("shared-a");
    git(&a, &["init", "-q"]);
    git(
        &a,
        &["commit", "-qm", "Initial synthetic commit", "--allow-empty"],
    );
    git(f.dir.path(), &["clone", "-q", "shared-a", "shared-b"]);
    let b = f.dir.path().join("shared-b");
    let shared = with_git(&a, GIT_TIMEOUT).unwrap();
    assert_eq!(shared, with_git(&b, GIT_TIMEOUT).unwrap());
    f.bind(&old, "opencode2", "shared-a", &a, &shared);
    f.bind(&old, "pi", "shared-b", &b, &shared);
    memory(&old, 2, &shared, "Archived shared memory", "archived");
    memory(&old, 3, &shared, "Active shared memory", "active");
    let home = f.seed_one(&old, "home", 4);
    let gone = f.dir.path().join("gone");
    let gone_key = directory_key(&gone);
    f.bind(&old, "pi", "gone", &gone, &gone_key);
    memory(&old, 5, &gone_key, "Folder no longer here", "active");
    old.execute(
        "INSERT INTO notes(type,project_path,status,content,created_at,updated_at)
        VALUES ('project',?1,'dismissed','Dismissed note',1,1)",
        [&managed],
    )
    .unwrap();
    old.execute("INSERT INTO primers(project_path,question,answer,created_at,updated_at) VALUES (?1,'Question','Answer',1,1)", [&managed]).unwrap();
    old.execute_batch("INSERT INTO user_memories(content,promoted_at,created_at,updated_at) VALUES ('User memory',1,1,1);
        INSERT INTO session_meta(session_id,harness,is_subagent) VALUES
          ('child','opencode',1),('unsupported','pi',0),('gone-chat','opencode',0),('omp','omp',0),('v1','opencode',0);
        INSERT INTO compartments(session_id,harness,sequence,start_message,end_message,title,content,created_at) VALUES
          ('child','opencode',1,1,2,'Child history','Summary',1),('shared-a','opencode',1,1,2,'History','Summary',1);
        INSERT INTO notes(type,session_id,harness,content,created_at,updated_at) VALUES
          ('session','child','opencode','Child note',1,1),('session','shared-b','pi','Waiting note',1,1);").unwrap();
    f.listed("pi", "unsupported", &a, true);
    Connection::open(&f.fake.db)
        .unwrap()
        .execute_batch(
            "CREATE TABLE session(id TEXT, parent_id TEXT, directory TEXT,time_updated INTEGER);
         INSERT INTO session VALUES ('v1',NULL,'',0);",
        )
        .unwrap();
    drop(old);
    let engine = f.engine();
    start(&engine).await;
    let state = run(&engine).await;
    assert_eq!(state["state"], "ready", "{state}");
    for (kind, expected) in [
        ("chat", (10, 0, 10)),
        ("summary", (2, 0, 2)),
        ("note", (2, 0, 2)),
        ("memory", (5, 3, 2)),
        ("archived_memory", (1, 1, 0)),
        ("dismissed_note", (1, 1, 0)),
        ("primer", (1, 1, 0)),
    ] {
        assert_eq!(tally(&state, kind), expected, "{kind}: {state}");
    }
    assert_eq!(
        count(
            &f.dest(),
            "SELECT count(*) FROM memories WHERE owner_id IN ('pj-shared-a','pj-shared-b')"
        ),
        4
    );
    let report = ask(&engine, "report").await;
    let report = report["left"].as_array().unwrap();
    let mut after = None::<String>;
    let mut paged = Vec::new();
    loop {
        let page = request(
            &engine,
            "report",
            json!({"move_id":ID,"limit":3,"after":after}),
        )
        .await
        .unwrap();
        paged.extend(page["left"].as_array().unwrap().iter().cloned());
        after = page["next"].as_str().map(str::to_owned);
        if after.is_none() {
            break;
        }
        assert!(paged.len() < report.len());
    }
    assert_eq!(&paged, report);
    for (name, reason, kind) in [
        (home.as_str(), "no_project", "memory"),
        (gone_key.as_str(), "folder_not_found", "memory"),
        ("child", "subagent", "summary"),
        ("v1", "other_app", "chat"),
        ("gone-chat", "not_in_app", "chat"),
        ("Chat unsupported", "cannot_read", "chat"),
        ("Chat shared-b", "not_in_app", "note"),
    ] {
        assert!(
            report.iter().any(|entry| entry["name"] == name
                && entry["reason"] == reason
                && entry["kind"] == kind),
            "{name}/{reason}/{kind}: {report:?}"
        );
    }
    assert_eq!(f.dest().query_row("SELECT json_extract(counts,'$.unsupported') FROM app_move_units WHERE source_key='unsupported'", [], |r| r.get::<_, String>(0)).unwrap(), "future_layout");
}

async fn advance_to(f: &Fixture, engine: &Arc<Engine>, stop: &str) {
    let mut prepared = None;
    for _ in 0..16 {
        let record = state::load(&f.dest(), ID).unwrap().unwrap();
        assert_eq!(record.state(), "running");
        if record.step == stop {
            return;
        }
        assert!(
            engine.advance(&record, &mut prepared).await.is_ok(),
            "step {} must succeed",
            record.step
        );
    }
    panic!("never reached {stop}");
}

#[tokio::test]
async fn move_account_finds_deleted_destinations_and_skipped_source_rows() {
    for skipped in [false, true] {
        let f = Fixture::new();
        let old = f.legacy();
        let key = f.seed_one(&old, "managed", 1);
        old.execute("INSERT INTO notes(type,project_path,content,created_at,updated_at) VALUES ('project',?1,'A note',1,1)", [key]).unwrap();
        drop(old);
        if skipped {
            f.dest()
                .execute_batch(
                    "CREATE TRIGGER skip_note BEFORE INSERT ON notes WHEN new.content='A note'
                                    BEGIN SELECT RAISE(IGNORE); END;",
                )
                .unwrap();
        }
        let engine = f.engine();
        start(&engine).await;
        advance_to(&f, &engine, "checking").await;
        if !skipped {
            assert_eq!(
                f.dest()
                    .execute("DELETE FROM memories WHERE content='managed'", [])
                    .unwrap(),
                1
            );
        }
        let status = run(&engine).await;
        let kind = if skipped { "note" } else { "memory" };
        assert_eq!(status["state"], "failed", "{status}");
        assert_eq!(status["problem"]["code"], "account_open", "{status}");
        assert_eq!(tally(&status, kind), (1, 0, 0));
        assert_eq!(
            status["account"]
                .as_array()
                .unwrap()
                .iter()
                .find(|row| row["kind"] == kind)
                .unwrap()["unexplained"],
            1
        );
    }
}

fn contents(conn: &Connection) -> Vec<(String, String, String)> {
    conn.prepare("SELECT owner_id,content,status FROM memories ORDER BY owner_id,content,status")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

#[tokio::test]
async fn move_resumes_at_every_step_and_restarts_a_committed_copying_unit() {
    let fixture = || {
        let f = Fixture::new();
        let old = f.legacy();
        f.seed_one(&old, "managed", 1);
        old.execute_batch("INSERT INTO user_memories(content, promoted_at,created_at,updated_at) VALUES ('Your fact',1,1,1);").unwrap();
        f
    };
    let uninterrupted = fixture();
    let engine = uninterrupted.engine();
    start(&engine).await;
    let expected = run(&engine).await;
    assert_eq!(expected["state"], "ready", "{expected}");

    let f = fixture();
    start(&f.engine()).await;
    let mut steps = BTreeSet::new();
    let mut copied_without_checkpoint = false;
    let mut done = 0;
    for _ in 0..16 {
        let engine = f.engine();
        let conn = f.dest();
        let record = state::load(&conn, ID).unwrap().unwrap();
        if record.state() != "running" {
            break;
        }
        steps.insert(record.step.clone());
        if record.step == "projects" && !copied_without_checkpoint {
            let mut first = super::units::next_project(&conn, ID).unwrap().unwrap();
            assert_eq!(first.key.kind, "person");
            first.state = "copying".into();
            super::units::put(&conn, ID, &first).unwrap();
            let copies = crate::import::copies::Copies::default();
            let snapshot = copies
                .take_current("partial", &f.old, &f.db)
                .unwrap()
                .unwrap();
            let mut writer = f.dest();
            crate::import::project::copy_move_unit(
                &mut writer,
                &snapshot,
                "",
                crate::import::origins::MoveOwner {
                    id: ID,
                    kind: "person",
                    source: "",
                },
            )
            .unwrap();
            assert_eq!(
                count(
                    &f.dest(),
                    "SELECT count(*) FROM memories WHERE content='Your fact'"
                ),
                1
            );
            copied_without_checkpoint = true;
            continue;
        }
        engine.advance(&record, &mut None).await.unwrap();
        let status = ask(&engine, "status").await;
        if let Some(next) = status["move"]["projects"]["done"].as_u64() {
            assert!(next >= done);
            done = next;
        }
    }
    assert_eq!(
        steps,
        ["copying_store", "listing", "projects", "chats", "checking"]
            .map(str::to_owned)
            .into()
    );
    assert!(copied_without_checkpoint);
    let result = ask(&f.engine(), "status").await;
    assert_eq!(result["move"]["state"], "ready", "{result}");
    assert_eq!(result["move"]["account"], expected["account"]);
    assert_eq!(contents(&f.dest()), contents(&uninterrupted.dest()));
    assert_eq!(
        count(
            &f.dest(),
            "SELECT count(*) FROM mc_import_origins WHERE app_move_id='mv_synthetic'"
        ),
        2
    );
}

#[tokio::test]
async fn move_looks_again_only_at_changed_units_and_matches_a_fresh_move() {
    let f = Fixture::new();
    let old = f.legacy();
    f.seed_one(&old, "unchanged", 1);
    let edit = f.seed_one(&old, "edit", 2);
    memory(&old, 3, &edit, "Will be archived", "active");
    memory(&old, 4, &edit, "Will be deleted", "active");
    let engine = f.engine();
    start(&engine).await;
    let before = run(&engine).await;
    assert_eq!(before["state"], "ready", "{before}");
    let unchanged = ask(&engine, "look_again").await;
    assert_eq!(unchanged["move"]["state"], "running");
    let unchanged = run(&engine).await;
    assert_eq!(unchanged["state"], "ready");
    assert!(before.get("checked_at_ms").is_none());
    assert!(unchanged["checked_at_ms"].is_u64());
    let untouched = count(
        &f.dest(),
        "SELECT id FROM memories WHERE owner_id='pj-unchanged'",
    );
    let replaced = count(&f.dest(), "SELECT id FROM memories WHERE content='edit'");
    old.execute_batch(
        "UPDATE memories SET content='Corrected',revision=revision+1,updated_at=2 WHERE id=2;
                       UPDATE memories SET status='archived',updated_at=2 WHERE id=3;
                       DELETE FROM memories WHERE id=4;",
    )
    .unwrap();
    memory(&old, 5, &edit, "A new memory", "active");
    f.seed_one(&old, "new", 6);
    drop(old);
    let changed = ask(&engine, "look_again").await;
    assert_eq!(changed["move"]["state"], "running");
    let after = run(&f.engine()).await;
    assert_eq!(after["state"], "ready", "{after}");
    assert!(after.get("checked_at_ms").is_none());
    assert_eq!(
        count(
            &f.dest(),
            "SELECT id FROM memories WHERE owner_id='pj-unchanged'"
        ),
        untouched
    );
    assert_ne!(
        count(
            &f.dest(),
            "SELECT id FROM memories WHERE content='Corrected'"
        ),
        replaced
    );
    assert_eq!(
        count(
            &f.dest(),
            "SELECT count(*) FROM memories WHERE content='Will be deleted'"
        ),
        0
    );
    assert_eq!(
        count(
            &f.dest(),
            "SELECT count(*) FROM memories WHERE content='Will be archived' AND status='archived'"
        ),
        1
    );

    let db = Arc::new(ContextDb::create(&f.dir.path().join("fresh.db")).unwrap());
    let fresh_store =
        Arc::new(crate::store::Store::open(&f.dir.path().join("fresh-sessions.db")).unwrap());
    let mut fresh = Engine::new(db.clone(), fresh_store, f.old.clone(), f.fake.clone());
    fresh.auto_start = false;
    let fresh = Arc::new(fresh);
    start(&fresh).await;
    let expected = run(&fresh).await;
    assert_eq!(expected["state"], "ready", "{expected}");
    assert_eq!(after["account"], expected["account"]);
    assert_eq!(
        contents(&f.dest()),
        contents(&state::read(&db.path).unwrap())
    );
}

#[tokio::test]
async fn move_give_up_keeps_managed_and_changed_rows_and_removes_only_created_projects() {
    let f = Fixture::new();
    let old = f.legacy();
    let managed = f.seed_one(&old, "managed", 1);
    memory(&old, 2, &managed, "Remove this copy", "active");
    f.seed_one(&old, "new", 3);
    let unknown = f.seed_one(&old, "unknown", 4);
    drop(old);
    let dest = f.dest();
    dest.execute_batch("INSERT INTO memories(id,level,owner_id,category,origin_category,content,normalized_hash,
                        first_seen_at,created_at,updated_at,last_seen_at) VALUES
                       (50,'project','pj-managed','constraints','CONSTRAINTS','Unrelated fact','unrelated',1,1,1,1);
                       INSERT INTO notes(type,project_path,content,created_at,updated_at)
                           VALUES ('project','pj-managed','Unrelated note',1,1);").unwrap();
    let bytes = || {
        dest.query_row(
        "SELECT json_array(m.id,m.content,m.metadata_json,m.updated_at,m.revision,n.content,n.updated_at)
           FROM memories m, notes n WHERE m.id=50 AND n.content='Unrelated note'", [], |r| r.get::<_, String>(0),
    ).unwrap()
    };
    let before = bytes();
    let engine = f.engine();
    start(&engine).await;
    advance_to(&f, &engine, "projects").await;
    // The ensure call created a project but the process died without recording
    // its answer. A later successful ensure cannot prove who created it.
    let mut unit = super::units::all(&dest, ID)
        .unwrap()
        .remove(&super::units::Key::new("project", "", unknown))
        .unwrap();
    unit.state = "copying".into();
    unit.targets
        .insert(unit.info.folders[0].clone(), super::units::Ensure::Started);
    super::units::put(&dest, ID, &unit).unwrap();
    f.fake.created.lock().unwrap().insert("pj-unknown".into());
    assert_eq!(run(&engine).await["state"], "ready");
    assert!(state::load(&dest, ID)
        .unwrap()
        .unwrap()
        .totals
        .creation_unknown
        .contains("pj-unknown"));
    dest.execute(
        "UPDATE memories SET content='User correction',revision=revision+1 WHERE content='managed'",
        [],
    )
    .unwrap();
    let now = ask(&engine, "give_up").await;
    assert_eq!(now["move"]["step"], "removing");
    drop(engine);
    let result = run(&f.engine()).await;
    assert_eq!(result["state"], "given_up", "{result}");
    assert_eq!(
        result["left"],
        json!([{"kind":"memory","reason":"changed_since","count":1}])
    );
    assert_eq!(bytes(), before);
    assert_eq!(
        count(
            &dest,
            "SELECT count(*) FROM memories WHERE content='User correction'"
        ),
        1
    );
    assert_eq!(count(&dest, "SELECT count(*) FROM memories"), 2);
    assert_eq!(*f.fake.removed.lock().unwrap(), ["pj-new"]);
}

#[tokio::test]
async fn move_after_switch_honors_an_ordinary_import_origin_even_with_the_same_id() {
    let f = Fixture::new();
    let old = f.legacy();
    let key = f.seed_one(&old, "managed", 1);
    let request = crate::import::wire::ProjectParams {
        import_id: ID.into(),
        project_id: "pj-managed".into(),
        folders: Vec::new(),
        old_projects: vec![key.clone()],
    };
    crate::import::project::project(request, &f.old, f.db.clone(), &Default::default())
        .await
        .unwrap();
    let before = count(&f.dest(), "SELECT id FROM memories WHERE content='managed'");
    old.execute(
        "UPDATE memories SET content='Old correction',revision=revision+1 WHERE id=1",
        [],
    )
    .unwrap();
    memory(&old, 2, &key, "Later note to self", "active");
    drop(old);

    let engine = f.engine();
    request_after_switch(&engine).await;
    let result = run(&engine).await;
    assert_eq!(result["state"], "ready", "{result}");
    assert_eq!(tally(&result, "memory"), (2, 1, 1));
    assert_eq!(
        result["left"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["kind"] == "memory")
            .unwrap()["reason"],
        "already_there"
    );
    let dest = f.dest();
    assert_eq!(
        count(&dest, "SELECT id FROM memories WHERE content='managed'"),
        before
    );
    assert_eq!(
        count(
            &dest,
            "SELECT count(*) FROM mc_import_origins WHERE app_move_id='mv_synthetic'"
        ),
        1
    );
    ask(&engine, "give_up").await;
    assert_eq!(run(&engine).await["state"], "given_up");
    assert_eq!(
        contents(&dest),
        vec![("pj-managed".into(), "managed".into(), "active".into())]
    );
}

async fn request_after_switch(engine: &Arc<Engine>) -> Value {
    request(
        engine,
        "start",
        json!({"move_id":ID,"apps":["pi"],"after_switch":true}),
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn move_request_arguments_are_strict_and_busy_moves_keep_their_id() {
    let f = Fixture::new();
    f.legacy();
    let engine = f.engine();
    for bad in [
        br#"{"method":"app_move.start","params":{"move_id":"x","apps":["omp"]}}"#.as_slice(),
        br#"{"method":"app_move.status","params":{"move_id":"x","move_id":"y"}}"#,
        br#"{"method":"app_move.status","params":{"move_id":"x","extra":true}}"#,
        br#"{"method":"app_move.status","params":{"move_id":"x"},"extra":true}"#,
    ] {
        assert_eq!(engine.handle(bad).await.unwrap_err().code, "invalid_params");
    }
    let first = start(&engine).await;
    let again = request(
        &engine,
        "start",
        json!({"move_id":ID,"apps":["pi","opencode2"],"after_switch":false}),
    )
    .await
    .unwrap();
    assert_eq!(again, first);
    let conflict = request(&engine, "start", json!({"move_id":ID,"apps":["pi"]}))
        .await
        .unwrap_err();
    assert_eq!(conflict.code, "request_conflict");
    let other = request(&engine, "start", json!({"move_id":"other","apps":["pi"]}))
        .await
        .unwrap_err();
    assert_eq!(other.code, "other_move");
    assert_eq!(other.detail.unwrap(), json!({"move_id":ID}));
}
