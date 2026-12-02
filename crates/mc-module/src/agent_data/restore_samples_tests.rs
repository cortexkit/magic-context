//! The archive and restore samples of `mc-agent-data-archive-v1.2`, recorded
//! from the real handlers so the files cannot drift from what ck-mc sends.

use super::restore::{
    archive_id_params, restore_file, restore_params, ARCHIVED, RESTORE, RESTORE_AGAIN,
};
use super::*;

use crate::agent_data::sample_files as files;

pub(super) const FOLDER: &str = "testdata/mc-agent-data-archive-v1.2";
pub(super) const PREFIXES: &[&str] = &["service-", "archive-", "restore-"];

const SESSION: &str = "sample-head";

/// Send `params` to `op` on `machine` and record the request and its reply
/// or refusal under `name`.
async fn capture(
    samples: &mut files::Samples,
    machine: &Machine,
    name: &str,
    op: &str,
    params: Value,
) -> Value {
    let body = samples.request(name, &format!("agent_data.{op}"), params);
    match machine
        .call(body["method"].as_str().unwrap(), body["params"].clone())
        .await
    {
        Ok(value) => {
            samples.reply(name, op, &value);
            value
        }
        Err(error) => {
            let value = serde_json::to_value(error).unwrap();
            samples.refusal(name, &value);
            value
        }
    }
}

#[tokio::test]
async fn agent_data_archive_samples_v1_restore() {
    let mut samples = files::Samples::default();
    let names = [SESSION];
    let (a, _) = machines(&names);
    seed(&a.conn(), SESSION, PROJECT);

    // The archive: prepare and export as for any move, then release to the
    // archive file.
    a.send_out(ARCHIVED, &names).await;
    let reply = capture(
        &mut samples,
        &a,
        "archive-release",
        "release",
        archive_id_params(ARCHIVED, &names),
    )
    .await;
    assert_eq!(reply, json!({"enforced": true}));

    // A restore on the Mac that archived the agent, which activates.
    restore_file(&a.shared, ARCHIVED, RESTORE, SESSION);
    let reply = capture(
        &mut samples,
        &a,
        "restore-diverged",
        "diverged",
        restore_params(RESTORE, None, &names),
    )
    .await;
    assert_eq!(reply["refs"][0]["state"], "at_cut");
    let imported = capture(
        &mut samples,
        &a,
        "restore-import",
        "import",
        restore_params(RESTORE, Some(ARCHIVED), &names),
    )
    .await;
    assert!(imported.get("items").is_some(), "{imported}");
    let refusal = capture(
        &mut samples,
        &a,
        "restore-import-id-reused",
        "import",
        restore_params(RESTORE, Some(RESTORE_AGAIN), &names),
    )
    .await;
    assert_eq!(refusal["code"], "id_reused");
    let reply = capture(
        &mut samples,
        &a,
        "restore-activate",
        "activate",
        restore_params(RESTORE, Some(ARCHIVED), &names),
    )
    .await;
    assert_eq!(reply, json!({}));
    let refusal = capture(
        &mut samples,
        &a,
        "restore-abort-after-activate",
        "abort",
        restore_params(RESTORE, Some(ARCHIVED), &names),
    )
    .await;
    assert_eq!(refusal["code"], "invalid_state");

    // A restore on a Mac that never held the agent, aborted before
    // activation.
    let c = Machine::new(&a.shared);
    restore_file(&a.shared, ARCHIVED, RESTORE_AGAIN, SESSION);
    c.restore("import", RESTORE_AGAIN, Some(ARCHIVED), &names)
        .await
        .unwrap();
    let reply = capture(
        &mut samples,
        &c,
        "restore-abort",
        "abort",
        restore_params(RESTORE_AGAIN, Some(ARCHIVED), &names),
    )
    .await;
    assert_eq!(reply, json!({}));

    // A file whose snapshot was read at a store version this build cannot
    // install: the one just below the oldest it reads.
    let d = Machine::new(&a.shared);
    let older = crate::agent_data::formats::SHAPES[0].0 - 1;
    super::restore::seal_snapshot(
        &a.shared,
        super::restore::UNREADABLE,
        SESSION,
        &super::restore::snapshot_at(&a, SESSION, older),
    );
    let refusal = capture(
        &mut samples,
        &d,
        "restore-import-incompatible-version",
        "import",
        restore_params(super::restore::UNREADABLE, Some(ARCHIVED), &names),
    )
    .await;
    assert_eq!(refusal["code"], "incompatible_version");

    samples.finish_in(FOLDER, &["archive-", "restore-"], PREFIXES);
}
