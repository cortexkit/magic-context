use serde_json::json;
use std::collections::BTreeMap;

use crate::search::{
    by_ids,
    memory_level_test_support::{reply_ids, scope, store, PROJECT, WORKSPACE},
    run,
};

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
