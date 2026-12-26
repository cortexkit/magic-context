//! Regression tests for two defects found before the module went live:
//! - a head re-rendered `m[0]` whenever the context window the runner
//!   reports changed, even when it grew, and that rebuild landed drops below
//!   the execute threshold;
//! - a `ctx_keep` that named no keepable tag was forgotten before its view
//!   was built, after the model was told everything else goes.
//!
//! Each test drives ck-mc in process against the mock runner.

#[path = "support/audit_runner.rs"]
mod audit_runner;

use audit_runner::{answer, config, free, read_step, seen, start, user};
use cortexkit_role_compaction::notice::{Conditions, NoticeAnswer, NoticeRequest};
use cortexkit_role_compaction::part::PartBody;
use cortexkit_role_compaction::read::Cursor;
use cortexkit_role_compaction::setup::ModelRef;
use mc_mock_runner::script::{Step, ToolCall, Turn};
use mc_module::lanes::placeholder;
use serde_json::{json, Value};

fn read_file() -> Step {
    read_step("a.rs", 28_000)
}

fn model_calls(name: &str, input: Value) -> Step {
    Step::Model(Turn {
        text: Some("Next.".into()),
        tools: vec![ToolCall::ok(name, input, "")],
        output_tokens: 10,
        ..Turn::default()
    })
}

/// A head's history head is folded (`m[0]` rendered again) when the settings
/// `m[0]` depends on change (`session.rs` `head_shape_changed`). The history
/// budget in that shape is computed from the usable window the runner
/// reports on every notice, and any difference counts. So a notice whose
/// window merely grew, with no ride and the cache warm, marks the head
/// stale, and a stale head gives the pass rebuild permission whatever the
/// usage: every lane with work lands below the execute threshold.
///
/// The TypeScript reference compares the configured budget policy, not the
/// live window ("Catalog refreshes and accepted-input measurements can change
/// the available window without a user config edit, so they must not
/// invalidate the cached m[0] prefix", `event-resolvers.ts`
/// `historyBudgetPolicyIdentity`), and folds on a numeric budget change only
/// when it shrinks by more than max(64 tokens, 1%)
/// (`compartment-render-epoch.ts` `renderedBudgetShrinkReason`: "growth
/// never triggers").
///
/// Passes when a window that grows (or changes within the tolerance) neither
/// folds `m[0]` nor gives a pass below the threshold rebuild permission: no
/// view is handed over and the queued drop of tag 3 keeps waiting.
#[tokio::test]
async fn a_head_whose_reported_window_grows_publishes_no_view_below_the_threshold() {
    let mut runner = start(config("head"), None).await;
    // Tags: task 1; reads 2/3 and 4/5; the ctx_reduce step 6/7; reads 8/9,
    // 10/11 and 12/13, which take tag 3 out of the protected tail.
    runner
        .play(&[
            user("Review the module."),
            read_file(),
            read_file(),
            model_calls("ctx_reduce", json!({"drop": "3"})),
            read_file(),
            read_file(),
            read_file(),
            answer(),
        ])
        .await;
    let host = runner.host().clone();
    let last = runner.report.requests.last().unwrap().clone();
    let prompt = last.usage.prompt_tokens.unwrap();
    // Well below the head's execute threshold (64,350 of 99,000).
    assert!(prompt < 50_000, "prompt {prompt}");
    // The drop is queued, not applied.
    assert_eq!(
        seen(&host, 3)
            .as_deref()
            .map(|text| text.starts_with("§3§")),
        Some(true)
    );
    let offered_before = runner.provider().client.offered.lock().unwrap().len();

    // The runner's next notice reports a larger window for the same model
    // (a catalog refresh, or a configured limit raised). Nothing else
    // changed, and the prompt cache is still warm, so the runner sent no
    // ride (its `compaction.ride` call before a request that rewrites the
    // cache anyway, which would give ck-mc free rebuild permission).
    let newest = host
        .entries()
        .last()
        .map(|entry| Cursor::new(entry.ordinal, entry.mid.clone(), entry.digest.clone()));
    let mut conditions =
        Conditions::new(ModelRef::new("test", "test-model"), 120_000, 1_000, free());
    conditions.last_prompt_tokens = Some(prompt);
    let mut notice = NoticeRequest::new(10_000, conditions);
    notice.newest = newest;
    notice.applied_view = host.applied_view().view.map(|view| view.applied());
    let provider = runner.provider();
    let module = provider.module();
    assert_eq!(
        module.notice(&provider.route.session, notice),
        Ok(NoticeAnswer::Received)
    );
    module.idle(&provider.route.session).await.unwrap();

    let offered = provider.client.offered.lock().unwrap().clone();
    assert_eq!(
        offered.len(),
        offered_before,
        "a window that grew at {:.0}% usage made ck-mc hand over view(s) {:?}",
        prompt as f64 / 1190.0,
        &offered[offered_before..]
    );
}

/// `ctx_keep` records what to keep, and the next notice builds the view that
/// keeps only that, the first message and the protected tail (spec 2 KP3:
/// "everything else goes ... It lands whatever the usage"). But when none of
/// the listed tags can be kept (not found, or each over the cap), the
/// recorded list is empty, and the next notice's `forget_missing` removes an
/// empty keep list before the keep is built (`session.rs` `forget_missing`:
/// `if kept.is_empty() { self.pending_keep = None }`). No view is built,
/// while the tool told the model "Keeping only your task and the newest
/// items. ... Everything else before this call is removed before your next
/// step." The model carries on believing its context was freed.
///
/// Passes when such a keep still lands: the next notice hands over a view
/// that drops what precedes the protected tail, here the first read's result
/// (tag 3) and the sentence before it (tag 2).
#[tokio::test]
async fn a_keep_that_names_no_keepable_tag_still_clears_the_context() {
    let mut runner = start(config("worker"), None).await;
    // Tags: task 1; reads 2/3, 4/5 and 6/7; the ctx_keep step 8/9. The
    // protected tail starts at tag 5 (the newest three tool calls).
    runner
        .play(&[
            user("Review the module."),
            read_file(),
            read_file(),
            read_file(),
            model_calls(
                "ctx_keep",
                json!({"tags": "999", "note": "Reviewed a.rs three times; next, write the report."}),
            ),
            answer(),
            answer(),
        ])
        .await;
    let report = &runner.report;
    assert!(report.call_errors.is_empty(), "{:?}", report.call_errors);
    let host = runner.host();
    // The keep was accepted: its answer says what the next step will see.
    let keep_answer = host
        .entries()
        .iter()
        .flat_map(|entry| entry.parts.clone())
        .find_map(|part| match part.body {
            PartBody::Tool(tool) if tool.name == "ctx_keep" => tool.output,
            _ => None,
        })
        .expect("the ctx_keep call has a result");
    assert!(
        keep_answer.starts_with("Keeping only your task and the newest items."),
        "{keep_answer}"
    );
    let offered = runner.provider().client.offered.lock().unwrap().clone();
    assert!(
        !offered.is_empty() && host.applied_version().is_some(),
        "the keep was dropped: no view was handed over (offered {offered:?}), so tag 3 \
         still shows as {:?}",
        seen(host, 3)
    );
    assert_ne!(seen(host, 2).as_deref(), Some("§2§ Reading the next file."));
    assert!(
        seen(host, 3).is_none() || seen(host, 3).as_deref() == Some(placeholder(3).as_str()),
        "{:?}",
        seen(host, 3)
    );
}
