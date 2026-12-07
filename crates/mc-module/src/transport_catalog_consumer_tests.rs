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

#[tokio::test]
async fn the_route_serves_both_operations_and_nothing_else() {
    let handler = handler();
    handler
        .on_bind(&consumer_route(Some(reserved("entorhinal"))))
        .await;
    let check = handler
        .catalog_consumer_dispatch(CHANNEL, &compiled_request("check", CHECK))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(check["ok"], true, "{check}");
    let prefetch = handler
        .catalog_consumer_dispatch(CHANNEL, &compiled_request("prefetch", PREFETCH))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(prefetch, json!({"ready": true}));
    for method in ["memory.pack_change_preview", "commands.run", "tool.catalog"] {
        let body = serde_json::to_vec(&json!({"method": method, "params": {}})).unwrap();
        let refusal = handler
            .catalog_consumer_dispatch(CHANNEL, &body)
            .await
            .unwrap()
            .unwrap_err();
        assert_eq!(refusal.code, "unknown_method", "{method}");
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
    // Every declared operation is answered on the route, so declaring the
    // capability never sends Entorhinal to an operation this build lacks.
    let handler = handler();
    handler
        .on_bind(&consumer_route(Some(reserved("entorhinal"))))
        .await;
    for op in OPS {
        let file = if op == CHECK { "check" } else { "prefetch" };
        let answer = handler
            .catalog_consumer_dispatch(CHANNEL, &compiled_request(file, op))
            .await
            .unwrap();
        assert!(answer.is_ok(), "{op}: {answer:?}");
    }
}
