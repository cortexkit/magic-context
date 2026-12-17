use std::sync::atomic::{AtomicUsize, Ordering};

use cortexkit_bus_trait::{RegisterEntry, Revision, WatchEvent};
use serde_json::{json, Value};

use super::{decode_list, decode_one, MARKER};
use crate::entorhinal_changes::{self, WatchState};

const SERVED: &str = include_str!("../../../testdata/project-removal-v1/served.json");
const REMOVAL: &str = "e406b4d621bd4ce9b8cb6196ecb90c5d";
const PROJECT: &str = "pj-removal-receipt";

#[test]
fn reads_entorhinal_project_removal_samples() {
    let vectors: Vec<Value> = serde_json::from_str(SERVED).unwrap();
    for (caller, owners) in [("paired-desktop", 3), ("reserved:magic-context", 1)] {
        let reply = |case| {
            let vector = vectors
                .iter()
                .find(|row| row["caller"] == caller && row["case"] == case)
                .unwrap();
            serde_json::to_vec(&vector["reply"]).unwrap()
        };
        let receipt = decode_one(&reply("get-receipt"), REMOVAL).unwrap().unwrap();
        assert_eq!(
            decode_list(&reply("list-receipts"), Some(PROJECT)).unwrap(),
            std::slice::from_ref(&receipt)
        );
        assert_eq!(receipt.removal_id, REMOVAL);
        assert_eq!(receipt.project_id, PROJECT);
        assert_eq!(receipt.removed_at_ms, 700);
        assert_eq!(receipt.owners.len(), owners);
        let shared = &receipt.owners[0];
        assert_eq!(shared.module, "magic-context");
        assert_eq!(shared.computer, "a".repeat(32));
        assert_eq!(shared.review_digest, "a".repeat(64));
        assert_eq!(shared.selected, ["activity"]);
        assert_eq!(
            shared.shared_with.as_deref().unwrap(),
            ["a".repeat(32), "b".repeat(32)]
        );
    }
}

#[test]
fn refuses_receipts_with_a_different_identity_or_invalid_coverage() {
    let vectors: Vec<Value> = serde_json::from_str(SERVED).unwrap();
    let mut reply = vectors
        .iter()
        .find(|row| row["caller"] == "reserved:magic-context" && row["case"] == "get-receipt")
        .unwrap()["reply"]
        .clone();
    let decode = |reply: &Value| decode_one(&serde_json::to_vec(reply).unwrap(), REMOVAL);
    assert!(decode(&reply).is_ok());
    reply["result"]["removal_id"] = json!("0".repeat(32));
    assert!(decode(&reply).is_err());
    reply["result"]["removal_id"] = json!(REMOVAL);
    reply["result"]["owners"][0]["shared_with"] = json!(["b".repeat(32), "a".repeat(32)]);
    assert!(decode(&reply).is_err());
}

#[test]
fn live_project_removal_marker_wakes_the_production_observer() {
    let vectors: Vec<Value> = serde_json::from_str(SERVED).unwrap();
    let row = vectors.iter().find(|row| row["case"] == "marker").unwrap();
    assert_eq!(
        row["topic"],
        format!(
            "{}.{}",
            entorhinal_changes::OWNER,
            entorhinal_changes::BUCKET
        )
    );
    let entry = RegisterEntry {
        key: row["key"].as_str().unwrap().into(),
        value: serde_json::to_vec(&row["value"]).unwrap(),
        revision: Revision(1),
    };
    let calls = AtomicUsize::new(0);
    let changed = || {
        calls.fetch_add(1, Ordering::Relaxed);
    };
    let state = WatchState::default();
    entorhinal_changes::observe(
        &state,
        MARKER,
        WatchEvent::Snapshot {
            entries: vec![entry],
            revision: Revision(1),
        },
        &changed,
    );
    assert_eq!(calls.load(Ordering::Relaxed), 1);
}
