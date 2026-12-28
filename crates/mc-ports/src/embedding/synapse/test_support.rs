use serde_json::{json, Value};

pub const PENDING: &str = super::PENDING;
pub const CATALOG_DEADLINE: std::time::Duration = super::CATALOG_DEADLINE;
pub const RELIST_AFTER: std::time::Duration = super::RELIST_AFTER;

pub fn identity(model: &str, fingerprint: &str) -> String {
    super::identity(model, fingerprint)
}

/// A catalog row for lane `id`, with a fingerprint of 64 `fingerprint`s.
pub fn lane(id: &str, admitted: bool, fingerprint: char) -> Value {
    json!({
        "model_id": id,
        "serving_admission": if admitted { "enabled" } else { "disabled" },
        "fingerprints": [fingerprint.to_string().repeat(64)],
        "max_tokens": 8192,
    })
}

#[cfg(test)]
use super::{choose, Missing};

#[cfg(test)]
#[test]
fn an_unset_embedding_model_uses_the_mark_and_not_backend_order() {
    let mut rows = vec![
        lane("qwen3-embedding-0.6b-ane", true, 'a'),
        lane("gte-modernbert-base-metal", true, 'b'),
    ];
    rows[1]["default_for_task"] = json!("embed");
    let picked = choose(&rows, Some(2), "").unwrap();
    assert_eq!(picked.id, "gte-modernbert-base-metal");
    assert_eq!(picked.fingerprint, "b".repeat(64));
    assert_eq!(
        choose(&rows, Some(2), "uninstalled"),
        Err(Missing::Configured)
    );
    rows[1]["serving_admission"] = json!("disabled");
    assert_eq!(
        choose(&rows, Some(2), ""),
        Err(Missing::Unadmitted("gte-modernbert-base"))
    );
    rows[1].as_object_mut().unwrap().remove("default_for_task");
    assert_eq!(choose(&rows, Some(2), ""), Err(Missing::Default));
    assert_eq!(
        choose(&rows, Some(2), "uninstalled"),
        Err(Missing::Configured)
    );
}
