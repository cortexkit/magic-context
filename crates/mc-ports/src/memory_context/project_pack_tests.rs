use std::path::Path;

#[cfg(test)]
use cortexkit_agent_identity::ProjectPack;
#[cfg(test)]
use serde_json::json;
#[cfg(test)]
use sha2::{Digest, Sha256};

use super::*;
#[cfg(test)]
use crate::memory_profile::snapshot_digest;

#[cfg(test)]
fn exchanges(file: &str) -> Vec<Value> {
    read_exchanges("entorhinal-memory-context-v1.1/recordings", file)
}

fn read_exchanges(set: &str, file: &str) -> Vec<Value> {
    let path = Path::new(env!("MC_MODULE_MANIFEST_DIR"))
        .join("testdata")
        .join(set)
        .join(file);
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

pub fn project_pack_reply(case: &str) -> Value {
    project_pack_reply_from("entorhinal-memory-context-v1.1/recordings", case)
}

fn project_pack_reply_from(set: &str, case: &str) -> Value {
    let rows = read_exchanges(set, &format!("context-project-pack-{case}.json"));
    let [exchange] = rows.as_slice() else {
        panic!("expected one recorded {case} exchange");
    };
    assert_eq!(exchange["op"], "context.project");
    exchange["reply"].clone()
}

#[cfg(test)]
fn decode(reply: &Value) -> ContextAnswer<ProjectContext> {
    decode_reply(&serde_json::to_vec(reply).unwrap())
}

#[cfg(test)]
fn accepted(reply: &Value) -> ProjectContext {
    let ContextAnswer::Answer(project) = decode(reply) else {
        panic!("context.project did not answer: {reply}");
    };
    assert_eq!(serde_json::to_value(&project).unwrap(), reply["result"]);
    project
}

#[test]
fn round2_sample_unset() {
    let reply = project_pack_reply("unset");
    assert!(matches!(
        accepted(&reply).project_pack,
        Presence::Present(ProjectPack::Unset { .. })
    ));
}

#[test]
fn round2_sample_certified() {
    let reply = project_pack_reply("set-certified");
    let Presence::Present(ProjectPack::Set { pack, .. }) = accepted(&reply).project_pack else {
        panic!("expected the certified pack record");
    };
    assert_eq!(pack.name, "@cortexkit/memory-swe");
}

#[test]
fn round2_sample_third_party() {
    let reply = project_pack_reply("set-third-party");
    let Presence::Present(ProjectPack::Set { pack, .. }) = accepted(&reply).project_pack else {
        panic!("expected the third-party pack record");
    };
    assert_eq!(pack.name, "@example/project-memory");
}

#[test]
fn project_pack_samples_without_document_keep_their_pack_records() {
    for (case, expected_pack) in [
        ("unset", None),
        ("set-certified", Some("@cortexkit/memory-swe")),
        ("set-third-party", Some("@example/project-memory")),
    ] {
        let reply = project_pack_reply_from("entorhinal-memory-context-v1.4", case);
        let project = accepted(&reply);
        assert!(reply["result"].get("document").is_none(), "{case}");
        match project.project_pack {
            Presence::Present(ProjectPack::Unset { .. }) => assert_eq!(expected_pack, None),
            Presence::Present(ProjectPack::Set { pack, .. }) => {
                assert_eq!(Some(pack.name.as_str()), expected_pack);
            }
            other => panic!("expected a project pack record for {case}: {other:?}"),
        }
    }
}

#[test]
fn round2_unknown_member_alongside_project_pack_still_does_not_answer() {
    let mut reply = project_pack_reply("set-certified");
    accepted(&reply);
    reply["result"]["not_a_project_member"] = json!(true);
    assert_eq!(decode(&reply), ContextAnswer::NotAnswering);
}

#[test]
fn round2_wrong_project_pack_shape_still_does_not_answer() {
    let mut reply = project_pack_reply("set-certified");
    accepted(&reply);
    for bad in [
        Value::Null,
        json!({"state":"set","project_id":"served-project"}),
    ] {
        reply["result"]["project_pack"] = bad;
        assert_eq!(decode(&reply), ContextAnswer::NotAnswering);
    }
}

#[test]
fn snapshot_digest_treats_an_unset_project_pack_as_absent_but_mixes_in_a_set_pack() {
    let mut reply = project_pack_reply("unset");
    reply["result"]
        .as_object_mut()
        .unwrap()
        .remove("project_pack");
    let absent = snapshot_digest(&accepted(&reply));
    // Keep all fields other than `project_pack` fixed across choices.
    reply["result"]["project_pack"] = project_pack_reply("unset")["result"]["project_pack"].clone();
    assert_eq!(snapshot_digest(&accepted(&reply)), absent);
    for case in ["set-certified", "set-third-party"] {
        reply["result"]["project_pack"] =
            project_pack_reply(case)["result"]["project_pack"].clone();
        assert_ne!(snapshot_digest(&accepted(&reply)), absent, "{case}");
    }
}

#[test]
fn round2_snapshot_digest_keeps_other_project_fields() {
    let rows = exchanges("context-project.json");
    for row in &rows {
        let reply = &row["reply"];
        let legacy_bytes = serde_jcs::to_vec(&reply["result"]).unwrap();
        let expected = format!("{:x}", Sha256::digest(legacy_bytes));
        assert_eq!(snapshot_digest(&accepted(reply)), expected);
    }
    let first = &rows[0]["reply"];
    let mut changed = first.clone();
    changed["result"]["document"] = rows[1]["reply"]["result"]["document"].clone();
    assert_ne!(
        snapshot_digest(&accepted(first)),
        snapshot_digest(&accepted(&changed))
    );
}

#[test]
fn omitting_a_null_document_preserves_the_legacy_snapshot_digest() {
    let rows = read_exchanges("entorhinal-context-v1.3", "project.json");
    let omitted = &rows[0]["reply"];
    assert!(omitted["result"].get("document").is_none());
    let mut explicit_null = omitted.clone();
    explicit_null["result"]["document"] = Value::Null;

    // The null reply's snapshot digest with cortexkit-agent-identity 0.1.9.
    let legacy = "0135e919d0cbcb525ee3c10fdac3d433e6912d31e09a3ea6e17e2c236810d48a";
    assert_eq!(snapshot_digest(&accepted(&explicit_null)), legacy);
    assert_eq!(snapshot_digest(&accepted(omitted)), legacy);
}
