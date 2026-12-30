use super::{outcome, Health, HealthStatus, Reason};
use crate::config::SettingsSource;
use crate::replica::join_history::{Divergence, Form};
use crate::replica::sharing::State;
use sha2::{Digest, Sha256};
use subc_control::{ClientControlRequest, ClientControlResponse, SupervisorHealthStatus};

fn reasons_by_priority() -> [Reason; 14] {
    [
        Reason::ContextDb,
        Reason::SessionsDb,
        Reason::JoinHistory(17),
        Reason::ReplicaStore("{operator detail}".to_owned()),
        Reason::BusUnreachable,
        Reason::EpochHold(73),
        Reason::HubHold,
        Reason::HubSpaceFull,
        Reason::ReplicaFailure {
            kind: "round",
            error: "{operator detail}".to_owned(),
            age_seconds: 3601,
        },
        Reason::DefaultSettings,
        Reason::SnapshotStale,
        Reason::SnapshotUnavailable("replica health snapshot unavailable"),
        Reason::HubSpaceNearLimit(96),
        Reason::HubSpaceWarning(78),
    ]
}

#[test]
fn every_health_summary_follows_supervisor_rules() {
    use crate::damaged_store::{summary, Damage, StoreFile};
    let damaged = [StoreFile::Context, StoreFile::Sessions].map(|store| {
        let code = rusqlite::ffi::SQLITE_NOTADB;
        (format!("{store:?}"), summary(Damage { store, code }).into())
    });
    let texts = reasons_by_priority()
        .into_iter()
        .map(|reason| (format!("{reason:?}"), reason.summary().into_owned()))
        .chain(damaged);
    for (reason, text) in texts {
        // The daemon drops the whole sentence when it breaks a rule. It allows
        // a full stop behind the command.
        let text = text
            .strip_suffix("`.")
            .map_or(text.clone(), |text| format!("{text}`"));
        assert!(
            !text.is_empty() && text.chars().count() <= 200,
            "{reason:?}: {text:?}"
        );
        assert!(
            !text
                .chars()
                .any(|c| c.is_control() || matches!(c, '{' | '[' | '\u{2028}' | '\u{2029}')),
            "{reason:?}: {text:?}"
        );
        match text.split('`').collect::<Vec<_>>().as_slice() {
            [_] => {}
            [sentence, command, ""] => {
                assert!(sentence.ends_with(' '), "{reason:?}: {text:?}");
                assert!(
                    command
                        .strip_prefix("ck ")
                        .is_some_and(|args| !args.trim().is_empty()),
                    "{reason:?}: {text:?}"
                );
            }
            _ => panic!("{reason:?}: expected at most one final ck command in {text:?}"),
        }
    }
}

#[test]
fn degraded_health_reports_pick_the_highest_priority_reason() {
    // Reason::summary is exhaustive: a new degradation reason must name its
    // sentence even if no test can reach the system failure that emits it.
    let reasons = reasons_by_priority();
    for (i, reason) in reasons.iter().enumerate() {
        let (status, _, summary) = outcome(std::slice::from_ref(reason));
        assert_eq!(status, HealthStatus::Degraded);
        assert_eq!(summary.as_deref(), Some(reason.summary().as_ref()));
        for lower in &reasons[i + 1..] {
            let (status, detail, summary) = outcome(&[lower.clone(), reason.clone()]);
            assert_eq!(status, HealthStatus::Degraded);
            assert_eq!(summary.as_deref(), Some(reason.summary().as_ref()));
            assert_eq!(detail, Some(format!("{lower}; {reason}")));
        }
    }

    let healthy = || Health {
        context_found_version: Some(i64::from(crate::context_db::SCHEMA_VERSION)),
        sessions_found_version: Some(crate::store::SCHEMA_VERSION),
        session_count: 0,
        refused_reads: None,
        dreamer_enabled: false,
        bus_connected: false,
        bus_unreachable: false,
        sharing: State::Disabled,
        settings_source: SettingsSource::Unmanaged,
        join_history_conflict: None,
        #[cfg(feature = "memory-replica")]
        replica: None,
    };
    for sharing in [
        State::Disabled,
        State::NotSetUp,
        State::Unreachable,
        State::Moving,
        State::On,
    ] {
        let report = Health {
            sharing,
            ..healthy()
        }
        .report();
        assert_eq!(report.status, HealthStatus::Ok);
        assert_eq!(report.summary, None);
        let metrics = report.metrics.as_ref().unwrap();
        assert!(metrics.get("context_db_found_version").is_none());
        assert!(metrics.get("sessions_db_found_version").is_none());
        assert!(serde_json::to_value(report)
            .unwrap()
            .get("summary")
            .is_none());
    }

    let context = crate::context_db::SCHEMA_VERSION;
    let sessions = crate::store::SCHEMA_VERSION;
    let ahead = Health {
        context_found_version: Some(i64::from(context) + 1),
        sessions_found_version: Some(sessions + 1),
        ..healthy()
    }
    .report();
    assert_eq!(ahead.status, HealthStatus::Ok);
    let metrics = ahead.metrics.unwrap();
    assert_eq!(metrics["context_db_schema_version"], context);
    assert_eq!(metrics["sessions_db_schema_version"], sessions);
    assert_eq!(metrics["context_db_found_version"], context + 1);
    assert_eq!(metrics["sessions_db_found_version"], sessions + 1);

    let report = Health {
        bus_unreachable: true,
        join_history_conflict: Some(Divergence {
            seq: 17,
            form: Form::Missing,
        }),
        ..healthy()
    }
    .report();
    assert_eq!(report.status, HealthStatus::Degraded);
    assert_eq!(
        report.detail.as_deref(),
        Some("bus_unreachable; fleet join history disagrees at sequence 17")
    );
    assert_eq!(report.summary.as_deref(), Some("Memory sharing is paused: the joined computers recorded here don't match those in Fonsos and Projects. `ck doctor`"));
}

#[test]
fn published_supervisor_health_examples_decode_module_summaries() {
    const HEALTH: &str = include_str!("../testdata/supervisor-health-v1/health-summary.jsonl");
    const PROBE: &str = include_str!("../testdata/supervisor-health-v1/probe-summary.jsonl");
    const SUMS: &str = include_str!("../testdata/supervisor-health-v1/SHA256SUMS");
    const SUMMARY: &str = "Replies are slow while the queue drains. Run `ck health bluebird`.";
    const DETAIL: &str = "queue_depth 12; workers 2";

    let inputs = [
        ("health-summary.jsonl", HEALTH),
        ("probe-summary.jsonl", PROBE),
    ];
    assert_eq!(SUMS.lines().count(), inputs.len());
    for ((name, sample), pin) in inputs.into_iter().zip(SUMS.lines()) {
        assert_eq!(
            format!("{:x}  {name}", Sha256::digest(sample.as_bytes())),
            pin
        );
        let mut lines = sample.lines();
        let request: ClientControlRequest = serde_json::from_str(lines.next().unwrap()).unwrap();
        let reply: ClientControlResponse = serde_json::from_str(lines.next().unwrap()).unwrap();
        assert_eq!(lines.next(), None);
        match (request, &reply) {
            (
                ClientControlRequest::SupervisorHealth { .. },
                ClientControlResponse::SupervisorHealth { modules, .. },
            ) => {
                let [degraded, healthy] = modules.as_slice() else {
                    panic!("expected two modules")
                };
                assert_eq!(degraded.module_id, "bluebird");
                assert_eq!(degraded.status, SupervisorHealthStatus::Degraded);
                assert_eq!(degraded.detail.as_deref(), Some(DETAIL));
                assert_eq!(degraded.summary.as_deref(), Some(SUMMARY));
                assert_eq!(healthy.module_id, "northstar");
                assert_eq!(healthy.status, SupervisorHealthStatus::Ok);
                assert_eq!(healthy.summary, None);
            }
            (
                ClientControlRequest::SupervisorHealthProbe { module_id },
                ClientControlResponse::SupervisorHealthProbe {
                    module_id: replied,
                    status,
                    detail,
                    summary,
                    ..
                },
            ) => {
                assert_eq!(module_id, "bluebird");
                assert_eq!(replied, &module_id);
                assert_eq!(*status, HealthStatus::Degraded);
                assert_eq!(detail.as_deref(), Some(DETAIL));
                assert_eq!(summary.as_deref(), Some(SUMMARY));
            }
            _ => panic!("unexpected supervisor request or reply in {name}"),
        }
    }
}
