use super::restore::seal_snapshot;
use super::*;

const SESSION: &str = "sample-head";

fn snapshot_at_123(cut: &str, seed: impl FnOnce(&Connection)) -> snapshot::Encoded {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mc.db");
    drop(ContextDb::create_for_tests(&path).unwrap());
    crate::context_db::rewind_126_for_tests(&path);
    crate::context_db::rollback_context_125(&path).unwrap();
    crate::context_db::rollback_context_124(&path).unwrap();
    let mut conn = crate::sqlite_checkpoint::open_context(&path, Default::default()).unwrap();
    seed(&conn);
    let session = key(SESSION);
    source::reserve(&mut conn, &session, &format!("agent-data:{cut}"))
        .unwrap()
        .unwrap();
    let old = snapshot::read(&mut conn, &session).unwrap();
    assert_eq!(old.header.schema_version, 123);
    old
}

#[tokio::test]
async fn imports_and_installs_the_published_v4_move_from_schema_123() {
    install_published_move(
        123,
        include_str!("../../testdata/mc-agent-data-samples-v4/source-prepare-reply.json"),
    )
    .await;
}

#[tokio::test]
async fn imports_and_installs_the_published_v5_move_from_schema_124() {
    install_published_move(
        124,
        include_str!("../../testdata/harness-change-move-125/source-prepare-at-124.json"),
    )
    .await;
}

async fn install_published_move(version: i64, reply: &str) {
    let reply: Value = serde_json::from_str(reply).unwrap();
    let request: Value = serde_json::from_str(include_str!(
        "../../testdata/mc-agent-data-samples-v4/source-prepare-request.json"
    ))
    .unwrap();
    let params = &request["params"];
    let cut = params["cutId"].as_str().unwrap();
    let old =
        super::super::agent_data_source_tests::samples::sample_snapshot_at(cut, version).await;
    let item = &reply["items"][0];
    assert_eq!(item["digest"], sha256(&old.bytes));
    assert_eq!(item["endOffset"], old.bytes.len());
    assert_eq!(
        item["format"],
        format!("mc-agent-data-session/1+context.db/{version}")
    );
    let (_, receiver) = machines(&[SESSION]);
    seal_snapshot(&receiver.shared, cut, SESSION, &old.bytes);
    let imported = receiver
        .call("agent_data.import", params.clone())
        .await
        .unwrap();
    assert_eq!(imported["items"][0]["digest"], item["digest"]);
    receiver
        .call("agent_data.activate", params.clone())
        .await
        .unwrap();
    let restored = snapshot::read_rows(&receiver.conn(), HARNESS, SESSION).unwrap();
    let recorded = snapshot::decode(&old.bytes).unwrap();
    assert!(recorded.rows.count() > 0);
    // Machine-local number reservations are mapped during install, not
    // returned by read_rows. Check the contents of the carried data tables.
    for table in ["compartments", "notes", "memory_pending_facts"] {
        assert_eq!(restored.table(table), recorded.rows.table(table), "{table}");
    }
    assert!(!restored.table("notes").is_empty());
    assert_eq!(receiver.status(cut).await, "activated");
}

#[tokio::test]
async fn restores_the_published_v1_2_archive_from_schema_123() {
    let request: Value = serde_json::from_str(include_str!(
        "../../testdata/mc-agent-data-archive-v1.2/restore-import-request.json"
    ))
    .unwrap();
    let reply: Value = serde_json::from_str(include_str!(
        "../../testdata/mc-agent-data-archive-v1.2/restore-import-reply.json"
    ))
    .unwrap();
    let activate: Value = serde_json::from_str(include_str!(
        "../../testdata/mc-agent-data-archive-v1.2/restore-activate-request.json"
    ))
    .unwrap();
    let params = &request["params"];
    let cut = params["cutId"].as_str().unwrap();
    let archive_cut = params["sourceCutId"].as_str().unwrap();
    let old = snapshot_at_123(archive_cut, |conn| seed(conn, SESSION, PROJECT));
    assert_eq!(reply["items"][0]["digest"], sha256(&old.bytes));
    let (_, receiver) = machines(&[SESSION]);
    seal_snapshot(&receiver.shared, cut, SESSION, &old.bytes);
    assert_eq!(
        receiver
            .call("agent_data.import", params.clone())
            .await
            .unwrap(),
        reply
    );
    assert_eq!(
        receiver
            .call("agent_data.activate", activate["params"].clone())
            .await
            .unwrap(),
        json!({})
    );
    let note: String = receiver
        .conn()
        .query_row(
            "SELECT content FROM notes WHERE session_id = ?1 AND harness = ?2",
            [SESSION, HARNESS],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(note, "a note");
    assert_eq!(receiver.status(cut).await, "activated");
}
