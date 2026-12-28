use super::*;

fn stored_summary(
    conn: &rusqlite::Connection,
    session: &str,
    start: i64,
    end: i64,
    title: &str,
    tiers: (&str, &str),
) {
    conn.execute("INSERT INTO compartments (session_id,harness,sequence,start_message,end_message,title,content,p1,created_at)
        VALUES (?1,'mock',?2,?2,?3,?4,?5,?6,1)", params![session,start,end,title,tiers.0,tiers.1]).unwrap();
}

#[tokio::test]
async fn history_shown_opens_only_the_listed_citations_and_origins() {
    for sessions in [vec!["session-p"], vec!["session-p2", "session-p"]] {
        let fixture = Fixture::new();
        let conn = fixture.open_frozen();
        stored_summary(
            &conn,
            "session-p",
            5,
            8,
            "Later record",
            ("A different conclusion.", ""),
        );
        stored_summary(
            &conn,
            "session-p",
            9,
            12,
            "Unread record",
            ("Not in the supplied text.", ""),
        );
        conn.execute("UPDATE memories SET source_session_id='session-p', source_ordinals_json='[[1,4]]' WHERE id=7", []).unwrap();
        drop(conn);

        let label = if sessions.len() == 1 { "" } else { "s2:" };
        let listed = format!("{label}5-8");
        let unlisted = format!("{label}9-12");
        let mut spec = fixture.spec_value();
        spec["history_sessions"] = json!(sessions);
        spec["history_shown"] = json!([format!("{label}01-04"), listed]);
        spec["tools"] = json!(["submit"]);
        let lab = Arc::new(Lab::load(fixture.start(&spec).await.unwrap(), None).unwrap());

        let cite = |reference: &str| {
            let mut item = verdict(2, "Current history supports the memory.");
            item["evidence"] =
                json!([{"kind":"history","ref":reference,"shows":"A later decision."}]);
            json!({"verdicts":[item]})
        };
        let error = lab
            .clone()
            .tool("submit", cite(&unlisted))
            .await
            .unwrap_err();
        assert!(
            error.contains(&format!(
                "you cited history ref {unlisted} but did not open it"
            )),
            "{error}"
        );
        lab.clone().tool("submit", cite(&listed)).await.unwrap();
        for action in ["rewrite", "retire"] {
            let mut item = removal(7, action);
            reasoning(&mut item);
            if action == "rewrite" {
                item["new_text"] = json!("What the project does now.");
            }
            lab.clone()
                .tool("submit", json!({"verdicts":[item]}))
                .await
                .unwrap();
            assert_eq!(fixture.output("verdicts.json")[0]["verdict"], action);
        }
    }
}

#[tokio::test]
async fn history_shown_empty_or_absent_leaves_the_origin_unopened() {
    for explicit in [false, true] {
        let fixture = Fixture::new();
        let conn = fixture.open_frozen();
        conn.execute("UPDATE memories SET source_session_id='session-p', source_ordinals_json='[[1,4]]' WHERE id=7", []).unwrap();
        drop(conn);
        let mut spec = fixture.spec_value();
        spec["history_sessions"] = json!(["session-p"]);
        if explicit {
            spec["history_shown"] = json!([]);
        }
        let lab = Arc::new(Lab::load(fixture.start(&spec).await.unwrap(), None).unwrap());
        let mut item = removal(7, "retire");
        reasoning(&mut item);
        let error = lab
            .tool("submit", json!({"verdicts":[item]}))
            .await
            .unwrap_err();
        assert!(
            error.contains("read this memory's origin summary (1-4) with history_read"),
            "{error}"
        );
    }
}

#[tokio::test]
async fn history_shown_rejects_bad_references_when_loading_the_spec() {
    let several = "use one of these refs: s1:1-4, s2:1-4";
    for (reference, reason) in [
        (
            "s1:99-100",
            "no stored summary covers any of these messages",
        ),
        ("s9:1-4", several),
        ("1-4", several),
        (
            "s1:12",
            "must name a stored summary as <label>:<start>-<end>",
        ),
        ("12", "must name a stored summary as <label>:<start>-<end>"),
    ] {
        let fixture = Fixture::new();
        let mut spec = fixture.spec_value();
        spec["history_sessions"] = json!(["session-p", "session-p2"]);
        spec["history_shown"] = json!(["s1:1-4", reference]);
        let Err(error) = fixture.start(&spec).await else {
            panic!("accepted history_shown reference {reference:?}");
        };
        assert!(
            error.contains("history_shown ref")
                && error.contains(reason)
                && error.contains(&format!("{reference:?}")),
            "{error}"
        );
        assert!(
            !fixture.out.exists(),
            "invalid spec reserved an output directory"
        );
    }
}

#[test]
fn history_search_fuses_words_and_meaning_without_hiding_the_persons_message() {
    use crate::search::{lab::History, sources::Semantic};
    let fixture = Fixture::new();
    let conn = fixture.open_frozen();
    let query = "How does the scheduler prevent duplicating periodic cleanup requests?";
    stored_summary(&conn, "session-p", 20, 21, "Conjecture", (query, ""));
    stored_summary(
        &conn,
        "session-p",
        30,
        31,
        "Lease",
        ("A lease serializes cleanup in the background.", ""),
    );
    stored_summary(
        &conn,
        "session-p2",
        30,
        31,
        "Literal",
        ("unique_refresh_guard", ""),
    );
    index_message(&conn, "session-p", 30, "user", query, 1000);
    let vector = [1.0, 0.0];
    conn.execute("INSERT INTO compartment_chunk_embeddings (compartment_id,session_id,project_path,harness,window_index,start_ordinal,end_ordinal,chunk_hash,model_id,dims,vector,created_at)
                  SELECT id,session_id,'p',harness,0,30,31,'hash','model',2,?1,1 FROM compartments WHERE title='Lease'", [crate::embedding::encode(&vector)]).unwrap();
    let semantic = Semantic {
        vector: &vector,
        model_id: "model",
        chunk_model_id: "model",
    };
    let history = History::load(&conn, "p", None).unwrap();
    let answer = history
        .search(&conn, &json!({"query":query}), Some(semantic))
        .unwrap();
    let summaries = group(&answer, "Summaries");
    assert!(
        summaries
            .lines()
            .next()
            .unwrap()
            .contains("match=lexical+semantic title=Lease"),
        "{answer}"
    );
    assert!(
        group(&answer, "The person's messages").contains("ref=s1:30"),
        "{answer}"
    );
    let exact = history
        .search(&conn, &json!({"query":"unique_refresh_guard"}), None)
        .unwrap();
    assert!(
        group(&exact, "Summaries")
            .lines()
            .next()
            .unwrap()
            .contains("title=Literal"),
        "{exact}"
    );
}

#[test]
fn ordinary_message_lane_and_fused_history_keep_their_fixture_output() {
    use crate::search::{self, messages, sources::Semantic};
    let fixture = Fixture::new();
    let conn = fixture.open_frozen();
    index_message(&conn, "session-p", 2, "assistant", "sharedterm advice", 900);
    let vector = [1.0, 0.0];
    conn.execute("INSERT INTO compartment_chunk_embeddings (compartment_id,session_id,project_path,harness,window_index,start_ordinal,end_ordinal,chunk_hash,model_id,dims,vector,created_at)
                  VALUES (1,'session-p','p','mock',0,1,4,'hash','model',2,?1,1)", [crate::embedding::encode(&vector)]).unwrap();
    let semantic = Semantic {
        vector: &vector,
        model_id: "model",
        chunk_model_id: "model",
    };
    let mut coverage = messages::Coverage::default();
    let reach = messages::reach(
        &conn,
        &mut coverage,
        &crate::storage_name::StorageName::own("mock", "session-p"),
        None,
    );
    let short = messages::search_at(
        &conn,
        &crate::storage_name::StorageName::own("mock", "session-p"),
        &messages::Query {
            text: "sharedterm",
            limit: 3,
            probes: &[],
            dates: None,
            visible: None,
        },
        &[3],
        4,
        true,
        &reach,
    );
    assert_eq!(
        short,
        vec![vec![messages::MessageHit {
            number: 2,
            message_id: "session-p-2".into(),
            role: "assistant".into(),
            content: "sharedterm advice".into(),
            score: 1.0
        }]]
    );
    let scope = search::Scope {
        harness: "mock",
        session: "session-p",
        project: Some("p"),
        workspace: None,
        agent: None,
        memory_reader: Default::default(),
        cutoff: 4,
        visible_messages: None,
        visible_summaries: Vec::new(),
        seen: &BTreeMap::new(),
        memory_enabled: false,
        git_commits_enabled: false,
        git_repository: None,
        semantic: Some(semantic),
    };
    let prepared = search::prepare(
        &conn,
        &mut coverage,
        &scope,
        &json!({"query":"sharedterm","sources":["message"]}),
        None,
    )
    .unwrap();
    let answer = search::reply(&scope, prepared);
    assert_eq!(answer, concat!(
        "Found 1 result for \"sharedterm\":\n\n",
        // The best hit by words, so it scores 1.00 and not the meaning's 0.80.
        "[1] [message] score=1.00 compartment_id=1 range=1-4 match=hybrid title=A frozen summary\n",
        "Snippet: sharedterm advice\n\n",
        "Message history: 1 raw-message match is newer than the last compartment boundary (already in your context)."
    ));
}

#[tokio::test]
async fn history_excerpt_chars_limits_every_group_without_changing_default() {
    async fn search(cap: Option<usize>) -> (String, String, String) {
        let fixture = Fixture::new();
        let conn = fixture.open_frozen();
        let body = format!("sharedterm {}", "é".repeat(500));
        conn.execute(
            "UPDATE compartments SET content=?1 WHERE session_id='session-p'",
            [&body],
        )
        .unwrap();
        conn.execute("UPDATE memories SET content=?1 WHERE id=7", [&body])
            .unwrap();
        conn.execute(
            "DELETE FROM message_fts_rowid_map WHERE session_id='session-p'",
            [],
        )
        .unwrap();
        conn.execute(
            "DELETE FROM message_history_fts WHERE session_id='session-p'",
            [],
        )
        .unwrap();
        index_message(&conn, "session-p", 2, "user", &body, 1000);
        index_message(&conn, "session-p", 3, "assistant", &body, 1000);
        conn.execute("INSERT INTO git_commits (sha, project_path, short_sha, message, author, committed_at, indexed_at)
            VALUES ('abc123', 'p', 'abc123', ?1, 'author', 32503680000000, 1000)", [&body]).unwrap();
        drop(conn);
        let mut spec = fixture.spec_value();
        spec["history_sessions"] = json!(["session-p"]);
        spec["tools"] = json!(["history_search", "history_read", "memory_search"]);
        spec["rerank"] = json!(false);
        if let Some(cap) = cap {
            spec["history_excerpt_chars"] = json!(cap);
        }
        let lab = Arc::new(Lab::load(fixture.start(&spec).await.unwrap(), None).unwrap());
        let history = lab
            .clone()
            .tool(
                "history_search",
                json!({"query":"sharedterm","include_agent":true}),
            )
            .await
            .unwrap();
        let read = lab
            .clone()
            .tool("history_read", json!({"ref":"1-4"}))
            .await
            .unwrap();
        let memory = lab
            .tool("memory_search", json!({"query":"7"}))
            .await
            .unwrap();
        (history, read, memory)
    }

    let default = search(None).await;
    let full = search(Some(400)).await;
    assert_eq!(default, full);
    let short = search(Some(80)).await;
    for title in [
        "Summaries",
        "The person's messages",
        "Agent messages",
        "Commits",
    ] {
        let full = group(&default.0, title);
        let short = group(&short.0, title);
        let (full_head, full_body) = full.trim_end().split_once('\n').unwrap();
        let (short_head, short_body) = short.trim_end().split_once('\n').unwrap();
        let short_body = short_body.strip_prefix("Snippet: ").unwrap_or(short_body);
        assert_eq!(full_head, short_head, "{title}");
        assert!(full_body.chars().count() > 80, "{title}: {full_body}");
        assert_eq!(
            short_body,
            format!("sharedterm {}…", "é".repeat(68)),
            "{title}"
        );
    }
    assert_eq!(default.1, short.1, "history_read");
    assert_eq!(default.2, short.2, "memory_search");

    for bad_cap in [79, 401] {
        let fixture = Fixture::new();
        let mut spec = fixture.spec_value();
        spec["history_excerpt_chars"] = json!(bad_cap);
        let Err(error) = fixture.start(&spec).await else {
            panic!("accepted history_excerpt_chars {bad_cap}");
        };
        assert!(
            error.contains("history_excerpt_chars must be between 80 and 400"),
            "{error}"
        );
    }
}

#[tokio::test]
async fn history_read_round_trips_short_refs_and_dates_in_a_single_session() {
    let fixture = Fixture::new();
    let frozen = fixture.open_frozen();
    frozen
        .execute(
            "UPDATE compartments SET p1='Frozen detailed tier' WHERE session_id='session-p'",
            [],
        )
        .unwrap();
    drop(frozen);
    let live = ContextDb::open(&fixture.live).unwrap();
    live.with_connection(|conn| {
        conn.execute(
            "UPDATE compartments SET p1='LIVE detailed tier' WHERE session_id='session-p'",
            [],
        )
        .unwrap();
    });
    drop(live);
    let mut spec = fixture.spec_value();
    spec["tools"] = json!(["history_read", "history_search"]);
    spec["history_sessions"] = json!(["session-p"]);
    let lab = Arc::new(Lab::load(fixture.start(&spec).await.unwrap(), None).unwrap());
    let read = |input| lab.clone().tool("history_read", input);
    let by_ref = read(json!({"ref":"  1-4\n"})).await.unwrap();
    assert_eq!(
        by_ref,
        "ref=1-4 date=1970-01-01 title=A frozen summary\nFrozen detailed tier"
    );
    assert_eq!(
        read(json!({"from":"1970-01-01","to":"1970-01-01"}))
            .await
            .unwrap(),
        by_ref
    );
    // The scope has one chat, so a label can't change which summary is meant.
    for reference in ["s1:1-4", "session-p2:1-4", "session-p:1-4", "history:1-4"] {
        assert_eq!(read(json!({"ref":reference})).await.unwrap(), by_ref);
    }
    assert!(read(json!({"ref":"81-83"}))
        .await
        .unwrap_err()
        .contains("no stored summary covers any of these messages"));
    assert!(read(json!({"ref":"first"}))
        .await
        .unwrap_err()
        .contains("<start>-<end>"));
    assert!(
        read(json!({"session":"session-p2","from":"1970-01-01","to":"1970-01-01"}))
            .await
            .is_err()
    );
    assert!(!by_ref.contains("LIVE"));
}

pub async fn history_references_stay_short_from_prompt_to_saved_verdict(install: fn(&mut Client)) {
    for mode in ["single", "explicit", "implicit"] {
        let fixture = Fixture::new().with_transport(install);
        let db = fixture.open_frozen();
        db.execute_batch(
            "UPDATE session_projects SET session_id = CASE session_id WHEN 'session-p' THEN 'ses_Z' ELSE 'ses_A' END WHERE project_path = 'p';
             UPDATE compartments SET session_id = 'ses_Z', created_at = 1000, content = 'sharedterm early summary' WHERE session_id = 'session-p';
             UPDATE compartments SET session_id = 'ses_A', created_at = 2000, content = 'sharedterm late summary' WHERE session_id = 'session-p2';
             UPDATE memories SET source_session_id = CASE id WHEN 7 THEN 'ses_Z' ELSE 'ses_A' END,
                 source_ordinals_json = '[[1,4]]' WHERE id IN (7,2);
             INSERT INTO session_projects (session_id, harness, project_path, updated_at) VALUES ('ses_raw_only', 'mock', 'p', 1);
             INSERT INTO git_commits (sha, project_path, short_sha, message, author, committed_at, indexed_at)
                VALUES ('abc123', 'p', 'abc123', 'sharedterm commit', 'author', 1000, 1000);",
        ).unwrap();
        for session in ["ses_Z", "ses_A", "ses_raw_only"] {
            index_message(
                &db,
                session,
                11,
                "user",
                "sharedterm person's message",
                1000,
            );
            index_message(
                &db,
                session,
                12,
                "assistant",
                "sharedterm agent message",
                1000,
            );
        }
        drop(db);
        let mut spec = fixture.spec_value();
        spec["tools"] = json!([
            "git_read",
            "memory_search",
            "history_search",
            "history_read",
            "submit"
        ]);
        let (prefix, date_label, map, outside) = match mode {
            "single" => {
                spec["history_sessions"] = json!(["ses_Z"]);
                ("", None, json!({"":"ses_Z"}), 1)
            }
            "explicit" => {
                spec["history_sessions"] = json!(["ses_A", "ses_Z"]);
                ("s2:", Some("s2"), json!({"s1":"ses_A","s2":"ses_Z"}), 0)
            }
            _ => ("s1:", Some("s1"), json!({"s1":"ses_Z","s2":"ses_A"}), 0),
        };
        let reference = format!("{prefix}1-4");
        let citation = format!("history:{reference}");
        let mut dates = json!({"from":"1970-01-01","to":"1970-01-01"});
        if let Some(label) = date_label {
            dates["session"] = json!(label);
        }
        let mut verdict = verdict(7, "Spring cleaning");
        verdict["evidence"] = json!([
            {"kind":"history","ref":citation,"shows":"sharedterm early summary"},
            {"kind":"commit","ref":"abc123","shows":"The project commit corroborates the record."}
        ]);
        let client = fixture.run(spec, Ends::LabTools(vec![
            json!({"name":"history_search", "arguments":{"query":"sharedterm","include_agent":true}}),
            json!({"name":"history_read", "arguments":{"ref":format!("  {reference}\n")}}),
            json!({"name":"history_read", "arguments":dates}),
            submit(&[verdict]),
        ])).await;
        let request = fixture.output("request.json");
        assert!(!request.to_string().contains("ses_"), "{request}");
        let prompt = request["first_message"].as_str().unwrap();
        assert!(
            prompt.contains(&format!("origin: ref={reference} date=")),
            "{prompt}"
        );
        assert_eq!(prompt.matches("origin: ref=").count(), 2 - outside);
        assert_eq!(
            prompt.matches("History session labels:").count(),
            usize::from(date_label.is_some())
        );
        if date_label.is_some() {
            assert!(
                prompt.ends_with("History session labels:\ns1: mock\ns2: mock"),
                "{prompt}"
            );
        }

        let tools = request["lab_tools"].as_array().unwrap();
        let schema = &tools
            .iter()
            .find(|tool| tool["name"] == "history_read")
            .unwrap()["input_schema"];
        // The ref-or-dates rule is enforced by the handler, not the schema:
        // Anthropic refuses a top-level oneOf in a tool's input schema.
        assert!(schema.get("oneOf").is_none());
        if date_label.is_some() {
            assert_eq!(schema["properties"]["session"]["enum"], json!(["s1", "s2"]));
        } else {
            assert!(schema["properties"].get("session").is_none());
        }

        let results = client.lab_tool_results.lock().unwrap();
        let search = answer(&results, 0);
        assert!(!search.contains("ses_"), "{search}");
        let summaries = group(search, "Summaries");
        assert!(
            summaries.contains(&format!("ref={reference}\n")),
            "{summaries}"
        );
        assert!(
            !summaries.contains("compartment_id=") && !summaries.contains("range="),
            "{summaries}"
        );
        assert!(group(search, "The person's messages").contains(&format!("ref={prefix}11\n")));
        assert_eq!(
            group(search, "The person's messages")
                .matches("ref=")
                .count(),
            2 - outside
        );
        assert!(group(search, "Agent messages").contains(&format!("ref={prefix}12\n")));
        assert!(group(search, "Commits").contains("ref=abc123\n"));
        let read = answer(&results, 1);
        assert_eq!(read, answer(&results, 2));
        assert_eq!(
            read,
            format!(
                "ref={reference} date=1970-01-01 title=A frozen summary\nsharedterm early summary"
            )
        );
        assert_eq!(fixture.output("run.json")["history_session_map"], map);
        assert_eq!(fixture.output("run.json")["origins_outside_scope"], outside);
        assert_eq!(
            fixture.output("verdicts.json")[0]["evidence"][0]["ref"],
            citation
        );
    }
}

#[tokio::test]
async fn history_read_rejects_ambiguous_missing_and_malformed_refs_in_a_labelled_scope() {
    let fixture = Fixture::new();
    let mut spec = fixture.spec_value();
    spec["tools"] = json!(["history_read"]);
    spec["history_sessions"] = json!(["session-p2", "session-p"]);
    let lab = Arc::new(Lab::load(fixture.start(&spec).await.unwrap(), None).unwrap());
    let several = "use one of these refs: s1:1-4, s2:1-4";
    for (reference, reason) in [
        ("1-4", several),
        ("s3:1-4", several),
        ("session-p:1-4", several),
        ("s2:81-83", "no stored summary covers any of these messages"),
        ("s1:first", "<label>:<start>-<end>; valid labels: s1, s2"),
    ] {
        let error = lab
            .clone()
            .tool("history_read", json!({"ref":reference}))
            .await
            .unwrap_err();
        assert!(error.contains(reason), "{error}");
    }
    let error = lab
        .tool(
            "history_read",
            json!({"session":"session-p","from":"1970-01-01","to":"1970-01-01"}),
        )
        .await
        .unwrap_err();
    assert!(error.contains("valid labels: s1, s2"), "{error}");
}

#[tokio::test]
async fn history_read_caps_pages_and_continues_long_unicode_summaries() {
    let fixture = Fixture::new();
    let conn = fixture.open_frozen();
    let long = format!("{}\n{}", "é".repeat(15_850), "雪".repeat(650));
    for (start, text) in [(20, "Second"), (21, "Third"), (22, "Fourth")] {
        stored_summary(&conn, "session-p", start, start, text, (text, ""));
        index_message(&conn, "session-p", start, "user", text, 1000);
    }
    stored_summary(&conn, "session-p", 30, 30, "Long", ("short tier", &long));
    drop(conn);
    let mut spec = fixture.spec_value();
    spec["tools"] = json!(["history_read"]);
    spec["history_sessions"] = json!(["session-p"]);
    let lab = Arc::new(Lab::load(fixture.start(&spec).await.unwrap(), None).unwrap());
    let read = |input| lab.clone().tool("history_read", input);
    let page = read(json!({"from":"1970-01-01","to":"1970-01-01"}))
        .await
        .unwrap();
    assert_eq!(page.matches("\n\nref=").count(), 2, "{page}");
    assert!(
        page.contains("2 more summaries match. Next: history_read {\"ref\":\"22-22\"}"),
        "{page}"
    );
    let first = read(json!({"ref":"30-30"})).await.unwrap();
    assert!(first.chars().count() <= 16_000);
    let (head, next) = first
        .split_once("\n\nContinue this summary: history_read ")
        .unwrap();
    assert!(head.ends_with('\n'), "cut should be at the nearby line end");
    let next: Value = serde_json::from_str(next).unwrap();
    assert_eq!(next, json!({"ref":"30-30","offset":15_851}));
    let rest = read(next).await.unwrap();
    assert_eq!(
        format!(
            "{}{}",
            head.split_once('\n').unwrap().1,
            rest.split_once('\n').unwrap().1
        ),
        long
    );
}

#[tokio::test]
async fn history_read_wire_limits_preserve_the_exact_summary_offset() {
    use cortexkit_role_tool_provider::result::{
        legacy_model_visible_bytes, model_visible_lines, ContentPart, ToolResult,
        MAX_MODEL_VISIBLE_BYTES, MAX_MODEL_VISIBLE_LINES,
    };
    let fixture = Fixture::new();
    let conn = fixture.open_frozen();
    let bodies = ["x\n".repeat(5_000) + "end", "🦀".repeat(20_000)];
    for (i, body) in bodies.iter().enumerate() {
        let ordinal = 30 + i as i64;
        stored_summary(
            &conn,
            "session-p",
            ordinal,
            ordinal,
            "Long",
            ("short tier", body),
        );
    }
    drop(conn);
    let mut spec = fixture.spec_value();
    spec["tools"] = json!(["history_read"]);
    spec["history_sessions"] = json!(["session-p"]);
    let lab = Arc::new(Lab::load(fixture.start(&spec).await.unwrap(), None).unwrap());
    for (i, expected) in bodies.iter().enumerate() {
        let ordinal = 30 + i;
        let mut input = json!({"ref":format!("{ordinal}-{ordinal}")});
        let mut recovered = String::new();
        loop {
            let reply = lab.clone().tool("history_read", input).await.unwrap();
            let result = ToolResult::new(vec![ContentPart::text(&reply)]);
            assert!(model_visible_lines(&result) <= MAX_MODEL_VISIBLE_LINES);
            assert!(
                legacy_model_visible_bytes(&serde_json::to_value(result).unwrap())
                    <= MAX_MODEL_VISIBLE_BYTES
            );
            let body = reply.split_once('\n').unwrap().1;
            if let Some((head, continuation)) =
                body.split_once("\n\nContinue this summary: history_read ")
            {
                recovered.push_str(head);
                input = serde_json::from_str(continuation).unwrap();
                assert_eq!(input["offset"], recovered.chars().count());
            } else {
                recovered.push_str(body);
                break;
            }
        }
        assert_eq!(&recovered, expected);
    }
}

#[tokio::test]
async fn lab_memory_search_keeps_a_recoverable_next_hit_when_short_lines_fill_the_reply() {
    use cortexkit_role_tool_provider::result::{text_lines, MAX_MODEL_VISIBLE_LINES};
    let fixture = Fixture::new();
    let conn = fixture.open_frozen();
    let content = format!("Begin{}End", "\n".repeat(580));
    for id in 10..=14 {
        conn.execute("INSERT INTO memories (id,level,owner_id,category,origin_category,content,normalized_hash,first_seen_at,created_at,updated_at,last_seen_at)
                      VALUES (?1,'project','p','swe:architecture','ARCHITECTURE',?2,?1,1,1,1,1)", rusqlite::params![id, content]).unwrap();
    }
    drop(conn);
    let lab =
        Arc::new(Lab::load(fixture.start(&fixture.spec_value()).await.unwrap(), None).unwrap());
    let query = (10..=14)
        .map(|id| format!("#{id}"))
        .collect::<Vec<_>>()
        .join(", ");
    let answer = lab
        .clone()
        .tool("memory_search", json!({"query":query,"limit":20}))
        .await
        .unwrap();
    assert!(text_lines(&answer) <= MAX_MODEL_VISIBLE_LINES);
    let next = answer
        .rsplit_once("memory_search(query=\"#")
        .unwrap()
        .1
        .strip_suffix("\").")
        .unwrap()
        .parse::<i64>()
        .unwrap();
    assert_eq!(next, 10 + answer.matches("[memory] id=").count() as i64);
    let rest = lab
        .tool("memory_search", json!({"query":format!("#{next}")}))
        .await
        .unwrap();
    assert!(rest.contains(&format!("[memory] id={next}")));
}

#[tokio::test]
async fn lab_memory_blocks_locate_origins_by_ordinals_then_time_and_omit_unattributable_sources() {
    let fixture = Fixture::new();
    let conn = fixture.open_frozen();
    for (ordinal, timestamp) in [(1, 1000), (4, 2000), (5, 4000), (8, 5000)] {
        index_message(
            &conn,
            "session-p",
            ordinal,
            "user",
            "summary source",
            timestamp,
        );
    }
    stored_summary(&conn, "session-p", 5, 8, "Second summary", ("body", ""));
    conn.execute("INSERT INTO session_projects (session_id,harness,project_path,updated_at) VALUES ('session-p2','other','secret',1)", []).unwrap();
    for (id, session, ordinals, time) in [
        (10, Some("session-p"), Some("[[1,2],[3,4]]"), 4500),
        (11, Some("session-p"), Some("[[1,2],[5,6]]"), 4500),
        (12, Some("session-p"), Some("[[100,101]]"), 4500),
        (13, Some("session-p"), None, 3500),
        (14, None, None, 4500),
        (15, Some("session-p2"), Some("[[1,3]]"), 4500),
        (16, Some("session-p"), None, 500),
    ] {
        conn.execute("INSERT INTO memories (id,level,owner_id,category,origin_category,content,normalized_hash,first_seen_at,created_at,updated_at,last_seen_at,source_session_id,source_ordinals_json)
            VALUES (?1,'project','p','swe:architecture','ARCHITECTURE',?1,?1,1,?2,1,1,?3,?4)", params![id,time,session,ordinals]).unwrap();
    }
    drop(conn);
    let mut spec = fixture.spec_value();
    spec["memory_ids"] = json!([10, 11, 12, 13, 14, 15, 16]);
    fixture.run(spec, Ends::LabTools(vec![])).await;
    let request = fixture.output("request.json");
    let prompt = request["first_message"].as_str().unwrap();
    let mut cases = Vec::new();
    for id in 10..=16 {
        let (_, block) = prompt.split_once(&format!("### Memory {id}\n")).unwrap();
        cases.push(
            block
                .split("### Memory ")
                .next()
                .unwrap()
                .lines()
                .find(|line| line.starts_with("origin:")),
        );
    }
    assert_eq!(
        cases,
        [
            Some("origin: ref=s1:1-4 date=1970-01-01 title=A frozen summary"),
            Some("origin: ref=s1:1-4 date=1970-01-01 title=A frozen summary and later"),
            Some("origin: ref=s1:5-8 date=1970-01-01 title=Second summary"),
            Some("origin: ref=s1:1-4 date=1970-01-01 title=A frozen summary"),
            None,
            None,
            None,
        ]
    );
}

fn removal(id: i64, verdict_name: &str) -> Value {
    let mut result = verdict(id, "Checked the record");
    result["verdict"] = json!(verdict_name);
    result["proof"] = json!("record");
    result
}

fn reasoning(value: &mut Value) {
    value["reasoning"] =
        json!("I checked the summary; a later counterexample would change my view.");
}

fn answer(results: &[Value], index: usize) -> &str {
    results[index]["content"][0]["text"].as_str().unwrap()
}

#[tokio::test]
async fn submit_accepts_shows_as_evidence_and_serves_it_in_the_schema() {
    let fixture = Fixture::new();
    let lab =
        Arc::new(Lab::load(fixture.start(&fixture.spec_value()).await.unwrap(), None).unwrap());
    let mut entry = verdict(7, "Still current");
    entry["evidence"] = json!([{
        "kind":"file", "ref":"src/example.rs:12", "shows":"The pass reads the saved boundary."
    }]);
    lab.clone()
        .tool("submit", json!({"verdicts":[entry]}))
        .await
        .unwrap();
    assert_eq!(fixture.output("verdicts.json"), json!([entry]));

    let schema = &lab
        .tools()
        .iter()
        .find(|tool| tool["name"] == "submit")
        .unwrap()["input_schema"];
    let evidence = &schema["properties"]["verdicts"]["items"]["properties"]["evidence"]["items"];
    assert_eq!(evidence["required"], json!(["kind", "ref", "shows"]));
    assert_eq!(evidence["additionalProperties"], false);
    assert!(evidence["properties"].get("quote").is_none());
    assert_eq!(
        evidence["properties"]["shows"]["description"],
        "One sentence saying what the cited source shows."
    );
}

#[tokio::test]
async fn submit_refuses_quote_as_an_unknown_evidence_field() {
    let fixture = Fixture::new();
    let lab =
        Arc::new(Lab::load(fixture.start(&fixture.spec_value()).await.unwrap(), None).unwrap());
    let mut entry = verdict(7, "Old evidence format");
    entry["evidence"] = json!([{"kind":"file", "ref":"src/example.rs:12", "quote":"Old format"}]);
    let error = lab
        .tool("submit", json!({"verdicts":[entry]}))
        .await
        .unwrap_err();
    assert!(error.contains("unknown field `quote`"), "{error}");
    assert_eq!(fixture.output("verdicts.json"), json!([]));
}

#[tokio::test]
async fn submit_requires_integer_confidence_from_one_to_one_hundred() {
    let fixture = Fixture::new();
    let spec = fixture.spec_value();
    let lab = Arc::new(Lab::load(fixture.start(&spec).await.unwrap(), None).unwrap());
    for confidence in [None, Some(json!(0)), Some(json!(101)), Some(json!(50.5))] {
        let mut entry = verdict(7, "Unaccepted confidence");
        if let Some(value) = confidence {
            entry["confidence"] = value;
        } else {
            entry.as_object_mut().unwrap().remove("confidence");
        }
        let error = lab
            .clone()
            .tool("submit", json!({"verdicts":[entry]}))
            .await
            .unwrap_err();
        assert!(error.contains("confidence"), "{error}");
        assert_eq!(fixture.output("verdicts.json"), json!([]));
    }

    let mut low = verdict(7, "Low confidence");
    low["confidence"] = json!(1);
    let mut high = verdict(2, "High confidence");
    high["confidence"] = json!(100);
    lab.clone()
        .tool("submit", json!({"verdicts":[low,high]}))
        .await
        .unwrap();
    assert_eq!(fixture.output("verdicts.json"), json!([low, high]));

    let tool = lab
        .tools()
        .iter()
        .find(|tool| tool["name"] == "submit")
        .unwrap();
    let schema = &tool["input_schema"]["properties"]["verdicts"]["items"];
    assert!(schema["required"]
        .as_array()
        .unwrap()
        .contains(&json!("confidence")));
    assert_eq!(
        schema["properties"]["confidence"],
        json!({
            "type":"integer", "minimum":1, "maximum":100, "description":"How sure you are that this verdict is right."
        })
    );
}

pub async fn submit_requires_bounded_reasoning_for_removals_but_not_keep_and_refuses_them_alone(
    install: fn(&mut Client),
) {
    let fixture = Fixture::new().with_transport(install);
    let invalid = removal(7, "retire");
    let mut blank = invalid.clone();
    blank["reasoning"] = json!("\t ");
    let mut too_long = invalid.clone();
    too_long["reasoning"] = json!("é".repeat(1201));
    let mut valid = invalid.clone();
    reasoning(&mut valid);
    let keep = verdict(2, "still holds");
    let client = fixture
        .run(
            fixture.spec_value(),
            Ends::LabTools(vec![
                submit(&[invalid, keep.clone()]),
                submit(&[blank]),
                submit(&[too_long]),
                submit(&[valid.clone()]),
            ]),
        )
        .await;
    let replies = client.lab_tool_results.lock().unwrap();
    assert_ne!(replies[0]["isError"], true);
    assert!(answer(&replies, 0).contains("(id 7): reasoning must not be blank"));
    assert!(answer(&replies, 1).contains("reasoning must not be blank"));
    assert!(answer(&replies, 2).contains("reasoning must be at most 1,200 characters"));
    assert_eq!(client.lab_verdicts_after.lock().unwrap()[0], json!([keep]));
    assert_eq!(fixture.output("verdicts.json"), json!([valid, keep]));
}

#[tokio::test]
async fn submit_accepts_not_found_evidence_with_a_free_text_ref() {
    let fixture = Fixture::new();
    let lab =
        Arc::new(Lab::load(fixture.start(&fixture.spec_value()).await.unwrap(), None).unwrap());
    let schema = &lab
        .tools()
        .iter()
        .find(|tool| tool["name"] == "submit")
        .unwrap()["input_schema"];
    let properties =
        &schema["properties"]["verdicts"]["items"]["properties"]["evidence"]["items"]["properties"];
    let mut entry = removal(7, "retire");
    reasoning(&mut entry);
    entry["evidence"] = json!([{
        "kind":"not_found", "ref":"Searched the 0.50 checkout for write_snapshot.", "scope":"repository",
        "shows":"There is no remaining call to write_snapshot."
    }]);
    lab.clone()
        .tool("submit", json!({"verdicts":[entry]}))
        .await
        .unwrap();
    assert_eq!(fixture.output("verdicts.json"), json!([entry]));
    assert_eq!(
        properties["kind"]["enum"],
        json!([
            "file",
            "code",
            "commit",
            "memory",
            "history",
            "doc",
            "not_found"
        ])
    );
    assert_eq!(properties["kind"]["description"], "Type of source being cited. `code` and `file` mean the same. Use not_found when the proof is that something does not exist.");
    assert_eq!(properties["ref"]["description"], "Reference identifying the source, such as a file path, commit ID or memory ID. Cite a summary as history:s2:165002-165159, using the ref you were shown after `history:`. Cite one of the person's messages the same way, with the message's ref. Either must be one you opened with history_read. For not_found, the search you ran and where you ran it.");
}

pub async fn submit_confirmation_off_preserves_the_reply_and_file_shape(install: fn(&mut Client)) {
    let fixture = Fixture::new().with_transport(install);
    let mut retire = removal(7, "retire");
    reasoning(&mut retire);
    let keep = verdict(2, "still relevant");
    let client = fixture
        .run(
            fixture.spec_value(),
            Ends::LabTools(vec![submit(&[retire.clone(), keep.clone()])]),
        )
        .await;
    assert_eq!(
        answer(&client.lab_tool_results.lock().unwrap(), 0),
        "recorded 2; 0 of 2 still open\nEvery verdict is recorded. Answer with the single word done."
    );
    let expected = serde_json::to_string_pretty(&[retire, keep]).unwrap() + "\n";
    assert_eq!(
        fs::read_to_string(fixture.out.join("verdicts.json")).unwrap(),
        expected
    );
}

pub async fn submit_record_challenges_include_bounded_origins_and_relevant_summaries_and_settle_once(
    install: fn(&mut Client),
) {
    let fixture = Fixture::new().with_transport(install);
    let conn = fixture.open_frozen();
    let origin = format!("Origin detail {} not sent", "é".repeat(4050));
    conn.execute(
        "UPDATE compartments SET p1=?1 WHERE session_id='session-p'",
        [&origin],
    )
    .unwrap();
    conn.execute("UPDATE memories SET source_session_id='session-p', source_ordinals_json='[[1,4]]' WHERE id=7", []).unwrap();
    index_message(
        &conn,
        "session-p2",
        50,
        "user",
        "More recorded history",
        86_401_000,
    );
    stored_summary(
        &conn,
        "session-p2",
        50,
        50,
        "Newer decision",
        ("sharedterm from the frozen fixture", ""),
    );
    for id in [10, 11, 12] {
        conn.execute("INSERT INTO memories (id,level,owner_id,category,origin_category,content,normalized_hash,first_seen_at,created_at,updated_at,last_seen_at)
                      VALUES (?1,'project','p','swe:architecture','ARCHITECTURE','sharedterm',?1,1,1,1,1)", [id]).unwrap();
    }
    drop(conn);
    let mut spec = fixture.spec_value();
    spec["memory_ids"] = json!([7, 2, 10, 11]);
    spec["confirm_record_removals"] = json!(true);
    let mut retire = removal(7, "retire");
    let mut merge = removal(2, "merge");
    merge["into"] = json!(12);
    merge["new_text"] = json!("First merge wording");
    let mut repeated = removal(10, "end");
    let mut pending = removal(11, "retire");
    for entry in [&mut retire, &mut merge, &mut repeated, &mut pending] {
        reasoning(entry);
    }
    let mut confirmed = retire.clone();
    confirmed["confirmed"] = json!(true);
    confirmed["evidence"] = json!([{"kind":"history", "ref":"history:s2:1-4", "shows":"I checked the printed origin."}]);
    let mut changed = merge.clone();
    changed["new_text"] = json!("Different merge wording");
    let client = fixture
        .run(
            spec,
            Ends::LabTools(vec![
                submit(&[retire, merge, repeated.clone(), pending]),
                submit(&[confirmed, changed, repeated.clone()]),
                submit(&[repeated]),
            ]),
        )
        .await;
    let replies = client.lab_tool_results.lock().unwrap();
    let initial = answer(&replies, 0);
    assert!(
        initial.starts_with("recorded 4; 4 of 4 still open"),
        "{initial}"
    );
    let first = initial.split("### Memory 2:").last().unwrap_or(initial);
    let first = first
        .split_once("### Memory 7:")
        .unwrap()
        .1
        .split("### Memory 10:")
        .next()
        .unwrap();
    assert!(
        first.contains("Origin:\nref=s2:1-4 date=1970-01-01 title=A frozen summary\nOrigin detail")
    );
    assert_eq!(
        first
            .split_once("\nOrigin detail ")
            .unwrap()
            .1
            .split_once("\n[origin text cut")
            .unwrap()
            .0
            .chars()
            .count(),
        4000 - "Origin detail ".len()
    );
    let snippets = group(first, "Summaries");
    assert_eq!(snippets.matches("Snippet:").count(), 2, "{snippets}");
    assert!(
        snippets.contains("title=Newer decision date=1970-01-02 ref=s1:50-50"),
        "{snippets}"
    );
    let second = answer(&replies, 1);
    assert!(
        second.starts_with("recorded 3; 2 of 4 still open; missing ids: 10, 11"),
        "{second}"
    );
    assert!(!second.contains("confirmation evidence"), "{second}");
    assert!(
        second.contains("\nreplaced: 2, 7, 10\nMemory 10"),
        "{second}"
    );
    assert!(second.ends_with("Memory 10 is unconfirmed. Send the same verdict with `confirmed: true`, or send a different verdict."), "{second}");
    assert_eq!(
        answer(&replies, 2),
        "recorded 1; 1 of 4 still open; missing ids: 11\nreplaced: 10"
    );
    let saved = fixture.output("verdicts.json");
    let states: Vec<_> = saved
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["confirmation"].as_str().unwrap())
        .collect();
    assert_eq!(states, ["confirmed", "changed", "repeated", "unconfirmed"]);
    assert_eq!(saved[1]["new_text"], "Different merge wording");
    assert_eq!(fixture.output("run.json")["missing_ids"], json!([11]));
}

pub async fn submit_record_merge_resent_without_text_is_unchanged(install: fn(&mut Client)) {
    let fixture = Fixture::new().with_transport(install);
    let mut spec = fixture.spec_value();
    spec["confirm_record_removals"] = json!(true);
    let mut merge = removal(7, "merge");
    merge["into"] = json!(2);
    reasoning(&mut merge);
    let mut confirmed = merge.clone();
    confirmed["confirmed"] = json!(true);
    let client = fixture
        .run(
            spec,
            Ends::LabTools(vec![
                submit(&[merge.clone()]),
                submit(&[merge]),
                submit(&[confirmed]),
            ]),
        )
        .await;

    let replies = client.lab_tool_results.lock().unwrap();
    assert!(
        answer(&replies, 0).contains("### Memory 7: confirmation evidence"),
        "{}",
        answer(&replies, 0)
    );
    assert_eq!(answer(&replies, 1), "recorded 1; 2 of 2 still open; missing ids: 7, 2\nreplaced: 7\nMemory 7 is unconfirmed. Send the same verdict with `confirmed: true`, or send a different verdict.");
    assert_eq!(
        answer(&replies, 2),
        "recorded 1; 1 of 2 still open; missing ids: 2\nreplaced: 7"
    );
    let saved = fixture.output("verdicts.json");
    assert_eq!(saved[0]["confirmation"], "confirmed");
    assert!(saved[0].get("new_text").is_none());
}

/// Two chats a reviewer reads, a worker's chat and another project's chat.
/// Ranges that only the last two have must never be found or named.
fn reference_store() -> rusqlite::Connection {
    let conn = ContextDb::fresh_in_memory();
    for (session, project, kind, created, ranges) in [
        (
            "first",
            "p",
            crate::preset::HistorySource::Primary,
            1000,
            vec![(1, 4), (5, 8), (100, 109)],
        ),
        (
            "second",
            "p",
            crate::preset::HistorySource::Primary,
            2000,
            vec![(1, 4), (20, 29), (30, 39)],
        ),
        (
            "worker",
            "p",
            crate::preset::HistorySource::Subagent,
            3000,
            vec![(20, 29), (50, 59), (100, 109)],
        ),
        (
            "outside",
            "secret",
            crate::preset::HistorySource::Primary,
            500,
            vec![(20, 29), (60, 69), (100, 109)],
        ),
    ] {
        conn.execute("INSERT INTO session_projects (session_id,harness,project_path,updated_at) VALUES (?1,'mock',?2,1)", [session, project]).unwrap();
        conn.execute(
            "INSERT INTO session_meta (session_id,harness,is_subagent) VALUES (?1,'mock',?2)",
            params![session, kind.column_value()],
        )
        .unwrap();
        for (start, end) in ranges {
            stored_summary(
                &conn,
                session,
                start,
                end,
                &format!("Work in {session}"),
                (&format!("{session} {start} to {end}"), ""),
            );
        }
        conn.execute(
            "UPDATE compartments SET created_at=?1 WHERE session_id=?2",
            params![created, session],
        )
        .unwrap();
        index_message(&conn, session, 12, "user", "A ruling.", 86_401_000);
    }
    conn
}

/// The nightly keeper's scope, a lab with chosen chats, and a lab with none
/// chosen. The two reading chats are `s1` and `s2` in each.
fn reference_scopes(conn: &rusqlite::Connection) -> [History; 3] {
    let chosen = ["first".to_owned(), "second".to_owned()];
    [
        History::for_keeper(conn, "p").unwrap(),
        History::for_lab(conn, "p", Some(&chosen), false).unwrap(),
        History::for_lab(conn, "p", None, false).unwrap(),
    ]
}

/// What `history_read`, a fact and a verdict's evidence say about one reference.
fn look_up(
    conn: &rusqlite::Connection,
    history: &History,
    reference: &str,
) -> [Result<String, String>; 3] {
    let scope = &history.scope;
    [
        crate::search::lab::history_read(conn, "p", scope, &json!({"ref":reference})).map(|read| {
            let mut opened = read.opened;
            // The person's message comes first: its ref is what was asked for.
            opened.splice(..0, read.opened_person);
            assert!(read.text.contains(&opened[0]), "{}", read.text);
            opened.swap_remove(0)
        }),
        scope.citation(conn, "p", reference),
        scope.verdict_citation(conn, "p", reference),
    ]
}

#[test]
fn a_range_stored_once_in_the_scope_is_found_however_it_is_written() {
    let conn = reference_store();
    for history in reference_scopes(&conn) {
        for reference in [
            "s2:20-29",
            "history:s2:20-29",
            "20-29",
            "history:20-29",
            " history: 20-29\n",
            "s1:20-29",
            "history:s1:20-29",
            "s9:20-29",
            "second:20-29",
        ] {
            for found in look_up(&conn, &history, reference) {
                assert_eq!(found.as_deref(), Ok("s2:20-29"), "{reference:?}");
            }
        }
    }
    let chosen = ["first".to_owned(), "second".to_owned()];
    let shown = ["20-29", "history:s1:30-39", "s1:5-8"].map(str::to_owned);
    assert_eq!(
        HistoryScope::shown_summaries(&conn, "p", Some(&chosen), &shown).unwrap(),
        ["s1:5-8", "s2:20-29", "s2:30-39"].map(str::to_owned).into()
    );
}

#[test]
fn a_range_stored_in_several_chats_is_refused_with_every_proper_reference() {
    let conn = reference_store();
    for history in reference_scopes(&conn) {
        for reference in ["1-4", "history:1-4", "s9:1-4", "worker:1-4"] {
            for refused in look_up(&conn, &history, reference) {
                let error = refused.unwrap_err();
                assert!(
                    error.ends_with("in several chats; use one of these refs: s1:1-4, s2:1-4"),
                    "{error}"
                );
            }
        }
        for reference in ["s1:1-4", "s2:1-4"] {
            for found in look_up(&conn, &history, reference) {
                assert_eq!(found.as_deref(), Ok(reference));
            }
        }
    }
}

#[test]
fn a_message_number_needs_its_label_when_the_scope_has_several_chats() {
    let conn = reference_store();
    // Only one chat still has message 12, and the label is asked for all the same.
    conn.execute(
        "DELETE FROM message_history_fts WHERE session_id='second'",
        [],
    )
    .unwrap();
    for history in reference_scopes(&conn) {
        for reference in ["12", "history:12", "s9:12"] {
            for refused in look_up(&conn, &history, reference) {
                let error = refused.unwrap_err();
                assert!(
                    error.contains("needs the label of its chat, as <label>:12"),
                    "{error}"
                );
            }
        }
        for reference in ["s1:12", "history:s1:12"] {
            for found in look_up(&conn, &history, reference) {
                assert_eq!(found.as_deref(), Ok("s1:12"));
            }
        }
        for refused in look_up(&conn, &history, "s2:12") {
            assert!(refused.unwrap_err().contains("got \"s2:12\""));
        }
    }
    let alone = History::for_lab(&conn, "p", Some(&["first".into()]), false).unwrap();
    for reference in ["12", "history:12"] {
        for found in look_up(&conn, &alone, reference) {
            assert_eq!(found.as_deref(), Ok("12"));
        }
    }
}

#[test]
fn a_range_not_stored_as_one_summary_names_the_summaries_that_overlap_it() {
    let conn = reference_store();
    index_message(&conn, "second", 21, "user", "A dated message.", 86_401_000);
    for n in 0..10 {
        let start = 200 + n * 10;
        stored_summary(&conn, "first", start, start + 9, "Long work", ("Body", ""));
    }
    for history in reference_scopes(&conn) {
        for reference in ["25-34", "s1:25-34", "history:s2:25-34"] {
            let [read, fact, verdict] = look_up(&conn, &history, reference).map(Result::unwrap_err);
            assert_eq!(
                read,
                format!(
                    "history_read ref {reference:?}: these messages are not stored as one summary. Stored summaries that overlap them:\n\
                     ref=s2:20-29 date=1970-01-02 title=Work in second\n\
                     ref=s2:30-39 date=1970-01-02 title=Work in second"
                )
            );
            for cited in [fact, verdict] {
                assert!(
                    cited.ends_with("Stored summaries that overlap them: s2:20-29, s2:30-39"),
                    "{cited}"
                );
            }
        }
        // The named chat's summaries come before the other chat's.
        let [_, _, verdict] = look_up(&conn, &history, "s2:3-21").map(Result::unwrap_err);
        assert!(
            verdict.ends_with(" overlap them: s2:1-4, s2:20-29, s1:1-4, s1:5-8"),
            "{verdict}"
        );

        let [read, _, verdict] = look_up(&conn, &history, "s1:205-295").map(Result::unwrap_err);
        assert_eq!(read.matches("\nref=s1:").count(), 8, "{read}");
        assert!(
            read.ends_with("ref=s1:270-279 date=1970-01-02 title=Long work\nand 2 more"),
            "{read}"
        );
        assert!(verdict.ends_with(", s1:270-279 and 2 more"), "{verdict}");

        for refused in look_up(&conn, &history, "900-901") {
            let error = refused.unwrap_err();
            assert!(
                error.ends_with("no stored summary covers any of these messages"),
                "{error}"
            );
        }
    }
}

#[test]
fn a_chat_outside_the_scope_is_never_found_or_named_in_a_refusal() {
    let conn = reference_store();
    for history in reference_scopes(&conn) {
        // The worker and the other project store this range too.
        for found in look_up(&conn, &history, "100-109") {
            assert_eq!(found.as_deref(), Ok("s1:100-109"));
        }
        for reference in ["50-59", "s1:50-59", "60-69", "s2:60-69", "45-75"] {
            for refused in look_up(&conn, &history, reference) {
                let error = refused.unwrap_err();
                assert!(
                    error.ends_with("no stored summary covers any of these messages"),
                    "{error}"
                );
            }
        }
        let [read, ..] = look_up(&conn, &history, "s2:35-105").map(Result::unwrap_err);
        assert_eq!(read.matches("\nref=").count(), 2, "{read}");
        for hidden in ["worker", "outside", "s3"] {
            assert!(!read.contains(hidden), "{read}");
        }
    }
    // A chat of the project that the lab was not given is outside its scope.
    let chosen = ["first".to_owned(), "worker".to_owned()];
    let history = History::for_lab(&conn, "p", Some(&chosen), false).unwrap();
    for refused in look_up(&conn, &history, "30-39") {
        assert!(refused
            .unwrap_err()
            .ends_with("no stored summary covers any of these messages"));
    }
    // A worker's chat that the lab was given by name is inside it.
    for found in look_up(&conn, &history, "50-59") {
        assert_eq!(found.as_deref(), Ok("s2:50-59"));
    }
    // The keeper still opens a worker's summary by its own label.
    let keeper = History::for_keeper(&conn, "p").unwrap();
    for found in look_up(&conn, &keeper, "s3:50-59") {
        assert_eq!(found.as_deref(), Ok("s3:50-59"));
    }
}

#[tokio::test]
async fn submit_counts_a_differently_written_ref_as_the_summary_it_names() {
    let fixture = Fixture::new();
    let conn = fixture.open_frozen();
    stored_summary(&conn, "session-p", 5, 8, "Later record", ("Body", ""));
    conn.execute("UPDATE memories SET source_session_id='session-p', source_ordinals_json='[[5,8]]' WHERE id=7", []).unwrap();
    drop(conn);
    let mut spec = fixture.spec_value();
    spec["tools"] = json!(["submit", "history_read"]);
    spec["history_sessions"] = json!(["session-p2", "session-p"]);
    let lab = Arc::new(Lab::load(fixture.start(&spec).await.unwrap(), None).unwrap());
    let mut item = removal(7, "retire");
    reasoning(&mut item);
    let fact = |reference: &str| json!({"subject":"Queue","change":"stopped","when":"1970-01-01","ref":reference});
    let send = |input| lab.clone().tool("submit", input);

    let error = send(json!({"verdicts":[item]})).await.unwrap_err();
    assert!(
        error.contains("read this memory's origin summary (s2:5-8)"),
        "{error}"
    );
    item["evidence"] = json!([{"kind":"history","ref":"s1:5-8","shows":"It ended."}]);
    let error = send(json!({"verdicts":[item],"facts":[fact("history:5-8")]}))
        .await
        .unwrap_err();
    assert_eq!(
        error
            .matches("you cited history ref s2:5-8 but did not open it")
            .count(),
        2,
        "{error}"
    );

    lab.clone()
        .tool("history_read", json!({"ref":"history:5-8"}))
        .await
        .unwrap();
    send(json!({"verdicts":[item],"facts":[fact("history:5-8")]}))
        .await
        .unwrap();
    assert_eq!(
        fixture.output("verdicts.json")[0]["evidence"][0]["ref"],
        "history:s2:5-8"
    );
    assert_eq!(
        fixture.output("facts.json"),
        json!([fact("history:s2:5-8")])
    );
}
