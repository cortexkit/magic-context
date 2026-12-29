use super::*;
use cortexkit_role_tool_provider::result::{
    legacy_model_visible_bytes, legacy_model_visible_lines, model_visible_bytes,
    model_visible_lines, ContentPart, ToolResult, MAX_MODEL_VISIBLE_BYTES, MAX_MODEL_VISIBLE_LINES,
};
use serde_json::json;

fn assert_size(tool: &str, text: &str) {
    let mut result = ToolResult::new(vec![ContentPart::text(text)]);
    result.is_error = Some(true);
    let decoded = model_visible_bytes(&result);
    let lines = model_visible_lines(&result);
    let legacy = serde_json::to_value(result).unwrap();
    let legacy_bytes = legacy_model_visible_bytes(&legacy);
    assert!(decoded <= MAX_MODEL_VISIBLE_BYTES, "{tool}: {decoded}");
    assert!(
        legacy_bytes <= MAX_MODEL_VISIBLE_BYTES,
        "{tool}: {legacy_bytes}"
    );
    assert!(lines <= MAX_MODEL_VISIBLE_LINES, "{tool}: {lines} lines");
    assert!(legacy_model_visible_lines(&legacy) <= MAX_MODEL_VISIBLE_LINES);
}

fn large() -> String {
    format!("BEGIN{}END", "🦀界".repeat(30_000))
}

fn many_lines() -> String {
    format!("BEGIN\n{}END", "x\n".repeat(5_000))
}

fn expand_offset(answer: &str, item: &str) -> Option<usize> {
    answer
        .lines()
        .last()?
        .split_once(&format!("ctx_expand({item}=1, offset="))?
        .1
        .strip_suffix(")")?
        .parse()
        .ok()
}

#[tokio::test]
async fn ctx_expand_single_item_continuation_reconstructs_short_lines_and_long_utf8_lines() {
    use cortexkit_role_compaction::part::{ToolPart, ToolStatus};
    for (item, content, tool_part) in [
        ("message", many_lines(), false),
        ("tag", large(), true),
        ("tag", many_lines(), true),
    ] {
        let (mut session, client, _, _, settings) = fixture();
        let mut entry = text(1, "oversized");
        entry.parts[0].body = if tool_part {
            PartBody::Tool(
                ToolPart::new("call-1", "read", json!({}), ToolStatus::Completed)
                    .with_output(content.clone()),
            )
        } else {
            PartBody::Text {
                text: content.clone().into(),
            }
        };
        *client.entries.lock().unwrap() = vec![entry];
        let mut offset = 0;
        let mut lines = Vec::new();
        loop {
            if item == "tag" {
                client.pages.lock().unwrap().push_back(Ok(ReadPage::new(
                    client.entries.lock().unwrap().clone(),
                    Head::new(),
                )));
            }
            let answer = session
                .tool(
                    &client,
                    &settings,
                    "ctx_expand",
                    &json!({(item):1, "offset":offset}),
                )
                .await
                .unwrap();
            assert_size(item, &answer);
            let next = expand_offset(&answer, item);
            let body = if next.is_some() {
                answer.rsplit_once('\n').unwrap().0
            } else {
                &answer
            };
            lines.extend(body.split_terminator('\n').map(str::to_owned));
            let Some(next) = next else { break };
            assert!(next > offset);
            assert_eq!(next, lines.len());
            offset = next;
        }
        assert!(offset > 0);
        let (_, payload) = lines.split_at(3);
        assert_eq!(
            if content.contains('\n') {
                payload.join("\n")
            } else {
                payload.concat()
            },
            content
        );
    }
}

#[tokio::test]
async fn ctx_expand_refuses_offset_for_ranges_and_verbose() {
    let (mut session, client, _, _, settings) = fixture();
    for input in [
        json!({"start":1,"end":2,"offset":0}),
        json!({"message":1,"offset":1,"verbose":true}),
    ] {
        let result = session.tool(&client, &settings, "ctx_expand", &input).await;
        assert!(result.unwrap_err().contains("offset"));
    }
}

#[tokio::test]
async fn ctx_expand_ranges_continue_at_the_next_ordinal_under_the_line_limit() {
    for verbose in [false, true] {
        let (mut session, client, _, _, settings) = fixture();
        let mut entries = Vec::new();
        for i in 1..=3 {
            let mut entry = text(i, &format!("message-{i}"));
            entry.role = Role::User;
            entry.parts = if verbose {
                (0..750)
                    .map(|p| {
                        Part::new(
                            p.to_string(),
                            PartBody::Text {
                                text: format!("ITEM_{i}_{p}").into(),
                            },
                        )
                    })
                    .collect()
            } else {
                let mut part = Part::new(
                    "p",
                    PartBody::Text {
                        text: format!("{}END_{i}", "x\n".repeat(750)).into(),
                    },
                );
                // Parts the model didn't originally see use the full range renderer.
                part.omitted = true;
                vec![part]
            };
            entries.push(entry);
        }
        *client.entries.lock().unwrap() = entries;
        let answer = session
            .tool(
                &client,
                &settings,
                "ctx_expand",
                &json!({"start":1,"end":3,"verbose":verbose}),
            )
            .await
            .unwrap();
        assert_size("range", &answer);
        assert!(answer.contains(if verbose { "ITEM_2_749" } else { "END_2" }));
        assert!(!answer.contains(if verbose { "ITEM_3_0" } else { "END_3" }));
        assert!(answer.contains(if verbose {
            "start=3 end=3 verbose=true"
        } else {
            "start=3 end=3"
        }));
        let rest = session
            .tool(
                &client,
                &settings,
                "ctx_expand",
                &json!({"start":3,"end":3,"verbose":verbose}),
            )
            .await
            .unwrap();
        assert_size("continued range", &rest);
        assert!(rest.contains(if verbose { "ITEM_3_749" } else { "END_3" }));
    }
}

#[tokio::test]
async fn ctx_note_reports_omitted_body_lines_and_keeps_read_guidance() {
    for content in [many_lines(), large()] {
        let (mut session, client, settings, _dir) = stored_fixture();
        let reply = session
            .tool(
                &client,
                &settings,
                "ctx_note",
                &json!({"action":"write", "content":content}),
            )
            .await
            .unwrap();
        let id = reply
            .split_once("note #")
            .unwrap()
            .1
            .split_once('.')
            .unwrap()
            .0
            .parse::<i64>()
            .unwrap();
        let answer = session
            .tool(
                &client,
                &settings,
                "ctx_note",
                &json!({"action":"read", "note_ids":[id]}),
            )
            .await
            .unwrap();
        assert_size("ctx_note body", &answer);
        assert!(answer.contains("BEGIN") && !answer.contains("END"));
        assert!(answer.contains("omitted from this read"));
        assert!(answer.contains("To dismiss a stale note"));
    }
}

#[tokio::test]
async fn ctx_note_glance_paginates_at_the_line_limit() {
    let (mut session, client, settings, _dir) = stored_fixture();
    let scope = crate::context_db::NoteScope {
        harness: session.key.harness.clone(),
        session: session.key.session.clone(),
        project: Some("dir:output-test".into()),
    };
    let db = session.db.as_ref().unwrap();
    let total = MAX_MODEL_VISIBLE_LINES + 100;
    for _ in 0..total {
        // A short title and age let the row count hit the line limit first.
        db.add_session_note(&scope, "n", None, i64::MAX).unwrap();
    }
    let sql = db.with_connection(crate::sql_work::SqlWork::watch);
    let answer = session
        .tool(
            &client,
            &settings,
            "ctx_note",
            &json!({"action":"read", "limit":total}),
        )
        .await
        .unwrap();
    assert_size("ctx_note glance", &answer);
    assert!(
        sql.take().rows <= (MAX_MODEL_VISIBLE_LINES + 5) as u64,
        "asking for an oversized page must not fetch titles that cannot fit"
    );
    let next: usize = answer
        .split_once("offset=")
        .unwrap()
        .1
        .split_once(')')
        .unwrap()
        .0
        .parse()
        .unwrap();
    assert_eq!(
        next,
        MAX_MODEL_VISIBLE_LINES - 6,
        "two heading lines and two lines per footer"
    );
    let count = answer
        .lines()
        .filter(|line| line.starts_with('#') && !line.starts_with("##"))
        .count();
    assert_eq!(next, count);
    let rest = session
        .tool(
            &client,
            &settings,
            "ctx_note",
            &json!({"action":"read", "offset":next}),
        )
        .await
        .unwrap();
    assert!(rest.starts_with(&format!("## Notes\n\n#{} · ", total - next)));
}

#[tokio::test]
async fn ctx_reduce_and_keep_fit_multiline_invalid_tags() {
    for (tool, args) in [
        ("ctx_reduce", json!({"drop":many_lines()})),
        ("ctx_keep", json!({"tags":many_lines(),"note":"next"})),
    ] {
        let (mut session, client, _, _, settings) = fixture();
        session.index_ready = true;
        let answer = session
            .tool(&client, &settings, tool, &args)
            .await
            .unwrap_or_else(|e| e);
        assert_size(tool, &answer);
        assert!(answer.contains("Invalid integer") && answer.contains("omitted here"));
    }
}

#[tokio::test]
async fn ctx_memory_archive_receipt_fits_multiline_reason() {
    let (mut session, client, settings, _dir) = stored_fixture();
    let saved = session.tool(&client, &settings, "ctx_memory", &json!({"action":"write", "category":"PROJECT_RULES", "content":"this fact is no longer true"})).await.unwrap();
    let id = saved
        .split_once("[ID: ")
        .unwrap()
        .1
        .split_once(']')
        .unwrap()
        .0
        .parse::<i64>()
        .unwrap();
    let answer = session
        .tool(
            &client,
            &settings,
            "ctx_memory",
            &json!({"action":"archive", "ids":[id], "reason":many_lines()}),
        )
        .await
        .unwrap();
    assert_size("ctx_memory archive", &answer);
    assert!(answer.contains(&format!("Archived memory [ID: {id}]")));
    assert!(answer.contains("omitted here"));
}

#[tokio::test]
async fn ctx_search_fits_a_multiline_query_echo() {
    let (mut session, client, settings, _dir) = stored_fixture();
    let answer = session
        .tool(
            &client,
            &settings,
            "ctx_search",
            &json!({"query":many_lines(), "sources":["note"]}),
        )
        .await
        .unwrap();
    assert_size("ctx_search query", &answer);
    assert!(answer.starts_with("No results found"));
    assert!(answer.contains("omitted here"));
}

fn stored_fixture() -> (Session, Client, Settings, tempfile::TempDir) {
    let (mut session, client, _, _, settings) = fixture();
    let dir = tempfile::tempdir().unwrap();
    session.db = Some(Arc::new(
        ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap(),
    ));
    session.project = Some(crate::route::Project {
        id: "dir:output-test".into(),
        root: dir.path().to_str().unwrap().into(),
    });
    (session, client, settings, dir)
}

#[tokio::test]
async fn ctx_expand_largest_single_items_fit_without_changing_the_transcript() {
    let (mut session, client, _, _, settings) = fixture();
    let content = large();
    let mut entry = text(1, "oversized");
    entry.parts[0].body = PartBody::Text {
        text: content.clone().into(),
    };
    *client.entries.lock().unwrap() = vec![entry];
    for input in [
        json!({"tag":1}),
        json!({"message":1}),
        json!({"start":1,"end":1}),
    ] {
        if input.get("tag").is_some() {
            client.pages.lock().unwrap().push_back(Ok(ReadPage::new(
                client.entries.lock().unwrap().clone(),
                Head::new(),
            )));
        }
        let answer = session
            .tool(&client, &settings, "ctx_expand", &input)
            .await
            .unwrap();
        assert!(answer.contains("BEGIN"));
        assert!(answer.contains("ctx_expand("));
        assert_size("ctx_expand", &answer);
    }
    let entries = client.entries.lock().unwrap();
    assert!(matches!(&entries[0].parts[0].body, PartBody::Text { text } if text == &content));
}

#[tokio::test]
async fn ctx_expand_range_stops_at_message_boundary_and_continues() {
    let (mut session, client, _, _, settings) = fixture();
    // The token renderer always admits its first merged line, which can
    // contain several consecutive messages from the same role.
    let mut entries = vec![text(1, "one"), text(2, "two"), text(3, "three")];
    for (i, entry) in entries.iter_mut().enumerate() {
        entry.role = Role::User;
        entry.parts[0].body = PartBody::Text {
            text: format!("MESSAGE_{} {} END_{}", i + 1, " hello".repeat(4_200), i + 1).into(),
        };
    }
    let token_only = crate::summary::chunk::build(&entries, 15_000, session.counter()).unwrap();
    assert_eq!(
        token_only.validation.end_index, 3,
        "fixture must hit the byte cap before the token cap"
    );
    *client.entries.lock().unwrap() = entries;
    let answer = session
        .tool(
            &client,
            &settings,
            "ctx_expand",
            &json!({"start":1,"end":3}),
        )
        .await
        .unwrap();
    assert!(
        answer.contains("END_2"),
        "{}",
        &answer[answer.len().saturating_sub(500)..]
    );
    assert!(!answer.contains("MESSAGE_3"));
    assert!(!answer.contains("bytes omitted here"));
    assert!(answer.contains("start=3 end=3"));
    assert_size("ctx_expand range", &answer);
    let rest = session
        .tool(
            &client,
            &settings,
            "ctx_expand",
            &json!({"start":3,"end":3}),
        )
        .await
        .unwrap();
    assert!(rest.contains("MESSAGE_3") && rest.contains("END_3"));
    assert!(!rest.contains("Truncated"));
    assert_size("ctx_expand continued", &rest);
}

#[tokio::test]
async fn ctx_expand_verbose_range_bounds_one_message_with_many_parts() {
    let (mut session, client, _, _, settings) = fixture();
    let mut entry = text(1, "many parts");
    entry.parts = (0..1_000)
        .map(|i| {
            Part::new(
                i.to_string(),
                PartBody::Text {
                    text: "界".repeat(200).into(),
                },
            )
        })
        .collect();
    *client.entries.lock().unwrap() = vec![entry];
    let answer = session
        .tool(
            &client,
            &settings,
            "ctx_expand",
            &json!({"start":1,"end":1,"verbose":true}),
        )
        .await
        .unwrap();
    assert!(answer.contains("Read it with ctx_expand(message=1)"));
    assert_size("ctx_expand verbose", &answer);
}

#[tokio::test]
async fn ctx_note_largest_targeted_read_and_update_fit_and_leave_storage_whole() {
    let (mut session, client, settings, _dir) = stored_fixture();
    let scope = crate::context_db::NoteScope {
        harness: session.key.harness.clone(),
        session: session.key.session.clone(),
        project: Some("dir:output-test".into()),
    };
    let db = session.db.as_ref().unwrap().clone();
    let content = large();
    let ids: Vec<_> = (0..50)
        .map(|_| db.add_session_note(&scope, &content, Some(1), 1).unwrap())
        .collect();
    for input in [
        json!({"action":"read", "note_ids":ids}),
        json!({"action":"update", "note_ids":[ids[0]], "content":content}),
    ] {
        let answer = session
            .tool(&client, &settings, "ctx_note", &input)
            .await
            .unwrap();
        assert!(answer.contains("omitted from this read"));
        assert_size("ctx_note", &answer);
    }
    assert_eq!(
        db.note_in_scope(ids[0], &scope).unwrap().unwrap().content,
        content
    );
}

#[tokio::test]
async fn ctx_memory_largest_get_fits_and_leaves_storage_whole() {
    let (mut session, client, settings, _dir) = stored_fixture();
    let db = session.db.as_ref().unwrap().clone();
    let content = large();
    let ids: Vec<_> = db.with_connection(|conn| {
        (0..20)
            .map(|i| {
                crate::memory_writes::save(
                    conn,
                    &crate::memory_writes::Writer {
                        harness: "mock",
                        session: "s1",
                        project: "dir:output-test",
                        authority: None,
                        line: None,
                    },
                    "PROJECT_RULES",
                    &format!("{i} {content}"),
                )
                .unwrap()
                .memory_id
                .unwrap()
            })
            .collect()
    });
    let answer = session
        .tool(
            &client,
            &settings,
            "ctx_memory",
            &json!({"action":"get", "ids":ids}),
        )
        .await
        .unwrap();
    assert!(answer.contains("omitted from this read"));
    assert_size("ctx_memory", &answer);
    db.with_connection(|conn| {
        assert_eq!(
            crate::memory_writes::get_memory(conn, ids[0])
                .unwrap()
                .unwrap()
                .content,
            format!("0 {content}")
        );
    });
}

#[tokio::test]
async fn ctx_search_largest_query_echo_fits() {
    let (mut session, client, settings, _dir) = stored_fixture();
    let scope = crate::context_db::NoteScope {
        harness: session.key.harness.clone(),
        session: session.key.session.clone(),
        project: Some("dir:output-test".into()),
    };
    for i in 0..25 {
        session
            .db
            .as_ref()
            .unwrap()
            .add_session_note(
                &scope,
                &format!("needle {i} {}", "🦀".repeat(1_000)),
                Some(1),
                i,
            )
            .unwrap();
    }
    let ranked = session
        .tool(
            &client,
            &settings,
            "ctx_search",
            &json!({"query":"needle", "sources":["note"], "limit":25}),
        )
        .await
        .unwrap();
    assert!(ranked.starts_with("Found 25 results"), "{ranked}");
    assert_size("ctx_search 25 ranked hits", &ranked);
    let answer = session
        .tool(
            &client,
            &settings,
            "ctx_search",
            &json!({"query":large(), "sources":["note"]}),
        )
        .await
        .unwrap();
    assert!(answer.contains("bytes omitted here"));
    assert!(answer.contains("BEGIN") && answer.contains("END"));
    assert_size("ctx_search", &answer);
}

fn maximal_tags(session: &mut Session) -> String {
    let mut entry = text(1, "framing");
    entry.role = Role::Assistant;
    entry.parts = (0..crate::reduce::MAX_RANGE)
        .map(|i| {
            let mut part = Part::new(
                i.to_string(),
                PartBody::Text {
                    text: String::new().into(),
                },
            );
            part.tag = Some(u64::MAX - i);
            part
        })
        .collect();
    let tags = entry
        .parts
        .iter()
        .map(|part| part.tag.unwrap().to_string())
        .collect::<Vec<_>>()
        .join(",");
    session.index = crate::index::Index::default();
    session.index.extend([entry]);
    session.index_ready = true;
    tags
}

#[tokio::test]
async fn ctx_reduce_largest_skipped_tag_list_fits() {
    let (mut session, client, _, _, settings) = fixture();
    let tags = maximal_tags(&mut session);
    let answer = session
        .tool(&client, &settings, "ctx_reduce", &json!({"drop":tags}))
        .await
        .unwrap();
    assert!(answer.contains("bytes omitted here"));
    assert_size("ctx_reduce", &answer);
}

#[tokio::test]
async fn ctx_keep_largest_tag_list_fits() {
    let (mut session, client, _, _, settings) = fixture();
    let tags = maximal_tags(&mut session);
    let answer = session
        .tool(
            &client,
            &settings,
            "ctx_keep",
            &json!({"tags":tags, "note":large()}),
        )
        .await
        .unwrap();
    assert!(!answer.contains("bytes omitted here"));
    assert_size("ctx_keep", &answer);
    assert_eq!(session.pending_keep.as_ref().unwrap().len(), 1_000);
}

#[tokio::test]
async fn oversized_tool_error_body_is_bounded() {
    let (mut session, client, _, _, settings) = fixture();
    session.index_ready = true;
    let error = session
        .tool(
            &client,
            &settings,
            "ctx_keep",
            &json!({"tags":large(), "note":"next"}),
        )
        .await
        .unwrap_err();
    assert!(error.contains("bytes omitted here"));
    assert_size("tool error", &error);
}
