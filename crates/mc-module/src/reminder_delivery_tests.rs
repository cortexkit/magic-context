use super::*;
use crate::client::RunnerClient;
use crate::runner_capabilities::RunnerCapabilities;
use cortexkit_role_llm_runner::delivery_order::Mode;
use serde_json::json;

const ROUTINE: &str = "mc.ctx_reduce.gentle.n0.h0.v3";
const CEILING: &str = "mc.ctx_reduce.ceiling.n0.h0.v3";
const T0: u64 = 1_795_042_320_000;
const EXPIRES: u64 = T0 + 1_800_000;

fn assert_only_expiry_added(actual: SendRequest, before: &SendRequest) {
    let before = serde_json::to_string(before).unwrap();
    let expected = before.replacen(
        r#","template":"#,
        &format!(r#","expires_at_ms":{EXPIRES},"template":"#),
        1,
    );
    assert_eq!(serde_json::to_string(&actual).unwrap(), expected);
}

fn describe(modes: Value) -> Value {
    json!({
        "capabilities": ["delivery_order", "notice_keep", "message_marks", "cache_policy"],
        "delivery_order_modes": modes,
    })
}

fn old_send(id: &str, mode: Mode) -> SendRequest {
    SendRequest::template(
        "send-id",
        &DeliveryOrder::new(vec![mode])
            .with_dedupe_key("kind")
            .with_template(TemplateUse::new(id, "digest", Default::default())),
    )
}

async fn assert_sends(description: Value, cleared: bool) {
    crate::clock_note::set_test_now(Some(T0));
    let (session, client, _, _, _) = fixture();
    client
        .descriptions
        .lock()
        .unwrap()
        .push_back(Ok(description));
    for template in crate::nudges::templates() {
        let id = template.id.as_str();
        let fallback =
            if id == crate::nudges::KEEP_TEMPLATE || id.starts_with("mc.ctx_reduce.ceiling.") {
                Mode::Steer
            } else {
                Mode::ToolResult
            };
        let (actual, _) = session
            .reminder(
                &client,
                "send-id".into(),
                TemplateUse::new(id, "digest", Default::default()),
                "kind",
            )
            .await;
        let expected = if cleared {
            SendRequest::template(
                "send-id",
                &DeliveryOrder::new(vec![Mode::TurnSystemCleared, fallback])
                    .with_dedupe_key("kind")
                    .with_template(TemplateUse::new(id, "digest", Default::default())),
            )
        } else {
            old_send(id, fallback)
        };
        assert_only_expiry_added(actual, &expected);
    }
    crate::clock_note::set_test_now(None);
}

#[tokio::test]
async fn a_runner_naming_cleared_system_gets_preferred_lists() {
    assert_sends(
        describe(json!(["turn_system_cleared", "tool_result", "steer"])),
        true,
    )
    .await;
}

#[tokio::test]
async fn other_runners_get_byte_identical_old_sends() {
    assert_sends(json!({"capabilities": ["delivery_order"]}), false).await;
    for modes in [
        Value::Null,
        json!(["turn_system", "tool_result", "steer"]),
        json!(["future_mode"]),
    ] {
        assert_sends(describe(modes), false).await;
    }
}

#[tokio::test]
async fn setup_withdraws_clearing_system_support_before_the_next_send() {
    crate::clock_note::set_test_now(Some(T0));
    let (session, client, _, _, _) = fixture();
    client.descriptions.lock().unwrap().extend([
        Ok(describe(json!(["turn_system_cleared"]))),
        Ok(describe(json!(["tool_result", "steer"]))),
    ]);
    assert!(client.turn_system_cleared(&session.key).await);
    client.runner_setup(&session.key.runner);
    for (id, fallback) in [
        (ROUTINE, Mode::ToolResult),
        (CEILING, Mode::Steer),
        (crate::nudges::KEEP_TEMPLATE, Mode::Steer),
    ] {
        let (actual, _) = session
            .reminder(
                &client,
                "send-id".into(),
                TemplateUse::new(id, "digest", Default::default()),
                "kind",
            )
            .await;
        assert_only_expiry_added(actual, &old_send(id, fallback));
    }
    crate::clock_note::set_test_now(None);
}

#[tokio::test]
async fn reconnect_withdraws_clearing_system_support() {
    let cache = RunnerCapabilities::default();
    assert!(
        cache
            .turn_system_cleared("runner", 1, async {
                Ok(describe(json!(["turn_system_cleared"])))
            })
            .await
    );
    let cleared = cache
        .turn_system_cleared("runner", 2, async {
            Ok(describe(json!(["tool_result", "steer"])))
        })
        .await;
    for (id, expected) in [
        (ROUTINE, json!(["tool_result"])),
        (CEILING, json!(["steer"])),
        (crate::nudges::KEEP_TEMPLATE, json!(["steer"])),
    ] {
        assert_eq!(
            serde_json::to_value(crate::nudges::delivery(id, cleared)).unwrap(),
            expected
        );
    }
}

#[tokio::test]
async fn cleared_and_unknown_delivery_modes_leave_keep_sweep_enabled() {
    let (mut session, client, route, mut request, settings) = fixture();
    client
        .descriptions
        .lock()
        .unwrap()
        .push_back(Ok(describe(json!(["turn_system_cleared", "future_mode"]))));
    *client.entries.lock().unwrap() = notice_and_tool_entries();
    request.newest = client.entries.lock().unwrap().last().map(cursor);
    session
        .setup(&client, &settings, &route, &request, session.features)
        .await;
    assert!(session.notice_keep);
    assert!(client.turn_system_cleared(&session.key).await);
    assert!(
        client
            .capabilities
            .cache_policy(&session.key.runner, 1, async {
                panic!("the same describe must serve every feature")
            })
            .await
    );
    for _ in 0..2 {
        session.conditions.last_prompt_tokens = Some(65_000);
        let (view, _) = session.build(&settings, None, true, None);
        if let Some(view) = view {
            session.accept(view);
        }
        session.conditions.last_prompt_tokens = Some(10_000);
        session.end_pressure_stay_below(&settings, Standing::Current);
    }
    assert!(session
        .latest
        .as_ref()
        .unwrap()
        .edits
        .iter()
        .any(|edit| matches!(&edit.op,
        EditOp::Replace { mid, field, value, .. }
        if mid == "old-notice" && field == "text" && value == "[dropped §1§]")));
}

const OLD_CEILING: &str = "mc.ctx_reduce.ceiling.many.h2.v1";
const MID_CEILING: &str = "mc.ctx_reduce.ceiling.n0.h2.v2";
const NEW_CEILING: &str = "mc.ctx_reduce.ceiling.n0.h2.v3";
const FALLBACK_LOG: &str = "the runner's plan predates this build's reminder templates";

pub(super) fn ceiling_transcript() -> Vec<Entry> {
    use cortexkit_role_compaction::part::{ToolPart, ToolStatus};
    use cortexkit_role_compaction::tokens::PartTokens;

    let mut entries = vec![text(1, "task")];
    for (ordinal, output) in [(2, 60_000), (3, 10_000), (4, 1_000), (5, 1_000), (6, 1_000)] {
        let body = PartBody::Tool(ToolPart::new(
            format!("c{ordinal}"),
            "read",
            json!({}),
            ToolStatus::Completed,
        ));
        let mut part = Part::new("p", body).with_tag(ordinal);
        part.tokens = Some(PartTokens::tool(1, output));
        entries.push(Entry::new(
            ordinal,
            format!("m{ordinal}"),
            Role::Assistant,
            ordinal,
            vec![part],
        ));
    }
    entries
}

fn send_refusal(body: Value) -> crate::client::ClientError {
    crate::transport::send_refusal_from_wire_for_test(&serde_json::to_vec(&body).unwrap())
}

pub(super) fn template_refusal() -> crate::client::ClientError {
    send_refusal(json!({"code":"invalid_params", "message":"cannot render",
        "detail":{"field":"template"}}))
}

fn sent_ids(client: &Client) -> Vec<String> {
    client
        .sent
        .lock()
        .unwrap()
        .iter()
        .map(|request| {
            request
                .delivery_order()
                .unwrap()
                .unwrap()
                .template
                .unwrap()
                .id
        })
        .collect()
}

#[tokio::test]
async fn session_keep_only_plan_gets_the_keep_request_without_reduce_reminders() {
    let (mut session, client, route, mut request, settings) = fixture();
    request.preset = "session".into();
    let entries = ceiling_transcript();
    request.newest = entries.last().map(cursor);
    *client.entries.lock().unwrap() = entries.clone();
    let features = crate::preset::features(&request.preset).unwrap();
    session
        .setup(&client, &settings, &route, &request, features)
        .await;
    // Keep the explicit counts the fixture uses to reach the stamping ceiling.
    session.index = Index::default();
    session.index.extend_counted(entries, Some("test"));
    session.remind(&client, &settings, false, false).await;
    session.ask_for_keep_if_short(&client, &settings, 0).await;
    assert_eq!(sent_ids(&client), [crate::nudges::KEEP_TEMPLATE]);
}

#[tokio::test(start_paused = true)]
async fn fallback_is_cached_until_setup_or_one_monotonic_hour_and_logged_hourly() {
    use std::time::Duration;

    let (mut session, client, route, mut request, settings) = fixture();
    let entries = ceiling_transcript();
    session.index.extend_counted(entries.clone(), Some("test"));
    request.newest = entries.last().map(cursor);
    *client.entries.lock().unwrap() = entries;
    let (_, logs) = crate::test_log::logged_async(async {
        client
            .send_refusals
            .lock()
            .unwrap()
            .extend([template_refusal(), template_refusal()]);
        session.remind(&client, &settings, false, false).await;
        assert_eq!(sent_ids(&client), [NEW_CEILING, MID_CEILING, OLD_CEILING]);
        assert!(session.nudges.ceiling_sent);

        // When the point before which summaries replace raw messages moves
        // (the last argument), a new ceiling cycle starts. The session still
        // remembers the refusal, so it sends the v1 form without trying v3 or v2.
        session.remind(&client, &settings, false, true).await;
        assert_eq!(sent_ids(&client)[3..], [OLD_CEILING]);

        session
            .setup(&client, &settings, &route, &request, session.features)
            .await;
        client
            .send_refusals
            .lock()
            .unwrap()
            .extend([template_refusal(), template_refusal()]);
        session.remind(&client, &settings, false, true).await;
        assert_eq!(
            sent_ids(&client)[4..],
            [NEW_CEILING, MID_CEILING, OLD_CEILING]
        );

        tokio::time::advance(Duration::from_secs(3_599)).await;
        session.remind(&client, &settings, false, true).await;
        assert_eq!(sent_ids(&client)[7..], [OLD_CEILING]);

        tokio::time::advance(Duration::from_secs(1)).await;
        client
            .send_refusals
            .lock()
            .unwrap()
            .extend([template_refusal(), template_refusal()]);
        session.remind(&client, &settings, false, true).await;
        assert_eq!(
            sent_ids(&client)[8..],
            [NEW_CEILING, MID_CEILING, OLD_CEILING]
        );
    })
    .await;
    assert_eq!(logs.matches(FALLBACK_LOG).count(), 2, "{logs}");
    assert!(!logs.contains("session.send failed"), "{logs}");
}

#[tokio::test]
async fn refused_v1_after_refused_v3_and_v2_warns_and_does_not_mark_ceiling_sent() {
    let (mut session, client, _, _, settings) = fixture();
    session
        .index
        .extend_counted(ceiling_transcript(), Some("test"));
    client.send_refusals.lock().unwrap().extend([
        template_refusal(),
        template_refusal(),
        crate::client::ClientError::refused("blocked", "refused the v1 reminder"),
    ]);
    let (_, logs) =
        crate::test_log::logged_async(session.remind(&client, &settings, false, false)).await;
    assert_eq!(sent_ids(&client), [NEW_CEILING, MID_CEILING, OLD_CEILING]);
    assert!(!session.nudges.ceiling_sent);
    assert_eq!(logs.matches("session.send failed").count(), 1, "{logs}");
    assert!(logs.contains("refused the v1 reminder"), "{logs}");
}

#[tokio::test]
async fn refused_v2_after_refused_v3_warns_without_reaching_v1() {
    let (mut session, client, _, _, settings) = fixture();
    session
        .index
        .extend_counted(ceiling_transcript(), Some("test"));
    client.send_refusals.lock().unwrap().extend([
        template_refusal(),
        crate::client::ClientError::refused("blocked", "refused the v2 reminder"),
    ]);
    let (_, logs) =
        crate::test_log::logged_async(session.remind(&client, &settings, false, false)).await;
    assert_eq!(sent_ids(&client), [NEW_CEILING, MID_CEILING]);
    assert!(!session.nudges.ceiling_sent);
    assert_eq!(logs.matches("session.send failed").count(), 1, "{logs}");
    assert!(logs.contains("refused the v2 reminder"), "{logs}");
}

#[tokio::test]
async fn detail_less_runner_messages_fall_back_only_on_invalid_params() {
    for (code, message, detail, fallback) in [
        (
            "invalid_params",
            "cannot render the sender's template: UnknownTemplate",
            None,
            true,
        ),
        (
            "invalid_params",
            "the send's template cannot render",
            None,
            true,
        ),
        (
            "invalid_params",
            "the send's template cannot render",
            Some(json!({"field":"delivery"})),
            false,
        ),
        (
            "invalid_params",
            "the send's template cannot render",
            Some(json!({})),
            false,
        ),
        (
            "not_permitted",
            "the send's template cannot render",
            Some(json!({"field":"template"})),
            false,
        ),
        ("invalid_params", "unknown delivery", None, false),
    ] {
        let (mut session, client, _, _, settings) = fixture();
        session
            .index
            .extend_counted(ceiling_transcript(), Some("test"));
        let mut body = json!({"code":code, "message":message});
        if let Some(detail) = detail {
            body["detail"] = detail;
        }
        client
            .send_refusals
            .lock()
            .unwrap()
            .push_back(send_refusal(body));
        session.remind(&client, &settings, false, false).await;
        assert_eq!(
            sent_ids(&client),
            if fallback {
                vec![NEW_CEILING, MID_CEILING]
            } else {
                vec![NEW_CEILING]
            }
        );
        assert_eq!(session.nudges.ceiling_sent, fallback);
    }
}

/// A reminder that Model Runner keeps while the credential vault restarts, and
/// gives up after five minutes, never reached the agent: neither answer may
/// count as delivered.
#[test]
fn a_reminder_that_waited_for_the_credential_vault_is_not_settled() {
    for name in [
        "waiting.session_send",
        "waiting.session_send_status",
        "ended.session_send",
        "ended.session_send_status",
    ] {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("testdata/broca-vault-wait-v1")
            .join(format!("{name}.json"));
        let mut body: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        let reply: SendReply = serde_json::from_value(body["result"].take()).unwrap();
        assert!(
            !crate::session::reminders::settles_a_reminder(&reply),
            "{name}"
        );
    }
}

/// What Thalamus recorded with the real Antigravity agent: a reminder rode a
/// tool's result. The reminder is no word of the tool's, the receipt settles
/// the send, and the page is one this module reads without a difference.
#[tokio::test]
async fn antigravitys_recorded_reminder_settles_and_leaves_the_tools_words_alone() {
    let sample = |name: &str| -> Value {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("testdata/thalamus/antigravity-notices-v1")
            .join(format!("{name}.reply.json"));
        let mut body: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        body["result"].take()
    };
    for (name, settled) in [
        ("session-send-note", false),
        ("session-send-status-waiting", false),
        ("session-send-status-delivered", true),
    ] {
        let reply: SendReply = serde_json::from_value(sample(name)).unwrap();
        assert_eq!(
            crate::session::reminders::settles_a_reminder(&reply),
            settled,
            "{name}"
        );
    }

    let page = serde_json::to_vec(&sample("session-entries")).unwrap();
    let page = crate::transport::decode_session_entries("sample", &page).unwrap();
    let mut index = crate::index::Index::default();
    assert_eq!(
        index.extend_counted(page.entries.clone(), page.token_family.as_deref()),
        crate::index::Extend::Continued
    );
    for entry in &page.entries {
        let digest = cortexkit_role_compaction::read::entry_digest(
            entry.role.clone(),
            entry.notice.as_ref(),
            &entry.parts,
        );
        assert_eq!(entry.digest, digest, "{}", entry.ordinal);
    }
    let PartBody::Tool(call) = &page.entries[1].parts[1].body else {
        panic!("the reply's second part is its call");
    };
    assert_eq!(call.output.as_deref(), Some("ECHO_RECOVERED"));
    assert_eq!(
        crate::search::messages::content_of(&page.entries[1]),
        "I will echo the sample text."
    );

    // This harness takes no system note, so a routine reminder waits for a
    // tool's result, and the note of the time doesn't ask for one either.
    let cache = RunnerCapabilities::default();
    assert!(
        !cache
            .turn_system_cleared("runner/antigravity", 1, async {
                Ok(sample("role-describe"))
            })
            .await
    );
    let clock = cache
        .clock_note_delivery("runner/antigravity", 1, async { unreachable!("kept") })
        .await;
    assert_eq!(clock, Some(crate::clock_note::delivery(false)));
}
