//! `ctx_search` reads the memory levels the history head draws from: the
//! session's project's project-level memories and its Entorhinal
//! workspace's workspace-level memories. Another workspace's memories, a
//! 0.49 workspace sibling's project memories and global memories stay out,
//! in every way the search reaches memories.

use super::*;

use rusqlite::params;
use serde_json::json;

const PROJECT: i64 = 1;
const WORKSPACE: i64 = 2;
const OTHER_WORKSPACE: i64 = 3;
const SIBLING: i64 = 4;
const GLOBAL: i64 = 5;

/// A store where the session's project `pj-a` is in Entorhinal's workspace
/// `team`. The 0.49 dashboard's own workspace table also groups `pj-a` with
/// `pj-b`, sharing constraints, which the search no longer follows. Every
/// memory mentions "zebra" and carries the same vector, so only ownership
/// decides which ones a search finds.
fn store() -> Connection {
    let conn = crate::context_db::ContextDb::fresh_in_memory();
    conn.execute_batch(
        "INSERT INTO workspaces(id, name, created_at, updated_at) VALUES(1, 'Example', 0, 0);
         INSERT INTO workspace_members VALUES(1, 'pj-a', 'Alpha', '/a', 0), (1, 'pj-b', 'Beta', '/b', 0);",
    )
    .unwrap();
    let vector: Vec<u8> = [1.0_f32, 0.0]
        .iter()
        .flat_map(|n| n.to_le_bytes())
        .collect();
    for (id, level, owner, content) in [
        (PROJECT, "project", "pj-a", "zebra project rule"),
        (WORKSPACE, "workspace", "team", "zebra workspace rule"),
        (
            OTHER_WORKSPACE,
            "workspace",
            "other",
            "zebra other workspace rule",
        ),
        (SIBLING, "project", "pj-b", "zebra sibling constraint"),
        (GLOBAL, "global", "self", "zebra person fact"),
    ] {
        conn.execute(
            "INSERT INTO memories(id, level, owner_id, category, origin_category, content,
                 normalized_hash, shareable, scope, first_seen_at, created_at, updated_at, last_seen_at)
             VALUES(?1, ?2, ?3, 'swe:constraints', 'CONSTRAINTS', ?4, ?5, 1, 'project', 0, 50, 0, 0)",
            params![id, level, owner, content, format!("hash-{id}")],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO memory_embeddings VALUES(?1, ?2, 'test')",
            params![id, vector],
        )
        .unwrap();
    }
    conn
}

const SEMANTIC: sources::Semantic<'static> = sources::Semantic {
    vector: &[1.0, 0.0],
    model_id: "test",
    chunk_model_id: "test",
};

fn scope<'a>(
    workspace: Option<&'a str>,
    seen: &'a BTreeMap<i64, String>,
    semantic: Option<sources::Semantic<'a>>,
) -> Scope<'a> {
    Scope {
        harness: "mock",
        session: "level-session",
        project: Some("pj-a"),
        workspace,
        agent: None,
        memory_reader: Default::default(),
        cutoff: i64::MAX,
        visible_messages: None,
        visible_summaries: Vec::new(),
        seen,
        memory_enabled: true,
        git_commits_enabled: false,
        git_repository: Some(false),
        semantic,
    }
}

/// The memory ids a reply lists, in its order.
fn reply_ids(reply: &str) -> Vec<i64> {
    reply
        .lines()
        .filter(|line| line.contains("] [memory] "))
        .filter_map(|line| {
            let id = line.split(" id=").nth(1)?.split(' ').next()?;
            id.parse().ok()
        })
        .collect()
}

fn sorted(mut ids: Vec<i64>) -> Vec<i64> {
    ids.sort_unstable();
    ids
}

fn ranked_store() -> (Connection, BTreeMap<i64, String>) {
    let conn = crate::context_db::ContextDb::fresh_in_memory();
    let mut seen = BTreeMap::new();
    for (id, content, vector, visible) in [
        (7, "nearby memory", Some([3.0_f32, 4.0]), true),
        (10, "zebra stripes", Some([1.0, 0.0]), false),
        (21, "closest memory", Some([1.0, 0.0]), true),
        (30, "related memory", Some([3.0, 4.0]), false),
        (40, "zebra habitat", None, false),
    ]
    .into_iter()
    .chain((101..=160).map(|id| (id, "unrelated memory", Some([1.0, 10.0]), true)))
    {
        conn.execute(
            "INSERT INTO memories(id, level, owner_id, category, origin_category, content,
                 normalized_hash, first_seen_at, created_at, updated_at, last_seen_at)
             VALUES(?1, 'project', 'pj-a', 'swe:constraints', 'CONSTRAINTS', ?2, ?3, 0, 0, 0, 0)",
            params![id, content, format!("ranked-{id}")],
        )
        .unwrap();
        if let Some(vector) = vector {
            let bytes: Vec<_> = vector.into_iter().flat_map(f32::to_le_bytes).collect();
            conn.execute(
                "INSERT INTO memory_embeddings VALUES(?1, ?2, 'test')",
                params![id, bytes],
            )
            .unwrap();
        }
        if visible {
            seen.insert(id, content.into());
        }
    }
    (conn, seen)
}

#[test]
fn semantic_suppression_reports_only_visible_memories_in_the_combined_top_three() {
    let (mut conn, seen) = ranked_store();
    let scope = scope(None, &seen, Some(SEMANTIC));
    let reply = run(
        &mut conn,
        &scope,
        &json!({"query": "zebra", "limit": 3, "sources": ["memory"]}),
    )
    .unwrap();
    // Hidden #10 ranks first. Visible #21 is next, then #7 beats the
    // equally scored hidden #30 by id; the distant vectors make no note.
    assert_eq!(
        reply.lines().find(|line| line.starts_with("Memories: ")),
        Some("Memories: 2 additional matches suppressed because they are already visible in your project-memory block (ids 21, 7).")
    );
}

#[test]
fn no_suppression_note_when_the_best_memory_is_hidden() {
    let (mut conn, seen) = ranked_store();
    let reply = run(
        &mut conn,
        &scope(None, &seen, Some(SEMANTIC)),
        &json!({"query": "zebra", "limit": 1, "sources": ["memory"]}),
    )
    .unwrap();
    assert_eq!(reply_ids(&reply), [10], "{reply}");
    assert!(!reply.contains("Memories: "), "{reply}");
}

#[test]
fn semantic_suppression_uses_the_default_and_clamped_tool_limit() {
    let (conn, seen) = ranked_store();
    let scope = scope(None, &seen, Some(SEMANTIC));
    for (input, expected) in [
        (
            json!({"query": "zebra", "sources": ["memory"]}),
            [21, 7].into_iter().chain(101..=105).collect::<Vec<_>>(),
        ),
        (
            json!({"query": "zebra", "limit": 100, "sources": ["memory"]}),
            [21, 7].into_iter().chain(101..=120).collect(),
        ),
    ] {
        let prepared = prepare(
            &conn,
            &mut messages::Coverage::default(),
            &scope,
            &input,
            None,
        )
        .unwrap();
        let got: Vec<_> = prepared
            .diagnostics
            .suppressed_visible
            .iter()
            .map(|(id, _)| *id)
            .collect();
        assert_eq!(got, expected);
    }
}

#[test]
fn words_only_suppression_reports_visible_memories_in_word_rank_order() {
    let (mut conn, _) = ranked_store();
    conn.execute("UPDATE memories SET updated_at = 1 WHERE id = 40", [])
        .unwrap();
    let seen = [(10, "zebra stripes".into()), (40, "zebra habitat".into())].into();
    let reply = run(
        &mut conn,
        &scope(None, &seen, None),
        &json!({"query": "zebra", "sources": ["memory"]}),
    )
    .unwrap();
    assert_eq!(
        reply,
        "No hidden results found for \"zebra\".\n\nMemories: 2 matches found, all already visible in your project-memory block (ids 40, 10)."
    );
}

#[test]
fn an_id_lookup_reports_only_the_requested_visible_ids_even_at_limit_one() {
    let (conn, seen) = ranked_store();
    let reply = by_ids(
        &conn,
        &scope(None, &seen, Some(SEMANTIC)),
        &json!({"query": "#21 #10 #7", "limit": 1}),
    )
    .unwrap()
    .unwrap();
    assert_eq!(reply_ids(&reply), [10], "{reply}");
    assert_eq!(
        reply.lines().find(|line| line.starts_with("Memories: ")),
        Some("Memories: 2 additional matches suppressed because they are already visible in your project-memory block (ids 7, 21).")
    );
}

fn memory_ranks(hits: &[Hit]) -> Vec<(i64, f64, &'static str)> {
    hits.iter()
        .map(|hit| match hit {
            Hit::Memory(hit) => (hit.id, hit.score, hit.match_type),
            _ => panic!("expected a memory hit: {hit:?}"),
        })
        .collect()
}

#[test]
fn visible_memory_ranking_preserves_hidden_hits_rerank_documents_and_auto_hint() {
    let (conn, seen) = ranked_store();
    let scope = scope(None, &seen, Some(SEMANTIC));
    let mut coverage = messages::Coverage::default();
    let prepared = prepare(
        &conn,
        &mut coverage,
        &scope,
        &json!({"query": "zebra", "limit": 3, "sources": ["memory"]}),
        Some(10),
    )
    .unwrap();
    let expected = [
        (10, 1.0, "hybrid"),
        (30, 0.48, "semantic"),
        (40, 0.4, "fts"),
    ];
    assert_eq!(memory_ranks(&prepared.hits), expected);
    assert_eq!(
        memory_ranks(&prepared.pool),
        [(10, 0.8, "fts"), (40, 0.4, "fts"), (30, 0.6, "semantic")]
    );
    assert_eq!(
        prepared.candidates(),
        [
            "memory 10 pj-a\nzebra stripes\nzebra stripes",
            "memory 40 pj-a\nzebra habitat\nzebra habitat",
            "memory 30 pj-a\nrelated memory\nrelated memory",
        ]
    );

    let automatic = auto_hits(&conn, &mut coverage, &scope, "zebra");
    let (hits, relevance): (Vec<_>, Vec<_>) = automatic.iter().cloned().unzip();
    assert_eq!(memory_ranks(&hits), expected);
    assert_eq!(relevance, [0.8, 0.48, 0.8]);
    assert_eq!(
        build_hint(automatic, 0.6, "zebra", 0).unwrap(),
        "<ctx-search-hint>\nYour memory may contain 2 related fragments:\n- zebra stripes\n- zebra habitat\nIf the fragments above seem relevant to the current request, you may run ctx_search to retrieve full context. Otherwise ignore.\n</ctx-search-hint>"
    );
}

#[test]
fn a_search_finds_its_project_and_its_workspace_by_words_and_by_meaning() {
    let mut conn = store();
    let seen = BTreeMap::new();
    let by_words = json!({"query": "zebra", "sources": ["memory"]});
    let reply = run(&mut conn, &scope(Some("team"), &seen, None), &by_words).unwrap();
    assert_eq!(sorted(reply_ids(&reply)), [PROJECT, WORKSPACE], "{reply}");
    assert!(
        reply
            .contains(" id=2 category=CONSTRAINTS level=workspace match=fts\nzebra workspace rule"),
        "{reply}"
    );
    assert!(
        reply.contains(" id=1 category=CONSTRAINTS match=fts\nzebra project rule"),
        "{reply}"
    );

    // No word matches; the shared vector does.
    let by_meaning = json!({"query": "unrelated words", "sources": ["memory"]});
    let reply = run(
        &mut conn,
        &scope(Some("team"), &seen, Some(SEMANTIC)),
        &by_meaning,
    )
    .unwrap();
    assert_eq!(sorted(reply_ids(&reply)), [PROJECT, WORKSPACE], "{reply}");
    assert!(
        reply.contains(" id=2 category=CONSTRAINTS level=workspace match=semantic\n"),
        "{reply}"
    );

    // A rerank's separate halves are scoped the same way.
    let mut halves = sources::Halves::default();
    let owners = sources::MemoryOwners {
        project: Some("pj-a"),
        workspace: Some("team"),
        agent: None,
        reader: &Default::default(),
    };
    let visible = BTreeSet::new();
    sources::search_memories(
        &conn,
        owners,
        "zebra",
        10,
        &visible,
        None,
        Some(SEMANTIC),
        Some(&mut halves),
    );
    for half in [&halves.words, &halves.meaning] {
        assert_eq!(
            sorted(half.iter().map(|hit| hit.id).collect()),
            [PROJECT, WORKSPACE]
        );
    }

    // A session in no workspace reads its project's memories alone.
    for (query, semantic) in [(&by_words, None), (&by_meaning, Some(SEMANTIC))] {
        let reply = run(&mut conn, &scope(None, &seen, semantic), query).unwrap();
        assert_eq!(reply_ids(&reply), [PROJECT], "{reply}");
    }
}

#[test]
fn a_workspace_hit_names_its_level_and_a_project_hit_reads_as_before() {
    let hit = |level| {
        Hit::Memory(MemoryHit {
            id: 7,
            level,
            category: "swe:constraints".into(),
            content: "keep one store file".into(),
            hint_content: "keep one store file".into(),
            score: 0.9,
            match_type: "fts",
        })
    };
    assert_eq!(
        format_hit(&hit(MemoryLevel::Project), 1, "s", 0),
        "[1] [memory] score=0.90 id=7 category=swe:constraints match=fts\nkeep one store file"
    );
    assert_eq!(
        format_hit(&hit(MemoryLevel::Workspace), 2, "s", 0),
        "[2] [memory] score=0.90 id=7 category=swe:constraints level=workspace match=fts\nkeep one store file"
    );
}

#[test]
fn visible_word_matches_do_not_use_up_the_hidden_candidate_limit() {
    let conn = crate::context_db::ContextDb::fresh_in_memory();
    for id in 1..=51_i64 {
        let (content, updated) = if id == 51 {
            ("zebra hidden", 0)
        } else {
            ("zebra visible", 1)
        };
        conn.execute("INSERT INTO memories (id, level, owner_id, category, origin_category, content, normalized_hash, first_seen_at, created_at, updated_at, last_seen_at)
                      VALUES (?1, 'project', 'pj-a', 'swe:constraints', 'CONSTRAINTS', ?2, ?3, 0, 0, ?4, 0)",
            params![id, content, format!("key-{id}"), updated]).unwrap();
    }
    let owners = sources::MemoryOwners {
        project: Some("pj-a"),
        workspace: None,
        agent: None,
        reader: &Default::default(),
    };
    let visible = (1..=50).collect();
    let mut halves = sources::Halves::default();
    let (hits, suppressed) = sources::search_memories(
        &conn,
        owners,
        "zebra",
        1,
        &visible,
        None,
        None,
        Some(&mut halves),
    );
    assert_eq!(hits.first().map(|hit| hit.id), Some(51));
    assert_eq!(halves.words.first().map(|hit| hit.id), Some(51));
    assert_eq!(suppressed, [(1, MemoryLevel::Project)]);
}

#[test]
fn turn_two_reads_only_live_unexpired_memory_vectors() {
    let conn = store();
    for (id, status, expires) in [
        (6, "archived", None),
        (7, "active", Some(1)),
        (8, "permanent", None),
    ] {
        conn.execute(
            "INSERT INTO memories (id, level, owner_id, category, origin_category, content, normalized_hash, first_seen_at, created_at, updated_at, last_seen_at, status, expires_at)
             VALUES (?1, 'project', 'pj-a', 'swe:constraints', 'CONSTRAINTS', 'another memory', ?1, 0, 0, 0, 0, ?2, ?3)",
            params![id, status, expires],
        ).unwrap();
        conn.execute("INSERT INTO memory_embeddings SELECT ?1, embedding, model_id FROM memory_embeddings WHERE memory_id = 1", [id]).unwrap();
    }
    let ids: Vec<_> = sources::memory_vectors(&conn, "pj-a", "test", &Default::default())
        .into_keys()
        .collect();
    assert_eq!(ids, [PROJECT, 8]);
}

#[test]
fn memories_the_head_shows_in_full_are_suppressed_at_either_level() {
    let mut conn = store();
    // The head's own read and fold for this session: its `seen` holds the
    // workspace memory's text as well as the project memory's.
    let rows = crate::head_memories::read_rows(&conn, Some("pj-a"), Some("team"), 100).unwrap();
    let classes = std::collections::HashMap::new();
    let baseline = crate::summary::head::fold(
        &crate::summary::head::Inputs {
            counter: crate::count::Counter::for_model(None),
            summaries: &[],
            docs: "",
            rows: &rows,
            classes: &classes,
            categories: crate::memory_categories::Categories::bundled(),
            guide_at: None,
            now_ms: 100,
            gone: &[],
            history_budget_tokens: 60_000,
            history_local_budget_tokens: 60_000,
            memory_budget_tokens: 4_000,
            profile_budget_tokens: 4_000,
        },
        None,
    );
    assert_eq!(
        baseline.seen.get(&WORKSPACE).map(String::as_str),
        Some("zebra workspace rule")
    );
    assert_eq!(
        baseline.seen.get(&PROJECT).map(String::as_str),
        Some("zebra project rule")
    );
    let query = json!({"query": "zebra", "sources": ["memory"]});
    let reply = run(
        &mut conn,
        &scope(Some("team"), &baseline.seen, None),
        &query,
    )
    .unwrap();
    assert_eq!(
        reply,
        "No hidden results found for \"zebra\".\n\nMemories: 2 matches found, all already visible in your project-memory and workspace-memory blocks (ids 1, 2)."
    );

    let only = |id: i64| -> BTreeMap<i64, String> {
        baseline
            .seen
            .iter()
            .filter(|(seen, _)| **seen == id)
            .map(|(id, text)| (*id, text.clone()))
            .collect()
    };
    let workspace_seen = only(WORKSPACE);
    let reply = run(
        &mut conn,
        &scope(Some("team"), &workspace_seen, None),
        &query,
    )
    .unwrap();
    assert_eq!(reply_ids(&reply), [PROJECT], "{reply}");
    assert!(
        reply.contains("Memories: 1 additional match suppressed because it is already visible in your workspace-memory block (ids 2)."),
        "{reply}"
    );
    let project_seen = only(PROJECT);
    let reply = run(&mut conn, &scope(Some("team"), &project_seen, None), &query).unwrap();
    assert_eq!(reply_ids(&reply), [WORKSPACE], "{reply}");
    assert!(
        reply.contains("Memories: 1 additional match suppressed because it is already visible in your project-memory block (ids 1)."),
        "{reply}"
    );

    // An id lookup suppresses a shown workspace memory too.
    let reply = by_ids(
        &conn,
        &scope(Some("team"), &workspace_seen, None),
        &json!({"query": "2"}),
    )
    .unwrap()
    .unwrap();
    assert_eq!(
        reply,
        "No hidden results found for \"2\".\n\nMemories: 1 match found, all already visible in your workspace-memory block (ids 2)."
    );
}

#[test]
fn an_id_lookup_and_the_automatic_hint_read_the_same_levels() {
    let conn = store();
    let seen = BTreeMap::new();
    let reply = by_ids(
        &conn,
        &scope(Some("team"), &seen, None),
        &json!({"query": "1 2 3 4 5"}),
    )
    .unwrap()
    .unwrap();
    assert_eq!(reply_ids(&reply), [PROJECT, WORKSPACE], "{reply}");
    assert!(
        reply.contains(" id=2 category=CONSTRAINTS level=workspace match=fts\n"),
        "{reply}"
    );
    // Ids naming only other owners' memories are no lookup: the full
    // search runs instead.
    assert!(by_ids(
        &conn,
        &scope(Some("team"), &seen, None),
        &json!({"query": "3 4 5"})
    )
    .is_none());
    // Without a workspace, the workspace memory's id is no lookup either.
    assert!(by_ids(&conn, &scope(None, &seen, None), &json!({"query": "2"})).is_none());

    for semantic in [None, Some(SEMANTIC)] {
        let hits = auto_hits(
            &conn,
            &mut messages::Coverage::default(),
            &scope(Some("team"), &seen, semantic),
            "zebra",
        );
        let ids: Vec<i64> = hits
            .iter()
            .filter_map(|(hit, _)| match hit {
                Hit::Memory(memory) => Some(memory.id),
                _ => None,
            })
            .collect();
        assert_eq!(sorted(ids), [PROJECT, WORKSPACE]);
    }
}

/// The answer of [`by_ids`] as it was, from a list of every memory.
fn by_ids_of_everything(
    conn: &Connection,
    scope: &Scope,
    query: &str,
    limit: usize,
) -> Option<String> {
    let ids = id_query(query)?;
    let all = sources::searchable_memories(conn, scope.memory_owners()).unwrap();
    let mut diagnostics = Diagnostics::default();
    let mut suppressed = BTreeMap::new();
    let mut hits = Vec::new();
    for id in &ids {
        let Some(memory) = all.iter().find(|memory| memory.id == *id) else {
            continue;
        };
        if scope.seen.get(id) == Some(&memory.content) {
            suppressed.insert(*id, memory.level);
            continue;
        }
        let rank = hits.len();
        hits.push(Hit::Memory(MemoryHit {
            id: memory.id,
            level: memory.level,
            category: memory.category.clone(),
            content: memory.preview(),
            hint_content: memory.content.clone(),
            score: 1.0 - rank as f64 * 0.01,
            match_type: "fts",
        }));
        if hits.len() >= limit.max(ids.len()) {
            break;
        }
    }
    diagnostics.suppressed_visible = suppressed.into_iter().collect();
    (!hits.is_empty() || !diagnostics.suppressed_visible.is_empty())
        .then(|| format_results(query, &hits, scope.session, &diagnostics, "").0)
}

/// A search reads the project's memories once, one that asks for messages
/// alone reads none, and an id lookup reads only the memories it names.
#[test]
fn a_search_reads_each_memory_once_and_only_when_it_asks_for_memories() {
    let (conn, seen) = ranked_store();
    let rows = std::sync::Arc::new(held_rows::HeldRows::default());
    rows.count_memories(&conn);
    let all: i64 = conn
        .query_row("SELECT count(*) FROM memories", [], |row| row.get(0))
        .unwrap();
    let scope = scope(None, &seen, Some(SEMANTIC));
    for (sources, read) in [
        (json!(["message"]), 0),
        (json!(["git_commit", "note", "primer"]), 0),
        // No word of the query is in a memory, so the full-text half checks
        // none.
        (json!(["memory"]), all as u64),
    ] {
        rows.reset();
        let input = json!({"query": "quarterly invoice", "sources": sources});
        prepare(
            &conn,
            &mut messages::Coverage::default(),
            &scope,
            &input,
            None,
        )
        .unwrap();
        assert_eq!(rows.read(), read, "{input}");
    }
    let off = Scope {
        memory_enabled: false,
        ..self::scope(None, &seen, Some(SEMANTIC))
    };
    rows.reset();
    auto_hits(&conn, &mut messages::Coverage::default(), &off, "zebra");
    assert_eq!(rows.read(), 0, "memories are turned off");

    for query in [
        "7",
        "#21 #10 #7",
        "10, 30 40",
        "10 10 21 21",
        "999",
        "999 40 7",
        "101 102 103 104 105",
    ] {
        for limit in [1, 10] {
            let expected = by_ids_of_everything(&conn, &scope, query, limit);
            rows.reset();
            let answer = by_ids(&conn, &scope, &json!({"query": query, "limit": limit}));
            assert_eq!(answer.map(Result::unwrap), expected, "{query}");
            assert!(rows.read() <= 5, "{query} read {} memories", rows.read());
        }
    }
}
