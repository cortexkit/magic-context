//! The tagged sample set `mc-app-read-samples-v41`: the v40 set with the
//! reads and the watch notice of a workspace's memories. The reads take the
//! same parameters as a project's; the README names what their replies leave
//! out.

use super::fixture_tests::{insert, Fixture, PROJECT, T};
use super::*;

const WORKSPACE: &str = "studio";

#[tokio::test]
async fn samples_v41_workspace_memories() {
    let fixture = Fixture::new();
    let conn = fixture.context();
    for (id, category, content) in [
        (
            901,
            "PROJECT_RULES",
            "Tag a release only after its checks are green.",
        ),
        (
            902,
            "CONSTRAINTS",
            "The build server has no network access by default.",
        ),
        (
            903,
            "PROJECT_RULES",
            "Keep one changelog entry for each change a user can see.",
        ),
        (
            904,
            "NAMING",
            "Call the shared folder Library in text for people.",
        ),
    ] {
        insert(&conn, id, "workspace", WORKSPACE, category, content, T + id);
    }
    conn.execute("UPDATE memories SET status = 'archived' WHERE id = 904", [])
        .unwrap();
    drop(conn);

    let mut replica = fixture.replica();
    // The samples are the same whether memory sharing is compiled in or not.
    replica
        .sharing
        .set(crate::replica::sharing::State::Disabled);
    let testdata = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata");
    let mut samples = super::tests::tagged_json_samples(&testdata.join("mc-app-read-samples-v40"));
    let mut record = |name: &str, method: &str, params: &Value, mut result: Value| {
        if method == "context.watch" {
            result["cursor"] = json!("abc:1");
        } else {
            result["as_of_ms"] = json!(T);
        }
        let sample = json!({"name": name, "request": {"method": method, "params": params}, "response": {"result": result}});
        let bytes = format!("{}\n", serde_json::to_string_pretty(&sample).unwrap()).into_bytes();
        assert!(samples.insert(format!("{name}.json"), bytes).is_none());
    };
    let of = |extra: Value| {
        let mut params = json!({"level": "workspace", "owner": WORKSPACE});
        params
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        params
    };
    let contents = |page: &Value| -> Vec<String> {
        page["memories"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["content"].as_str().unwrap().to_owned())
            .collect()
    };

    let params = of(json!({}));
    let stats = replica.read("memories.stats", &params).unwrap();
    assert_eq!(stats["total"], 4);
    record("memories-stats-workspace", "memories.stats", &params, stats);

    let params = of(json!({"limit": 2}));
    let first = replica.read("memories.page", &params).unwrap();
    assert_eq!(contents(&first).len(), 2);
    let next = first["next"].clone();
    record("memories-page-workspace", "memories.page", &params, first);
    let params = of(json!({"limit": 2, "cursor": next}));
    let second = replica.read("memories.page", &params).unwrap();
    assert_eq!(contents(&second).len(), 1);
    assert!(second.get("next").is_none());
    record(
        "memories-page-workspace-2",
        "memories.page",
        &params,
        second,
    );

    let params = of(json!({"text": "library", "status": "all"}));
    let found = replica.read("memories.page", &params).unwrap();
    assert_eq!(
        contents(&found),
        ["Call the shared folder Library in text for people."]
    );
    record(
        "memories-page-workspace-search",
        "memories.page",
        &params,
        found,
    );

    // No such workspace: an empty page, as for one without memories.
    let params = json!({"level": "workspace", "owner": "unknown"});
    let empty = replica.read("memories.page", &params).unwrap();
    assert!(contents(&empty).is_empty());
    record(
        "memories-page-workspace-empty",
        "memories.page",
        &params,
        empty,
    );

    // Only a watch that names the workspace hears of its memories.
    let change = Change::Memories {
        level: "workspace".into(),
        owner: WORKSPACE.into(),
    };
    let params = json!({"projects": [PROJECT], "workspaces": [WORKSPACE], "global": true});
    let mut watch = replica.subscribe("direct".into(), &params).unwrap();
    let mut other = replica
        .subscribe(
            "direct".into(),
            &json!({"projects": [PROJECT], "global": true}),
        )
        .unwrap();
    watch.recv().await.unwrap().unwrap();
    other.recv().await.unwrap().unwrap();
    replica.watches.publish(change);
    replica.watches.publish(Change::global_memories());
    let notice = watch.recv().await.unwrap().unwrap();
    assert_eq!(notice["owner"], WORKSPACE);
    assert_eq!(other.recv().await.unwrap().unwrap()["level"], "global");
    record("watch-workspace-memories", "context.watch", &params, notice);

    super::tests::check_tagged_samples(&testdata, "v41", samples);
}
