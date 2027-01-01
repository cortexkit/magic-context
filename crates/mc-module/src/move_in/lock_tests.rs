use super::*;
use crate::context_db::open_connection;
use crate::move_renumber::{renumber, HostMessage, Numbering};
use std::cell::RefCell;
use std::time::{Duration, Instant};

#[path = "fixture_tests.rs"]
mod fixture_data;
use fixture_data::{fixture, messages, request};

#[path = "../../examples/move_lock_timing/writer.rs"]
mod timing_writer;

#[path = "writer_tests.rs"]
pub(crate) mod writer;

#[path = "translated_tests.rs"]
mod translated_tests;

#[path = "closed_move_tests.rs"]
mod closed_move_tests;

#[path = "compat_tests.rs"]
mod compat_tests;

#[path = "runner_only_index_tests.rs"]
mod runner_only_index_tests;

#[path = "review_probe_tests.rs"]
mod review_probe_tests;

#[path = "memory_scan_measurement_tests.rs"]
pub(crate) mod memory_scan_measurement;

#[path = "search_lock_measurement_tests.rs"]
mod search_lock_measurement;
pub(crate) use search_lock_measurement::{replay_work, transaction_sample};

pub(crate) type CheckpointSample = (Duration, i64, i64, i64, i64);
type AfterCommit = (&'static str, Box<dyn FnOnce()>);

thread_local! {
    static SAMPLES: RefCell<Vec<(String, Duration)>> = const { RefCell::new(Vec::new()) };
    static CRASH_AFTER: RefCell<Option<usize>> = const { RefCell::new(None) };
    static CRASH_PHASE: RefCell<Option<&'static str>> = const { RefCell::new(None) };
    static INTERLEAVE: RefCell<Option<AfterCommit>> = const { RefCell::new(None) };
    static VERBOSE: RefCell<Option<(String,Instant)>> = const { RefCell::new(None) };
    static CHECKPOINT_TARGET: RefCell<Option<i64>> = const { RefCell::new(None) };
    static CHECKPOINTS: RefCell<Vec<CheckpointSample>> = const { RefCell::new(Vec::new()) };
}

/// Make the next commit of `phase` on this thread end as a process exit
/// would, right after it is durable.
pub(crate) fn exit_after_phase(phase: &'static str) {
    CRASH_PHASE.with_borrow_mut(|wanted| *wanted = Some(phase));
}

/// Interleave another writer after this phase releases SQLite's lock.
pub(crate) fn at_next_commit(phase: &'static str, hook: impl FnOnce() + 'static) {
    INTERLEAVE.with_borrow_mut(|current| *current = Some((phase, Box::new(hook))));
}

pub(crate) fn checkpoint_target(default: i64) -> i64 {
    CHECKPOINT_TARGET.with_borrow(|target| target.unwrap_or(default))
}

/// On this thread, make the mover stop as a crashed process would, right
/// after its write named `phase` commits.
pub(crate) fn crash_after_phase(phase: &'static str) {
    CRASH_PHASE.with_borrow_mut(|wanted| *wanted = Some(phase));
}

/// On this thread, run `run` right after the mover's write named `phase`
/// commits (it may panic, as a crashed task would).
pub(crate) fn interleave_after(phase: &'static str, run: Box<dyn FnOnce()>) {
    INTERLEAVE.with_borrow_mut(|hook| *hook = Some((phase, run)));
}

pub(crate) fn checkpoint_sample(
    _phase: &str,
    duration: Duration,
    frames: i64,
    log: i64,
    copied: i64,
    busy: i64,
) {
    CHECKPOINTS.with_borrow_mut(|samples| samples.push((duration, frames, log, copied, busy)));
}

pub(crate) fn checkpoint_samples() -> Vec<CheckpointSample> {
    CHECKPOINTS.with_borrow_mut(std::mem::take)
}

fn checkpoint_report(mapped: bool, target: i64, phase: &str) {
    let samples = checkpoint_samples();
    let count = samples.len();
    let total: Duration = samples.iter().map(|s| s.0).sum();
    let longest = samples.iter().map(|s| s.0).max().unwrap_or_default();
    let frames: i64 = samples.iter().map(|s| s.1).sum();
    let max_frames = samples.iter().map(|s| s.1).max().unwrap_or_default();
    let positive: Vec<_> = samples.iter().filter(|s| s.1 > 0).collect();
    let average = if positive.is_empty() {
        0.0
    } else {
        frames as f64 / positive.len() as f64
    };
    let backlog = samples
        .iter()
        .map(|s| (s.2 - s.3).max(0))
        .max()
        .unwrap_or_default();
    let busy = samples.iter().filter(|s| s.4 != 0 || s.2 < 0).count();
    eprintln!("MOVE_CHECKPOINT mapped={mapped} target={target} phase={phase} count={count} total={:.3}ms max={:.3}ms frames_mean_positive={average:.1} frames_max={max_frames} backlog_max={backlog} unavailable={busy}",
        total.as_secs_f64()*1000.0, longest.as_secs_f64()*1000.0);
}

pub(crate) fn after_commit(phase: &str) -> Result<(), String> {
    writer::after_commit(phase)?;
    let interleave = INTERLEAVE.with_borrow_mut(|hook| {
        if hook.as_ref().is_some_and(|(wanted, _)| *wanted == phase) {
            hook.take()
        } else {
            None
        }
    });
    if let Some((_, run)) = interleave {
        run();
    }
    if CRASH_PHASE.with_borrow_mut(|wanted| {
        if *wanted == Some(phase) {
            *wanted = None;
            true
        } else {
            false
        }
    }) {
        return Err("simulated process exit after commit".into());
    }
    CRASH_AFTER.with_borrow_mut(|remaining| {
        if let Some(left) = remaining {
            if *left == 0 {
                *remaining = None;
                return Err("simulated process exit after commit".into());
            }
            *left -= 1;
        }
        Ok(())
    })
}

pub(crate) struct Measure(String, Instant);

impl Measure {
    pub(crate) fn new(label: &str) -> Self {
        writer::label(label);
        memory_scan_measurement::set_write_phase(label);
        VERBOSE.with_borrow_mut(|state| {
            if let Some((phase, started)) = state {
                if phase != label {
                    eprintln!(
                        "MOVE_PHASE {phase} wall={:.3}s; entering {label}",
                        started.elapsed().as_secs_f64()
                    );
                    *phase = label.into();
                    *started = Instant::now();
                }
            }
        });
        Self(label.into(), Instant::now())
    }
}

impl Drop for Measure {
    fn drop(&mut self) {
        SAMPLES.with_borrow_mut(|samples| samples.push((self.0.clone(), self.1.elapsed())));
        memory_scan_measurement::set_write_phase("outside-write");
    }
}

fn samples() -> Vec<(String, Duration)> {
    SAMPLES.with_borrow_mut(std::mem::take)
}

#[test]
#[ignore = "127,000-message lock measurement with 2,000,000 unrelated search rows"]
fn large_move_lock_measurement() {
    let target: i64 = std::env::var("MC_MOVE_CHECKPOINT_PAGES")
        .ok()
        .map(|v| v.parse().unwrap())
        .unwrap_or(16_000);
    assert!([1000, 4000, 16_000].contains(&target));
    CHECKPOINT_TARGET.with_borrow_mut(|pages| *pages = Some(target));
    let variants: Vec<bool> = std::env::var("MC_MOVE_FTS_MAPPED")
        .ok()
        .map(|v| vec![v.parse().unwrap()])
        .unwrap_or_else(|| vec![false, true]);
    for mapped in variants {
        let dir = tempfile::tempdir().unwrap();
        let (db, _) = fixture(&dir.path().join("context.db"), 127_000, 2_000_000);
        if mapped {
            db.with_connection(|conn| conn.execute("INSERT OR REPLACE INTO message_fts_rowid_map_backfill_state(id,completed) VALUES(1,1)",[]).unwrap());
        }
        let writer = timing_writer::Writer::start(&dir.path().join("context.db"));
        std::thread::sleep(Duration::from_secs(1));
        writer.phase("renumber");
        samples();
        CHECKPOINTS.with_borrow_mut(Vec::clear);
        eprintln!("MOVE_CONFIGURATION mapped={mapped} checkpoint_target={target}");
        VERBOSE.with_borrow_mut(|state| *state = Some(("planning".into(), Instant::now())));
        let started = Instant::now();
        let mut holds = Vec::new();
        db.with_connection(|conn| {
            let phase = Instant::now();
            let numbering = Numbering::opencode(
                &messages(127_000),
                &Cursor::new(127_000, "m127000", "digest"),
            )
            .unwrap();
            renumber(conn, "opencode", "moving", &numbering).unwrap();
            checkpoint_report(mapped, target, "renumber");
            eprintln!(
                "MOVE_PHASE renumber wall={:.3}s",
                phase.elapsed().as_secs_f64()
            );
            holds.extend(samples().into_iter().map(|(name, elapsed)| {
                (
                    if name.starts_with("renumber/") {
                        name
                    } else {
                        format!("renumber/{name}")
                    },
                    elapsed,
                )
            }));
            writer.phase("rekey");
            let phase = Instant::now();
            rekey(conn, "moving", "opencode", "opencode2").unwrap();
            checkpoint_report(mapped, target, "rekey");
            eprintln!(
                "MOVE_PHASE rekey wall={:.3}s",
                phase.elapsed().as_secs_f64()
            );
            holds.extend(samples().into_iter().map(|(name, elapsed)| {
                (
                    if name.starts_with("rekey/") {
                        name
                    } else {
                        format!("rekey/{name}")
                    },
                    elapsed,
                )
            }));
        });
        // Resume through the real command to measure view/state work and its
        // final validation/fence as well as the two separately timed rewrites.
        drop(db);
        let phase = Instant::now();
        writer.phase("view-state-verify-fence");
        run(dir.path(), &request(127_000)).unwrap();
        checkpoint_report(mapped, target, "view-state-verify-fence");
        eprintln!(
            "MOVE_PHASE view/state/verify/fence wall={:.3}s",
            phase.elapsed().as_secs_f64()
        );
        holds.extend(samples());
        VERBOSE.with_borrow_mut(|state| *state = None);
        let mut groups = std::collections::BTreeMap::<String, (usize, Duration, Duration)>::new();
        for (phase, elapsed) in holds {
            let group = groups.entry(phase).or_default();
            group.0 += 1;
            group.1 += elapsed;
            group.2 = group.2.max(elapsed);
        }
        eprintln!(
            "MOVE_LOCK mapped={mapped} end-to-end={:.3}s",
            started.elapsed().as_secs_f64()
        );
        for (phase, (count, total, max)) in &groups {
            eprintln!(
                "MOVE_LOCK mapped={mapped} {phase}: count={count} total={:.3}ms max={:.3}ms",
                total.as_secs_f64() * 1000.0,
                max.as_secs_f64() * 1000.0
            );
        }
        writer.phase("idle-after");
        // Match the moving window's duration instead of comparing its maximum
        // against only a handful of idle commits on the same database.
        std::thread::sleep(started.elapsed());
        timing_writer::report(
            writer.finish(),
            &format!("large-mapped-{mapped}-pages-{target}"),
        );
        for (phase, (_, _, longest)) in groups {
            assert!(
                longest <= Duration::from_millis(100),
                "mapped={mapped} {phase}: {longest:?}"
            );
        }
    }
}

fn run(dir: &std::path::Path, request: &MoveRequest) -> Result<Moved, String> {
    move_in(
        ContextDb::open(&dir.join("context.db")).unwrap(),
        &Store::open(&dir.join("sessions.db")).unwrap(),
        &crate::pass::Settings::default().into(),
        request,
    )
}

fn snapshot(path: &std::path::Path) -> Vec<(String, Vec<String>)> {
    let conn = Connection::open(path).unwrap();
    [
        "tags",
        "source_contents",
        "pending_ops",
        "compartments",
        "compartments_fts_data",
        "compartments_fts_docsize",
        "compartment_chunk_embeddings",
        "memory_fact_blocks",
        "notes",
        "compression_depth",
        "memory_observations",
        "memories",
        "primer_candidates",
        "primers",
        "message_history_source",
        "message_history_fts",
        "message_fts_rowid_map",
        "message_history_index",
    ]
    .into_iter()
    .map(|table| {
        let mut statement = conn
            .prepare(&format!("SELECT * FROM {table} ORDER BY rowid"))
            .unwrap();
        let columns = statement.column_count();
        let rows = statement
            .query_map([], |row| {
                Ok((0..columns)
                    .map(|i| format!("{:?}", row.get_ref(i).unwrap()))
                    .collect::<Vec<_>>()
                    .join("|"))
            })
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        (table.into(), rows)
    })
    .collect()
}

pub(crate) fn summary_word_integrity(conn: &Connection) {
    conn.execute_batch("INSERT INTO compartments_fts(compartments_fts) VALUES('integrity-check')")
        .unwrap();
}

pub(crate) fn summary_word_hits(
    conn: &Connection,
    harness: &str,
    session: &str,
    query: &str,
) -> usize {
    let scope = mc_search::search::Scope {
        harness,
        session,
        project: None,
        workspace: None,
        agent: None,
        memory_reader: Default::default(),
        cutoff: i64::MAX,
        visible_messages: None,
        visible_summaries: Vec::new(),
        seen: &Default::default(),
        memory_enabled: false,
        git_commits_enabled: false,
        git_repository: None,
        semantic: None,
    };
    mc_search::search::prepare(
        conn,
        &mut Default::default(),
        &scope,
        &serde_json::json!({"query":query,"sources":["message"]}),
        None,
    )
    .unwrap()
    .results()
}

#[test]
fn crash_resume_at_every_transaction_boundary() {
    let expected_dir = tempfile::tempdir().unwrap();
    // Each fact's destination is the preceding fact's original range. More
    // than two batches force parking and placement across commit boundaries.
    let n = 65;
    let (db, _) = fixture(&expected_dir.path().join("context.db"), n, 200);
    drop(db);
    samples();
    run(expected_dir.path(), &request(n)).unwrap();
    let boundaries = samples().len();
    let expected = snapshot(&expected_dir.path().join("context.db"));
    assert!(boundaries > 30);
    for boundary in 0..boundaries {
        let dir = tempfile::tempdir().unwrap();
        let (db, _) = fixture(&dir.path().join("context.db"), n, 200);
        drop(db);
        CRASH_AFTER.with_borrow_mut(|crash| *crash = Some(boundary));
        let first = run(dir.path(), &request(n));
        CRASH_AFTER.with_borrow_mut(|crash| *crash = None);
        // How many write transactions a move takes depends on timing: batches
        // are sized by how long a write holds the lock, and checkpoints run
        // as the WAL grows. So this run may finish before it reaches
        // `boundary`, and a crash may land on its last commit at any index.
        if let Err(error) = first {
            assert_eq!(
                error, "simulated process exit after commit",
                "boundary {boundary}"
            );
            // The last commit writes the move fence. A crash after it leaves
            // the session moved, and resuming refuses by name; after any
            // earlier commit, resuming finishes the move. Opening both
            // stores anew discards every in-memory plan and cursor.
            let request = request(n);
            let fence = super::fence_key(&request.session.harness, &request.session.session);
            let fenced: bool = Connection::open(dir.path().join("context.db"))
                .unwrap()
                .query_row(
                    "SELECT count(*) > 0 FROM schema_migrations_meta WHERE key = ?1",
                    [&fence],
                    |row| row.get(0),
                )
                .unwrap();
            let resumed = run(dir.path(), &request);
            if fenced {
                let error = resumed.unwrap_err();
                assert!(
                    error.starts_with("session_already_moved:"),
                    "boundary {boundary}: {error}"
                );
            } else {
                resumed.unwrap_or_else(|e| panic!("boundary {boundary}: {e}"));
            }
        }
        assert_eq!(
            snapshot(&dir.path().join("context.db")),
            expected,
            "boundary {boundary}"
        );
        let conn = Connection::open(dir.path().join("context.db")).unwrap();
        let unfinished: usize = conn
            .query_row(
                "SELECT count(*) FROM schema_migrations_meta WHERE key LIKE 'mode3_batch:%'",
                [],
                |row| crate::store::read_unsigned(row, 0),
            )
            .unwrap();
        assert_eq!(unfinished, 0, "boundary {boundary}");
    }
    eprintln!("crash/resume verified at {boundaries} transaction boundaries");
}

#[test]
fn mover_keeps_its_automatic_checkpoint_policy() {
    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    db.with_connection(|conn| {
        for pages in [1000, 256] {
            conn.pragma_update(None,"wal_autocheckpoint",pages).unwrap();
            crate::move_batches::transaction(conn,"checkpoint-policy",|tx| {
                let actual: i64 = tx.query_row("PRAGMA wal_autocheckpoint",[],|row|row.get(0)).map_err(|e|e.to_string())?;
                assert_eq!(actual,pages,"the mover must not transfer checkpoint work to other connections");
                 tx.execute("INSERT OR REPLACE INTO schema_migrations_meta(key,value) VALUES ('ck_mc_chunk_cursor:checkpoint-probe','1')",[]).map_err(|e|e.to_string())?;
                Ok(())
            }).unwrap();
        }
    });
}

#[test]
fn rekey_includes_virtual_tables_and_rejects_unowned_mixed_harnesses() {
    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    db.with_connection(|conn| {
        conn.execute_batch("CREATE VIRTUAL TABLE future_fts USING fts5(session_id UNINDEXED,harness UNINDEXED,body);
            INSERT INTO future_fts(session_id,harness,body) VALUES ('moving','opencode','first'),('moving','opencode2','second');").unwrap();
        assert!(rekey(conn,"moving","opencode","opencode2").unwrap_err().starts_with("harness_conflict:"));
        conn.execute("DELETE FROM future_fts WHERE rowid=2",[]).unwrap();
        rekey(conn,"moving","opencode","opencode2").unwrap();
        assert_eq!(conn.query_row("SELECT harness FROM future_fts WHERE rowid=1",[],|r|r.get::<_,String>(0)).unwrap(),"opencode2");
        conn.execute("INSERT INTO future_fts(session_id,harness,body) VALUES ('moving','opencode','late')",[]).unwrap();
        let error = verify_source_unchanged(conn,"moving","opencode","opencode2").unwrap_err();
        assert!(error.starts_with("move_source_changed: moving: 1 rows appeared or changed in future_fts"),"{error}");
    });
}

#[test]
fn a_chat_that_only_changes_its_harness_keeps_its_summary_postings() {
    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    db.with_connection(|conn| {
        conn.execute_batch(
            "INSERT INTO compartments(session_id,harness,sequence,start_message,end_message,start_message_id,end_message_id,title,content,created_at)
             VALUES ('moving','opencode',1,1,2,'m1','m2','Carried','copper',1),
                    ('moving','opencode',2,3,4,'m3','m4','Carried','copper',1);",
        )
        .unwrap();
        let postings = |conn: &Connection| {
            conn.prepare("SELECT id || ':' || hex(block) FROM compartments_fts_data ORDER BY id")
                .unwrap()
                .query_map([], |row| row.get::<_, String>(0))
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
        };
        let before = postings(conn);
        rekey(conn, "moving", "opencode", "opencode2").unwrap();
        assert_eq!(postings(conn), before);
        assert_eq!(summary_word_hits(conn, "opencode2", "moving", "copper"), 2);
        assert_eq!(summary_word_hits(conn, "opencode", "moving", "copper"), 0);
        summary_word_integrity(conn);
    });
}

#[test]
fn unmapped_legacy_search_rows_are_discovered_without_a_predicate_scan() {
    let dir = tempfile::tempdir().unwrap();
    let (db, numbering) = fixture(&dir.path().join("context.db"), 65, 200);
    db.with_connection(|conn| {
        conn.execute("DELETE FROM message_fts_rowid_map WHERE session_id='moving' AND message_ordinal=66",[]).unwrap();
        renumber(conn,"opencode","moving",&numbering).unwrap();
        assert_eq!(conn.query_row("SELECT message_ordinal FROM message_history_fts WHERE rowid=65",[],|r|r.get::<_,i64>(0)).unwrap(),65);
        // Virtual-table rowid constraints must be selected even on the
        // compatibility path; session_id is deliberately UNINDEXED.
        let detail: String = conn.query_row("EXPLAIN QUERY PLAN SELECT rowid,session_id,message_id FROM message_history_fts WHERE rowid>0 ORDER BY rowid LIMIT 512",[],|r|r.get(3)).unwrap();
        assert!(detail.contains('>'), "{detail}");
    });
}

#[test]
fn fts_metadata_fast_path_and_public_fallback_preserve_search_and_integrity() {
    for public in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let (db, numbering) = fixture(&dir.path().join("context.db"), 65, 200);
        db.with_connection(|conn| {
            if public {
                conn.execute_batch("CREATE TEMP TABLE saved AS SELECT rowid,* FROM message_history_fts;
                    DROP TABLE message_history_fts;
                    CREATE VIRTUAL TABLE message_history_fts USING fts5(session_id UNINDEXED,message_ordinal,message_id UNINDEXED,role,content);
                    INSERT INTO message_history_fts(rowid,session_id,message_ordinal,message_id,role,content) SELECT * FROM saved;
                    DROP TABLE saved;").unwrap();
            }
            let update = crate::move_batches::ordinal_update(conn).unwrap();
            assert_eq!(update.contains("_content"), !public);
            let other_before = crate::search::messages::app_page(conn,&crate::storage_name::StorageId::own("other-1"),"parser",0,500);
            renumber(conn,"opencode","moving",&numbering).unwrap();
            conn.execute("INSERT INTO message_history_fts(message_history_fts) VALUES('integrity-check')",[]).unwrap();
            let hits = crate::search::messages::app_page(conn,&crate::storage_name::StorageId::own("moving"),"parser",0,100);
            assert_eq!(hits.len(),65);
            for hit in hits {
                let expected = hit.message_id.strip_prefix('m').unwrap().parse::<i64>().unwrap();
                assert_eq!(hit.number,expected,"{hit:?}");
            }
            let plain: Vec<i64> = conn.prepare("SELECT message_ordinal FROM message_history_fts WHERE message_history_fts MATCH 'parser' AND session_id='moving' ORDER BY CAST(message_ordinal AS INTEGER)").unwrap()
                .query_map([],|r| r.get(0)).unwrap().collect::<Result<_,_>>().unwrap();
            assert_eq!(plain,(1..=65).collect::<Vec<_>>());
            let other_after = crate::search::messages::app_page(conn,&crate::storage_name::StorageId::own("other-1"),"parser",0,500);
            assert_eq!(other_after,other_before);
        });
    }
}

#[test]
fn pi_resume_keeps_original_alignment_after_summaries_commit() {
    use crate::retire::tests::fixture_tests::{pi_settled_at_rows, seed_pi_settled_at};

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("context.db");
    let db = ContextDb::create_for_tests(&path).unwrap();
    db.with_connection(|conn| conn.execute_batch("INSERT INTO compartments(session_id,sequence,start_message,end_message,start_message_id,end_message_id,title,content,p1,created_at,harness)
        VALUES ('moving',1,1,2,'u1','a2','before','before','before',1,'pi'),
               ('moving',2,3,6,'u3','synth-user-t6','middle','middle','middle',1,'pi'),
               ('moving',3,7,9,'a7','a9','after','after','after',1,'pi');").unwrap());
    drop(db);
    let expected = seed_pi_settled_at(&Connection::open(&path).unwrap(), "moving");
    let mut request = request(8);
    request.session.harness = "pi".into();
    request.source_harness = None;
    request.newest = Cursor::new(8, "a9", "digest");
    request.messages = Some(
        [
            ("u1", "user"),
            ("a2", "assistant"),
            ("u3", "user"),
            ("u5", "user"),
            ("t6", "toolResult"),
            ("a7", "assistant"),
            ("u8", "user"),
            ("a9", "assistant"),
        ]
        .into_iter()
        .enumerate()
        .map(|(i, (mid, role))| HostMessage {
            source_entry: None,
            source_mid: None,
            merged_into: None,
            mid: mid.into(),
            entry: Some(i as u64 + 1),
            finished_summary: false,
            added: false,
            numbers: Vec::new(),
            pi: Some(crate::move_renumber::PiRow {
                kind: "message".into(),
                role: Some(role.into()),
                has_tool_call_id: role == "toolResult",
            }),
            parts: Vec::new(),
            source_parts: None,
        })
        .collect(),
    );
    CRASH_PHASE.with_borrow_mut(|phase| *phase = Some("renumber/compartments"));
    assert_eq!(
        run(dir.path(), &request).unwrap_err(),
        "simulated process exit after commit"
    );
    let moved = run(dir.path(), &request).unwrap();
    assert!(!moved.warnings.is_empty());
    let conn = Connection::open(path).unwrap();
    assert_eq!(pi_settled_at_rows(&conn), expected);
    let ranges: Vec<(i64, i64)> = conn
        .prepare("SELECT start_message,end_message FROM compartments ORDER BY sequence")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(ranges, [(1, 2), (3, 5), (6, 8)]);
}

#[test]
fn plugin_move_with_a_harness_rekey_leaves_pi_settled_at_rows_unchanged() {
    use crate::retire::tests::fixture_tests::{pi_settled_at_rows, seed_pi_settled_at};

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("context.db");
    let (db, _) = fixture(&path, 3, 0);
    drop(db);
    let expected = seed_pi_settled_at(&Connection::open(&path).unwrap(), "moving");

    let moved = run(dir.path(), &request(3)).unwrap();
    assert!(!moved.source_advanced && moved.late_source_rows.is_empty());
    assert_eq!(
        pi_settled_at_rows(&Connection::open(path).unwrap()),
        expected
    );
}

/// Moving a session in changes only what belongs to this computer (session
/// keys, message ordinals, provenance), so nothing is queued for the user's
/// other computers ([`crate::replica`]).
#[test]
fn a_move_in_queues_nothing_to_send() {
    use crate::replica::test_support::{assert_changes_captured, mark_sent, state};
    let dir = tempfile::tempdir().unwrap();
    // The fixture writes a memory, an observation and a primer of the
    // moving session at every hundredth message.
    let (db, _) = fixture(&dir.path().join("context.db"), 200, 2);
    let before = db.with_connection(|conn| {
        mark_sent(conn);
        state(conn)
    });
    for kind in ["memory:", "observation:", "primer:"] {
        assert!(before.keys().any(|row| row.starts_with(kind)), "{kind}");
    }
    drop(db);
    run(dir.path(), &request(200)).unwrap();
    let db = ContextDb::open(&dir.path().join("context.db")).unwrap();
    let changed = db.with_connection(|conn| assert_changes_captured(conn, &before));
    assert!(changed.is_empty(), "{changed:?}");
}

/// A retire that started deleting the chat while this offline move ran is
/// found inside the move's last write: the move is not committed (no
/// fence), and the `sessions.db` state it saved is taken back.
#[test]
fn a_move_in_over_a_chat_a_retire_is_deleting_is_taken_back() {
    let dir = tempfile::tempdir().unwrap();
    let (db, _) = fixture(&dir.path().join("context.db"), 200, 2);
    db.with_connection(|conn| {
        conn.execute(
            "INSERT INTO retire_chats (session, agent_id, state, state_at)
             VALUES ('moving', 'agent-retired', 'deleting', 1)",
            [],
        )
        .unwrap();
    });
    drop(db);
    let request = request(200);
    let refused = run(dir.path(), &request).unwrap_err();
    assert!(refused.starts_with("session_retired"), "{refused}");
    let store = Store::open(&dir.path().join("sessions.db")).unwrap();
    assert!(!store.has_rows(&request.session).unwrap());
    let conn = Connection::open(dir.path().join("context.db")).unwrap();
    let fences: i64 = conn
        .query_row(
            "SELECT count(*) FROM schema_migrations_meta WHERE key LIKE '%moving%' AND value LIKE '%\"moved\"%'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(fences, 0);
}

#[test]
fn plugin_move_takes_back_its_saved_state_when_retire_closes_before_final_fence() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("context.db");
    let state = dir.path().join("sessions.db");
    let (db, _) = fixture(&path, 12, 2);
    drop(db);
    let request = request(12);
    let key = request.session.clone();
    runner::BEFORE_FINAL_FENCE.with_borrow_mut(|hook| {
        *hook = Some(Box::new(move || {
            assert!(Store::open(&state).unwrap().has_rows(&key).unwrap());
            assert!(crate::retire::rows::begin_delete(
                &Connection::open(path).unwrap(),
                &key.session,
                "agent-retired",
                1
            )
            .unwrap());
        }));
    });
    let error = run(dir.path(), &request).unwrap_err();
    assert!(error.starts_with("session_retired:"), "{error}");
    assert!(!Store::open(&dir.path().join("sessions.db"))
        .unwrap()
        .has_rows(&request.session)
        .unwrap());
}

/// The retire's bookkeeping in every plan transaction (a guard check that
/// reads `retire_chats` per guarded chat, a counter row bumped, a key per
/// chat while the plan is unfinished, a member in the progress record), on
/// a 30,000-message move with 200,000 unrelated search rows: wall time,
/// write transactions and the longest write-lock hold, with and without
/// it, six times each in turn.
#[test]
#[ignore = "measure one same-name staging transaction with a large progress record"]
fn same_name_stage_batch_with_large_progress_record() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("context.db");
    drop(ContextDb::create_for_tests(&path).unwrap());
    let mut conn = Connection::open(&path).unwrap();
    conn.pragma_update(None, "synchronous", "NORMAL").unwrap();
    let chat = "large-stage-chat";
    let plan = crate::move_batches::Plan::default();
    plan.guard(&[chat]);
    plan.phase("test/note");
    plan.execute("INSERT INTO notes(session_id,harness,content,created_at,updated_at) VALUES (?1,'pi','prepared note',1,1)", params![chat]).unwrap();
    let key = crate::move_renumber::record_key("pi", chat);
    let endpoints = (1..=3_700)
        .map(|i| {
            (
                i,
                format!("source-mid-{i:06}-0123456789ab"),
                format!("target-mid-{i:06}-0123456789ab"),
            )
        })
        .collect::<Vec<_>>();
    let size = std::rc::Rc::new(std::cell::Cell::new(0i64));
    let measured = size.clone();
    let lookup = key.clone();
    at_next_commit("stage/start", move || {
        measured.set(
            Connection::open(path)
                .unwrap()
                .query_row(
                    "SELECT length(CAST(value AS BLOB)) FROM schema_migrations_meta WHERE key=?1",
                    [lookup],
                    |row| row.get(0),
                )
                .unwrap(),
        );
    });
    samples();
    plan.stage(
        &mut conn,
        &key,
        serde_json::json!({"summary_endpoints":endpoints}),
    )
    .unwrap();
    assert!(
        (250_000..=270_000).contains(&size.get()),
        "progress bytes: {}",
        size.get()
    );
    let holds = samples();
    let batches = holds
        .iter()
        .filter(|(phase, _)| phase == "stage/batch")
        .collect::<Vec<_>>();
    assert_eq!(batches.len(), 1);
    eprintln!(
        "same-name staging: {}-byte record, one stage/batch hold through COMMIT {:?}",
        size.get(),
        batches[0].1
    );
}

#[test]
#[ignore = "30,000-message move measured with and without the retire's bookkeeping"]
fn retire_bookkeeping_cost_on_a_thirty_thousand_message_move() {
    for on in [true, false].repeat(6) {
        crate::move_batches::set_retire_bookkeeping(on);
        let dir = tempfile::tempdir().unwrap();
        let (db, _) = fixture(&dir.path().join("context.db"), 30_000, 200_000);
        drop(db);
        samples();
        let started = Instant::now();
        run(dir.path(), &request(30_000)).unwrap();
        let wall = started.elapsed();
        let holds = samples();
        let longest = holds
            .iter()
            .map(|(_, elapsed)| *elapsed)
            .max()
            .unwrap_or_default();
        let total: Duration = holds.iter().map(|(_, elapsed)| *elapsed).sum();
        eprintln!(
            "RETIRE_BOOKKEEPING on={on} wall={:.3}s write_transactions={} held_total={:.1}ms longest_hold={:.3}ms",
            wall.as_secs_f64(),
            holds.len(),
            total.as_secs_f64() * 1000.0,
            longest.as_secs_f64() * 1000.0
        );
    }
    crate::move_batches::set_retire_bookkeeping(true);
}
