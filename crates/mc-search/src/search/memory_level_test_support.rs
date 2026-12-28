use super::{sources, Scope};
use rusqlite::{params, Connection};
use std::collections::BTreeMap;

pub const PROJECT: i64 = 1;
pub const WORKSPACE: i64 = 2;
const OTHER_WORKSPACE: i64 = 3;
const SIBLING: i64 = 4;
const GLOBAL: i64 = 5;

/// A store where the project registry service (Entorhinal) places `pj-a` in
/// workspace `team`. The older dashboard's separate workspace table groups
/// `pj-a` with `pj-b` instead; search does not use that grouping. Every
/// memory mentions "zebra" and carries the same vector, so only ownership
/// decides which ones a search finds.
pub fn store() -> Connection {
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

pub fn scope<'a>(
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
pub fn reply_ids(reply: &str) -> Vec<i64> {
    reply
        .lines()
        .filter(|line| line.contains("] [memory] "))
        .filter_map(|line| {
            let id = line.split(" id=").nth(1)?.split(' ').next()?;
            id.parse().ok()
        })
        .collect()
}
