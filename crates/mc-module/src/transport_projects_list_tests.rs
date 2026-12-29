use super::*;

const LIST: &str = "projects.list";
const ROOT: &str = "project.unmanaged_root";
const PERSONAL: &str = "pj-garden";
const REMOVED: &str = "pj-removed";
const FOLDER: &str = "/home/maya/garden";

fn registry(f: &Leftovers) {
    f.entorhinal.answer("enumerate", registry_reply());
}

fn registry_reply() -> Value {
    // Managed IDs without an approved checkout are still managed.
    json!({"result": {
        "generation": 1,
        "projects": [{"projectId": PROJECT, "rootless": true}],
    }})
}

fn note(f: &Leftovers, project: &str, updated: i64) {
    f.fixture
        .context()
        .execute(
            "INSERT INTO notes (type, status, content, project_path, created_at, updated_at)
         VALUES ('session', 'active', 'A garden note.', ?1, ?2, ?2)",
            rusqlite::params![project, updated],
        )
        .unwrap();
}

async fn listed(f: &Leftovers) -> Value {
    let caller = desktop(&f.handler).await;
    let mut list =
        reply(&f.handler, &caller, &json!({"method": LIST, "params": {}})).await["result"].clone();
    assert!(list["as_of_ms"].is_number());
    list["as_of_ms"] = json!(NOW);
    list
}

fn row<'a>(list: &'a Value, id: &str) -> &'a Value {
    list["projects"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["project"] == id)
        .unwrap()
}

fn unmarked(row: &Value) {
    for field in ["unmanaged", "folder", "removed"] {
        assert!(row.get(field).is_none(), "unexpected {field} in {row}");
    }
}

fn sample(method: &str, params: Value, response: Value) -> Vec<u8> {
    let envelope = json!({"request": {"method": method, "params": params}, "response": response});
    format!("{}\n", serde_json::to_string_pretty(&envelope).unwrap()).into_bytes()
}

#[tokio::test]
async fn app_read_projects_list_and_unmanaged_leftovers_samples() {
    let f = Leftovers::new().await;
    note(&f, PERSONAL, 30);
    note(&f, REMOVED, 20);
    registry(&f);
    f.entorhinal.answer_for(
        ROOT,
        json!({"project_id": PERSONAL}),
        json!({"result": {
            "project_id": PERSONAL, "unmanaged": true, "root": FOLDER,
        }}),
    );
    f.entorhinal.answer_for(
        ROOT,
        json!({"project_id": REMOVED}),
        json!({"result": {
            "project_id": REMOVED, "unmanaged": false,
        }}),
    );
    let complete = listed(&f).await;
    assert!(complete.get("unmanaged_unchecked").is_none());
    assert_eq!(row(&complete, PERSONAL)["unmanaged"], true);
    assert_eq!(row(&complete, PERSONAL)["folder"], FOLDER);
    unmarked(row(&complete, PROJECT));
    unmarked(row(&complete, REMOVED));
    assert_eq!(f.entorhinal.calls("enumerate").len(), 1);
    let mut ids: Vec<_> = f
        .entorhinal
        .calls(ROOT)
        .iter()
        .map(|call| call["params"]["project_id"].as_str().unwrap().to_owned())
        .collect();
    ids.sort();
    assert_eq!(ids, [PERSONAL, REMOVED]);

    // Use the dreamer's existing snapshot. A mismatched reply does not clear
    // uncertainty or transfer the other project's folder to an unchecked row.
    f.handler
        .module
        .dreamer_engine()
        .unwrap()
        .refresh_registry_roots(f.handler.module.runner_client())
        .await;
    f.entorhinal.no_answer("enumerate");
    f.entorhinal.answer_for(
        ROOT,
        json!({"project_id": REMOVED}),
        json!({"result": {
            "project_id": PERSONAL, "unmanaged": true, "root": FOLDER,
        }}),
    );
    let incomplete = listed(&f).await;
    assert_eq!(f.entorhinal.calls("enumerate").len(), 2);
    let mut expected = complete.clone();
    expected["unmanaged_unchecked"] = json!(true);
    assert_eq!(incomplete, expected);

    let reviewed = review_reply(&f.handler, &desktop(&f.handler).await, PERSONAL).await;
    f.fixture
        .context()
        .execute(
            "UPDATE project_removal_reviews SET review_digest = ?1 WHERE review_digest = ?2",
            [
                SAMPLE_DIGEST,
                reviewed["result"]["review_digest"].as_str().unwrap(),
            ],
        )
        .unwrap();
    let before = f.state();
    let preview_args = params(PERSONAL, SAMPLE_DIGEST, "notes");
    answer_unmanaged(&f.entorhinal, PERSONAL);
    let preview = f.preview(preview_args.clone()).await;
    assert_eq!(preview["available"], false);
    assert_eq!(preview["reason"], "project_exists");
    let run_args = run_params(preview_args.clone(), &preview, "sample-unmanaged");
    let run = f.run(run_args.clone(), &no_question).await;
    assert_eq!(run["outcome"], "project_exists");
    assert_eq!(f.state(), before);

    let testdata = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata");
    crate::app_read::check_samples(
        &testdata.join("mc-app-read-projects-v2"),
        BTreeMap::from([
            (
                "projects-list.json".into(),
                sample(LIST, json!({}), complete),
            ),
            (
                "projects-list-unchecked.json".into(),
                sample(LIST, json!({}), incomplete),
            ),
            (
                "leftovers-preview-unmanaged.json".into(),
                sample("commands.preview", preview_args, preview),
            ),
            (
                "leftovers-run-unmanaged.json".into(),
                sample("commands.run", run_args, run),
            ),
        ]),
    );
}

#[tokio::test(start_paused = true)]
async fn app_read_projects_list_caps_lookup_time_and_concurrency() {
    let f = Leftovers::new().await;
    for i in 0..10 {
        note(&f, &format!("pj-unchecked-{i}"), i + 10);
    }
    note(&f, PERSONAL, 30);
    f.entorhinal.answer_after(
        "enumerate",
        std::time::Duration::from_millis(250),
        registry_reply(),
    );
    f.entorhinal.pending(ROOT);
    f.entorhinal.answer_for(
        ROOT,
        json!({"project_id": PERSONAL}),
        json!({"result": {
            "project_id": PERSONAL, "unmanaged": true, "root": FOLDER,
        }}),
    );
    let start = tokio::time::Instant::now();
    let result = listed(&f).await;
    assert_eq!(start.elapsed(), std::time::Duration::from_secs(3));
    assert_eq!(
        f.entorhinal.calls(ROOT).len(),
        9,
        "one completed and eight pending"
    );
    assert_eq!(result["unmanaged_unchecked"], true);
    let rows = result["projects"].as_array().unwrap();
    assert_eq!(rows.len(), 12);
    assert_eq!(row(&result, PERSONAL)["folder"], FOLDER);
    rows.iter()
        .filter(|row| row["project"] != PERSONAL)
        .for_each(unmarked);
}

#[tokio::test(start_paused = true)]
async fn app_read_projects_list_without_registry_preserves_rows_and_skips_lookups() {
    let f = Leftovers::new().await;
    f.entorhinal.pending("enumerate");
    let start = tokio::time::Instant::now();
    let result = listed(&f).await;
    assert!(start.elapsed() <= std::time::Duration::from_secs(3));
    assert_eq!(f.entorhinal.calls("enumerate").len(), 1);
    assert_eq!(result["unmanaged_unchecked"], true);
    unmarked(row(&result, PROJECT));
    assert!(f.entorhinal.calls(ROOT).is_empty());
}

#[tokio::test]
async fn app_read_projects_list_for_an_older_registry_has_the_original_bytes() {
    let f = Leftovers::new().await;
    note(&f, REMOVED, 20);
    registry(&f);
    f.entorhinal.refuse_as(ROOT, "unknown_method");
    let mut plain = f
        .handler
        .module
        .app_read()
        .read(LIST, json!({}))
        .await
        .unwrap();
    plain["as_of_ms"] = json!(NOW);
    assert_eq!(
        crate::app_read::result_bytes(listed(&f).await),
        crate::app_read::result_bytes(plain)
    );
    assert_eq!(f.entorhinal.calls(ROOT).len(), 1);
}
