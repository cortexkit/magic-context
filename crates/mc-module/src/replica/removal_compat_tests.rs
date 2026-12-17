use serde_json::json;

use super::{decode, Envelope};
use crate::replica::wire;

#[test]
fn base_reader_refuses_project_removal_tombstone() {
    let subject = wire::subject("memory", Some("project"), "pj-removal").unwrap();
    let envelope = Envelope {
        global_id: "abcdef.m42".into(),
        revision: 7,
        epoch: 1,
        nonce: String::new(),
        ciphertext: String::new(),
    };
    let mut body = json!({
        "kind": "project_removal_tombstone",
        "global_id": envelope.global_id,
        "revision": 7,
        "base_revision": 7,
        "change": "delete",
        "writer": {
            "box_id": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "store_id": "abcdef",
            "actor": "project_removal"
        },
        "row_kind": "memory",
        "digest": "d".repeat(64),
        "removal_id": "cccccccccccccccccccccccccccccccc",
        "shared_with": ["aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"]
    });
    let bytes = serde_jcs::to_vec(&body).unwrap();
    super::super::removal::Tombstone::decode(&bytes, &envelope, &subject).unwrap();
    assert_eq!(
        decode(&bytes, &envelope, &subject).unwrap_err(),
        "unknown kind project_removal_tombstone"
    );

    // The same subject and bytes with an ordinary kind would be a delete.
    body["kind"] = json!("memory");
    let bytes = serde_jcs::to_vec(&body).unwrap();
    assert_eq!(
        decode(&bytes, &envelope, &subject).unwrap().change,
        "delete"
    );
}
