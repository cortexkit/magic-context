//! Sharing held because Entorhinal's fleet join history cannot be read: the
//! health headline says so, and the module records the observation for
//! the offline doctor without making it an input to anything.

use std::sync::{Arc, Mutex};

use super::hub::InMemoryHub;
use super::join_status::JoinStatus;
use super::join_tests::{done, drain, with_reader, JoinReader, Replies, HUB, OLD};
use super::test_support::{memory, Computer};
use crate::legacy_projects::joins;

fn reader(replies: Replies) -> Arc<JoinReader> {
    Arc::new(JoinReader(Mutex::new(replies)))
}

fn unreadable() -> Replies {
    (Some(JoinStatus::Inactive), None)
}

fn recorded_since(computer: &Computer) -> Option<i64> {
    computer
        .db
        .with_connection(|conn| super::sharing::join_history_unreadable_since(conn))
        .unwrap()
}

#[tokio::test]
async fn fleet_join_unreadable_history_is_recorded_only_for_the_doctor() {
    let hub = InMemoryHub::new();
    let a = Computer::new(&hub, 1);
    memory(&a, OLD, "Waits while the history is unreadable");
    let replies = reader(unreadable());
    let gate = with_reader(&a, replies.clone());
    assert!(!gate.may_use_stream(Some(HUB)).await);
    let since = recorded_since(&a).expect("recorded when first observed");
    // Observed again: the first time stays.
    assert!(!gate.may_use_stream(Some(HUB)).await);
    assert_eq!(recorded_since(&a), Some(since));

    // A join does not move it, and nothing sends it.
    joins::apply(&a.db, &done()).unwrap();
    assert_eq!(recorded_since(&a), Some(since));
    assert!(crate::agent_data::moved::table("schema_migrations_meta").is_none());

    // The next readable answer deletes it.
    *replies.0.lock().unwrap() = (
        Some(super::join_tests::status_for(&done())),
        Some(vec![done()]),
    );
    assert!(gate.may_use_stream(Some(HUB)).await);
    assert_eq!(recorded_since(&a), None);
    drain(&a, &gate).await;
    assert!(hub
        .messages()
        .iter()
        .all(|message| message.subject.starts_with("ck.fleet.memory.")));

    // Admission reads the history live: a stale record holds nothing.
    a.db.with_connection(|conn| super::sharing::record_join_history_unreadable(conn, true, 1))
        .unwrap();
    let fresh = with_reader(
        &a,
        reader((
            Some(super::join_tests::status_for(&done())),
            Some(vec![done()]),
        )),
    );
    assert!(fresh.may_use_stream(Some(HUB)).await);
    assert_eq!(recorded_since(&a), None);
}

#[cfg(feature = "memory-replica")]
mod health {
    use super::*;
    use crate::replica::sharing::State;

    fn readable() -> Replies {
        (Some(JoinStatus::Inactive), Some(vec![]))
    }

    fn metrics(computer: &Computer, gate: super::super::hub_gate::HubGate) -> serde_json::Value {
        let replica = super::super::health::Health::new(Arc::new(gate));
        replica.refresh(&computer.db);
        crate::health::Health {
            context_found_version: Some(i64::from(crate::context_db::SCHEMA_VERSION)),
            sessions_found_version: Some(crate::store::SCHEMA_VERSION),
            session_count: 0,
            refused_reads: None,
            dreamer_enabled: false,
            bus_connected: true,
            bus_unreachable: false,
            sharing: State::On,
            settings_source: crate::config::SettingsSource::Unmanaged,
            join_history_conflict: None,
            replica: Some(Arc::new(replica)),
        }
        .report()
        .metrics
        .unwrap()
    }

    #[tokio::test]
    async fn fleet_join_unreadable_history_says_sharing_is_held_in_the_health_headline() {
        let a = Computer::new(&InMemoryHub::new(), 1);
        memory(&a, OLD, "Waits while the history is unreadable");
        let gate = with_reader(&a, reader(unreadable()));
        assert!(!gate.may_use_stream(Some(HUB)).await);
        let metrics = metrics(&a, gate);
        assert_eq!(
            metrics["memory_sharing"],
            "memory sharing is held because the fleet join history cannot be read; 1 change waiting to be shared"
        );
        assert_eq!(metrics["replica_hub_join_holds"], 1);
    }

    #[tokio::test]
    async fn fleet_join_readable_history_leaves_the_healthy_report_byte_for_byte() {
        let a = Computer::new(&InMemoryHub::new(), 1);
        memory(&a, OLD, "Sent normally");
        let joined = with_reader(&a, reader(readable()));
        assert!(joined.may_use_stream(Some(HUB)).await);
        let plain =
            super::super::hub_gate::HubGate::new(Arc::new(super::super::join_tests::Installed));
        assert!(plain.may_use_stream(Some(HUB)).await);
        let joined = metrics(&a, joined);
        assert_eq!(joined["memory_sharing"], "memory sharing is on");
        assert_eq!(
            serde_json::to_string(&joined).unwrap(),
            serde_json::to_string(&metrics(&a, plain)).unwrap()
        );
    }
}
