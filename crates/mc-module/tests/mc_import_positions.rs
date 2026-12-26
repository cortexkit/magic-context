use std::{fs, path::Path};

use base64::{engine::general_purpose::STANDARD, Engine};
use mc_module::import::{
    list::{ImportList, ListNewest},
    positions::{build, Positions},
    wire::{ListMismatchCause, Refusal, Source},
};
use mc_module::move_renumber::{HostMessage, PiRow};
use rusqlite::{params, Connection};

// Old Pi and OMP rows use the journal's UUID verbatim, not the destination
// session name (for Pi, `ses_` followed by the UUID without dashes).
const SESSION: &str = "106d6ead-37c4-4c7e-8325-9091d9028346";

fn snapshot() -> Connection {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(&include_str!("../testdata/context-schema.sql").replace(":applied_at", "0"))
        .unwrap();
    db
}

fn summary(db: &Connection, harness: &str, sequence: i64, start: (i64, &str), end: (i64, &str)) {
    db.execute(
        "INSERT INTO compartments (session_id, harness, sequence, start_message, end_message,
           start_message_id, end_message_id, title, content, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'title', 'text', 1)",
        params![SESSION, harness, sequence, start.0, end.0, start.1, end.1],
    )
    .unwrap();
}

fn source_ordinal(db: &Connection, harness: &str, ordinal: i64, mid: &str) {
    db.execute(
        "INSERT INTO message_history_source
           (session_id, harness, message_ordinal, message_id, source_version, normalized_content_hash, role, updated_at)
         VALUES (?1, ?2, ?3, ?4, 'v', 'hash', 'user', 1)",
        params![SESSION, harness, ordinal, mid],
    )
    .unwrap();
}

fn row(mid: &str, entry: Option<u64>) -> HostMessage {
    HostMessage {
        mid: mid.into(),
        source_mid: None,
        merged_into: None,
        entry,
        source_entry: None,
        finished_summary: false,
        added: false,
        pi: None,
        numbers: Vec::new(),
        parts: Vec::new(),
        source_parts: None,
    }
}

fn pi(
    mid: &str,
    entry: Option<u64>,
    kind: &str,
    role: Option<&str>,
    has_call: bool,
) -> HostMessage {
    HostMessage {
        pi: Some(PiRow {
            kind: kind.into(),
            role: role.map(str::to_owned),
            has_tool_call_id: has_call,
        }),
        ..row(mid, entry)
    }
}

fn message(mid: &str, entry: u64, role: &str) -> HostMessage {
    pi(mid, Some(entry), "message", Some(role), false)
}

fn list(messages: Vec<HostMessage>) -> ImportList {
    let newest = messages.iter().rev().find_map(|row| {
        Some(ListNewest {
            ordinal: row.entry?,
            mid: row.mid.clone(),
            digest: Some("sealed".into()),
        })
    });
    ImportList {
        messages,
        tag_floor: None,
        newest,
    }
}

fn positions<'a>(
    db: &Connection,
    harness: &str,
    list: &'a ImportList,
    database: Option<&Path>,
) -> Result<Positions<'a>, Refusal> {
    build(
        db,
        &Source {
            harness: harness.into(),
            session: SESSION.into(),
        },
        list,
        database,
    )
}

fn assert_cause(result: Result<Positions<'_>, Refusal>, cause: ListMismatchCause) {
    match result.unwrap_err() {
        Refusal::ListMismatch { detail, .. } => assert_eq!(detail.cause, cause),
        other => panic!("expected list_mismatch with {cause:?}, got {other:?}"),
    }
}

fn bounds(positions: &Positions<'_>) -> Vec<(i64, i64, &'static str)> {
    positions
        .summaries
        .iter()
        .map(|s| (s.start_message, s.end_message, s.harness))
        .collect()
}

/// The last ordinals of the summaries the copy holds, in sequence order.
fn stored_ends(db: &Connection) -> Vec<i64> {
    db.prepare("SELECT end_message FROM compartments ORDER BY sequence")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

#[test]
fn omp_history_before_reset_is_detached_and_has_no_cut() {
    let db = snapshot();
    // No alignment input should reserve a slot for each pre-reset ordinal.
    let end = 1_i64 << 40;
    summary(&db, "omp", 1, (end - 2, "old-u"), (end, "old-a"));
    let list = list(vec![message("u", 1, "user"), message("a", 2, "assistant")]);
    let mapped = positions(&db, "oh-my-pi", &list, None).unwrap();
    assert_eq!(mapped.omp_offset, Some(end));
    assert_eq!(bounds(&mapped), [(0, 0, "omp")]);
    assert!(mapped.summaries[0].start_message_id.is_empty());
    assert!(mapped.summaries[0].end_message_id.is_empty());
    assert_eq!(mapped.summaries[0].covered_rows, None);
    assert_eq!(mapped.cut(), None);
    assert_eq!(mapped.summaries_left_out, 0);
    assert_eq!(
        (mapped.ordinal_at_row(0), mapped.ordinal_at_row(1)),
        (Some(end + 1), Some(end + 2))
    );
    assert_eq!(
        db.query_row("SELECT count(*) FROM compartments", [], |row| row
            .get::<_, i64>(0))
            .unwrap(),
        1
    );
}

#[test]
fn omp_keeps_both_sides_of_reset_in_destination_coordinates() {
    let db = snapshot();
    summary(&db, "omp", 1, (1, "old-u"), (9, "old-a"));
    summary(&db, "omp", 2, (11, "u"), (13, "synth-user-r1"));
    summary(&db, "omp", 3, (87, "a2"), (90, "not-listed"));
    source_ordinal(&db, "omp", 14, "a2");
    let list = list(vec![
        message("u", 1, "user"),
        message("a", 2, "assistant"),
        pi("r1", Some(3), "message", Some("toolResult"), true),
        pi("custom", Some(4), "custom_message", None, false),
        HostMessage {
            source_mid: Some("r2".into()),
            ..pi("native-r2", Some(5), "message", Some("toolResult"), true)
        },
        message("a2", 6, "assistant"),
    ]);
    let mapped = positions(&db, "oh-my-pi", &list, None).unwrap();
    assert_eq!(mapped.omp_offset, Some(10));
    assert_eq!(bounds(&mapped), [(0, 0, "omp"), (1, 5, "omp")]);
    assert_eq!(mapped.range("omp", 11, 13), Some((1, 5)));
    assert_eq!(mapped.summaries[1].covered_rows, Some(0..=4));
    assert_eq!(mapped.row_for("synth-user-r1"), Some(2));
    assert_eq!(mapped.row_for("custom"), Some(3));
    assert_eq!(
        (0..6)
            .map(|row| mapped.ordinal_at_row(row))
            .collect::<Vec<_>>(),
        [Some(11), Some(12), Some(13), Some(12), Some(13), Some(14)]
    );
    assert_eq!(mapped.cut(), Some((5, "native-r2")));
    assert_eq!(mapped.row_for("r2"), Some(4));
    assert_eq!(mapped.summaries_left_out, 1);
    assert_eq!(mapped.alignment_warnings, 0);
    // The plan leaves the summary past the list out; the copy still holds it
    // for another import of this chat.
    assert_eq!(stored_ends(&db), [9, 13, 90]);
}

#[test]
fn omp_uses_provenance_without_a_listed_summary_boundary() {
    let db = snapshot();
    summary(&db, "omp", 1, (1, "old-u"), (9, "old-a"));
    source_ordinal(&db, "omp", 21, "u");
    let list = list(vec![message("u", 1, "user"), message("a", 2, "assistant")]);
    let mapped = positions(&db, "oh-my-pi", &list, None).unwrap();
    assert_eq!(mapped.omp_offset, Some(20));
    assert_eq!(mapped.cut(), None);
    assert_eq!(mapped.ordinal_at_row(1), Some(22));
}

#[test]
fn omp_summary_crossing_the_reset_starts_at_the_first_listed_row() {
    let db = snapshot();
    summary(&db, "omp", 1, (8, "old-u"), (12, "a"));
    let list = list(vec![
        message("u", 1, "user"),
        message("a", 2, "assistant"),
        message("tail", 3, "user"),
    ]);
    let mapped = positions(&db, "oh-my-pi", &list, None).unwrap();
    assert_eq!(mapped.omp_offset, Some(10));
    assert_eq!(bounds(&mapped), [(1, 2, "omp")]);
    assert_eq!(mapped.summaries[0].start_message_id, "u");
    assert_eq!(mapped.summaries[0].covered_rows, Some(0..=1));
    assert_eq!(mapped.cut(), Some((2, "a")));
}

/// A real chat with two summaries and the plugin's own compaction entries.
/// When the list has every message of the branch, both summaries lie at their
/// messages. When it begins at the last compaction entry, neither has its
/// messages there.
#[test]
fn omp_summaries_lie_at_their_messages_when_the_whole_branch_is_listed() {
    let chat: serde_json::Value =
        serde_json::from_str(include_str!("../testdata/omp-plugin-chat-v1/chat.json")).unwrap();
    let text = |value: &serde_json::Value| value.as_str().unwrap().to_owned();
    let db = snapshot();
    for s in chat["summaries"].as_array().unwrap() {
        summary(
            &db,
            "omp",
            s[0].as_i64().unwrap() + 1,
            (s[1].as_i64().unwrap(), &text(&s[2])),
            (s[3].as_i64().unwrap(), &text(&s[4])),
        );
    }
    for recorded in chat["recorded"].as_array().unwrap() {
        source_ordinal(
            &db,
            "omp",
            recorded[0].as_i64().unwrap(),
            &text(&recorded[1]),
        );
    }
    let listed = |first: usize, before: Option<HostMessage>| {
        let mut rows: Vec<_> = before.into_iter().collect();
        for m in &chat["messages"].as_array().unwrap()[first..] {
            let role = text(&m[1]);
            let entry = rows.len() as u64 + 1;
            let has_call = role == "toolResult";
            rows.push(pi(
                &text(&m[0]),
                Some(entry),
                "message",
                Some(&role),
                has_call,
            ));
        }
        list(rows)
    };

    let whole = listed(0, None);
    let mapped = positions(&db, "oh-my-pi", &whole, None).unwrap();
    assert_eq!(mapped.omp_offset, Some(0));
    assert_eq!(bounds(&mapped), [(1, 18, "omp"), (19, 36, "omp")]);
    let last = text(&chat["summaries"][1][4]);
    assert_eq!(mapped.cut(), Some((36, last.as_str())));
    assert_eq!(mapped.summaries_left_out, 0);

    let compaction = &chat["compaction"];
    let kept = chat["messages"]
        .as_array()
        .unwrap()
        .iter()
        .position(|m| m[0] == compaction["first_kept"])
        .unwrap();
    let entry = pi(&text(&compaction["id"]), Some(1), "compaction", None, false);
    let tail = listed(kept, Some(entry));
    let mapped = positions(&db, "oh-my-pi", &tail, None).unwrap();
    assert_eq!(bounds(&mapped), [(0, 0, "omp"), (0, 0, "omp")]);
    assert_eq!(mapped.cut(), None);
}

#[test]
fn omp_refuses_conflicting_offsets_from_boundaries_or_provenance() {
    let list = list(vec![message("u", 1, "user"), message("a", 2, "assistant")]);
    let db = snapshot();
    summary(&db, "omp", 1, (11, "u"), (12, "a"));
    source_ordinal(&db, "omp", 13, "a");
    assert_cause(
        positions(&db, "oh-my-pi", &list, None),
        ListMismatchCause::OmpOffsetConflict,
    );
    let db = snapshot();
    summary(&db, "omp", 1, (11, "u"), (13, "a"));
    assert_cause(
        positions(&db, "oh-my-pi", &list, None),
        ListMismatchCause::OmpOffsetConflict,
    );
}

#[test]
fn pi_keeps_synthetic_end_and_skipped_entries_but_leaves_trailing_out_of_alignment() {
    let db = snapshot();
    summary(&db, "pi", 1, (1, "u"), (3, "synth-user-r"));
    // This would make align_pi reject: its range starts at a listed id with
    // an inconsistent ordinal and ends at an unplaceable id.
    summary(&db, "pi", 2, (6, "a2"), (9, "unlisted"));
    let list = list(vec![
        message("u", 1, "user"),
        pi("custom", Some(2), "custom_message", None, false),
        message("a", 3, "assistant"),
        pi("r", Some(4), "message", Some("toolResult"), true),
        pi("r2", Some(5), "message", Some("toolResult"), true),
        message("a2", 6, "assistant"),
    ]);
    let mapped = positions(&db, "pi", &list, None).unwrap();
    assert_eq!(bounds(&mapped), [(1, 5, "pi")]);
    assert_eq!(mapped.range("pi", 1, 1), Some((1, 2)));
    assert_eq!(mapped.range("pi", 3, 3), Some((4, 5)));
    assert_eq!(mapped.row_for("custom"), Some(1));
    assert_eq!(mapped.row_for("synth-user-r"), Some(3));
    assert_eq!(mapped.cut(), Some((5, "r2")));
    assert_eq!(mapped.summaries_left_out, 1);
    assert_eq!(
        stored_ends(&db),
        [3, 9],
        "the plan must neither rewrite nor remove a stored summary"
    );
}

#[test]
fn pi_refuses_fallback_but_accepts_an_exactly_located_missing_message() {
    let db = snapshot();
    summary(&db, "pi", 1, (1, "u"), (3, "a"));
    let list = list(vec![message("u", 1, "user"), message("a", 2, "assistant")]);
    assert_cause(
        positions(&db, "pi", &list, None),
        ListMismatchCause::PiAlignmentFallback,
    );
    source_ordinal(&db, "pi", 2, "");
    assert_cause(
        positions(&db, "pi", &list, None),
        ListMismatchCause::PiAlignmentFallback,
    );
    source_ordinal(&db, "pi", 2, "lost");
    let mapped = positions(&db, "pi", &list, None).unwrap();
    assert_eq!(bounds(&mapped), [(1, 2, "pi")]);
    assert_eq!(mapped.range("pi", 2, 2), None);
    assert_eq!(mapped.alignment_warnings, 0);
}

#[test]
fn pi_refuses_an_interior_marker_even_with_a_provenance_row_for_its_id() {
    let db = snapshot();
    summary(&db, "pi", 1, (1, "u"), (3, "a"));
    source_ordinal(&db, "pi", 2, "marker");
    let list = list(vec![
        message("u", 1, "user"),
        pi("marker", None, "message", Some("user"), false),
        message("a", 2, "assistant"),
    ]);
    assert_cause(
        positions(&db, "pi", &list, None),
        ListMismatchCause::InteriorGap,
    );
}

fn v1_table(path: &Path) {
    let db = Connection::open(path).unwrap();
    // Equal timestamps sort by id; insertion order and a second session must
    // not influence the mapping.
    db.execute_batch(
        "CREATE TABLE message (id TEXT PRIMARY KEY, session_id TEXT, time_created INTEGER, data TEXT);",
    )
    .unwrap();
    for (id, session, time) in [
        ("m2", SESSION, 10),
        ("other", "other-session", 1),
        ("m1", SESSION, 10),
        ("m3", SESSION, 11),
    ] {
        db.execute(
            "INSERT INTO message(id, session_id, time_created) VALUES (?1, ?2, ?3)",
            params![id, session, time],
        )
        .unwrap();
    }
}

#[test]
fn converted_opencode_reads_v1_order_and_merges_with_native_opencode2_ranges() {
    let dir = tempfile::tempdir().unwrap();
    let database = dir.path().join("opencode.db");
    v1_table(&database);
    let before = fs::read(&database).unwrap();
    let list = list(vec![
        row("m1", Some(1)),
        row("added", Some(2)),
        row("m2", Some(3)),
        row("m3", Some(4)),
        row("tail", Some(5)),
    ]);
    let db = snapshot();
    // Deliberately put the OC2 sequence first: merge order is by translated
    // ordinal, not by stored sequence or the order of the harness map.
    summary(&db, "opencode2", 1, (3, "m2"), (4, "m3"));
    summary(&db, "opencode", 2, (1, "m1"), (1, "m1"));
    let mapped = positions(&db, "opencode2", &list, Some(&database)).unwrap();
    assert_eq!(bounds(&mapped), [(1, 2, "opencode"), (3, 4, "opencode2")]);
    assert_eq!(mapped.range("opencode", 1, 1), Some((1, 2)));
    assert_eq!(mapped.range("opencode2", 3, 3), Some((3, 3)));
    assert_eq!(mapped.summaries[0].end_message_id, "added");
    assert_eq!(mapped.cut(), Some((4, "m3")));
    assert_eq!(fs::read(&database).unwrap(), before);

    let db = snapshot();
    summary(&db, "opencode", 1, (1, "m1"), (1, "m1"));
    summary(&db, "opencode2", 2, (2, "added"), (4, "m3"));
    assert_cause(
        positions(&db, "opencode2", &list, Some(&database)),
        ListMismatchCause::MixedHistoryOverlap,
    );
}

/// A chat that only OpenCode 1 had, with the plugin's compaction marker on the
/// second prompt. The marker's own summary message is in the old store only;
/// the runner's list (recorded) leaves it out. The marked prompt has a number
/// like every other, so summaries, tags and search passages on both sides of
/// it stay on their messages.
#[test]
fn a_chat_with_the_plugins_marker_keeps_every_number() {
    let reply: serde_json::Value = serde_json::from_str(include_str!(
        "../testdata/thalamus-import-opencode1-v2/list-page.reply.json"
    ))
    .unwrap();
    let body: serde_json::Value = serde_json::from_slice(
        &STANDARD
            .decode(reply["data_base64"].as_str().unwrap())
            .unwrap(),
    )
    .unwrap();
    let list = list(serde_json::from_value(body["messages"].clone()).unwrap());
    let mids: Vec<&str> = list.messages.iter().map(|row| row.mid.as_str()).collect();
    let [first, answer, marked, last] = mids[..] else {
        panic!("the recorded chat has four messages: {mids:?}");
    };

    let dir = tempfile::tempdir().unwrap();
    let database = dir.path().join("opencode.db");
    let old = Connection::open(&database).unwrap();
    old.execute_batch(
        "CREATE TABLE message (id TEXT PRIMARY KEY, session_id TEXT, time_created INTEGER, data TEXT);",
    )
    .unwrap();
    for (at, id, data) in [
        (10, first, r#"{"role":"user"}"#),
        (20, answer, r#"{"role":"assistant","finish":"stop"}"#),
        (30, marked, r#"{"role":"user"}"#),
        (
            31,
            "msg_marker_summary",
            r#"{"role":"assistant","summary":true,"finish":"stop"}"#,
        ),
        (40, last, r#"{"role":"assistant","finish":"stop"}"#),
    ] {
        old.execute(
            "INSERT INTO message VALUES (?1, ?2, ?3, ?4)",
            params![id, SESSION, at, data],
        )
        .unwrap();
    }
    drop(old);

    // The summary ends on the marked prompt, or on the answer after it.
    for (end, end_id) in [(3, marked), (4, last)] {
        let db = snapshot();
        summary(&db, "opencode", 1, (1, first), (end, end_id));
        let mapped = positions(&db, "opencode2", &list, Some(&database)).unwrap();
        assert_eq!(bounds(&mapped), [(1, end, "opencode")]);
        assert_eq!(mapped.cut(), Some((end as u64, end_id)));
        for ordinal in 1..=4 {
            assert_eq!(mapped.ordinal("opencode", ordinal), Some(ordinal));
        }
        assert_eq!(mapped.ordinal("opencode", 5), None);
    }
}

/// Thalamus's recorded list of a chat that went on in OpenCode 1 after OpenCode
/// 2 had converted it. Summaries of both programs keep their messages, those
/// written after the conversion included.
#[test]
fn a_chat_that_went_on_in_opencode1_keeps_the_summaries_of_both_programs() {
    let reply: serde_json::Value = serde_json::from_str(include_str!(
        "../testdata/thalamus-import-opencode1-v4/went-on-list-page.reply.json"
    ))
    .unwrap();
    let body: serde_json::Value = serde_json::from_slice(
        &STANDARD
            .decode(reply["data_base64"].as_str().unwrap())
            .unwrap(),
    )
    .unwrap();
    let list = list(serde_json::from_value(body["messages"].clone()).unwrap());
    let mids: Vec<&str> = list.messages.iter().map(|row| row.mid.as_str()).collect();
    assert_eq!(mids.len(), 6);

    let dir = tempfile::tempdir().unwrap();
    let database = dir.path().join("opencode.db");
    let host = Connection::open(&database).unwrap();
    host.execute_batch(
        "CREATE TABLE message (id TEXT PRIMARY KEY, session_id TEXT, time_created INTEGER, data TEXT);",
    )
    .unwrap();
    for (at, id) in mids.iter().enumerate() {
        host.execute(
            "INSERT INTO message(id, session_id, time_created) VALUES (?1, ?2, ?3)",
            params![id, SESSION, at as i64],
        )
        .unwrap();
    }
    drop(host);

    let db = snapshot();
    summary(&db, "opencode", 1, (1, mids[0]), (2, mids[1]));
    summary(&db, "opencode2", 2, (3, mids[2]), (4, mids[3]));
    summary(&db, "opencode", 3, (5, mids[4]), (6, mids[5]));
    let mapped = positions(&db, "opencode2", &list, Some(&database)).unwrap();
    assert_eq!(
        bounds(&mapped),
        [(1, 2, "opencode"), (3, 4, "opencode2"), (5, 6, "opencode")]
    );
    assert_eq!(mapped.cut(), Some((6, mids[5])));
    assert_eq!(mapped.summaries_left_out, 0);
}

#[test]
fn reading_the_opencode_database_creates_no_sidecar() {
    let dir = tempfile::tempdir().unwrap();
    let database = dir.path().join("opencode.db");
    v1_table(&database);
    let conn = Connection::open(&database).unwrap();
    let mode: String = conn
        .query_row("PRAGMA journal_mode=WAL", [], |row| row.get(0))
        .unwrap();
    assert_eq!(mode, "wal");
    drop(conn);

    let sidecars = ["opencode.db-wal", "opencode.db-shm"].map(|name| dir.path().join(name));
    assert!(sidecars.iter().all(|path| !path.exists()));
    let before = fs::read(&database).unwrap();
    let db = snapshot();
    summary(&db, "opencode", 1, (1, "m1"), (2, "m2"));
    let list = list(vec![
        row("m1", Some(1)),
        row("m2", Some(2)),
        row("m3", Some(3)),
    ]);
    let mapped = positions(&db, "opencode2", &list, Some(&database)).unwrap();
    assert_eq!(bounds(&mapped), [(1, 2, "opencode")]);
    assert_eq!(fs::read(&database).unwrap(), before);
    for path in sidecars {
        assert!(!path.exists(), "import created {}", path.display());
    }
}

#[test]
fn opencode1_requires_the_v1_table_and_a_convertible_order() {
    let dir = tempfile::tempdir().unwrap();
    let database = dir.path().join("opencode.db");
    let conn = Connection::open(&database).unwrap();
    conn.execute_batch("CREATE TABLE session_message (id TEXT);")
        .unwrap();
    drop(conn);
    let db = snapshot();
    summary(&db, "opencode", 1, (1, "m1"), (2, "m2"));
    let normal = list(vec![row("m1", Some(1)), row("m2", Some(2))]);
    assert_cause(
        positions(&db, "opencode2", &normal, Some(&database)),
        ListMismatchCause::Opencode1OrderUnavailable,
    );
    v1_table(&database);
    let swapped = list(vec![row("m2", Some(1)), row("m1", Some(2))]);
    assert_cause(
        positions(&db, "opencode2", &swapped, Some(&database)),
        ListMismatchCause::OrderDiffers,
    );
    let added_first = list(vec![
        row("new", Some(1)),
        row("m1", Some(2)),
        row("m2", Some(3)),
    ]);
    assert_cause(
        positions(&db, "opencode2", &added_first, Some(&database)),
        ListMismatchCause::AddedRowFirst,
    );
    // A message the runner's list leaves out (an empty one, for example) is
    // not a numbering fault: the summary keeps the rows the list does carry.
    let omitted = list(vec![row("m1", Some(1)), row("m3", Some(2))]);
    db.execute(
        "UPDATE compartments SET end_message = 3, end_message_id = 'm3'",
        [],
    )
    .unwrap();
    let mapped = positions(&db, "opencode2", &omitted, Some(&database)).unwrap();
    assert_eq!(bounds(&mapped), [(1, 2, "opencode")]);
}

#[test]
fn opencode2_does_not_collapse_native_finished_summary_rows() {
    let db = snapshot();
    summary(&db, "opencode2", 1, (2, "finished"), (3, "a"));
    let rows = vec![
        row("u", Some(1)),
        HostMessage {
            finished_summary: true,
            ..row("finished", Some(2))
        },
        row("a", Some(3)),
    ];
    let list = list(rows);
    let mapped = positions(&db, "opencode2", &list, None).unwrap();
    assert_eq!(bounds(&mapped), [(2, 3, "opencode2")]);
    assert_eq!(mapped.ordinal_at_row(1), Some(2));
    assert_eq!(mapped.cut(), Some((3, "a")));
}

#[test]
fn empty_list_or_empty_history_needs_no_numbering() {
    let db = snapshot();
    summary(&db, "opencode", 1, (1, "m1"), (1, "m1"));
    let empty = list(Vec::new());
    let mapped = positions(&db, "opencode2", &empty, None).unwrap();
    assert_eq!(mapped.summaries_left_out, 1);
    assert!(mapped.summaries.is_empty());
    assert_eq!(stored_ends(&db), [1]);
    assert_eq!(mapped.cut(), None);

    // A row without Pi metadata would not build valid Pi numbering.
    let raw = list(vec![row("x", Some(1))]);
    let mapped = positions(&db, "pi", &raw, None).unwrap();
    assert!(mapped.summaries.is_empty());
    assert_eq!(mapped.alignment_warnings, 0);
    assert_eq!(mapped.cut(), None);
    assert_eq!(mapped.rows[0].mid, "x");
}

/// A converted chat as the runner lists it now: `lost` is a prompt that
/// OpenCode's conversion had dropped, so 0.49 never numbered it.
fn list_with_a_restored_prompt() -> ImportList {
    list(vec![
        row("a", Some(1)),
        row("b", Some(2)),
        row("lost", Some(3)),
        row("c", Some(4)),
        row("d", Some(5)),
        row("e", Some(6)),
    ])
}

/// Third-Party Harnesses gives lost prompts back. Every summary written in
/// OpenCode 2 after such a prompt then has numbers that are too low.
#[test]
fn a_restored_prompt_moves_the_summaries_after_it_to_their_messages() {
    let db = snapshot();
    summary(&db, "opencode2", 0, (1, "a"), (2, "b"));
    summary(&db, "opencode2", 1, (3, "c"), (4, "d"));
    for (ordinal, mid) in [(1, "a"), (2, "b"), (3, "c"), (4, "d"), (5, "e")] {
        source_ordinal(&db, "opencode2", ordinal, mid);
    }
    let list = list_with_a_restored_prompt();
    let positions = positions(&db, "opencode2", &list, None).unwrap();
    assert_eq!(
        bounds(&positions),
        [(1, 2, "opencode2"), (4, 5, "opencode2")]
    );
    assert_eq!(positions.ordinal("opencode2", 2), Some(2));
    assert_eq!(positions.ordinal("opencode2", 3), Some(4));
    assert_eq!(positions.ordinal("opencode2", 5), Some(6));
    assert_eq!(positions.cut(), Some((5, "d")));
}

/// The plugin's record can begin late in a long chat. A summary before it
/// keeps its numbers where they fit, and one behind the prompt still moves.
#[test]
fn a_record_that_begins_late_is_enough_for_the_summaries_it_covers() {
    let db = snapshot();
    summary(&db, "opencode2", 0, (1, "a"), (2, "b"));
    summary(&db, "opencode2", 1, (3, "c"), (4, "d"));
    for (ordinal, mid) in [(3, "c"), (4, "d"), (5, "e")] {
        source_ordinal(&db, "opencode2", ordinal, mid);
    }
    let list = list_with_a_restored_prompt();
    let positions = positions(&db, "opencode2", &list, None).unwrap();
    assert_eq!(
        bounds(&positions),
        [(1, 2, "opencode2"), (4, 5, "opencode2")]
    );
    assert_eq!(positions.ordinal("opencode2", 4), Some(5));
}

/// The prompt can come back inside a summary's range: then the first number
/// still fits and the last one doesn't.
#[test]
fn a_restored_prompt_inside_a_summary_moves_only_its_end() {
    let db = snapshot();
    summary(&db, "opencode2", 0, (1, "a"), (4, "d"));
    for (ordinal, mid) in [(1, "a"), (2, "b"), (3, "c"), (4, "d"), (5, "e")] {
        source_ordinal(&db, "opencode2", ordinal, mid);
    }
    let list = list_with_a_restored_prompt();
    let positions = positions(&db, "opencode2", &list, None).unwrap();
    assert_eq!(bounds(&positions), [(1, 5, "opencode2")]);
}

/// The runner's list leaves out an empty message. When a shifted summary ends
/// on one, only the record says where it ends.
#[test]
fn the_record_places_a_shifted_summary_that_ends_on_an_unlisted_message() {
    let db = snapshot();
    summary(&db, "opencode2", 0, (1, "a"), (2, "b"));
    summary(&db, "opencode2", 1, (3, "c"), (4, "empty"));
    summary(&db, "opencode2", 2, (5, "d"), (5, "d"));
    for (ordinal, mid) in [(1, "a"), (2, "b"), (3, "c"), (4, "empty"), (5, "d")] {
        source_ordinal(&db, "opencode2", ordinal, mid);
    }
    let list = list_with_a_restored_prompt();
    let positions = positions(&db, "opencode2", &list, None).unwrap();
    assert_eq!(
        bounds(&positions),
        [
            (1, 2, "opencode2"),
            (4, 4, "opencode2"),
            (5, 5, "opencode2")
        ]
    );
}

/// Without a usable record the summary's own message ids are proof enough of
/// its place. A bare number is not placed at all rather than on the wrong row.
#[test]
fn without_a_record_a_summary_sits_at_its_own_messages() {
    // Records in another order than the chat can't be used, also when they
    // name the summary's own messages at its numbers.
    for record in [
        &[][..],
        &[(3, "d"), (4, "c")][..],
        &[(3, "c"), (4, "d"), (5, "b")][..],
    ] {
        let db = snapshot();
        summary(&db, "opencode2", 0, (1, "a"), (2, "b"));
        summary(&db, "opencode2", 1, (3, "c"), (4, "d"));
        for (ordinal, mid) in record {
            source_ordinal(&db, "opencode2", *ordinal, mid);
        }
        let list = list_with_a_restored_prompt();
        let positions = positions(&db, "opencode2", &list, None).unwrap();
        assert_eq!(
            bounds(&positions),
            [(1, 2, "opencode2"), (4, 5, "opencode2")]
        );
        assert_eq!(positions.ordinal("opencode2", 5), None);
    }
}

/// Ids that contradict each other or aren't listed prove nothing.
#[test]
fn a_shifted_summary_without_proof_is_refused() {
    for (start, end) in [("d", "c"), ("c", "gone"), ("gone", "d"), ("b", "d")] {
        let db = snapshot();
        summary(&db, "opencode2", 0, (1, "a"), (2, "b"));
        summary(&db, "opencode2", 1, (3, start), (4, end));
        // A newest summary with a missing message is left out, so it needs
        // one after it.
        summary(&db, "opencode2", 2, (5, "e"), (5, "e"));
        assert_cause(
            positions(&db, "opencode2", &list_with_a_restored_prompt(), None),
            ListMismatchCause::OrdinalUnanchored,
        );
    }
}

/// A message that was removed after its summary was written leaves a gap in the
/// stored numbers of an OpenCode 1 chat. The summaries keep their messages.
#[test]
fn an_opencode1_chat_with_a_gap_in_its_numbers_keeps_its_summaries_by_their_ids() {
    let dir = tempfile::tempdir().unwrap();
    let database = dir.path().join("opencode.db");
    v1_table(&database);
    let list = list(vec![
        row("m1", Some(1)),
        row("m2", Some(2)),
        row("m3", Some(3)),
        row("tail", Some(4)),
    ]);
    // Only a usable record can place a bare number. One in another order than
    // the chat isn't usable.
    for (record, third) in [
        (&[][..], None),
        (&[(1, "m1"), (2, "m2"), (3, "m3")][..], Some(3)),
        (&[(1, "m1"), (2, "m3"), (3, "m2")][..], None),
    ] {
        let db = snapshot();
        summary(&db, "opencode", 1, (1, "m1"), (3, "m2"));
        summary(&db, "opencode", 2, (4, "m3"), (4, "m3"));
        for (ordinal, mid) in record {
            source_ordinal(&db, "opencode", *ordinal, mid);
        }
        let mapped = positions(&db, "opencode2", &list, Some(&database)).unwrap();
        assert_eq!(bounds(&mapped), [(1, 2, "opencode"), (3, 3, "opencode")]);
        assert_eq!(mapped.ordinal("opencode", 3), third);
    }

    // The ids are in another order than the chat, so nothing proves the place.
    let db = snapshot();
    summary(&db, "opencode", 1, (1, "m2"), (3, "m1"));
    summary(&db, "opencode", 2, (4, "m3"), (4, "m3"));
    assert_cause(
        positions(&db, "opencode2", &list, Some(&database)),
        ListMismatchCause::OrdinalUnanchored,
    );
}
