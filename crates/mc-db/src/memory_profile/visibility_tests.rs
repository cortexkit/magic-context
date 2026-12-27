use std::sync::Arc;

#[cfg(test)]
use rusqlite::{params, Connection};
use serde_json::{json, Value};

use super::pack_fixtures::{build, far, legal_parts, stacked, Built, Fake};
#[cfg(test)]
use super::visibility::Reader;
use super::{desk_tests, project, Loader, MemoryContext};
#[cfg(test)]
use crate::context_db::ContextDb;
use crate::memory_profile::{ContextAnswer, ProjectContext};

pub const PRIVATE: &str = "acme.read-visibility:matter-rules";
pub const OPEN: &str = "acme.read-visibility:open-facts";

fn pack(short: &str) -> Built {
    let (mut env, mut files) = legal_parts();
    let private = format!("acme.{short}:matter-rules");
    let open = format!("acme.{short}:open-facts");
    env["name"] = json!(format!("@acme/memory-{short}"));
    env["body"]["role"] = json!("project");
    let mut category = env["body"]["categories"][0].clone();
    env["body"]["categories"][0]["id"] = json!(private);
    let definition = "prompts/categories/open-facts.historian.md";
    let words =
        std::str::from_utf8(&files["prompts/categories/matter-rules.historian.md"]).unwrap();
    files.insert(
        definition.into(),
        words.replace("MATTER_RULES", "OPEN_FACTS").into_bytes(),
    );
    category["id"] = json!(open);
    category["tag"] = json!("OPEN_FACTS");
    category["definition_file"] = json!(definition);
    category["visibility"] = json!("all-profiles");
    category["render_order"] = json!(1);
    env["body"]["categories"]
        .as_array_mut()
        .unwrap()
        .push(category);
    env["body"]["retention"]["category_ttl_ms"] = json!({ (private): null, (open): null });
    build(env, files)
}

pub async fn check_late_pack() -> MemoryContext {
    context(&pack("read-visibility-head-late"), &[]).await
}

fn identity(pack: &Built) -> Value {
    json!({"name":pack.id().name,"version":pack.id().version,"manifest_sha256":pack.id().manifest_sha256,
        "archive_sha256":pack.pack.archive_sha256,"publisher_fingerprint":"a".repeat(64),
        "publisher":{"scope":"acme"}})
}

pub fn coding_context() -> MemoryContext {
    let (mut context, _) = project::prepare(ContextAnswer::NotAnswering, None);
    context.project_id = Some("own".into());
    context.workspace_id = Some("visibility-workspace".into());
    context
}

async fn context(root: &Built, dependencies: &[&Built]) -> MemoryContext {
    let mut reply = desk_tests::project_reply("@acme/domain-legal")["result"].clone();
    reply["project_id"] = json!("own");
    reply["workspace_id"] = json!("visibility-workspace");
    let parents: Vec<_> = dependencies
        .iter()
        .map(|pack| {
            let mut identity = identity(pack);
            identity["local"] = json!(true);
            identity
        })
        .collect();
    reply["project_pack"] = json!({"state":"set","project_id":"own","pack":identity(root),
        "local":true,"dependencies":parents,
        "status":{"blocked":false,"state":"available"}});
    let answer: ProjectContext = serde_json::from_value(reply).unwrap();
    let (initial, request) = project::prepare(ContextAnswer::Answer(answer), Some("own"));
    let loader: Arc<Loader> = Arc::default();
    let mut files = vec![root];
    files.extend_from_slice(dependencies);
    request
        .unwrap()
        .finish(initial, &loader, Fake::serving(&files), far())
        .await
}

pub async fn declaring_context() -> MemoryContext {
    let context = context(&pack("read-visibility"), &[]).await;
    assert_eq!(
        context.profile.state, "resolved",
        "{:?}",
        context.profile.pin
    );
    context
}

pub async fn coding_child_context() -> MemoryContext {
    let mut child = stacked(
        "visibility-coding-child",
        "1.0.0",
        "@cortexkit/memory-swe",
        "^1.0.0",
    );
    let mut env: Value = serde_json::from_slice(&child.files.remove("ck.json").unwrap()).unwrap();
    env["body"]["role"] = json!("project");
    let context = context(&build(env, child.files), &[]).await;
    assert_eq!(
        context.profile.state, "resolved",
        "{:?}",
        context.profile.pin
    );
    context
}

#[cfg(test)]
#[tokio::test]
async fn namespace_collision_refuses_the_second_name_and_names_both() {
    let first = pack("visibility-alias-refusal");
    assert_eq!(context(&first, &[]).await.profile.state, "resolved");
    let mut second = first.clone();
    let mut env: Value = serde_json::from_slice(&second.files.remove("ck.json").unwrap()).unwrap();
    env["name"] = json!("@acme/visibility-alias-refusal");
    let result = context(&build(env, second.files), &[]).await;
    assert_eq!(result.profile.state, "unavailable");
    let pin = result.profile.pin.unwrap();
    let reason = pin["reason"].as_str().unwrap();
    assert!(
        reason.contains("@acme/memory-visibility-alias-refusal"),
        "{reason}"
    );
    assert!(
        reason.contains("@acme/visibility-alias-refusal"),
        "{reason}"
    );
}

#[cfg(test)]
fn allows(conn: &Connection, reader: &Reader, id: &str, sensitive: bool) -> bool {
    conn.prepare_cached("SELECT mc_memory_visible(?1, ?2, ?3)")
        .unwrap()
        .query_row(params![id, sensitive, reader.sql_arg()], |r| r.get(0))
        .unwrap()
}

#[cfg(test)]
#[tokio::test]
async fn a_checked_parent_grants_access_but_a_stored_leaf_does_not() {
    let parent = pack("read-visibility");
    let mut leaf = stacked("read-visibility-leaf", "1.0.0", &parent.id().name, "^1.0.0");
    let mut env: Value = serde_json::from_slice(&leaf.files.remove("ck.json").unwrap()).unwrap();
    env["body"]["role"] = json!("project");
    let leaf = build(env, leaf.files);
    let context = context(&leaf, &[&parent]).await;
    let conn = ContextDb::fresh_in_memory();
    let reader = Reader::for_session(Some(&context));
    assert!(allows(&conn, &reader, PRIVATE, false));
    assert!(allows(&conn, &reader, OPEN, true));
    let restored = serde_json::from_value(serde_json::to_value(context).unwrap()).unwrap();
    let reader = Reader::for_session(Some(&restored));
    assert!(!allows(&conn, &reader, PRIVATE, false));
    assert!(!allows(&conn, &reader, OPEN, true));
}

#[cfg(test)]
#[tokio::test]
async fn loaded_namespaces_open_only_declared_open_categories() {
    let conn = ContextDb::fresh_in_memory();
    let reader = Reader::for_session(Some(&coding_context()));
    let open = "acme.read-visibility-late:open-facts";
    assert!(!allows(&conn, &reader, open, false));
    let context = context(&pack("read-visibility-late"), &[]).await;
    assert!(allows(&conn, &reader, open, false));
    assert!(!allows(&conn, &reader, open, true));
    let retired = "acme.read-visibility-late:retired-kind";
    assert!(!allows(&conn, &reader, retired, false));
    assert!(allows(
        &conn,
        &Reader::for_session(Some(&context)),
        retired,
        false
    ));
    for existing in ["mc:unmapped", "old-tag"] {
        assert!(allows(&conn, &reader, existing, false));
        assert!(!allows(&conn, &reader, existing, true));
    }
}
