use std::{path::PathBuf, sync::Arc, time::Instant};

use cortexkit_role_compaction::{read::SessionRef, view::ViewRefusal};
use rusqlite::{params, Connection};

use super::*;
use crate::context_db::ContextDb;
use std::cmp::Reverse;

const NOW: i64 = 1_800_000_000_000;
const SECRET: &str = "the user's unredacted prompt";

fn sample_db() -> (tempfile::TempDir, ContextDb, (PathBuf, Arc<Events>)) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mc.db");
    let db = ContextDb::create_for_tests(&path).unwrap();
    (dir, db, (path, Arc::new(Events::new(NOW - 1_000))))
}

fn summary_run(
    db: &Connection,
    chat: &str,
    task: &str,
    started: i64,
    ended: i64,
    status: &str,
    error: Option<&str>,
) {
    db.execute("INSERT INTO subagent_invocations (session_id,harness,subagent,task,started_at,ended_at,status,error)
      VALUES (?1,'pi','historian',?2,?3,?4,?5,?6)", params![chat, task, started, ended, status, error]).unwrap();
}

fn consecutive(db: &Connection, chat: &str, newest: i64) {
    for ended in [newest - 20, newest - 10, newest] {
        summary_run(
            db,
            chat,
            "turn_one",
            ended - 2,
            ended,
            "failed",
            Some("invalid_turn_one_reply"),
        );
    }
}

fn nightly_run(db: &Connection, project: &str, ended: i64, outcome: &str) {
    db.execute("INSERT OR IGNORE INTO dream_schedules (level,owner_id,task,schedule) VALUES ('project',?1,'swe:verify','0 0 * * *')", [project]).unwrap();
    db.execute("INSERT INTO dream_task_runs (task,kind,level,owner_id,profile,started_at,ended_at,outcome,error)
        VALUES ('swe:verify','verify','project',?1,'swe',?2-5,?2,?3,?4)", params![project, ended, outcome, SECRET]).unwrap();
}

fn collect(db: &Connection, events: &Events, window: i64) -> Reply {
    let mut reply = Reply::new(NOW, window);
    store::collect(Some(db), &mut reply);
    events::collect(Some(events), &mut reply);
    reply
}

fn decoded(bytes: Vec<u8>) -> Value {
    serde_json::from_slice::<Value>(&bytes).unwrap()["result"].clone()
}

fn store_result(db: &Connection, window: i64) -> Value {
    decoded(collect(db, &Events::new(NOW), window).into_bytes())
}

#[test]
fn diagnostics_historian_requires_the_newest_of_the_three_to_end_in_the_window() {
    let db = ContextDb::fresh_in_memory();
    consecutive(&db, "old", NOW - 101);
    // An earlier-started run ended in the window, so this chat is a candidate
    // even though all three of its newest starts ended before the window.
    summary_run(
        &db,
        "old",
        "turn_one",
        NOW - 1_000,
        NOW - 10,
        "failed",
        Some("timeout"),
    );
    consecutive(&db, "at-boundary", NOW - 100);
    let result = store_result(&db, 100);
    let findings = result["findings"].as_array().unwrap();
    assert_eq!(findings.len(), 1, "{result}");
    assert_eq!(findings[0]["key"], r#"["turn_one","pi","at-boundary"]"#);
    assert_eq!(findings[0]["last_seen_ms"], NOW - 100);
}

#[test]
fn diagnostics_historian_counts_timeouts_but_not_failed_rows_marked_stopped() {
    let db = ContextDb::fresh_in_memory();
    for ended in [NOW - 30, NOW - 20, NOW - 10] {
        summary_run(
            &db,
            "stopped",
            "turn_one",
            ended - 1,
            ended,
            "failed",
            Some("stopped"),
        );
        summary_run(
            &db,
            "timeout",
            "turn_one",
            ended - 1,
            ended,
            "timed_out",
            None,
        );
    }
    let result = store_result(&db, 100);
    let findings = result["findings"].as_array().unwrap();
    assert_eq!(findings.len(), 1, "{result}");
    assert_eq!(findings[0]["key"], r#"["turn_one","pi","timeout"]"#);
    assert_eq!(findings[0]["severity"], "error");
    assert!(findings[0]["samples"]
        .as_array()
        .unwrap()
        .iter()
        .all(|s| s["code"] == "timeout"));
}

#[test]
fn diagnostics_historian_streaks_do_not_cross_harnesses_with_the_same_chat_id() {
    let db = ContextDb::fresh_in_memory();
    consecutive(&db, "shared-id", NOW - 8);
    db.execute("UPDATE subagent_invocations SET harness='opencode'", [])
        .unwrap();
    consecutive(&db, "shared-id", NOW - 10);
    let before = store_result(&db, 100);
    let before = before["findings"].as_array().unwrap();
    assert_eq!(
        before
            .iter()
            .map(|f| f["key"].as_str().unwrap())
            .collect::<Vec<_>>(),
        [
            r#"["turn_one","opencode","shared-id"]"#,
            r#"["turn_one","pi","shared-id"]"#
        ]
    );
    summary_run(
        &db,
        "shared-id",
        "turn_one",
        NOW - 4,
        NOW - 3,
        "completed",
        None,
    );
    let result = store_result(&db, 100);
    let findings = result["findings"].as_array().unwrap();
    assert_eq!(findings.len(), 1, "{result}");
    assert_eq!(findings[0]["key"], r#"["turn_one","opencode","shared-id"]"#);
    assert!(findings[0]["samples"]
        .as_array()
        .unwrap()
        .iter()
        .all(|s| s["harness"] == "opencode"));
}

#[test]
fn diagnostics_historian_warning_has_an_eight_run_floor_and_an_exact_quarter() {
    for (total, failed, warn) in [(7, 2, false), (8, 2, true), (9, 2, false), (9, 3, true)] {
        let db = ContextDb::fresh_in_memory();
        for i in 0..total {
            let error = (i < failed).then_some("invalid_turn_one_reply");
            let status = if error.is_some() {
                "failed"
            } else {
                "completed"
            };
            summary_run(
                &db,
                &format!("chat-{i}"),
                "turn_one",
                NOW - i - 2,
                NOW - i - 1,
                status,
                error,
            );
        }
        let result = store_result(&db, 100);
        let findings = result["findings"].as_array().unwrap();
        assert_eq!(
            findings.len(),
            usize::from(warn),
            "{failed} of {total}: {result}"
        );
        if warn {
            assert_eq!(findings[0]["severity"], "warn");
            assert_eq!(findings[0]["count"], failed);
        }
    }
}

#[test]
fn diagnostics_historian_reports_a_streak_without_a_task_name() {
    let db = ContextDb::fresh_in_memory();
    consecutive(&db, "unnamed", NOW - 10);
    db.execute("UPDATE subagent_invocations SET task=NULL", [])
        .unwrap();
    let result = store_result(&db, 100);
    let findings = result["findings"].as_array().unwrap();
    assert_eq!(findings.len(), 1, "{result}");
    assert_eq!(findings[0]["key"], r#"["unattributed","pi","unnamed"]"#);
    assert_eq!(findings[0]["count"], 3);
    assert_eq!(findings[0]["severity"], "error");
}

#[test]
fn diagnostics_nightly_only_checks_project_schedules_and_requires_a_recent_end() {
    let db = ContextDb::fresh_in_memory();
    nightly_run(&db, "old", NOW - 110, "failed");
    nightly_run(&db, "old", NOW - 101, "failed");
    nightly_run(&db, "workspace", NOW - 10, "failed");
    db.execute(
        "UPDATE dream_schedules SET level='workspace' WHERE owner_id='workspace'",
        [],
    )
    .unwrap();
    db.execute(
        "UPDATE dream_task_runs SET level='workspace' WHERE owner_id='workspace'",
        [],
    )
    .unwrap();
    nightly_run(&db, "workspace", NOW - 8, "failed");
    db.execute(
        "DELETE FROM dream_schedules WHERE level='project' AND owner_id='workspace'",
        [],
    )
    .unwrap();
    nightly_run(&db, "unscheduled", NOW - 10, "failed");
    db.execute(
        "DELETE FROM dream_schedules WHERE owner_id='unscheduled'",
        [],
    )
    .unwrap();
    nightly_run(&db, "project", NOW - 100, "failed");
    nightly_run(&db, "project", NOW - 1, "failed");
    db.execute(
        "UPDATE dream_task_runs SET level='workspace' WHERE owner_id='project' AND ended_at=?1",
        [NOW - 1],
    )
    .unwrap();
    let result = store_result(&db, 100);
    let findings = result["findings"].as_array().unwrap();
    assert_eq!(findings.len(), 1, "{result}");
    assert_eq!(findings[0]["key"], r#"["project","swe:verify"]"#);
    assert_eq!(findings[0]["severity"], "warn");
    assert_eq!(findings[0]["last_seen_ms"], NOW - 100);
}

#[test]
fn diagnostics_ring_thresholds_change_at_the_third_refusal_or_index_failure() {
    let db = ContextDb::fresh_in_memory();
    let evidence = Events::new(NOW - 100);
    let chat = SessionRef::new("broca", "pi", "chat");
    for i in 1..=3 {
        evidence.record_refusal(NOW - 10 + i, &chat, i as u64, &ViewRefusal::BadChecksum);
        evidence.record_index_failure(NOW - 10 + i, &chat, "sqlite_lock");
        let result = decoded(collect(&db, &evidence, 100).into_bytes());
        let findings = result["findings"].as_array().unwrap();
        assert_eq!(findings.len(), if i < 3 { 1 } else { 2 }, "{result}");
        assert_eq!(findings[0]["check"], VIEW_REFUSED);
        assert_eq!(findings[0]["count"], i);
        assert_eq!(
            findings[0]["severity"],
            if i < 3 { "warn" } else { "error" }
        );
        if i == 3 {
            assert_eq!(findings[1]["check"], INDEX_FAILURES);
            assert_eq!(findings[1]["severity"], "warn");
            assert_eq!(findings[1]["count"], 3);
        }
    }
}

#[test]
fn diagnostics_acceptance_ends_only_the_accepting_chats_streak() {
    let evidence = Events::at_test_time(NOW);
    let a = SessionRef::new("broca", "pi", "chat-a");
    let b = SessionRef::new("broca", "pi", "chat-b");
    for version in 1..=3 {
        evidence.view_refused(&a, version, &ViewRefusal::BadChecksum);
        evidence.view_refused(&b, version, &ViewRefusal::BadChecksum);
    }
    assert_eq!(evidence.test_findings()[0]["severity"], "error");
    evidence.view_accepted(&a);
    let one = evidence.test_findings();
    assert_eq!(one[0]["severity"], "error");
    assert_eq!(one[0]["count"], 6);
    assert!(one[0]["summary"].as_str().unwrap().contains("1 chats had"));
    evidence.view_accepted(&b);
    assert_eq!(evidence.test_findings()[0]["severity"], "warn");
    assert_eq!(evidence.test_findings()[0]["count"], 6);
}

#[test]
fn window_rejects_non_objects_unknown_members_and_non_integer_windows() {
    for input in [Value::Null, json!({}), json!({"window_ms": null})] {
        assert_eq!(window(input).unwrap(), DEFAULT_WINDOW_MS);
    }
    for valid in [1, DEFAULT_WINDOW_MS, MAX_WINDOW_MS] {
        assert_eq!(window(json!({"window_ms": valid})).unwrap(), valid);
    }
    for invalid in [
        json!([1]),
        json!(1),
        json!({"other": 10}),
        json!({"window_ms": 1.0}),
        json!({"window_ms": true}),
        json!({"window_ms": "1"}),
        json!({"window_ms": MAX_WINDOW_MS + 1}),
        json!({"window_ms": -1}),
        json!({"window_ms": 0}),
    ] {
        assert_eq!(window(invalid).unwrap_err().code, "invalid_params");
    }
}

#[test]
fn historian_success_after_three_failures_clears_the_streak() {
    let db = ContextDb::fresh_in_memory();
    consecutive(&db, "recovered", NOW - 10);
    consecutive(&db, "still-broken", NOW - 10);
    summary_run(
        &db,
        "recovered",
        "turn_one",
        NOW - 6,
        NOW - 3,
        "completed",
        None,
    );
    let result = store_result(&db, 60);
    let findings = result["findings"].as_array().unwrap();
    assert_eq!(findings.len(), 1, "{result}");
    assert_eq!(findings[0]["key"], r#"["turn_one","pi","still-broken"]"#);
    assert_eq!(findings[0]["severity"], "error");
}

#[test]
fn historian_streak_uses_latest_started_order_even_if_rows_were_written_out_of_order() {
    let db = ContextDb::fresh_in_memory();
    for (started, status) in [
        (160, "failed"),
        (110, "completed"),
        (150, "failed"),
        (155, "failed"),
        (100, "failed"),
    ] {
        summary_run(
            &db,
            "chat",
            "turn_one",
            NOW - 200 + started,
            NOW - 199 + started,
            status,
            Some("timeout"),
        );
    }
    let result = store_result(&db, 45);
    let samples = result["findings"][0]["samples"].as_array().unwrap();
    assert_eq!(
        samples
            .iter()
            .map(|s| s["invocation_id"].as_i64().unwrap())
            .collect::<Vec<_>>(),
        [1, 4, 3]
    );
    assert_eq!(result["findings"][0]["first_seen_ms"], NOW - 49);
}

#[test]
fn historian_quarter_is_per_task_and_counts_an_earlier_start_in_the_end_window() {
    let db = ContextDb::fresh_in_memory();
    for i in 0..8 {
        let error = if i < 2 {
            Some("invalid_turn_one_reply")
        } else {
            None
        };
        let status = if error.is_some() {
            "failed"
        } else {
            "completed"
        };
        summary_run(
            &db,
            &format!("chat-{i}"),
            "turn_one",
            NOW - 2_000,
            NOW - i - 1,
            status,
            error,
        );
        summary_run(
            &db,
            &format!("chat-{i}"),
            "turn_two",
            NOW - 90,
            NOW - i - 1,
            "completed",
            None,
        );
    }
    let result = store_result(&db, 100);
    let findings = result["findings"].as_array().unwrap();
    assert_eq!(findings.len(), 1, "{result}");
    assert_eq!(
        findings[0]["key"],
        r#"["turn_one","invalid_turn_one_reply"]"#
    );
    assert_eq!(findings[0]["count"], 2);
    assert!(findings[0]["summary"].as_str().unwrap().contains("2 of 8"));
}

#[test]
fn account_wait_and_intentional_stop_are_not_failures() {
    let db = ContextDb::fresh_in_memory();
    for i in 1..=4 {
        summary_run(
            &db,
            "waiting",
            "turn_one",
            NOW - i - 1,
            NOW - i,
            "failed",
            Some("account_wait"),
        );
        summary_run(
            &db,
            "stopped",
            "turn_one",
            NOW - i - 1,
            NOW - i,
            "aborted",
            None,
        );
    }
    assert_eq!(store_result(&db, 100)["findings"], json!([]));
}

#[test]
fn nightly_newest_skipped_is_not_a_failure_and_a_skip_breaks_the_streak() {
    let db = ContextDb::fresh_in_memory();
    nightly_run(&db, "paused", NOW - 30, "failed");
    nightly_run(&db, "paused", NOW - 10, "skipped");
    nightly_run(&db, "one-failure", NOW - 60, "failed");
    nightly_run(&db, "one-failure", NOW - 30, "skipped");
    nightly_run(&db, "one-failure", NOW - 10, "lock_lost");
    nightly_run(&db, "two-failures", NOW - 60, "failed");
    nightly_run(&db, "two-failures", NOW - 10, "lease_lost");
    let result = store_result(&db, 45);
    let findings = result["findings"].as_array().unwrap();
    assert_eq!(findings.len(), 2, "{result}");
    assert_eq!(findings[0]["key"], r#"["two-failures","swe:verify"]"#);
    assert_eq!(findings[0]["severity"], "error");
    assert_eq!(findings[1]["key"], r#"["one-failure","swe:verify"]"#);
    assert_eq!(findings[1]["severity"], "warn");
}

#[test]
fn samples_never_relay_provider_errors_or_refusal_detail() {
    let db = ContextDb::fresh_in_memory();
    let events = Events::new(NOW - 200);
    let chat = SessionRef::new("runner", "pi", "chat");
    for i in 1..=3 {
        summary_run(
            &db,
            "chat",
            "turn_one",
            NOW - i - 1,
            NOW - i,
            "failed",
            Some(SECRET),
        );
    }
    nightly_run(&db, "project", NOW - 10, "failed");
    let refusal = ViewRefusal::RenderFailed {
        mid: Some(SECRET.into()),
        part: None,
        field: Some(SECRET.into()),
    };
    events.record_refusal(NOW - 10, &chat, 3, &refusal);
    let answer = collect(&db, &events, 100).into_bytes();
    assert!(!std::str::from_utf8(&answer).unwrap().contains(SECRET));
    let result = decoded(answer);
    assert_eq!(result["findings"][0]["samples"][0]["code"], "unattributed");
    assert!(result["findings"]
        .as_array()
        .unwrap()
        .iter()
        .any(|finding| finding["check"] == VIEW_REFUSED
            && finding["samples"][0]["code"] == "render_failed"));
}

#[test]
fn accepted_view_ends_streak_without_removing_refusals() {
    let events = Events::new(NOW - 200);
    let chat = SessionRef::new("runner", "pi", "chat");
    let db = ContextDb::fresh_in_memory();
    for i in 0..3 {
        events.record_refusal(NOW - 30 + i as i64, &chat, i, &ViewRefusal::BadChecksum);
    }
    assert_eq!(
        decoded(collect(&db, &events, 100).into_bytes())["findings"][0]["severity"],
        "error"
    );
    events.view_applied(&chat, 1);
    assert_eq!(
        decoded(collect(&db, &events, 100).into_bytes())["findings"][0]["severity"],
        "error"
    );
    events.view_accepted(&chat);
    events.record_refusal(NOW - 10, &chat, 4, &ViewRefusal::BadChecksum);
    let result = decoded(collect(&db, &events, 100).into_bytes());
    assert_eq!(result["findings"][0]["severity"], "warn");
    assert_eq!(result["findings"][0]["count"], 4);
}

#[test]
fn unreadable_store_reports_each_check_without_suppressing_available_evidence() {
    let (_dir, db, sources) = sample_db();
    db.with_connection(|conn| {
        conn.execute_batch("DROP TABLE subagent_invocations")
            .unwrap()
    });
    let chat = SessionRef::new("runner", "pi", "chat");
    sources
        .1
        .record_refusal(NOW - 10, &chat, 1, &ViewRefusal::BadSince);
    let result = decoded(answer(Some(&sources), NOW, 20));
    assert_eq!(result["findings"][0]["check"], "evidence_unavailable");
    assert_eq!(result["findings"][0]["key"], SUMMARY_FAILURES);
    assert_eq!(result["findings"][1]["check"], VIEW_REFUSED);
    let absent = (sources.0.with_extension("missing"), sources.1);
    let result = decoded(answer(Some(&absent), NOW, 20));
    assert_eq!(result["findings"][0]["key"], NIGHTLY_FAILURES);
    assert_eq!(result["findings"][1]["key"], SUMMARY_FAILURES);
    assert_eq!(result["findings"][2]["check"], VIEW_REFUSED);
    assert!(!absent.0.exists(), "a query must not create the store");
}

#[test]
fn diagnostic_reader_sees_committed_rows_while_the_writer_holds_a_lock() {
    let (_dir, db, sources) = sample_db();
    db.with_connection(|conn| {
        consecutive(conn, "committed", NOW - 10);
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .unwrap();
        consecutive(&tx, "uncommitted", NOW - 10);
        let result = decoded(answer(Some(&sources), NOW, 90));
        let findings = result["findings"].as_array().unwrap();
        assert_eq!(findings.len(), 1, "{result}");
        assert_eq!(findings[0]["key"], r#"["turn_one","pi","committed"]"#);
        tx.rollback().unwrap();
    });
}

#[test]
fn queries_use_indexed_time_ranges_and_the_dreamer_owner_prefix() {
    let db = ContextDb::fresh_in_memory();
    let plan = |query, args: &[&dyn rusqlite::ToSql]| {
        db.prepare(&format!("EXPLAIN QUERY PLAN {query}"))
            .unwrap()
            .query_map(args, |row| row.get::<_, String>(3))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
            .join("\n")
    };
    let historian = plan(store::HISTORIAN_SQL, &[&0, &NOW, &1]);
    assert!(historian.contains("SEARCH subagent_invocations USING INDEX idx_sai_subagent (subagent=? AND started_at>? AND started_at<?)"), "{historian}");
    let chat = plan(store::CHAT_SQL, &[&"chat", &NOW, &"pi", &"turn_one"]);
    assert!(chat.contains("SEARCH subagent_invocations USING INDEX idx_sai_session_started (session_id=? AND started_at<?)"), "{chat}");
    let schedules = plan(store::SCHEDULES_SQL, &[]);
    assert!(schedules.contains("SEARCH dream_schedules USING COVERING INDEX sqlite_autoindex_dream_schedules_1 (level=?)"), "{schedules}");
    let runs = plan(store::NIGHTLY_SQL, &[&"project", &NOW, &"swe:verify"]);
    assert!(runs.contains("SEARCH dream_task_runs USING INDEX idx_dream_task_runs_owner (level=? AND owner_id=? AND started_at<?)"), "{runs}");
}

#[test]
fn candidate_limit_prioritizes_newest_failures_and_reports_omitted_chats() {
    let db = ContextDb::fresh_in_memory();
    consecutive(&db, "oldest", NOW - 25);
    consecutive(&db, "newest", NOW - 1);
    for i in 0..199 {
        summary_run(
            &db,
            &format!("chat-{i}"),
            "turn_two",
            NOW - 3,
            NOW - 2,
            "failed",
            Some("timeout"),
        );
    }
    let result = store_result(&db, 60);
    assert_eq!(result["coverage"][SUMMARY_FAILURES]["chats_omitted"], 1);
    assert_eq!(result["coverage"][SUMMARY_FAILURES]["truncated"], true);
    assert_eq!(
        result["findings"][0]["key"],
        r#"["turn_one","pi","newest"]"#
    );
    assert!(result["findings"]
        .as_array()
        .unwrap()
        .iter()
        .all(|finding| finding["key"] != r#"["turn_one","pi","oldest"]"#));
}

#[test]
fn rings_report_capacity_and_age_coverage_and_keep_only_five_samples() {
    let db = ContextDb::fresh_in_memory();
    let events = Events::new(NOW - MAX_WINDOW_MS - 100);
    let chat = SessionRef::new("runner", "pi", "chat");
    events.record_refusal(NOW - MAX_WINDOW_MS - 1, &chat, 1, &ViewRefusal::BadSince);
    for i in 0..2_005 {
        events.record_index_failure(NOW - 3_000 + i, &chat, "sqlite_lock");
    }
    let result = decoded(collect(&db, &events, MAX_WINDOW_MS).into_bytes());
    assert_eq!(
        result["coverage"][INDEX_FAILURES],
        json!({"since_ms": NOW - 2_995, "truncated": true})
    );
    assert_eq!(
        result["coverage"][VIEW_REFUSED],
        json!({"since_ms": NOW - MAX_WINDOW_MS, "truncated": true})
    );
    assert_eq!(result["findings"].as_array().unwrap().len(), 1);
    let finding = &result["findings"][0];
    assert_eq!(finding["count"], 2_000);
    assert_eq!(finding["samples"].as_array().unwrap().len(), 5);
    assert_eq!(finding["samples"][0]["coverage_since_ms"], NOW - 2_995);
}

#[test]
fn response_limit_keeps_the_sorted_prefix_of_whole_findings() {
    const TOTAL: usize = 240;
    let mut reply = Reply::new(NOW, 60);
    let finding = |i| Finding {
        check: if i % 2 == 0 { "even" } else { "odd" },
        key: format!("key-{i:03}"),
        severity: if i % 3 == 0 {
            Severity::Error
        } else {
            Severity::Warn
        },
        count: i % 5 + 6,
        first_seen_ms: NOW - 12,
        last_seen_ms: NOW - 5,
        summary: "é".repeat(401),
        samples: (0..6).map(|id| json!({"id": id})).collect(),
        hint: "Check the log.",
    };
    reply.findings.extend((0..TOTAL).rev().map(finding));
    let bytes = reply.into_bytes();
    assert!(bytes.len() < MAX_RESPONSE_BYTES, "{} bytes", bytes.len());
    let mut value =
        serde_json::from_slice::<Value>(&bytes).expect("must end on a whole JSON object");
    let kept = value["result"]["findings"].as_array().unwrap();
    assert!(kept.len() > 5 && kept.len() < TOTAL);
    assert_eq!(value["result"]["findings_omitted"], TOTAL - kept.len());

    let mut expected: Vec<_> = (0..TOTAL).collect();
    expected.sort_by_key(|&i| (i % 3 != 0, Reverse(i % 5 + 6), i % 2, i));
    for (got, i) in kept.iter().zip(&expected) {
        let mut whole = serde_json::to_value(finding(*i)).unwrap();
        whole["summary"] = json!("é".repeat(400));
        whole["samples"].as_array_mut().unwrap().truncate(5);
        assert_eq!(*got, whole);
    }
    let next = expected[kept.len()];
    value["result"]["findings_omitted"] = json!(TOTAL - kept.len() - 1);
    let mut extra = serde_json::to_value(finding(next)).unwrap();
    extra["summary"] = json!("é".repeat(400));
    extra["samples"].as_array_mut().unwrap().truncate(5);
    value["result"]["findings"]
        .as_array_mut()
        .unwrap()
        .push(extra);
    assert!(serde_json::to_vec(&value).unwrap().len() >= MAX_RESPONSE_BYTES);
}

#[test]
fn diagnostics_findings_v1_vectors_match_serving_replies() {
    let (_dir, db, sources) = sample_db();
    let healthy = answer(Some(&sources), NOW, DEFAULT_WINDOW_MS);
    db.with_connection(|db| {
        consecutive(db, "chat", NOW - 10);
        nightly_run(db, "pj-test", NOW - 50, "failed");
    });
    let chat = SessionRef::new("broca", "pi", "chat");
    for i in 0..3 {
        sources
            .1
            .record_refusal(NOW - 20 + i as i64, &chat, i, &ViewRefusal::BadSince);
        sources
            .1
            .record_index_failure(NOW - 20 + i as i64, &chat, "sqlite_lock");
    }
    let findings = answer(Some(&sources), NOW, DEFAULT_WINDOW_MS);
    for i in 0..90 {
        let chat = SessionRef::new(
            format!("runner-{i:03}-{}", "r".repeat(85)),
            "pi",
            format!("chat-{i:03}-{}", "c".repeat(175)),
        );
        for j in 0..5 {
            sources.1.record_refusal(
                NOW - 7 + j as i64,
                &chat,
                j,
                &ViewRefusal::RenderFailed {
                    mid: Some("msg".into()),
                    part: Some("part".into()),
                    field: Some(SECRET.into()),
                },
            );
        }
    }
    let truncated = answer(Some(&sources), NOW, DEFAULT_WINDOW_MS);
    assert!(
        decoded(truncated.clone())["findings_omitted"]
            .as_u64()
            .unwrap()
            > 0
    );
    let unavailable = answer(None, NOW, DEFAULT_WINDOW_MS);
    let folder = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("testdata/diagnostics-findings-v1");
    for (name, bytes) in [
        ("reply-healthy.json", healthy),
        ("reply-findings.json", findings),
        ("reply-truncated.json", truncated),
        ("reply-unavailable.json", unavailable),
    ] {
        let expected = serde_json::from_slice::<Value>(&bytes).unwrap();
        let pretty = format!("{}\n", serde_json::to_string_pretty(&expected).unwrap());
        let file = folder.join(name);
        if std::env::var_os("MC_UPDATE_DIAGNOSTICS_FINDINGS_VECTORS").is_some() {
            std::fs::write(&file, &pretty).unwrap();
        }
        assert_eq!(std::fs::read_to_string(&file).unwrap(), pretty, "{name}");
    }
}

#[test]
#[ignore = "timing is machine-dependent; run explicitly to measure a 200,000-row store"]
fn diagnostics_findings_200k_row_timing() {
    let (_dir, db, sources) = sample_db();
    db.with_connection(|db| db.execute("WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<200000),
        times AS (SELECT i, CASE WHEN i<=6000 THEN ?1 - (i * 1209600000 / 6001)
            ELSE ?1 - 1209600000 - (((i*7673851) % 194003) * 30326400000 / 194003) END AS t FROM n)
        INSERT INTO subagent_invocations (session_id,harness,subagent,task,started_at,ended_at,status,error)
        SELECT 'chat-' || (i % 1500), 'pi', 'historian', CASE WHEN i % 2 = 0 THEN 'turn_one' ELSE 'turn_two' END,
            t-12000,t, CASE WHEN i % 3 = 0 THEN 'failed' ELSE 'completed' END,
            CASE WHEN i % 3 = 0 THEN 'invalid_turn_one_reply' END FROM times", [NOW]).unwrap());
    let mut elapsed = Vec::new();
    for _ in 0..12 {
        let start = Instant::now();
        let bytes = answer(Some(&sources), NOW, MAX_WINDOW_MS);
        elapsed.push(start.elapsed());
        let result = decoded(bytes);
        assert!(result["findings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|finding| finding["check"] == SUMMARY_FAILURES));
        assert!(
            result["coverage"][SUMMARY_FAILURES]["chats_omitted"]
                .as_u64()
                .unwrap()
                > 0
        );
    }
    elapsed.sort_unstable();
    eprintln!("200,000 historian invocations, 6,000 in 14 days; max requested window: min {:?}, median {:?}, max {:?}", elapsed[0], elapsed[elapsed.len()/2], elapsed.last().unwrap());
}
