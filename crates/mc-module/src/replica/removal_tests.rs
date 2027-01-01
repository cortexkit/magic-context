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
async fn project_removal_shared_digest_ignores_retry_metadata_but_keeps_changed_evidence() {
    let hub = InMemoryHub::new();
    let a = Computer::new(&hub, 1);
    let local = memory(&a, PROJECT, "Reviewed original.");
    a.execute("UPDATE memories SET metadata_json = '{\"dreamerVerifiedCommit\":\"old\",\"dreamerVerifiedAt\":1,\"dreamerVerifiedSpans\":[]}'");
    a.sync().await;
    let read = || {
        a.db.with_connection(|conn| {
            let global: String = conn
                .query_row("SELECT global_id FROM memories", [], |row| row.get(0))
                .unwrap();
            settled_digest(conn, "memory", local, &global)
                .unwrap()
                .unwrap()
        })
    };
    let reviewed = read();
    a.execute(
        "UPDATE memories SET metadata_json = json_set(metadata_json,
                '$.dreamerMappingAttempt', json('{\"revision\":1,\"at\":2}'),
                '$.dreamerCheckedAt', 2, '$.dreamerCheckedRevision', 1, '$.dreamerNotCode', 1)",
    );
    a.sync().await;
    assert_eq!(read(), reviewed);
    for (field, value, original) in [
        ("dreamerVerifiedCommit", "'new'", "'old'"),
        ("dreamerVerifiedAt", "3", "1"),
        ("dreamerVerifiedSpans", "json('[1]')", "json('[]')"),
    ] {
        a.execute(&format!(
            "UPDATE memories SET metadata_json = json_set(metadata_json, '$.{field}', {value})"
        ));
        a.sync().await;
        assert_ne!(read(), reviewed, "{field} is review evidence");
        a.execute(&format!(
            "UPDATE memories SET metadata_json = json_set(metadata_json, '$.{field}', {original})"
        ));
        a.sync().await;
        assert_eq!(read(), reviewed);
    }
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
async fn project_removal_keeps_matching_copy_with_a_frozen_rewrite_in_flight() {
    let hub = InMemoryHub::new();
    let (a, b) = (Computer::new(&hub, 1), Computer::new(&hub, 2));
    let local = memory(&a, PROJECT, "Reviewed original.");
    a.sync().await;
    b.sync().await;

    b.execute("UPDATE memories SET content = 'Rewrite.'");
    hub.refuse_next(1);
    assert!(b.replica.publish().await.is_err());
    assert_eq!(
        b.texts(
            "SELECT json_extract(frozen, '$.content') FROM replica_outbox WHERE state = 'sending'"
        ),
        ["Rewrite."]
    );
    b.execute("UPDATE memories SET content = 'Reviewed original.'");
    assert_eq!(contents(&b), ["Reviewed original."]);

    issue(&a, local, &[box_of(1), box_of(2)]);
    a.sync().await;
    b.follow_all().await;
    assert_eq!(
        b.texts("SELECT state FROM project_removal_tombstones"),
        ["kept"]
    );
    assert_eq!(contents(&b), ["Reviewed original."]);
    assert_eq!(
        b.texts("SELECT state FROM replica_outbox ORDER BY id"),
        ["sending", "pending"]
    );

    b.sync().await;
    a.sync().await;
    assert_eq!(contents(&a), ["Reviewed original."]);
    assert_eq!(contents(&b), ["Reviewed original."]);
    assert_eq!(b.value::<i64>("SELECT count(*) FROM replica_outbox"), 0);
}

#[tokio::test]
async fn project_removal_winning_own_echo_without_a_row_keeps_the_replay_guard() {
    let hub = InMemoryHub::new();
    let b = Computer::new(&hub, 2);
    let local = memory(&b, PROJECT, "Reviewed original.");
    b.sync().await;
    let reviewed =
        b.db.with_connection(|conn| content_digest(conn, "memory", local).unwrap().unwrap());
    b.execute("UPDATE memories SET content = 'Rewrite.'");
    assert_eq!(b.replica.publish().await.unwrap().sent, 1);

    // Reproduce a stored conditional delete from a receiver that purged
    // the row while a different snapshot was waiting for its own echo.
    b.db.with_connection(|conn| {
        let tx = conn.transaction().unwrap();
        let global: String = tx.query_row("SELECT global_id FROM memories", [], |row| row.get(0)).unwrap();
        tx.execute("INSERT INTO project_removal_tombstones (removal_id,computer,global_id,row_kind,digest,subject,state)
            SELECT ?1,?2,global_id,kind,?3,subject,'applied' FROM replica_ids WHERE global_id = ?4",
            params![REMOVAL, box_of(2), reviewed, global]).unwrap();
        tx.execute("INSERT INTO replica_applying (applying) VALUES (1)", []).unwrap();
        crate::replica::apply::purge_for_removal(&tx, &schema::MEMORIES, local, &global).unwrap();
        tx.execute("DELETE FROM replica_applying", []).unwrap();
        tx.commit().unwrap();
    });
    b.follow_all().await;
    assert_eq!(b.value::<i64>("SELECT count(*) FROM replica_outbox"), 0);
    assert!(contents(&b).is_empty());
    assert_eq!(
        b.value::<Option<String>>("SELECT digest FROM project_removal_tombstones"),
        Some(reviewed)
    );
}

#[tokio::test]
async fn project_removal_deletes_the_reviewed_copy_on_listed_and_later_computers() {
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
    // The live loop empties the log when this number has changed.
    let erased =
        b.db.with_connection(|conn| mc_db::shared_store::erasure_generation(conn));
    assert_eq!(erased.unwrap(), 1);

    // The removal's list can't name a computer added after it. That one
    // knows the row only from the stream's history, so it holds the removed
    // copy itself. If it kept that, the first edit on the later computer
    // would bring the memory back on every other one.
    let late = Computer::new(&hub, 3);
    late.sync().await;
    assert!(contents(&late).is_empty());
    assert_eq!(
        late.texts("SELECT state FROM project_removal_tombstones"),
        ["applied"]
    );
    late.execute("UPDATE memories SET content = 'Edited on the later computer.'");
    late.sync().await;
    a.sync().await;
    b.sync().await;
    assert!(contents(&a).is_empty());
    assert!(contents(&b).is_empty());
}

#[tokio::test]
async fn project_removal_keeps_a_matching_copy_an_unlisted_computer_wrote_last() {
    let hub = InMemoryHub::new();
    let (a, b, writer) = (
        Computer::new(&hub, 1),
        Computer::new(&hub, 2),
        Computer::new(&hub, 3),
    );
    let local = memory(&a, PROJECT, "Reviewed original.");
    a.sync().await;
    writer.sync().await;
    writer.execute("UPDATE memories SET content = 'Rewrite.'");
    writer.sync().await;
    writer.execute("UPDATE memories SET content = 'Reviewed original.'");
    writer.sync().await;
    a.sync().await;
    b.sync().await;
    issue(&a, local, &[box_of(1), box_of(2)]);
    a.sync().await;
    b.sync().await;
    writer.sync().await;
    assert_eq!(contents(&writer), ["Reviewed original."]);
    assert_eq!(
        writer.texts("SELECT state FROM project_removal_tombstones"),
        ["kept"]
    );
    // The kept copy is sent again, and the computers that removed that very
    // content pass it over.
    a.sync().await;
    b.sync().await;
    assert!(contents(&a).is_empty());
    assert!(contents(&b).is_empty());
}

#[tokio::test]
async fn project_removal_keeps_a_matching_copy_whose_writer_can_no_longer_be_read() {
    let hub = InMemoryHub::new();
    let (a, late) = (Computer::new(&hub, 1), Computer::new(&hub, 3));
    let local = memory(&a, PROJECT, "Reviewed original.");
    a.sync().await;
    let deciding = hub.messages().last().unwrap().seq;
    memory(&a, "pj-other", "Another project's fact.");
    a.sync().await;
    late.sync().await;
    hub.forget(deciding);
    issue(&a, local, &[box_of(1), box_of(2)]);
    a.sync().await;
    late.sync().await;
    assert_eq!(
        contents(&late),
        ["Reviewed original.", "Another project's fact."]
    );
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
    // The editor changes its copy before the removal reaches it, so the
    // removal finds a change of its own there and keeps the row.
    editor.execute("UPDATE memories SET content = 'Rewrite.'");
    issue(&a, local, &[box_of(1), box_of(2)]);
    a.sync().await;
    b.sync().await;
    assert!(contents(&a).is_empty());
    assert!(contents(&b).is_empty());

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
    crate::context_migrations::removal_120::check_rollback_on_a_copy(&a.db.path).unwrap();
}

#[tokio::test]
async fn project_removal_abandons_a_tombstone_when_an_unnotified_join_lands_mid_batch() {
    use crate::replica::join_status::JoinStatus;
    use crate::replica::join_tests::{done, with_reader, JoinReader, HUB, OLD};
    use crate::replica::seal::{OpenInput, Opened, SealError, Sealed, Sealer};
    use crate::replica::test_support::{TestSealer, KEY};
    use std::sync::{Arc, Mutex};

    struct JoinDuringSeal(Arc<crate::context_db::ContextDb>, Arc<TestSealer>);

    #[async_trait::async_trait]
    impl Sealer for JoinDuringSeal {
        async fn seal_batch(&self, items: &[SealInput]) -> Result<Vec<Sealed>, SealError> {
            assert_eq!(items.len(), 2, "both pending tombstones entered the batch");
            let sealed = self.1.seal_batch(items).await?;
            crate::legacy_projects::joins::apply(&self.0, &done()).unwrap();
            Ok(sealed)
        }

        async fn open_batch(&self, items: &[OpenInput]) -> Result<Vec<Opened>, SealError> {
            self.1.open_batch(items).await
        }
    }

    let hub = InMemoryHub::new();
    let a = Computer::new(&hub, 1);
    let (current, old) = (memory(&a, PROJECT, "Current"), memory(&a, OLD, "Moving"));
    a.sync().await;
    let roster = [box_of(1), box_of(2)];
    issue(&a, current, &roster);
    issue_for(&a, OLD, old, &roster, "dddddddddddddddddddddddddddddddd");
    let gate = with_reader(
        &a,
        Arc::new(JoinReader(Mutex::new((
            Some(JoinStatus::Inactive),
            Some(vec![]),
        )))),
    );
    let replica = Replica::new(
        a.db.clone(),
        hub.clone(),
        Arc::new(JoinDuringSeal(a.db.clone(), TestSealer::new(KEY, 1))),
        box_of(1),
    );

    let before = hub.messages().len();
    assert_eq!(
        replica
            .publish_removals(&Admission::new(&gate, Some(HUB)))
            .await
            .unwrap(),
        1
    );
    let sent = hub.messages();
    assert_eq!(sent.len() - before, 1);
    assert_eq!(
        sent[before].subject,
        wire::subject("memory", Some("project"), PROJECT).unwrap()
    );
    assert_eq!(
        a.texts("SELECT state FROM project_removal_tombstones ORDER BY removal_id"),
        ["sent", "abandoned"]
    );
}

#[tokio::test]
async fn project_removal_unread_by_an_earlier_build_applies_after_its_update() {
    use crate::replica::unread_tests::{update, EarlierBuild};

    let hub = InMemoryHub::new();
    let (a, mut b) = (Computer::new(&hub, 1), Computer::new(&hub, 2));
    let removed = memory(&a, PROJECT, "Reviewed original.");
    let rewritten = memory(&a, PROJECT, "Rewritten after the removal.");
    a.sync().await;
    EarlierBuild::runs(
        &mut b,
        &hub,
        2,
        EarlierBuild {
            only: KIND,
            known: r#""kind":"project_removal_tombstone""#,
            unknown: r#""kind":"project_removal_tombstone","later":1"#,
        },
    );
    b.sync().await;
    issue(&a, removed, &[box_of(1), box_of(2)]);
    issue(&a, rewritten, &[box_of(1), box_of(2)]);
    a.sync().await;
    b.sync().await;
    assert_eq!(
        contents(&b),
        ["Reviewed original.", "Rewritten after the removal."]
    );
    b.execute("UPDATE memories SET content = 'Rewrite.' WHERE id = 2");
    b.sync().await;
    a.sync().await;
    assert_eq!(contents(&a), ["Rewrite."]);
    let sent = hub.messages().len();

    update(&mut b, &hub, 2);
    b.sync().await;
    assert_eq!(contents(&b), ["Rewrite."]);
    assert_eq!(
        b.texts("SELECT state FROM project_removal_tombstones ORDER BY state"),
        ["applied", "kept"]
    );
    assert_eq!(b.value::<i64>("SELECT count(*) FROM replica_rejects"), 0);
    b.sync().await;
    assert_eq!(
        hub.messages().len(),
        sent,
        "A already read the rewrite, which came after the removal"
    );
}

#[tokio::test]
async fn project_removal_also_takes_a_copy_read_only_after_it() {
    use crate::replica::unread_tests::{update, EarlierBuild};

    let hub = InMemoryHub::new();
    let (a, mut b) = (Computer::new(&hub, 1), Computer::new(&hub, 2));
    let local = memory(&a, PROJECT, "Reviewed original.");
    a.sync().await;
    EarlierBuild::runs(
        &mut b,
        &hub,
        2,
        EarlierBuild::without_the_level_of("Reviewed original."),
    );
    b.sync().await;
    assert!(contents(&b).is_empty());
    issue(&a, local, &[box_of(1), box_of(2)]);
    a.sync().await;
    b.sync().await;

    update(&mut b, &hub, 2);
    b.sync().await;
    assert!(contents(&b).is_empty());
    assert_eq!(b.value::<i64>("SELECT count(*) FROM replica_rejects"), 0);
}
