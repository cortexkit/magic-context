//! The catalog consumer route: who may open it, what it serves, and the
//! manifest that declares it.

use super::*;
use crate::memory_profile::consumer::{CAPABILITY, CHECK, OPS, PREFETCH, SERVICE_ID};

const CHANNEL: u16 = 41;

fn handler() -> Handler {
    Handler::new(Module::new(
        SubcRunnerClient::new(
            PathBuf::from("unused-catalog-connection"),
            Arc::new(ChildScopes::new(crate::MODULE_ID)),
        ),
        crate::pass::Settings::default(),
        None,
        None,
    ))
}

fn consumer_route(principal: Option<Principal>) -> RouteBindRequest {
    let mut request = RouteBindRequest::new(
        subc_client_rs::RouteHandle::detached(CHANNEL, 1),
        RouteTarget::InternalService {
            module_id: crate::MODULE_ID.into(),
            service_id: SERVICE_ID.into(),
        },
        BindIdentity::new("catalog", "consumer"),
    );
    request.principal = principal;
    request
}

fn reserved(module_id: &str) -> Principal {
    Principal::Reserved {
        module_id: module_id.into(),
    }
}

/// A recorded request, changed to the compiled software pack and its base,
/// which are answered without a read.
fn compiled_request(file: &str, method: &str) -> Vec<u8> {
    let samples: Vec<Value> = serde_json::from_str(match file {
        "check" => include_str!("../testdata/entorhinal-catalog/catalog-consumer-v1/check.json"),
        _ => include_str!("../testdata/entorhinal-catalog/catalog-consumer-v1/prefetch.json"),
    })
    .unwrap();
    let mut params = samples[0]["requests"][0]["params"].clone();
    let packages: Vec<Value> = crate::memory_profile::bundled_pack_inventory()
        .iter()
        .enumerate()
        .map(|(at, pack)| {
            let mut package = params["packages"][0].clone();
            package["kind"] = json!("memory-profile");
            package["name"] = json!(pack.name);
            package["version"] = json!(pack.version);
            package["manifest_sha256"] = json!(pack.manifest_sha256);
            package["root"] = json!(at == 1);
            package
        })
        .collect();
    params["packages"] = Value::Array(packages);
    serde_json::to_vec(&json!({"method": method, "params": params})).unwrap()
}

#[tokio::test]
async fn only_entorhinal_opens_the_catalog_consumer_route() {
    let handler = handler();
    for principal in [
        None,
        Some(Principal::Direct),
        Some(Principal::Unverified),
        Some(reserved("occipital")),
        Some(reserved("magic-context")),
    ] {
        let decision = handler.on_bind(&consumer_route(principal.clone())).await;
        assert!(
            format!("{decision:?}").contains("Reject"),
            "{principal:?}: {decision:?}"
        );
        assert!(handler.catalog_consumer_bound.lock().unwrap().is_empty());
    }
    let decision = handler
        .on_bind(&consumer_route(Some(reserved("entorhinal"))))
        .await;
    assert!(format!("{decision:?}").contains("Accept"), "{decision:?}");
    assert!(handler
        .catalog_consumer_bound
        .lock()
        .unwrap()
        .contains(&CHANNEL));
    // Bound only to the consumer: no preview, command or session route.
    assert!(handler.pack_preview_bound.lock().unwrap().is_empty());
    assert!(handler.command_bound.lock().unwrap().is_empty());
    assert!(handler.bound.lock().unwrap().is_empty());
}

/// `body` sent on `channel` through the handler's request path (the routes
/// `handle` answers before any session route): the result, or the refusal's
/// code and message.
async fn served(
    handler: &Handler,
    channel: u16,
    body: &[u8],
) -> Option<Result<Value, (String, String)>> {
    Some(
        match handler
            .routed(
                channel,
                body,
                crate::user_commands::delete_approval::Check::NoRoute,
            )
            .await?
        {
            HandlerOutcome::Response(bytes) => {
                let reply: Value = serde_json::from_slice(&bytes).unwrap();
                Ok(reply.get("result").cloned().unwrap_or(reply))
            }
            HandlerOutcome::Error { code, message }
            | HandlerOutcome::ErrorWithDetail { code, message, .. } => Err((code, message)),
            _ => panic!("the consumer route answered with neither a result nor a refusal"),
        },
    )
}

#[tokio::test]
async fn the_route_serves_both_operations_and_nothing_else() {
    let handler = handler();
    handler
        .on_bind(&consumer_route(Some(reserved("entorhinal"))))
        .await;
    let check = served(&handler, CHANNEL, &compiled_request("check", CHECK))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(check["ok"], true, "{check}");
    let prefetch = served(&handler, CHANNEL, &compiled_request("prefetch", PREFETCH))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(prefetch, json!({"ready": true}));
    for method in ["memory.pack_change_preview", "commands.run", "tool.catalog"] {
        let body = serde_json::to_vec(&json!({"method": method, "params": {}})).unwrap();
        let (code, _) = served(&handler, CHANNEL, &body).await.unwrap().unwrap_err();
        assert_eq!(code, "unknown_method", "{method}");
    }
    // A request that repeats a key, at the top or inside, is refused whole.
    let request = String::from_utf8(compiled_request("check", CHECK)).unwrap();
    for repeated in [
        request.replacen('{', r#"{"method":"catalog_consumer.prefetch","#, 1),
        request.replacen(r#""plan_id":"#, r#""plan_id":"x","plan_id":"#, 1),
    ] {
        assert_ne!(repeated, request);
        let (code, _) = served(&handler, CHANNEL, repeated.as_bytes())
            .await
            .unwrap()
            .unwrap_err();
        assert_eq!(code, "invalid_params", "{repeated}");
    }
    // Another channel is not this route's.
    assert!(handler
        .catalog_consumer_dispatch(CHANNEL + 1, &compiled_request("check", CHECK))
        .await
        .is_none());
}

#[tokio::test]
async fn the_capability_is_declared_with_a_service_that_serves_each_operation() {
    for agent_data in [false, true] {
        let manifest = serde_json::to_value(manifest_for(crate::MODULE_ID, agent_data)).unwrap();
        let claims = manifest["capabilities"]["provides"].as_array().unwrap();
        assert!(claims.contains(&json!(CAPABILITY)));
        let service = manifest["provides"]
            .as_array()
            .unwrap()
            .iter()
            .find(|role| role["service_id"] == SERVICE_ID)
            .expect("the catalog consumer service");
        assert_eq!(service["operations"], json!(OPS));
        assert_eq!(service["agent_facing"], false);
    }
    // Every declared operation is answered through the handler's request
    // path, so declaring the capability never sends Entorhinal to an
    // operation this build does not serve.
    let handler = handler();
    handler
        .on_bind(&consumer_route(Some(reserved("entorhinal"))))
        .await;
    for op in OPS {
        let file = if op == CHECK { "check" } else { "prefetch" };
        let answer = served(&handler, CHANNEL, &compiled_request(file, op))
            .await
            .expect("the consumer route answers");
        assert!(answer.is_ok(), "{op}: {answer:?}");
    }
}

/// A consumer request sent through the module's real request handler, as
/// the daemon delivers it, is answered by the consumer: the handler hands
/// every request to the routes it answers first before any session route.
#[tokio::test]
async fn the_handler_answers_a_consumer_request_through_its_request_path() {
    let mut harness = subc_client_rs::test_support::ModuleHarness::start(|_| handler(), []).await;
    let route = harness
        .bind_route(consumer_route(Some(reserved("entorhinal"))))
        .await;
    for (file, op) in [("check", CHECK), ("prefetch", PREFETCH)] {
        let corr = harness
            .send_request(route, compiled_request(file, op))
            .await;
        let reply = harness.read_reply(route, corr).await;
        let body: Value =
            serde_json::from_slice(&reply.body).unwrap_or_else(|_| panic!("{op}: {reply:?}"));
        let result = body.get("result").cloned().unwrap_or(body);
        let expected = if op == CHECK {
            result["ok"] == true && result["card_section"].is_string()
        } else {
            result == json!({"ready": true})
        };
        assert!(expected, "{op}: {result}");
    }
    harness.shutdown().await;
}

/// Entorhinal may add a `connect_ref` member (32 lowercase hex) to every
/// request. The module does not read it: a `check` or `prefetch` carrying
/// it, accepted or refused, is answered exactly as the same request
/// without it.
#[tokio::test]
async fn a_request_carrying_a_connect_ref_is_answered_as_one_without_it() {
    let handler = handler();
    handler
        .on_bind(&consumer_route(Some(reserved("entorhinal"))))
        .await;
    for (file, op) in [("check", CHECK), ("prefetch", PREFETCH)] {
        let accepted: Value = serde_json::from_slice(&compiled_request(file, op)).unwrap();
        // The same request with one package of another kind: refused.
        let mut refused = accepted.clone();
        refused["params"]["packages"][0]["kind"] = json!("agent-skill");
        for request in [accepted, refused] {
            let mut carrying = request.clone();
            carrying["params"]["connect_ref"] = json!("0123456789abcdef0123456789abcdef");
            let without = served(&handler, CHANNEL, &serde_json::to_vec(&request).unwrap())
                .await
                .unwrap();
            let with = served(&handler, CHANNEL, &serde_json::to_vec(&carrying).unwrap())
                .await
                .unwrap();
            assert!(without.is_ok(), "{op}: {without:?}");
            assert_eq!(with, without, "{op}");
        }
    }
}
