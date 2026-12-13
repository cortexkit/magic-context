use super::*;

#[test]
fn slow_answer_logs_operation_elapsed_and_route_at_thresholds() {
    let route = AnswerRoute {
        session: Some("session-42".into()),
        caller: Some("runner-module".into()),
    };
    for (elapsed, body, level, op) in [
        (
            500,
            &br#"{"method":"compaction.notice"}"#[..],
            "INFO",
            "compaction.notice",
        ),
        (
            1499,
            &br#"{"method":"transform.hook"}"#[..],
            "INFO",
            "transform.hook",
        ),
        (
            1500,
            &br#"{"name":"tool.catalog","arguments":{}}"#[..],
            "WARN",
            "tool.catalog",
        ),
    ] {
        let (_, logs) = crate::test_log::logged(|| {
            log_slow_answer(
                Duration::from_millis(elapsed),
                body,
                Some(&route),
                "default:3/64 waiting=1 oldest_wait_ms=2100",
                None,
            );
        });
        assert_eq!(logs.lines().count(), 1, "{logs}");
        assert!(logs.contains(level), "{logs}");
        assert!(logs.contains(op), "{logs}");
        assert!(logs.contains(&format!("elapsed_ms={elapsed}")), "{logs}");
        assert!(logs.contains("session-42"), "{logs}");
        assert!(logs.contains("runner-module"), "{logs}");
        assert!(!logs.contains("reader_wait_ms"), "{logs}");
        assert!(!logs.contains("query_ms"), "{logs}");
        assert!(
            logs.contains("default:3/64 waiting=1 oldest_wait_ms=2100"),
            "{logs}"
        );
    }
}

#[test]
fn fast_answer_logs_nothing() {
    let (_, logs) = crate::test_log::logged(|| {
        log_slow_answer(
            Duration::from_millis(499),
            br#"{"method":"compaction.ride"}"#,
            None,
            "",
            None,
        );
    });
    assert!(logs.is_empty(), "{logs}");
}

#[test]
fn slow_keeper_answer_logs_reader_wait_and_query_on_the_answer_line() {
    let (_, logs) = crate::test_log::logged(|| {
        log_slow_answer(
            Duration::from_millis(2_000),
            br#"{"name":"history_search","arguments":{}}"#,
            None,
            "",
            Some((Duration::from_millis(1_750), Duration::from_millis(200))),
        );
    });
    assert_eq!(logs.lines().count(), 1, "{logs}");
    for field in [
        "ck-mc slow answer",
        "history_search",
        "reader_wait_ms=1750",
        "query_ms=200",
    ] {
        assert!(logs.contains(field), "{logs}");
    }
}
