//! The positions step over a real chat's content-free corpus: ids, times,
//! roles and ordinals only. The corpus stays outside the repository, so the
//! test runs only when asked: set `MC_IMPORT_CORPUS` to its path and run with
//! `--ignored`. It builds the runner's import list from the chat's OpenCode 2
//! rows, the 0.49 store from its summaries and recorded message history, and
//! the OpenCode 1 store (in a scratch directory) from its OpenCode 1 rows.

use super::*;
use rusqlite::OpenFlags;
use serde_json::json;

const SESSION: &str = "ses_331acff95fferWZOYF1pG0cjOn";

/// OpenCode 2 rows the runner lists without an entry (the runner's OpenCode 2
/// message mapper gives them none).
const NO_ENTRY: [&str; 3] = ["compaction", "idle", "agent-switched"];

#[test]
#[ignore = "needs MC_IMPORT_CORPUS pointing at a corpus outside the repository"]
fn the_corpus_chat_maps_every_summary_and_ordinal() {
    let corpus = std::env::var("MC_IMPORT_CORPUS").expect("set MC_IMPORT_CORPUS");
    let corpus = Connection::open_with_flags(&corpus, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();

    // The runner's list: each OpenCode 2 row, numbered 1 + earlier entries.
    let mut rows = Vec::new();
    let mut entry = 0u64;
    let mut v2 = corpus
        .prepare("SELECT id, type FROM v2_session_message ORDER BY seq")
        .unwrap();
    let v2 = v2
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    for (mid, kind) in &v2 {
        let numbered = !NO_ENTRY.contains(&kind.as_str());
        entry += u64::from(numbered);
        rows.push(json!({"mid": mid, "entry": numbered.then_some(entry)}));
    }
    let (newest_mid, newest) = v2
        .iter()
        .zip(&rows)
        .rev()
        .find_map(|((mid, _), row)| row["entry"].as_u64().map(|entry| (mid.clone(), entry)))
        .unwrap();
    let list = ImportList {
        messages: serde_json::from_value(json!(rows)).unwrap(),
        tag_floor: None,
        newest: Some(super::super::list::ListNewest {
            ordinal: newest,
            mid: newest_mid,
            digest: None,
        }),
    };

    // The 0.49 store.
    let store = Connection::open_in_memory().unwrap();
    store
        .execute_batch(
            "CREATE TABLE compartments (id INTEGER, session_id TEXT, harness TEXT, sequence INTEGER,
               start_message INTEGER, end_message INTEGER, start_message_id TEXT, end_message_id TEXT);
             CREATE TABLE tags (session_id TEXT, harness TEXT);
             CREATE TABLE message_history_source (session_id TEXT, harness TEXT,
               message_ordinal INTEGER, message_id TEXT);",
        )
        .unwrap();
    let mut stored = corpus
        .prepare(
            "SELECT id, sequence, harness, start_message, end_message, start_message_id, end_message_id
             FROM compartments ORDER BY sequence",
        )
        .unwrap();
    let stored = stored
        .query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, i64>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, String>(6)?,
            ))
        })
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    for (id, sequence, harness, start, end, start_id, end_id) in &stored {
        store
            .execute(
                "INSERT INTO compartments VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![id, SESSION, harness, sequence, start, end, start_id, end_id],
            )
            .unwrap();
    }
    let mut recorded = corpus
        .prepare("SELECT message_id, message_ordinal, harness FROM message_history_source")
        .unwrap();
    let recorded = recorded
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
            ))
        })
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    for (mid, ordinal, harness) in &recorded {
        store
            .execute(
                "INSERT INTO message_history_source VALUES (?1, ?2, ?3, ?4)",
                params![SESSION, harness, ordinal, mid],
            )
            .unwrap();
    }

    // The OpenCode 1 store, which lives only as long as the test.
    let scratch = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/scratch");
    std::fs::create_dir_all(&scratch).unwrap();
    let dir = tempfile::tempdir_in(&scratch).unwrap();
    let opencode = dir.path().join("opencode.db");
    {
        let mut db = Connection::open(&opencode).unwrap();
        db.execute_batch(
            "CREATE TABLE message (id TEXT, session_id TEXT, time_created INTEGER, data TEXT);",
        )
        .unwrap();
        let tx = db.transaction().unwrap();
        let mut v1 = corpus
            .prepare("SELECT id, time_created FROM v1_message")
            .unwrap();
        let v1 = v1
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
            })
            .unwrap();
        for row in v1 {
            let (mid, time) = row.unwrap();
            tx.execute(
                "INSERT INTO message(id, session_id, time_created) VALUES (?1, ?2, ?3)",
                params![mid, SESSION, time],
            )
            .unwrap();
        }
        tx.commit().unwrap();
    }

    let source = Source {
        harness: "opencode2".into(),
        session: SESSION.into(),
    };
    let positions = build(&store, &source, &list, Some(&opencode)).unwrap();
    assert!(matches!(positions.mappings["opencode"], Mapping::History));
    assert!(matches!(positions.mappings["opencode2"], Mapping::History));

    // Every summary maps onto listed rows, in order, without overlap.
    assert_eq!(positions.summaries.len(), stored.len());
    let entry_of = |mid: &str| {
        positions
            .row_for(mid)
            .and_then(|row| positions.rows[row].entry)
    };
    let mut previous_end = None;
    let mut differs = Vec::new();
    for (summary, (_, sequence, _, start, end, start_id, end_id)) in
        positions.summaries.iter().zip(&stored)
    {
        assert_eq!(summary.sequence, *sequence);
        let rows = summary
            .covered_rows
            .clone()
            .expect("every summary covers rows");
        assert!(
            previous_end.is_none_or(|end| end < *rows.start()),
            "summary {sequence} overlaps"
        );
        previous_end = Some(*rows.end());
        // The span the boundary ids' own list entries give.
        let by_ids = (
            entry_of(start_id).unwrap() as i64,
            entry_of(end_id).unwrap() as i64,
        );
        let span = (summary.start_message, summary.end_message);
        if span != by_ids {
            println!(
                "summary {sequence}: stored {start}..{end}, mapped {span:?}, boundary ids at {by_ids:?}, end row {}",
                summary.end_message_id
            );
            differs.push(*sequence);
        }
    }
    assert_eq!(differs, [543]);

    // Each listed row is covered exactly when 0.49's ordinal for it falls in
    // a stored summary span.
    let ordinal_of: HashMap<&str, i64> = recorded
        .iter()
        .map(|(mid, ordinal, _)| (mid.as_str(), *ordinal))
        .collect();
    let mut covered = vec![None; positions.rows.len()];
    for summary in &positions.summaries {
        for row in summary.covered_rows.clone().unwrap() {
            covered[row] = Some(summary.sequence);
        }
    }
    let mut checked = 0;
    for (row, message) in positions.rows.iter().enumerate() {
        if message.entry.is_none() {
            continue;
        }
        let implied = ordinal_of.get(message.mid.as_str()).and_then(|ordinal| {
            stored
                .iter()
                .find(|(_, _, _, start, end, _, _)| start <= ordinal && ordinal <= end)
                .map(|(_, sequence, ..)| *sequence)
        });
        assert_eq!(covered[row], implied, "row {row} {}", message.mid);
        checked += 1;
    }

    // Chunk embeddings land on the messages 0.49 recorded at their ordinals.
    let by_ordinal: HashMap<i64, &str> = recorded
        .iter()
        .map(|(mid, ordinal, _)| (*ordinal, mid.as_str()))
        .collect();
    let mut chunks = corpus
        .prepare("SELECT start_ordinal, end_ordinal, harness FROM chunk_embeddings")
        .unwrap();
    let chunks = chunks
        .query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
            ))
        })
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    let mut identity = 0;
    for (start, end, harness) in &chunks {
        let expected = (
            entry_of(by_ordinal[start]).unwrap() as i64,
            entry_of(by_ordinal[end]).unwrap() as i64,
        );
        assert_eq!(positions.range(harness, *start, *end), Some(expected));
        identity += usize::from(expected == (*start, *end));
    }

    // Messages 0.49 recorded after the list's first unnumbered-by-0.49 row
    // translate to their own rows, not to the raw entry.
    let mut tail = Vec::new();
    for (mid, ordinal, harness) in &recorded {
        let expected = entry_of(mid).map(|entry| entry as i64);
        assert_eq!(positions.ordinal(harness, *ordinal), expected, "{mid}");
        if expected != Some(*ordinal) {
            tail.push(format!("{mid}: stored {ordinal}, entry {expected:?}"));
        }
    }
    let above = recorded
        .iter()
        .map(|(_, ordinal, _)| *ordinal)
        .max()
        .unwrap()
        + 1;
    assert_eq!(positions.ordinal("opencode2", above), None);

    println!(
        "corpus: {} summaries mapped, {checked} listed rows' coverage checked, {} chunk embeddings mapped ({identity} at identity), {} recorded ordinals translated",
        positions.summaries.len(),
        chunks.len(),
        recorded.len()
    );
    for line in &tail {
        println!("tail {line}");
    }
    println!("ordinal {above} (above every recorded ordinal) maps to nothing");
}
