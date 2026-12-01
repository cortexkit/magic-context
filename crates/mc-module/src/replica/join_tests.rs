use std::sync::{Arc, Mutex};

use async_trait::async_trait;

use super::hub::InMemoryHub;
use super::hub_gate::{HubGate, HubStatus, MoveStatus};
use super::join_status::{FinishedJoin, IdChange, JoinStatus, JoinStatusReader, Kind};
use super::test_support::{memory, Computer, TestSealer, KEY};
use super::wire;
use crate::legacy_projects::joins;

const OLD: &str = "pj-0000000000000001";
const NEW: &str = "pj-0000000000000002";
const OTHER: &str = "pj-0000000000000003";
const HUB: &str = "new-hub";

fn done() -> FinishedJoin {
    FinishedJoin {
        hub_id: HUB.into(),
        done_at_ms: 99,
        id_changes: vec![IdChange {
            kind: Kind::Project,
            old_id: OLD.into(),
            new_id: NEW.into(),
        }],
    }
}

struct Installed;

#[async_trait]
impl MoveStatus for Installed {
    async fn read(&self) -> Option<HubStatus> {
        Some(HubStatus {
            state: "installed".into(),
            installed_hub_id: Some(HUB.into()),
        })
    }
}

struct JoinReader(Mutex<Option<JoinStatus>>);

#[async_trait]
impl JoinStatusReader for JoinReader {
    async fn read(&self) -> Option<JoinStatus> {
        self.0.lock().unwrap().clone()
    }
}

fn for_status(computer: &Computer, status: Option<JoinStatus>) -> HubGate {
    HubGate::with_join(
        Arc::new(Installed),
        Arc::new(JoinReader(Mutex::new(status))),
        Arc::clone(&computer.db),
    )
}

fn gate(computer: &Computer) -> HubGate {
    for_status(computer, Some(JoinStatus::Done(done())))
}

fn owns(computer: &Computer, owner: &str) -> i64 {
    computer.value(&format!(
        "SELECT count(*) FROM memories WHERE owner_id = '{owner}'"
    ))
}

fn old_outbox(computer: &Computer) -> i64 {
    computer.value(&format!("SELECT count(*) FROM replica_outbox
        WHERE owner = '{OLD}' OR CASE WHEN json_valid(frozen) THEN json_extract(frozen, '$.project_id') END = '{OLD}'"))
}

async fn drain(computer: &Computer, gate: &HubGate) {
    for _ in 0..50 {
        if computer.replica.round(gate, Some(HUB)).await.unwrap() == Some(0) {
            return;
        }
    }
    panic!("the admitted replica did not drain");
}

#[tokio::test]
async fn fleet_join_holds_before_and_between_batches_and_after_a_restart_until_commit() {
    let hub = InMemoryHub::new();
    let a = Computer::new(&hub, 1);
    let hold = Arc::new(gate(&a));
    memory(&a, OLD, "First row");
    memory(&a, OLD, "Second row");

    assert_eq!(a.replica.round(&hold, Some(HUB)).await.unwrap(), None);
    #[cfg(feature = "memory-replica")]
    {
        let health = super::health::Health::new(Arc::clone(&hold));
        assert_eq!(health.join_hold_count(), 1);
        assert!(health.hub_hold_age().is_none());
    }
    assert!(joins::apply_one_batch(&a.db, &done(), 1).unwrap());
    assert_eq!((owns(&a, OLD), owns(&a, NEW)), (1, 1));
    assert_eq!(a.replica.round(&hold, Some(HUB)).await.unwrap(), None);
    assert!(hub.messages().is_empty());

    let on_disk = a.copy();
    drop(a);
    let restarted = Computer::open(&hub, 1, on_disk);
    assert_eq!(
        restarted
            .replica
            .round(&gate(&restarted), Some(HUB))
            .await
            .unwrap(),
        None
    );
    joins::apply(&restarted.db, &done()).unwrap();
    let opened = gate(&restarted);
    drain(&restarted, &opened).await;
    assert_eq!((owns(&restarted, OLD), owns(&restarted, NEW)), (0, 2));
    assert_eq!(old_outbox(&restarted), 0);
    assert_eq!(hub.messages().len(), 2);
    assert!(hub
        .messages()
        .iter()
        .all(|message| message.subject == wire::subject("memory", Some("project"), NEW).unwrap()));
    #[cfg(feature = "memory-replica")]
    assert_eq!(
        super::health::Health::new(Arc::new(opened)).join_hold_count(),
        0
    );
}

#[tokio::test]
async fn fleet_join_unknown_holds_but_inactive_and_another_hub_do_not() {
    let hub = InMemoryHub::new();
    let a = Computer::new(&hub, 1);
    assert!(!for_status(&a, None).may_use_stream(Some(HUB)).await);
    assert!(
        for_status(&a, Some(JoinStatus::Inactive))
            .may_use_stream(Some(HUB))
            .await
    );
    let mut other = done();
    other.hub_id = "other hub".into();
    assert!(
        for_status(&a, Some(JoinStatus::Done(other)))
            .may_use_stream(Some(HUB))
            .await
    );
}

#[tokio::test]
async fn fleet_join_moves_waiting_frozen_and_sent_rows_and_replaces_tombstones_on_reset() {
    let old_hub = InMemoryHub::named("previous fleet");
    let old_machine = Computer::new(&old_hub, 1);
    let sent = memory(&old_machine, OLD, "sent before deletion");
    let updated = memory(&old_machine, OLD, "sent before editing");
    old_machine.sync().await;
    let sent_global =
        old_machine.value::<String>(&format!("SELECT global_id FROM memories WHERE id = {sent}"));
    let old_message_id = old_hub.messages()[0].message_id.clone();
    old_machine.execute(&format!(
        "UPDATE memories SET importance = 73 WHERE id = {updated}"
    ));
    old_hub.lose_next_acks(1);
    assert!(old_machine.replica.publish().await.is_err());
    assert_eq!(old_outbox(&old_machine), 1);

    old_machine.execute(&format!(
        "INSERT INTO memory_observations (content, session_id, project_id, agent_id, created_at)
        VALUES ('observation','ses','{OLD}','agent-historical', 1)"
    ));
    old_hub.refuse_next(1);
    assert!(old_machine.replica.publish().await.is_err());

    old_machine.execute(&format!("DELETE FROM memories WHERE id = {sent}"));
    let never = memory(&old_machine, OLD, "never sent");
    let never_global = format!("{}.m{never}", old_machine.store_id());
    old_machine.execute(&format!("UPDATE memories SET global_id = '{never_global}' WHERE id = {never}; DELETE FROM memories WHERE id = {never}"));
    memory(&old_machine, OLD, "waiting and unfrozen");
    assert_eq!(
        old_outbox(&old_machine),
        4,
        "frozen live update, deletes, and observation each start with the old project"
    );
    assert_eq!(
        old_machine.value::<i64>(
            "SELECT count(*) FROM replica_outbox WHERE state = 'pending' AND frozen IS NULL"
        ),
        1
    );

    let new_hub = InMemoryHub::named("new fleet");
    let a = Computer::open(&new_hub, 1, old_machine.copy());
    let b = Computer::new(&new_hub, 2);
    let gate = gate(&a);
    assert_eq!(a.replica.round(&gate, Some(HUB)).await.unwrap(), None);
    assert!(new_hub.messages().is_empty());

    joins::apply(&a.db, &done()).unwrap();
    assert_eq!(old_outbox(&a), 0);
    assert_eq!(a.value::<String>(&format!("SELECT owner FROM replica_outbox WHERE change = 'delete' AND global_id = '{sent_global}'")), NEW);
    assert_eq!(
        a.value::<i64>(&format!(
            "SELECT count(*) FROM replica_outbox WHERE global_id = '{never_global}'"
        )),
        0
    );
    drain(&a, &gate).await;
    assert_eq!(old_outbox(&a), 0);
    b.sync().await;
    assert_eq!(b.live(), ["sent before editing", "waiting and unfrozen"]);
    assert_eq!(b.value::<i64>("SELECT count(*) FROM replica_rejects"), 0);
    assert_eq!(b.value::<i64>(&format!("SELECT count(*) FROM replica_ids WHERE global_id = '{sent_global}' AND deleted_at IS NOT NULL")), 1);
    assert_eq!(
        b.value::<i64>(&format!(
            "SELECT count(*) FROM replica_ids WHERE global_id = '{never_global}'"
        )),
        0
    );
    assert_eq!(
        b.value::<String>("SELECT project_id || ':' || agent_id FROM memory_observations"),
        format!("{NEW}:agent-historical")
    );
    let messages = new_hub.messages();
    assert!(messages
        .iter()
        .all(|message| !message.subject.contains(OLD)));
    let deletes: Vec<_> = messages
        .iter()
        .filter(|message| {
            message
                .message_id
                .as_deref()
                .is_some_and(|id| id.starts_with(&sent_global))
        })
        .collect();
    assert_eq!(deletes.len(), 1);
    assert_eq!(
        deletes[0].subject,
        wire::subject("memory", Some("project"), NEW).unwrap()
    );
    assert_ne!(deletes[0].message_id, old_message_id);
}

#[tokio::test]
async fn fleet_join_never_sent_delete_reconciles_its_derived_survivor() {
    for apply_join in [false, true] {
        let hub = InMemoryHub::new();
        let a = Computer::new(&hub, 1);
        a.replica.join().await.unwrap();
        let global = format!("{}.m9", a.store_id());
        a.execute(&format!(
            "INSERT INTO replica_applying(applying) VALUES (1);
             INSERT INTO memories (id, level, owner_id, category, origin_category, content, normalized_hash,
                                    status, first_seen_at, created_at, updated_at, last_seen_at)
               VALUES (10, 'project', '{OLD}', 'swe:naming', 'NAMING', 'the fact must not stay archived',
                        'fact-hash', 'archived', 1, 1, 1, 1);
             DELETE FROM replica_applying;
             INSERT INTO replica_derived(local_id, survivor, status) VALUES (10, 9, 'active');
             INSERT INTO replica_outbox(kind, local_id, revision, base_revision, change, created_at,
                                        global_id, level, owner, actor, frozen)
               VALUES ('memory', 9, 2, 1, 'delete', 1, '{global}', 'project', '{OLD}', 'ck-mc', 'null');"
        ));
        assert!(a.live().is_empty());
        if apply_join {
            joins::apply(&a.db, &done()).unwrap();
        } else {
            a.replica.publish().await.unwrap();
        }
        assert_eq!(
            a.live(),
            ["the fact must not stay archived"],
            "join: {apply_join}"
        );
        assert_eq!(a.value::<i64>("SELECT count(*) FROM replica_derived"), 0);
        assert_eq!(
            a.value::<i64>("SELECT count(*) FROM replica_outbox WHERE change = 'delete'"),
            0
        );
        assert!(hub.messages().is_empty());
    }
}

#[tokio::test]
async fn fleet_join_rolls_back_replacement_and_retirement_together() {
    let hub = InMemoryHub::new();
    let a = Computer::new(&hub, 1);
    memory(&a, OLD, "frozen before join");
    a.replica.join().await.unwrap();
    hub.refuse_next(1);
    assert!(a.replica.publish().await.is_err());
    let before =
        a.texts("SELECT json_array(id, revision, owner, frozen) FROM replica_outbox ORDER BY id");
    // The coordinator update runs after capture and retirement in the same
    // move batch. Abort here even if neither outbox write ran.
    a.execute(&format!(
        "INSERT INTO git_sweep_coordinator(project_path) VALUES ('{NEW}');
         CREATE TRIGGER stop_join BEFORE UPDATE ON git_sweep_coordinator WHEN NEW.project_path = '{NEW}'
         BEGIN SELECT RAISE(ABORT, 'crash after moving the memory'); END"
    ));
    let error = joins::apply_one_batch(&a.db, &done(), 1).unwrap_err();
    assert!(error.to_string().contains("crash after moving"));
    assert_eq!(owns(&a, OLD), 1);
    assert_eq!(
        a.texts("SELECT json_array(id, revision, owner, frozen) FROM replica_outbox ORDER BY id"),
        before
    );
    assert_eq!(a.replica.round(&gate(&a), Some(HUB)).await.unwrap(), None);
    a.execute("DROP TRIGGER stop_join");
    assert!(joins::apply_one_batch(&a.db, &done(), 1).unwrap());
    assert_eq!(owns(&a, NEW), 1);
    assert_eq!(
        old_outbox(&a),
        0,
        "the committed batch must leave no old snapshot beside its replacement"
    );
    assert_eq!(
        a.value::<i64>("SELECT count(*) FROM replica_outbox WHERE state = 'pending'"),
        1
    );
    joins::apply(&a.db, &done()).unwrap();
}

#[tokio::test]
async fn fleet_join_replaces_a_frozen_snapshot_even_when_the_local_row_already_moved() {
    let hub = InMemoryHub::new();
    let a = Computer::new(&hub, 1);
    memory(&a, OLD, "The old snapshot was already claimed");
    a.replica.join().await.unwrap();
    hub.refuse_next(1);
    assert!(a.replica.publish().await.is_err());
    let revision: i64 = a.value("SELECT revision FROM replica_outbox");
    a.execute(&format!(
        "INSERT INTO replica_applying(applying) VALUES (1);
        UPDATE memories SET owner_id = '{NEW}'; DELETE FROM replica_applying"
    ));
    assert_eq!(old_outbox(&a), 1);

    joins::apply(&a.db, &done()).unwrap();
    assert_eq!(old_outbox(&a), 0);
    assert!(a.value::<i64>("SELECT revision FROM replica_outbox") > revision);
    assert_eq!(a.value::<String>("SELECT owner FROM replica_outbox"), NEW);
    drain(&a, &gate(&a)).await;
    assert_eq!(hub.messages().len(), 1);
    assert_eq!(
        hub.messages()[0].subject,
        wire::subject("memory", Some("project"), NEW).unwrap()
    );
}

#[tokio::test]
async fn fleet_join_write_between_settle_scan_and_marker_waits_for_the_next_round() {
    let old_hub = InMemoryHub::named("previous stream");
    let old = Computer::new(&old_hub, 1);
    old.sync().await;
    let dir = old.copy();
    let writer = rusqlite::Connection::open(dir.path().join("context.db")).unwrap();
    let new_hub = InMemoryHub::named("new stream");
    let a = Computer::open(&new_hub, 1, dir);
    let gate = gate(&a);
    assert!(!gate.may_use_stream(Some(HUB)).await);

    joins::apply_with(&a.db, &done(), || {
        assert!(!joins::applied(&writer, &done()).unwrap());
        writer.execute(
            "INSERT INTO memories (level, owner_id, category, origin_category, content, normalized_hash,
                                    first_seen_at, created_at, updated_at, last_seen_at)
             VALUES ('project', ?1, 'swe:naming', 'NAMING', 'Written in the marker gap', ?2, 1, 1, 1, 1)",
            rusqlite::params![OLD, crate::memory_writes::normalized_hash("Written in the marker gap")],
        ).unwrap();
    }).unwrap();
    assert!(joins::applied(&writer, &done()).unwrap());
    assert_eq!(owns(&a, OLD), 1);
    assert!(gate.may_use_stream(Some(HUB)).await);
    drain(&a, &gate).await;
    assert!(new_hub.messages().is_empty());

    joins::apply(&a.db, &done()).unwrap();
    drain(&a, &gate).await;
    assert_eq!(owns(&a, OLD), 0);
    assert_eq!(owns(&a, NEW), 1);
    assert_eq!(new_hub.messages().len(), 1);
    assert_eq!(
        new_hub.messages()[0].subject,
        wire::subject("memory", Some("project"), NEW).unwrap()
    );
}

#[tokio::test]
async fn fleet_join_late_old_rows_do_not_starve_other_owners_or_get_queued_by_reset() {
    let old_hub = InMemoryHub::named("first stream");
    let old_machine = Computer::new(&old_hub, 1);
    old_machine.sync().await;
    joins::apply(&old_machine.db, &done()).unwrap();
    for index in 0..=super::BATCH {
        memory(&old_machine, OLD, &format!("late memory {index}"));
    }
    // A row with a global id is otherwise eagerly frozen by the reset.
    let late = old_machine.value::<i64>("SELECT MIN(id) FROM memories");
    let global = format!("{}.m{late}", old_machine.store_id());
    old_machine.execute(&format!(
        "UPDATE memories SET global_id = '{global}' WHERE id = {late}"
    ));
    memory(&old_machine, OTHER, "this owner flows through");

    let new_hub = InMemoryHub::named("second stream");
    let a = Computer::open(&new_hub, 1, old_machine.copy());
    drain(&a, &gate(&a)).await;
    assert_eq!(new_hub.messages().len(), 1);
    assert_eq!(
        new_hub.messages()[0].subject,
        wire::subject("memory", Some("project"), OTHER).unwrap()
    );
    assert_eq!(old_outbox(&a), 0, "reset must not freeze old ownership");
    assert_eq!(owns(&a, OLD), (super::BATCH + 1) as i64);
    joins::apply(&a.db, &done()).unwrap();
    drain(&a, &gate(&a)).await;
    assert_eq!(owns(&a, OLD), 0);
    assert_eq!(new_hub.messages().len(), super::BATCH + 2);
    assert!(new_hub
        .messages()
        .iter()
        .all(|message| !message.subject.contains(OLD)));
}

#[tokio::test]
async fn fleet_join_registry_change_during_seal_cannot_send_a_stale_claim() {
    join_during_seal(false, true).await;
}

#[tokio::test]
async fn fleet_join_unnotified_application_during_seal_cannot_send_a_stale_claim() {
    join_during_seal(false, false).await;
}

#[tokio::test]
async fn fleet_join_a_replaced_tombstone_during_seal_cannot_reuse_its_old_identity() {
    join_during_seal(true, false).await;
}

async fn join_during_seal(delete: bool, notify: bool) {
    use super::seal::{OpenInput, Opened, SealError, SealInput, Sealed, Sealer};

    struct OnSeal {
        sealer: Arc<TestSealer>,
        hook: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    }

    #[async_trait]
    impl Sealer for OnSeal {
        async fn seal_batch(&self, items: &[SealInput]) -> Result<Vec<Sealed>, SealError> {
            let hook = self.hook.lock().unwrap().take();
            if let Some(hook) = hook {
                hook();
            }
            self.sealer.seal_batch(items).await
        }

        async fn open_batch(&self, items: &[OpenInput]) -> Result<Vec<Opened>, SealError> {
            self.sealer.open_batch(items).await
        }
    }

    let hub = InMemoryHub::new();
    let a = Computer::new(&hub, 1);
    let reader = Arc::new(JoinReader(Mutex::new(Some(JoinStatus::Inactive))));
    let gate = Arc::new(HubGate::with_join(
        Arc::new(Installed),
        reader.clone(),
        a.db.clone(),
    ));
    memory(&a, OLD, "The old claim has already been frozen");
    if delete {
        drain(&a, &gate).await;
        assert_eq!(hub.messages().len(), 1);
        a.execute("DELETE FROM memories");
    }
    let delete_id =
        delete.then(|| a.value::<i64>("SELECT id FROM replica_outbox WHERE change = 'delete'"));
    let before = hub.messages().len();
    let sealer = Arc::new(OnSeal {
        sealer: TestSealer::new(KEY, 1),
        hook: Mutex::new(Some(Box::new({
            let db = a.db.clone();
            let gate = gate.clone();
            let sender = a.store_id();
            move || {
                joins::apply(&db, &done()).unwrap();
                if delete {
                    // Even if the replacement has been claimed again, the
                    // stale envelope was sealed for the earlier revision.
                    db.with_connection(|conn| conn.execute(
                        "UPDATE replica_outbox SET state = 'sending', sender = ?1 WHERE change = 'delete'",
                        [&sender],
                    )).unwrap();
                }
                *reader.0.lock().unwrap() = Some(JoinStatus::Done(done()));
                if notify {
                    gate.registry_changed();
                }
            }
        }))),
    });
    let replica = super::Replica::new(
        a.db.clone(),
        hub.clone(),
        sealer,
        super::test_support::box_of(1),
    );
    assert_eq!(replica.round(&gate, Some(HUB)).await.unwrap(), Some(0));
    assert_eq!(hub.messages().len(), before);
    if let Some(id) = delete_id {
        assert_eq!(
            a.value::<i64>("SELECT id FROM replica_outbox WHERE change = 'delete'"),
            id
        );
    }
    assert_eq!(replica.round(&gate, Some(HUB)).await.unwrap(), Some(1));
    assert_eq!(
        hub.messages()[before].subject,
        wire::subject("memory", Some("project"), NEW).unwrap()
    );
}

#[tokio::test]
async fn fleet_join_same_fact_converges_on_the_fleet_and_the_joiner() {
    let hub = InMemoryHub::new();
    let a = Computer::new(&hub, 1);
    let b = Computer::new(&hub, 2);
    memory(&a, OLD, "Both computers keep this fact");
    memory(&a, OLD, "Keep the joiner's distinct fact as well");
    memory(&b, NEW, "Both computers keep this fact");
    b.sync().await;
    joins::apply(&a.db, &done()).unwrap();
    drain(&a, &gate(&a)).await;
    b.sync().await;
    for computer in [&a, &b] {
        assert_eq!(
            computer.live(),
            [
                "Both computers keep this fact",
                "Keep the joiner's distinct fact as well"
            ]
        );
        assert_eq!(owns(computer, NEW), 3);
        assert_eq!(owns(computer, OLD), 0);
        assert_eq!(computer.value::<i64>("SELECT count(*) FROM memories WHERE status = 'archived' AND superseded_by_memory_id IS NOT NULL"), 1);
    }
}

#[tokio::test]
async fn fleet_join_inactive_is_differentially_identical_to_the_original_gate() {
    let first = InMemoryHub::named("prior stream");
    let original = Computer::new(&first, 1);
    let kept = memory(&original, OTHER, "stay live");
    let deleted = memory(&original, OTHER, "will be deleted");
    original.sync().await;
    original.execute(&format!("UPDATE memories SET importance = 65 WHERE id = {kept};
        UPDATE memories SET importance = 66 WHERE id = {kept}; DELETE FROM memories WHERE id = {deleted}"));

    let hubs = [
        InMemoryHub::named("recreated"),
        InMemoryHub::named("recreated"),
    ];
    let a = Computer::open(&hubs[0], 1, original.copy());
    let b = Computer::open(&hubs[1], 1, original.copy());
    let original_gate = HubGate::new(Arc::new(Installed));
    let inactive = for_status(&b, Some(JoinStatus::Inactive));
    for (hub, machine, gate) in [(&hubs[0], &a, &original_gate), (&hubs[1], &b, &inactive)] {
        hub.refuse_next(1);
        assert!(machine.replica.round(gate, Some(HUB)).await.is_err());
    }
    // Both resets independently choose a new sender id. Everything else,
    // including the frozen JSON bytes, should agree exactly.
    let outbox = "SELECT json_array(kind, local_id, global_id, revision, base_revision,
        change, state, level, owner, actor, epoch, frozen) FROM replica_outbox ORDER BY id";
    assert_eq!(a.texts(outbox), b.texts(outbox));
    assert_eq!(
        a.value::<i64>("SELECT count(*) FROM replica_outbox WHERE state = 'sending'"),
        2
    );
    drain(&a, &original_gate).await;
    drain(&b, &inactive).await;
    let records = |hub: &InMemoryHub| {
        hub.messages()
            .into_iter()
            .map(|message| {
                (
                    message.subject,
                    message
                        .message_id
                        .unwrap()
                        .split('/')
                        .next()
                        .unwrap()
                        .to_owned(),
                )
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(records(&hubs[0]), records(&hubs[1]));
    assert_eq!(records(&hubs[0]).len(), 2);
}

#[tokio::test]
#[ignore = "synthetic timed move; run explicitly"]
async fn fleet_join_measure_synthetic_store() {
    let hub = InMemoryHub::new();
    let a = Computer::new(&hub, 1);
    a.execute(&format!("
        WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i < 5000)
        INSERT INTO memories (level, owner_id, category, origin_category, content, normalized_hash,
            first_seen_at, created_at, updated_at, last_seen_at)
        SELECT 'project', '{OLD}', 'swe:naming', 'NAMING', 'Memory ' || i, 'synthetic-' || i, 1, 1, 1, 1 FROM n;
        WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i < 500)
        INSERT INTO session_projects(session_id, harness, project_path, updated_at)
        SELECT 'session-' || i, 'opencode', '{OLD}', 1 FROM n;
        INSERT INTO compartments(session_id, sequence, start_message, end_message, title, content, created_at)
        SELECT session_id, 1, 1, 10, 'First summary', 'Earlier work', 1 FROM session_projects
        UNION ALL SELECT session_id, 2, 11, 20, 'Second summary', 'Later work', 2 FROM session_projects;
        INSERT INTO notes(type, content, session_id, project_path, created_at, updated_at)
        SELECT 'session', 'Note', session_id, project_path, 1, 1 FROM session_projects;
        INSERT INTO memory_observations(content, session_id, project_id, created_at)
        SELECT 'Observation', session_id, project_path, 1 FROM session_projects ORDER BY session_id LIMIT 100;
    "));
    let gate = gate(&a);
    assert!(!gate.may_use_stream(Some(HUB)).await);
    let before = a.value::<i64>("SELECT count(*) FROM identity_merge_log");
    let held = std::time::Instant::now();
    let movement = joins::apply(&a.db, &done()).unwrap();
    assert!(gate.may_use_stream(Some(HUB)).await);
    let held = held.elapsed();
    assert_eq!((owns(&a, OLD), owns(&a, NEW)), (0, 5000));
    assert_eq!(
        a.value::<i64>(
            "SELECT count(*) FROM replica_outbox WHERE kind = 'observation' AND state = 'pending'"
        ),
        100
    );
    assert_eq!(a.value::<i64>(&format!("SELECT count(*) FROM compartments c JOIN session_projects p USING(session_id) WHERE p.project_path = '{NEW}'")), 1000);
    let logs = a.value::<i64>("SELECT count(*) FROM identity_merge_log") - before;
    let memory_logs =
        a.value::<i64>("SELECT count(*) FROM identity_merge_log WHERE table_name = 'memories'");
    println!("measurement: 5000 memories, 500 sessions, 1000 summaries, 500 notes, 100 observation sends; {logs} merge-log rows ({memory_logs} memory); {movement:?}; sharing held {held:?}");
}
