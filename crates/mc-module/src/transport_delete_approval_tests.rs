use super::*;
use subc_client_rs::{ModuleHandle, RequestPool};
use subc_protocol::{Flags, Frame, FrameType, ModuleHelloAckBody, Priority, PROTOCOL_VERSION};
use subc_transport::{authenticate_server, read_frame, write_frame, ConnectionInfo, Endpoint};
use tokio::net::{TcpListener, TcpStream};

const COMMAND: u16 = 7;
const APP: u16 = 8;

struct WireFixture {
    _dir: tempfile::TempDir,
    wire: TcpStream,
    handle: ModuleHandle,
    task: tokio::task::JoinHandle<()>,
    joins: tokio::sync::mpsc::UnboundedReceiver<()>,
    ids: [i64; 2],
}

impl Drop for WireFixture {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl WireFixture {
    async fn start() -> Self {
        let dir = tempfile::tempdir().unwrap();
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
        let register = tokio::spawn(async move {
            let (handle, serve) = subc_client_rs::serve_with_handle(
                &path,
                manifest(crate::MODULE_ID),
                Handler::new(module),
            )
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
        read_frame(&mut self.wire).await.unwrap().unwrap()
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
}

#[tokio::test]
async fn eight_delete_slots_queue_only_deletes_and_a_freed_slot_refuses_the_ninth() {
    let mut fixture = WireFixture::start().await;
    let first = fixture.prepare(fixture.ids[0], "leader", 10).await;
    let ninth = fixture.prepare(fixture.ids[1], "other", 11).await;
    tokio::time::pause();
    // Socket readiness is a real event; do not let an idle Tokio timer move
    // the confirmation deadline while this test holds the daemon's answer.
    let (release_clock, held) = tokio::sync::oneshot::channel::<()>();
    let hold_clock = tokio::task::spawn_blocking(move || {
        let _ = held.blocking_recv();
    });

    fixture
        .send(FrameType::Request, COMMAND, 101, first.clone())
        .await;
    let prompt = fixture.next().await;
    assert_eq!(prompt.header.channel, 0);
    let body: Value = serde_json::from_slice(&prompt.body).unwrap();
    assert_eq!(
        body,
        json!({"op":"operator.confirm", "kind":"operation", "route_channel":COMMAND,
        "route_epoch":1, "operation":"global_memory_delete", "summary":"Delete 1 global memory for good"})
    );

    for corr in 102..=108 {
        fixture
            .send(FrameType::Request, COMMAND, corr, first.clone())
            .await;
    }
    for _ in 0..7 {
        fixture.joins.recv().await.unwrap();
    }
    fixture.send(FrameType::Request, COMMAND, 109, ninth).await;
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
    let pools = fixture.handle.request_pool_snapshots();
    let deletes = pools
        .iter()
        .find(|pool| pool.pool == RequestPool::LongHeld)
        .unwrap();
    assert_eq!((deletes.limit, deletes.in_use, deletes.waiting), (8, 8, 1));

    // Cancelling a repeat frees its request slot without cancelling the
    // leader. The different delete reaches the busy refusal, not the daemon.
    fixture
        .send(FrameType::Cancel, COMMAND, 108, Value::Null)
        .await;
    let mut busy = None;
    for _ in 0..2 {
        let frame = fixture.next().await;
        assert!(
            matches!(frame.header.corr, 108 | 109),
            "unexpected frame: {frame:?}"
        );
        if frame.header.corr == 109 {
            busy = Some(serde_json::from_slice::<Value>(&frame.body).unwrap());
        }
    }
    assert_eq!(busy.unwrap(), json!({"outcome":"approval_busy"}));

    fixture
        .send(
            FrameType::Error,
            0,
            prompt.header.corr,
            json!({"code":"operator_declined","message":"declined"}),
        )
        .await;
    let mut answered = Vec::new();
    for _ in 101..=107 {
        let frame = fixture.next().await;
        assert_eq!(frame.header.ty, FrameType::Response);
        assert_eq!(
            serde_json::from_slice::<Value>(&frame.body).unwrap(),
            json!({"outcome":"approval_declined"})
        );
        answered.push(frame.header.corr);
    }
    answered.sort_unstable();
    assert_eq!(answered, (101..=107).collect::<Vec<_>>());
    drop(release_clock);
    hold_clock.await.unwrap();
}
