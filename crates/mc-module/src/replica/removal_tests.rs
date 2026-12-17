use serde_json::json;

use super::*;
use crate::replica::hub::InMemoryHub;
use crate::replica::test_support::{box_of, memory, Computer};

const PROJECT: &str = "pj-removal";
const REMOVAL: &str = "cccccccccccccccccccccccccccccccc";

fn contents(computer: &Computer) -> Vec<String> {
    computer.texts("SELECT content FROM memories ORDER BY id")
}

fn issue(computer: &Computer, local: i64, shared_with: &[String]) {
    issue_for(computer, PROJECT, local, shared_with, REMOVAL);
}

fn issue_for(
    computer: &Computer,
    project: &str,
    local: i64,
    shared_with: &[String],
    removal: &str,
) {
    computer.db.with_connection(|conn| {
        let tx = conn.transaction().unwrap();
        let global: String = tx
            .query_row(
                "SELECT global_id FROM memories WHERE id = ?1",
                [local],
                |row| row.get(0),
            )
            .unwrap();
        let digest = settled_digest(&tx, "memory", local, &global)
            .unwrap()
            .unwrap();
        assert_eq!(
            delete_reviewed(
                &tx,
                Reviewed {
                    removal,
                    project,
                    computer: &shared_with[0],
                    shared_with,
                    table: "memories",
                    global: &global,
                    digest: &digest,
                }
            )
            .unwrap(),
            Some(true)
        );
        tx.commit().unwrap();
    });
}

#[test]
fn project_removal_digest_normalizes_link_order_and_local_metadata_only() {
    let payload = |links: Value, metadata: Value, content: &str| {
        json!({"merged_from":links, "metadata_json": metadata, "content": content})
            .as_object()
            .unwrap()
            .clone()
    };
    let left = payload(json!(["store.m1", "store.m2"]), Value::Null, "Same");
    let local_metadata = snapshot::shared_metadata(&json!(r#"{"user_memory_id":4}"#));
    let right = payload(
        json!(["store.m2", "store.m1"]),
        local_metadata.clone(),
        "Same",
    );
    assert_eq!(digest("memory", left), digest("memory", right.clone()));
    let mut checked = right.clone();
    checked.insert("verified_at".into(), json!(55));
    checked.insert("classified_at".into(), json!(56));
    checked.insert("mural_cue".into(), json!("derived cue"));
    assert_eq!(digest("memory", checked), digest("memory", right.clone()));
    let changed = payload(json!(["store.m2", "store.m1"]), local_metadata, "Changed");
    assert_ne!(digest("memory", right), digest("memory", changed));
}

#[tokio::test]
async fn project_removal_keeps_rewrites_published_before_or_after_the_tombstone() {
    for publish_before in [true, false] {
        let hub = InMemoryHub::new();
        let (a, b) = (Computer::new(&hub, 1), Computer::new(&hub, 2));
        let local = memory(&a, PROJECT, "Reviewed original.");
        a.sync().await;
        b.sync().await;
        b.execute("UPDATE memories SET content = 'Rewrite on B.'");
        if publish_before {
            b.publish_all().await;
        }
        issue(&a, local, &[box_of(1), box_of(2)]);
        assert!(contents(&a).is_empty());
        a.sync().await;
        if !publish_before {
            b.publish_all().await;
        }
        b.sync().await;
        a.sync().await;
        assert_eq!(contents(&a), ["Rewrite on B."]);
        assert_eq!(contents(&b), ["Rewrite on B."]);
        assert_eq!(
            b.value::<i64>("SELECT count(*) FROM project_removal_tombstones WHERE state = 'kept'"),
            1
        );
    }
}

#[tokio::test]
async fn project_removal_deletes_only_covered_matching_copies() {
    let hub = InMemoryHub::new();
    let (a, b) = (Computer::new(&hub, 1), Computer::new(&hub, 2));
    let local = memory(&a, PROJECT, "Reviewed original.");
    a.sync().await;
    b.sync().await;
    issue(&a, local, &[box_of(1), box_of(2)]);
    a.sync().await;
    b.sync().await;
    assert!(contents(&b).is_empty());
    assert_eq!(
        b.value::<i64>("SELECT count(*) FROM project_removal_tombstones WHERE state = 'applied'"),
        1
    );

    let late = Computer::new(&hub, 3);
    late.sync().await;
    assert_eq!(contents(&late), ["Reviewed original."]);
    a.sync().await;
    b.sync().await;
    assert!(contents(&a).is_empty());
    assert!(contents(&b).is_empty());
}

#[tokio::test]
async fn project_removal_accepts_a_revert_after_applying_different_content() {
    let hub = InMemoryHub::new();
    let (a, b, editor) = (
        Computer::new(&hub, 1),
        Computer::new(&hub, 2),
        Computer::new(&hub, 3),
    );
    let local = memory(&a, PROJECT, "Reviewed original.");
    a.sync().await;
    b.sync().await;
    editor.sync().await;
    issue(&a, local, &[box_of(1), box_of(2)]);
    a.sync().await;
    b.sync().await;
    editor.sync().await;
    a.sync().await;
    b.sync().await;
    assert!(contents(&a).is_empty());
    assert!(contents(&b).is_empty());

    editor.execute("UPDATE memories SET content = 'Rewrite.'");
    editor.sync().await;
    a.sync().await;
    b.sync().await;
    assert_eq!(contents(&a), ["Rewrite."]);
    assert_eq!(contents(&b), ["Rewrite."]);

    editor.execute("UPDATE memories SET content = 'Reviewed original.'");
    editor.sync().await;
    a.sync().await;
    b.sync().await;
    assert_eq!(contents(&a), ["Reviewed original."]);
    assert_eq!(contents(&b), ["Reviewed original."]);
    assert_eq!(a.value::<i64>("SELECT count(*) FROM project_removal_tombstones WHERE state = 'sent' AND digest IS NULL"), 1);
    assert_eq!(b.value::<i64>("SELECT count(*) FROM project_removal_tombstones WHERE state = 'applied' AND digest IS NULL"), 1);
}

#[tokio::test]
async fn project_removal_abandons_an_old_fleet_batch_without_starving_later_tombstones() {
    use crate::app_read::project_removal::{status, ReceiptEntry, Scope, Selection};
    use crate::replica::join_tests::{done, status_for, with_reader, JoinReader, HUB, OLD};
    use std::sync::{Arc, Mutex};

    let hub = InMemoryHub::new();
    let a = Computer::new(&hub, 1);
    let issuer = box_of(1);
    let roster = [issuer.clone(), box_of(2)];
    let old_batch: Vec<_> = (0..BATCH)
        .map(|i| memory(&a, OLD, &format!("Old {i}")))
        .collect();
    let current = memory(&a, PROJECT, "Unmoved project");
    a.sync().await;
    for row in old_batch {
        issue_for(&a, OLD, row, &roster, REMOVAL);
    }
    issue_for(
        &a,
        PROJECT,
        current,
        &roster,
        "dddddddddddddddddddddddddddddddd",
    );
    a.execute(&format!(
        "INSERT INTO project_removal_groups (removal_id, computer, group_id, scope, state, deleted)
        VALUES ('{REMOVAL}', '{issuer}', 'memories_shared', 'all_computers', 'done', {BATCH})"
    ));

    let join = done();
    crate::legacy_projects::joins::apply(&a.db, &join).unwrap();
    let reader = Arc::new(JoinReader(Mutex::new((
        Some(status_for(&join)),
        Some(vec![join]),
    ))));
    let gate = with_reader(&a, reader);
    assert_eq!(
        a.replica
            .publish_removals(&Admission::new(&gate, Some(HUB)))
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        a.value::<i64>("SELECT count(*) FROM project_removal_tombstones WHERE state = 'abandoned'"),
        BATCH as i64
    );
    assert_eq!(
        a.value::<i64>("SELECT count(*) FROM project_removal_tombstones WHERE state = 'sent'"),
        1
    );

    let receipt = vec![ReceiptEntry {
        computer: issuer.clone(),
        component: crate::MODULE_ID.into(),
        review_digest: "0".repeat(64),
        groups: vec![Selection {
            group: "memories_shared".into(),
            scope: Scope::AllComputers,
        }],
        shared_with: roster.to_vec(),
    }];
    let reply = status(&a.db, REMOVAL, &issuer, Some(receipt), 3).unwrap();
    assert_eq!(
        reply["groups"],
        json!([{"group":"memories_shared","scope":"all_computers","status":"done",
        "deleted":BATCH,"kept_changed":0,"tombstones_sent":0,"not_sent":BATCH}])
    );
    crate::context_db::check_rollback_context_120(&a.db.path).unwrap();
}
