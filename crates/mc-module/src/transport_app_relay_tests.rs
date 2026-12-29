use super::*;
use crate::app_read::fixture_tests::{head, Fixture, EMPTY, PROJECT};
use crate::context_db::ContextDb;
use crate::session::Session;
use crate::store::Store;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use subc_client_rs::RouteHandle;

#[path = "transport_project_removal_tests.rs"]
mod project_removal_tests;

const DESKTOP: &str = "fed-app:sample-device";
const PHONE: &str = "fed-phone:sample-device";

#[test]
fn manifest_declares_only_context_watch_as_watch_delivery() {
    for agent_data in [false, true] {
        let manifest = serde_json::to_value(manifest_for(crate::MODULE_ID, agent_data)).unwrap();
        assert_eq!(
            manifest["operation_delivery"],
            json!({"context.watch": "watch"})
        );
        assert!(manifest["operation_payload"].get("context.watch").is_none());
    }
}

fn management() -> RouteTarget {
    RouteTarget::ManagementSurface {
        module_id: crate::MODULE_ID.into(),
    }
}

fn internal() -> RouteTarget {
    RouteTarget::InternalService {
        module_id: crate::MODULE_ID.into(),
        service_id: crate::app_read::ROLE.0.into(),
    }
}

fn bind(target: RouteTarget, principal: Principal, harness: &str) -> RouteBindRequest {
    let mut request = RouteBindRequest::new(
        RouteHandle::detached(10, 1),
        target,
        BindIdentity::new(harness, "app"),
    );
    request.principal = Some(principal);
    request
}

fn callosum() -> Principal {
    Principal::Reserved {
        module_id: "callosum".into(),
    }
}

async fn bound_caller(handler: &Handler, request: RouteBindRequest) -> AppCaller {
    let decision = handler.on_bind(&request).await;
    handler
        .app_bound
        .lock()
        .unwrap()
        .get(&request.handle.channel)
        .unwrap_or_else(|| panic!("no app route for {request:?}: {decision:?}"))
        .clone()
}

fn handler(fixture: &Fixture) -> Handler {
    fixture.add_summary();
    let db = ContextDb::open(&fixture.dir.path().join("context.db")).unwrap();
    let store = Store::open(&fixture.dir.path().join("sessions.db")).unwrap();
    let handler = Handler::new(Module::new(
        SubcRunnerClient::new(
            fixture.dir.path().join("unused-relay-socket"),
            Arc::new(ChildScopes::new(crate::MODULE_ID)),
        ),
        crate::pass::Settings::default(),
        Some(db),
        Some(store),
    ));
    let app = handler.module.app_read();
    app.publish(Session::app_sample_snapshot());
    Session::app_sample_session().publish_app(app, false);
    handler
}

fn shared_reads() -> [(&'static str, Value); 5] {
    let session = head();
    [
        (
            "session_data.read",
            json!({"session": session, "section": "meta"}),
        ),
        (
            "context.states",
            json!({"session": session, "message_ids": ["m1", "m2", "m3", "absent"]}),
        ),
        (
            "context.cache_why",
            json!({"session": session, "producers": [{"producer_ref": "runner-step"}]}),
        ),
        (
            "context.search",
            json!({"query": "needle", "scope": {"session": session}, "sources": ["message"]}),
        ),
        ("context.watch", json!({"sessions": [session]})),
    ]
}

fn desktop_reads() -> [(&'static str, Value); 15] {
    let session = head();
    [
        ("context.head", json!({"session": session})),
        (
            "context.head_section",
            json!({"session": session, "view": 2, "slot": "baseline", "section": 0}),
        ),
        (
            "context.compartment",
            json!({"session": session, "compartment_id": "1"}),
        ),
        (
            "memories.stats",
            json!({"level": "project", "owner": PROJECT}),
        ),
        (
            "memories.page",
            json!({"level": "project", "owner": PROJECT, "limit": 1}),
        ),
        ("memories.fit", json!({"project": PROJECT, "limit": 1})),
        ("memories.get", json!({"id": 1})),
        ("observations.page", json!({"limit": 1})),
        ("facts.page", json!({"project": PROJECT, "limit": 1})),
        ("dreamer.status", json!({"project": EMPTY})),
        ("dreamer.runs", json!({"project": PROJECT, "limit": 1})),
        ("dreamer.run", json!({"id": 2})),
        ("sessions.page", json!({"project": PROJECT, "limit": 1})),
        ("notes.page", json!({"project": PROJECT, "limit": 1})),
        ("projects.list", json!({})),
    ]
}

async fn reply(handler: &Handler, caller: &AppCaller, request: &Value) -> Value {
    match handler
        .app_dispatch(&serde_json::to_vec(request).unwrap(), caller)
        .await
        .unwrap_or_else(|error| panic!("{request}: {error:?}"))
    {
        AppAnswer::Read(bytes) => serde_json::from_slice(&bytes).unwrap(),
        AppAnswer::Watch(mut subscription) => {
            let first = subscription.recv().await.unwrap().unwrap();
            assert_eq!(first["kind"], "resync");
            json!({"result": first})
        }
    }
}

async fn assert_unknown_method(handler: &Handler, caller: &AppCaller, method: &str) {
    let body = serde_json::to_vec(&json!({"method": method, "params": null})).unwrap();
    let Err(error) = handler.app_dispatch(&body, caller).await else {
        panic!("{method} was admitted for {caller:?}");
    };
    assert_eq!(error.code, "unknown_method", "{method}: {error:?}");
    if method == "unlisted.read" {
        let detail = error.detail.as_ref().unwrap();
        assert_eq!(
            detail,
            &json!({"causes":[{"code":"function_unknown", "group":"update"}]})
        );
        let parsed = cortexkit_causes::Causes::from_detail(detail).unwrap();
        crate::causes::published_list()
            .allows(parsed.first())
            .unwrap();
    } else {
        assert!(error.detail.is_none(), "{method}: {error:?}");
    }
    if caller.management {
        assert_eq!(
            error.message,
            format!("{method} isn't served on ck-mc's management surface.")
        );
    }
}

#[tokio::test(start_paused = true)]
async fn app_read_refusal_logs_only_its_shape_and_rate_limits_repeats() {
    use crate::test_log::logged_async;
    const LINE: &str = "ck-mc: app read refused";

    let fixture = Fixture::new();
    let handler = handler(&fixture);
    let caller = bound_caller(
        &handler,
        operator_app_tests::with_desktop_stamp(bind(internal(), Principal::Direct, DESKTOP)),
    )
    .await;
    let bad = serde_json::to_vec(&json!({"method":"notes.page","params":{
        "project":PROJECT,"session":{"harness":"private-harness","session":"private-session"},
        "type":"session","status":"active"
    }}))
    .unwrap();

    let (answer, first) = logged_async(handler.app_dispatch(&bad, &caller)).await;
    let Err(refusal) = answer else {
        panic!("a session without a runner was accepted");
    };
    assert_eq!(refusal.code, "invalid_params");
    assert_eq!(refusal.detail, Some(json!({"field":"runner"})));
    assert_eq!(first.lines().count(), 1, "{first}");
    assert!(
        first.starts_with(" INFO ") || first.starts_with("INFO "),
        "{first}"
    );
    assert_eq!(
        first.split_once(LINE).unwrap().1.trim(),
        r#"op="notes.page" code="invalid_params" field="runner" caller_kind="direct" app="alfonso-desktop" suppressed=0"#
    );

    let (answer, repeated) = logged_async(handler.app_dispatch(&bad, &caller)).await;
    assert!(answer.is_err());
    assert!(repeated.is_empty(), "{repeated}");

    let good = json!({"method":"notes.page","params":{"project":PROJECT,"session":head()}});
    let (answer, success) = logged_async(reply(&handler, &caller, &good)).await;
    assert!(answer["result"].is_object());
    assert!(success.is_empty(), "{success}");

    tokio::time::advance(Duration::from_secs(60)).await;
    let (answer, resumed) = logged_async(handler.app_dispatch(&bad, &caller)).await;
    assert!(answer.is_err());
    assert_eq!(resumed.lines().count(), 1, "{resumed}");
    assert!(
        resumed.contains(LINE) && resumed.trim_end().ends_with(" suppressed=1"),
        "{resumed}"
    );
}

#[tokio::test(start_paused = true)]
async fn app_read_refusal_keys_use_only_known_operations_and_do_not_mix_fields() {
    use crate::test_log::logged_async;
    const LINE: &str = "ck-mc: app read refused";

    let fixture = Fixture::new();
    let handler = handler(&fixture);
    let caller = bound_caller(&handler, bind(management(), callosum(), PHONE)).await;
    for (body, fields) in [
        (
            br#"{"method":"context.states","params":{"session":{"harness":"h","session":"s"}}}"#
                .as_slice(),
            r#"op="context.states" code="invalid_params" field="runner" caller_kind="phone" suppressed=0"#,
        ),
        (
            br#"{"method":"context.states","params":{"session":{"runner":"r","session":"s"}}}"#
                .as_slice(),
            r#"op="context.states" code="invalid_params" field="harness" caller_kind="phone" suppressed=0"#,
        ),
        (
            br#"{"method":"context.search","params":[]}"#.as_slice(),
            r#"op="context.search" code="invalid_params" field="params" caller_kind="phone" suppressed=0"#,
        ),
        (
            br#"{"method":"notes.page","params":{}}"#.as_slice(),
            r#"op="notes.page" code="unknown_method" caller_kind="phone" suppressed=0"#,
        ),
        (
            br#"{"method":"private-method","params":{}}"#.as_slice(),
            r#"op="unknown" code="unknown_method" caller_kind="phone" suppressed=0"#,
        ),
    ] {
        let (answer, log) = logged_async(handler.app_dispatch(body, &caller)).await;
        assert!(answer.is_err());
        assert_eq!(log.lines().count(), 1, "{log}");
        assert_eq!(log.split_once(LINE).unwrap().1.trim(), fields);
    }
    let other = br#"{"method":"different-private-method","params":{}}"#;
    let (answer, log) = logged_async(handler.app_dispatch(other, &caller)).await;
    assert!(answer.is_err());
    assert!(log.is_empty(), "{log}");
}

#[tokio::test]
async fn app_read_store_unavailable_does_not_log_a_second_time() {
    let fixture = Fixture::new();
    fixture.context().execute_batch("DROP TABLE notes").unwrap();
    let handler = handler(&fixture);
    let caller = bound_caller(&handler, bind(internal(), callosum(), DESKTOP)).await;
    let body =
        serde_json::to_vec(&json!({"method":"notes.page","params":{"project":PROJECT}})).unwrap();
    let (answer, log) = crate::test_log::logged_async(handler.app_dispatch(&body, &caller)).await;
    let Err(refusal) = answer else {
        panic!("notes.page succeeded with no notes table");
    };
    assert_eq!(refusal.code, "store_unavailable");
    assert!(!log.contains("ck-mc: app read refused"), "{log}");
}

#[tokio::test]
async fn relayed_app_reads_follow_the_caller_on_both_surfaces() {
    let fixture = Fixture::new();
    let handler = handler(&fixture);
    for target in [management(), internal()] {
        let desktop = bound_caller(&handler, bind(target.clone(), callosum(), DESKTOP)).await;
        let phone = bound_caller(&handler, bind(target, callosum(), PHONE)).await;
        for (method, params) in shared_reads() {
            let request = json!({"method": method, "params": params});
            for caller in [&desktop, &phone] {
                assert!(reply(&handler, caller, &request).await["result"].is_object());
            }
        }
        for (method, params) in desktop_reads() {
            let request = json!({"method": method, "params": params});
            assert!(reply(&handler, &desktop, &request).await["result"].is_object());
            assert_unknown_method(&handler, &phone, method).await;
        }
        for caller in [&desktop, &phone] {
            assert_unknown_method(&handler, caller, "dreamer.docs_proposal").await;
            assert_unknown_method(&handler, caller, "unlisted.read").await;
        }
    }

    // Spelling a remote harness does not change a Direct route's privileges.
    let direct = bound_caller(
        &handler,
        operator_app_tests::with_desktop_stamp(bind(internal(), Principal::Direct, DESKTOP)),
    )
    .await;
    let request = json!({"method": "dreamer.docs_proposal", "params": {"project": PROJECT}});
    assert!(reply(&handler, &direct, &request).await["result"]["proposal"].is_null());
    let direct = app_admission(&operator_app_tests::with_desktop_stamp(bind(
        management(),
        Principal::Direct,
        DESKTOP,
    )))
    .unwrap();
    assert_unknown_method(&handler, &direct, "context.head").await;
}

#[test]
fn internal_service_declares_the_relayed_reads_and_the_local_docs_read() {
    let service = manifest(crate::MODULE_ID)
        .provides
        .into_iter()
        .find_map(|role| match role {
            subc_protocol::manifest::ProviderRole::InternalService {
                service_id,
                operations,
                ..
            } if service_id == crate::app_read::ROLE.0 => Some(operations),
            _ => None,
        })
        .unwrap();
    let mut expected: Vec<_> = shared_reads()
        .into_iter()
        .chain(desktop_reads())
        .map(|(method, _)| method.to_owned())
        .collect();
    expected.push("dreamer.docs_proposal".into());
    expected.push(crate::app_read::project_removal::REVIEW.into());
    expected.push(crate::app_read::project_removal::STATUS.into());
    let mut service = service;
    service.sort();
    expected.sort();
    assert_eq!(service, expected);
}

fn testdata() -> PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata")
}

/// Every sample the tagged set `dir` lists in its `SHA256SUMS`, by name.
fn tagged_samples(dir: &str) -> BTreeMap<String, Vec<u8>> {
    let root = testdata().join(dir);
    let mut samples = BTreeMap::new();
    for line in fs::read_to_string(root.join("SHA256SUMS")).unwrap().lines() {
        let (_, name) = line.split_once("  ").unwrap();
        samples.insert(name.to_owned(), fs::read(root.join(name)).unwrap());
    }
    samples
}

/// Pins the reply's `as_of_ms`, where it has one, to the time every
/// sample's envelope names. No other field is added or changed.
fn pin_as_of(response: &mut Value) {
    if let Some(as_of) = response["result"].get_mut("as_of_ms") {
        *as_of = json!(1_700_000_000_000_u64);
    }
}

/// One relayed exchange as a sample file: the route the caller bound on
/// the management surface, then the wire request and response.
fn sample(name: &str, caller: &AppCaller, request: &Value, response: &Value) -> Vec<u8> {
    let sample = json!({
        "name": name,
        "route": {"target": management(), "principal": "reserved:callosum", "harness": caller.harness},
        "request": request,
        "response": response,
    });
    format!("{}\n", serde_json::to_string_pretty(&sample).unwrap()).into_bytes()
}

/// Checks every sample and the sorted, JSON-only `SHA256SUMS` against the
/// tagged set `dir`. With `MC_REGENERATE_APP_READ_SAMPLES` set, it first
/// writes the files whose bytes differ and the sums: into the tagged set
/// when the variable is `1`, or into the directory it names otherwise.
fn check_samples(dir: &str, samples: BTreeMap<String, Vec<u8>>) {
    let output = std::env::var_os("MC_REGENERATE_APP_READ_SAMPLES");
    let regenerate = output.is_some();
    let root = output
        .filter(|path| path != "1")
        .map_or_else(|| testdata().join(dir), PathBuf::from);
    if regenerate {
        fs::create_dir_all(&root).unwrap();
    }
    let mut sums = String::new();
    for (name, bytes) in samples {
        let path = root.join(&name);
        let current = fs::read(&path);
        if regenerate && current.as_ref().ok() != Some(&bytes) {
            fs::write(path, &bytes).unwrap();
        } else {
            assert_eq!(
                current.unwrap_or_else(|_| panic!("missing {name}")),
                bytes,
                "stale {name}"
            );
        }
        sums.push_str(&format!("{:x}  {name}\n", Sha256::digest(&bytes)));
    }
    if regenerate {
        fs::write(root.join("SHA256SUMS"), &sums).unwrap();
    }
    assert_eq!(fs::read_to_string(root.join("SHA256SUMS")).unwrap(), sums);
}

#[tokio::test]
async fn samples_v19() {
    let mut samples = tagged_samples("mc-app-read-samples-v18");
    let fixture = Fixture::new();
    let handler = handler(&fixture);
    let caller = bound_caller(&handler, bind(management(), callosum(), DESKTOP)).await;
    // v19 shows one desktop exchange for each read only the desktop had
    // then, and `context.states` was one of them; v20 admits the phone to it.
    let states = shared_reads()
        .into_iter()
        .filter(|(method, _)| *method == "context.states");
    let historical = desktop_reads()
        .into_iter()
        .filter(|(method, _)| !["memories.fit", "projects.list"].contains(method));
    for (method, params) in states.chain(historical) {
        let request = json!({"method": method, "params": params});
        let mut response = reply(&handler, &caller, &request).await;
        pin_as_of(&mut response);
        // Keep the historical fields when checking the live desktop replies.
        crate::app_read::without_v27_members(method, &mut response["result"]);
        crate::app_read::without_dreamer_included(method, &mut response["result"]);
        crate::app_read::without_fact_sessions_and_run_actions(method, &mut response["result"]);
        crate::app_read::without_text_changed_at(method, &mut response["result"]);
        let name = format!("fed-app-{}", method.replace(['.', '_'], "-"));
        if method == "context.states" {
            crate::app_read::without_call_tokens(&mut response["result"]);
            crate::app_read::pin_retired_session_kind(
                &mut response["result"],
                &testdata()
                    .join("mc-app-read-samples-v19")
                    .join(format!("{name}.json")),
            );
        } else if method == "memories.stats" {
            // v19 predates the two additive memory status members.
            let fields = response["result"].as_object_mut().unwrap();
            assert!(fields.remove("memory_sharing").is_some());
            assert!(fields.remove("memory_packs").is_some());
        }
        let bytes = sample(&name, &caller, &request, &response);
        assert!(samples.insert(format!("{name}.json"), bytes).is_none());
    }
    check_samples("mc-app-read-samples-v19", samples);
}

/// The tagged set `mc-app-read-samples-v20`: every v19 sample, copied byte
/// for byte, and two exchanges by the phone, which now reads
/// `context.states`. The phone asks for a message whose tool calls are one
/// stamped and one not, then sends the reply's `version` back as
/// `if_version` and is told the rows are unchanged. The message comes from a
/// session of its own, so no v19 sample changes.
///
/// Regenerate deliberately from the workspace root:
/// `MC_REGENERATE_APP_READ_SAMPLES=1 cargo test --locked -p mc-module --lib
/// transport::app_relay_tests::samples_v20 -- --exact`.
#[tokio::test]
async fn samples_v20() {
    let mut samples = tagged_samples("mc-app-read-samples-v19");
    let copied = samples.len();
    let fixture = Fixture::new();
    let handler = handler(&fixture);
    let snapshot = Session::app_sample_tool_calls_snapshot();
    let session = snapshot.key.clone();
    handler.module.app_read().publish(snapshot);
    let phone = bound_caller(&handler, bind(management(), callosum(), PHONE)).await;
    let desktop = bound_caller(&handler, bind(management(), callosum(), DESKTOP)).await;

    let mut params = json!({"session": session, "message_ids": ["m1"]});
    let first = json!({"method": "context.states", "params": params.clone()});
    let mut rows = reply(&handler, &phone, &first).await;
    pin_as_of(&mut rows);
    // The phone reads exactly what the desktop reads.
    let mut on_desktop = reply(&handler, &desktop, &first).await;
    pin_as_of(&mut on_desktop);
    assert_eq!(on_desktop, rows);
    // The phone matches each tool row on its part key, and needs a stamped
    // and an unstamped call, each with its token count.
    let tools: Vec<_> = rows["result"]["messages"][0]["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| item["kind"] == "tool")
        .map(|item| {
            (
                item["part_ref"]["part_key"].as_str().unwrap(),
                item["state"].as_str().unwrap(),
                item["tokens"].as_u64().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        tools,
        [("call-read", "stamped", 1500), ("call-grep", "live", 200)]
    );

    params["if_version"] = rows["result"]["version"].clone();
    let again = json!({"method": "context.states", "params": params});
    let mut unchanged = reply(&handler, &phone, &again).await;
    pin_as_of(&mut unchanged);
    assert_eq!(unchanged["result"]["state"], "unchanged");
    assert_eq!(unchanged["result"]["version"], rows["result"]["version"]);
    assert!(unchanged["result"].get("messages").is_none());

    // v20 predates the calls' own sizes, and the version covers the rows.
    crate::app_read::without_call_tokens(&mut rows["result"]);
    let mut again = again;
    again["params"]["if_version"] = rows["result"]["version"].clone();
    unchanged["result"]["version"] = rows["result"]["version"].clone();

    for (name, request, response) in [
        ("fed-phone-context-states", &first, &rows),
        ("fed-phone-context-states-unchanged", &again, &unchanged),
    ] {
        let mut response = response.clone();
        crate::app_read::pin_retired_session_kind(
            &mut response["result"],
            &testdata()
                .join("mc-app-read-samples-v20")
                .join(format!("{name}.json")),
        );
        let bytes = sample(name, &phone, request, &response);
        assert!(samples.insert(format!("{name}.json"), bytes).is_none());
    }
    assert_eq!(samples.len(), copied + 2);
    check_samples("mc-app-read-samples-v20", samples);
}

/// Regenerate the v36 memory replies through the direct and federated reads.
#[tokio::test]
async fn samples_v36() {
    let mut samples = tagged_samples("mc-app-read-samples-v35");
    crate::app_read::update_v36_memory_samples(&mut samples);

    let fixture = Fixture::new();
    let handler = handler(&fixture);
    let caller = bound_caller(&handler, bind(management(), callosum(), DESKTOP)).await;
    for (name, method) in [
        ("fed-app-memories-page", "memories.page"),
        ("fed-app-memories-get", "memories.get"),
    ] {
        let bytes = samples.get_mut(&format!("{name}.json")).unwrap();
        let prior: Value = serde_json::from_slice(bytes).unwrap();
        let request = &prior["request"];
        assert_eq!(request["method"], method);
        let mut response = reply(&handler, &caller, request).await;
        pin_as_of(&mut response);
        let mut old_shape = response.clone();
        crate::app_read::without_text_changed_at(method, &mut old_shape["result"]);
        assert_eq!(sample(name, &caller, request, &old_shape), *bytes, "{name}");
        *bytes = sample(name, &caller, request, &response);
    }
    check_samples("mc-app-read-samples-v36", samples);
}
