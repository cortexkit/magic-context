//! Release-only measurement matrix on generated stores, not a timing gate.

use super::{memory_scan_measurement as seed, *};
use cortexkit_role_compaction::{
    part::{Part, PartBody},
    read::{Entry, Role},
};
use rusqlite::trace::{TraceEvent, TraceEventCodes};
use serde_json::{json, Value};
use std::collections::BTreeMap;

const FTS: &str = "renumber/message_history_fts";

#[derive(Debug, Default)]
struct Work {
    bytes: usize,
    rows: usize,
    units: usize,
}

struct Sample {
    phase: String,
    held: Duration,
    work: Work,
    statements: usize,
    leaves: u64,
    crossings: u64,
}

struct Profile {
    text_bytes: Vec<usize>,
    pending: Work,
    samples: Vec<Sample>,
    written: u64,
    statements: usize,
}

thread_local! {
    static PROFILE: RefCell<Option<Profile>> = const { RefCell::new(None) };
    static APPENDS: RefCell<(Option<Instant>, Vec<Duration>)> = const { RefCell::new((None, Vec::new())) };
}

pub(crate) mod replay_work {
    use super::*;

    pub(crate) fn stage(rows: usize) {
        PROFILE.with_borrow_mut(|profile| {
            if let Some(profile) = profile {
                profile.pending.rows = rows;
                profile.pending.units = rows;
            }
        });
    }

    pub(crate) fn apply<'a>(
        phase: &str,
        writes: impl ExactSizeIterator<Item = (&'a str, &'a [Value])>,
    ) {
        PROFILE.with_borrow_mut(|profile| {
            let Some(profile) = profile else { return };
            profile.pending.units += 1;
            profile.pending.rows += writes.len();
            if phase != FTS {
                return;
            }
            for (sql, args) in writes {
                let rowid = if sql.starts_with("DELETE") {
                    &args[0]
                } else if sql.contains("SET message_ordinal") || sql.contains("SET c1") {
                    &args[1]
                } else {
                    assert!(sql.contains("SET session_id"), "unknown FTS write: {sql}");
                    &args[3]
                };
                // This fixture has contiguous FTS ids and no consolidations.
                // Count the source body once, even when only its ordinal changes.
                profile.pending.bytes += profile.text_bytes[rowid.as_u64().unwrap() as usize - 1];
            }
        });
    }
}

pub(crate) fn transaction_sample(conn: &Connection, phase: &str, held: Duration, committed: bool) {
    crate::harness_switch::rehearsal_tests::timing::mover_hold(conn, held);
    PROFILE.with_borrow_mut(|profile| {
        let Some(profile) = profile else { return };
        let work = std::mem::take(&mut profile.pending);
        if !committed {
            return;
        }
        let mut leaves = 0;
        let mut crossings = 0;
        if phase == FTS || phase == "fence" {
            let (_, written) = structure(conn);
            leaves = written - profile.written;
            crossings = written / 64 - profile.written / 64;
            profile.written = written;
        }
        profile.samples.push(Sample {
            phase: phase.into(),
            held,
            work,
            statements: profile.statements,
            leaves,
            crossings,
        });
    });
}

fn count_statements(event: TraceEvent<'_>) {
    if let TraceEvent::Stmt(stmt, fallback) = event {
        if fallback.starts_with("--") {
            return;
        }
        PROFILE.with(|profile| {
            let Ok(mut profile) = profile.try_borrow_mut() else {
                return;
            };
            let Some(profile) = profile.as_mut() else {
                return;
            };
            match stmt.sql().trim() {
                "BEGIN IMMEDIATE" => profile.statements = 0,
                "COMMIT" | "ROLLBACK" => {}
                _ => profile.statements += 1,
            }
        });
    }
}

fn structure(conn: &Connection) -> (Vec<u64>, u64) {
    let structure: Vec<u8> = conn
        .query_row(
            "SELECT block FROM message_history_fts_data WHERE id=10",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let mut bytes = structure[4..].iter().copied();
    let mut varint = || {
        let mut value = 0;
        for position in 0..9 {
            let byte = bytes.next().unwrap();
            if position == 8 {
                return (value << 8) | u64::from(byte);
            }
            value = (value << 7) | u64::from(byte & 0x7f);
            if byte & 0x80 == 0 {
                return value;
            }
        }
        unreachable!()
    };
    // See fts5StructureDecode. On the internal-content table each level has
    // counts for an active merge and for segments. A segment has three fields:
    // its id and the first and last leaf page numbers.
    let levels = varint();
    let segments = varint();
    let written = varint();
    let counts = (0..levels)
        .map(|_| {
            let _merging = varint();
            let count = varint();
            for _ in 0..count {
                varint();
                varint();
                varint();
            }
            count
        })
        .collect::<Vec<_>>();
    assert_eq!(segments, counts.iter().sum::<u64>());
    assert_eq!(bytes.next(), None);
    (counts, written)
}

fn request(messages: i64, changes_id: bool) -> MoveRequest {
    let mid = |i| {
        if changes_id {
            format!("d{i}")
        } else {
            format!("s{i}")
        }
    };
    let rows = (1..=messages)
        .map(|i| json!({"entry":i,"mid":mid(i),"source_entry":i,"source_mid":format!("s{i}")}))
        .collect::<Vec<_>>();
    serde_json::from_value(json!({
        "session":{"runner":"timing-runner","harness":"claude-code","session":if changes_id {"moved-chat"} else {"moving-chat"}},
        "source_harness":"opencode2","source_session":"moving-chat","source_runner_entries":true,
        "preset":"head","model":{"provider":"test","model":"model"},
        "context_window":100_000,"output_reserve":1_000,"now":10,
        "rules":{"signed_parts":"none","history_edit_cost":"suffix"},
        "newest":{"ordinal":messages,"mid":mid(messages),"digest":"synthetic"},"messages":rows,
    })).unwrap()
}

#[test]
#[ignore = "release mover timing matrix on up to 20 million unrelated search rows"]
fn runner_move_search_index_lock_measurement() {
    let scale =
        std::env::var("MC_MOVE_SEARCH_SCALE").map_or(1, |scale| scale.parse::<i64>().unwrap());
    assert!([1, 10].contains(&scale));
    let samples =
        std::env::var("MC_MOVE_SEARCH_SAMPLES").map_or(3, |count| count.parse::<usize>().unwrap());
    // Measure the mover's start transaction on the full fixture without
    // timing the independent index append or replaying every move batch.
    let ready_only = std::env::var_os("MC_MOVE_SEARCH_READY_ONLY").is_some();
    let messages = 30_000 * scale;
    let other_search = 2_000_000 * scale;
    let cases: &[bool] = if scale == 1 { &[false, true] } else { &[false] };
    for &oversized in cases {
        let seed_dir = tempfile::tempdir().unwrap();
        let base = seed_dir.path().join("context.db");
        ContextDb::create_for_tests(&base).unwrap();
        let mut conn = Connection::open(&base).unwrap();
        let tx = conn.transaction().unwrap();
        seed::seed_summaries_at_size(&tx, messages, messages / 100);
        let text_bytes = seed::seed_messages_at_size(&tx, messages, oversized);
        seed::seed_memory(&tx, scale);
        tx.commit().unwrap();
        // Use ordinary commits to grow several FTS levels. A single insert
        // transaction would leave most historical text in one segment.
        for offset in (0..other_search).step_by(16_000) {
            let tx = conn.transaction().unwrap();
            seed::seed_other_search_chunk(
                &tx,
                (other_search - offset).min(16_000),
                messages,
                offset,
            );
            tx.commit().unwrap();
        }
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")
            .unwrap();
        let (before, written) = structure(&conn);
        drop(conn);
        eprintln!("MOVE_SEARCH_FIXTURE scale={scale} oversized={oversized} messages={messages} other_search={other_search} segments={before:?}");
        if !oversized && !ready_only {
            measure_appends(&base, scale);
        }
        for changes_id in [true, false] {
            let request = request(messages, changes_id);
            for sample in 1..=if oversized { 1 } else { samples } {
                let dir = tempfile::tempdir().unwrap();
                let context = dir.path().join("context.db");
                std::fs::copy(&base, &context).unwrap();
                let db = ContextDb::open_for_move(&context).unwrap();
                db.with_connection(|conn| {
                    conn.trace_v2(TraceEventCodes::SQLITE_TRACE_STMT, Some(count_statements))
                        .unwrap();
                });
                let store = Store::open(&dir.path().join("sessions.db")).unwrap();
                let label = format!(
                    "scale={scale} oversized={oversized} changed_id={changes_id} sample={sample}"
                );
                PROFILE.with_borrow_mut(|profile| {
                    *profile = Some(Profile {
                        text_bytes: text_bytes.clone(),
                        pending: Work::default(),
                        samples: Vec::new(),
                        written,
                        statements: 0,
                    })
                });
                let started = Instant::now();
                #[cfg(feature = "context-db-timing")]
                let transactions = crate::context_db::timing::transactions();
                if ready_only {
                    exit_after_phase("stage/ready");
                }
                let moved = move_in(
                    db,
                    &store,
                    &crate::pass::Settings::default().into(),
                    &request,
                );
                let wall = started.elapsed();
                if ready_only {
                    let stopped = moved.unwrap_err();
                    assert!(stopped.starts_with(MOVE_INCOMPLETE), "{stopped}");
                    assert!(
                        stopped.contains("simulated process exit after commit"),
                        "{stopped}"
                    );
                } else {
                    let moved = moved.unwrap();
                    assert!(!moved.source_advanced && moved.late_source_rows.is_empty());
                }
                let profile = PROFILE.with_borrow_mut(Option::take).unwrap();
                let after = structure(&Connection::open(context).unwrap()).0;
                eprintln!(
                    "MOVE_SEARCH_RUN {label} wall_ms={:.3} segments={before:?}->{after:?}",
                    wall.as_secs_f64() * 1000.0
                );
                report(&label, &profile.samples);
                #[cfg(feature = "context-db-timing")]
                for transaction in transactions
                    .take()
                    .iter()
                    .filter(|tx| tx.phase == "stage/ready")
                {
                    eprintln!("MOVE_READY_ROWS {label} rows={}", transaction.rows);
                }
            }
        }
    }
}

fn report(label: &str, samples: &[Sample]) {
    let mut phases = BTreeMap::new();
    let mut crossing_examples = BTreeMap::new();
    for sample in samples {
        let (count, longest) = phases.entry(&sample.phase).or_insert((0, sample));
        *count += 1;
        if sample.held > longest.held {
            *longest = sample;
        }
        if sample.phase == FTS {
            crossing_examples.entry(sample.crossings).or_insert(sample);
        }
    }
    for (phase, (count, sample)) in phases {
        print_sample(
            label,
            "MOVE_SEARCH_HOLD",
            &format!("phase={phase} count={count}"),
            sample,
        );
    }
    for (crossings, sample) in crossing_examples.into_iter().take(24) {
        print_sample(
            label,
            "MOVE_SEARCH_CROSSING",
            &format!("crossings={crossings}"),
            sample,
        );
    }
}

fn print_sample(label: &str, kind: &str, details: &str, sample: &Sample) {
    let Work { bytes, rows, units } = sample.work;
    eprintln!("{kind} {label} {details} hold_ms={:.3} statements={} bytes={bytes} rows={rows} units={units} leaves={} crossings={}", sample.held.as_secs_f64()*1000.0, sample.statements, sample.leaves, sample.crossings);
}

fn append_trace(event: TraceEvent<'_>) {
    if let TraceEvent::Profile(sql, _) = event {
        APPENDS.with_borrow_mut(|(start, samples)| match sql.sql().trim() {
            "BEGIN IMMEDIATE" => *start = Some(Instant::now()),
            "COMMIT" => samples.push(start.take().unwrap().elapsed()),
            _ => {}
        });
    }
}

fn measure_appends(base: &std::path::Path, scale: i64) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("context.db");
    std::fs::copy(base, &path).unwrap();
    let mut conn = Connection::open(path).unwrap();
    for (large, bytes) in [(false, 512), (true, 50_000)] {
        let session = if large {
            "large-append"
        } else {
            "ordinary-append"
        };
        let entries = (1..=200)
            .map(|i| {
                let phrase = format!("A note on the application code and its tests, case {i}. ");
                let mut text = phrase.repeat(bytes / phrase.len() + 1);
                text.truncate(bytes);
                Entry::new(
                    i,
                    format!("m{i}"),
                    Role::User,
                    i,
                    vec![Part::new("text", PartBody::Text { text: text.into() })],
                )
            })
            .collect::<Vec<_>>();
        conn.trace_v2(TraceEventCodes::SQLITE_TRACE_PROFILE, Some(append_trace))
            .unwrap();
        crate::search::messages::index(&mut conn, "opencode2", session, &entries).unwrap();
        conn.trace_v2(TraceEventCodes::empty(), None::<fn(TraceEvent<'_>)>)
            .unwrap();
        let holds = APPENDS.with_borrow_mut(|(_, samples)| std::mem::take(samples));
        // The text cap fits five 50,000-byte entries per write. The ordinary
        // append still fits in one transaction.
        assert_eq!(holds.len(), if large { 40 } else { 1 });
        let stored: i64 = conn
            .query_row(
                "SELECT sum(length(CAST(c4 AS blob))) FROM message_history_fts_content WHERE c0=?1",
                [session],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            crate::search::messages::watermark(&conn, session).unwrap(),
            200
        );
        let longest = holds.iter().max().unwrap();
        eprintln!("MOVE_SEARCH_APPEND scale={scale} large={large} rows=200 text_bytes={stored} transactions={} hold_ms={:.3}", holds.len(), longest.as_secs_f64()*1000.0);
    }
}
