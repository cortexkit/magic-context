use super::*;

#[test]
fn search_admits_whole_ranked_hits_before_byte_and_line_caps() {
    use cortexkit_role_tool_provider::result::{
        legacy_model_visible_bytes, model_visible_lines, ContentPart, ToolResult,
        MAX_MODEL_VISIBLE_BYTES, MAX_MODEL_VISIBLE_LINES,
    };
    let scope = Scope {
        harness: "mock",
        session: "s1",
        project: None,
        workspace: None,
        agent: None,
        memory_reader: crate::memory_profile::visibility::Reader::for_session(None),
        cutoff: i64::MAX,
        visible_messages: None,
        visible_summaries: Vec::new(),
        seen: &BTreeMap::new(),
        memory_enabled: true,
        git_commits_enabled: false,
        git_repository: None,
        semantic: None,
    };
    for content in ["雪".repeat(9_000), "x\n".repeat(1_100)] {
        let hits = (1..=3)
            .map(|id| {
                Hit::Chunk(ChunkHit {
                    compartment_id: id,
                    title: "Needle".into(),
                    start: id,
                    end: id,
                    window: (id, id),
                    message_window: false,
                    score: 1.0 / id as f64,
                    match_type: "lexical",
                    snippet: (id > 1).then(|| content.clone()),
                })
            })
            .collect();
        let answer = reply(
            &scope,
            Prepared {
                query: "needle".into(),
                hits,
                pool: vec![],
                texts: vec![],
                limit: 3,
                diagnostics: Diagnostics::default(),
                stretches: Default::default(),
                local_tail: Vec::new(),
            },
        );
        let result = ToolResult::new(vec![ContentPart::text(&answer)]);
        assert!(model_visible_lines(&result) <= MAX_MODEL_VISIBLE_LINES);
        assert!(
            legacy_model_visible_bytes(&serde_json::to_value(result).unwrap())
                <= MAX_MODEL_VISIBLE_BYTES
        );
        assert!(answer.contains("compartment_id=2"));
        assert!(!answer.contains("compartment_id=3"));
        assert!(answer.contains("1 result(s) left out") && answer.contains("Narrow the query"));
    }
}

fn memory(preview: &str, full_content: &str) -> Hit {
    Hit::Memory(MemoryHit {
        id: 1,
        level: MemoryLevel::Project,
        category: "WORKFLOW_RULES".into(),
        content: preview.into(),
        hint_content: full_content.into(),
        score: 0.95,
        match_type: "hybrid",
    })
}

#[test]
fn hybrid_hint_relevance_matches_chinese_phrases_without_trusting_retrieval_rank() {
    let query = "MC_Maze 残差怎样汇总？";
    let content = "MC_Maze 残差按种子汇总。";
    let hit = memory(content, content);
    let relevance = hint_relevance(&hit, query);
    assert!((relevance - 2.0 / 3.0).abs() < 1e-12, "{relevance}");
    assert!(relevance > 0.6);
    let Hit::Memory(mut changed) = hit else {
        unreachable!()
    };
    changed.score = 0.2;
    assert_eq!(
        hint_relevance(&Hit::Memory(changed.clone()), query),
        relevance
    );
    for match_type in ["fts", "literal"] {
        changed.match_type = match_type;
        assert_eq!(
            hint_relevance(&Hit::Memory(changed.clone()), query),
            relevance
        );
    }
    let unrelated = "MC_Maze 差旅报销规定。";
    assert!(hint_relevance(&memory(unrelated, unrelated), query) < 0.6);
    let function_words = "我们可以去吃饭";
    assert!(
        hint_relevance(
            &memory(function_words, function_words),
            "我们可以怎样汇总残差"
        ) < 0.6
    );
    changed.match_type = "semantic";
    changed.score = 0.95;
    assert_eq!(hint_relevance(&Hit::Memory(changed), query), 0.95);
}

#[test]
fn memory_hint_relevance_is_independent_of_display_preview_length() {
    let full_content = format!("{}historian cache wiring", "unrelated ".repeat(40));
    for length in [0, 80, 220, full_content.len()] {
        let preview = &full_content[..length];
        let hit = memory(preview, &full_content);
        assert_eq!(
            hint_relevance(&hit, "historian cache wiring"),
            0.8000000000000002
        );
        assert_eq!(
            format_hit(&hit, 1, "session", 0),
            format_hit(&memory(preview, preview), 1, "session", 0)
        );
    }
    let Hit::Memory(mut hit) = memory("", "historian cache wiring") else {
        unreachable!()
    };
    hit.match_type = "semantic";
    assert_eq!(
        hint_relevance(&Hit::Memory(hit), "historian cache wiring"),
        0.95
    );
    assert_eq!(
        hint_relevance(&memory("", "<task>cache</task>"), "cache"),
        0.0
    );
}

#[test]
fn memory_hint_scores_use_full_text_but_search_output_keeps_the_preview() {
    let mut conn = crate::context_db::ContextDb::fresh_in_memory();
    let full_content = format!("{}historian cache wiring", "unrelated ".repeat(40));
    for (id, content) in [(1, full_content.as_str()), (2, "historian cache wiring")] {
        conn.execute(
            "INSERT INTO memories(id,level, owner_id,category, origin_category,content,normalized_hash,first_seen_at,created_at,updated_at,last_seen_at)
             VALUES(?1,'project', 'hint-project','swe:project-rules', 'WORKFLOW_RULES',?2,?1,0,0,0,0)",
            rusqlite::params![id, content],
        )
        .unwrap();
        let vector: Vec<u8> = [1.0_f32, 0.0]
            .iter()
            .flat_map(|n| n.to_le_bytes())
            .collect();
        conn.execute(
            "INSERT INTO memory_embeddings VALUES(?1,?2,'test')",
            rusqlite::params![id, vector],
        )
        .unwrap();
    }
    let seen = BTreeMap::new();
    for embedding_enabled in [false, true] {
        let scope = Scope {
            harness: "mock",
            session: "hint-session",
            project: Some("hint-project"),
            workspace: None,
            agent: None,
            memory_reader: Default::default(),
            cutoff: i64::MAX,
            visible_messages: None,
            visible_summaries: Vec::new(),
            seen: &seen,
            memory_enabled: true,
            git_commits_enabled: false,
            git_repository: Some(false),
            semantic: embedding_enabled.then_some(sources::Semantic {
                vector: &[1.0, 0.0],
                model_id: "test",
                chunk_model_id: "test",
            }),
        };
        let query = "historian cache wiring";
        let input = serde_json::json!({"query": query, "sources": ["memory"]});
        let mut coverage = messages::Coverage::default();
        let explicit = prepare(&conn, &mut coverage, &scope, &input, None).unwrap();
        let hints = auto_hits(&conn, &mut coverage, &scope, query);
        assert_eq!(explicit.hits.len(), 2);
        assert_eq!(hints.len(), 2);
        let mut long_hit = None;
        for (hint, relevance) in &hints {
            assert_eq!(*relevance, 0.8000000000000002);
            assert!(explicit.hits.contains(hint));
            let Hit::Memory(hit) = hint else {
                panic!("expected a memory hit");
            };
            assert_eq!(
                hit.match_type,
                if embedding_enabled { "hybrid" } else { "fts" }
            );
            if hit.id == 1 {
                assert_eq!(text::utf16_len(&hit.content), 220);
                assert_eq!(hit.content, text::preview(&full_content));
                assert!(!hit.content.contains("historian"));
                long_hit = Some(hint.clone());
            }
        }
        let long_hit = long_hit.unwrap();
        let display = format_hit(&long_hit, 1, scope.session, 0);
        assert!(!display.contains("historian"));
        assert!(!serde_json::to_string(&display)
            .unwrap()
            .contains("historian"));
        let hint = build_hint(vec![(long_hit, 0.8000000000000002)], 0.6, query, 0).unwrap();
        assert!(!hint.contains("historian"));
        let (output, logs) = crate::test_log::logged(|| finish(&mut conn, &scope, explicit));
        assert!(logs.contains("search answered"), "{logs}");
        assert!(logs.contains("shown=memory=2"), "{logs}");
        assert_eq!(
            output.matches("historian cache wiring").count(),
            2,
            "{output}"
        );
    }
}

/// The log line of an answered search counts each kind that the agent saw.
#[test]
fn an_answered_search_logs_how_many_of_each_kind_it_shows() {
    let primer = |id| {
        Hit::Primer(PrimerHit {
            id,
            support: 3,
            content: "How is the cache wired?".into(),
            score: 0.5,
            match_type: "fts",
        })
    };
    assert_eq!(kinds(&[primer(1), primer(2)]), "primer=2");
    assert_eq!(kinds(&[]), "");
}

mod cut_short {
    //! A search that is cut short starts no further lane.

    use std::cell::{Cell, RefCell};

    use rusqlite::trace::{TraceEvent, TraceEventCodes};
    use rusqlite::{params, Connection};

    use super::super::*;

    const QUERY: &str = "historian cache wiring";

    thread_local! {
        static STATEMENTS: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
        /// The search is cut short by the first statement holding this text.
        static CUT_BY: Cell<Option<&'static str>> = const { Cell::new(None) };
    }

    fn record(event: TraceEvent<'_>) {
        if let TraceEvent::Stmt(_, sql) = event {
            STATEMENTS.with_borrow_mut(|statements| statements.push(sql.to_owned()));
        }
    }

    fn ran(text: &str) -> usize {
        STATEMENTS.with_borrow(|statements| {
            statements
                .iter()
                .filter(|statement| statement.contains(text))
                .count()
        })
    }

    /// One matching row for each lane a hint reads.
    fn store() -> Connection {
        let mut conn = crate::context_db::ContextDb::fresh_in_memory();
        let vector = crate::embedding::encode(&[1.0, 0.0]);
        let entry = cortexkit_role_compaction::read::Entry::new(
            1,
            "m1",
            cortexkit_role_compaction::read::Role::User,
            0,
            vec![cortexkit_role_compaction::part::Part::new(
                "p1",
                cortexkit_role_compaction::part::PartBody::Text { text: QUERY.into() },
            )],
        );
        messages::index(&mut conn, "mock", "s", &[entry]).unwrap();
        for (sql, values) in [
            (
                "INSERT INTO memories (id, level, owner_id, category, origin_category, content,
                    normalized_hash, first_seen_at, created_at, updated_at, last_seen_at)
                 VALUES (1, 'project', 'p', 'swe:project-rules', 'WORKFLOW_RULES', ?1, 'h', 0, 0, 0, 0)",
                params![QUERY],
            ),
            ("INSERT INTO memory_embeddings VALUES (1, ?1, 'test')", params![vector]),
            (
                "INSERT INTO compartments (id, session_id, harness, sequence, start_message,
                    end_message, title, content, created_at)
                 VALUES (1, 's', 'mock', 1, 1, 2, ?1, 'text', 1)",
                params![QUERY],
            ),
            (
                "INSERT INTO compartment_chunk_embeddings (compartment_id, session_id, project_path,
                    harness, start_ordinal, end_ordinal, chunk_hash, model_id, dims, vector, created_at)
                 VALUES (1, 's', 'p', 'mock', 1, 2, 'hash', 'test', 2, ?1, 1)",
                params![vector],
            ),
            (
                "INSERT INTO git_commits (sha, project_path, short_sha, message, author,
                    committed_at, indexed_at)
                 VALUES ('abc', 'p', 'abc', ?1, 'a', 1, 1)",
                params![QUERY],
            ),
        ] {
            conn.execute(sql, values).unwrap();
        }
        conn.trace_v2(TraceEventCodes::SQLITE_TRACE_STMT, Some(record))
            .unwrap();
        conn
    }

    fn search(conn: &Connection, cut_by: Option<&'static str>) -> Result<usize, String> {
        STATEMENTS.with_borrow_mut(Vec::clear);
        CUT_BY.set(cut_by);
        let scope = Scope {
            harness: "mock",
            session: "s",
            project: Some("p"),
            workspace: None,
            agent: None,
            memory_reader: Default::default(),
            cutoff: i64::MAX,
            visible_messages: None,
            visible_summaries: Vec::new(),
            seen: &BTreeMap::new(),
            memory_enabled: true,
            git_commits_enabled: true,
            git_repository: Some(true),
            semantic: Some(sources::Semantic {
                vector: &[1.0, 0.0],
                model_id: "test",
                chunk_model_id: "test",
            }),
        };
        auto_hits_until(
            conn,
            &mut messages::Coverage::default(),
            &scope,
            QUERY,
            &|| CUT_BY.get().is_some_and(|text| ran(text) > 0),
        )
        .map(|hits| hits.len())
    }

    #[test]
    fn a_hint_starts_no_lane_after_it_is_cut_short() {
        const MEMORIES: &str = "m.origin_category, m.content";
        const MEMORY_VECTORS: &str = "FROM memory_embeddings";
        const MESSAGE_REACH: &str = "EXISTS(SELECT 1 FROM message_fts_rowid_map WHERE session_id";
        const MESSAGE_WORDS: &str = "ORDER BY bm25(message_history_fts)";
        const CHUNKS: &str = "FROM compartment_chunk_embeddings";
        const COMMITS: &str = "ORDER BY bm25(git_commits_fts)";
        let conn = store();
        assert_eq!(search(&conn, None), Ok(3), "a memory, a summary, a commit");
        for text in [
            MEMORIES,
            MEMORY_VECTORS,
            MESSAGE_REACH,
            MESSAGE_WORDS,
            CHUNKS,
            COMMITS,
        ] {
            assert_eq!(ran(text), 1, "{text}");
        }
        for (cut_by, next) in [
            (MEMORIES, MESSAGE_REACH),
            (MEMORY_VECTORS, MESSAGE_REACH),
            (MESSAGE_REACH, MESSAGE_WORDS),
            (MESSAGE_WORDS, CHUNKS),
            (CHUNKS, COMMITS),
        ] {
            search(&conn, Some(cut_by)).unwrap_err();
            assert_eq!((ran(cut_by), ran(next)), (1, 0), "cut by {cut_by}");
        }
    }
}
