use super::*;
use crate::context_db::ContextDb;

const SESSION: &str = "ses_moved";
const HARNESS: &str = "opencode";

/// Seven message rows with one completed compaction pair (rows 4 and 5).
/// The plugin numbers them 1, 2, 3, 4 (the opener), -, 5, 6; the runner's
/// entries are 1, 2, 3, -, -, 4, 5.
fn transcript() -> Vec<HostMessage> {
    let row = |mid: &str, entry: Option<u64>, finished_summary: bool| HostMessage {
        source_entry: None,
        source_mid: None,
        merged_into: None,
        mid: mid.into(),
        entry,
        finished_summary,
        added: false,
        numbers: Vec::new(),
        pi: None,
        parts: Vec::new(),
        source_parts: None,
    };
    vec![
        row("u1", Some(1), false),
        row("a2", Some(2), false),
        row("u3", Some(3), false),
        row("opener", None, false),
        row("summary", None, true),
        row("u6", Some(4), false),
        row("a7", Some(5), false),
    ]
}

fn newest() -> Cursor {
    Cursor::new(5, "a7", "d")
}

fn numbering() -> Numbering {
    Numbering::opencode(&transcript(), &newest()).unwrap()
}

#[test]
fn concurrent_renumbers_of_a_progress_key_cannot_overwrite_the_winning_destination() {
    let store = Store::new("competing-destinations");
    seed(&store);
    let path = store.path.clone();
    let winner = std::rc::Rc::new(std::cell::RefCell::new(None));
    let captured = winner.clone();
    let key = record_key(HARNESS, SESSION);
    let other_key = key.clone();
    crate::move_in::tests::at_next_commit("stage/start", move || {
        let mut other = crate::retire::metadata::test_guard::open(path).unwrap();
        renumber_for_move(
            &mut other,
            HARNESS,
            SESSION,
            &numbering(),
            Some(("pi", "second-destination")),
        )
        .unwrap();
        *captured.borrow_mut() = crate::move_batches::record(&other, &other_key).unwrap();
    });
    let mut conn = store.conn();
    let error = renumber_for_move(
        &mut conn,
        HARNESS,
        SESSION,
        &numbering(),
        Some(("pi", "first-destination")),
    )
    .unwrap_err();
    assert!(error.starts_with("move_plan_changed:"), "{error}");
    let completed = crate::move_batches::record(&conn, &key).unwrap().unwrap();
    assert_eq!(Some(&completed), winner.borrow().as_ref());
    assert_eq!(completed["state"], "done");
    assert_eq!(
        completed[crate::move_batches::GUARD],
        serde_json::json!([SESSION, "second-destination"])
    );
}

struct Store {
    _dir: std::path::PathBuf,
    path: std::path::PathBuf,
}

impl Store {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "mc-renumber-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("context.db");
        ContextDb::create_for_tests(&path).unwrap();
        Self { _dir: dir, path }
    }

    fn conn(&self) -> Connection {
        crate::retire::metadata::test_guard::open(&self.path).unwrap()
    }

    fn summary(&self, sequence: i64, (start, start_id): (i64, &str), (end, end_id): (i64, &str)) {
        self.conn()
            .execute(
                "INSERT INTO compartments (session_id, sequence, start_message, end_message,
                     start_message_id, end_message_id, title, content, p1, created_at, harness)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, 't', 'c', 'c', 1, ?7)",
                params![SESSION, sequence, start, end, start_id, end_id, HARNESS],
            )
            .unwrap();
    }

    fn query<T: rusqlite::types::FromSql>(&self, sql: &str) -> Vec<T> {
        let conn = self.conn();
        let mut statement = conn.prepare(sql).unwrap();
        statement
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }
}

/// Everything the plugin stored for the session, numbered its way.
fn seed(store: &Store) {
    store.summary(0, (1, "u1"), (4, "opener"));
    store.summary(1, (5, "u6"), (6, "a7"));
    let conn = store.conn();
    conn.execute_batch(&format!(
        "INSERT INTO memory_publications (publication_id, project_path, source_session_id)
             VALUES ('p1', '/p', '{SESSION}'), ('p2', '/p', 'ses_other');
         INSERT INTO memory_fact_blocks (publication_id, source_session_id, start_ordinal, end_ordinal, role, parts_json, joined_text)
             VALUES ('p1', '{SESSION}', 3, 5, 'user', '[]', 'x'), ('p2', 'ses_other', 3, 5, 'user', '[]', 'x');
         INSERT INTO notes (type, content, session_id, created_at, updated_at, harness, anchor_ordinal)
             VALUES ('session', 'late', '{SESSION}', 1, 1, '{HARNESS}', 6), ('session', 'at the opener', '{SESSION}', 1, 1, '{HARNESS}', 4);
         INSERT INTO memory_observations (content, session_id, source_start_ordinal, source_end_ordinal, created_at)
             VALUES ('likes tests', '{SESSION}', 5, 6, 1);
         INSERT INTO memories (level, owner_id, category, origin_category, content, normalized_hash, first_seen_at, created_at, updated_at, last_seen_at, status, metadata_json)
             VALUES ('global', 'self', 'mc:user-unsorted', 'USER_MEMORY', 'likes tests', 'likes tests', 1, 1, 1, 1, 'active',
                 json_object('promoted_at', 1, 'source_candidate_provenance', '[{{\"candidate_id\":1,\"session_id\":\"{SESSION}\",\"source_compartment_start\":5,\"source_compartment_end\":6}},{{\"candidate_id\":2,\"session_id\":\"ses_other\",\"source_compartment_start\":5,\"source_compartment_end\":6}}]'));
         INSERT INTO primer_candidates (project_path, harness, session_id, question, normalized_question, source_compartment_start, source_compartment_end, source_start_message_id, source_end_message_id, source_message_time, created_at)
             VALUES ('/p', '{HARNESS}', '{SESSION}', 'q', 'q', 2, 5, 'a2', 'u6', 1, 1);
         INSERT INTO compression_depth (session_id, message_ordinal, depth, harness)
             VALUES ('{SESSION}', 4, 1, '{HARNESS}'), ('{SESSION}', 5, 2, '{HARNESS}');
         INSERT INTO message_history_index (session_id, last_indexed_ordinal, dirty_floor_ordinal, updated_at, harness)
             VALUES ('{SESSION}', 6, 4, 1, '{HARNESS}');
         INSERT INTO message_history_source (session_id, message_id, message_ordinal, source_version, normalized_content_hash, role, harness, updated_at)
             VALUES ('{SESSION}', 'u3', 3, 'v', 'h', 'user', '{HARNESS}', 1),
                    ('{SESSION}', 'opener', 4, 'v', 'h', 'user', '{HARNESS}', 1),
                    ('{SESSION}', 'a7', 6, 'v', 'h', 'assistant', '{HARNESS}', 1),
                    ('{SESSION}', 'reverted', 9, 'v', 'h', 'user', '{HARNESS}', 1);
         INSERT INTO message_history_fts (rowid, session_id, message_ordinal, message_id, role, content)
             VALUES (10, '{SESSION}', 3, 'u3', 'user', 'parser'),
                    (11, '{SESSION}', 4, 'opener', 'user', 'what next'),
                    (12, '{SESSION}', 6, 'a7', 'assistant', 'fixed the crash'),
                    (13, '{SESSION}', 9, 'reverted', 'user', 'gone');
         INSERT INTO message_fts_rowid_map (session_id, message_ordinal, fts_rowid, message_time_ms)
             VALUES ('{SESSION}', 3, 10, 30), ('{SESSION}', 4, 11, 40), ('{SESSION}', 6, 12, 60), ('{SESSION}', 9, 13, 90);
         INSERT INTO schema_migrations_meta (key, value)
             VALUES ('message_index_skip:[\"{SESSION}\",\"a7\"]', '{{\"ordinal\":6}}'),
                    ('message_index_skip:[\"{SESSION}\",\"opener\"]', '{{\"ordinal\":4}}');"
    ))
    .unwrap();
}

fn run(store: &Store, numbering: &Numbering) -> Result<(), String> {
    renumber(&mut store.conn(), HARNESS, SESSION, numbering)
}

#[test]
fn every_stored_number_moves_to_the_runners_numbering() {
    let store = Store::new("all");
    seed(&store);
    run(&store, &numbering()).unwrap();

    // The first summary covered the opener too; it ends at the last entry
    // before it.
    assert_eq!(
        store.query::<String>(
            "SELECT start_message || '-' || end_message FROM compartments ORDER BY sequence"
        ),
        ["1-3", "4-5"]
    );
    assert_eq!(
        store.query::<String>(
            "SELECT source_session_id || ':' || start_ordinal || '-' || end_ordinal
             FROM memory_fact_blocks ORDER BY id"
        ),
        [format!("{SESSION}:3-4"), "ses_other:3-5".into()]
    );
    // Note anchors are positions: the opener's maps to the entry before it.
    assert_eq!(
        store.query::<i64>("SELECT anchor_ordinal FROM notes ORDER BY id"),
        [5, 3]
    );
    assert_eq!(
        store.query::<String>(
            "SELECT source_start_ordinal || '-' || source_end_ordinal FROM memory_observations"
        ),
        ["4-5"]
    );
    let provenance: Value = serde_json::from_str(
        &store.query::<String>(
            "SELECT json_extract(metadata_json, '$.source_candidate_provenance') FROM memories
              WHERE level = 'global'",
        )[0],
    )
    .unwrap();
    assert_eq!(provenance[0]["source_compartment_start"], 4);
    assert_eq!(provenance[0]["source_compartment_end"], 5);
    assert_eq!(
        provenance[1]["source_compartment_start"], 5,
        "another session's"
    );
    assert_eq!(
        store.query::<String>(
            "SELECT source_compartment_start || '-' || source_compartment_end FROM primer_candidates"
        ),
        ["2-4"]
    );
    // The opener's depth row goes; the next message's moves down.
    assert_eq!(
        store.query::<String>(
            "SELECT message_ordinal || ':' || depth FROM compression_depth ORDER BY message_ordinal"
        ),
        ["4:2"]
    );
    assert_eq!(
        store.query::<String>(
            "SELECT last_indexed_ordinal || '/' || dirty_floor_ordinal FROM message_history_index"
        ),
        ["5/3"]
    );
    // Search rows follow their message; the opener's and the reverted
    // message's go.
    assert_eq!(
        store.query::<String>(
            "SELECT message_id || ':' || message_ordinal FROM message_history_source ORDER BY message_ordinal"
        ),
        ["u3:3", "a7:5"]
    );
    assert_eq!(
        store.query::<String>(
            "SELECT rowid || ':' || message_ordinal FROM message_history_fts ORDER BY rowid"
        ),
        ["10:3", "12:5"]
    );
    assert_eq!(
        store.query::<String>(
            "SELECT message_ordinal || ':' || fts_rowid || ':' || message_time_ms
             FROM message_fts_rowid_map ORDER BY message_ordinal"
        ),
        ["3:10:30", "5:12:60"]
    );
    assert_eq!(
        store.query::<String>(
            "SELECT key || '=' || value FROM schema_migrations_meta WHERE key LIKE 'message_index_skip:%'"
        ),
        [format!("message_index_skip:[\"{SESSION}\",\"a7\"]={{\"ordinal\":5}}")]
    );
    // Search still finds the moved rows by their text.
    assert_eq!(
        store.query::<i64>(
            "SELECT message_ordinal FROM message_history_fts WHERE message_history_fts MATCH 'crash'"
        ),
        [5]
    );
}

/// A message with two search rows, as an old indexer left on THALAMUS's head:
/// the row of the message before it filed under its id. The move keeps the
/// newest row, deletes the other, and records as its search count the rows
/// that stay, so the check at the end of the move finds them all.
#[test]
fn a_message_indexed_twice_keeps_its_newest_search_row() {
    let store = Store::new("twice");
    seed(&store);
    store
        .conn()
        .execute_batch(&format!(
            "INSERT OR REPLACE INTO message_fts_rowid_map_backfill_state (id, completed) VALUES (1, 1);
             INSERT INTO message_history_fts (rowid, session_id, message_ordinal, message_id, role, content)
                 VALUES (9, '{SESSION}', 5, 'a7', 'assistant', 'stray');
             INSERT INTO message_fts_rowid_map (session_id, message_ordinal, fts_rowid, message_time_ms)
                 VALUES ('{SESSION}', 5, 9, 50);"
        ))
        .unwrap();
    run(&store, &numbering()).unwrap();
    assert_eq!(
        store.query::<String>(
            "SELECT rowid || ':' || message_ordinal FROM message_history_fts ORDER BY rowid"
        ),
        ["10:3", "12:5"]
    );
    let progress = crate::move_batches::record(&store.conn(), &record_key(HARNESS, SESSION))
        .unwrap()
        .unwrap();
    let mapped = crate::move_batches::message_rows(
        &store.conn(),
        &crate::storage_name::StorageId::own(SESSION),
    )
    .unwrap();
    assert_eq!(progress["search_rows"], mapped.len() as u64);
    assert_eq!(mapped.len(), 2);
}

/// Two cited blocks of one publication whose numbers shift down, stored so
/// the first row rewritten moves onto the range the second still holds. Seen on WERNI's move,
/// where the rewrite failed on the fact-block table's unique key.
#[test]
fn a_range_that_moves_onto_another_rows_old_range_rewrites() {
    let store = Store::new("shift");
    store.summary(0, (1, "u1"), (6, "a7"));
    store
        .conn()
        .execute_batch(&format!(
            "INSERT INTO memory_publications (publication_id, project_path, source_session_id)
                 VALUES ('p1', '/p', '{SESSION}');
             INSERT INTO memory_fact_blocks (publication_id, source_session_id, start_ordinal, end_ordinal, role, parts_json, joined_text)
                 VALUES ('p1', '{SESSION}', 6, 6, 'user', '[]', 'b'), ('p1', '{SESSION}', 5, 5, 'user', '[]', 'a');"
        ))
        .unwrap();
    run(&store, &numbering()).unwrap();
    assert_eq!(
        store.query::<String>(
            "SELECT start_ordinal || '-' || end_ordinal FROM memory_fact_blocks ORDER BY id"
        ),
        ["5-5", "4-4"]
    );
}

#[test]
fn a_retried_move_does_not_shift_the_numbers_twice() {
    let store = Store::new("retry");
    seed(&store);
    run(&store, &numbering()).unwrap();
    run(&store, &numbering()).unwrap();
    assert_eq!(
        store.query::<String>(
            "SELECT start_message || '-' || end_message FROM compartments ORDER BY sequence"
        ),
        ["1-3", "4-5"]
    );
    // A different transcript can't convert them again.
    let mut other = transcript();
    other.insert(
        0,
        HostMessage {
            source_entry: None,
            source_mid: None,
            merged_into: None,
            mid: "u0".into(),
            entry: None,
            finished_summary: false,
            added: false,
            numbers: Vec::new(),
            pi: None,
            parts: Vec::new(),
            source_parts: None,
        },
    );
    let refused = run(&store, &Numbering::opencode(&other, &newest()).unwrap()).unwrap_err();
    assert!(refused.starts_with("renumber_conflict:"), "{refused}");
}

#[test]
fn a_summary_naming_other_messages_refuses_and_changes_nothing() {
    let store = Store::new("mismatch");
    seed(&store);
    store
        .conn()
        .execute(
            "UPDATE compartments SET end_message_id = 'u6' WHERE sequence = 0",
            [],
        )
        .unwrap();
    let refused = run(&store, &numbering()).unwrap_err();
    assert!(refused.starts_with("ordinal_mismatch:"), "{refused}");
    assert_eq!(
        store.query::<String>(
            "SELECT start_message || '-' || end_message FROM compartments ORDER BY sequence"
        ),
        ["1-4", "5-6"]
    );
    assert_eq!(
        store.query::<i64>("SELECT anchor_ordinal FROM notes ORDER BY id"),
        [6, 4]
    );
    assert!(store
        .query::<String>("SELECT key FROM schema_migrations_meta WHERE key LIKE 'mode3_renumber:%'")
        .is_empty());
}

fn runner_rows(newest: u64) -> Vec<HostMessage> {
    (1..=newest)
        .map(|ordinal| HostMessage {
            mid: format!("runner-{ordinal}"),
            entry: Some(ordinal),
            source_entry: Some(Some(ordinal)),
            source_mid: None,
            merged_into: None,
            finished_summary: false,
            added: false,
            numbers: Vec::new(),
            pi: None,
            parts: Vec::new(),
            source_parts: None,
        })
        .collect()
}

fn runner_numbering_with_omissions(omitted: &[u64]) -> Numbering {
    let mut messages = runner_rows(12171);
    messages.retain(|row| !omitted.contains(&row.source_entry.unwrap().unwrap()));
    for (index, row) in messages.iter_mut().enumerate() {
        row.entry = Some(index as u64 + 1);
    }
    let newest = Cursor::new(messages.len() as u64, "runner-12171", "digest");
    Numbering::runner(&messages, &newest).unwrap()
}

fn store_with_adjacent_runner_summaries(name: &str) -> Store {
    let store = Store::new(name);
    store.summary(120, (12043, "runner-12043"), (12139, "runner-12139"));
    store.summary(121, (12140, "runner-12140"), (12170, "runner-12170"));
    store
}

const RUNNER_SUMMARY_ROWS: &str = "SELECT json_array(sequence, start_message, end_message,
    start_message_id, end_message_id, title, content, p1, created_at)
    FROM compartments ORDER BY sequence";

#[test]
fn runner_move_accepts_missing_summary_interior_ordinals() {
    for (omitted, expected) in [
        (&[12048][..], [(12043, 12138), (12139, 12169)]),
        (&[12048, 12142][..], [(12043, 12138), (12139, 12168)]),
        (&[12048, 12049][..], [(12043, 12137), (12138, 12168)]),
    ] {
        let store = store_with_adjacent_runner_summaries("interior-omissions");
        let numbering = runner_numbering_with_omissions(omitted);
        assert_eq!(
            numbering.missing_interior_source_ordinals(),
            omitted.len() as u64
        );
        let report = std::cell::RefCell::new(RunnerMoveObstacles::default());
        plan_with_report(
            &store.conn(),
            (HARNESS, SESSION),
            &numbering,
            &crate::move_batches::Plan::default(),
            None,
            SummaryCuts::default(),
            Some(&report),
        )
        .unwrap();
        assert!(
            report.borrow().details.is_empty(),
            "{:?}",
            report.borrow().details
        );
        let originals = ContextDb::read_compartments(&store.conn(), HARNESS, SESSION).unwrap();
        for (mut summary, expected_range) in originals.into_iter().zip(expected) {
            numbering.preview_summary(&mut summary).unwrap();
            assert_eq!((summary.start_message, summary.end_message), expected_range);
        }
        run(&store, &numbering).unwrap();
        let [(first_120, last_120), (first_121, last_121)] = expected;
        assert_eq!(
            store.query::<String>(RUNNER_SUMMARY_ROWS),
            [
                format!("[120,{first_120},{last_120},\"runner-12043\",\"runner-12139\",\"t\",\"c\",\"c\",1]"),
                format!("[121,{first_121},{last_121},\"runner-12140\",\"runner-12170\",\"t\",\"c\",\"c\",1]"),
            ],
        );
    }
}

#[test]
fn runner_move_refuses_a_missing_summary_start_or_end() {
    for omitted in [12043, 12139] {
        let store = store_with_adjacent_runner_summaries("missing-summary-boundary");
        let numbering = runner_numbering_with_omissions(&[omitted]);
        let before = store.query::<String>(RUNNER_SUMMARY_ROWS);
        let report = std::cell::RefCell::new(RunnerMoveObstacles::default());
        plan_with_report(
            &store.conn(),
            (HARNESS, SESSION),
            &numbering,
            &crate::move_batches::Plan::default(),
            None,
            SummaryCuts::default(),
            Some(&report),
        )
        .unwrap();
        assert_eq!(report.borrow().counts["ordinal_unmapped"], 1);
        assert!(run(&store, &numbering)
            .unwrap_err()
            .starts_with("ordinal_unmapped: summary 120"));
        assert_eq!(store.query::<String>(RUNNER_SUMMARY_ROWS), before);
    }
}

#[test]
fn runner_move_keeps_summary_bytes_with_no_omissions() {
    let store = store_with_adjacent_runner_summaries("no-interior-omissions");
    let before = store.query::<String>(RUNNER_SUMMARY_ROWS);
    let numbering = runner_numbering_with_omissions(&[]);
    assert_eq!(numbering.missing_interior_source_ordinals(), 0);
    run(&store, &numbering).unwrap();
    assert_eq!(store.query::<String>(RUNNER_SUMMARY_ROWS), before);
}

#[test]
fn runner_move_refuses_a_sparse_summary_covering_only_unnumbered_rows() {
    let store = Store::new("sparse-unnumbered-summary");
    store.summary(1, (1, "runner-1"), (3, "runner-3"));
    let mut messages = runner_rows(4);
    messages.remove(1);
    messages[0].entry = None;
    messages[1].entry = None;
    messages[2].entry = Some(1);
    let numbering = Numbering::runner(&messages, &Cursor::new(1, "runner-4", "digest")).unwrap();
    assert!(run(&store, &numbering)
        .unwrap_err()
        .starts_with("summary_covers_no_runner_entry: summary 1"));
}

fn refuses_summary_end(
    numbering: &Numbering,
    start: (i64, &str),
    end: (i64, &str),
    mismatches: &[(i64, &str, &str)],
) {
    let store = Store::new(&format!("refused-summary-end-{}-{}", start.1, end.1));
    store.summary(1, start, end);
    // Keep the following boundary exact so the other owner-end checks
    // cannot pass merely because there is no witness after summary 1.
    store.summary(2, (5, "runner-5"), (5, "runner-5"));
    let expected: Vec<_> = mismatches
        .iter()
        .map(|(ordinal, stored, actual)| mismatch(1, *ordinal, stored, actual))
        .collect();
    assert_refused_summaries(&store, numbering, &expected);
}

fn mismatch(sequence: i64, ordinal: i64, stored: &str, actual: &str) -> String {
    format!("ordinal_mismatch: summary {sequence} of {SESSION} stores message {stored} at {ordinal}, but the transcript has {actual} there")
}

fn assert_refused_summaries(store: &Store, numbering: &Numbering, expected: &[String]) {
    let mut conn = store.conn();
    let bytes = |conn: &Connection| {
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")
            .unwrap();
        std::fs::read(&store.path).unwrap()
    };
    let before = bytes(&conn);
    let report = std::cell::RefCell::new(RunnerMoveObstacles::default());
    plan_with_report(
        &conn,
        (HARNESS, SESSION),
        numbering,
        &crate::move_batches::Plan::default(),
        None,
        SummaryCuts::default(),
        Some(&report),
    )
    .unwrap();
    let report = report.into_inner();
    assert_eq!(report.details, expected);
    assert_eq!(report.counts["ordinal_mismatch"], expected.len() as u64);
    assert_eq!(
        renumber(&mut conn, HARNESS, SESSION, numbering),
        Err(expected[0].clone())
    );
    assert!(bytes(&conn) == before, "refusal changed the store");
}

fn runner_numbering() -> Numbering {
    Numbering::runner(&runner_rows(5), &Cursor::new(5, "runner-5", "digest")).unwrap()
}

#[test]
fn dead_boundary_same_id_plan_heals_only_the_accepted_id() {
    let store = Store::new("dead-boundary-same-id");
    store.summary(1, (1, "runner-1"), (1, "runner-1"));
    store.summary(2, (2, "runner-2"), (3, "missing-message"));
    store.summary(3, (4, "runner-4"), (4, "runner-4"));
    store.summary(4, (5, "runner-5"), (6, "runner-5"));
    store.summary(5, (7, "runner-7"), (7, "runner-7"));
    let endpoints =
        "SELECT start_message_id || ',' || end_message_id FROM compartments ORDER BY sequence";
    let mut expected = store.query::<String>(endpoints);
    assert_eq!(expected[1], "runner-2,missing-message");
    assert_eq!(expected[3], "runner-5,runner-5");
    expected[1] = "runner-2,runner-3".into();
    let numbering =
        Numbering::runner(&runner_rows(7), &Cursor::new(7, "runner-7", "digest")).unwrap();
    run(&store, &numbering).unwrap();
    assert_eq!(store.query::<String>(endpoints), expected, "only the accepted dead id should be replaced; the owner end and all exact ids stay verbatim");
}

/// A runner can replace the message at a number, for example when it gives up
/// a stopped reply for the one that the program stored.
#[test]
fn dead_id_of_a_one_message_summary_heals_between_two_exact_neighbours() {
    let endpoints =
        "SELECT start_message_id || ',' || end_message_id FROM compartments ORDER BY sequence";
    let numbering = runner_numbering();
    let store = |name: &str, before: (i64, &str), after: Option<(i64, &str)>| {
        let store = Store::new(&format!("dead-one-message-{name}"));
        store.summary(1, (1, "runner-1"), before);
        store.summary(2, (3, "replaced"), (3, "replaced"));
        if let Some(after) = after {
            store.summary(3, after, (5, "runner-5"));
        }
        store
    };
    let healed = store("healed", (2, "runner-2"), Some((4, "runner-4")));
    run(&healed, &numbering).unwrap();
    assert_eq!(
        healed.query::<String>(endpoints),
        [
            "runner-1,runner-2",
            "runner-3,runner-3",
            "runner-4,runner-5"
        ]
    );

    let refused = mismatch(2, 3, "replaced", "runner-3");
    // Without a summary after it, or with a gap beside it, nothing shows
    // that the numbers on that side belong to this transcript.
    for (name, before, after) in [
        ("newest", (2, "runner-2"), None),
        ("gap-before", (1, "runner-1"), Some((4, "runner-4"))),
        ("gap-after", (2, "runner-2"), Some((5, "runner-5"))),
    ] {
        let store = store(name, before, after);
        assert_eq!(run(&store, &numbering).unwrap_err(), refused, "{name}");
    }
    // Two messages with two dead ids: no exact id lies in the range.
    let two = Store::new("dead-two-messages");
    two.summary(1, (1, "runner-1"), (1, "runner-1"));
    two.summary(2, (2, "gone-2"), (3, "gone-3"));
    two.summary(3, (4, "runner-4"), (5, "runner-5"));
    assert_eq!(
        run(&two, &numbering).unwrap_err(),
        mismatch(2, 2, "gone-2", "runner-2")
    );
}

#[test]
fn dead_boundary_refuses_id_on_an_unnumbered_source_marker() {
    let store = Store::new("dead-boundary-marker");
    store.summary(1, (1, "runner-1"), (2, "source-marker"));
    store.summary(2, (3, "runner-3"), (4, "runner-4"));
    let mut rows = runner_rows(5);
    for row in &mut rows {
        row.source_mid = Some(row.mid.clone());
        row.mid = format!("target-{}", row.entry.unwrap());
    }
    rows.insert(
        3,
        HostMessage {
            mid: "source-marker".into(),
            entry: None,
            source_entry: Some(None),
            source_mid: None,
            merged_into: None,
            added: false,
            finished_summary: true,
            numbers: Vec::new(),
            pi: None,
            parts: Vec::new(),
            source_parts: None,
        },
    );
    let numbering = Numbering::runner(&rows, &Cursor::new(5, "target-5", "digest")).unwrap();
    assert_eq!(run(&store, &numbering).unwrap_err(), format!("ordinal_mismatch: summary 1 of {SESSION} stores message source-marker at 2, but the transcript has runner-2 there"));
}

#[test]
fn legacy_owner_end_refuses_two_rows_before() {
    refuses_summary_end(
        &runner_numbering(),
        (1, "runner-1"),
        (4, "runner-2"),
        &[(4, "runner-2", "runner-4")],
    );
}

#[test]
fn legacy_owner_end_refuses_row_after() {
    refuses_summary_end(
        &runner_numbering(),
        (1, "runner-1"),
        (4, "runner-5"),
        &[(4, "runner-5", "runner-4")],
    );
}

#[test]
fn legacy_owner_end_refuses_shifted_start_and_end() {
    refuses_summary_end(
        &runner_numbering(),
        (2, "runner-1"),
        (4, "runner-3"),
        &[(2, "runner-1", "runner-2"), (4, "runner-3", "runner-4")],
    );
}

#[test]
fn legacy_owner_end_refuses_missing_start() {
    refuses_summary_end(
        &runner_numbering(),
        (2, ""),
        (4, "runner-3"),
        &[(4, "runner-3", "runner-4")],
    );
}

#[test]
fn legacy_owner_end_refuses_another_transcript() {
    // Even if the first message agrees, an id not in the list does not.
    let store = Store::new("foreign-unanchored-end");
    store.summary(1, (1, "runner-1"), (4, "different-chat-3"));
    assert_refused_summaries(
        &store,
        &runner_numbering(),
        &[mismatch(1, 4, "different-chat-3", "runner-4")],
    );
}

fn probe_numbering(ids: impl IntoIterator<Item = u64>) -> Numbering {
    let mut rows = Vec::new();
    for (index, id) in ids.into_iter().enumerate() {
        let ordinal = index as u64 + 1;
        rows.push(HostMessage {
            mid: format!("t-m{id}"),
            entry: Some(ordinal),
            source_entry: Some(Some(ordinal)),
            source_mid: Some(format!("m{id}")),
            merged_into: None,
            added: false,
            finished_summary: false,
            numbers: Vec::new(),
            pi: None,
            parts: Vec::new(),
            source_parts: None,
        });
    }
    let last = rows.last().unwrap();
    Numbering::runner_for_move(
        &rows,
        &Cursor::new(last.entry.unwrap(), &last.mid, "digest"),
        true,
    )
    .unwrap()
}

/// Six messages of a chat that moves to another program: a prompt, its
/// answer, a prompt whose answer (4) failed, the next prompt (5), which is
/// joined to the one before, and its answer.
fn numbering_with_a_failed_answer() -> Numbering {
    translated(&[Some(1), Some(2), Some(3), None, None, Some(4)])
}

/// Messages numbered from 1 whose destination entries are `targets`.
fn translated(targets: &[Option<u64>]) -> Numbering {
    let rows: Vec<_> = (1u64..)
        .zip(targets.iter().copied())
        .map(|(source, entry)| HostMessage {
            mid: entry.map_or_else(String::new, |entry| format!("t-{entry}")),
            entry,
            source_entry: Some(Some(source)),
            source_mid: Some(format!("m{source}")),
            merged_into: (entry.is_none() && source == 5).then_some(3),
            added: false,
            finished_summary: false,
            numbers: Vec::new(),
            pi: None,
            parts: Vec::new(),
            source_parts: None,
        })
        .collect();
    let newest = targets.iter().flatten().max().unwrap();
    let cursor = Cursor::new(*newest, format!("t-{newest}"), "digest");
    Numbering::runner_for_move(&rows, &cursor, true).unwrap()
}

#[test]
fn a_summary_of_messages_without_an_entry_shares_the_one_before() {
    let ranges = "SELECT start_message||'-'||end_message||' '||start_message_id||' '||end_message_id FROM compartments ORDER BY sequence";
    // The joined prompt, the failed answer, and both in one summary.
    for (name, before, without, after) in [
        ("joined", (1, 4), (5, 5), (6, 6)),
        ("failed", (1, 3), (4, 4), (5, 6)),
        ("both", (1, 3), (4, 5), (6, 6)),
    ] {
        let store = Store::new(&format!("no-entry-{name}"));
        for (sequence, (start, end)) in (1..).zip([before, without, after]) {
            store.summary(
                sequence,
                (start, &format!("m{start}")),
                (end, &format!("m{end}")),
            );
        }
        run(&store, &numbering_with_a_failed_answer()).unwrap();
        assert_eq!(
            store.query::<String>(ranges),
            ["1-3 t-1 t-3", "3-3 t-3 t-3", "4-4 t-4 t-4"],
            "{name}"
        );
    }
}

#[test]
fn a_summary_of_messages_without_an_entry_needs_one_before() {
    let store = Store::new("no-entry-before");
    store.summary(1, (1, "m1"), (1, "m1"));
    store.summary(2, (2, "m2"), (2, "m2"));
    assert!(run(&store, &translated(&[None, Some(1), Some(2)]))
        .unwrap_err()
        .starts_with("summary_covers_no_runner_entry: summary 1"));
}

#[test]
fn a_shared_entry_does_not_count_as_summarized() {
    // Nothing summarizes message 3, whose entry the second summary shares.
    let store = Store::new("shared-entry-gap");
    store.summary(1, (1, "m1"), (2, "m2"));
    store.summary(2, (4, "m4"), (4, "m4"));
    let refused = run(&store, &numbering_with_a_failed_answer()).unwrap_err();
    assert_eq!(
        refused,
        "summaries_do_not_reach_newest: destination entry 3 is not summarized"
    );
}

fn owner_probe_store(name: &str) -> Store {
    let store = Store::new(name);
    store.summary(1, (1, "m1"), (3, "m3"));
    store.summary(2, (4, "m4"), (6, "m6"));
    store
}

fn refuses_deletion_in_newest_summary(name: &str, end: i64, newest: u64) {
    let store = owner_probe_store(name);
    let stored_end = format!("m{end}");
    store.summary(3, (7, "m7"), (end, &stored_end));
    let numbering = probe_numbering((1..=newest).filter(|&id| id != 8));
    let actual_end = format!("m{}", end + 1);
    assert_refused_summaries(&store, &numbering, &[format!(
        "{}. The chat's newest summary was stored in an older form. The chat can move once it has a newer summary.",
        mismatch(3, end, &stored_end, &actual_end)
    )]);
}

#[test]
fn oe_delete_inside_newest_m8() {
    refuses_deletion_in_newest_summary("owner-delete-newest", 9, 10);
}

#[test]
fn oe_delete_m8_inside_wide_newest() {
    refuses_deletion_in_newest_summary("owner-delete-wide-newest", 11, 12);
}

#[test]
fn oe_delete_inside_newest_plus_append() {
    // Row 10 would now fall behind the cut, but was never summarized.
    refuses_deletion_in_newest_summary("owner-delete-append", 9, 11);
}

#[test]
fn oe_control_owner_shape() {
    let store = Store::new("owner-middle-control");
    store.summary(1, (1, "m1"), (3, "m3"));
    store.summary(2, (4, "m4"), (6, "m5"));
    store.summary(3, (7, "m7"), (9, "m9"));
    run(&store, &probe_numbering(1..=10)).unwrap();
    assert_eq!(
        store.query::<String>(
            "SELECT start_message_id || ',' || end_message_id FROM compartments ORDER BY sequence"
        ),
        ["t-m1,t-m3", "t-m4,t-m6", "t-m7,t-m9"]
    );
}

#[test]
fn oe_one_row_summary_end_before_start() {
    let store = Store::new("owner-before-start");
    store.summary(1, (1, "m1"), (3, "m3"));
    store.summary(2, (4, "m4"), (4, "m4"));
    store.summary(3, (5, "m5"), (5, "m4"));
    store.summary(4, (6, "m6"), (6, "m6"));
    store.summary(5, (7, "m7"), (9, "m9"));
    assert_refused_summaries(
        &store,
        &probe_numbering(1..=10),
        &[mismatch(3, 5, "m4", "m5")],
    );
}

#[test]
fn owner_end_refuses_noncontiguous_next_start() {
    let store = Store::new("owner-next-overlaps");
    store.summary(1, (1, "m1"), (3, "m3"));
    store.summary(2, (4, "m4"), (6, "m5"));
    store.summary(3, (6, "m6"), (9, "m9"));
    assert_refused_summaries(
        &store,
        &probe_numbering(1..=10),
        &[mismatch(2, 6, "m5", "m6")],
    );
}

#[test]
fn owner_end_refuses_inexact_next_start() {
    let store = Store::new("owner-next-inexact");
    store.summary(1, (1, "m1"), (3, "m3"));
    store.summary(2, (4, "m4"), (6, "m5"));
    store.summary(3, (7, "m8"), (9, "m9"));
    assert_refused_summaries(
        &store,
        &probe_numbering(1..=10),
        &[mismatch(2, 6, "m5", "m6"), mismatch(3, 7, "m8", "m7")],
    );
}

#[test]
fn db_dead_id_is_destination_id_of_row_5() {
    let store = Store::new("dead-end-is-destination-id");
    store.summary(1, (1, "m1"), (3, "m3"));
    store.summary(2, (4, "m4"), (6, "t-m5"));
    store.summary(3, (7, "m7"), (9, "m9"));
    assert_refused_summaries(
        &store,
        &probe_numbering(1..=10),
        &[mismatch(2, 6, "t-m5", "m6")],
    );
}

#[test]
fn a_range_covering_only_marker_rows_refuses() {
    let store = Store::new("unmapped");
    store.summary(0, (4, "opener"), (4, "opener"));
    let refused = run(&store, &numbering()).unwrap_err();
    assert!(
        refused.starts_with("summary_covers_no_runner_entry:"),
        "{refused}"
    );
}

#[test]
fn the_message_list_must_end_at_the_newest_message_with_rising_entries() {
    let mut short = transcript();
    short.pop();
    let refused = Numbering::opencode(&short, &newest()).unwrap_err();
    assert!(refused.starts_with("invalid_messages:"), "{refused}");
    let mut falling = transcript();
    falling[2].entry = Some(1);
    let refused = Numbering::opencode(&falling, &newest()).unwrap_err();
    assert!(refused.starts_with("invalid_messages:"), "{refused}");
}

/// OpenCode 2's conversion drops an assistant step that ended with no
/// content, so a session can end in plugin-numbered rows the runner doesn't
/// have. A summary ending on one still maps, to the newest entry.
#[test]
fn rows_the_runner_left_out_after_the_newest_entry_map_to_it() {
    let mut rows = transcript();
    for mid in ["dead8", "dead9"] {
        rows.push(HostMessage {
            source_entry: None,
            source_mid: None,
            merged_into: None,
            mid: mid.into(),
            entry: None,
            finished_summary: false,
            added: false,
            numbers: Vec::new(),
            pi: None,
            parts: Vec::new(),
            source_parts: None,
        });
    }
    let numbering = Numbering::opencode(&rows, &newest()).unwrap();
    let store = Store::new("trailing");
    store.summary(0, (1, "u1"), (8, "dead9"));
    run(&store, &numbering).unwrap();
    assert_eq!(
        store.query::<String>("SELECT start_message || '-' || end_message FROM compartments"),
        ["1-5"]
    );
    // A list that stops short of the newest entry still refuses.
    let mut short = rows.clone();
    short.retain(|row| row.mid != "a7");
    let refused = Numbering::opencode(&short, &newest()).unwrap_err();
    assert!(refused.starts_with("invalid_messages:"), "{refused}");
}

#[test]
fn a_transcript_without_compactions_changes_no_number() {
    let store = Store::new("identity");
    store.summary(0, (1, "u1"), (2, "a2"));
    let plain = vec![
        HostMessage {
            mid: "u1".into(),
            source_entry: None,
            source_mid: None,
            merged_into: None,
            entry: Some(1),
            finished_summary: false,
            added: false,
            numbers: Vec::new(),
            pi: None,
            parts: Vec::new(),
            source_parts: None,
        },
        HostMessage {
            mid: "a2".into(),
            source_entry: None,
            source_mid: None,
            merged_into: None,
            entry: Some(2),
            finished_summary: false,
            added: false,
            numbers: Vec::new(),
            pi: None,
            parts: Vec::new(),
            source_parts: None,
        },
    ];
    let numbering = Numbering::opencode(&plain, &Cursor::new(2, "a2", "d")).unwrap();
    assert!(numbering.is_identity());
    run(&store, &numbering).unwrap();
    assert_eq!(
        store.query::<String>("SELECT start_message || '-' || end_message FROM compartments"),
        ["1-2"]
    );
}

/// The same transcript after its store is converted to OpenCode 2: the
/// compaction pair is one marker row, a delegated-task prompt and its answer
/// are gone, user message u6 gets a `synthetic` row with a new id right after
/// it, and a `system` notice is added at the end. The plugin numbered the
/// OpenCode 1 rows 1, 2, 3, 4 (opener), 5 (task), 6 (task answer), 7 (u6),
/// 8 (a7); the runner's entries are 1, 2, 3, -, -, -, 4 (u6), 5 (its added
/// row), 6 (a7), 7 (the notice).
fn converted() -> Vec<HostMessage> {
    let row = |mid: &str, entry: Option<u64>, finished_summary: bool, added: bool| HostMessage {
        source_entry: None,
        source_mid: None,
        merged_into: None,
        mid: mid.into(),
        entry,
        finished_summary,
        added,
        numbers: Vec::new(),
        pi: None,
        parts: Vec::new(),
        source_parts: None,
    };
    vec![
        row("u1", Some(1), false, false),
        row("a2", Some(2), false, false),
        row("u3", Some(3), false, false),
        row("opener", None, false, false),
        row("summary", None, true, false),
        row("task", None, false, false),
        row("task-answer", None, false, false),
        row("u6", Some(4), false, false),
        row("u6-synthetic", Some(5), false, true),
        row("a7", Some(6), false, false),
        row("notice", Some(7), false, true),
    ]
}

#[test]
fn a_store_converted_to_opencode_2_maps_by_id_and_rows_added_after_a_message_count_with_it() {
    let store = Store::new("converted");
    store.summary(0, (1, "u1"), (3, "u3"));
    store.summary(1, (4, "opener"), (7, "u6"));
    store.summary(2, (8, "a7"), (8, "a7"));
    let conn = store.conn();
    conn.execute_batch(&format!(
        "INSERT INTO notes (type, content, session_id, created_at, updated_at, harness, anchor_ordinal)
             VALUES ('session', 'after u6', '{SESSION}', 1, 1, '{HARNESS}', 7),
                    ('session', 'at the task', '{SESSION}', 1, 1, '{HARNESS}', 5);"
    ))
    .unwrap();
    let numbering = Numbering::opencode(&converted(), &Cursor::new(7, "notice", "d")).unwrap();
    assert!(!numbering.is_identity());
    run(&store, &numbering).unwrap();
    // The summary ending at u6 also covers its added synthetic row, so that
    // text doesn't show raw after the cut; the last one covers the notice.
    assert_eq!(
        store.query::<String>(
            "SELECT start_message || '-' || end_message FROM compartments ORDER BY sequence"
        ),
        ["1-3", "4-5", "6-7"]
    );
    assert_eq!(
        store.query::<i64>("SELECT anchor_ordinal FROM notes ORDER BY id"),
        [5, 3]
    );
}

/// A runner can keep the compaction pair as entries of their own (Broca's
/// import of an OpenCode 1 session does). The plugin numbered the opener and
/// gave the finished summary no number, so the summary that ends at the
/// opener must also cover the pair's second row: the next moved summary
/// starts right after it, with no entry left between the two.
#[test]
fn a_finished_summary_the_runner_kept_as_an_entry_counts_with_the_message_before_it() {
    let row = |mid: &str, entry: u64, finished_summary: bool| HostMessage {
        source_entry: None,
        source_mid: None,
        merged_into: None,
        mid: mid.into(),
        entry: Some(entry),
        finished_summary,
        added: false,
        numbers: Vec::new(),
        pi: None,
        parts: Vec::new(),
        source_parts: None,
    };
    let rows = vec![
        row("u1", 1, false),
        row("a2", 2, false),
        row("opener", 3, false),
        row("summary", 4, true),
        row("u5", 5, false),
        row("a6", 6, false),
    ];
    let store = Store::new("kept-summary");
    // The plugin's numbers: u1 1, a2 2, opener 3, u5 4, a6 5.
    store.summary(0, (1, "u1"), (3, "opener"));
    store.summary(1, (4, "u5"), (5, "a6"));
    let numbering = Numbering::opencode(&rows, &Cursor::new(6, "a6", "d")).unwrap();
    run(&store, &numbering).unwrap();
    assert_eq!(
        store.query::<String>(
            "SELECT start_message || '-' || end_message FROM compartments ORDER BY sequence"
        ),
        ["1-4", "5-6"]
    );
}

#[test]
fn an_added_row_cannot_be_a_finished_summary() {
    let mut rows = converted();
    rows[8].finished_summary = true;
    let refused = Numbering::opencode(&rows, &Cursor::new(7, "notice", "d")).unwrap_err();
    assert!(refused.starts_with("invalid_messages:"), "{refused}");
}

/// A Pi branch, root to leaf, with the runner's entries. The plugin numbers
/// it 1 u1, 2 a2, 3 b5 (a bashExecution message takes a number while the
/// results before it wait), 4 u6 (with t3 and t4 folded in, and the custom
/// message after it), 5 a8, 6 synth-user-t9 (a result run with no user
/// message after it), 7 a10 (with the result without a call id after it),
/// 8 u13, 9 a14. The runner counts every message entry and the custom
/// message, and neither the model change nor the compaction.
fn pi_branch() -> Vec<HostMessage> {
    let row =
        |mid: &str, entry: Option<u64>, kind: &str, role: Option<&str>, call: bool| HostMessage {
            source_entry: None,
            source_mid: None,
            merged_into: None,
            mid: mid.into(),
            entry,
            finished_summary: false,
            added: false,
            numbers: Vec::new(),
            pi: Some(PiRow {
                kind: kind.into(),
                role: role.map(Into::into),
                has_tool_call_id: call,
            }),
            parts: Vec::new(),
            source_parts: None,
        };
    let message =
        |mid: &str, entry: u64, role: &str| row(mid, Some(entry), "message", Some(role), false);
    vec![
        row("mc", None, "model_change", None, false),
        message("u1", 1, "user"),
        message("a2", 2, "assistant"),
        row("t3", Some(3), "message", Some("toolResult"), true),
        row("t4", Some(4), "message", Some("toolResult"), true),
        message("b5", 5, "bashExecution"),
        message("u6", 6, "user"),
        row("cm7", Some(7), "custom_message", None, false),
        message("a8", 8, "assistant"),
        row("t9", Some(9), "message", Some("toolResult"), true),
        message("a10", 10, "assistant"),
        row("t11", Some(11), "message", Some("toolResult"), false),
        row("c12", None, "compaction", None, false),
        message("u13", 12, "user"),
        message("a14", 13, "assistant"),
        row("label", None, "label", None, false),
    ]
}

fn pi_newest() -> Cursor {
    Cursor::new(13, "a14", "d")
}

fn pi_summary(
    store: &Store,
    sequence: i64,
    (start, start_id): (i64, &str),
    (end, end_id): (i64, &str),
) {
    store
        .conn()
        .execute(
            "INSERT INTO compartments (session_id, sequence, start_message, end_message,
                 start_message_id, end_message_id, title, content, p1, created_at, harness)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 't', 'c', 'c', 1, 'pi')",
            params![SESSION, sequence, start, end, start_id, end_id],
        )
        .unwrap();
}

fn pi_run(store: &Store) -> Result<(), String> {
    let mut conn = store.conn();
    let numbering = Numbering::pi(&pi_branch(), &pi_newest())?.align_pi(&conn, "pi", SESSION)?;
    renumber(&mut conn, "pi", SESSION, &numbering)
}

#[test]
fn a_pi_branch_maps_folded_results_and_skipped_entries_to_the_message_they_belong_to() {
    let store = Store::new("pi");
    pi_summary(&store, 0, (1, "u1"), (4, "u6"));
    pi_summary(&store, 1, (5, "a8"), (6, "synth-user-t9"));
    pi_summary(&store, 2, (7, "a10"), (9, "a14"));
    store
        .conn()
        .execute_batch(&format!(
            "INSERT INTO message_history_source (session_id, message_id, message_ordinal, source_version, normalized_content_hash, role, harness, updated_at)
                 VALUES ('{SESSION}', 'u6', 4, 'v', 'h', 'user', 'pi', 1),
                        ('{SESSION}', 'synth-user-t9', 6, 'v', 'h', 'user', 'pi', 1),
                        ('{SESSION}', 'a14', 9, 'v', 'h', 'assistant', 'pi', 1);
             INSERT INTO notes (type, content, session_id, created_at, updated_at, harness, anchor_ordinal)
                 VALUES ('session', 'n', '{SESSION}', 1, 1, 'pi', 7);"
        ))
        .unwrap();
    pi_run(&store).unwrap();

    // u6's summary also covers the results folded into it (3, 4) and the
    // custom message after it (7); a10's covers the result without a call id.
    assert_eq!(
        store.query::<String>(
            "SELECT start_message || '-' || end_message FROM compartments ORDER BY sequence"
        ),
        ["1-7", "8-9", "10-13"]
    );
    assert_eq!(
        store.query::<String>(
            "SELECT message_id || ':' || message_ordinal FROM message_history_source ORDER BY message_ordinal"
        ),
        ["u6:6", "synth-user-t9:9", "a14:13"]
    );
    assert_eq!(store.query::<i64>("SELECT anchor_ordinal FROM notes"), [11]);
}

#[test]
fn pi_numbers_stored_ahead_of_a_branch_that_lost_entries_are_lined_up_first() {
    let store = Store::new("pi-offset");
    // One message before u1 is gone from the file, so the plugin numbered
    // the branch from 2, behind a number for the lost message.
    pi_summary(&store, 0, (1, "lost"), (5, "u6"));
    pi_summary(&store, 1, (6, "a8"), (7, "synth-user-t9"));
    pi_summary(&store, 2, (8, "a10"), (10, "a14"));
    pi_run(&store).unwrap();
    assert_eq!(
        store.query::<String>(
            "SELECT start_message || '-' || end_message FROM compartments ORDER BY sequence"
        ),
        ["1-7", "8-9", "10-13"]
    );
}

#[test]
fn a_pi_summary_the_branch_cannot_place_refuses_and_changes_nothing() {
    let store = Store::new("pi-unanchored");
    pi_summary(&store, 0, (1, "u1"), (4, "elsewhere"));
    let error = pi_run(&store).unwrap_err();
    assert!(error.starts_with("ordinal_unanchored:"), "{error}");
    let store = Store::new("pi-disagree");
    pi_summary(&store, 0, (1, "u1"), (4, "u6"));
    // Its end says offset 0, its start says 1.
    pi_summary(&store, 1, (6, "a8"), (6, "synth-user-t9"));
    let error = pi_run(&store).unwrap_err();
    assert!(error.starts_with("ordinal_unanchored:"), "{error}");
    assert_eq!(
        store.query::<String>(
            "SELECT start_message || '-' || end_message FROM compartments ORDER BY sequence"
        ),
        ["1-4", "6-6"]
    );
}

#[test]
fn a_pi_list_must_say_what_each_entry_is_and_end_at_the_newest_message() {
    let mut rows = pi_branch();
    rows[1].pi = None;
    assert!(Numbering::pi(&rows, &pi_newest())
        .unwrap_err()
        .starts_with("invalid_messages:"));
    let mut rows = pi_branch();
    rows.truncate(rows.len() - 3);
    assert!(Numbering::pi(&rows, &pi_newest())
        .unwrap_err()
        .starts_with("invalid_messages:"));
}

fn oc1(mid: &str, finished_summary: bool) -> OpenCode1Row {
    OpenCode1Row {
        mid: mid.into(),
        finished_summary,
    }
}

fn oc2(id: &str, number: Option<u64>, compaction: bool) -> OpenCode2Row {
    OpenCode2Row {
        id: id.into(),
        number,
        compaction,
    }
}

fn shape(messages: &[HostMessage]) -> Vec<(String, Option<u64>, bool, bool)> {
    messages
        .iter()
        .map(|m| (m.mid.clone(), m.entry, m.finished_summary, m.added))
        .collect()
}

/// A compaction pair becomes one marker row under the opener's id, the
/// summary row vanishes, and an added row (new id) follows the row before it.
#[test]
fn an_opencode1_session_converted_to_opencode2_lines_up_by_id() {
    let rows = [
        oc1("u1", false),
        oc1("a1", false),
        oc1("open", false),
        oc1("sum", true),
        oc1("u2", false),
        oc1("a2", false),
    ];
    let converted = [
        oc2("u1", Some(1), false),
        oc2("a1", Some(2), false),
        oc2("open", None, true),
        oc2("u2", Some(3), false),
        oc2("note", Some(4), false),
        oc2("a2", Some(5), false),
    ];
    let messages = opencode1_to_2(&rows, &converted).unwrap();
    let row = |mid: &str, entry: Option<u64>, summary: bool, added: bool| {
        (mid.to_owned(), entry, summary, added)
    };
    assert_eq!(
        shape(&messages),
        vec![
            row("u1", Some(1), false, false),
            row("a1", Some(2), false, false),
            row("open", None, false, false),
            row("sum", None, true, false),
            row("u2", Some(3), false, false),
            row("note", Some(4), false, true),
            row("a2", Some(5), false, false),
        ]
    );
    // The list feeds the OpenCode numbering as any other.
    Numbering::opencode(&messages, &Cursor::new(5, "a2", "")).unwrap();
}

#[test]
fn opencode_lists_that_disagree_on_order_or_start_with_an_added_row_refuse() {
    let rows = [oc1("u1", false), oc1("a1", false)];
    let swapped = [oc2("a1", Some(1), false), oc2("u1", Some(2), false)];
    assert!(opencode1_to_2(&rows, &swapped)
        .unwrap_err()
        .starts_with("order_differs"));
    let added_first = [oc2("new", Some(1), false), oc2("u1", Some(2), false)];
    assert!(opencode1_to_2(&rows, &added_first)
        .unwrap_err()
        .starts_with("added_row_first"));
}
