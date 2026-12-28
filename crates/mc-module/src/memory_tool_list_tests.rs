//! `ctx_memory` `list`: pages through every live memory the session may see
//! at one level, in id order.

use super::*;
use crate::memory_writes::Writer;
use serde_json::json;

const WRITER: Writer<'static> = Writer {
    harness: "runner",
    session: "memory-list-session",
    project: "dir:memory-list-project",
    authority: None,
    line: None,
};

const OTHER_PROJECT: Writer<'static> = Writer {
    harness: "runner",
    session: "memory-list-other-session",
    project: "dir:memory-list-other-project",
    authority: None,
    line: None,
};

fn test_store(dir: &tempfile::TempDir) -> Connection {
    let path = dir.path().join("context.db");
    drop(crate::context_db::ContextDb::create_for_tests(&path).unwrap());
    let conn =
        crate::sqlite_checkpoint::open_context(&path, rusqlite::OpenFlags::default()).unwrap();
    crate::memory_profile::visibility::install_sql(&conn).unwrap();
    conn
}

fn write(conn: &mut Connection, who: &Writer, content: &str, category: &str) -> i64 {
    let reply = run(
        conn,
        who,
        &json!({"action": "write", "content": content, "category": category, "ids": []}),
    )
    .unwrap();
    assert!(reply.starts_with("Saved memory [ID:"), "{reply}");
    conn.query_row(
        "SELECT id FROM memories WHERE content = ?1",
        [content],
        |row| row.get(0),
    )
    .unwrap()
}

fn list(conn: &mut Connection, arguments: Value) -> String {
    let mut input = json!({"action": "list", "content": "", "category": "", "ids": []});
    for (key, value) in arguments.as_object().unwrap() {
        input[key] = value.clone();
    }
    run(conn, &WRITER, &input).unwrap()
}

/// The memory ids a list reply shows, in its order.
fn listed_ids(reply: &str) -> Vec<i64> {
    reply
        .lines()
        .skip(1)
        .filter_map(|line| line.split(" | ").next()?.parse().ok())
        .collect()
}

#[test]
fn a_list_pages_through_every_memory_in_id_order() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = test_store(&dir);
    // 230 memories: every tenth is a NAMING memory, the rest ARCHITECTURE.
    let mut all = Vec::new();
    let mut architecture = Vec::new();
    for n in 0..230 {
        let category = if n % 10 == 9 {
            "NAMING"
        } else {
            "ARCHITECTURE"
        };
        let id = write(&mut conn, &WRITER, &format!("Fact number {n}."), category);
        all.push(id);
        if category == "ARCHITECTURE" {
            architecture.push(id);
        }
    }
    // Ids ascending, whatever order the rows were stored in.
    all.sort_unstable();
    architecture.sort_unstable();

    let first = list(&mut conn, json!({}));
    assert!(
        first.starts_with("Memories at project level, category all: 230 active. Showing 1–100.\n"),
        "{first}"
    );
    assert_eq!(listed_ids(&first), all[..100]);
    assert!(first.ends_with("\nNext page: offset=100."), "{first}");
    let row = first.lines().nth(1).unwrap();
    let created = utc_date(
        conn.query_row(
            "SELECT created_at FROM memories WHERE id = ?1",
            [all[0]],
            |row| row.get(0),
        )
        .unwrap(),
    );
    assert_eq!(
        row,
        format!(
            "{} | ARCHITECTURE | 50 | {created} | Fact number 0.",
            all[0]
        )
    );

    let second = list(&mut conn, json!({"offset": 100}));
    assert!(second.contains("Showing 101–200.\n"), "{second}");
    assert_eq!(listed_ids(&second), all[100..200]);
    assert!(second.ends_with("\nNext page: offset=200."), "{second}");

    let last = list(&mut conn, json!({"offset": 200}));
    assert!(last.contains("Showing 201–230.\n"), "{last}");
    assert_eq!(listed_ids(&last), all[200..]);
    assert!(!last.contains("Next page"), "{last}");

    let past = list(&mut conn, json!({"offset": 230}));
    assert_eq!(
        past,
        "Memories at project level, category all: 230 active.\nNo memories at this offset."
    );

    // A category filter pages through that category alone.
    let filtered = list(
        &mut conn,
        json!({"category": "ARCHITECTURE", "offset": 100}),
    );
    assert!(
        filtered.starts_with(
            "Memories at project level, category ARCHITECTURE: 207 active. Showing 101–200.\n"
        ),
        "{filtered}"
    );
    assert_eq!(listed_ids(&filtered), architecture[100..200]);
    assert!(filtered.ends_with("\nNext page: offset=200."), "{filtered}");
    let naming = list(&mut conn, json!({"category": "NAMING"}));
    assert!(
        naming
            .starts_with("Memories at project level, category NAMING: 23 active. Showing 1–23.\n"),
        "{naming}"
    );
    assert!(naming
        .lines()
        .skip(1)
        .all(|line| line.contains(" | NAMING | ")));
}

#[test]
fn a_row_shows_the_start_of_the_text_on_one_line() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = test_store(&dir);
    let long = format!("First line.\nSecond line.\r\n{}", "é".repeat(300));
    let id = write(&mut conn, &WRITER, &long, "CONSTRAINTS");
    let reply = list(&mut conn, json!({}));
    let row = reply.lines().nth(1).unwrap();
    let shown = row.rsplit(" | ").next().unwrap();
    assert!(row.starts_with(&format!("{id} | CONSTRAINTS | ")), "{row}");
    assert!(shown.starts_with("First line. Second line. éé"), "{shown}");
    assert!(shown.ends_with('…'), "{shown}");
    assert_eq!(shown.chars().count(), 201, "{shown}");
    assert_eq!(reply.lines().count(), 2, "{reply}");
}

#[test]
fn a_list_shows_only_what_get_may_show() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = test_store(&dir);
    let shown = write(&mut conn, &WRITER, "Retries are disabled.", "ARCHITECTURE");
    let archived = write(
        &mut conn,
        &WRITER,
        "The queue is unbounded.",
        "ARCHITECTURE",
    );
    run(
        &mut conn,
        &WRITER,
        &json!({"action": "archive", "content": "", "category": "", "ids": [archived]}),
    )
    .unwrap();
    // A private row of a pack this session does not use.
    let private = write(
        &mut conn,
        &WRITER,
        "The person's private note.",
        "CONSTRAINTS",
    );
    conn.execute("UPDATE memories SET sensitive = 1 WHERE id = ?1", [private])
        .unwrap();
    let theirs = write(
        &mut conn,
        &OTHER_PROJECT,
        "Another project's rule.",
        "PROJECT_RULES",
    );

    for hidden in [archived, private, theirs] {
        let got = run(
            &mut conn,
            &WRITER,
            &json!({"action": "get", "content": "", "category": "", "ids": [hidden]}),
        )
        .unwrap();
        // Get shows archived memories with their status; the others not at all.
        assert!(
            got.contains("not found or not visible") || got.contains("| archived |"),
            "{got}"
        );
    }
    let reply = list(&mut conn, json!({}));
    assert_eq!(listed_ids(&reply), [shown], "{reply}");
    assert!(
        reply.starts_with("Memories at project level, category all: 1 active."),
        "{reply}"
    );
}

#[test]
fn a_list_includes_memories_the_prompt_already_shows() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = test_store(&dir);
    let id = write(
        &mut conn,
        &WRITER,
        "Zebra builds run nightly.",
        "CONSTRAINTS",
    );
    // The head's own read and fold: the memory block shows this memory.
    let rows = crate::head_memories::read_rows(&conn, Some(WRITER.project), None, 100).unwrap();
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
            now_ms: crate::memory_writes::now_ms(),
            gone: &[],
            history_budget_tokens: 60_000,
            history_local_budget_tokens: 60_000,
            memory_budget_tokens: 4_000,
            profile_budget_tokens: 4_000,
        },
        None,
    );
    assert!(baseline.seen.contains_key(&id), "{:?}", baseline.seen);
    // The search leaves it out because the prompt shows it.
    let scope = crate::search::Scope {
        harness: WRITER.harness,
        session: WRITER.session,
        project: Some(WRITER.project),
        workspace: None,
        agent: None,
        memory_reader: Default::default(),
        cutoff: i64::MAX,
        visible_messages: None,
        visible_summaries: Vec::new(),
        seen: &baseline.seen,
        memory_enabled: true,
        git_commits_enabled: false,
        git_repository: Some(false),
        semantic: None,
    };
    let searched = crate::search::by_ids(&conn, &scope, &json!({"query": id.to_string()}))
        .unwrap()
        .unwrap();
    assert!(searched.contains("already visible"), "{searched}");
    // A list counts and shows it all the same.
    let reply = list(&mut conn, json!({}));
    assert_eq!(listed_ids(&reply), [id], "{reply}");
}

#[test]
fn a_list_reads_the_level_it_names() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = test_store(&dir);
    let project = write(&mut conn, &WRITER, "Project fact.", "ARCHITECTURE");
    let person = write(
        &mut conn,
        &WRITER,
        "The person prefers tabs.",
        "ARCHITECTURE",
    );
    conn.execute(
        "UPDATE memories SET level = 'global', owner_id = 'self' WHERE id = ?1",
        [person],
    )
    .unwrap();
    assert_eq!(listed_ids(&list(&mut conn, json!({}))), [project]);
    let global = list(&mut conn, json!({"level": "global"}));
    assert!(
        global.starts_with("Memories at global level, category all: 1 active."),
        "{global}"
    );
    assert_eq!(listed_ids(&global), [person]);
    // This session's project is in no workspace.
    let refused = run(
        &mut conn,
        &WRITER,
        &json!({"action": "list", "level": "workspace", "content": "", "category": "", "ids": []}),
    )
    .unwrap_err();
    assert!(refused.contains("no workspace"), "{refused}");
    let refused = run(
        &mut conn,
        &WRITER,
        &json!({"action": "list", "offset": -1, "content": "", "category": "", "ids": []}),
    )
    .unwrap_err();
    assert!(refused.contains("'offset'"), "{refused}");
}

#[test]
fn a_page_too_large_for_one_reply_shows_fewer_rows_and_skips_none() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = test_store(&dir);
    // Each row carries 200 four-byte characters, so 100 rows pass the
    // tool-result byte limit.
    let mut ids = Vec::new();
    for n in 0..120 {
        let text = format!("{n:03} {}", "😀".repeat(220));
        ids.push(write(&mut conn, &WRITER, &text, "ARCHITECTURE"));
    }
    ids.sort_unstable();
    let first = list(&mut conn, json!({}));
    assert!(crate::tool_output::fits(&first));
    let shown = listed_ids(&first);
    assert!(shown.len() < 100, "{} rows", shown.len());
    assert_eq!(shown, ids[..shown.len()]);
    assert!(
        first.contains(&format!("Showing 1–{}.", shown.len())),
        "{first}"
    );
    assert!(
        first.ends_with(&format!("\nNext page: offset={}.", shown.len())),
        "{first}"
    );
    let next = list(&mut conn, json!({"offset": shown.len()}));
    assert_eq!(listed_ids(&next)[0], ids[shown.len()]);
}
