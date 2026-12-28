use futures_util::future::BoxFuture;
use serde_json::{json, Value};
use std::path::PathBuf;

fn app_last(path: PathBuf, project: &str, root: String, task: String) -> BoxFuture<'_, Value> {
    Box::pin(async move {
        let app = crate::app_read::AppRead::new(None, Some(path));
        app.session_seen(
            &cortexkit_role_compaction::read::SessionRef::new("runner", "test", "session"),
            &crate::route::Project {
                id: project.into(),
                root,
            },
            "head",
        );
        let response = app
            .read("dreamer.status", json!({"project": project}))
            .await
            .unwrap();
        response["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["task"] == task)
            .unwrap()["last"]
            .clone()
    })
}

#[tokio::test]
async fn two_folder_skip_reaches_dreamer_status() {
    mc_dreamer::dreamer::engine::roots_tests::two_folder_skip_reaches_dreamer_status(app_last)
        .await;
}

#[tokio::test]
async fn docs_with_all_folders_skipped_settle_with_the_first_folders_reason() {
    mc_dreamer::dreamer::engine::roots_tests::docs_with_all_folders_skipped_settle_with_the_first_folders_reason(app_last).await;
}
