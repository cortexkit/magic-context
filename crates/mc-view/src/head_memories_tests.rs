use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use rusqlite::{params, Connection};

use super::*;
use crate::context_db::{ContextDb, FRESH_SCHEMA};
use crate::memory_writes::{self, Writer};

use super::test_support::row;

#[test]
fn a_fold_renders_each_level_in_its_own_block() {
    let mut late = row(1, "global", "USER", "User prefers short answers");
    late.learned = (Some(2_000), 1);
    let mut early = row(2, "global", "USER", "Reviews <diffs> before merging");
    early.learned = (Some(1_000), 2);
    let rows = vec![
        late,
        early,
        row(3, "project", "NAMING", "snake case"),
        row(4, "project", "PROJECT_RULES", "never push while CI is red"),
        row(
            5,
            "workspace",
            "CONSTRAINTS",
            "the shared store is one file",
        ),
        row(6, "project", "NAMING", "not shown"),
    ];
    let shown: HashSet<i64> = [1, 2, 3, 4, 5].into();
    let blocks = render(&rows, &shown, Categories::bundled(), None);
    // Profile lines in the order they were learned, not by id.
    assert_eq!(
        blocks.user_profile,
        "<user-profile>\n#2: Reviews &lt;diffs&gt; before merging\n#1: Prefers short answers\n</user-profile>"
    );
    assert_eq!(
        blocks.workspace,
        "<workspace-memory>\n<CONSTRAINTS>\n#5: the shared store is one file\n</CONSTRAINTS>\n</workspace-memory>"
    );
    assert_eq!(
        blocks.project,
        "<project-memory>\n<PROJECT_RULES>\n#4: never push while CI is red\n</PROJECT_RULES>\n<NAMING>\n#3: snake case\n</NAMING>\n</project-memory>"
    );
    let none = render(&rows, &HashSet::new(), Categories::bundled(), None);
    assert!(none.user_profile.is_empty() && none.workspace.is_empty() && none.project.is_empty());
}

#[test]
fn the_budget_joins_both_settings_and_keeps_the_profiles_minimum() {
    let budget = budget(4_000, 4_000);
    assert_eq!(budget.total_tokens, 8_000);
    assert_eq!(budget.protected_tokens, 8_000);
    assert_eq!(budget.half_life_ms, 180 * 86_400_000);
    assert_eq!(budget.level_minimum_tokens[&Level::Global], 2_500);
    assert_eq!(budget.level_minimum_tokens[&Level::Workspace], 1_000);
    assert_eq!(budget.level_minimum_tokens[&Level::Project], 3_000);
    // A small profile setting caps the profile's minimum.
    assert_eq!(budget_with(12_000, 1_000)[&Level::Global], 1_000);
}

fn budget_with(memory: u64, profile: u64) -> std::collections::BTreeMap<Level, u64> {
    budget(memory, profile).level_minimum_tokens
}

#[test]
fn a_critical_rule_is_chosen_before_a_more_important_one() {
    let counter = Counter::for_model(None);
    let text = "keep the cached prefix byte identical between passes; ".repeat(8);
    let mut critical = row(1, "project", "PROJECT_RULES", &text);
    critical.importance = Some(10);
    critical.critical = true;
    let mut important = row(2, "project", "PROJECT_RULES", &text);
    important.importance = Some(95);
    let rows = vec![critical, important];
    // Room for one of the two lines.
    let one = counter.count(&format!("#1: {text}\n")) + 60;
    let chosen = choose(&rows, &HashMap::new(), counter, &budget(one, 0), 0);
    assert_eq!(chosen.ids, vec![1]);
}

#[test]
fn a_replicated_condition_is_rendered_and_priced_without_the_keeper() {
    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    let id = save(&db, "pj-a", "NAMING", "Use the branch alias");
    let load = || db.with_connection(|conn| read_rows(conn, Some("pj-a"), None, 0).unwrap());
    let before = load();
    let shown = HashSet::from([id]);
    let categories = Categories::bundled();
    let ordinary = render(&before, &shown, categories, None).project;
    assert!(ordinary.contains(&format!("#{id}: Use the branch alias\n</NAMING>")));

    let condition = "The version is <2>; ".repeat(10);
    db.with_connection(|conn| {
        conn.execute(
            "UPDATE memories SET metadata_json=?1 WHERE id=?2",
            params![
                serde_json::json!({"until":{"condition":condition}}).to_string(),
                id
            ],
        )
    })
    .unwrap();
    let with = load();
    assert_eq!(with[0].content, before[0].content);
    let rendered = render(&with, &shown, categories, None).project;
    let expected = format!(
        "#{id}: Use the branch alias\nuntil: {}",
        condition.replace('<', "&lt;").replace('>', "&gt;")
    );
    assert_eq!(
        rendered,
        ordinary.replace(&format!("#{id}: Use the branch alias"), &expected)
    );
    let counter = Counter::for_model(None);
    let block = frame(Level::Project, &before[0].tag, counter);
    let ordinary_candidate = priced(&before[0], Level::Project, &block, counter);
    let cap = ordinary_candidate.line_tokens
        + ordinary_candidate.category_tokens
        + ordinary_candidate.block_tokens;
    assert_eq!(
        priced(&with[0], Level::Project, &block, counter).line_tokens,
        counter.count(&(expected + "\n"))
    );
    assert_eq!(
        choose(&before, &HashMap::new(), counter, &budget(cap, 0), 0).ids,
        [id]
    );
    assert!(choose(&with, &HashMap::new(), counter, &budget(cap, 0), 0)
        .ids
        .is_empty());
}

fn scratch(name: &str) -> PathBuf {
    let dir =
        std::env::temp_dir().join(format!("ck-mc-head-memories-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create the scratch folder");
    dir
}

fn save(db: &ContextDb, project: &str, tag: &str, content: &str) -> i64 {
    let writer = Writer {
        harness: "opencode",
        session: "ses-head-memories",
        project,
        authority: None,
        line: None,
    };
    db.with_connection(|conn| memory_writes::save(conn, &writer, tag, content))
        .expect("save a memory")
        .memory_id
        .expect("the saved memory's id")
}

#[test]
fn a_head_reads_its_project_its_workspace_and_the_person() {
    let dir = scratch("read");
    let path = dir.join("context.db");
    let conn = Connection::open(&path).expect("create the store");
    conn.execute_batch(&FRESH_SCHEMA.replace(":applied_at", "0"))
        .expect("the plugin's schema");
    conn.execute(
        "INSERT INTO user_memories (content, status, promoted_at, created_at, updated_at)
         VALUES ('User prefers short answers', 'active', 1, 1, 1)",
        [],
    )
    .expect("a user memory");
    drop(conn);
    let db = ContextDb::open(&path).expect("the module opens and migrates the store");
    let own = save(&db, "pj-a", "NAMING", "snake case");
    let other = save(&db, "pj-b", "NAMING", "camel case");
    let archived = save(&db, "pj-a", "NAMING", "kebab case");
    let expired = save(&db, "pj-a", "CONSTRAINTS", "frozen until Friday");
    let shared = save(&db, "pj-b", "CONSTRAINTS", "one store file");
    let foreign = save(&db, "pj-c", "CONSTRAINTS", "another workspace's memory");
    // Workspace memories are owned by Entorhinal's workspace id; the session
    // below is in workspace "1".
    db.with_connection(|conn| {
        conn.execute(
            "UPDATE memories SET status = 'archived' WHERE id = ?1",
            params![archived],
        )?;
        conn.execute(
            "UPDATE memories SET expires_at = 50 WHERE id = ?1",
            params![expired],
        )?;
        conn.execute(
            "UPDATE memories SET level = 'workspace', owner_id = '1', source_project_id = 'pj-b' WHERE id = ?1",
            params![shared],
        )?;
        conn.execute(
            "UPDATE memories SET level = 'workspace', owner_id = '2', source_project_id = 'pj-c' WHERE id = ?1",
            params![foreign],
        )
    })
    .expect("shape the store");
    let rows = db
        .with_connection(|conn| read_rows(conn, Some("pj-a"), Some("1"), 100))
        .expect("read the head's rows");
    let mut by_level: Vec<(String, i64)> =
        rows.iter().map(|row| (row.level.clone(), row.id)).collect();
    by_level.sort();
    let global = rows
        .iter()
        .find(|row| row.level == "global")
        .expect("the profile line")
        .id;
    assert_eq!(
        by_level,
        vec![
            ("global".into(), global),
            ("project".into(), own),
            ("workspace".into(), shared),
        ]
    );
    assert!(!rows.iter().any(|row| row.id == other));
    // Without a project, only the person's memories.
    let alone = db
        .with_connection(|conn| read_rows(conn, None, None, 100))
        .expect("read without a project");
    assert_eq!(
        alone.iter().map(|row| row.id).collect::<Vec<_>>(),
        vec![global]
    );
    // A memory the head stopped seeing is read back with its status.
    let gone = db
        .with_connection(|conn| {
            rows_for_delta(conn, &[archived], &Default::default()).map(|r| r.gone)
        })
        .expect("read a gone row");
    assert_eq!(gone[0].status, "archived");
    let _ = std::fs::remove_dir_all(&dir);
}

/// What showing `row` costs when every text is counted for it alone, as
/// folds did before they kept any count.
fn counted_alone(row: &Row, level: Level, counter: Counter) -> (u64, u64, u64) {
    let block = wrapper(level);
    (
        counter.count(&(row.line(level) + "\n")),
        if level == Level::Global {
            0
        } else {
            counter.count(&format!("<{0}>\n</{0}>\n", row.tag))
        },
        counter.count(&format!("<{block}>\n</{block}>")),
    )
}

/// A project's memories as many folds see them: a fold counts only the lines
/// that are new or changed since the last one, whichever session made it, and
/// prices every row as counting all of them does.
#[test]
fn a_fold_counts_only_the_memories_that_changed() {
    use crate::count::BYTES_COUNTED;
    // Ids no other test uses: the counts are kept for the whole process.
    const FIRST: i64 = 7_000_000_000;
    let tags = ["PROJECT_RULES", "ARCHITECTURE", "NAMING"];
    let mut rows: Vec<Row> = (0..2_000)
        .map(|n| {
            let level = ["project", "project", "workspace", "global"][n % 4];
            let content = format!("Rule {n}: keep the prefix stable when step {} runs", n * 7);
            row(FIRST + n as i64, level, tags[n % 3], &content)
        })
        .collect();
    let line_bytes = |rows: &[Row]| -> u64 {
        rows.iter()
            .map(|row| row.line(row.level().unwrap()).len() as u64 + 1)
            .sum()
    };
    let counters = [
        Counter::for_model(Some("anthropic/claude-opus-5-5")),
        Counter::for_model(Some("test/model")),
    ];
    let priced = |rows: &[Row], counter: Counter| {
        BYTES_COUNTED.set(0);
        let candidates = candidates(rows, &HashMap::new(), counter);
        let counted = BYTES_COUNTED.get();
        for (row, candidate) in rows.iter().zip(&candidates) {
            assert_eq!(
                (
                    candidate.line_tokens,
                    candidate.category_tokens,
                    candidate.block_tokens
                ),
                counted_alone(row, row.level().unwrap(), counter),
                "memory {}",
                row.id
            );
        }
        counted
    };
    // The tags of three categories and the wrappers of three levels, however
    // many memories there are.
    const FRAMES: u64 = 1_000;
    for counter in counters {
        let first = priced(&rows, counter);
        assert!(first >= line_bytes(&rows) && first < line_bytes(&rows) + FRAMES);
        assert!(
            priced(&rows, counter) < FRAMES,
            "a second fold counts no line"
        );
    }
    rows[17].content.push_str(", and say why");
    rows[18].until = Some("the next release".into());
    let changed = line_bytes(&rows[17..19]);
    for counter in counters {
        let again = priced(&rows, counter);
        assert!(again >= changed && again < changed + FRAMES, "{again}");
        assert!(priced(&rows, counter) < FRAMES);
    }
}
