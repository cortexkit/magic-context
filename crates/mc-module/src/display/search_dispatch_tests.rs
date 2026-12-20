use super::*;

const QUERY: &str = "moonflower";

fn lexical_settings() -> Config {
    crate::pass::Settings {
        embedding: None,
        rerank: crate::search::rerank::Reranker::Off,
        ..Default::default()
    }
    .into()
}

// Vary only the call key. The keyed request can produce display data, but
// both requests must return the same model reply.
async fn search_both_ways(
    harness: &mut ModuleHarness,
    route: RouteHandle,
    events: &mut mpsc::UnboundedReceiver<Event>,
    source: &str,
    key: &str,
    pin: &str,
) -> Value {
    let input = json!({"query":QUERY,"sources":[source]});
    let unkeyed = request(
        harness,
        route,
        serde_json::to_vec(&pinned("ctx_search", input.clone(), None, pin)).unwrap(),
    )
    .await;
    assert!(events.try_recv().is_err());
    let keyed = request(harness, route, tool_input("ctx_search", input, key, pin)).await;
    assert_eq!(keyed.header.ty, unkeyed.header.ty);
    assert_eq!(keyed.body, unkeyed.body);
    result(&keyed)
}

#[tokio::test]
async fn raw_note_hit_displays_the_emitted_excerpt_without_an_unprovable_span() {
    let prefix = format!("A café sketch {}", "é".repeat(205));
    let body = format!("{prefix} {QUERY} after the preview.");
    let expected_excerpt = format!("{prefix}…");
    let mut id = String::new();
    let Fixture {
        _dir,
        handler,
        mut events,
        ..
    } = Fixture::configured(
        |db, _, _, _| {
            id = db
                .add_session_note(
                    &NoteScope {
                        harness: HOST.into(),
                        session: CHAT.into(),
                        project: Some(PROJECT.into()),
                    },
                    &body,
                    None,
                    4_102_444_800_000,
                )
                .unwrap()
                .to_string();
        },
        history,
        |_| lexical_settings(),
    );
    let mut harness = ModuleHarness::start(|_| handler, []).await;
    let route = project_direct(&mut harness, &_dir).await;
    let pin = pin("ctx_search", false);
    let key = "raw-note-without-span";

    let reply = search_both_ways(&mut harness, route, &mut events, "note", key, &pin).await;
    let reply = text(&reply);
    let mut lines = reply.lines();
    assert_eq!(lines.next(), Some("Found 1 result for \"moonflower\":"));
    assert_eq!(lines.next(), Some(""));
    let heading = lines.next().unwrap();
    assert!(heading.starts_with("[1] [note] score="), "{reply}");
    assert!(heading.contains(&format!(" id=#{id} status=active ")));
    assert_eq!(lines.next(), Some(expected_excerpt.as_str()));
    assert!(!reply.contains("after the preview"));

    assert_record(
        ToolView::Search,
        &record(&mut events, key, &pin).await,
        json!({"outcome":"success","action":"ctx_search","effect":"none","shown":1,"total":1,"count":1}),
    );
    let detail = write(&mut events, key, &pin, "detail").await;
    validate_detail(detail.as_object().unwrap()).unwrap();
    assert_eq!(detail["hits"].as_array().unwrap().len(), 1);
    assert_eq!(detail["hits"][0]["source"], "note");
    assert_eq!(detail["hits"][0]["locator"], json!({"id":id}));
    // The full note matched by words, but the only occurrence is after the
    // clipping point. Do not invent a highlight in the emitted description.
    assert_eq!(
        detail["groups"],
        json!([{"title":format!("Note {id}"),"lines":[{"text":expected_excerpt,"how":"words"}]}])
    );
    assert!(events.try_recv().is_err());
    harness.shutdown().await;
}

#[tokio::test]
async fn search_counts_an_already_visible_memory_without_sending_its_detail() {
    let memory_text = format!("The {QUERY} grows by the gate.");
    let Fixture {
        _dir,
        handler,
        mut events,
        ..
    } = Fixture::configured(
        |db, _, _, saved| {
            db.with_connection(|conn| memory(conn, 7, PROJECT, &memory_text, 1));
            saved.baseline = Some(Arc::new(crate::summary::head::Baseline {
                through_sequence: -1,
                seen: [(7, memory_text)].into(),
                ..Default::default()
            }));
        },
        history,
        |_| lexical_settings(),
    );
    let mut harness = ModuleHarness::start(|_| handler, []).await;
    let route = project_direct(&mut harness, &_dir).await;
    let pin = pin("ctx_search", false);
    let key = "already-visible-memory";
    let reply = search_both_ways(&mut harness, route, &mut events, "memory", key, &pin).await;
    assert_reply(
        &reply,
        "No hidden results found for \"moonflower\".\n\nMemories: 1 match found, all already visible in your project-memory block (ids 7).",
        false,
    );
    assert_record(
        ToolView::Search,
        &record(&mut events, key, &pin).await,
        json!({"outcome":"success","action":"ctx_search","effect":"none","shown":0,"total":0,"hiddenVisible":1}),
    );
    // The single sender must finish the previous call before describing this
    // one. Any wrongly emitted detail would arrive before the next record.
    let fence = "after-suppressed-memory";
    let reply = request(
        &mut harness,
        route,
        tool_input(
            "ctx_search",
            json!({"query":QUERY,"sources":["note"]}),
            fence,
            &pin,
        ),
    )
    .await;
    assert_eq!(reply.header.ty, FrameType::Response);
    assert_record(
        ToolView::Search,
        &record(&mut events, fence, &pin).await,
        json!({"outcome":"success","action":"ctx_search","effect":"none","shown":0,"total":0}),
    );
    assert!(events.try_recv().is_err());
    harness.shutdown().await;
}
