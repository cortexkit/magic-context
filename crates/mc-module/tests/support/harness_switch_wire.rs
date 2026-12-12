//! The harness switch service over the real wire. A throwaway subc daemon
//! runs ck-mc, the mock runner (as the old chat's runner, serving the move
//! list) and two stand-in modules: `prefrontal`, the one caller the service
//! admits, and `basal`, any other module. The stand-ins are this test
//! binary, launched again by the daemon ([`stand_in_module`]), so the
//! daemon attests them under those module ids exactly as it would the real
//! modules.
//!
//! What only the wire shows: that the daemon opens a route to the declared
//! service, that ck-mc admits the caller by the principal the daemon
//! stamped, that the list is read from the runner over the chat's own
//! route, and the reply envelope. Which rows end up where is the in-process
//! tests' subject.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use cortexkit_role_compaction::wire;
use mc_module::context_db::open_connection;
use mc_module::harness_switch::{
    MOVE_CHECK, MOVE_RUN, SERVICE_ID, SUMMARIZER_READ, SUMMARIZER_UNWATCH, SUMMARIZER_WATCH,
    WRAPUP_START,
};
use mc_module::transport::EstablishedRefusal;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use subc_client_rs::{
    async_trait, BindDecision, CallOptions, ConsumerOptions, HandlerOutcome, ModuleHandler,
    RequestCtx, RouteBindRequest, SubcConsumer, SubscribeOptions,
};
use subc_protocol::manifest::{
    Concurrency, IdentityScope, ManagementOperation, ManagementOperationKind, ModuleManifest,
    ProviderRole,
};
use subc_protocol::scope::{ScopeKind, ScopeRecord, ScopeSelector};
use subc_protocol::{BindIdentity, Principal, RouteTarget, SUBC_MODULE_ID_ENV};

use super::{required_binary, spawn, Process, Root, COUNTER, START_TIMEOUT};
use cortexkit_test_support::ckdev_binary;

#[path = "mc_import_wire.rs"]
mod mc_import_wire;

/// Set in a copy of this binary the daemon launched: it serves as a
/// stand-in module.
const STAND_IN: &str = "MC_WIRE_SWITCH_STAND_IN";
/// The daemon's connection file, for a stand-in to connect with.
const STAND_IN_CONNECTION: &str = "MC_WIRE_SWITCH_STAND_IN_CONNECTION";
/// The full name of [`stand_in_module`], which the daemon runs alone.
const STAND_IN_TEST: &str = "harness_switch_wire::stand_in_module";
/// The stand-in's own management op: send one request to ck-mc's harness
/// switch service as this module, and answer with what came back.
const DRIVE: &str = "wire.harness_switch";

const PROVIDER: &str = "magic-context";
/// The old chat's runner, which serves the list it sealed.
const RUNNER: &str = "thalamus";
const LIST: &str = include_str!("../../testdata/harness-change-move/forward.json");

/// Not a test of its own: the stand-in modules' entry point. The daemon
/// launches this test binary again with this test's name and the
/// environment above. Run any other way, it returns at once.
#[test]
fn stand_in_module() {
    if std::env::var_os(STAND_IN).is_none() {
        return;
    }
    // Before anything could start a process that would inherit the launch
    // nonce's descriptor.
    let _ = subc_client_rs::launch_nonce();
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(serve_stand_in());
}

async fn serve_stand_in() {
    let connection_file = PathBuf::from(std::env::var(STAND_IN_CONNECTION).unwrap());
    let module_id = std::env::var(SUBC_MODULE_ID_ENV).unwrap();
    let operation = ManagementOperation {
        name: DRIVE.into(),
        kind: ManagementOperationKind::Mutate,
        description: None,
    };
    let manifest = ModuleManifest::builder(&module_id, env!("CARGO_PKG_VERSION"))
        .provides(vec![ProviderRole::ManagementSurface {
            operations: vec![operation],
            config_schema: json!({}),
            observability: vec![],
            identity_scope: vec![IdentityScope::Session],
            concurrency: Concurrency::ModuleManaged,
        }])
        .build();
    let handle = Arc::new(tokio::sync::OnceCell::new());
    let handler = StandIn {
        connection_file: connection_file.clone(),
        consumer: tokio::sync::OnceCell::new(),
        module_id,
        handle: handle.clone(),
    };
    let (module, serve) = subc_client_rs::serve_with_handle(&connection_file, manifest, handler)
        .await
        .unwrap();
    assert!(handle.set(module).is_ok());
    // The daemon going away ends the connection, and with it this process.
    let _ = serve.await;
}

struct StandIn {
    connection_file: PathBuf,
    /// The stand-in's own connection, for its calls to ck-mc.
    consumer: tokio::sync::OnceCell<SubcConsumer>,
    module_id: String,
    handle: Arc<tokio::sync::OnceCell<subc_client_rs::ModuleHandle>>,
}

#[async_trait]
impl ModuleHandler for StandIn {
    async fn on_bind(&self, _request: &RouteBindRequest) -> BindDecision {
        BindDecision::accept()
    }

    async fn handle(&self, _ctx: RequestCtx, body: Vec<u8>) -> HandlerOutcome {
        let request: Value = serde_json::from_slice(&body).unwrap_or_default();
        if request["method"] != DRIVE {
            return HandlerOutcome::Error {
                code: "unknown_method".into(),
                message: "this stand-in serves only its own op".into(),
            };
        }
        let consumer = match self
            .consumer
            .get_or_try_init(|| {
                SubcConsumer::connect(&self.connection_file, ConsumerOptions::default())
            })
            .await
        {
            Ok(consumer) => consumer,
            Err(error) => {
                return HandlerOutcome::Error {
                    code: "unavailable".into(),
                    message: format!("{error:?}"),
                }
            }
        };
        let (target, identity) = if let Some(runner) = request["params"]["runner"].as_str() {
            let harness = request["params"]["harness"].as_str().unwrap_or("runner");
            let session = request["params"]["session"].as_str().unwrap_or("");
            (
                RouteTarget::ManagementSurface {
                    module_id: runner.into(),
                },
                BindIdentity::new(harness, session),
            )
        } else {
            let import = request["params"]["method"]
                .as_str()
                .is_some_and(|method| mc_module::import::OPS.contains(&method));
            (
                RouteTarget::InternalService {
                    module_id: PROVIDER.into(),
                    service_id: if import {
                        mc_module::import::SERVICE_ID
                    } else {
                        SERVICE_ID
                    }
                    .into(),
                },
                BindIdentity::new(
                    "prefrontal",
                    if import {
                        "legacy-import"
                    } else {
                        "harness-switch"
                    },
                ),
            )
        };
        let frame = wire::encode(
            request["params"]["method"].as_str().unwrap(),
            &request["params"]["params"],
        );
        let options = || CallOptions {
            timeout: Duration::from_secs(60),
            route_retry_deadline: Duration::from_secs(1),
            role_versions: serde_json::from_value(request["params"]["role_versions"].clone())
                .expect("a wire fixture only sends valid role versions"),
            ..CallOptions::default()
        };
        // A watch streams: open it, end it with `summarizer.unwatch` on the
        // same route, and report the unwatch answer and how the stream ended.
        if request["params"]["method"] == SUMMARIZER_WATCH {
            let opened = consumer
                .subscribe(
                    target.clone(),
                    identity.clone(),
                    serde_json::to_vec(&request["params"]).unwrap(),
                    SubscribeOptions::default(),
                )
                .await;
            let answer = match opened {
                Err(error) => json!({"failed": format!("{error:?}")}),
                Ok(mut subscription) => {
                    // The watch is recorded once ck-mc has handled the
                    // request, which the subscription's opening does not
                    // wait for: ask again (a bounded number of times) while
                    // ck-mc answers that it ended no watch.
                    let unwatch = wire::encode(SUMMARIZER_UNWATCH, &request["params"]["params"]);
                    let mut reply = Err("not sent".to_owned());
                    let mut attempts = 0;
                    while attempts < 100 {
                        attempts += 1;
                        reply = consumer
                            .call(target.clone(), identity.clone(), unwatch.clone(), options())
                            .await
                            .map(|bytes| String::from_utf8(bytes).unwrap())
                            .map_err(|error| format!("{error:?}"));
                        if reply
                            .as_deref()
                            .is_ok_and(|reply| reply.contains("\"unwatched\":true"))
                        {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                    // A bound on a broken stream only; a working one ends at once.
                    let ended =
                        tokio::time::timeout(Duration::from_secs(30), subscription.closed()).await;
                    json!({
                        "unwatch_reply": reply.unwrap_or_else(|error| error),
                        "unwatch_attempts": attempts,
                        "watch_ended_cleanly": matches!(ended, Ok(Ok(()))),
                    })
                }
            };
            return HandlerOutcome::Response(
                serde_json::to_vec(&json!({"result": answer})).unwrap(),
            );
        }
        let reply = if let Some(folder) = request["params"]["scope_folder"].as_str() {
            // Model Runner installs into an authorized head scope. Publish
            // the scope as the supervised Prefrontal module, not as a field
            // in the runner request that any caller could write.
            let scope_ref = "wire-legacy-import";
            let mut record = ScopeRecord::new(scope_ref, 1, ScopeKind::Head)
                .with_workdir(Some(folder.into()))
                .with_project_id(
                    request["params"]["scope_project"]
                        .as_str()
                        .map(str::to_owned),
                );
            record.attributes.agent_id =
                request["params"]["scope_agent"].as_str().map(str::to_owned);
            self.handle
                .get()
                .unwrap()
                .scope_sync(1, vec![record])
                .await
                .unwrap();
            let scope = ScopeSelector::new(
                Principal::Reserved {
                    module_id: self.module_id.clone(),
                },
                scope_ref,
                Some(1),
            );
            match consumer
                .open_route_scoped(target, identity, scope, options())
                .await
            {
                Ok(route) => consumer.request(&route, frame, options()).await,
                Err(error) => Err(error),
            }
        } else {
            consumer.call(target, identity, frame, options()).await
        };
        let answer = match reply {
            Ok(bytes) => json!({"reply": String::from_utf8(bytes).unwrap()}),
            Err(error) => match (error.route_open_refusal(), error.established_refusal()) {
                (Some(body), _) => {
                    json!({"bind_refused": {"code": body.code, "message": body.message}})
                }
                (None, Some(body)) => json!({"refused": {
                    "code": body.code,
                    "message": body.message,
                    "detail": body.detail,
                }}),
                (None, None) => json!({"failed": format!("{error:?}")}),
            },
        };
        HandlerOutcome::Response(serde_json::to_vec(&json!({"result": answer})).unwrap())
    }
}

/// One machine: a daemon with ck-mc, the mock runner and the two stand-ins.
struct Machine {
    connection_file: PathBuf,
    _processes: Vec<Process>,
    _root: Arc<Root>,
}

fn stand_in_entry(connection_file: &Path) -> Value {
    json!({
        "program": std::env::current_exe().unwrap(),
        // The daemon appends its own --subc arguments after the test args.
        "args": [STAND_IN_TEST, "--exact", "--nocapture", "--test-threads", "1", "--"],
        "env": {STAND_IN: "1", STAND_IN_CONNECTION: connection_file},
        "enabled": true, "reserved": true,
    })
}

impl Machine {
    async fn start() -> Self {
        let dir = std::env::temp_dir().join(format!(
            "mc-wire-switch-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        for sub in ["runtime", "config/cortexkit", "data", "lists"] {
            std::fs::create_dir_all(dir.join(sub)).unwrap();
        }
        // The old chat's memory, in the store ck-mc opens at start.
        let context_db = dir.join("data/cortexkit/magic-context/mc.db");
        std::fs::create_dir_all(context_db.parent().unwrap()).unwrap();
        mc_module::context_db::ContextDb::create_for_tests(&context_db).unwrap();
        open_connection(&context_db, Default::default()).unwrap().execute_batch(
            "INSERT INTO compartments(session_id,harness,sequence,start_message,end_message,start_message_id,end_message_id,title,content,created_at)
             VALUES ('oc-synthetic','opencode2',1,1,6,'oc-1','oc-6','Summary','Content',1);",
        ).unwrap();
        // The module's saved state of the old chat, which makes it known.
        mc_module::store::Store::open(&context_db.with_file_name("sessions.db"))
            .unwrap()
            .save(
                &cortexkit_role_compaction::read::SessionRef::new(
                    RUNNER,
                    "opencode2",
                    "oc-synthetic",
                ),
                &mc_module::store::Durable::default(),
            )
            .unwrap();
        // The list the old chat's runner sealed.
        std::fs::write(dir.join("lists/list-forward.json"), LIST).unwrap();

        let daemon = ckdev_binary(required_binary("MC_TEST_CK_SUBC_BIN"));
        let runner = ckdev_binary(required_binary("MC_TEST_MOCK_RUNNER_BIN"));
        let module = ckdev_binary(env!("CARGO_BIN_EXE_ck-mc"));
        let connection_file = dir.join("runtime/subc-connection.json");
        let entry = |program: &Path, args: Value, env: Value| json!({"program": program, "args": args, "env": env, "enabled": true, "reserved": true});
        let subc_args = json!(["--subc", connection_file]);
        std::fs::write(
            dir.join("config/cortexkit/subc.jsonc"),
            json!({
                "version": 1,
                "modules": {
                    PROVIDER: entry(&module, subc_args.clone(), json!({})),
                    RUNNER: entry(&runner, subc_args, json!({
                        "MOCK_RUNNER_PROVIDER": PROVIDER,
                        "MC_MOCK_OBSERVE": "0",
                        mc_mock_runner::subc::MOVE_LISTS_ENV: dir.join("lists"),
                    })),
                    "prefrontal": stand_in_entry(&connection_file),
                    "basal": stand_in_entry(&connection_file),
                },
            })
            .to_string(),
        )
        .unwrap();
        Self::launch(
            Arc::new(Root(dir)),
            connection_file,
            &daemon,
            &[PROVIDER, RUNNER, "prefrontal", "basal"],
        )
        .await
    }

    async fn launch(
        root: Arc<Root>,
        connection_file: PathBuf,
        daemon: &Path,
        ready: &[&str],
    ) -> Self {
        let dir = &root.0;
        let processes = vec![spawn(
            daemon,
            &[],
            dir,
            &dir.join("data"),
            &[
                ("SUBC_PORT", "0"),
                ("SUBC_CGROUP_PLACEMENT", "disabled"),
                (
                    "SUBC_TEST_OPERATOR_APP_HARNESS",
                    super::OPERATOR_APP_HARNESS,
                ),
            ],
            "switch",
        )];
        let deadline = Instant::now() + START_TIMEOUT;
        while !connection_file.exists() {
            assert!(
                Instant::now() < deadline,
                "the daemon wrote no connection file"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let machine = Self {
            connection_file,
            _processes: processes,
            _root: root,
        };
        machine.ready(ready).await;
        machine
    }

    async fn consumer(&self) -> SubcConsumer {
        SubcConsumer::connect(&self.connection_file, ConsumerOptions::default())
            .await
            .unwrap()
    }

    async fn ready(&self, modules: &[&str]) {
        let consumer = self.consumer().await;
        let deadline = Instant::now() + START_TIMEOUT;
        loop {
            let catalog = consumer.catalog_list().await;
            if catalog.as_ref().is_ok_and(|catalog| {
                modules.iter().all(|module| {
                    catalog
                        .modules
                        .iter()
                        .any(|entry| entry.module_id == *module && entry.ready)
                })
            }) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "the modules never all became ready"
            );
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    /// Have the stand-in `module` send one request to ck-mc's service.
    async fn drive(&self, module: &str, method: &str, params: &Value) -> Value {
        self.forward(module, json!({"method": method, "params": params}))
            .await
    }

    async fn forward(&self, module: &str, request: Value) -> Value {
        let reply = self
            .consumer()
            .await
            .call(
                RouteTarget::ManagementSurface {
                    module_id: module.into(),
                },
                BindIdentity::new("wire", "harness-switch-test"),
                wire::encode(DRIVE, &request),
                CallOptions {
                    timeout: Duration::from_secs(120),
                    ..CallOptions::default()
                },
            )
            .await
            .unwrap_or_else(|error| panic!("the stand-in {module} failed: {error:?}"));
        let answer: Value = serde_json::from_slice(&reply).unwrap();
        answer["result"].clone()
    }

    /// As [`Self::drive`], asking again while ck-mc answers `running`, and
    /// the reply's bytes once it answers.
    async fn settle(&self, method: &str, params: &Value) -> String {
        let deadline = Instant::now() + START_TIMEOUT;
        loop {
            let answer = self.drive("prefrontal", method, params).await;
            let reply = answer["reply"]
                .as_str()
                .unwrap_or_else(|| panic!("{method}: {answer}"))
                .to_owned();
            let parsed: Value = serde_json::from_str(&reply).unwrap();
            if parsed["result"]["state"] != "running" {
                return reply;
            }
            assert!(Instant::now() < deadline, "{method} kept running");
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }
}

fn params(switch_id: &str) -> Value {
    json!({
        "switch_id": switch_id,
        "source": {"harness": "opencode2", "session": "oc-synthetic", "runner": RUNNER},
        "destination": {"harness": "claude-code", "session": "cc-synthetic", "runner": "thalamus-harness"},
        "list": {
            "id": "list-forward",
            "bytes": LIST.len(),
            "sha256": format!("{:x}", Sha256::digest(LIST.as_bytes())),
            "messages": 6,
            "served_by": "source",
        },
    })
}

/// A stand-in prefrontal checks and moves a chat whose list the mock runner
/// serves; the identical run answers the same bytes; any other module is
/// refused when it opens the route.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs the daemon and mock runner binaries; run through scripts/wire-gate.sh"]
async fn prefrontal_checks_and_moves_a_chat_over_the_real_wire_and_no_other_module_may() {
    let machine = Machine::start().await;
    let request = params("wire-switch-1");

    let checked = machine.settle(MOVE_CHECK, &request).await;
    let checked: Value = serde_json::from_str(&checked).unwrap();
    assert_eq!(
        checked,
        json!({"result": {"state": "done", "ok": true, "messages": 6, "summaries": 1, "hidden_unsummarized": 0}})
    );

    let moved = machine.settle(MOVE_RUN, &request).await;
    let parsed: Value = serde_json::from_str(&moved).unwrap();
    assert_eq!(parsed["result"]["state"], "done", "{moved}");
    assert_eq!(parsed["result"]["tag_checkpoint"], 42, "{moved}");
    assert_eq!(machine.settle(MOVE_RUN, &request).await, moved);

    // A run under another switch id for the moved chats needs no check of
    // its own: the store holds this move, so it answers the saved reply.
    assert_eq!(
        machine.settle(MOVE_RUN, &params("wire-switch-2")).await,
        moved
    );

    // Any other module is refused when the route is opened.
    let intruder = machine.drive("basal", MOVE_CHECK, &request).await;
    assert_eq!(
        intruder["bind_refused"]["code"], "caller_forbidden",
        "{intruder}"
    );
}

fn chat() -> Value {
    json!({"harness": "opencode2", "session": "oc-synthetic", "runner": RUNNER})
}

/// The step-2 operations over the real wire, on the old chat before it
/// moves: `wrapup.start`, `summarizer.read`, and a `summarizer.watch` that
/// `summarizer.unwatch` on the same route ends. Any other module is refused
/// when it opens the route for them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs the daemon and mock runner binaries; run through scripts/wire-gate.sh"]
async fn prefrontal_calls_each_wrapup_operation_over_the_real_wire_and_no_other_module_may() {
    let machine = Machine::start().await;
    let wrapup = json!({"switch_id": "wire-switch-w", "chat": chat()});
    let started = machine.drive("prefrontal", WRAPUP_START, &wrapup).await;
    println!("wrapup.start: {started}");
    // The mock runner hosts no session of this chat (it serves only the
    // move list), so the bring-up's transcript read is refused
    // `unknown_session`: a failed read, which a repeat may get past.
    assert_eq!(started["refused"]["code"], "not_ready", "{started}");
    assert_eq!(
        started["refused"]["detail"],
        json!({"retry": true}),
        "{started}"
    );

    let read = machine
        .drive("prefrontal", SUMMARIZER_READ, &json!({"chat": chat()}))
        .await;
    println!("summarizer.read: {read}");
    let reply: Value = serde_json::from_str(read["reply"].as_str().unwrap()).unwrap();
    assert!(reply["result"].is_object(), "{read}");

    let watched = machine
        .drive("prefrontal", SUMMARIZER_WATCH, &json!({"chat": chat()}))
        .await;
    println!("summarizer.watch: {watched}");
    assert_eq!(
        watched["unwatch_reply"], r#"{"result":{"unwatched":true}}"#,
        "{watched}"
    );
    assert_eq!(watched["watch_ended_cleanly"], true, "{watched}");

    let intruder = machine.drive("basal", WRAPUP_START, &wrapup).await;
    assert_eq!(
        intruder["bind_refused"]["code"], "caller_forbidden",
        "{intruder}"
    );
}
