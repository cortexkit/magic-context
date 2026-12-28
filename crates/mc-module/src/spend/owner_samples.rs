use super::*;
use crate::child_scopes::{tests::Recorder, ChildUse};
use crate::client::Payer;
use crate::embedding::circuit_tests::Endpoint;
use crate::ports_joined_tests::spend::{configured_settings, received, record};
use crate::search::rerank::{remote_scores, Reranker};
use crate::spend::test_support::{tracker, Answer, ALLOW, EMBED, RERANK};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::Path;
use subc_protocol::scope::{ScopeAttributes, ScopeStamp};

const PROJECT: &str = "pj-examples";
const ALFONSO: &str = "agent_example";

fn stamp(kind: ScopeKind, direct: Option<&str>, behalf: Option<&str>) -> ScopeStamp {
    ScopeStamp::new(
        Principal::Reserved {
            module_id: "coordination".into(),
        },
        "example-scope",
        1,
        kind,
    )
    .with_project_id(Some(PROJECT.into()))
    .with_workdir(Some("/work/examples".into()))
    .with_owner_authorized(true)
    .with_attributes(
        ScopeAttributes::default()
            .with_agent_id(direct.map(str::to_owned))
            .with_on_behalf_of_agent(behalf.map(str::to_owned)),
    )
}

async fn bound_route(handler: &Handler, scope: Option<ScopeStamp>) -> Route {
    let mut bind = RouteBindRequest::new(
        RouteHandle::detached(7, 1),
        RouteTarget::ToolProvider {
            module_id: crate::MODULE_ID.into(),
        },
        BindIdentity::new("broca", "test-chat"),
    );
    bind.principal = Some(Principal::Reserved {
        module_id: "broca".into(),
    });
    bind.role_versions = Some(BTreeMap::from([("tool-provider".into(), "v1".into())]));
    bind.scope = scope;
    handler.on_bind(&bind).await;
    handler.bound.lock().unwrap().get(&7).unwrap().route.clone()
}

async fn spend_samples() -> BTreeMap<&'static str, Value> {
    let endpoint = Endpoint::hanging().await;
    let reporter = crate::spend::Reporter::default();
    let mut verdicts = tracker(&reporter, (0..5).map(|_| Answer::Reply(ALLOW)));
    let mut reports = record(&reporter);
    let settings = configured_settings(&endpoint, &reporter, true).await;
    let dir = tempfile::tempdir().unwrap();
    let db =
        crate::context_db::ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    let handler = Handler::new(crate::module::Module::new(
        SubcRunnerClient::new(
            dir.path().join("connection.json"),
            Arc::new(ChildScopes::new(crate::MODULE_ID)),
        ),
        settings.clone(),
        Some(db),
        None,
    ));
    let fonso = bound_route(&handler, Some(stamp(ScopeKind::Head, Some(ALFONSO), None))).await;
    let worker = bound_route(
        &handler,
        Some(stamp(ScopeKind::Worker, None, Some(ALFONSO))),
    )
    .await;
    assert_eq!(
        worker.agent_id, None,
        "paying attribution is not a memory profile"
    );
    let unnamed = bound_route(&handler, None).await;
    let mut samples = BTreeMap::new();
    for (name, route) in [
        ("fonso-search.json", &fonso),
        ("worker-search.json", &worker),
        ("project-indexing.json", &fonso),
        ("fonso-rerank.json", &fonso),
        ("unnamed-search.json", &unnamed),
    ] {
        let settings = settings.clone().with_spending_owner(route.spend_owner());
        match name {
            "fonso-rerank.json" => {
                endpoint.respond(200, RERANK, false);
                let Reranker::Remote(reranker) = settings.rerank else {
                    panic!("expected a remote reranker")
                };
                assert_eq!(
                    remote_scores(&reranker, "query", &["doc".into()])
                        .await
                        .unwrap(),
                    [0.5]
                );
            }
            "project-indexing.json" => {
                endpoint.respond(200, EMBED, false);
                let mut provider = settings.embedding.unwrap();
                provider.set_spend_project(Some(PROJECT));
                assert!(provider.embed_documents(&["memory".into()]).await.is_some());
            }
            _ => {
                endpoint.respond(200, EMBED, false);
                let call = ToolCallRequest::new(
                    "ctx_search",
                    json!({
                        "query": "find the parser", "sources": ["message", "note"],
                    }),
                );
                let body = serde_json::to_vec(&call).unwrap();
                let answer = handler
                    .session_tool(route, call, &body, Instant::now())
                    .await;
                assert!(answer.is_ok(), "{answer:?}");
            }
        }
        let mut verdict = verdicts
            .try_recv()
            .expect("budget question precedes the provider call");
        let mut report = received(&mut reports).await;
        assert_eq!(
            verdict["params"]["request_id"],
            report["params"]["budget_request_id"]
        );
        assert_eq!(
            report["params"]["producer_ref"],
            verdict["params"]["request_id"]
        );
        for field in ["agent_id", "project_id"] {
            assert_eq!(
                verdict["params"][field], report["params"]["owner"][field],
                "{name}: {field}"
            );
        }
        verdict["params"]["request_id"] = json!("example-request");
        report["params"]["budget_request_id"] = json!("example-request");
        report["params"]["producer_ref"] = json!("example-request");
        report["params"]["occurred_at_ms"] = json!(1_800_000_000_000u64);
        samples.insert(name, json!({"verdict": verdict, "ingest": report}));
    }
    samples
}

async fn scope_samples() -> BTreeMap<&'static str, Value> {
    let scopes = ChildScopes::new(crate::MODULE_ID);
    let published = Arc::new(Recorder::default());
    scopes.set_publisher(published.clone());
    let quick = ChatScope::from_stamp(&stamp(ScopeKind::Ephemeral, None, None));
    let mut samples = BTreeMap::new();
    let dir = tempfile::tempdir().unwrap();
    for (name, payer) in [
        ("project-nightly.json", Payer::Project("pj-nightly".into())),
        ("quick-summary.json", Payer::summary(Some(&quick))),
    ] {
        let child = Child {
            session: SessionRef::new("broca", "broca", name),
            project_root: Some(dir.path().to_str().unwrap().into()),
            payer,
        };
        let selector = scopes
            .for_session(&child, ChildUse::FirstSend)
            .await
            .unwrap();
        let syncs = published.syncs.lock().unwrap();
        let wire = syncs
            .last()
            .unwrap()
            .1
            .iter()
            .find(|r| r.scope_ref == selector.scope_ref)
            .unwrap();
        assert_eq!(selector.scope_epoch, Some(wire.scope_epoch));
        let mut value = serde_json::to_value(wire).unwrap();
        assert_eq!(value["ref"], wire.scope_ref);
        value["ref"] = json!(format!(
            "mc-child-project-id-{}",
            name.trim_end_matches(".json")
        ));
        value["workdir"] = json!("/work/examples");
        samples.insert(name, value);
    }
    samples
}

fn compare(dir: &str, samples: BTreeMap<&str, Value>) {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("testdata")
        .join(dir);
    let update = std::env::var_os("MC_UPDATE_PAYER_SAMPLES").is_some();
    let mut sums = String::new();
    for (name, value) in &samples {
        let bytes = format!("{}\n", serde_json::to_string_pretty(value).unwrap());
        sums.push_str(&format!("{:x}  {name}\n", Sha256::digest(bytes.as_bytes())));
        let path = dir.join(name);
        if update {
            std::fs::write(&path, &bytes).unwrap();
        }
        assert_eq!(std::fs::read(path).unwrap(), bytes.as_bytes(), "{name}");
    }
    let path = dir.join("SHA256SUMS");
    if update {
        std::fs::write(&path, &sums).unwrap();
    }
    assert_eq!(std::fs::read(path).unwrap(), sums.as_bytes());
    let files = std::fs::read_dir(dir)
        .unwrap()
        .map(|file| file.unwrap().file_name().into_string().unwrap())
        .filter(|name| name.ends_with(".json"))
        .collect::<std::collections::BTreeSet<_>>();
    assert_eq!(
        files,
        samples.keys().map(|name| (*name).to_owned()).collect()
    );
}

#[tokio::test]
async fn payer_wire_samples_match_the_recorded_bytes() {
    compare("mc-spend-owner-v1", spend_samples().await);
    compare("mc-child-scopes-v1", scope_samples().await);
}
