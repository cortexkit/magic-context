use super::*;
use sha2::{Digest, Sha256};
use subc_protocol::{peer::RouteBindPeer, session::ModuleControlRequest};

const UNSTAMPED: &str =
    include_str!("../testdata/operator-app-v1/module_control_request_route_bind.json");
const STAMPED: &str = include_str!(
    "../testdata/operator-app-v1/module_control_request_route_bind_with_operator_app.json"
);

fn sampled_bind(sample: &str) -> RouteBindRequest {
    let ModuleControlRequest::RouteBind {
        route_channel,
        epoch,
        identity,
        principal,
        consumer_capabilities,
        admission_facts,
        ..
    } = serde_json::from_str(sample).unwrap()
    else {
        panic!("expected a recorded route.bind");
    };
    // The SDK decodes the peer keys from the same bind body, separately
    // from the control request. Retarget only the provider in the recording.
    let mut request = RouteBindRequest::new(
        subc_client_rs::RouteHandle::detached(route_channel, epoch),
        RouteTarget::InternalService {
            module_id: crate::MODULE_ID.into(),
            service_id: crate::app_read::ROLE.0.into(),
        },
        identity,
    )
    .with_peer(serde_json::from_str::<RouteBindPeer>(sample).unwrap());
    request.principal = principal;
    request.consumer_capabilities = consumer_capabilities;
    request.admission_facts = admission_facts;
    request
}

#[test]
fn operator_app_samples_match_published_hashes() {
    let sums = format!(
        "{:x}  module_control_request_route_bind.json\n{:x}  module_control_request_route_bind_with_operator_app.json\n",
        Sha256::digest(UNSTAMPED),
        Sha256::digest(STAMPED),
    );
    assert_eq!(sums, include_str!("../testdata/operator-app-v1/SHA256SUMS"));
}

#[test]
fn manifest_requests_operator_app_stamp_in_both_modes() {
    for agent_data in [false, true] {
        let manifest = serde_json::to_value(manifest_for(crate::MODULE_ID, agent_data)).unwrap();
        let claims = manifest["capabilities"]["provides"].as_array().unwrap();
        assert_eq!(
            claims
                .iter()
                .filter(|claim| **claim == "operator-app/v1")
                .count(),
            1,
            "agent_data={agent_data}"
        );
    }
}

#[test]
fn direct_app_read_still_admits_an_unstamped_bind() {
    let request = sampled_bind(UNSTAMPED);
    assert!(request.peer.operator_app.is_none());
    assert!(app_admission(&request).is_ok());
}

#[test]
fn app_caller_records_the_app_from_the_bind_peer() {
    let request = sampled_bind(STAMPED);
    let caller = app_admission(&request).unwrap();
    assert_eq!(caller.operator_app.as_deref(), Some("alfonso-desktop"));
}
