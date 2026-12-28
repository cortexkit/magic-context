//! A spending limit in the summarizer's row, and the sample set
//! `mc-app-read-summarizer-spend-limit-v2`.

use super::super::tests::{check_samples, key, replica};
use super::*;
use crate::summary::account_wait::{AccountWait, SendKind, TEST_NOW_MS};
use crate::summary::run::run_awaits_tests::spend_limit_tests::paused;
use cortexkit_role_budget::RefuseReason;
use cortexkit_role_llm_runner::run::RunResult;

const NOW: i64 = 1_800_000_000_000;
const MINUTE: i64 = 60_000;
const RESET: i64 = NOW + 9 * 60 * MINUTE;

fn projection(run: &RunResult) -> Projection {
    let wait = AccountWait::of_paused_run(run, None, SendKind::TurnOne, NOW).unwrap();
    let hold = wait.spend_limit().unwrap();
    Projection {
        saved: Saved {
            unsummarized_messages: Some(36),
            unsummarized_tokens: Some(41_200),
            ..Default::default()
        },
        wait: Some((wait.party(), hold.ends_ms)),
        spend_limit: Some(hold),
        ..Default::default()
    }
}

fn cases() -> [(&'static str, Projection, i64, Option<&'static str>); 3] {
    let unsynced = Some(RefuseReason::TotalsUnsynced);
    let mut no_reset = paused(RESET, None);
    no_reset.spend_limit = None;
    [
        ("reached", projection(&paused(RESET, None)), RESET, None),
        (
            "totals-unsynced",
            projection(&paused(RESET, unsynced)),
            NOW + 5 * MINUTE,
            Some("totals_unsynced"),
        ),
        ("no-reset", projection(&no_reset), NOW + 60 * MINUTE, None),
    ]
}

#[test]
fn the_row_names_the_limit_until_it_ends() {
    for (name, projection, until, cause) in cases() {
        let mut expected = json!({
            "state": "waiting", "on": "spend_limit", "until_ms": until,
            "unsummarized_messages": 36, "unsummarized_tokens": 41_200,
        });
        if let Some(code) = cause {
            expected["cause"] = json!({
                "code": code,
                "causes": [{"code": "summary_totals_missing", "group": "connection"}],
            });
        }
        assert_eq!(projection.row(NOW)["summarizer"], expected, "{name}");
        assert_eq!(projection.row(until)["summarizer"]["state"], "idle");
    }
}

/// Apps know `account`, `person` and `capacity`, and show any other kind as
/// a plain wait. That needs the row's other members to stay as they are.
#[test]
fn an_app_that_does_not_know_the_kind_still_reads_a_wait() {
    for (name, limited, until, _) in cases() {
        let account = Projection {
            spend_limit: None,
            ..limited.clone()
        };
        let mut row = limited.row(NOW)["summarizer"].clone();
        assert_eq!(row["until_ms"], until);
        row["on"] = json!("account");
        row.as_object_mut().unwrap().remove("cause");
        assert_eq!(row, account.row(NOW)["summarizer"], "{name}");
    }
}

#[tokio::test(start_paused = true)]
async fn samples_of_the_spending_limit() {
    TEST_NOW_MS
        .scope(NOW, async {
            let params = json!({"session": key(), "section": "summarizer"});
            let samples = cases()
                .into_iter()
                .map(|(name, projection, ..)| {
                    let mut replica = replica(None);
                    replica.update_summarizer(&key(), projection);
                    let mut result = replica.read("session_data.read", &params).unwrap();
                    result["as_of_ms"] = json!(NOW);
                    let name = format!("{name}.session-data.reply");
                    let sample = json!({
                        "name": name,
                        "request": {"method": "session_data.read", "params": params},
                        "response": {"result": result},
                    });
                    let bytes = format!("{}\n", serde_json::to_string_pretty(&sample).unwrap());
                    (format!("{name}.json"), bytes.into_bytes())
                })
                .collect();
            let testdata = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata");
            check_samples(
                &testdata.join("mc-app-read-summarizer-spend-limit-v2"),
                samples,
            );
        })
        .await;
}
