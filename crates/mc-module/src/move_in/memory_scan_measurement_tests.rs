//! End-to-end lock measurement for a guarded runner move beside unrelated memory.

use super::*;
use rusqlite::trace::{TraceEvent, TraceEventCodes};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};

const MESSAGES: i64 = 30_000;
const UNRELATED_SEARCH_ROWS: i64 = 2_000_000;
const MAIN_TABLES: &[(&str, i64)] = &[
    ("memories", 52_337),
    ("memory_fact_blocks", 19_337),
    ("memory_stage_attempts", 12_232),
    ("memory_publications", 7_158),
    ("memory_check_attempts", 17),
    ("memory_observations", 5),
    ("memory_classification_items", 0),
    ("memory_tool_proposals", 0),
    ("migration_pending", 0),
    ("primers", 1_000),
];

#[derive(Default)]
struct Profile {
    phase: String,
    reads: BTreeMap<(String, &'static str, String), (usize, Duration)>,
    bounded: BTreeSet<String>,
}

thread_local! {
    static PROFILE: RefCell<Option<Profile>> = const { RefCell::new(None) };
}

pub(super) fn set_write_phase(phase: &str) {
    PROFILE.with_borrow_mut(|profile| {
        if let Some(profile) = profile {
            profile.phase.clear();
            profile.phase.push_str(phase);
        }
    });
}

fn profile_read(event: TraceEvent<'_>) {
    let TraceEvent::Profile(stmt, duration) = event else {
        return;
    };
    let sql = stmt.sql();
    PROFILE.with_borrow_mut(|profile| {
        let Some(profile) = profile else { return };
        if !sql.starts_with("SELECT ") && profile.phase != "rekey/compartment_scores" {
            return;
        }
        if let Some(table) = sql.strip_prefix("SELECT max(rowid) FROM ") {
            profile.bounded.insert(table.trim_matches('"').to_owned());
        }
        if !matches!(
            profile.phase.as_str(),
            "outside-write" | "stage/ready" | "fence" | "rekey/compartment_scores"
        ) {
            return;
        }
        for table in MAIN_TABLES.iter().map(|&(table, _)| table).chain([
            "message_history_fts",
            "memory_fact_block_links",
            "rescore_items",
            "schema_migrations_meta",
            "compartment_score_selections",
            "compartment_score_revisions",
        ]) {
            if table == "schema_migrations_meta" && sql != crate::move_batches::SEARCH_SKIP_ROWS {
                continue;
            }
            if sql
                .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                .any(|word| word == table)
            {
                let query = sql.split_whitespace().collect::<Vec<_>>().join(" ");
                let (calls, elapsed) = profile
                    .reads
                    .entry((profile.phase.clone(), table, query))
                    .or_default();
                *calls += 1;
                *elapsed += duration;
            }
        }
    });
}

#[test]
#[ignore = "same-name move lock measurements at 30,000 and 300,000 messages"]
fn same_name_move_stage_checksum_lock_measurement() {
    measure_stage_checksum_lock(false);
}

#[test]
#[ignore = "name-changing move lock measurements at 30,000 and 300,000 messages"]
fn name_changing_move_stage_checksum_lock_measurement() {
    measure_stage_checksum_lock(true);
}

fn measure_stage_checksum_lock(changes_name: bool) {
    for scale in [1, 10] {
        let messages = MESSAGES * scale;
        let other_search = UNRELATED_SEARCH_ROWS * scale;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("context.db");
        drop(ContextDb::create_for_tests(&path).unwrap());
        let mut conn = crate::sqlite_checkpoint::open_context(&path, Default::default()).unwrap();
        let tx = conn.transaction().unwrap();
        // A same-name move can read the harnessless search copy without
        // treating its own harness-scoped rows as a destination collision.
        seed_search_rows(&tx, messages, changes_name);
        if changes_name {
            // A name-changing move has to serve a complete first view at
            // its destination. Seed summaries through its newest entry.
            seed_summaries_through(&tx, messages / 100, messages);
        }
        seed_other_search_after(&tx, other_search, messages);
        seed_memory(&tx, scale);
        tx.commit().unwrap();
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")
            .unwrap();
        assert_population(&conn, scale);
        let size = std::fs::metadata(&path).unwrap().len();
        drop(conn);

        let prefix = if changes_name { 'd' } else { 's' };
        let transcript: Vec<_> = (1..=messages)
            .map(|n| {
                if changes_name {
                    json!({"source_entry":n,"source_mid":format!("s{n}"),"entry":n,"mid":format!("{prefix}{n}")})
                } else {
                    json!({"source_entry":n,"entry":n,"mid":format!("{prefix}{n}")})
                }
            })
            .collect();
        let request: MoveRequest = serde_json::from_value(json!({
            "session":{"runner":"timing-runner","harness": if changes_name {"claude-code"} else {"opencode2"},"session":if changes_name {"moved-chat"} else {"moving-chat"}},
            "source_harness":"opencode2","source_session":"moving-chat","source_runner_entries":true,
            "preset":"head","model":{"provider":"test","model":"model"},
            "context_window":100_000,"output_reserve":1_000,"now":10,
            "rules":{"signed_parts":"none","history_edit_cost":"suffix"},
            "newest":{"ordinal":messages,"mid":format!("{prefix}{messages}"),"digest":"synthetic"},
            "messages":transcript,
        }))
        .unwrap();
        let db = ContextDb::open_for_move(&path).unwrap();
        let digest_read = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let observed = digest_read.clone();
        db.with_connection(|conn| conn.trace_v2(TraceEventCodes::SQLITE_TRACE_PROFILE, Some(move |event: TraceEvent<'_>| {
            if let TraceEvent::Profile(stmt, duration) = event {
                if stmt.sql().starts_with("SELECT key,value FROM schema_migrations_meta WHERE key>=?1 AND key<?2 AND length(key)=length(?1) ORDER BY key") {
                    observed.lock().unwrap().push(duration);
                }
            }
        })).unwrap());
        let store = Store::open(&dir.path().join("sessions.db")).unwrap();
        samples();
        let time = Instant::now();
        move_in(
            db,
            &store,
            &crate::pass::Settings::default().into(),
            &request,
        )
        .unwrap();
        let holds = samples();
        let ready = holds
            .iter()
            .find(|(phase, _)| phase == "stage/ready")
            .unwrap()
            .1;
        let longest = holds.iter().max_by_key(|(_, elapsed)| *elapsed).unwrap();
        let progress = crate::move_batches::record(
            &Connection::open(&path).unwrap(),
            &runner::progress_key("opencode2", "moving-chat"),
        )
        .unwrap()
        .unwrap();
        let batches = progress["batches"].as_u64().unwrap();
        assert!(batches > messages as u64 / 32);
        let read = digest_read.lock().unwrap();
        assert_eq!(read.len(), 1);
        eprintln!("STAGE_PROOF changes_name={changes_name} scale={scale} messages={messages} foreign_search={other_search} memories={} bytes={size} batches={batches} stage_ready={ready:?} digest_read={:?} longest={longest:?} wall={:?}", 52_337 * scale, read[0], time.elapsed());
    }
}

#[test]
#[ignore = "30,000-message runner moves beside millions of unrelated search and memory rows"]
fn runner_move_memory_scan_lock_measurement() {
    for other_search in [0, UNRELATED_SEARCH_ROWS] {
        let seed = tempfile::tempdir().unwrap();
        let base = seed.path().join("context.db");
        ContextDb::create_for_tests(&base).unwrap();
        let mut conn = crate::sqlite_checkpoint::open_context(&base, Default::default()).unwrap();
        let tx = conn.transaction().unwrap();
        seed_transcript(&tx);
        seed_other_search(&tx, other_search);
        tx.commit().unwrap();
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")
            .unwrap();
        drop(conn);
        for scale in [0, 1, 10] {
            // An unrelated commit during staging forces the start
            // transaction to repeat the fingerprint read from planning.
            for unrelated_commit in [false, true] {
                run_measurement(&base, other_search, scale, unrelated_commit, 0, (0, 0, 0));
            }
        }
        if other_search > 0 {
            for scored_summaries in [300, 1300] {
                run_measurement(&base, other_search, 10, true, scored_summaries, (0, 0, 0));
            }
        }
    }
}

#[test]
#[ignore = "30,000-message runner moves beside unrelated links, markers and rescoring rows"]
fn runner_move_indirect_lock_measurement() {
    let seed = tempfile::tempdir().unwrap();
    let base = seed.path().join("context.db");
    ContextDb::create_for_tests(&base).unwrap();
    let mut conn = crate::sqlite_checkpoint::open_context(&base, Default::default()).unwrap();
    let tx = conn.transaction().unwrap();
    seed_transcript(&tx);
    tx.commit().unwrap();
    conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")
        .unwrap();
    drop(conn);
    for (scale, indirect) in [
        (1, (0, 0, 0)),
        (10, (0, 0, 0)),
        (10, (222_000, 131_000, 0)),
        (10, (222_000, 131_000, 200_000)),
    ] {
        for sample in 1..=5 {
            eprintln!("INDIRECT_SAMPLE scale={scale} (links,markers,rescore_items)={indirect:?} sample={sample}");
            run_measurement(&base, 0, scale, true, 0, indirect);
        }
    }
}

fn run_measurement(
    base: &std::path::Path,
    other_search: i64,
    scale: i64,
    unrelated_commit: bool,
    scored_summaries: i64,
    indirect: (i64, i64, i64),
) {
    let dir = tempfile::tempdir().unwrap();
    let context = dir.path().join("context.db");
    std::fs::copy(base, &context).unwrap();
    let store = Store::open(&dir.path().join("sessions.db")).unwrap();
    let mut conn = crate::sqlite_checkpoint::open_context(&context, Default::default()).unwrap();
    if indirect.2 != 0 {
        // Seed the worst-case count of old rescoring items without creating
        // the jobs and snapshots that the measured queries never read.
        conn.execute_batch("PRAGMA foreign_keys=OFF").unwrap();
    }
    let tx = conn.transaction().unwrap();
    seed_memory(&tx, scale);
    seed_indirect(&tx, indirect);
    if scored_summaries > 0 {
        seed_scores(&tx, scored_summaries);
    }
    tx.commit().unwrap();
    conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")
        .unwrap();
    assert_population(&conn, scale);
    drop(conn);

    let db = ContextDb::open_for_move(&context).unwrap();
    db.with_connection(|conn| {
        conn.trace_v2(TraceEventCodes::SQLITE_TRACE_PROFILE, Some(profile_read))
            .unwrap()
    });
    if unrelated_commit {
        let path = context.clone();
        crate::move_batches::BEFORE_MOVE_START.with_borrow_mut(|slot| {
            *slot = Some(Box::new(move || {
                crate::sqlite_checkpoint::open_context(&path, Default::default()).unwrap().execute("INSERT INTO notes(session_id,harness,content,created_at,updated_at) VALUES ('other-chat','opencode2','Unrelated write',1,1)", []).unwrap();
            }));
        });
    }
    let request = runner_request();
    samples();
    PROFILE.with_borrow_mut(|slot| {
        *slot = Some(Profile {
            phase: "outside-write".into(),
            ..Profile::default()
        })
    });
    let started = Instant::now();
    let moved = move_in(
        db,
        &store,
        &crate::pass::Settings::default().into(),
        &request,
    )
    .unwrap();
    let wall = started.elapsed();
    let profiled = PROFILE.with_borrow_mut(Option::take).unwrap();
    assert!(!moved.source_advanced && moved.late_source_rows.is_empty());
    let held = samples();
    let hold = |wanted| {
        let mut matches = held.iter().filter(|(phase, _)| phase == wanted);
        let duration = matches.next().unwrap().1;
        assert!(
            matches.next().is_none(),
            "expected one transaction for {wanted}"
        );
        duration
    };
    let start = hold("stage/ready");
    let final_hold = hold("fence");
    let scores = if scored_summaries > 0 {
        hold("rekey/compartment_scores")
    } else {
        Duration::ZERO
    };
    eprintln!("MEMORY_SCAN other_search={other_search} scale={scale} unrelated_commit={unrelated_commit} scored_summaries={scored_summaries} start={start:?} final={final_hold:?} scores={scores:?} wall={wall:?}");
    for ((phase, table, sql), (calls, elapsed)) in profiled.reads {
        eprintln!("MEMORY_SQL other_search={other_search} scale={scale} unrelated_commit={unrelated_commit} scored_summaries={scored_summaries} phase={phase} table={table} calls={calls} elapsed={elapsed:?} {sql}");
    }
    let conn = Connection::open(context).unwrap();
    if scale == 0 && !unrelated_commit && other_search == 0 {
        for table in profiled.bounded {
            let schema: String = conn
                .query_row(
                    "SELECT sql FROM sqlite_schema WHERE name=?1",
                    [&table],
                    |row| row.get(0),
                )
                .unwrap();
            eprintln!(
                "MEMORY_BOUND table={table} autoincrement={}",
                schema.to_ascii_uppercase().contains("AUTOINCREMENT")
            );
        }
        // Record tables which cannot use a rowid range, and whether their
        // normal owner-scope read seeks an index on this fixture's schema.
        for (table, owner, harness) in super::super::runner::tables(&conn).unwrap() {
            let without: bool = conn
                .query_row(
                    "SELECT wr FROM pragma_table_list WHERE name=?1",
                    [&table],
                    |row| row.get(0),
                )
                .unwrap();
            if !without {
                continue;
            }
            let scope = if harness {
                "harness=?2"
            } else {
                "?2 IS NOT NULL"
            };
            let sql = format!(
                "EXPLAIN QUERY PLAN SELECT * FROM {} WHERE {}=?1 AND {scope}",
                crate::move_batches::quoted(&table),
                crate::move_batches::quoted(&owner)
            );
            let plan: String = conn
                .query_row(&sql, params!["moving-chat", "opencode2"], |row| row.get(3))
                .unwrap();
            eprintln!("MEMORY_WITHOUT_ROWID table={table} {plan}");
        }
    }
    assert_population(&conn, scale);
    let message_rows: i64 = conn
        .query_row("SELECT count(*) FROM message_fts_rowid_map", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(message_rows, other_search + MESSAGES);
}

fn seed_indirect(tx: &Connection, (links, skips, items): (i64, i64, i64)) {
    const SEQ: &str =
        "WITH RECURSIVE seq(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM seq WHERE i<?1)";
    if links != 0 {
        let blocks: i64 = tx
            .query_row("SELECT count(*) FROM memory_fact_blocks", [], |row| {
                row.get(0)
            })
            .unwrap();
        tx.execute(&format!("{SEQ}
            INSERT INTO memory_pending_facts(id,project_path,publication_id,fact_index,category,content)
            SELECT i,'other-project',b.publication_id,i,'architecture','Unrelated fact'
            FROM seq JOIN memory_fact_blocks b ON b.id=(i-1)%?2+1"), params![links, blocks]).unwrap();
        tx.execute(
            &format!(
                "{SEQ}
            INSERT INTO memory_fact_block_links(fact_id,block_id) SELECT i,(i-1)%?2+1 FROM seq"
            ),
            params![links, blocks],
        )
        .unwrap();
    }
    if skips != 0 {
        tx.execute(&format!("{SEQ}
            INSERT INTO schema_migrations_meta(key,value)
            SELECT 'message_index_skip:'||json_array('other-chat-'||i,'m-'||i),json_object('ordinal',i) FROM seq"), [skips]).unwrap();
    }
    if items != 0 {
        tx.execute(&format!("{SEQ}
            INSERT INTO rescore_items(id,job_id,target_session_id,compartment_id,source_identity,state)
            SELECT 'item-'||i,'job-'||(i%50),'other-chat-'||(i%2047),i,'src','completed' FROM seq"), [items]).unwrap();
    }
}

fn runner_request() -> MoveRequest {
    let messages: Vec<_> = (1..=MESSAGES).map(|n| json!({"source_entry":n,"source_mid":format!("s{n}"),"entry":n,"mid":format!("d{n}")})).collect();
    serde_json::from_value(json!({
        "session":{"runner":"timing-runner","harness":"claude-code","session":"moved-chat"},
        "source_harness":"opencode2","source_session":"moving-chat","source_runner_entries":true,
        "preset":"head","model":{"provider":"test","model":"model"},
        "context_window":100_000,"output_reserve":1_000,"now":10,
        "rules":{"signed_parts":"none","history_edit_cost":"suffix"},
        "newest":{"ordinal":MESSAGES,"mid":format!("d{MESSAGES}"),"digest":"synthetic"},
        "messages":messages,
    }))
    .unwrap()
}

fn seed_transcript(tx: &Connection) {
    seed_summaries(tx, MESSAGES / 100);
    seed_messages(tx);
}

fn seed_summaries(tx: &Connection, count: i64) {
    seed_summaries_at_size(tx, MESSAGES, count);
}

fn seed_summaries_through(tx: &Connection, count: i64, messages: i64) {
    seed_summaries_at_size(tx, messages, count);
}

pub(super) fn seed_summaries_at_size(tx: &Connection, messages: i64, count: i64) {
    for sequence in 1..=count {
        let last = sequence * messages / count;
        let first = (sequence - 1) * messages / count + 1;
        tx.execute(
            "INSERT INTO compartments(session_id,harness,sequence,start_message,end_message,start_message_id,end_message_id,title,content,p1,p2,created_at)
             VALUES ('moving-chat','opencode2',?1,?2,?3,?4,?5,'Summary',?6,?6,?6,1)",
            params![sequence, first, last, format!("s{first}"), format!("s{last}"), "summary body ".repeat(40)],
        ).unwrap();
    }
}

fn seed_messages(tx: &Connection) {
    seed_messages_at_size(tx, MESSAGES, false);
}

fn seed_search_rows(tx: &Connection, messages: i64, with_source: bool) {
    seed_search_rows_with(tx, messages, false, with_source);
}

pub(super) fn seed_messages_at_size(tx: &Connection, messages: i64, oversized: bool) -> Vec<usize> {
    seed_search_rows_with(tx, messages, oversized, true)
}

/// `with_source` false leaves out the harness-scoped source rows, so a
/// same-name move reads only the harnessless search copy.
fn seed_search_rows_with(
    tx: &Connection,
    messages: i64,
    oversized: bool,
    with_source: bool,
) -> Vec<usize> {
    seed_search_rows_for(
        tx,
        "moving-chat",
        "opencode2",
        messages,
        oversized,
        with_source,
    )
}

pub(crate) fn seed_search_rows_for(
    tx: &Connection,
    session: &str,
    harness: &str,
    messages: i64,
    oversized: bool,
    with_source: bool,
) -> Vec<usize> {
    let mut source = tx.prepare("INSERT INTO message_history_source(session_id,harness,message_id,message_ordinal,source_version,normalized_content_hash,role,updated_at)
        VALUES (?3,?4,?1,?2,'digest','hash','user',1)").unwrap();
    let mut fts = tx
        .prepare(
            "INSERT INTO message_history_fts(session_id,message_id,message_ordinal,role,content)
         VALUES (?4,?1,?2,'user',?3)",
        )
        .unwrap();
    let mut map = tx.prepare("INSERT INTO message_fts_rowid_map(session_id,message_ordinal,fts_rowid,message_time_ms)
         VALUES (?3,?1,?2,1)").unwrap();
    let normal = "ordinary words in a realistic chat message about code and tests ".repeat(8);
    let large = "a large tool output line with paths and numbers 12345 ".repeat(900);
    let mut oversized_text = "a large tool output line with words and numbers ".repeat(5_000);
    oversized_text.truncate(200_000);
    let mut bytes = Vec::new();
    for n in 1..=messages {
        let mid = format!("s{n}");
        if with_source {
            source.execute(params![mid, n, session, harness]).unwrap();
        }
        let text = if oversized && n <= 32 {
            &oversized_text
        } else if n % 500 == 0 {
            &large
        } else {
            &normal
        };
        fts.execute(params![mid, n, text, session]).unwrap();
        map.execute(params![n, tx.last_insert_rowid(), session])
            .unwrap();
        bytes.push(text.len());
    }
    tx.execute_batch("INSERT OR REPLACE INTO message_fts_rowid_map_backfill_state(id,watermark_rowid,completed) VALUES (1,0,1)").unwrap();
    bytes
}

fn seed_other_search(tx: &Connection, count: i64) {
    seed_other_search_after(tx, count, MESSAGES);
}

fn seed_other_search_after(tx: &Connection, count: i64, after: i64) {
    if count == 0 {
        return;
    }
    seed_other_search_chunk(tx, count, after, 0);
}

pub(crate) fn seed_other_search_chunk(tx: &Connection, count: i64, messages: i64, offset: i64) {
    // Keep the text short and spread the map over thousands of unrelated
    // sessions, as opposed to a single anomalously large second chat.
    for sql in [
        "INSERT INTO message_history_fts(rowid,session_id,message_id,message_ordinal,role,content)
         SELECT ?2+i,'other-index-'||((i-1)/70),'unrelated-'||i,(i-1)%70+1,'user','unrelated archived entry' FROM n",
        "INSERT INTO message_fts_rowid_map(session_id,message_ordinal,fts_rowid,message_time_ms)
         SELECT 'other-index-'||((i-1)/70),(i-1)%70+1,?2+i,1 FROM n",
    ] {
        tx.execute(&format!("WITH RECURSIVE n(i) AS (SELECT ?3+1 UNION ALL SELECT i+1 FROM n WHERE i<?1) {sql}"),params![offset + count,messages,offset]).unwrap();
    }
}

fn seed_scores(tx: &Connection, count: i64) {
    if count != MESSAGES / 100 {
        tx.execute(
            "DELETE FROM compartments WHERE session_id='moving-chat'",
            [],
        )
        .unwrap();
        seed_summaries(tx, count);
    }
    tx.execute_batch(
        "WITH variants(n) AS (VALUES (1),(2),(3))
         INSERT INTO compartment_score_revisions(compartment_id,session_id,source_identity,old_importance,new_importance,rubric_version,prompt_hash,model,seed_ids,job_id,batch_id,attempt_id,completed_at,reason)
         SELECT c.id,c.session_id,'score-'||n,50,60+n,1,'prompt','model','[]','job','batch','attempt-'||n,1,'fixture score'
         FROM compartments c CROSS JOIN variants WHERE c.session_id='moving-chat';

         WITH variants(n) AS (VALUES (1),(2),(3),(4))
         INSERT INTO compartment_score_selections(session_id,compartment_id,sequence,revision_id,origin,job_id,batch_id,attempt_id)
         SELECT c.session_id,c.id,row_number() OVER (ORDER BY c.id,n),r.id,
                CASE WHEN n=4 THEN 'undo' ELSE 'publication' END,r.job_id,r.batch_id,r.attempt_id
         FROM compartments c CROSS JOIN variants LEFT JOIN compartment_score_revisions r
             ON r.compartment_id=c.id AND r.source_identity='score-'||n
         WHERE c.session_id='moving-chat';",
    ).unwrap();
}

pub(super) fn seed_memory(tx: &Connection, scale: i64) {
    if scale == 0 {
        return;
    }
    let count = |table| {
        MAIN_TABLES
            .iter()
            .find(|&&(name, _)| name == table)
            .unwrap()
            .1
            * scale
    };
    let publications = count("memory_publications");
    let memory = "Release notes must include the behavior that changes and the checks that ran. Keep the migration explicit and do not silently rewrite user settings. For slow paths, measure latency under representative load and report both warm and cold results.";
    let fact = "I checked the parser against the request traces. The lexer preserves offsets for escaped delimiters, and the fixture now covers both empty input and a truncated token. We still need the same check in the background indexer because it consumes a different representation.";
    let populate = |table, insert: &str, body: &str| {
        let sql = format!("WITH RECURSIVE seq(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM seq WHERE i < ?1) {insert}");
        tx.execute(&sql, params![count(table), body, publications])
            .unwrap_or_else(|error| panic!("{table}: {error}"));
    };
    populate("memory_publications",
        "INSERT INTO memory_publications(publication_id,project_path,source_session_id,commit_order,committed_at)
         SELECT 'pub-'||i,'other-project-'||(i%1031),'other-chat-'||(i%2047),i,1 FROM seq WHERE ?2='' AND ?3>0", "");
    let globals = 100 * scale;
    tx.execute("WITH RECURSIVE seq(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM seq WHERE i < ?1)
        INSERT INTO memories(level,owner_id,category,origin_category,content,normalized_hash,source_session_id,first_seen_at,created_at,updated_at,last_seen_at,status,metadata_json)
        SELECT CASE WHEN i<=?3 THEN 'global' ELSE 'project' END,CASE WHEN i<=?3 THEN 'self' ELSE 'other-project-'||(i%1031) END,
          'swe:architecture','ARCHITECTURE',?2||' Evidence row '||i,'memory-'||i,'other-chat-'||(i%2047),1,1,1,1,
          CASE WHEN i<=?3 THEN 'archived' ELSE 'active' END,
          CASE WHEN i<=?3 THEN json_object('source_candidate_provenance',json_array(json_object('session_id','other-chat-'||(i%2047)))) END FROM seq",
          params![count("memories"),memory,globals]).unwrap();
    populate("primers",
        "INSERT INTO primers(project_path,question,answer,source_candidate_provenance,created_at,updated_at)
         SELECT 'other-project-'||(i%1031),'How was the request parsed? '||i,?2,
                json_array(json_object('session_id','other-chat-'||(i%2047),'source_compartment_start',1,'source_compartment_end',2)),1,1 FROM seq WHERE ?3>0",fact);
    populate("memory_fact_blocks",
        "INSERT INTO memory_fact_blocks(publication_id,source_session_id,start_ordinal,end_ordinal,role,parts_json,joined_text)
         SELECT 'pub-'||((i-1)%?3+1),'other-chat-'||(((i-1)%?3+1)%2047),(i-1)/?3+1,(i-1)/?3+1,'user',json_array(?2||' Evidence '||i),?2||' Evidence '||i FROM seq",fact);
    populate("memory_stage_attempts",
        "INSERT INTO memory_stage_attempts(stage_key,project_path,publication_id,run_attempt,stage,session_id,harness,carrier,state,request_json,started_at)
         SELECT 'stage-'||i,'other-project-'||(((i-1)%?3+1)%1031),'pub-'||((i-1)%?3+1),(i-1)/?3+1,'memory','other-chat-'||(((i-1)%?3+1)%2047),
                'opencode2','linked','accepted',json_object('history',?2,'sequence',i),1 FROM seq",fact);
    populate("memory_check_attempts",
        "INSERT INTO memory_check_attempts(check_key,decision_key,session_id,harness,kind,operand_ids_json,input_hash,request_profile_hash,request_json,state,started_at)
         SELECT 'check-'||i,'decision-'||i,'other-chat-'||i,'opencode2','similarity',json_array(i),'hash-'||i,'profile',json_object('evidence',?2),'finished',1 FROM seq WHERE ?3>0",fact);
    populate("memory_observations",
        "INSERT INTO memory_observations(content,session_id,project_id,source_start_ordinal,source_end_ordinal,created_at)
         SELECT ?2||' Observation '||i,'other-chat-'||i,'other-project-'||i,1,2,1 FROM seq WHERE ?3>0",memory);
}

fn assert_population(conn: &Connection, scale: i64) {
    for &(table, sample) in MAIN_TABLES {
        let count: i64 = conn
            .query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(count, sample * scale, "{table}");
    }
    let globals: i64 = conn
        .query_row(
            "SELECT count(*) FROM memories WHERE level='global'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(globals, 100 * scale);
}
