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
                    removal: REMOVAL,
                    project: PROJECT,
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
    assert_eq!(digest(left), digest(right.clone()));
    let changed = payload(json!(["store.m2", "store.m1"]), local_metadata, "Changed");
    assert_ne!(digest(right), digest(changed));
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
