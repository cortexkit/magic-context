use super::*;
use subc_client_rs::{ModuleHandle, RequestPool};
use subc_protocol::{Flags, Frame, FrameType, ModuleHelloAckBody, Priority, PROTOCOL_VERSION};
use subc_transport::{authenticate_server, read_frame, write_frame, ConnectionInfo, Endpoint};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, Semaphore};

const COMMAND: u16 = 7;
const APP: u16 = 8;

#[test]
fn manifest_does_not_declare_any_operation_confirmable_ahead_of_time() {
    for moves in [false, true] {
        let manifest = serde_json::to_value(offline_manifest_for(crate::MODULE_ID, moves)).unwrap();
        assert!(
            manifest.get("confirm_operations").is_none_or(|value| {
                value.is_null() || value.as_array().is_some_and(Vec::is_empty)
            }),
            "the manifest must not predeclare operations for confirmation: {:?}",
            manifest.get("confirm_operations")
        );
    }
}

struct WireFixture {
    _dir: tempfile::TempDir,
    wire: TcpStream,
    handle: ModuleHandle,
    task: tokio::task::JoinHandle<()>,
    joins: tokio::sync::mpsc::UnboundedReceiver<()>,
    ids: [i64; 2],
    entered: mpsc::UnboundedReceiver<u64>,
    release: Arc<Semaphore>,
}

struct HeldHandlers {
    handler: Handler,
    hold: &'static [u64],
    entered: mpsc::UnboundedSender<u64>,
    release: Arc<Semaphore>,
}

#[async_trait]
impl ModuleHandler for HeldHandlers {
    fn request_pools(&self) -> subc_client_rs::RequestPools {
        self.handler.request_pools()
    }

    async fn on_bind(&self, request: &RouteBindRequest) -> BindDecision {
        self.handler.on_bind(request).await
    }

    async fn handle(&self, ctx: RequestCtx, body: Vec<u8>) -> HandlerOutcome {
        if self.hold.contains(&ctx.corr()) {
            // Hold the real SDK slot before the command can answer; otherwise
            // even an in-flight repeat could finish before the next request.
            self.entered.send(ctx.corr()).unwrap();
            self.release.acquire().await.unwrap().forget();
        }
        self.handler.handle(ctx, body).await
    }
}

impl Drop for WireFixture {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl WireFixture {
    async fn start() -> Self {
        Self::start_holding(&[]).await
    }

    async fn start_holding(hold: &'static [u64]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        // With a group-writable umask the writer of the connection file would
        // refuse this folder.
        crate::private_permissions::tighten_tree(dir.path());
        let path = dir.path().join("connection.json");
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let info = ConnectionInfo {
            schema: 1,
            wire_version: Some(PROTOCOL_VERSION),
            endpoints: vec![Endpoint {
                host: "127.0.0.1".into(),
                port: listener.local_addr().unwrap().port(),
            }],
            key: vec![42; 32],
            daemon_id: [43; 16],
            pid: std::process::id(),
            daemon_ver: "fixture".into(),
        };
        subc_transport::connection_file::write_atomic(&path, &info).unwrap();
        let db_path = dir.path().join("context.db");
        crate::context_db::ContextDb::create_for_tests(&db_path).unwrap();
        let db = crate::context_db::ContextDb::open(&db_path).unwrap();
        let ids = db.with_connection(|db| {
            ["First test memory", "Other test memory"].map(|content| {
                db.execute("INSERT INTO memories(level, owner_id, category, origin_category, content, normalized_hash,
                    importance, status, first_seen_at, created_at, updated_at, last_seen_at)
                    VALUES ('global', 'self', 'base:preferences', 'PREFERENCES', ?1, ?1, 50, 'active', 1, 1, 1, 1)", [content]).unwrap();
                db.last_insert_rowid()
            })
        });
        let module = Module::new(
            SubcRunnerClient::new(path.clone(), Arc::new(ChildScopes::new(crate::MODULE_ID))),
            crate::pass::Settings::default(),
            Some(db),
            Some(crate::store::Store::open(&dir.path().join("sessions.db")).unwrap()),
        );
        let joins = module.observe_delete_joins();
        let (entered_tx, entered) = mpsc::unbounded_channel();
        let release = Arc::new(Semaphore::new(0));
        let handler = HeldHandlers {
            handler: Handler::new(module),
            hold,
            entered: entered_tx,
            release: Arc::clone(&release),
        };
        let register = tokio::spawn(async move {
            let (handle, serve) =
                subc_client_rs::serve_with_handle(&path, manifest(crate::MODULE_ID), handler)
                    .await
                    .unwrap();
            (
                handle,
                tokio::spawn(async move {
                    let _ = serve.await;
                }),
            )
        });
        let (mut wire, _) = listener.accept().await.unwrap();
        wire.set_nodelay(true).unwrap();
        authenticate_server(
            &mut wire,
            &info.key,
            &info.daemon_id,
            &info.daemon_ver,
            Duration::from_secs(30),
        )
        .await
        .unwrap();
        let hello = read_frame(&mut wire).await.unwrap().unwrap();
        assert_eq!(hello.header.ty, FrameType::Hello);
        let ack = ModuleHelloAckBody {
            negotiated_ver: PROTOCOL_VERSION,
            subc_ops: vec!["operator.confirm".into()],
            subc_capabilities: vec![],
            storage: None,
            machine_id: None,
            resume_token: None,
        };
        write_frame(
            &mut wire,
            &Frame::build(
                FrameType::HelloAck,
                hello.header.flags,
                0,
                0,
                hello.header.corr,
                serde_json::to_vec(&ack).unwrap(),
            )
            .unwrap(),
        )
        .await
        .unwrap();
        let (handle, task) = register.await.unwrap();
        let mut fixture = Self {
            _dir: dir,
            wire,
            handle,
            task,
            joins,
            ids,
            entered,
            release,
        };
        fixture
            .send(
                FrameType::Request,
                0,
                2,
                json!({
                    "op":"route.bind", "route_channel":COMMAND, "epoch":1,
                    "target":{"kind":"management_surface", "module_id":crate::MODULE_ID},
                    "identity":{"harness":"", "session":"commands"},
                    "principal":{"kind":"reserved", "module_id":"occipital"}
                }),
            )
            .await;
        assert_eq!(fixture.answer(2).await["op"], "route.bind");
        fixture.send(FrameType::Request, 0, 3, json!({
            "op":"route.bind", "route_channel":APP, "epoch":1,
            "target":{"kind":"internal_service", "module_id":crate::MODULE_ID, "service_id":crate::app_read::ROLE.0},
            "identity":{"harness":"desktop", "session":"read"},
            "principal":{"kind":"direct"}, "operator_app":{"app":"alfonso-desktop", "pid":4242},
        })).await;
        assert_eq!(fixture.answer(3).await["op"], "route.bind");
        fixture
    }

    async fn send(&mut self, ty: FrameType, channel: u16, corr: u64, value: Value) {
        let (priority, epoch) = if channel == 0 {
            (Priority::Passive, 0)
        } else {
            (Priority::Interactive, 1)
        };
        let body = if ty == FrameType::Cancel {
            Vec::new()
        } else {
            serde_json::to_vec(&value).unwrap()
        };
        let flags = Flags::new(false, priority, false);
        write_frame(
            &mut self.wire,
            &Frame::build(ty, flags, channel, epoch, corr, body).unwrap(),
        )
        .await
        .unwrap();
    }

    async fn next(&mut self) -> Frame {
        tokio::time::timeout(Duration::from_secs(15), read_frame(&mut self.wire))
            .await
            .expect("the expected wire reply did not arrive while the prompt was held")
            .unwrap()
            .unwrap()
    }

    async fn answer(&mut self, correlation: u64) -> Value {
        let reply = self.next().await;
        assert_eq!(
            reply.header.corr, correlation,
            "unexpected frame: {reply:?}"
        );
        let body = serde_json::from_slice::<Value>(&reply.body).unwrap();
        assert_eq!(reply.header.ty, FrameType::Response, "{body}");
        body
    }

    async fn prepare(&mut self, row: i64, id: &str, correlation: u64) -> Value {
        let mut params = json!({"id":"global_memory_delete", "subject":{"kind":"computer"},
            "args":{"ids":row.to_string()},"caller":{"app":"desktop", "admission":"operator_app"}});
        self.send(
            FrameType::Request,
            COMMAND,
            correlation,
            json!({"method":"commands.preview","params":params}),
        )
        .await;
        let preview = self.answer(correlation).await;
        assert_eq!(preview["available"], true, "{preview}");
        params["preview_version"] = preview["version"].clone();
        params["request_id"] = json!(id);
        json!({"method":"commands.run", "params":params})
    }

    fn delete_slots(&self) -> (usize, usize, usize) {
        let pool = self
            .handle
            .request_pool_snapshots()
            .into_iter()
            .find(|pool| pool.pool == RequestPool::LongHeld)
            .unwrap();
        (pool.limit, pool.in_use, pool.waiting)
    }

    fn answers(&self, id: &str) -> Vec<String> {
        rusqlite::Connection::open(self._dir.path().join("sessions.db"))
            .unwrap()
            .prepare("SELECT answer FROM owner_command_answers WHERE request_id = ?1")
            .unwrap()
            .query_map([id], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    fn memories(&self) -> Vec<Vec<rusqlite::types::Value>> {
        let conn = rusqlite::Connection::open(self._dir.path().join("context.db")).unwrap();
        let mut query = conn.prepare("SELECT * FROM memories ORDER BY id").unwrap();
        let columns = query.column_count();
        query
            .query_map([], |row| (0..columns).map(|i| row.get(i)).collect())
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    async fn open_prompt(&mut self, run: &Value) -> Frame {
        self.send(FrameType::Request, COMMAND, 101, run.clone())
            .await;
        let frame = self.next().await;
        assert_eq!(
            (frame.header.channel, frame.header.ty),
            (0, FrameType::Request)
        );
        assert_eq!(
            serde_json::from_slice::<Value>(&frame.body).unwrap(),
            json!({
                "op":"operator.confirm", "kind":"operation", "route_channel":COMMAND,
                "route_epoch":1, "operation":"global_memory_delete", "summary":"Delete 1 global memory for good"
            })
        );
        frame
    }

    async fn fill_repeat_slots(&mut self, run: &Value) {
        for corr in 102..=107 {
            self.send(FrameType::Request, COMMAND, corr, run.clone())
                .await;
        }
        for _ in 0..6 {
            self.joins.recv().await.unwrap();
        }
        assert_eq!(self.delete_slots(), (9, 7, 0));
    }

    async fn hold_request(&mut self, corr: u64, run: &Value) {
        self.send(FrameType::Request, COMMAND, corr, run.clone())
            .await;
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(15), self.entered.recv())
                .await
                .expect("the request did not reach the handler"),
            Some(corr)
        );
    }

    async fn refuse_excess_repeat(&mut self, run: &Value) {
        self.send(FrameType::Request, COMMAND, 108, run.clone())
            .await;
        assert_retryable_unavailable(self.next().await, 108);
        let id = run["params"]["request_id"].as_str().unwrap();
        assert_eq!(self.answers(id), [r#"{"outcome":"approval_unavailable"}"#]);
    }

    async fn joined_replies(&mut self, outcome: &str, withdrawn: Option<u64>) -> Value {
        let mut replies = std::collections::BTreeMap::new();
        while replies.len() < 7 {
            let frame = self.next().await;
            if frame.header.ty == FrameType::Cancel {
                assert_eq!(frame.header.channel, 0);
                assert_eq!(Some(frame.header.corr), withdrawn);
                continue;
            }
            assert_eq!(
                (frame.header.channel, frame.header.ty),
                (COMMAND, FrameType::Response)
            );
            let body: Value = serde_json::from_slice(&frame.body).unwrap();
            assert_eq!(body["outcome"], outcome);
            assert!(replies.insert(frame.header.corr, body).is_none());
        }
        assert!(replies.keys().copied().eq(101..=107));
        let answer = replies.remove(&101).unwrap();
        assert!(replies.values().all(|joined| *joined == answer));
        answer
    }

    async fn assert_stored_replay(&mut self, run: Value, first_answer: Value) {
        let id = run["params"]["request_id"].as_str().unwrap().to_owned();
        let stored = self.answers(&id);
        assert_eq!(stored.len(), 1);
        assert_eq!(
            serde_json::from_str::<Value>(&stored[0]).unwrap(),
            first_answer
        );
        let rows = self.memories();
        self.send(FrameType::Request, COMMAND, 112, run).await;
        assert_eq!(self.answer(112).await, first_answer);
        assert_eq!(self.answers(&id), stored);
        assert_eq!(self.memories(), rows);
    }
}

fn assert_retryable_unavailable(frame: Frame, corr: u64) {
    assert_eq!(
        (frame.header.channel, frame.header.corr, frame.header.ty),
        (COMMAND, corr, FrameType::Error)
    );
    let error: Value = serde_json::from_slice(&frame.body).unwrap();
    assert_eq!(error["code"], "unavailable");
    assert_eq!(
        error["message"],
        "The command could not run now; nothing changed. Retry with the same request_id."
    );
    assert!(error["detail"].is_null(), "{error}");
}

#[tokio::test]
async fn ninth_delete_replies_busy_while_eight_are_in_flight() {
    let mut fixture = WireFixture::start_holding(&[108]).await;
    let first = fixture.prepare(fixture.ids[0], "leader", 10).await;
    let ninth = fixture.prepare(fixture.ids[1], "other", 11).await;
    let prompt = fixture.open_prompt(&first).await;
    fixture.fill_repeat_slots(&first).await;
    fixture.hold_request(108, &first).await;
    assert_eq!(fixture.delete_slots(), (9, 8, 0));
    fixture.send(FrameType::Request, COMMAND, 109, ninth).await;
    assert_eq!(
        fixture.answer(109).await,
        json!({"outcome":"approval_busy"})
    );
    fixture
        .send(
            FrameType::Request,
            COMMAND,
            110,
            json!({"method":"commands.describe","params":{}}),
        )
        .await;
    fixture
        .send(
            FrameType::Request,
            APP,
            111,
            json!({"method":"memories.get","params":{"id":fixture.ids[0]}}),
        )
        .await;
    let mut ordinary = std::collections::BTreeMap::new();
    for _ in 0..2 {
        let frame = fixture.next().await;
        assert_eq!(frame.header.ty, FrameType::Response);
        let body = serde_json::from_slice::<Value>(&frame.body).unwrap();
        assert!(ordinary.insert(frame.header.corr, body).is_none());
    }
    assert!(ordinary[&110]["commands"].is_array());
    assert!(
        ordinary[&111]["result"]["memory"].is_object(),
        "{}",
        ordinary[&111]
    );
    assert_eq!(fixture.delete_slots(), (9, 8, 0));
    fixture.release.add_permits(1);
    assert_retryable_unavailable(fixture.next().await, 108);

    fixture
        .send(
            FrameType::Error,
            0,
            prompt.header.corr,
            json!({"code":"operator_declined","message":"declined"}),
        )
        .await;
    let first_answer = fixture.joined_replies("approval_declined", None).await;
    fixture.assert_stored_replay(first, first_answer).await;
}

#[tokio::test]
async fn saturated_delete_pool_refuses_without_storing_the_request() {
    let mut fixture = WireFixture::start_holding(&[108, 109]).await;
    let first = fixture.prepare(fixture.ids[0], "leader", 10).await;
    let excess = fixture.prepare(fixture.ids[1], "excess", 11).await;
    fixture.open_prompt(&first).await;
    fixture.fill_repeat_slots(&first).await;
    fixture.hold_request(108, &first).await;
    fixture.hold_request(109, &first).await;
    assert_eq!(fixture.delete_slots(), (9, 9, 0));

    fixture
        .send(FrameType::Request, COMMAND, 110, excess.clone())
        .await;
    assert_retryable_unavailable(fixture.next().await, 110);
    assert!(fixture.answers("excess").is_empty());
    assert_eq!(fixture.delete_slots(), (9, 9, 0));

    fixture.release.add_permits(2);
    let mut released = [fixture.next().await, fixture.next().await];
    released.sort_by_key(|frame| frame.header.corr);
    for (frame, corr) in released.into_iter().zip(108..=109) {
        assert_retryable_unavailable(frame, corr);
    }
    fixture.send(FrameType::Request, COMMAND, 111, excess).await;
    assert_eq!(
        fixture.answer(111).await,
        json!({"outcome":"approval_busy"})
    );
    assert_eq!(
        fixture.answers("excess"),
        [r#"{"outcome":"approval_busy"}"#]
    );
}

#[tokio::test]
async fn three_thousand_delete_arrivals_drain_without_releasing_the_prompt() {
    let mut fixture = WireFixture::start().await;
    let first = fixture.prepare(fixture.ids[0], "leader", 10).await;
    let malformed = json!({"method":"commands.run", "params":{
        "id":"note_delete", "pad":"x".repeat(59_900)
    }});
    let before = fixture.memories();
    let prompt = fixture.open_prompt(&first).await;
    fixture.fill_repeat_slots(&first).await;
    fixture
        .send(FrameType::Request, COMMAND, 9_999, malformed.clone())
        .await;
    let frame = fixture.next().await;
    assert_eq!(
        (frame.header.corr, frame.header.ty),
        (9_999, FrameType::Error)
    );
    let error: Value = serde_json::from_slice(&frame.body).unwrap();
    assert_eq!(error["code"], "invalid_params");

    // Send small bursts while the seven holders remain pinned. Unlike the
    // holders, each burst must drain completely before the daemon answers.
    const BURST: u64 = 8;
    let mut sampled_max = 0;
    for start in (10_000..13_000).step_by(BURST as usize) {
        for corr in start..start + BURST {
            let body = if corr % 2 == 0 { &first } else { &malformed };
            fixture
                .send(FrameType::Request, COMMAND, corr, body.clone())
                .await;
            sampled_max = sampled_max.max(fixture.delete_slots().2);
        }
        let mut seen = std::collections::BTreeSet::new();
        for _ in 0..BURST {
            let frame = fixture.next().await;
            let corr = frame.header.corr;
            assert_eq!(
                frame.header.channel, COMMAND,
                "unexpected control frame: {frame:?}"
            );
            assert!((start..start + BURST).contains(&corr) && seen.insert(corr));
            if corr % 2 == 1 {
                assert_eq!(frame.header.ty, FrameType::Error);
                let error: Value = serde_json::from_slice(&frame.body).unwrap();
                // A request refused before the handler gets a slot is not
                // parsed. When admitted, the malformed run is still invalid.
                if error["code"] != "invalid_params" {
                    assert_retryable_unavailable(frame, corr);
                }
            } else {
                assert_retryable_unavailable(frame, corr);
            }
            sampled_max = sampled_max.max(fixture.delete_slots().2);
        }
        assert_eq!(fixture.delete_slots(), (9, 7, 0), "arrivals did not drain");
    }
    assert_eq!(
        sampled_max, 0,
        "requests queued even though the pool refuses requests when full"
    );
    println!("3,000 arrivals while a prompt waited: sampled waiting maximum {sampled_max}, zero between bursts");
    assert_eq!(
        fixture.answers("leader"),
        [r#"{"outcome":"approval_unavailable"}"#]
    );
    fixture
        .send(
            FrameType::Error,
            0,
            prompt.header.corr,
            json!({
                "code":"operator_declined", "message":"declined"
            }),
        )
        .await;
    let first_answer = fixture.joined_replies("approval_declined", None).await;
    fixture.assert_stored_replay(first, first_answer).await;
    assert_eq!(fixture.memories(), before);
}

#[tokio::test]
async fn the_callers_cancel_refuses_the_run_and_ignores_a_late_yes() {
    let mut fixture = WireFixture::start().await;
    let run = fixture.prepare(fixture.ids[0], "cancelled", 10).await;
    let before = fixture.memories();
    let prompt = fixture.open_prompt(&run).await;
    fixture.fill_repeat_slots(&run).await;
    fixture.refuse_excess_repeat(&run).await;
    fixture
        .send(FrameType::Cancel, COMMAND, 101, Value::Null)
        .await;
    // The following response is for the prompt's correlation, not for the run.
    // Send it after cancellation on the same connection so their order is fixed.
    fixture
        .send(
            FrameType::Response,
            0,
            prompt.header.corr,
            json!({
                "op":"operator.confirm", "outcome":"confirmed"
            }),
        )
        .await;
    let withheld = fixture
        .joined_replies("approval_unavailable", Some(prompt.header.corr))
        .await;
    assert_eq!(fixture.memories(), before);
    fixture.assert_stored_replay(run, withheld).await;
}

#[tokio::test]
async fn excess_repeats_replay_applied_expired_or_unavailable_after_completion() {
    for (outcome, reply) in [
        (
            "applied",
            Some((
                FrameType::Response,
                json!({"op":"operator.confirm", "outcome":"confirmed"}),
            )),
        ),
        (
            "approval_unavailable",
            Some((
                FrameType::Error,
                json!({"code":"operator_presence_unavailable", "message":"unavailable"}),
            )),
        ),
        ("approval_expired", None),
    ] {
        let mut fixture = WireFixture::start().await;
        let run = fixture.prepare(fixture.ids[0], "leader", 10).await;
        let rows = fixture.memories();
        let prompt = fixture.open_prompt(&run).await;
        fixture.fill_repeat_slots(&run).await;
        fixture.refuse_excess_repeat(&run).await;
        let withdrawn = if let Some((kind, body)) = reply {
            fixture.send(kind, 0, prompt.header.corr, body).await;
            None
        } else {
            // Advance only after the refusal has proved the original prompt
            // is open. Socket IO uses real time for the rest of the test.
            tokio::time::pause();
            tokio::time::advance(Duration::from_secs(290)).await;
            tokio::time::resume();
            Some(prompt.header.corr)
        };
        let answer = fixture.joined_replies(outcome, withdrawn).await;
        let expected = if outcome == "applied" {
            &rows[1..]
        } else {
            &rows[..]
        };
        assert_eq!(fixture.memories(), expected);
        fixture.assert_stored_replay(run, answer).await;
    }
}
