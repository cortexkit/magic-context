//! The receiver side of a move on real modules: `diverged`, `import`,
//! `activate` and the receiver's `abort`. Two modules, each with its own
//! `context.db`, `sessions.db` and journal in a temporary folder, stand for
//! two machines. They share stand-ins for Entorhinal and Engram's session
//! door, so a session prepared and exported on one is read and installed
//! on the other.

use super::agent_data_source_tests::midstate_at;
use super::*;
use crate::agent_data::journal::{self as journal_file, MovingState};
use crate::agent_data::{receiver, snapshot, source, Journal, SESSION_MOVED, SESSION_MOVING};
use crate::client::{Child, ClientError, DoorRefusal, EntorhinalRefusal};
use cortexkit_role_agent_data::errors::ErrorBody;
use cortexkit_role_compaction::{
    read::{Head, ReadPage, ReadRequest},
    rules::{EditCost, ProviderRules, SignedParts},
    setup::ModelRef,
    view::{AppliedViewAnswer, ApplyViewAnswer, ApplyViewRequest},
};
use cortexkit_role_llm_runner::{
    run::{RunResult, RunResultRequest},
    send::{SendReply, SendRequest},
};
use rusqlite::{params, Connection};
use serde_json::json;
use sha2::{Digest, Sha256};

const ENTORHINAL: &str = "reserved:entorhinal";
const CUT: &str = "0123456789abcdef0123456789abcdef";
const BACK: &str = "fedcba9876543210fedcba9876543210";
const THIRD: &str = "00112233445566778899aabbccddeeff";
const RUNNER: &str = "thalamus-harness";
const HARNESS: &str = "pi";
const PROJECT: &str = "git:proj";
const OTHER_PROJECT: &str = "git:other";

#[path = "receiver_samples_tests.rs"]
mod samples;

#[path = "agent-restore-review-1-1202-tests.rs"]
mod archive_review;
#[path = "r2_baseline.rs"]
mod baseline_tests;
#[path = "exact_integer_tests.rs"]
mod exact_integer_tests;
#[path = "restore_tests.rs"]
mod restore;

#[path = "restore_samples_tests.rs"]
mod restore_samples;

/// Engram's session door, shared by both machines: one append-only stream
/// per session, and the cuts Entorhinal sealed, each with its end and
/// digest per session.
#[derive(Clone, Default)]
struct Door {
    streams: HashMap<String, Vec<u8>>,
    /// Each stream's trim floor.
    floors: HashMap<String, usize>,
    sealed: HashMap<(String, String), (usize, String)>,
    cut_read_refusal: Option<&'static str>,
}

#[derive(Default)]
struct Shared {
    /// Entorhinal's binding per ref.
    bindings: Mutex<HashMap<String, Value>>,
    /// Expected folder reads from the runner's Setup, not the move service.
    setup_reads: Mutex<std::collections::HashSet<SessionRef>>,
    door: Mutex<Door>,
    ready_participants: Mutex<Vec<String>>,
    transcript: Mutex<Vec<cortexkit_role_compaction::read::Entry>>,
    view_offers: std::sync::atomic::AtomicUsize,
    registry: Mutex<Option<Value>>,
    local_move_list: Mutex<Option<Vec<u8>>>,
}

impl Shared {
    fn copy(&self) -> Self {
        Self {
            bindings: Mutex::new(self.bindings.lock().unwrap().clone()),
            setup_reads: Mutex::default(),
            door: Mutex::new(self.door.lock().unwrap().clone()),
            ready_participants: Mutex::new(self.ready_participants.lock().unwrap().clone()),
            transcript: Mutex::new(self.transcript.lock().unwrap().clone()),
            view_offers: Default::default(),
            registry: Mutex::new(self.registry.lock().unwrap().clone()),
            local_move_list: Mutex::new(self.local_move_list.lock().unwrap().clone()),
        }
    }
}

/// One machine's runner, Entorhinal and door, as a move meets them.
struct Mover(Arc<Shared>);

impl RunnerClient for Mover {
    async fn ready_participants(&self, _: &str) -> Result<Vec<String>, String> {
        Ok(self.0.ready_participants.lock().unwrap().clone())
    }

    async fn harness_move_list_page(
        &self,
        _: &SessionRef,
        request: Value,
    ) -> Result<Vec<u8>, ClientError> {
        use base64::Engine as _;

        let lists = self.0.local_move_list.lock().unwrap();
        let list = lists
            .as_ref()
            .ok_or_else(|| ClientError::new("no local move list"))?;
        let offset = request["offset"].as_u64().unwrap() as usize;
        Ok(serde_json::to_vec(&json!({
            "list_id": request["list_id"], "offset": offset,
            "data_base64": base64::engine::general_purpose::STANDARD.encode(&list[offset..]),
            "next_offset": null,
        }))
        .unwrap())
    }

    async fn read(&self, _: &SessionRef, request: ReadRequest) -> Result<ReadPage, ClientError> {
        use cortexkit_role_compaction::read::{Cursor, Select};
        let all = self.0.transcript.lock().unwrap();
        if all.is_empty() {
            return Ok(ReadPage::new(vec![], Head::new()));
        }
        let mut head = Head::new();
        head.newest = all
            .last()
            .map(|e| Cursor::new(e.ordinal, e.mid.clone(), e.digest.clone()));
        let rows = match request.select {
            Select::After {
                after_ordinal,
                limit,
                ..
            } => all
                .iter()
                .filter(|e| e.ordinal > after_ordinal.unwrap_or(0))
                .take(limit.map_or(usize::MAX, |n| n as usize))
                .cloned()
                .collect(),
            Select::Mids { mids, .. } => all
                .iter()
                .filter(|entry| mids.contains(&entry.mid))
                .cloned()
                .collect(),
            _ => {
                return Err(ClientError::new(
                    "read selection not scripted in this fixture",
                ))
            }
        };
        Ok(ReadPage::new(rows, head))
    }
    async fn apply_view(
        &self,
        _: &SessionRef,
        _: ApplyViewRequest,
    ) -> Result<ApplyViewAnswer, ClientError> {
        self.0
            .view_offers
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Ok(ApplyViewAnswer::Accepted)
    }
    async fn applied_view(&self, _: &SessionRef) -> Result<AppliedViewAnswer, ClientError> {
        Ok(AppliedViewAnswer::default())
    }
    async fn send(&self, _: &SessionRef, _: SendRequest) -> Result<SendReply, ClientError> {
        unreachable!()
    }
    async fn send_child(&self, _: &Child, _: SendRequest) -> Result<SendReply, ClientError> {
        unreachable!()
    }
    async fn child_result(&self, _: &Child, _: RunResultRequest) -> Result<RunResult, ClientError> {
        unreachable!()
    }

    async fn entorhinal_call(
        &self,
        session: &SessionRef,
        body: Vec<u8>,
    ) -> Option<Result<Vec<u8>, EntorhinalRefusal>> {
        let request: Value = serde_json::from_slice(&body).unwrap();
        if request["method"] == "context.project" {
            assert!(
                self.0.setup_reads.lock().unwrap().remove(session),
                "folder read outside the scripted Setup: {session:?}"
            );
            assert_eq!(request["params"], json!({"folder": "/work/proj"}));
            return None;
        }
        if request["method"] == "enumerate" {
            return self
                .0
                .registry
                .lock()
                .unwrap()
                .as_ref()
                .map(|registry| Ok(serde_json::to_vec(registry).unwrap()));
        }
        assert_eq!(request["method"], "agent.session_for_ref");
        assert_eq!(
            *session,
            SessionRef::new(crate::MODULE_ID, "magic-context", "agent-data")
        );
        let reference = request["params"]["ref"].as_str().unwrap();
        let found = self.0.bindings.lock().unwrap().get(reference).cloned();
        Some(match found {
            Some(binding) => Ok(serde_json::to_vec(&json!({"result": binding})).unwrap()),
            None => Err(EntorhinalRefusal {
                code: "not_found".into(),
                message: "no agent session is registered under this reference".into(),
                detail: None,
            }),
        })
    }

    async fn door_call(
        &self,
        method: &str,
        params: Value,
        _deadline: std::time::Duration,
    ) -> Result<Value, DoorRefusal> {
        let mut door = self.0.door.lock().unwrap();
        let session = params["sessionRef"].as_str().unwrap().to_owned();
        let stream = door.streams.get(&session).cloned().unwrap_or_default();
        let floor = door.floors.get(&session).copied().unwrap_or(0);
        let refusal = |code: &str| DoorRefusal {
            code: code.into(),
            message: format!("the stand-in door refuses {code}"),
            detail: None,
        };
        match method {
            "session.offsets" => {
                Ok(json!({"durableOffset": stream.len(), "cloudOffset": 0, "cloudBackup": false}))
            }
            "session.admit" => {
                let from = params["fromOffset"].as_u64().unwrap() as usize;
                if from != stream.len() {
                    return Err(DoorRefusal {
                        detail: Some(json!({"expectedOffset": stream.len()})),
                        ..refusal("offset_mismatch")
                    });
                }
                let bytes = door::unhex(params["bytes"].as_str().unwrap()).unwrap();
                let stream = door.streams.entry(session).or_default();
                stream.extend(bytes);
                Ok(json!({"durableOffset": stream.len(), "cloudOffset": 0, "cloudBackup": false}))
            }
            "session.digest" => {
                let end = params["end"].as_u64().unwrap() as usize;
                Ok(json!({
                    "end": end,
                    "digest": sha256(&stream[..end]),
                    "floor": floor,
                    "midstate": midstate_at(&stream[..floor]),
                }))
            }
            "session.read" => {
                let from = params["fromOffset"].as_u64().unwrap() as usize;
                let limit = params["limit"].as_u64().unwrap() as usize;
                let Some(cut) = params.get("cutId").and_then(Value::as_str) else {
                    let bytes = &stream[from..stream.len().min(from + limit)];
                    return Ok(json!({
                        "bytes": door::hex(bytes),
                        "fromOffset": from,
                        "endOffset": from + bytes.len(),
                        "streamEnd": stream.len(),
                    }));
                };
                if let Some(code) = door.cut_read_refusal {
                    return Err(refusal(code));
                }
                if from < floor {
                    return Err(DoorRefusal {
                        detail: Some(json!({"floor": floor})),
                        ..refusal("below_floor")
                    });
                }
                let Some((end, digest)) = door.sealed.get(&(cut.to_owned(), session)).cloned()
                else {
                    return Err(refusal("cut_import_pending"));
                };
                let bytes = &stream[from..end.min(from + limit)];
                Ok(json!({
                    "bytes": door::hex(bytes),
                    "fromOffset": from,
                    "endOffset": from + bytes.len(),
                    "streamEnd": end,
                    "digest": digest,
                    "floor": floor,
                    "midstate": midstate_at(&stream[..floor]),
                }))
            }
            "session.discard" => {
                door.floors.insert(session, stream.len());
                Ok(json!({"floor": stream.len()}))
            }
            other => panic!("a move never calls {other} here"),
        }
    }
}

impl Router for Mover {
    async fn select(
        &self,
        _: cortexkit_role_routing::select::SelectRequest,
    ) -> Result<cortexkit_role_routing::select::SelectAnswer, crate::routing::RouteError> {
        unreachable!()
    }
    async fn report(&self, _: cortexkit_role_routing::report::ReportRequest) {
        unreachable!()
    }
}

fn sha256(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

use crate::agent_data::door;

/// One machine: a module over its own stores in a temporary folder.
struct Machine {
    module: Module<Mover>,
    shared: Arc<Shared>,
    db: std::path::PathBuf,
    dir: tempfile::TempDir,
}

/// A pre-crash fixture with its stores closed. Each replay makes its own
/// copy of the files and mock door so one crash cannot affect the next.
struct MachineImage {
    shared: Arc<Shared>,
    dir: tempfile::TempDir,
}

impl MachineImage {
    fn machine(&self) -> Machine {
        fn copy_tree(from: &std::path::Path, to: &std::path::Path) -> std::io::Result<()> {
            for entry in std::fs::read_dir(from)? {
                let entry = entry?;
                let dst = to.join(entry.file_name());
                if entry.file_type()?.is_dir() {
                    std::fs::create_dir(&dst)?;
                    copy_tree(&entry.path(), &dst)?;
                    std::fs::set_permissions(dst, entry.metadata()?.permissions())?;
                } else {
                    assert!(
                        entry.file_type()?.is_file(),
                        "unexpected file in test fixture"
                    );
                    std::fs::copy(entry.path(), dst)?;
                }
            }
            Ok(())
        }

        let dir = tempfile::tempdir().unwrap();
        copy_tree(self.dir.path(), dir.path()).unwrap();
        let db = dir.path().join("context.db");
        let shared = Arc::new(self.shared.copy());
        let module = Machine::module(&shared, &dir, &db, ContextDb::open(&db).unwrap());
        Machine {
            module,
            shared,
            db,
            dir,
        }
    }
}

fn key(session: &str) -> SessionRef {
    SessionRef::new(RUNNER, HARNESS, session)
}

fn refs(names: &[&str]) -> Value {
    Value::Array(
        names
            .iter()
            .map(|name| json!({"ref_kind": "pi-session", "ref": name}))
            .collect(),
    )
}

impl Machine {
    fn new(shared: &Arc<Shared>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("context.db");
        let context = ContextDb::create_for_tests(&db).unwrap();
        let module = Self::module(shared, &dir, &db, context);
        Self {
            module,
            shared: Arc::clone(shared),
            db,
            dir,
        }
    }

    fn module(
        shared: &Arc<Shared>,
        dir: &tempfile::TempDir,
        db: &std::path::Path,
        context: ContextDb,
    ) -> Module<Mover> {
        let store = Store::open(&dir.path().join("sessions.db")).unwrap();
        let journal = Arc::new(Journal::load(journal_file::path(db)));
        Module::with_journal(
            Mover(Arc::clone(shared)),
            Settings::default(),
            Some(context),
            Some(store),
            journal,
            true,
        )
    }

    async fn into_image(self) -> MachineImage {
        let Self {
            module,
            shared,
            db,
            dir,
        } = self;
        drop(module);
        crate::agent_data::crash::drain_store_work(&db).await;
        MachineImage { shared, dir }
    }

    /// The same machine after a restart: a new module over the same stores
    /// and journal, which finishes any install the journal records started.
    async fn restart(self) -> Self {
        self.reboot(true).await
    }

    async fn reboot(self, agent_data: bool) -> Self {
        let Self {
            module,
            shared,
            db,
            dir,
        } = self;
        drop(module);
        crate::agent_data::crash::drain_store_work(&db).await;
        // The real start's order ([`crate::start::start`]), then the
        // recovery `main.rs` runs once the module is registered.
        let module = crate::start::start(
            ContextDb::open(&db).unwrap(),
            &db,
            agent_data,
            |context, journal| {
                Module::with_journal(
                    Mover(Arc::clone(&shared)),
                    Settings::default(),
                    Some(context),
                    Some(Store::open(&dir.path().join("sessions.db")).unwrap()),
                    journal,
                    agent_data,
                )
            },
        )
        .unwrap();
        module.inner.agent_data.recover(&module).await;
        Self {
            module,
            shared,
            db,
            dir,
        }
    }

    fn conn(&self) -> Connection {
        crate::retire::metadata::test_guard::open(&self.db).unwrap()
    }

    async fn call(&self, method: &str, params: Value) -> Result<Value, ErrorBody> {
        let body = serde_json::to_vec(&json!({"method": method, "params": params})).unwrap();
        let reply = self.module.agent_data(ENTORHINAL, &body).await?;
        Ok(serde_json::from_slice(&reply).unwrap())
    }

    async fn op(&self, op: &str, cut: &str, names: &[&str]) -> Result<Value, ErrorBody> {
        self.call(
            &format!("agent_data.{op}"),
            json!({"refs": refs(names), "cutId": cut}),
        )
        .await
    }

    async fn status(&self, cut: &str) -> Value {
        self.op("status", cut, &[]).await.unwrap()["step"].clone()
    }

    /// `diverged`'s state for each ref.
    async fn diverged(&self, cut: &str, names: &[&str]) -> Result<Vec<String>, ErrorBody> {
        Ok(self.op("diverged", cut, names).await?["refs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| entry["state"].as_str().unwrap().to_owned())
            .collect())
    }

    /// Prepare and export the sessions, sealing the cut as Entorhinal does
    /// from `prepare`'s items, and return `prepare`'s reply.
    async fn send_out(&self, cut: &str, names: &[&str]) -> Value {
        let prepared = self.op("prepare", cut, names).await.unwrap();
        self.seal(cut, &prepared);
        self.op("export", cut, names).await.unwrap();
        prepared
    }

    /// Seal the cut from `prepare`'s items, as Entorhinal does.
    fn seal(&self, cut: &str, prepared: &Value) {
        for item in prepared["items"].as_array().unwrap() {
            self.shared.door.lock().unwrap().sealed.insert(
                (
                    cut.to_owned(),
                    item["sessionRef"].as_str().unwrap().to_owned(),
                ),
                (
                    item["endOffset"].as_u64().unwrap() as usize,
                    item["digest"].as_str().unwrap().to_owned(),
                ),
            );
        }
    }

    async fn release(&self, cut: &str, names: &[&str], holder: &str) {
        self.call(
            "agent_data.release",
            json!({"refs": refs(names), "cutId": cut, "holder": holder}),
        )
        .await
        .unwrap();
    }

    /// [`Self::release`], also naming the receiving computer's box id.
    async fn release_to_box(&self, cut: &str, names: &[&str], holder: &str, holder_box: &str) {
        self.call(
            "agent_data.release",
            json!({"refs": refs(names), "cutId": cut, "holder": holder, "holderBox": holder_box}),
        )
        .await
        .unwrap();
    }

    fn moving(&self, session: &str) -> Option<(String, MovingState)> {
        self.entry(session)
            .and_then(|entry| entry.moving)
            .map(|moving| (moving.cut, moving.state))
    }

    fn entry(&self, session: &str) -> Option<journal_file::SessionEntry> {
        self.module
            .journal()
            .contents()
            .unwrap()
            .session(RUNNER, HARNESS, session)
            .cloned()
    }

    /// The session's rows as a snapshot body encodes them.
    fn fingerprint(&self, session: &str) -> snapshot::Fingerprint {
        snapshot::fingerprint(&self.conn(), HARNESS, session).unwrap()
    }

    fn marked_fingerprint(&self, session: &str) -> String {
        snapshot::fingerprint_for(
            &self.conn(),
            HARNESS,
            session,
            snapshot::BaselineForm::ProjectNeutral,
        )
        .unwrap()
        .digest
    }

    fn gate(&self, session: &str) -> Result<(), &'static str> {
        self.module
            .journal()
            .gate()
            .check(&key(session))
            .map_err(|gated| gated.code)
    }

    async fn context_memories(&self, session: &str) -> Result<Vec<String>, String> {
        let body = serde_json::to_vec(&json!({
            "method": "context.memories",
            "params": {
                "session": {"harness": HARNESS, "session": session},
                "purpose": "bias",
                "budget_tokens": 4000,
            },
        }))
        .unwrap();
        self.module
            .context_read()
            .read(&body)
            .await
            .map(|reply| {
                reply["memories"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|memory| memory["text"].as_str().unwrap().to_owned())
                    .collect()
            })
            .map_err(|refusal| refusal.code)
    }

    fn setup(&self, session: &str) -> Result<(), ModuleError> {
        let key = key(session);
        assert!(self.shared.setup_reads.lock().unwrap().insert(key.clone()));
        let answer = self
            .module
            .setup(
                Route {
                    session: key.clone(),
                    project: Some(crate::route::Project {
                        id: PROJECT.into(),
                        root: "/work/proj".into(),
                    }),
                    workdir: None,
                    paying_agent: None,
                    chat_scope: None,
                    agent_id: None,
                },
                SetupRequest::new(
                    "head",
                    ModelRef::new("test", "model"),
                    100_000,
                    1000,
                    ProviderRules::new(SignedParts::None, EditCost::Suffix),
                    vec![],
                    1,
                ),
            )
            .map(|_| ());
        if answer.is_err() {
            assert!(
                self.shared.setup_reads.lock().unwrap().remove(&key),
                "a gated Setup must not read the folder"
            );
        }
        answer
    }

    async fn assert_setup_read(&self, session: &str) {
        let key = key(session);
        self.module.idle(&key).await.unwrap();
        assert!(
            !self.shared.setup_reads.lock().unwrap().contains(&key),
            "admitted Setup must read the stamped folder"
        );
    }
}

/// Two machines and the bindings Entorhinal resolves on both: each
/// `pi-session` ref named like its session, under the runner that owns the
/// kind.
fn machines(sessions: &[&str]) -> (Machine, Machine) {
    let shared = Arc::new(Shared::default());
    for session in sessions {
        shared.bindings.lock().unwrap().insert(
            (*session).to_owned(),
            json!({
                "agent_id": "agent_0000000000000101",
                "ref_kind": "pi-session",
                "ref": session,
                "harness": HARNESS,
                "session_id": session,
                "project_root": null,
                "incarnation": "0123456789abcdef",
                "runner": RUNNER,
            }),
        );
    }
    (Machine::new(&shared), Machine::new(&shared))
}

/// A session's rows: two summaries, a session note, its project link, and
/// one committed publication with a waiting fact and an applied one.
fn seed(conn: &Connection, session: &str, project: &str) {
    for sequence in [1, 2] {
        conn.execute(
            "INSERT INTO compartments(session_id, sequence, start_message, end_message, start_message_id, end_message_id,
                title, content, p1, importance, created_at, harness)
             VALUES (?1, ?2, ?3, ?4, 'm-a', 'm-b', ?5, 'content', 'p1', 60, 100, ?6)",
            params![session, sequence, sequence * 10, sequence * 10 + 9, format!("summary {sequence}"), HARNESS],
        )
        .unwrap();
    }
    conn.execute_batch(&format!(
        "INSERT INTO notes(type, status, content, session_id, project_path, created_at, updated_at, harness)
            VALUES ('session', 'active', 'a note', '{session}', '{project}', 1, 1, '{HARNESS}');
         INSERT INTO session_projects(session_id, harness, project_path, updated_at)
            VALUES ('{session}', '{HARNESS}', '{project}', 1);"
    ))
    .unwrap();
    publication(conn, &format!("pub-{session}"), session, project);
    fact(conn, &format!("pub-{session}"), 0, "retryable", None);
    fact(conn, &format!("pub-{session}"), 1, "applied", None);
}

/// A committed publication of the session, its first turn published.
fn publication(conn: &Connection, id: &str, session: &str, project: &str) {
    conn.execute(
        "INSERT INTO memory_publications(publication_id, project_path, source_session_id, commit_order, committed_at)
         VALUES (?1, ?2, ?3, (SELECT COALESCE(MAX(commit_order), 0) + 1 FROM memory_publications), 1)",
        params![id, project, session],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO memory_stage_attempts(stage_key, project_path, publication_id, run_attempt, stage,
            session_id, harness, carrier, state, request_json, started_at)
         VALUES (?1, ?2, ?3, 1, 'turn_one', ?4, ?5, 'ck-mc', 'published', '{}', 1)",
        params![
            json!([project, id, 1, "turn_one"]).to_string(),
            project,
            id,
            session,
            HARNESS
        ],
    )
    .unwrap();
}

fn fact(conn: &Connection, publication: &str, index: i64, state: &str, key: Option<&str>) {
    conn.execute(
        "INSERT INTO memory_pending_facts(project_path, publication_id, fact_index, category, content, state, reserved_stage_key)
         VALUES (?1, ?2, ?3, 'Decisions', ?4, ?5, ?6)",
        params![PROJECT, publication, index, format!("fact {publication} {index}"), state, key],
    )
    .unwrap();
}

/// Each fact of the publication: its index, state and reservation.
fn facts(conn: &Connection, publication: &str) -> Vec<(i64, String, Option<String>)> {
    conn.prepare(
        "SELECT fact_index, state, reserved_stage_key FROM memory_pending_facts
         WHERE publication_id = ?1 ORDER BY fact_index",
    )
    .unwrap()
    .query_map([publication], |row| {
        Ok((row.get(0)?, row.get(1)?, row.get(2)?))
    })
    .unwrap()
    .collect::<Result<_, _>>()
    .unwrap()
}

fn waiting(index: i64) -> (i64, String, Option<String>) {
    (index, "retryable".into(), None)
}

fn reserved(index: i64, cut: &str) -> (i64, String, Option<String>) {
    (index, "in_flight".into(), Some(format!("agent-data:{cut}")))
}

fn applied(index: i64) -> (i64, String, Option<String>) {
    (index, "applied".into(), None)
}

/// A second turn of `owner` whose reply an earlier module process saved and
/// nobody has taken up. It holds the first fact of each of `publications`.
fn saved_reply_of_an_earlier_process(conn: &Connection, owner: &str, publications: &[&str]) {
    let request = json!({
        "model": {"provider": "test", "model": "model", "decision": "decision", "outputTokens": 1000},
        "visibilityProcess": "an earlier process",
        "memoryPackDigest": "digest",
        "factAttempts": {},
    });
    conn.execute(
        "INSERT INTO memory_stage_attempts(stage_key, project_path, publication_id, run_attempt, stage,
            session_id, harness, child_session_id, carrier, state, request_json, reply_json, started_at)
         VALUES ('saved', ?1, ?2, 9, 'turn_two', ?3, ?4, 'child', ?5, 'replied', ?6, '{}', ?7)",
        params![
            PROJECT,
            format!("pub-{owner}"),
            owner,
            HARNESS,
            format!("ck-mc:{RUNNER}"),
            request.to_string(),
            now_ms()
        ],
    )
    .unwrap();
    for publication in publications {
        conn.execute(
            "UPDATE memory_pending_facts SET state = 'in_flight', reserved_stage_key = 'saved'
             WHERE publication_id = ?1 AND fact_index = 0",
            [publication],
        )
        .unwrap();
    }
}

/// What the owner's Setup asks of the store on this machine: whether it has a
/// saved reply to take up.
fn finds_a_saved_reply(machine: &Machine, owner: &str) -> bool {
    use crate::summary::two_pass::{pack_authority::Live, turn_two};
    let found = turn_two::saved_reply(
        machine.module.context_store().unwrap(),
        &key(owner),
        PROJECT,
        None,
        &Live::default(),
        crate::summary::prompts::SummaryPrompts::for_context(None).unwrap(),
        false,
    )
    .unwrap();
    !matches!(found, turn_two::SavedReply::Nothing)
}

/// Nobody works on a reply an earlier process saved, so it doesn't hold a
/// move back, whether the moving chat asked for it or another chat of the
/// project did, or the moving chat asked about the other one's fact alone.
/// The move gives it up: its facts wait for a second turn again,
/// here for the chat that stays and there for the one that moved, and none
/// spends an attempt.
#[tokio::test]
async fn a_saved_reply_nobody_took_up_does_not_hold_a_move_back() {
    let both = ["pub-s1", "pub-s2"];
    for (owner, held) in [("s1", &both[..]), ("s2", &both[..]), ("s1", &both[1..])] {
        let (a, b) = machines(&["s1"]);
        seed(&a.conn(), "s1", PROJECT);
        seed(&a.conn(), "s2", PROJECT);
        saved_reply_of_an_earlier_process(&a.conn(), owner, held);
        assert!(finds_a_saved_reply(&a, owner), "{owner}");
        let busy = a
            .call("agent_data.busy", json!({"refs": refs(&["s1"])}))
            .await
            .unwrap();
        assert_eq!(busy["refs"][0]["state"], "idle", "{owner}: {busy}");

        // The move is called off: the reply is gone, the facts wait.
        a.op("prepare", CUT, &["s1"]).await.unwrap();
        assert_eq!(facts(&a.conn(), "pub-s1"), [reserved(0, CUT), applied(1)]);
        assert_eq!(facts(&a.conn(), "pub-s2"), [waiting(0), applied(1)]);
        a.op("abort", CUT, &["s1"]).await.unwrap();
        assert_eq!(facts(&a.conn(), "pub-s1"), [waiting(0), applied(1)]);
        let state: String = a
            .conn()
            .query_row(
                "SELECT state FROM memory_stage_attempts WHERE stage_key = 'saved'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(state, "released_at_restart", "{owner}");
        assert!(!finds_a_saved_reply(&a, owner), "{owner}");

        move_session(&a, &b, BACK, "machine-b").await;
        assert_eq!(facts(&b.conn(), "pub-s1"), [waiting(0), applied(1)]);
        for machine in [&a, &b] {
            assert_eq!(
                count(
                    &machine.conn(),
                    "SELECT COALESCE(SUM(fact_attempts), 0) FROM memory_pending_facts"
                ),
                0,
                "{owner}"
            );
        }
    }
}

fn commit_orders(conn: &Connection) -> Vec<(String, i64)> {
    conn.prepare(
        "SELECT publication_id, commit_order FROM memory_publications
         WHERE commit_order IS NOT NULL ORDER BY commit_order",
    )
    .unwrap()
    .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
    .unwrap()
    .collect::<Result<_, _>>()
    .unwrap()
}

fn count(conn: &Connection, sql: &str) -> i64 {
    conn.query_row(sql, [], |row| row.get(0)).unwrap()
}

fn code(refusal: &ErrorBody) -> &str {
    refusal.code.as_str()
}

/// Cut `cut` of the session on `from`, read it on `to`, release it on
/// `from` to `to`, and activate it on `to`.
async fn move_session(from: &Machine, to: &Machine, cut: &str, holder: &str) {
    from.send_out(cut, &["s1"]).await;
    assert_eq!(to.diverged(cut, &["s1"]).await.unwrap(), ["at_cut"]);
    to.op("import", cut, &["s1"]).await.unwrap();
    from.release(cut, &["s1"], holder).await;
    assert_eq!(to.op("activate", cut, &["s1"]).await.unwrap(), json!({}));
}

/// A move installs the session's rows on the receiver as the source held
/// them: the same body, the waiting fact `retryable` with no reservation,
/// the applied fact applied, and its publication queued after the
/// receiver's own, whose commit order it had on the source. Until
/// `activate`, nothing of the import is visible and the session is refused
/// `session_moving`. A move back, with nothing changed on the first
/// machine, answers `at_cut` there and replaces the hidden rows, the
/// publication the first move still holds reserved included, without
/// counting its id as a collision.
#[tokio::test]
async fn a_move_installs_the_session_and_a_move_back_replaces_the_hidden_rows() {
    let (a, b) = machines(&["s1"]);
    seed(&a.conn(), "s1", PROJECT);
    // A publication whose first turn never committed stays behind.
    a.conn()
        .execute_batch(&format!(
            "INSERT INTO memory_publications(publication_id, project_path, source_session_id) VALUES ('pub-open', '{PROJECT}', 's1');
             INSERT INTO memory_stage_attempts(stage_key, project_path, publication_id, run_attempt, stage,
                session_id, harness, carrier, state, request_json, started_at)
             VALUES ('open', '{PROJECT}', 'pub-open', 1, 'turn_one', 's1', '{HARNESS}', 'ck-mc', 'running', '{{}}', 1);"
        ))
        .unwrap();
    seed(&b.conn(), "b1", PROJECT);
    let before = a.fingerprint("s1");
    assert_eq!(commit_orders(&b.conn()), [("pub-b1".to_owned(), 1)]);

    let prepared = a.send_out(CUT, &["s1"]).await;
    assert_eq!(b.diverged(CUT, &["s1"]).await.unwrap(), ["at_cut"]);
    let imported = b.op("import", CUT, &["s1"]).await.unwrap();
    let item = &imported["items"][0];
    for member in ["sessionRef", "endOffset", "digest"] {
        assert_eq!(item[member], prepared["items"][0][member], "{member}");
    }
    assert_eq!(item["dropped"], json!({"uncommitted_publication": 1}));
    assert_eq!(b.status(CUT).await, "imported");
    assert_eq!(b.moving("s1"), Some((CUT.into(), MovingState::Staged)));
    assert_eq!(b.fingerprint("s1").rows, 0);
    assert!(
        matches!(b.setup("s1"), Err(ModuleError::Gated(gated)) if gated.code == SESSION_MOVING)
    );
    assert_eq!(b.context_memories("s1").await.unwrap_err(), SESSION_MOVING);
    assert_eq!(b.op("import", CUT, &["s1"]).await.unwrap(), imported);
    a.release(CUT, &["s1"], "machine-b").await;

    assert_eq!(b.op("activate", CUT, &["s1"]).await.unwrap(), json!({}));
    assert_eq!(b.status(CUT).await, "activated");
    assert_eq!(b.fingerprint("s1"), before);
    assert_eq!(b.gate("s1"), Ok(()));
    let entry = b.entry("s1").unwrap();
    assert_eq!(entry.baseline, Some(a.marked_fingerprint("s1")));
    assert_eq!((entry.moving, entry.released), (None, None));
    assert_eq!(facts(&b.conn(), "pub-s1"), [waiting(0), applied(1)]);
    assert_eq!(
        commit_orders(&b.conn()),
        [("pub-b1".to_owned(), 1), ("pub-s1".to_owned(), 2)]
    );
    assert!(!source::cut_folder(&b.db, CUT).exists());
    assert_eq!(
        count(
            &b.conn(),
            "SELECT COUNT(*) FROM memory_publications WHERE publication_id = 'pub-open'"
        ),
        0
    );
    // A repeat returns the receipt; the rows are unchanged, so diverged
    // answers at_cut; the install is never undone.
    assert_eq!(b.op("activate", CUT, &["s1"]).await.unwrap(), json!({}));
    assert_eq!(b.diverged(CUT, &["s1"]).await.unwrap(), ["at_cut"]);
    let refused = b.op("abort", CUT, &["s1"]).await.unwrap_err();
    assert_eq!(code(&refused), "invalid_state");

    // The first machine still holds its hidden copy, its waiting fact
    // reserved by the first move, and its tombstone.
    assert_eq!(facts(&a.conn(), "pub-s1"), [reserved(0, CUT), applied(1)]);
    assert_eq!(a.gate("s1"), Err(SESSION_MOVED));
    move_session(&b, &a, BACK, "machine-a").await;
    assert_eq!(a.gate("s1"), Ok(()));
    assert_eq!(a.fingerprint("s1"), before);
    assert_eq!(facts(&a.conn(), "pub-s1"), [waiting(0), applied(1)]);
    assert_eq!(commit_orders(&a.conn()), [("pub-s1".to_owned(), 1)]);
    let entry = a.entry("s1").unwrap();
    assert_eq!(entry.baseline, Some(a.marked_fingerprint("s1")));
    assert_eq!(entry.released, None);
}

/// A chat moves although its stream ends in half a snapshot that nobody can
/// complete: the source gives those bytes up, and the receiver reads the new
/// snapshot from the floor on, every row of it.
#[tokio::test]
async fn a_chat_whose_stream_was_cut_off_moves_with_all_its_rows() {
    let (a, b) = machines(&["s1"]);
    seed(&a.conn(), "s1", PROJECT);
    let before = a.fingerprint("s1");
    a.send_out(CUT, &["s1"]).await;
    a.op("abort", CUT, &["s1"]).await.unwrap();
    let session_ref = source::session_ref(&key("s1"));
    let torn = {
        let mut door = a.shared.door.lock().unwrap();
        let stream = door.streams.get_mut(&session_ref).unwrap();
        stream.truncate(stream.len() - 20);
        stream.len()
    };

    move_session(&a, &b, BACK, "machine-b").await;
    assert_eq!(a.shared.door.lock().unwrap().floors[&session_ref], torn);
    assert_eq!(b.fingerprint("s1"), before);
    assert_eq!(b.gate("s1"), Ok(()));
}

/// The rows of one chat's message index, stored under `stored`, with one old
/// part number. `chat` is the chat's own name, which the index position has.
fn seed_index(conn: &Connection, chat: (&str, &str), stored: (&str, &str), rowid: i64) {
    conn.execute(
        "INSERT INTO message_history_fts(rowid,session_id,message_id,message_ordinal,role,content)
         VALUES (?1,?2,'m1',1,'user','words of ' || ?2)",
        params![rowid, stored.1],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO message_fts_rowid_map(session_id,message_ordinal,fts_rowid) VALUES (?1,1,?2)",
        params![stored.1, rowid],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO message_history_source(session_id,harness,message_id,message_ordinal,
            source_version,normalized_content_hash,role,updated_at)
         VALUES (?1,?2,'m1',1,'v','hash','user',1)",
        [stored.1, stored.0],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO tags(session_id,harness,message_id,type,tag_number) VALUES (?1,?2,'m1','message',1)",
        [stored.1, stored.0],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO message_history_index(session_id,harness,last_indexed_ordinal,updated_at)
         VALUES (?1,?2,1,1)",
        [chat.1, chat.0],
    )
    .unwrap();
}

/// How many rows each table of the message index holds under `session`.
fn index_rows(conn: &Connection, session: &str) -> [i64; 4] {
    crate::storage_name::TABLES.map(|table| {
        conn.query_row(
            &format!("SELECT count(*) FROM {table} WHERE session_id=?1"),
            [session],
            |row| row.get(0),
        )
        .unwrap()
    })
}

/// After a harness switch the chat's message index stays under the name that
/// the chat had before. Such a chat moves like any other: the index isn't
/// part of a move, so the other computer knows only the chat's own name.
/// When the chat comes back, this computer goes on with the index it kept.
#[tokio::test]
async fn a_chat_that_switched_harness_moves_and_finds_its_index_again_when_it_returns() {
    use crate::storage_name::{set, storage_of, StorageName};
    let (a, b) = machines(&["s1"]);
    seed(&a.conn(), "s1", PROJECT);
    let before = StorageName::own("codex", "before");
    set(&a.conn(), (HARNESS, "s1"), &before).unwrap();
    seed_index(&a.conn(), (HARNESS, "s1"), ("codex", "before"), 7);
    let rows = a.fingerprint("s1");

    move_session(&a, &b, CUT, "machine-b").await;
    assert_eq!(b.fingerprint("s1"), rows);
    assert_eq!(
        storage_of(&b.conn(), HARNESS, "s1").unwrap(),
        Some(StorageName::own(HARNESS, "s1"))
    );
    assert_eq!(index_rows(&b.conn(), "before"), [0; 4]);
    assert_eq!(index_rows(&b.conn(), "s1"), [0; 4]);
    seed_index(&b.conn(), (HARNESS, "s1"), (HARNESS, "s1"), 7);

    move_session(&b, &a, BACK, "machine-a").await;
    assert_eq!(a.gate("s1"), Ok(()));
    assert_eq!(a.fingerprint("s1"), rows);
    assert_eq!(
        storage_of(&a.conn(), HARNESS, "s1")
            .unwrap()
            .map(|name| (name.harness().to_owned(), name.session().to_owned())),
        Some(("codex".to_owned(), "before".to_owned()))
    );
    assert_eq!(index_rows(&a.conn(), "before"), [1; 4]);
    assert_eq!(index_rows(&a.conn(), "s1"), [0; 4]);
}

/// Once the destination's second turn has decided every waiting fact of a
/// moved publication, the publication no longer travels: a move back still
/// answers `at_cut` and leaves the first machine with no row of it.
#[tokio::test]
async fn a_move_back_drops_the_hidden_copy_of_a_publication_the_destination_decided() {
    let (a, b) = machines(&["s1"]);
    seed(&a.conn(), "s1", PROJECT);
    move_session(&a, &b, CUT, "machine-b").await;
    b.conn()
        .execute(
            "UPDATE memory_pending_facts SET state = 'applied' WHERE publication_id = 'pub-s1'",
            [],
        )
        .unwrap();

    move_session(&b, &a, BACK, "machine-a").await;
    let conn = a.conn();
    for table in [
        "memory_publications",
        "memory_pending_facts",
        "memory_stage_attempts",
    ] {
        assert_eq!(
            count(
                &conn,
                &format!("SELECT COUNT(*) FROM {table} WHERE publication_id = 'pub-s1'")
            ),
            0,
            "{table}"
        );
    }
    assert_eq!(a.fingerprint("s1"), b.fingerprint("s1"));
    assert_eq!(a.fingerprint("s1").rows, 4);
}

/// `diverged`: `advanced` for local rows with no baseline (which import then
/// refuses `local_advanced`, leaving them untouched), for rows of another
/// harness under the session id, and for a row changed since the move;
/// `unknown` when the rows cannot be read; `cut_not_ready` for a cut the
/// door cannot serve yet; `incompatible_version` when this machine's
/// context.db is at another schema version.
#[tokio::test]
async fn diverged_answers_each_state_from_this_machines_rows() {
    let (a, b) = machines(&["s1"]);
    seed(&a.conn(), "s1", PROJECT);
    a.send_out(CUT, &["s1"]).await;

    let refused = b.diverged(THIRD, &["s1"]).await.unwrap_err();
    assert_eq!(code(&refused), "cut_not_ready");
    assert_eq!(
        code(&b.op("import", THIRD, &["s1"]).await.unwrap_err()),
        "cut_not_ready"
    );

    // The same rows as the cut's, but no move ever brought them here.
    seed(&b.conn(), "s1", PROJECT);
    let own = b.fingerprint("s1");
    assert_eq!(b.diverged(CUT, &["s1"]).await.unwrap(), ["advanced"]);
    let refused = b.op("import", CUT, &["s1"]).await.unwrap_err();
    assert_eq!(code(&refused), "local_advanced");
    assert_eq!(b.fingerprint("s1"), own);
    assert_eq!(b.status(CUT).await, "none");

    let c = Machine::new(&a.shared);
    c.conn()
        .execute(
            "INSERT INTO compartments(session_id, sequence, start_message, end_message, title, content, created_at, harness)
             VALUES ('s1', 1, 1, 9, 'other', 'other', 1, 'opencode')",
            [],
        )
        .unwrap();
    assert_eq!(c.fingerprint("s1").rows, 0);
    assert_eq!(c.diverged(CUT, &["s1"]).await.unwrap(), ["advanced"]);

    let d = Machine::new(&a.shared);
    d.conn().execute_batch("DROP TABLE notes").unwrap();
    assert_eq!(d.diverged(CUT, &["s1"]).await.unwrap(), ["unknown"]);

    let e = Machine::new(&a.shared);
    e.conn()
        .execute(
            "INSERT INTO schema_migrations(version, description, applied_at) VALUES (999, 'newer', 0)",
            [],
        )
        .unwrap();
    for op in ["diverged", "import"] {
        let refused = e.op(op, CUT, &["s1"]).await.unwrap_err();
        assert_eq!(code(&refused), "incompatible_version", "{op}");
    }
    assert!(!source::cut_folder(&e.db, CUT).exists());

    // After a move, a row changed on the receiver is local data the cut
    // does not hold.
    let f = Machine::new(&a.shared);
    f.op("import", CUT, &["s1"]).await.unwrap();
    f.op("activate", CUT, &["s1"]).await.unwrap();
    assert_eq!(f.diverged(CUT, &["s1"]).await.unwrap(), ["at_cut"]);
    f.conn()
        .execute(
            "UPDATE notes SET content = 'edited' WHERE session_id = 's1'",
            [],
        )
        .unwrap();
    assert_eq!(f.diverged(CUT, &["s1"]).await.unwrap(), ["advanced"]);
}

async fn final_cut_refusal(door_code: &'static str) {
    let (_, b) = machines(&["s1"]);
    b.shared.door.lock().unwrap().cut_read_refusal = Some(door_code);

    let import = b.op("import", CUT, &["s1"]).await.unwrap_err();
    assert_eq!(code(&import), "participant_failed");
    assert_eq!(
        import.participant_failed_detail().unwrap().unwrap().reason,
        Some(format!("session_door:{door_code} at none"))
    );
    assert!(!import.message.contains("Fix this on this machine"));

    let diverged = b.diverged(CUT, &["s1"]).await.unwrap_err();
    assert_eq!(code(&diverged), "unavailable");
    assert!(diverged.message.contains(door_code));
}

#[tokio::test]
async fn final_cut_refusal_legacy_not_found() {
    final_cut_refusal("not_found").await;
}

/// The door may not know a cut yet that it will serve in a moment.
#[tokio::test]
async fn an_unpublished_cut_is_not_ready_instead_of_stopping_the_move() {
    let (_, b) = machines(&["s1"]);
    b.shared.door.lock().unwrap().cut_read_refusal = Some("cut_not_published");
    let import = b.op("import", CUT, &["s1"]).await.unwrap_err();
    assert_eq!(code(&import), "cut_not_ready");
    let diverged = b.diverged(CUT, &["s1"]).await.unwrap_err();
    assert_eq!(code(&diverged), "cut_not_ready");
}

#[tokio::test]
async fn final_cut_refusal_item_missing() {
    final_cut_refusal("cut_item_missing").await;
}

#[tokio::test]
async fn final_cut_refusal_takeover_closed() {
    final_cut_refusal("cut_takeover_closed").await;
}

#[tokio::test]
async fn final_cut_refusal_range_not_local() {
    final_cut_refusal("cut_range_not_local").await;
}

/// `import` is `busy` while the session runs here, and is not for a
/// session released from here, which a move back brings home.
#[tokio::test]
async fn import_is_busy_for_a_session_that_runs_here() {
    let (a, b) = machines(&["s1"]);
    seed(&a.conn(), "s1", PROJECT);
    a.send_out(CUT, &["s1"]).await;
    b.setup("s1").unwrap();
    let refused = b.op("import", CUT, &["s1"]).await.unwrap_err();
    assert_eq!(code(&refused), "busy");
    assert_eq!(
        refused.detail.unwrap()["refs"][0]["reason_code"],
        "run_active"
    );
    assert_eq!(b.status(CUT).await, "none");
    assert_eq!(b.moving("s1"), None);
    b.assert_setup_read("s1").await;
}

/// A snapshot this store cannot hold as it is, a NOT NULL column without a
/// value or a fact naming no publication, is refused `incompatible_version`
/// naming the table, and nothing is staged.
#[tokio::test]
async fn import_refuses_rows_this_store_cannot_hold_before_staging() {
    let (a, b) = machines(&["s1"]);
    seed(&a.conn(), "s1", PROJECT);
    let encoded = snapshot::read(&mut a.conn(), &key("s1")).unwrap();
    let decoded = snapshot::decode(&encoded.bytes).unwrap();
    let session_ref = source::session_ref(&key("s1"));
    for (cut, table, column) in [
        (CUT, "compartments", "content"),
        (BACK, "memory_pending_facts", "publication_id"),
    ] {
        let mut rows = decoded.rows.clone();
        let index = moved::MOVED
            .iter()
            .position(|moved| moved.name == table)
            .unwrap();
        rows.tables[index][0].insert(column.to_owned(), Value::Null);
        let bytes = snapshot::encode(&key("s1"), encoded.header.schema_version, &rows).bytes;
        {
            let mut door = a.shared.door.lock().unwrap();
            door.streams.insert(session_ref.clone(), bytes.clone());
            door.sealed.insert(
                (cut.to_owned(), session_ref.clone()),
                (bytes.len(), sha256(&bytes)),
            );
        }
        let refused = b.op("import", cut, &["s1"]).await.unwrap_err();
        assert_eq!(code(&refused), "incompatible_version", "{table}");
        assert!(refused.message.contains(table), "{}", refused.message);
        assert!(!source::cut_folder(&b.db, cut).exists());
        assert_eq!(b.status(cut).await, "none");
        assert_eq!(b.gate("s1"), Ok(()));
    }
}

use crate::agent_data::moved;

/// An abort before `activate` deletes the staged snapshot and lifts the
/// staged gate, and keeps the cut's record, the tombstone the session had
/// here and its baseline.
#[tokio::test]
async fn an_abort_before_activate_drops_the_staging_and_keeps_the_tombstone() {
    let (a, b) = machines(&["s1"]);
    seed(&a.conn(), "s1", PROJECT);
    move_session(&a, &b, CUT, "machine-b").await;
    let tombstoned = a.entry("s1").unwrap();
    let hidden = a.fingerprint("s1");

    b.send_out(BACK, &["s1"]).await;
    a.op("import", BACK, &["s1"]).await.unwrap();
    assert_eq!(a.gate("s1"), Err(SESSION_MOVING));
    assert_eq!(a.context_memories("s1").await.unwrap_err(), SESSION_MOVING);
    assert!(source::cut_folder(&a.db, BACK).exists());

    assert_eq!(a.op("abort", BACK, &["s1"]).await.unwrap(), json!({}));
    assert_eq!(a.status(BACK).await, "aborted");
    assert!(!source::cut_folder(&a.db, BACK).exists());
    assert_eq!(a.entry("s1").unwrap(), tombstoned);
    assert_eq!(a.gate("s1"), Err(SESSION_MOVED));
    assert_eq!(a.fingerprint("s1"), hidden);
    // The abort is repeatable. A repeat of the import replays its reply,
    // as every repeat does, and stages nothing again.
    assert_eq!(a.op("abort", BACK, &["s1"]).await.unwrap(), json!({}));
    a.op("import", BACK, &["s1"]).await.unwrap();
    assert_eq!(a.gate("s1"), Err(SESSION_MOVED));
    assert!(!source::cut_folder(&a.db, BACK).exists());
    assert_eq!(a.status(BACK).await, "aborted");
}

/// `activate` checks the staged bytes and the rows here again before it
/// records anything: a row added here since the import is refused
/// `local_advanced` and left as it is, and a staged file that changed is
/// refused `digest_mismatch`. Both leave the session staged.
#[tokio::test]
async fn activate_rechecks_the_staged_bytes_and_the_rows_here() {
    let (a, b) = machines(&["s1"]);
    seed(&a.conn(), "s1", PROJECT);
    a.send_out(CUT, &["s1"]).await;
    b.op("import", CUT, &["s1"]).await.unwrap();

    b.conn()
        .execute(
            "INSERT INTO session_projects(session_id, harness, project_path, updated_at) VALUES ('s1', ?1, ?2, 5)",
            params![HARNESS, OTHER_PROJECT],
        )
        .unwrap();
    let refused = b.op("activate", CUT, &["s1"]).await.unwrap_err();
    assert_eq!(code(&refused), "local_advanced");
    assert_eq!(b.moving("s1"), Some((CUT.into(), MovingState::Staged)));
    assert_eq!(b.fingerprint("s1").rows, 1);
    b.conn()
        .execute("DELETE FROM session_projects", [])
        .unwrap();

    let file = receiver::staged_file(&b.db, CUT, &source::session_ref(&key("s1")));
    let staged = std::fs::read(&file).unwrap();
    let mut changed = staged.clone();
    *changed.last_mut().unwrap() = b' ';
    std::fs::write(&file, &changed).unwrap();
    let refused = b.op("activate", CUT, &["s1"]).await.unwrap_err();
    assert_eq!(code(&refused), "digest_mismatch");
    assert_eq!(
        refused
            .digest_mismatch_detail()
            .unwrap()
            .unwrap()
            .reason
            .as_deref(),
        Some("staging_digest_mismatch")
    );
    assert_eq!(b.moving("s1"), Some((CUT.into(), MovingState::Staged)));

    std::fs::write(&file, &staged).unwrap();
    b.op("activate", CUT, &["s1"]).await.unwrap();
    assert_eq!(b.fingerprint("s1"), a.fingerprint("s1"));
}

/// Hold `sessions.db`'s write lock, as another writer would, so the store's
/// zero busy timeout refuses its next write.
fn hold_store(machine: &Machine) -> Connection {
    let conn = Connection::open(machine.dir.path().join("sessions.db")).unwrap();
    conn.execute_batch("BEGIN IMMEDIATE").unwrap();
    conn
}

/// An install that fails after it was recorded, here at the `sessions.db`
/// clear, leaves the session being installed and gated, with no receipt;
/// the abort is refused. A repeat of `activate` finishes it, and a repeat
/// after that returns the receipt.
#[tokio::test]
async fn an_install_cut_short_is_finished_by_a_repeat_and_never_aborted() {
    let (a, b) = machines(&["s1"]);
    seed(&a.conn(), "s1", PROJECT);
    seed(&b.conn(), "s1", PROJECT);
    // The receiver's copy is at the cut: it is the one the source moved.
    let baseline = b.fingerprint("s1").digest;
    b.module
        .journal()
        .change(|contents| {
            contents.session_mut(RUNNER, HARNESS, "s1").baseline = Some(baseline);
        })
        .unwrap();
    a.conn()
        .execute(
            "UPDATE notes SET content = 'newer' WHERE session_id = 's1'",
            [],
        )
        .unwrap();
    a.send_out(CUT, &["s1"]).await;
    b.op("import", CUT, &["s1"]).await.unwrap();

    let lock = hold_store(&b);
    let refused = b.op("activate", CUT, &["s1"]).await.unwrap_err();
    assert_eq!(code(&refused), "unavailable");
    assert!(
        refused.message.contains("sessions.db"),
        "{}",
        refused.message
    );
    assert_eq!(b.moving("s1"), Some((CUT.into(), MovingState::Activating)));
    assert_eq!(b.status(CUT).await, "imported");
    assert_eq!(b.gate("s1"), Err(SESSION_MOVING));
    // The install itself is done, and the facts stay reserved until step 6.
    assert_eq!(b.fingerprint("s1"), a.fingerprint("s1"));
    assert_eq!(facts(&b.conn(), "pub-s1"), [reserved(0, CUT), applied(1)]);
    let record = b.module.journal().contents().unwrap().cuts[CUT].clone();
    assert!(record.activate_request.is_some());
    assert_eq!(record.undo_images.len(), 1);
    assert_eq!(
        code(&b.op("abort", CUT, &["s1"]).await.unwrap_err()),
        "invalid_state"
    );

    drop(lock);
    assert_eq!(b.op("activate", CUT, &["s1"]).await.unwrap(), json!({}));
    assert_eq!(b.status(CUT).await, "activated");
    assert_eq!(facts(&b.conn(), "pub-s1"), [waiting(0), applied(1)]);
    let entry = b.entry("s1").unwrap();
    assert_eq!(entry.baseline, Some(a.marked_fingerprint("s1")));
    assert_eq!(entry.moving, None);
    assert!(b.module.journal().contents().unwrap().cuts[CUT]
        .activate_request
        .is_none());
    assert_eq!(b.op("activate", CUT, &["s1"]).await.unwrap(), json!({}));
}

/// The facts a second turn of the project sends for `publication`: its own
/// `retryable` facts, then the backlog of every other committed
/// publication's `retryable` facts. These are the two queries of the
/// second turn's fact selection (`select_facts` in
/// `summary/two_pass/turn_two.rs`), without its backlog limit.
fn second_turn(conn: &Connection, publication: &str) -> Vec<String> {
    let mut own: Vec<String> = conn
        .prepare(
            "SELECT f.content FROM memory_pending_facts f
             WHERE f.project_path = ?1 AND f.publication_id = ?2 AND f.state = 'retryable' ORDER BY f.id",
        )
        .unwrap()
        .query_map(params![PROJECT, publication], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    let backlog: Vec<String> = conn
        .prepare(
            "SELECT f.content FROM memory_pending_facts f
             JOIN memory_publications p ON p.publication_id = f.publication_id
             WHERE f.project_path = ?1 AND f.publication_id != ?2 AND f.state = 'retryable'
               AND p.commit_order IS NOT NULL
             ORDER BY p.commit_order, f.id",
        )
        .unwrap()
        .query_map(params![PROJECT, publication], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    own.extend(backlog);
    own
}

/// The install inserts the moved session's waiting facts reserved under
/// the cut's key, and they stay reserved until `activate` lets them go
/// after the install. A second turn of another session of the project that
/// runs meanwhile, here while `activate` is stopped after the install,
/// sends none of them and still sends its own. Once `activate` finishes,
/// the next second turn takes them up as backlog, after the receiver's own.
#[tokio::test]
async fn a_second_turn_during_the_install_sends_none_of_the_moved_facts() {
    let (a, b) = machines(&["s1"]);
    seed(&a.conn(), "s1", PROJECT);
    seed(&b.conn(), "b1", PROJECT);
    a.send_out(CUT, &["s1"]).await;
    b.op("import", CUT, &["s1"]).await.unwrap();
    a.release(CUT, &["s1"], "machine-b").await;

    let lock = hold_store(&b);
    let refused = b.op("activate", CUT, &["s1"]).await.unwrap_err();
    assert_eq!(code(&refused), "unavailable");
    assert_eq!(b.moving("s1"), Some((CUT.into(), MovingState::Activating)));
    assert_eq!(b.fingerprint("s1"), a.fingerprint("s1"));
    assert_eq!(facts(&b.conn(), "pub-s1"), [reserved(0, CUT), applied(1)]);
    assert_eq!(second_turn(&b.conn(), "pub-b1"), ["fact pub-b1 0"]);

    drop(lock);
    assert_eq!(b.op("activate", CUT, &["s1"]).await.unwrap(), json!({}));
    assert_eq!(
        second_turn(&b.conn(), "pub-b1"),
        ["fact pub-b1 0", "fact pub-s1 0"]
    );
}

/// A restart finishes an install the last run recorded as started, in a
/// build that does not serve moves too, and writes the receipt the
/// driver's repeat then gets back. Nothing of the finished cut runs again
/// at the next start.
#[tokio::test]
async fn a_restart_finishes_an_install_the_last_run_started() {
    let (a, b) = machines(&["s1"]);
    seed(&a.conn(), "s1", PROJECT);
    a.send_out(CUT, &["s1"]).await;
    b.op("import", CUT, &["s1"]).await.unwrap();
    let lock = hold_store(&b);
    b.op("activate", CUT, &["s1"]).await.unwrap_err();
    assert_eq!(b.moving("s1"), Some((CUT.into(), MovingState::Activating)));
    drop(lock);

    let b = b.restart().await;
    assert_eq!(b.status(CUT).await, "activated");
    assert_eq!(b.gate("s1"), Ok(()));
    assert_eq!(facts(&b.conn(), "pub-s1"), [waiting(0), applied(1)]);
    assert_eq!(b.op("activate", CUT, &["s1"]).await.unwrap(), json!({}));
    // A later turn's sessions.db rows survive the next start.
    b.module
        .inner
        .store
        .as_ref()
        .unwrap()
        .save(&key("s1"), &crate::store::Durable::default())
        .unwrap();
    let b = b.restart().await;
    assert!(b
        .module
        .inner
        .store
        .as_ref()
        .unwrap()
        .load(&key("s1"))
        .is_some());
}

/// Right after `activate`, with no Setup between, a context read takes the
/// session's project from the installed project link, not from a project
/// this process cached for the session before. Once the installed session
/// has a checked reader, the speech-bias context read uses that link without
/// another Setup.
#[tokio::test]
async fn context_reads_take_the_installed_project_link_right_after_activate() {
    for link in [Some(OTHER_PROJECT), None] {
        let (a, b) = machines(&["s1"]);
        seed(&a.conn(), "s1", link.unwrap_or(PROJECT));
        if link.is_none() {
            a.conn()
                .execute("DELETE FROM session_projects", [])
                .unwrap();
        }
        for (id, project, content) in [
            (1, PROJECT, "old project fact"),
            (2, OTHER_PROJECT, "new project fact"),
        ] {
            b.conn()
                .execute(
                    "INSERT INTO memories(id, level, owner_id, category, origin_category, content, normalized_hash, shareable, scope, importance,
                        status, expires_at, first_seen_at, created_at, updated_at, last_seen_at)
                     VALUES (?1, 'project', ?2, 'swe:project-rules', 'PROJECT_RULES', ?3, ?4, 1, 'project', 80, 'active', NULL, 0, 0, 0, 0)",
                    params![id, project, content, format!("hash-{id}")],
                )
                .unwrap();
        }
        // A project this process cached for the session before the move.
        b.module.inner.session_projects.lock().unwrap().insert(
            key("s1"),
            crate::route::Project {
                id: PROJECT.into(),
                root: "/work/proj".into(),
            },
        );
        move_session(&a, &b, CUT, "machine-b").await;
        assert!(b.context_memories("s1").await.unwrap().is_empty());
        // Supply a checked reader without Setup, which would replace the
        // installed project link and mask the case this test checks.
        let mut reader = crate::memory_profile::visibility_tests::coding_context();
        reader.project_id = link.map(str::to_owned);
        reader.workspace_id = None;
        b.module
            .inner
            .store
            .as_ref()
            .unwrap()
            .keep_memory_context(&key("s1"), reader);
        let expected: Vec<String> = link
            .map(|_| vec!["new project fact".to_owned()])
            .unwrap_or_default();
        assert_eq!(
            b.context_memories("s1").await.unwrap(),
            expected,
            "{link:?}"
        );
    }
}

/// A cut of two sessions stages, installs and activates both, each with
/// its own baseline and its own facts made `retryable`.
#[tokio::test]
async fn a_cut_of_two_sessions_installs_both() {
    let (a, b) = machines(&["s1", "s2"]);
    seed(&a.conn(), "s1", PROJECT);
    seed(&a.conn(), "s2", PROJECT);
    let both = ["s1", "s2"];
    a.send_out(CUT, &both).await;
    assert_eq!(b.diverged(CUT, &both).await.unwrap(), ["at_cut", "at_cut"]);
    let imported = b.op("import", CUT, &both).await.unwrap();
    assert_eq!(imported["items"].as_array().unwrap().len(), 2);
    a.release(CUT, &both, "machine-b").await;
    b.op("activate", CUT, &["s2", "s1"]).await.unwrap();
    for session in both {
        assert_eq!(b.fingerprint(session), a.fingerprint(session), "{session}");
        assert_eq!(
            b.entry(session).unwrap().baseline,
            Some(a.marked_fingerprint(session))
        );
        assert_eq!(
            facts(&b.conn(), &format!("pub-{session}")),
            [waiting(0), applied(1)]
        );
        assert_eq!(b.gate(session), Ok(()));
    }
}

/// A projection the app reads serve, with `marker` in its meta.
fn projection(session: SessionRef, marker: &str) -> crate::app_read::Snapshot {
    crate::app_read::Snapshot {
        key: session,
        base: 0,
        newest: 0,
        ready: true,
        meta: json!({"marker": marker}),
        breakdown: Default::default(),
        window: None,
        compartments: Vec::new(),
        messages: Default::default(),
        decisions: Vec::new(),
    }
}

/// The marker of the session's projection, or the app reads' refusal.
async fn app_meta(machine: &Machine, session: &SessionRef) -> Result<Value, String> {
    machine
        .module
        .app_read()
        .read(
            "session_data.read",
            json!({"session": session, "section": "meta"}),
        )
        .await
        .map(|reply| reply["row"]["marker"].clone())
        .map_err(|refusal| refusal.code)
}

/// The app reads hold nothing of a session from before a move once the
/// move installs another machine's copy over it, under the session's
/// runner or another runner of the same harness and session. The session
/// is known under the runner the move installed it for, and until its next
/// Setup the parts only a Setup makes answer not ready; the earlier
/// runner's name no longer matches it. The same holds on the source once
/// it releases the session, where it is answered as one this process never
/// saw. Another session's projection is left as it was.
#[tokio::test]
async fn the_app_reads_hold_nothing_of_a_session_a_move_replaced_or_released() {
    for runner in [RUNNER, "other-runner"] {
        let (a, b) = machines(&["s1"]);
        seed(&a.conn(), "s1", PROJECT);
        let earlier = SessionRef::new(runner, HARNESS, "s1");
        // What b projected of the session while it ran there before.
        b.module
            .app_read()
            .publish(projection(earlier.clone(), "earlier"));
        b.module.app_read().publish(projection(key("b1"), "b1"));
        a.module.app_read().publish(projection(key("s1"), "source"));
        assert_eq!(app_meta(&b, &earlier).await, Ok(json!("earlier")));
        assert_eq!(app_meta(&a, &key("s1")).await, Ok(json!("source")));

        move_session(&a, &b, CUT, "machine-b").await;
        let never_seen = app_meta(&b, &key("never-seen")).await.unwrap_err();
        assert_eq!(never_seen, "session_not_found");
        for session in [&earlier, &key("s1")] {
            // The installed copy is known under the move's runner only.
            let expected = if session.runner == RUNNER {
                "store_unavailable"
            } else {
                "session_runner_mismatch"
            };
            assert_eq!(
                app_meta(&b, session).await,
                Err(expected.to_owned()),
                "{runner}"
            );
            let refused = b
                .module
                .app_request(
                    "session_data.read",
                    json!({"session": session, "section": "meta"}),
                )
                .await
                .unwrap_err();
            assert_eq!(refused.code, expected, "{runner}");
        }
        assert_eq!(app_meta(&b, &key("b1")).await, Ok(json!("b1")));
        // Past the source's gate, which refuses the session session_moved.
        assert_eq!(app_meta(&a, &key("s1")).await, Err(never_seen));
    }
}

/// Broca's module id, the owner of the `broca-session` kind.
const BROCA: &str = "broca";

/// A Broca session's ref, as Broca registers it: the session's llm-runner
/// `sessionRef`, which is also its stream on the door.
fn broca_ref(session: &str) -> String {
    source::session_ref(&SessionRef::new(BROCA, HARNESS, session))
}

/// Entorhinal's binding of a Broca session under its ref.
fn bind_broca(shared: &Shared, session: &str) {
    shared.bindings.lock().unwrap().insert(
        broca_ref(session),
        json!({
            "agent_id": "agent_0000000000000101",
            "ref_kind": "broca-session",
            "ref": broca_ref(session),
            "harness": HARNESS,
            "session_id": session,
            "project_root": null,
            "incarnation": "0123456789abcdef",
            "runner": BROCA,
        }),
    );
}

/// Entorhinal on a machine a session moves to binds no session under its
/// ref until the move is activated.
fn unbind(shared: &Shared, reference: &str) {
    shared.bindings.lock().unwrap().remove(reference).unwrap();
}

impl Machine {
    /// `op` for `broca-session` refs, named by their values.
    async fn broca(
        &self,
        op: &str,
        cut: &str,
        values: &[impl AsRef<str>],
    ) -> Result<Value, ErrorBody> {
        let refs: Vec<Value> = values
            .iter()
            .map(|value| json!({"ref_kind": "broca-session", "ref": value.as_ref()}))
            .collect();
        let mut params = json!({"refs": refs, "cutId": cut});
        if op == "release" {
            params["holder"] = json!("the other machine");
        }
        self.call(&format!("agent_data.{op}"), params).await
    }

    /// `op` for refs given as `(kind, value)`.
    async fn refs(&self, op: &str, cut: &str, refs: &[(&str, &str)]) -> Result<Value, ErrorBody> {
        let refs: Vec<Value> = refs
            .iter()
            .map(|(kind, value)| json!({"ref_kind": kind, "ref": value}))
            .collect();
        let mut params = json!({"refs": refs, "cutId": cut});
        if op == "release" {
            params["holder"] = json!("the other machine");
        }
        self.call(&format!("agent_data.{op}"), params).await
    }

    /// [`Self::send_out`] for `broca-session` refs.
    async fn broca_out(&self, cut: &str, values: &[impl AsRef<str>]) -> Value {
        let prepared = self.broca("prepare", cut, values).await.unwrap();
        self.seal(cut, &prepared);
        self.broca("export", cut, values).await.unwrap();
        prepared
    }

    async fn broca_diverged(&self, cut: &str, values: &[impl AsRef<str>]) -> Vec<String> {
        self.broca("diverged", cut, values).await.unwrap()["refs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| entry["state"].as_str().unwrap().to_owned())
            .collect()
    }

    fn broca_entry(&self, session: &str) -> Option<journal_file::SessionEntry> {
        self.module
            .journal()
            .contents()
            .unwrap()
            .session(BROCA, HARNESS, session)
            .cloned()
    }

    fn broca_gate(&self, session: &str) -> Result<(), &'static str> {
        self.module
            .journal()
            .gate()
            .check(&SessionRef::new(BROCA, HARNESS, session))
            .map_err(|gated| gated.code)
    }
}

/// A Broca session moved to a machine whose Entorhinal binds no session
/// under its ref yet, as Entorhinal binds it only once the move is
/// activated: `diverged` answers `at_cut` without reading the cut, `import`
/// takes the session from the snapshot the cut holds under the ref, and
/// `abort` and `activate` work from what `import` recorded. The move back
/// to the first machine, where Entorhinal still binds the ref and the
/// journal records the session released, replaces its hidden copy.
#[tokio::test]
async fn a_broca_session_moves_to_a_machine_whose_entorhinal_does_not_bind_it_yet() {
    let shared = Arc::new(Shared::default());
    bind_broca(&shared, "s1");
    let (a, b, c) = (
        Machine::new(&shared),
        Machine::new(&shared),
        Machine::new(&shared),
    );
    seed(&a.conn(), "s1", PROJECT);
    let before = a.fingerprint("s1");
    let s1 = broca_ref("s1");
    let prepared = a.broca_out(CUT, &[&s1]).await;
    assert_eq!(prepared["items"][0]["sessionRef"], json!(s1));
    unbind(&shared, &s1);

    assert_eq!(b.broca_diverged(CUT, &[&s1]).await, ["at_cut"]);
    // Not even a cut the door cannot serve is read.
    assert_eq!(b.broca_diverged(THIRD, &[&s1]).await, ["at_cut"]);

    // A receiver that aborts after its import drops the staging.
    c.broca("import", CUT, &[&s1]).await.unwrap();
    assert_eq!(
        c.broca_entry("s1")
            .unwrap()
            .moving
            .map(|moving| moving.state),
        Some(MovingState::Staged)
    );
    assert_eq!(c.broca("abort", CUT, &[&s1]).await.unwrap(), json!({}));
    assert_eq!(c.status(CUT).await, "aborted");
    assert_eq!(c.broca_entry("s1"), None);
    assert!(!source::cut_folder(&c.db, CUT).exists());
    assert_eq!(c.fingerprint("s1").rows, 0);

    let imported = b.broca("import", CUT, &[&s1]).await.unwrap();
    for member in ["sessionRef", "endOffset", "digest"] {
        assert_eq!(
            imported["items"][0][member], prepared["items"][0][member],
            "{member}"
        );
    }
    assert_eq!(b.broca_gate("s1"), Err(SESSION_MOVING));
    assert_eq!(b.fingerprint("s1").rows, 0);
    a.broca("release", CUT, &[&s1]).await.unwrap();
    assert_eq!(b.broca("activate", CUT, &[&s1]).await.unwrap(), json!({}));
    assert_eq!(b.status(CUT).await, "activated");
    assert_eq!(b.fingerprint("s1"), before);
    assert_eq!(b.broca_gate("s1"), Ok(()));
    assert_eq!(
        b.broca_entry("s1").unwrap().baseline,
        Some(a.marked_fingerprint("s1"))
    );

    // Entorhinal binds the ref once the move is activated. The first
    // machine keeps its hidden copy and the session's tombstone.
    bind_broca(&shared, "s1");
    assert_eq!(a.broca_gate("s1"), Err(SESSION_MOVED));
    assert!(a.broca_entry("s1").unwrap().released.is_some());
    b.broca_out(BACK, &[&s1]).await;
    assert_eq!(a.broca_diverged(BACK, &[&s1]).await, ["at_cut"]);
    a.broca("import", BACK, &[&s1]).await.unwrap();
    b.broca("release", BACK, &[&s1]).await.unwrap();
    assert_eq!(a.broca("activate", BACK, &[&s1]).await.unwrap(), json!({}));
    assert_eq!(a.broca_gate("s1"), Ok(()));
    assert_eq!(a.fingerprint("s1"), before);
    let entry = a.broca_entry("s1").unwrap();
    assert_eq!((entry.moving, entry.released), (None, None));
    assert_eq!(entry.baseline, Some(a.marked_fingerprint("s1")));
    assert_eq!(b.broca_gate("s1"), Err(SESSION_MOVED));
}

/// Without Entorhinal's binding, a cut names a Broca ref's session only if
/// the snapshot under the ref hashes to the ref and runs under Broca. A
/// snapshot of another session copied under the ref, or of a session of
/// another runner whose `sessionRef` is the ref, is refused
/// `incompatible_version` and nothing is staged.
#[tokio::test]
async fn import_refuses_a_cut_under_a_broca_ref_that_names_another_session() {
    let shared = Arc::new(Shared::default());
    bind_broca(&shared, "s2");
    let a = Machine::new(&shared);
    seed(&a.conn(), "s2", PROJECT);
    let s2 = broca_ref("s2");
    a.broca_out(CUT, &[&s2]).await;
    unbind(&shared, &s2);
    // The stream of s2 and its seal, under the ref of s1.
    let s1 = broca_ref("s1");
    {
        let mut door = shared.door.lock().unwrap();
        let stream = door.streams[&s2].clone();
        let seal = door.sealed[&(CUT.to_owned(), s2.clone())].clone();
        door.streams.insert(s1.clone(), stream);
        door.sealed.insert((CUT.to_owned(), s1.clone()), seal);
    }
    // The pi-session ref of s1 names the stream of a session of
    // thalamus-harness, not of Broca.
    let (b, _) = machines(&["s1"]);
    seed(&b.conn(), "s1", PROJECT);
    b.send_out(BACK, &["s1"]).await;
    let thalamus = source::session_ref(&key("s1"));

    let c = Machine::new(&shared);
    let c_on_b = Machine::new(&b.shared);
    for (machine, cut, value, said) in [
        (&c, CUT, &s1, "whose sessionRef is"),
        (
            &c_on_b,
            BACK,
            &thalamus,
            "which runs under thalamus-harness, not under broca",
        ),
    ] {
        let refused = machine.broca("import", cut, &[value]).await.unwrap_err();
        assert_eq!(code(&refused), "incompatible_version", "{said}");
        assert!(refused.message.contains(said), "{}", refused.message);
        assert_eq!(machine.status(cut).await, "none");
        assert!(!source::cut_folder(&machine.db, cut).exists());
        assert!(machine
            .module
            .journal()
            .contents()
            .unwrap()
            .sessions
            .is_empty());
    }
}

/// A ref can also be the session's own id. Its kind then says under which
/// runner and harness to look for the session in the cut. Such a session
/// moves to a machine whose Entorhinal does not bind it yet, and back.
#[tokio::test]
async fn a_ref_that_is_the_sessions_id_moves_to_a_machine_that_does_not_bind_it_yet() {
    for (kind, runner, harness) in [
        ("claude-code-session", RUNNER, "claude-code"),
        ("antigravity-session", RUNNER, "antigravity"),
        ("opencode2-session", RUNNER, "opencode2"),
        ("pi-session", RUNNER, "pi"),
        ("broca-session", "broca", "broca"),
    ] {
        let session = SessionRef::new(runner, harness, "ses_one");
        let shared = Arc::new(Shared::default());
        let bind = || {
            shared.bindings.lock().unwrap().insert(
                "ses_one".into(),
                json!({
                    "agent_id": "agent_0000000000000101",
                    "ref_kind": kind,
                    "ref": "ses_one",
                    "harness": harness,
                    "session_id": "ses_one",
                    "project_root": null,
                    "incarnation": "0123456789abcdef",
                    "runner": runner,
                }),
            );
        };
        bind();
        let (a, b) = (Machine::new(&shared), Machine::new(&shared));
        let refs = [(kind, "ses_one")];
        a.conn()
            .execute(
                "INSERT INTO session_projects (session_id, harness, project_path, updated_at)
                 VALUES ('ses_one', ?1, ?2, 1)",
                params![harness, PROJECT],
            )
            .unwrap();
        let rows = |machine: &Machine| -> i64 {
            machine
                .conn()
                .query_row(
                    "SELECT count(*) FROM session_projects WHERE session_id = 'ses_one' AND harness = ?1",
                    [harness],
                    |row| row.get(0),
                )
                .unwrap()
        };
        let gate = |machine: &Machine| {
            machine
                .module
                .journal()
                .gate()
                .check(&session)
                .map_err(|gated| gated.code)
        };

        let prepared = a.refs("prepare", CUT, &refs).await.unwrap();
        assert_eq!(
            prepared["items"][0]["sessionRef"],
            json!(source::session_ref(&session)),
            "{kind}"
        );
        a.seal(CUT, &prepared);
        a.refs("export", CUT, &refs).await.unwrap();
        unbind(&shared, "ses_one");

        assert_eq!(
            b.refs("diverged", CUT, &refs).await.unwrap(),
            json!({"refs": [{"state": "at_cut"}]}),
            "{kind}"
        );
        let imported = b.refs("import", CUT, &refs).await.unwrap();
        assert_eq!(
            imported["items"][0]["digest"],
            prepared["items"][0]["digest"]
        );
        assert_eq!((rows(&b), gate(&b)), (0, Err(SESSION_MOVING)), "{kind}");
        a.refs("release", CUT, &refs).await.unwrap();
        b.refs("activate", CUT, &refs).await.unwrap();
        assert_eq!((rows(&b), gate(&b)), (1, Ok(())), "{kind}");
        assert_eq!(gate(&a), Err(SESSION_MOVED), "{kind}");

        bind();
        let prepared = b.refs("prepare", BACK, &refs).await.unwrap();
        b.seal(BACK, &prepared);
        b.refs("export", BACK, &refs).await.unwrap();
        a.refs("import", BACK, &refs).await.unwrap();
        b.refs("release", BACK, &refs).await.unwrap();
        a.refs("activate", BACK, &refs).await.unwrap();
        assert_eq!((rows(&a), gate(&a)), (1, Ok(())), "{kind}");
        assert_eq!(gate(&b), Err(SESSION_MOVED), "{kind}");
    }
}

/// The stream a ref leads to can hold a snapshot of another session, or none
/// at all. Neither is taken for the ref's session, and nothing is staged.
#[tokio::test]
async fn import_refuses_a_cut_without_the_session_that_an_id_names() {
    let shared = Arc::new(Shared::default());
    let (a, _) = machines(&["s2"]);
    seed(&a.conn(), "s2", PROJECT);
    a.send_out(CUT, &["s2"]).await;
    {
        let from = a.shared.door.lock().unwrap();
        let mut door = shared.door.lock().unwrap();
        let (s1, s2) = (
            source::session_ref(&key("s1")),
            source::session_ref(&key("s2")),
        );
        door.streams.insert(s1.clone(), from.streams[&s2].clone());
        door.sealed.insert(
            (CUT.to_owned(), s1),
            from.sealed[&(CUT.to_owned(), s2)].clone(),
        );
    }
    let b = Machine::new(&shared);
    let refused = b.op("import", CUT, &["s1"]).await.unwrap_err();
    assert_eq!(code(&refused), "incompatible_version");
    assert!(
        refused.message.contains("whose sessionRef is"),
        "{}",
        refused.message
    );
    // The door has a stream of the Pi chat s1, not of a Claude Code chat s1.
    let other = [("claude-code-session", "s1")];
    let refused = b.refs("import", CUT, &other).await.unwrap_err();
    assert_ne!(code(&refused), "incompatible_version", "{refused:?}");
    assert_eq!(b.status(CUT).await, "none");
    assert!(!source::cut_folder(&b.db, CUT).exists());
}

#[path = "crash_tests.rs"]
mod crash_tests;

#[path = "takeover_tests.rs"]
mod takeover_tests;

#[cfg(feature = "context-db-timing")]
#[path = "install_lock_tests.rs"]
mod install_lock_tests;

#[path = "local_move_tests.rs"]
mod local_move_tests;

#[path = "operation_compat_tests.rs"]
mod operation_compat_tests;

#[path = "moved_numbers_move_tests.rs"]
mod moved_numbers_move_tests;
#[path = "moved_surfaces_tests.rs"]
mod moved_surfaces_tests;

#[path = "marked_store_move_tests.rs"]
mod marked_store_move_tests;

#[path = "published_samples_tests.rs"]
mod published_samples_tests;

#[path = "receiver_app_read_tests.rs"]
mod app_read_tests;

#[tokio::test]
async fn a_start_deletes_the_copies_of_damaged_summaries_of_a_chat_that_is_gone() {
    let (_, machine) = machines(&[]);
    let db = machine.module.inner.db.as_ref().unwrap();
    let file = crate::context_db::damaged_summaries::tests::copy_of(db, HARNESS, "s1");
    let _machine = machine.restart().await;
    assert!(!file.exists());
}
