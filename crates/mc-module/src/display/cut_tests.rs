use super::*;

fn note(db: &ContextDb, text: &str) -> i64 {
    db.add_session_note(
        &NoteScope {
            harness: HOST.into(),
            session: CHAT.into(),
            project: Some(PROJECT.into()),
        },
        text,
        None,
        1,
    )
    .unwrap()
}

#[tokio::test]
async fn targeted_preview_excludes_partial_notes_at_independent_line_and_escape_limits() {
    let Fixture {
        _dir,
        handler,
        mut events,
        note_id,
    } = Fixture::new();
    let db = handler.module.store_db().unwrap();
    let first = note_id.parse::<i64>().unwrap();
    let line_body = format!(
        "START-LINE-STRADDLE\n{}\nEND-LINE-STRADDLE",
        "é\n".repeat(2300)
    );
    let byte_body = format!(
        "START-BYTE-STRADDLE {} END-BYTE-STRADDLE",
        "é\\\"".repeat(10_000)
    );
    assert!(line_body.len() < 51_200 && line_body.lines().count() > 2_000);
    assert!(byte_body.len() < 51_200 && byte_body.lines().count() == 1);
    assert!(serde_json::to_string(&byte_body).unwrap().len() > 51_200);
    let line_id = note(db, &line_body);
    let byte_id = note(db, &byte_body);
    let last_id = note(db, "SUFFIX-NOTE");
    let mut harness = ModuleHarness::start(|_| handler, []).await;
    let direct = direct(&mut harness).await;
    let pin = pin("ctx_note", false);

    for (key, ids, kind) in [
        ("preview-lines", vec![first, line_id, last_id], "LINE"),
        ("preview-bytes", vec![first, byte_id, last_id], "BYTE"),
        // A clipped last note makes the list incomplete. Omit readIds so the app
        // shows the stored reply instead of fetching just the first note.
        ("preview-last", vec![first, line_id], "LINE"),
    ] {
        let input = json!({"action":"read","note_ids":ids});
        let original = request(&mut harness, direct, named("ctx_note", input.clone())).await;
        let reply = request(
            &mut harness,
            direct,
            tool_input("ctx_note", input, key, &pin),
        )
        .await;
        assert_eq!(reply.body, original.body);
        assert!(reply.body.len() <= 51_200);
        let value = result(&reply);
        let text = text(&value);
        assert!(text.contains("A current session note."));
        assert!(text.contains(&format!("START-{kind}-STRADDLE")));
        assert!(!text.contains(&format!("END-{kind}-STRADDLE")));
        assert!(!text.contains("SUFFIX-NOTE"));
        assert!(text.contains("omitted from this read"));
        assert!(text.lines().count() <= 2_000);
        let body = record(&mut events, key, &pin).await;
        assert_record(
            ToolView::Note,
            &body,
            json!({"outcome":"success","action":"read","effect":"none","ids":note_id,"count":1,"status":"active"}),
        );
        let detail = write(&mut events, key, &pin, "detail").await;
        assert_eq!(detail["items"].as_array().unwrap().len(), 1);
        assert_eq!(detail["items"][0]["id"], note_id);
        assert!(!detail.to_string().contains("STRADDLE"));
    }
    assert!(events.try_recv().is_err());
    harness.shutdown().await;
}

#[tokio::test]
async fn memory_list_pages_follow_the_delivered_rows_and_detail_cut_does_not_change_the_count() {
    let Fixture {
        _dir,
        handler,
        mut events,
        ..
    } = Fixture::configured(
        |db, _, _, _| {
            db.with_connection(|conn| {
                for id in 1..=105 {
                    memory(conn, id, PROJECT, &format!("Short fixture {id}"), 1);
                }
                let content = "é\\\"🌿".repeat(80);
                for id in 106..=210 {
                    memory(
                        conn,
                        id,
                        PROJECT,
                        &format!("{content} Not shown after the preview {id}"),
                        1,
                    );
                }
            })
        },
        history,
        |_| crate::pass::Settings::default().into(),
    );
    let mut harness = ModuleHarness::start(|_| handler, []).await;
    let direct = project_direct(&mut harness, &_dir).await;
    let pin = pin("ctx_memory", false);
    let views = discover(&mut harness, direct, std::slice::from_ref(&pin)).await;
    let mut page_ids = Vec::<String>::new();

    for (key, offset, budget) in [
        ("wide", 0, 16384),
        ("small-detail", 0, 200),
        ("byte-page", 105, 16384),
    ] {
        let input = json!({"action":"list","offset":offset});
        let old = request(&mut harness, direct, named("ctx_memory", input.clone())).await;
        let reply = request(
            &mut harness,
            direct,
            tool_input("ctx_memory", input, key, &pin),
        )
        .await;
        assert_eq!(reply.body, old.body);
        assert!(reply.body.len() <= 51_200);
        let body = result(&reply);
        let visible: Vec<_> = text(&body)
            .lines()
            .filter_map(|line| {
                let (id, _) = line.split_once(" | ")?;
                id.parse::<usize>().ok()
            })
            .collect();
        assert_eq!(
            visible,
            (offset + 1..=offset + visible.len()).collect::<Vec<_>>()
        );
        assert!(text(&body).ends_with(&format!("Next page: offset={}.", offset + visible.len())));
        if offset == 0 {
            assert_eq!(visible.len(), 100);
        } else {
            assert!(!visible.is_empty() && visible.len() < 100);
            assert!(text(&body).contains("🌿"));
            assert!(!text(&body).contains("Not shown after the preview"));
        }

        let limits = DisplayLimits::new(4096, budget, 0, 0);
        assert!(
            describe(&mut events)
                .await
                .respond(Some(json!({"tool_display":limits})))
                .await
        );
        let body = write(&mut events, key, &pin, "record").await;
        assert_eq!(body["count"], visible.len());
        assert_eq!(summary(manifest(&views, &pin), &body), "Listed memories");
        let expected = visible.iter().map(usize::to_string).collect::<Vec<_>>();
        assert_eq!(
            body.get("readIds"),
            (visible.len() <= 50).then(|| json!(expected)).as_ref()
        );
        if visible.len() > 64 {
            assert!(body.get("ids").is_none());
        }
        let detail = write(&mut events, key, &pin, "detail").await;
        let ids: Vec<_> = detail["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, expected[..ids.len()]);
        if key == "wide" {
            page_ids = expected;
        } else if key == "small-detail" {
            assert_eq!(expected, page_ids);
            assert!(ids.len() < expected.len());
            assert_eq!(detail["truncated"], true);
            assert_eq!(detail["omittedItems"], expected.len() - ids.len());
        } else {
            assert_eq!(ids.len(), expected.len());
        }
    }
    assert!(events.try_recv().is_err());
    harness.shutdown().await;
}

#[tokio::test]
async fn expansion_pages_rejoin_to_the_stored_history_and_only_report_the_selected_message() {
    let source = (0..2250)
        .map(|line| format!("é item {line} \\\"\n"))
        .collect::<String>()
        + "SUFFIX OF HISTORY";
    assert!(source.len() < 51_200 && source.lines().count() > 2_000);
    let Fixture {
        _dir,
        handler,
        mut events,
        ..
    } = Fixture::configured(
        |_, _, _, durable| {
            durable.compaction = Some((
                crate::preset::features(catalog::Preset::Head.as_str()).unwrap(),
                Conditions::new(
                    ModelRef::new("fixture", "model"),
                    100_000,
                    1_000,
                    provider_rules(),
                ),
            ));
        },
        |client, key| {
            client.test_runner_entries = Some((
                key.clone(),
                ReadPage::new(vec![words(2, &source)], Head::new()),
            ));
        },
        |_| crate::pass::Settings::default().into(),
    );
    let mut harness = ModuleHarness::start(|_| handler, []).await;
    let direct = direct(&mut harness).await;
    let pin = pin("ctx_expand", false);
    let views = discover(&mut harness, direct, std::slice::from_ref(&pin)).await;
    let mut offset = 0;
    let mut recovered = String::new();
    for (key, more) in [("page-one", true), ("page-two", false)] {
        let input = json!({"message":2,"offset":offset});
        let baseline = request(&mut harness, direct, named("ctx_expand", input.clone())).await;
        let reply = request(
            &mut harness,
            direct,
            tool_input("ctx_expand", input.clone(), key, &pin),
        )
        .await;
        assert_eq!(reply.body, baseline.body);
        assert!(reply.body.len() <= 51_200);
        let reply = result(&reply);
        let output = text(&reply);
        let body = record(&mut events, key, &pin).await;
        assert_record(
            ToolView::Expand,
            &body,
            json!({"outcome":"success","action":"ctx_expand","effect":"none",
            "fromMessage":2,"toMessage":2,"firstMessage":2,"lastMessage":2,"returned":1,
            "count":1,"offset":offset,"more":more,"cut":more}),
        );
        assert!(output.lines().count() <= 2_000);
        if more {
            let (prefix, next) = output
                .rsplit_once("Continue with ctx_expand(message=2, offset=")
                .unwrap();
            offset = prefix.lines().count();
            assert_eq!(next, format!("{offset})"));
            assert!(!prefix.contains("SUFFIX OF HISTORY"));
            recovered.push_str(prefix);
        } else {
            assert!(output.ends_with("SUFFIX OF HISTORY"));
            recovered.push_str(output);
        }
        samples::assert_expansion_page(manifest(&views, &pin), &input, output, body);
    }
    assert_eq!(
        recovered,
        format!("[2] A (assistant) — full recovery:\n\n  [text]\n{source}")
    );
    assert!(events.try_recv().is_err());
    harness.shutdown().await;
}

#[tokio::test]
async fn middle_cut_keeps_the_complete_suffix_ranges_but_not_straddling_ids() {
    const FIRST_SKIP: u64 = 1_000_000_000;
    const LAST_SKIP: u64 = FIRST_SKIP + 998;
    let Fixture {
        _dir,
        handler,
        mut events,
        ..
    } = Fixture::configured(
        |_, _, _, durable| {
            durable.compaction = Some((
                crate::preset::features(catalog::Preset::Head.as_str()).unwrap(),
                Conditions::new(
                    ModelRef::new("fixture", "model"),
                    100_000,
                    1_000,
                    provider_rules(),
                ),
            ));
        },
        |client, key| {
            let entries = [
                words(1, "A retained fixture prefix."),
                words(2, "Queue this part."),
            ]
            .into_iter()
            .chain((FIRST_SKIP..=LAST_SKIP).enumerate().map(|(index, tag)| {
                let mut entry = words(index as u64 + 3, " ");
                entry.parts[0].tag = Some(tag);
                entry
            }))
            .collect();
            client.test_runner_entries = Some((key.clone(), ReadPage::new(entries, Head::new())));
        },
        |_| crate::pass::Settings::default().into(),
    );
    let mut harness = ModuleHarness::start(|_| handler, []).await;
    let direct = direct(&mut harness).await;
    let pin = pin("ctx_reduce", false);
    let input = json!({"drop":format!("2,{FIRST_SKIP}-{LAST_SKIP}")});
    let reply = request(
        &mut harness,
        direct,
        tool_input("ctx_reduce", input, "middle-cut", &pin),
    )
    .await;
    let visible = result(&reply);
    let visible = text(&visible);
    assert!(reply.body.len() <= 51_200);
    let item = |tag| format!("§{tag}§ is provider framing, nothing to reclaim");
    let full = format!(
        "1 tag stamped. Skipped: {}.",
        (FIRST_SKIP..=LAST_SKIP)
            .map(item)
            .collect::<Vec<_>>()
            .join("; ")
    );
    assert!(full.len() > 51_200 && full.lines().count() == 1);
    let (left, rest) = visible.split_once("\n[… ").unwrap();
    let (removed, right) = rest
        .split_once(" bytes omitted here to fit the tool result limit …]\n")
        .unwrap();
    assert!(full.starts_with(left));
    assert!(full.ends_with(right));
    assert_eq!(
        removed.parse::<usize>().unwrap(),
        full.len() - left.len() - right.len()
    );
    let survivors: Vec<_> = (FIRST_SKIP..=LAST_SKIP)
        .filter(|tag| {
            let line = item(*tag);
            left.contains(&line) || right.contains(&line)
        })
        .map(|tag| tag.to_string())
        .collect();
    let lost: Vec<_> = (FIRST_SKIP..=LAST_SKIP)
        .filter(|tag| !survivors.contains(&tag.to_string()))
        .collect();
    assert_eq!(survivors.last().unwrap(), &LAST_SKIP.to_string());
    assert!(lost.len() > 2);
    let sentinel = lost[lost.len() / 2];
    assert!(!visible.contains(&sentinel.to_string()));

    let limits = DisplayLimits::new(4096, 262_144, 0, 0);
    assert!(
        describe(&mut events)
            .await
            .respond(Some(json!({"tool_display":limits})))
            .await
    );
    let body = write(&mut events, "middle-cut", &pin, "record").await;
    assert_record(
        ToolView::Reduce,
        &body,
        json!({"outcome":"partial","effect":"applied","action":"drop",
        "count":1,"ranges":"2","skipped":survivors.len(),"skipReasons":"provider_framing"}),
    );
    let detail = write(&mut events, "middle-cut", &pin, "detail").await;
    let ranges: Vec<_> = detail["skipped"]
        .as_array()
        .unwrap()
        .iter()
        .map(|skip| skip["range"].as_str().unwrap())
        .collect();
    assert_eq!(ranges, survivors);
    assert!(events.try_recv().is_err());
    harness.shutdown().await;
}
