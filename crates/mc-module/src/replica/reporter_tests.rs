use super::{HubUnavailableReason, Refusal, Reporter};
use crate::test_log::logged;
use std::time::Duration;
use tokio::time::advance;

const FIRST_ROUND_WARNING: &str = "ck-mc: replica: a round failed; it is tried again";
const ROUND_REMINDER: &str = "ck-mc: replica: a round is still failing; it is tried again";
const CONNECT_REMINDER: &str =
    "ck-mc: replica: still cannot connect to the hub; changes wait in the outbox";

fn reporter() -> Reporter {
    Reporter::new(
        #[cfg(feature = "memory-replica")]
        Default::default(),
    )
}

fn fail_round(report: &mut Reporter, error: &str) -> String {
    logged(|| report.round(&Err(error.to_owned()))).1
}

fn assert_reminder(log: &str, message: &str, seconds: u64, rounds: u64) {
    let line = log.lines().find(|line| line.contains(message)).expect(log);
    assert!(line.contains("WARN"), "{line}");
    assert!(
        line.contains(&format!("failing_for_s={seconds} ")),
        "{line}"
    );
    assert_eq!(
        line.split_whitespace().last(),
        Some(format!("failed_rounds={rounds}").as_str()),
        "{line}"
    );
}

#[tokio::test(start_paused = true)]
async fn same_round_error_warns_only_at_zero_five_and_thirty_five_minutes() {
    let mut report = reporter();
    let first = fail_round(&mut report, "stream is full");
    assert!(first.contains(FIRST_ROUND_WARNING), "{first}");
    assert!(!first.contains("failing_for_s"), "{first}");
    for minute in 1..=40 {
        advance(Duration::from_secs(60)).await;
        let line = fail_round(&mut report, "stream is full");
        match minute {
            5 | 35 => {
                assert_eq!(line.lines().count(), 1, "{line}");
                assert_reminder(&line, ROUND_REMINDER, minute * 60, minute + 1);
                assert!(line.contains("stream is full"), "{line}");
            }
            _ => assert!(line.is_empty(), "minute {minute}: {line}"),
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_different_round_error_warns_immediately_without_resetting_age_or_count() {
    let mut report = reporter();
    fail_round(&mut report, "stream is full");
    advance(Duration::from_secs(120)).await;
    let line = fail_round(&mut report, "store is busy");
    assert!(
        line.contains(FIRST_ROUND_WARNING) && line.contains("store is busy"),
        "{line}"
    );
    advance(Duration::from_secs(180)).await;
    assert_reminder(
        &fail_round(&mut report, "store is busy"),
        ROUND_REMINDER,
        300,
        3,
    );
}

#[tokio::test(start_paused = true)]
async fn a_held_round_neither_ends_nor_counts_in_the_streak() {
    let mut report = reporter();
    fail_round(&mut report, "store is busy");
    advance(Duration::from_secs(240)).await;
    let (_, held) = logged(|| report.round(&Ok(None)));
    assert!(held.is_empty(), "{held}");
    advance(Duration::from_secs(60)).await;
    assert_reminder(
        &fail_round(&mut report, "store is busy"),
        ROUND_REMINDER,
        300,
        2,
    );
}

#[tokio::test(start_paused = true)]
async fn a_successful_empty_round_logs_recovery_and_the_next_failure_starts_fresh() {
    let mut report = reporter();
    fail_round(&mut report, "store is busy");
    advance(Duration::from_secs(30)).await;
    fail_round(&mut report, "store is busy");
    advance(Duration::from_secs(60)).await;
    let (_, recovery) = logged(|| report.round(&Ok(Some(0))));
    assert!(
        recovery.contains("INFO") && recovery.contains("ck-mc: replica: rounds succeed again"),
        "{recovery}"
    );
    assert!(
        recovery.contains("failing_for_s=90 failed_rounds=2"),
        "{recovery}"
    );

    let first = fail_round(&mut report, "store is busy");
    assert!(first.contains(FIRST_ROUND_WARNING), "{first}");
    advance(Duration::from_secs(300)).await;
    assert_reminder(
        &fail_round(&mut report, "store is busy"),
        ROUND_REMINDER,
        300,
        2,
    );
}

#[tokio::test(start_paused = true)]
async fn each_connect_warning_repeats_at_five_and_thirty_five_minutes() {
    for (refusal, first, phase, error) in [
        (
            Refusal::NoBox("bus is down".into()),
            "this computer's box id is unknown",
            "connect (box id unknown)",
            "bus is down",
        ),
        (
            Refusal::NotGranted,
            "ck-bus does not grant magic-context the hub",
            "connect (grant denied)",
            "ck-bus denied the hub grant",
        ),
        (
            Refusal::Failed("hub timed out".into()),
            "connecting to the hub failed",
            "connect (connection failed)",
            "hub timed out",
        ),
    ] {
        let mut report = reporter();
        let log = logged(|| report.refused(&refusal)).1;
        assert!(log.contains("WARN") && log.contains(first), "{log}");
        assert!(!log.contains("failing_for_s"), "{log}");
        for minute in 1..=40 {
            advance(Duration::from_secs(60)).await;
            let log = logged(|| report.refused(&refusal)).1;
            match minute {
                5 | 35 => {
                    assert_eq!(log.lines().count(), 1, "{log}");
                    assert_reminder(&log, CONNECT_REMINDER, minute * 60, 0);
                    assert!(log.contains(phase) && log.contains(error), "{log}");
                }
                _ => assert!(log.is_empty(), "minute {minute}, {phase}: {log}"),
            }
        }
    }
}

#[tokio::test(start_paused = true)]
async fn alternating_round_and_connect_failures_keep_the_first_reminder_deadline() {
    let mut report = reporter();
    report.connected();
    fail_round(&mut report, "stream went away");
    advance(Duration::from_secs(120)).await;
    report.refused(&Refusal::Failed("hub timed out".into()));
    advance(Duration::from_secs(120)).await;
    report.connected();
    let warning = fail_round(&mut report, "stream went away");
    assert!(warning.contains(FIRST_ROUND_WARNING), "{warning}");
    assert!(!warning.contains(ROUND_REMINDER), "{warning}");

    advance(Duration::from_secs(60)).await;
    let log = logged(|| report.refused(&Refusal::Failed("hub refused the link".into()))).1;
    assert!(log.contains("connecting to the hub failed"), "{log}");
    assert_reminder(&log, CONNECT_REMINDER, 300, 2);
    assert!(log.contains("hub refused the link"), "{log}");
    advance(Duration::from_secs(1800)).await;
    report.connected();
    assert_reminder(
        &fail_round(&mut report, "stream went away"),
        ROUND_REMINDER,
        2100,
        3,
    );
}

#[tokio::test(start_paused = true)]
async fn unavailable_discards_the_streak_without_a_recovery_line_or_reminders() {
    let mut report = reporter();
    #[cfg(feature = "memory-replica")]
    let (db, _dir) = store();
    fail_round(&mut report, "stream went away");
    advance(Duration::from_secs(240)).await;
    let unavailable = Refusal::Unavailable(HubUnavailableReason::NotSetUp);
    let line = logged(|| report.refused(&unavailable)).1;
    assert!(
        line.contains("INFO") && line.contains("the hub is not available"),
        "{line}"
    );
    assert!(!line.contains("rounds succeed again"), "{line}");
    advance(Duration::from_secs(3601)).await;
    let repeat = logged(|| report.refused(&unavailable)).1;
    assert!(repeat.is_empty(), "{repeat}");
    #[cfg(feature = "memory-replica")]
    assert_healthy_at(&health_report(&report, &db), 0);
    report.connected();
    let line = logged(|| report.round(&Ok(Some(1)))).1;
    assert!(line.is_empty(), "{line}");
    let first = fail_round(&mut report, "stream went away");
    assert!(
        first.contains(FIRST_ROUND_WARNING) && !first.contains(ROUND_REMINDER),
        "{first}"
    );
}

#[tokio::test(start_paused = true)]
async fn a_connect_only_streak_ends_without_a_round_recovery_line() {
    let mut report = reporter();
    report.refused(&Refusal::NotGranted);
    advance(Duration::from_secs(3601)).await;
    let connected = logged(|| report.connected()).1;
    assert!(connected.contains("connected to the hub"), "{connected}");
    let successful_round = logged(|| report.round(&Ok(Some(1)))).1;
    assert!(successful_round.is_empty(), "{successful_round}");
    let next_failure = fail_round(&mut report, "store is busy");
    assert_eq!(next_failure.lines().count(), 1, "{next_failure}");
    assert!(next_failure.contains(FIRST_ROUND_WARNING), "{next_failure}");
}

#[cfg(feature = "memory-replica")]
fn store() -> (crate::context_db::ContextDb, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let db =
        crate::context_db::ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    (db, dir)
}

#[cfg(feature = "memory-replica")]
fn health_report(
    report: &Reporter,
    db: &crate::context_db::ContextDb,
) -> subc_client_rs::HealthReport {
    report.health.refresh(db);
    crate::health::Health {
        context_found_version: Some(i64::from(crate::context_db::SCHEMA_VERSION)),
        sessions_found_version: Some(crate::store::SCHEMA_VERSION),
        session_count: 0,
        refused_reads: None,
        dreamer_enabled: false,
        bus_connected: true,
        bus_unreachable: false,
        sharing: crate::replica::sharing::State::On,
        settings_source: crate::config::SettingsSource::Unmanaged,
        join_history_conflict: None,
        replica: Some(report.health.clone()),
    }
    .report()
}

#[cfg(feature = "memory-replica")]
fn assert_healthy_at(report: &subc_client_rs::HealthReport, seconds: u64) {
    assert_eq!(
        report.status,
        subc_client_rs::HealthStatus::Ok,
        "{:?}",
        report.detail
    );
    assert_eq!(report.summary, None);
    assert_eq!(
        report.metrics.as_ref().unwrap()["replica_failing_seconds"],
        seconds
    );
}

#[cfg(feature = "memory-replica")]
#[tokio::test(start_paused = true)]
async fn health_shows_the_streak_age_and_degrades_only_after_one_hour() {
    use subc_client_rs::HealthStatus;

    let mut report = reporter();
    let (db, _dir) = store();
    fail_round(&mut report, "stream went away");
    advance(Duration::from_secs(3599)).await;
    report.refused(&Refusal::Failed("hub timed out".into()));
    assert_healthy_at(&health_report(&report, &db), 3599);
    advance(Duration::from_secs(1)).await;
    assert_healthy_at(&health_report(&report, &db), 3600);
    advance(Duration::from_secs(1)).await;
    let degraded = health_report(&report, &db);
    assert_eq!(degraded.status, HealthStatus::Degraded);
    assert_eq!(degraded.metrics.unwrap()["replica_failing_seconds"], 3601);
    assert_eq!(
        degraded.summary.as_deref(),
        Some("Memory sharing has failed for over an hour; changes wait on this computer.")
    );
    assert_eq!(degraded.detail.as_deref(), Some("replica memory sharing has failed for over an hour (connect (connection failed), 3601 s): hub timed out"));

    report.connected();
    assert_eq!(health_report(&report, &db).status, HealthStatus::Degraded);
    fail_round(&mut report, "store is busy");
    let current = health_report(&report, &db);
    assert_eq!(
        current.detail.as_deref(),
        Some("replica memory sharing has failed for over an hour (round, 3601 s): store is busy")
    );
    report.round(&Ok(Some(0)));
    assert_healthy_at(&health_report(&report, &db), 0);
}
