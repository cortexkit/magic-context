use std::{
    hint::black_box,
    sync::{
        atomic::{AtomicBool, Ordering},
        Barrier,
    },
    thread,
    time::{Duration, Instant},
};

use mc_share::{
    hub::{Hub, Published, Session},
    store::ReadEntry,
    test_support::{FakeHub, Keys, SimTime},
    wire::{self, FileRef, Head, Position},
    Activity, Engine,
};

use super::*;

const ROWS: u64 = 63_000;
const LOGGED: u64 = 40_000;
const FILE: &str = "benchmark-file";

#[tokio::test]
#[ignore = "manual steady-state engine measurement"]
async fn measure_pending_with_five_thousand_ineligible_versions() {
    use mc_share::Content;
    use std::sync::atomic::AtomicUsize;

    let dir = tempfile::tempdir().unwrap();
    let looked_up = Arc::new(AtomicUsize::new(0));
    let calls = looked_up.clone();
    let mut store = fresh(&database(&dir)).with_project_eligibility(move |_, _| {
        calls.fetch_add(1, Ordering::Relaxed);
        Ok(false)
    });
    store.db.with_connection(|conn| {
        let tx = conn.transaction().unwrap();
        crate::shared_changes::install(&tx).unwrap();
        let mut change = 0;
        for i in 0..5_000 {
            let id = format!("r.{i:032x}");
            let version = Version::new(
                id.clone(),
                Rank::default(),
                Content::Body {
                    fields: [
                        ("row_kind".into(), serde_json::json!("memory")),
                        ("level".into(), serde_json::json!("project")),
                        (
                            "owner_id".into(),
                            serde_json::json!("project-outside-fleet"),
                        ),
                        (
                            "content".into(),
                            serde_json::json!("A note that stays on the computer."),
                        ),
                    ]
                    .into_iter()
                    .collect(),
                },
            )
            .unwrap();
            let old = Row::default();
            let mut row = Row::default();
            row.local(version, true);
            change = write_row(&tx, &id, &old, &mut row, change).unwrap();
        }
        records::save_change(&tx, change).unwrap();
        tx.commit().unwrap();
    });

    let mut hub = FakeHub::new(1, 8 << 20, 128 << 20);
    let keys = Keys::new([1]);
    let head = Head {
        line: "bench-line".into(),
        created: 1,
        at: 0,
        at_id: None,
        chain: vec![],
        parts: 0,
        rows: 0,
        previous: None,
        settled: vec![],
        written_at: 0,
        old_stream: None,
        extra: Default::default(),
    };
    {
        // The empty checkpoint prevents timing a full-set bootstrap instead
        // of a normal step that checks whether there's anything to publish.
        let session = hub.connect().await.unwrap();
        let mut session = hub.session(session);
        let head = wire::encode_head(&keys, 1, FILE, &head).await.unwrap();
        assert!(matches!(
            session.replace_head(None, &head).await.unwrap(),
            Published::Accepted(_)
        ));
    }
    let mut engine = Engine::new("benchmark".into());
    let mut clock = SimTime::seed(1);
    let cold = Instant::now();
    for _ in 0..20 {
        if engine.step(&mut hub, &mut store, &keys, &mut clock).await == Activity::Idle {
            break;
        }
    }
    let cold = cold.elapsed();
    assert_eq!(looked_up.load(Ordering::Relaxed), 5_000);
    assert_eq!(store.ineligible.borrow().len(), 5_000);

    let mut warm = Vec::new();
    for _ in 0..11 {
        let start = Instant::now();
        assert_eq!(
            engine.step(&mut hub, &mut store, &keys, &mut clock).await,
            Activity::Idle
        );
        warm.push(start.elapsed());
    }
    warm.sort();
    assert_eq!(looked_up.load(Ordering::Relaxed), 5_000);
    let start = Instant::now();
    assert!(!store.has_pending().unwrap());
    let pending = start.elapsed();
    println!(
        "5,000 blocked ranks: cold {cold:?}, warm step median {:?}; max {:?}; cached has_pending {pending:?}",
        warm[5], warm[10]
    );
}

#[test]
#[ignore = "manual real-table write lock and capture measurement"]
fn measure_shared_memory_projection() {
    use crate::{memory_writes::now_ms, shared_changes};
    use mc_share::{Change, Entropy};
    use serde_json::json;

    let dir = tempfile::tempdir().unwrap();
    let mut store = fresh(&database(&dir))
        .with_project_eligibility(|_, _| Ok(true))
        .with_write_checkpoint(|_| Ok(()))
        .with_winner_hook(super::super::TableProjection::new("measure".into()));
    store.db.with_connection(|conn| {
        conn.execute_batch("INSERT INTO replica_applying(applying) VALUES (1);
         WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i < 63000)
         INSERT INTO memories(id,global_id,level,owner_id,category,origin_category,content,normalized_hash,
           first_seen_at,last_seen_at,created_at,updated_at,status)
          SELECT i, 'r.' || printf('%032x', i), 'project', 'p', 'architecture','ARCHITECTURE',
          'Project rule ' || i || ': ' || substr(hex(randomblob(700)),1,1400), 'h' || i, 1,1,1,1,'active' FROM n;
         DELETE FROM replica_applying;").unwrap();
        let mut time_capture = |enable| {
            let tx = conn.transaction().unwrap();
            if enable { shared_changes::install(&tx).unwrap(); }
            let start = Instant::now();
            assert_eq!(tx.execute("UPDATE memories SET importance = 65 WHERE id <= 10000", []).unwrap(), 10_000);
            let work = start.elapsed();
            tx.rollback().unwrap();
            work
        };
        let (mut legacy, mut both) = (Vec::new(), Vec::new());
        for _ in 0..5 {
            legacy.push(time_capture(false));
            both.push(time_capture(true));
        }
        legacy.sort();
        both.sort();
        println!("10k capture median: legacy {:?}; legacy and shared {:?}; ratio {:.2}", legacy[2], both[2], both[2].as_secs_f64() / legacy[2].as_secs_f64());
        let tx = conn.transaction().unwrap();
        shared_changes::install(&tx).unwrap();
        tx.execute("UPDATE memories SET importance = 62 WHERE id <= 200", []).unwrap();
        tx.commit().unwrap();
    });
    let settle = |store: &SqliteStore, count| {
        let mut batches = Vec::new();
        let mut left = count;
        while left > 0 {
            let rows = store.settle_local(left).unwrap();
            assert_ne!(rows, 0);
            left -= rows;
            batches.push(rows);
        }
        batches
    };
    store.maximum_write.set(Some(WriteSample::default()));
    let sizes = settle(&store, 200);
    println!(
        "settling 200: {}; rows per batch {sizes:?}",
        max_write(&store)
    );
    let versions = store
        .pending(200)
        .unwrap()
        .into_iter()
        .map(|version| {
            let mc_share::Content::Body { mut fields } = version.content().clone() else {
                unreachable!()
            };
            fields.insert("importance".into(), json!(75));
            let rank = version
                .rank()
                .advance(
                    Change::Agent,
                    now_ms(),
                    Entropy {
                        actor: 8,
                        last: 9,
                        tie: 10,
                    },
                )
                .unwrap();
            version.edit_body(rank, fields).unwrap()
        })
        .collect();
    store.maximum_write.set(Some(WriteSample::default()));
    store
        .apply(Update::Merge {
            source: None,
            versions,
            carried: vec![],
        })
        .unwrap();
    println!(
        "applying 200 winners: {}; rows per batch {:?}",
        max_write(&store),
        store.incoming_sizes.borrow()
    );
    store.db.with_connection(|conn| {
        let tx = conn.transaction().unwrap();
        crate::replica_writer::name_writer(&tx, "dreamer", Some(10), &[("dreamer.p".into(), 22)])
            .unwrap();
        tx.execute("UPDATE memories SET importance = 90 WHERE id <= 2000", [])
            .unwrap();
        crate::replica_writer::unname_writer(&tx).unwrap();
        tx.commit().unwrap();
    });
    let start = Instant::now();
    store.maximum_write.set(Some(WriteSample::default()));
    let sizes = settle(&store, 2000);
    println!(
        "first settlement after 2k nightly edits: {:?}; max lock {}; rows per batch {sizes:?}",
        start.elapsed(),
        max_write(&store)
    );
}

fn max_write(store: &SqliteStore) -> String {
    let sample = store.maximum_write.get().unwrap();
    format!(
        "{:?} ({:?} doing work, {:?} committing)",
        sample.total,
        sample.work,
        sample.total - sample.work
    )
}

fn retry(store: &mut SqliteStore, update: Update) -> usize {
    for tries in 0..1000 {
        if store.apply(update.clone()).is_ok() {
            return tries;
        }
        thread::sleep(Duration::from_micros(100));
    }
    panic!("writer did not acquire the database");
}

fn bench_version(number: u64) -> Version {
    let mut random = (number + 1).wrapping_mul(0x9e3779b97f4a7c15);
    let mut text = String::new();
    for _ in 0..300 {
        random ^= random << 13;
        random ^= random >> 7;
        random ^= random << 17;
        text.push(char::from(33 + (random % 90) as u8));
    }
    text.push_str(
        &"A memory records the durable rule, why it is needed, and the project it applies to. "
            .repeat(16),
    );
    text.truncate(1500);
    Version::new(
        format!("r.{number:032x}"),
        Rank {
            tie: number,
            ..Rank::default()
        },
        mc_share::Content::Body {
            fields: serde_json::from_value(serde_json::json!({"text": text})).unwrap(),
        },
    )
    .unwrap()
}

fn contending_writer(path: &Path, worker: u64, barrier: &Barrier, stop: &AtomicBool) -> usize {
    let mut connection = Connection::open(path).unwrap();
    connection.busy_timeout(Duration::from_secs(2)).unwrap();
    connection
        .execute_batch("PRAGMA synchronous=NORMAL")
        .unwrap();
    let mut writes = 0;
    barrier.wait();
    while !stop.load(Ordering::Relaxed) {
        let tx = connection
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .unwrap();
        tx.execute(
            "INSERT INTO attribution_facts(fact_id,body,recorded_at_ms) VALUES (?1, '{}', ?2)
             ON CONFLICT(fact_id) DO UPDATE SET recorded_at_ms = excluded.recorded_at_ms",
            params![format!("writer-{worker}-{}", writes % 32), limit(writes)],
        )
        .unwrap();
        tx.commit().unwrap();
        writes += 1;
        thread::sleep(Duration::from_millis(1));
    }
    writes
}

fn rss_kib() -> usize {
    fs::read_to_string("/proc/self/status")
        .unwrap()
        .lines()
        .find_map(|line| {
            line.strip_prefix("VmRSS:")?
                .split_whitespace()
                .next()?
                .parse()
                .ok()
        })
        .unwrap()
}

fn plan(conn: &Connection, label: &str, sql: &str, parameters: impl rusqlite::Params) {
    let mut statement = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
    let steps = statement
        .query_map(parameters, |r| r.get::<_, String>(3))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    eprintln!("plan {label}: {}", steps.join("; "));
}

fn plans(store: &SqliteStore) {
    store.db.with_connection(|conn| {
        plan(conn, "state", STATE, []);
        plan(conn, "pending exists", &format!("SELECT EXISTS(SELECT 1 FROM {PENDING_INDEX} WHERE {PENDING})"), []);
        plan(conn, "pending page", &format!("SELECT shared_body FROM {PENDING_INDEX} WHERE {PENDING} ORDER BY id LIMIT 64"), []);
        plan(conn, "carried send", &format!("SELECT {CARRIED_COLUMNS} FROM shared_carried WHERE {OPAQUE_PENDING} ORDER BY digest LIMIT 1"), []);
        plan(conn, "opened in file", OPENED_FILE, [FILE]);
        plan(conn, "log suffix (kind=1: summaries)", log::AGGREGATE, params![1, ordered(20_224), ordered(u64::MAX)]);
        plan(conn, "log retained prefix (kind=1 then kind=0)", log::REVERSE, params![1, ordered(0), ordered(20_000)]);
        plan(conn, "row id page", "SELECT id FROM shared_rows WHERE id > '' ORDER BY id LIMIT 200", []);
        plan(conn, "snapshot", "SELECT id, shared_body FROM shared_rows WHERE shared_rank IS NOT NULL AND id > '' ORDER BY id", []);
        plan(conn, "reconcile", "UPDATE shared_rows SET credit_file = NULL, credit_number = NULL WHERE id = 'a' AND credit_file <> 'file'", []);
        let (leaves, summaries): (i64, i64) = conn.query_row("SELECT sum(kind=0), sum(kind=1) FROM shared_mailbox_log", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        eprintln!("persistent log: {leaves} messages, {summaries} summaries");
    });
}

struct Load(Arc<AtomicBool>, Vec<thread::JoinHandle<usize>>);

impl Load {
    fn start(path: &Path) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let barrier = Arc::new(Barrier::new(3));
        let writers = (0..2)
            .map(|worker| {
                let (path, barrier, stop) =
                    (path.to_owned(), Arc::clone(&barrier), Arc::clone(&stop));
                thread::spawn(move || contending_writer(&path, worker, &barrier, &stop))
            })
            .collect();
        barrier.wait();
        Self(stop, writers)
    }
}

impl Drop for Load {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
        let counts: Vec<_> = self
            .1
            .drain(..)
            .map(|worker| worker.join().unwrap())
            .collect();
        eprintln!("small writes by the two other connections: {counts:?}");
    }
}

#[tokio::test]
#[ignore = "manual file-backed cost measurement"]
async fn measure_sqlite_shared_store() {
    let dir = tempfile::tempdir().unwrap();
    let path = database(&dir);
    let mut store = fresh(&path);
    let keys = Keys::new([1]);
    let mut hub = FakeHub::new(1, 32 * 1024 * 1024, 128 * 1024 * 1024);
    let covered = LOGGED / 2;
    let position = |number| Position {
        number,
        id: Some(format!("msg-{number}")),
    };
    let head = Head {
        line: "bench-line".into(),
        created: 1,
        at: covered,
        at_id: position(covered).id,
        chain: vec![],
        parts: 0,
        rows: 0,
        previous: None,
        settled: vec![],
        written_at: 0,
        old_stream: None,
        extra: Default::default(),
    };
    {
        let session = hub.connect().await.unwrap();
        let mut session = hub.session(session);
        let mail = [3; 300];
        for n in 1..=LOGGED {
            assert_eq!(
                session
                    .publish("bench", &position(n).id.unwrap(), &mail)
                    .await
                    .unwrap(),
                Published::Accepted(n)
            );
        }
        let head = wire::encode_head(&keys, 1, FILE, &head).await.unwrap();
        assert!(matches!(
            session.replace_head(None, &head).await.unwrap(),
            Published::Accepted(_)
        ));
    }
    // Prime the already-read mailbox in one setup transaction, before the
    // timed writes and the contending connections start.
    store.db.with_connection(|conn| {
        let tx = conn.transaction().unwrap();
        for n in 1..=LOGGED {
            log::insert(
                &tx,
                n,
                ReadEntry {
                    bytes: 300,
                    key_epoch: Some(1),
                },
            )
            .unwrap();
        }
        tx.commit().unwrap();
    });
    store
        .apply(Update::State(State {
            line: Some(head.line.clone()),
            created: Some(head.created),
            position: position(LOGGED),
            merged: Some(FileRef {
                file: FILE.into(),
                parts: 0,
            }),
            ..State::default()
        }))
        .unwrap();
    let load = Load::start(&path);
    store.maximum_write.set(Some(WriteSample::default()));
    let mut retries = 0;
    let start = Instant::now();
    for offset in (0..ROWS).step_by(200) {
        retries += retry(
            &mut store,
            Update::Merge {
                source: Some(Credit::File(FILE.into())),
                versions: (offset..offset + 200).map(bench_version).collect(),
                carried: vec![],
            },
        );
    }
    eprintln!(
        "63,000 versions, 200/Merge: {:?}, max write {}, {retries} busy retries",
        start.elapsed(),
        max_write(&store)
    );

    let mut engine = Engine::new("bench".into());
    let mut time = SimTime::seed(10);
    for step in 0..100 {
        let result = engine.step(&mut hub, &mut store, &keys, &mut time).await;
        if result == Activity::Idle {
            break;
        }
        assert!(step < 99, "engine did not reach idle: {result:?}");
    }
    let mut idle = Vec::new();
    let mut idle_store = Vec::new();
    for _ in 0..100 {
        store.timed_reads.set(Some(Duration::ZERO));
        let start = Instant::now();
        assert_eq!(
            engine.step(&mut hub, &mut store, &keys, &mut time).await,
            Activity::Idle
        );
        idle.push(start.elapsed());
        idle_store.push(store.timed_reads.replace(None).unwrap());
    }
    idle.sort_unstable();
    idle_store.sort_unstable();
    eprintln!(
        "idle engine p50/p99/max wall: {:?}/{:?}/{:?}; store reads: {:?}/{:?}/{:?}",
        idle[49], idle[98], idle[99], idle_store[49], idle_store[98], idle_store[99]
    );
    plans(&store);
    drop(hub);

    let file = tempfile::tempdir().unwrap();
    let start = Instant::now();
    let rss_before = rss_kib();
    let mut peak = rss_before;
    let mut cut = store.snapshot().unwrap();
    let mut parts = 0;
    let mut rows = 0;
    let mut bytes = 0;
    let mut sealed = Vec::new();
    while let Some(part) = cut.next_part().unwrap() {
        rows += part.versions.len() as u64;
        let encoded = wire::encode_part(&keys, 1, FILE, parts, &part)
            .await
            .unwrap();
        bytes += encoded.len();
        sealed.push(encoded);
        parts += 1;
        peak = peak.max(rss_kib());
    }
    drop(cut);
    assert_eq!(rows, ROWS);
    eprintln!("full snapshot + seal: {:?}, {parts} parts, {bytes} encoded bytes, process RSS before/peak {rss_before}/{peak} KiB (+{} KiB)", start.elapsed(), peak - rss_before);
    for (index, encoded) in sealed.into_iter().enumerate() {
        fs::write(file.path().join(index.to_string()), encoded).unwrap();
    }

    store.maximum_write.set(Some(WriteSample::default()));
    let mut after = None;
    let mut reconciled = 0;
    let start = Instant::now();
    loop {
        let ids = store.row_ids(after.as_deref(), 200).unwrap();
        if ids.is_empty() {
            break;
        }
        reconciled += ids.len() as u64;
        after = ids.last().cloned();
        retry(
            &mut store,
            Update::Reconcile {
                ids,
                carried: vec![],
                file: "replaced-file".into(),
                at: covered,
                new_line: true,
            },
        );
    }
    assert_eq!(reconciled, ROWS);
    assert!(store.has_pending().unwrap());
    eprintln!(
        "full Reconcile: {:?}, max write {}",
        start.elapsed(),
        max_write(&store)
    );
    drop(load);
    store
        .db
        .with_connection(|conn| conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)"))
        .unwrap();
    eprintln!(
        "SQLite database after WAL checkpoint: {} bytes",
        fs::metadata(path).unwrap().len()
    );

    let dest = tempfile::tempdir().unwrap();
    let dest_path = database(&dest);
    let mut receiver = fresh(&dest_path);
    receiver.maximum_write.set(Some(WriteSample::default()));
    let load = Load::start(&dest_path);
    let start = Instant::now();
    let file_ref = FileRef {
        file: FILE.into(),
        parts,
    };
    for index in 0..parts {
        let raw = fs::read(file.path().join(index.to_string())).unwrap();
        let part = wire::open_part(&keys, &file_ref, index, &raw)
            .await
            .unwrap();
        retry(
            &mut receiver,
            Update::Merge {
                source: Some(Credit::File(FILE.into())),
                versions: part.versions,
                carried: vec![],
            },
        );
    }
    assert_eq!(receiver.snapshot().unwrap().metadata().change, ROWS);
    eprintln!(
        "full file read/decode/Merge: {:?}, max write {}",
        start.elapsed(),
        max_write(&receiver)
    );
    drop(load);
    black_box(receiver);
}
