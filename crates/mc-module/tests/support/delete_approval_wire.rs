use super::*;
use mc_module::context_db::open_connection;
use rusqlite::{params, Connection};
use subc_client_rs::{
    async_trait, BindDecision, HandlerOutcome, ModuleHandler, RequestCtx, RouteBindRequest,
};
use subc_protocol::manifest::{
    Concurrency, IdentityScope, ManagementOperation, ManagementOperationKind, ModuleManifest,
    ProviderRole,
};

const DRIVE: &str = "fixture.broker_command";
const BROKER_CONNECTION: &str = "MC_TEST_DELETE_BROKER_CONNECTION";
const PROJECT: &str = "pj-delete-check";

#[test]
fn reserved_broker() {
    let Some(connection) = std::env::var_os(BROKER_CONNECTION) else {
        return;
    };
    let _ = subc_client_rs::launch_nonce();
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let connection = PathBuf::from(connection);
            let manifest = ModuleManifest::builder("occipital", env!("CARGO_PKG_VERSION"))
                .provides(vec![ProviderRole::ManagementSurface {
                    operations: vec![ManagementOperation {
                        name: DRIVE.into(),
                        kind: ManagementOperationKind::Mutate,
                        description: None,
                    }],
                    config_schema: json!({}),
                    observability: vec![],
                    identity_scope: vec![IdentityScope::Session],
                    concurrency: Concurrency::ModuleManaged,
                }])
                .build();
            let broker = Broker {
                connection: connection.clone(),
                consumer: tokio::sync::OnceCell::new(),
            };
            let (_handle, serve) = subc_client_rs::serve_with_handle(&connection, manifest, broker)
                .await
                .unwrap();
            let _ = serve.await;
        });
}

struct Broker {
    connection: PathBuf,
    consumer: tokio::sync::OnceCell<SubcConsumer>,
}

#[async_trait]
impl ModuleHandler for Broker {
    async fn on_bind(&self, _: &RouteBindRequest) -> BindDecision {
        BindDecision::accept()
    }

    async fn handle(&self, _: RequestCtx, body: Vec<u8>) -> HandlerOutcome {
        let request: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(request["method"], DRIVE);
        let consumer = self
            .consumer
            .get_or_init(|| async {
                SubcConsumer::connect(&self.connection, ConsumerOptions::default())
                    .await
                    .unwrap()
            })
            .await;
        match consumer
            .call(
                RouteTarget::ManagementSurface {
                    module_id: PROVIDER.into(),
                },
                BindIdentity::new("", "destructive-command"),
                serde_json::to_vec(&request["params"]).unwrap(),
                CallOptions {
                    timeout: Duration::from_secs(330),
                    ..CallOptions::default()
                },
            )
            .await
        {
            Ok(answer) => HandlerOutcome::Response(answer),
            Err(error) => HandlerOutcome::Error {
                code: "fixture_call_refused".into(),
                message: format!("{error:?}"),
            },
        }
    }
}

async fn broker_call(stack: &Stack, consumer: &SubcConsumer, method: &str, params: Value) -> Value {
    let body = consumer
        .call(
            RouteTarget::ManagementSurface {
                module_id: "occipital".into(),
            },
            BindIdentity::new("test", "broker-fixture"),
            wire::encode(DRIVE, &json!({"method":method, "params":params})),
            CallOptions {
                timeout: Duration::from_secs(330),
                ..CallOptions::default()
            },
        )
        .await
        .unwrap_or_else(|error| panic!("{method}: {error:?}; fixture: {}", stack.root().display()));
    serde_json::from_slice(&body).unwrap()
}

fn seed(conn: &Connection, level: &str, owner: &str) -> i64 {
    if level == "note" {
        conn.execute("INSERT INTO notes(project_path, type, status, content, session_id, harness, created_at, updated_at)
                      VALUES (?1, 'session', 'active', 'Keep this note.', 's1', 'mock', 1, 1)", [owner]).unwrap();
    } else {
        conn.execute("INSERT INTO memories(level, owner_id, category, origin_category, content, normalized_hash,
                          importance, status, first_seen_at, created_at, updated_at, last_seen_at)
                      VALUES (?1, ?2, 'swe:architecture', 'ARCHITECTURE', 'Keep this memory.', 'fixture', 50, 'active', 1, 1, 1, 1)", params![level, owner]).unwrap();
    }
    conn.last_insert_rowid()
}

fn daemon_audit(root: &Path, segments: &mut Vec<PathBuf>, lines: &mut Vec<String>) {
    for entry in fs::read_dir(root).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        if entry.file_type().unwrap().is_dir() {
            daemon_audit(&path, segments, lines);
        } else if path.extension().is_some_and(|ext| ext == "log") {
            lines.extend(
                fs::read_to_string(&path)
                    .unwrap()
                    .lines()
                    .filter(|line| line.contains("operator_confirm_audit"))
                    .map(str::to_owned),
            );
            segments.push(path);
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs the daemon and mock runner binaries; run through scripts/wire-gate.sh"]
async fn headless_daemon_refuses_every_delete_without_removing_a_row() {
    let broker = std::env::current_exe().unwrap();
    let stack = start_stack_with_broker(
        Path::new(env!("CARGO_BIN_EXE_ck-mc")),
        None,
        None,
        false,
        Some((
            &broker,
            "delete_approval_wire::reserved_broker",
            BROKER_CONNECTION,
        )),
    );
    let mut cfg = config("head");
    cfg.project = Some(mc_mock_runner::runner::Project {
        id: PROJECT.into(),
        root: stack.project_root.to_string_lossy().into_owned(),
    });
    play(
        &stack,
        &PlayRequest {
            config: cfg,
            steps: vec![answer()],
        },
    )
    .await;
    let db = open_connection(
        &stack.root().join("data/cortexkit/magic-context/mc.db"),
        Default::default(),
    )
    .unwrap();
    let consumer = SubcConsumer::connect(&stack.connection_file, ConsumerOptions::default())
        .await
        .unwrap();
    let cases = [
        (
            "global_memory_delete",
            "global",
            "self",
            json!({"kind":"computer"}),
            "global memory",
        ),
        (
            "workspace_memory_delete",
            "workspace",
            "ws-check",
            json!({"kind":"workspace","workspace_id":"ws-check"}),
            "workspace memory",
        ),
        (
            "project_memory_delete",
            "project",
            PROJECT,
            json!({"kind":"project","project_id":PROJECT}),
            "project memory",
        ),
        (
            "agent_memory_delete",
            "agent",
            "ag-check",
            json!({"kind":"agent","agent_id":"ag-check"}),
            "agent memory",
        ),
        (
            "note_delete",
            "note",
            PROJECT,
            json!({"kind":"project","project_id":PROJECT}),
            "note",
        ),
    ];
    for (command, level, owner, subject, noun) in cases {
        let id = seed(&db, level, owner);
        let caller = json!({"app":"desktop","admission":"operator_app"});
        let args = json!({"ids":id.to_string()});
        let preview = broker_call(
            &stack,
            &consumer,
            "commands.preview",
            json!({"id":command,"subject":subject,"args":args,"caller":caller}),
        )
        .await;
        assert_eq!(preview["available"], true, "{command}: {preview}");
        let reply = broker_call(
            &stack,
            &consumer,
            "commands.run",
            json!({"id":command,"subject":subject,"args":args,"caller":caller,
            "request_id":command,"preview_version":preview["version"]}),
        )
        .await;
        let outcome = reply["outcome"].as_str().unwrap();
        assert!(
            [
                "approval_declined",
                "approval_expired",
                "approval_unavailable",
                "approval_busy"
            ]
            .contains(&outcome),
            "{command}: {reply}"
        );
        let (table, expected) = if level == "note" {
            ("notes", "Keep this note.")
        } else {
            ("memories", "Keep this memory.")
        };
        let content: String = db
            .query_row(
                &format!("SELECT content FROM {table} WHERE id = ?1"),
                [id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(content, expected, "{command}");
        let mut audit = Vec::new();
        let mut segments = Vec::new();
        daemon_audit(stack.root(), &mut segments, &mut audit);
        let summary = format!("Delete 1 {noun} for good");
        assert!(
            audit
                .iter()
                .any(|line| line.contains(&summary)
                    && line.contains("operator_presence_unavailable")),
            "daemon did not report no prompt for {command}; segments: {segments:?}; audit: {audit:?}"
        );
        eprintln!(
            "{command}: daemon operator_presence_unavailable; outcome {outcome}; row unchanged"
        );
    }
}
