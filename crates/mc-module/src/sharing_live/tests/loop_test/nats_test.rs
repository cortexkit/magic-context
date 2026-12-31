use async_nats::ConnectOptions;
use cortexkit_bus_naming::federation::BoxId;
use mc_share_nats::{
    test_support::{self, Server},
    Dial,
};
use tokio::runtime::Handle;

use super::*;
use crate::memory_writes::person::{edit, purge_approved, Edit, OwnerRef, ReviewedDelete, Target};
use crate::replica::sharing::State;
use crate::sharing_live::login::{HubLogin, NatsLogin};

struct FixtureLogin {
    id: BoxId,
    port: u16,
    options: ConnectOptions,
    refused: AtomicBool,
    changes: watch::Sender<u64>,
}

impl FixtureLogin {
    fn new(server: &Server, index: usize) -> Arc<Self> {
        Arc::new(Self {
            id: test_support::box_id(index),
            port: server.port,
            options: server.module_options(index),
            refused: AtomicBool::new(false),
            changes: watch::channel(0).0,
        })
    }

    fn refuse(&self, refused: bool) {
        self.refused.store(refused, SeqCst);
        self.changes.send_modify(|turn| *turn += 1);
    }

    fn source(self: &Arc<Self>) -> NatsLogin {
        NatsLogin {
            login: self.clone(),
            runtime: Handle::current(),
        }
    }
}

impl HubLogin for FixtureLogin {
    fn box_id(&self) -> Result<BoxId, Refusal> {
        Ok(self.id.clone())
    }

    fn check(&self) -> Result<(), Refusal> {
        if self.refused.load(SeqCst) {
            Err(Refusal::NotGranted)
        } else {
            Ok(())
        }
    }

    fn changes(&self) -> watch::Receiver<u64> {
        self.changes.subscribe()
    }

    fn dial(&self, _: &Handle) -> Result<(Dial, String), Refusal> {
        Ok((
            Dial {
                address: test_support::address(self.port),
                options: self.options.clone(),
            },
            "one".into(),
        ))
    }
}

async fn within_two_seconds(reason: &str, mut complete: impl FnMut() -> bool) {
    tokio::time::timeout(seconds(2), async {
        while !complete() {
            tokio::time::sleep(millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{reason} did not arrive within two seconds"));
}

async fn ready(node: &Node, count: i64, role: &str) {
    let rows = || node.count("SELECT count(*) FROM memories");
    let credited = || {
        node.count("SELECT count(*) FROM shared_rows WHERE credit_file IS NOT NULL OR credit_number IS NOT NULL")
    };
    let result = tokio::time::timeout(test_support::PROBE, async {
        while rows() != count || credited() != count || !node.trace.idle.load(SeqCst) {
            tokio::time::sleep(millis(5)).await;
        }
    })
    .await;
    assert!(
        result.is_ok(),
        "{role} did not reach idle with {count} rows: {} displayed, {} credited, {} steps",
        rows(),
        credited(),
        node.trace.steps.load(SeqCst)
    );
}

#[tokio::test]
async fn two_sharing_tasks_exchange_edits_and_recover_an_idle_hub_restore() {
    let Some(binary) = test_support::executable() else {
        return;
    };
    LocalSet::new().run_until(async {
        let mut server = Server::new(binary, None).await;
        server.provision(None, None).await;
        server.stop();
        server.save();
        server.start().await;

        let first = FixtureLogin::new(&server, 1);
        let second = FixtureLogin::new(&server, 2);
        let (a, a_live) = Node::new(&first.id.to_string(), vec![1]);
        let (b, b_live) = Node::new(&second.id.to_string(), vec![1]);
        let a_state = a_live.sharing.clone();
        a.insert("fact");
        a.insert("erase");
        let a_task = task::spawn_local(a_live.run(first.source(), TestClock::new()));
        ready(&a, 2, "writer loading the initial file").await;
        let b_task = task::spawn_local(b_live.run(second.source(), TestClock(Instant::now(), SimTime::seed(45))));
        ready(&b, 2, "reader loading the initial file").await;

        a.db.with_connection(|conn| {
            let target = conn.query_row("SELECT id, revision FROM memories WHERE global_id = 'fact'", [], |row| {
                Ok(Target { id: row.get(0)?, revision: row.get(1)? })
            }).unwrap();
            let owner = OwnerRef { level: "project".into(), owner_id: "p".into() };
            edit(conn, &owner, target, &Edit { content: Some("the person's edit".into()), ..Edit::default() }).unwrap();
        });
        a.db.wake_replica();
        within_two_seconds("person's edit", || b.count("SELECT count(*) FROM memories WHERE content = 'the person''s edit'") == 1).await;

        b.db.with_connection(|conn| {
            let tx = conn.transaction().unwrap();
            mc_db::replica_writer::name_writer(&tx, "dreamer", Some(10), &[("dreamer.p".into(), 9)]).unwrap();
            tx.execute("UPDATE memories SET importance = 65 WHERE global_id = 'fact'", []).unwrap();
            mc_db::replica_writer::unname_writer(&tx).unwrap();
            tx.commit().unwrap();
        });
        b.db.wake_replica();
        within_two_seconds("nightly change", || a.count("SELECT count(*) FROM memories WHERE global_id = 'fact' AND importance = 65") == 1).await;

        a.db.with_connection(|conn| {
            let tx = conn.transaction().unwrap();
            let id: i64 = tx.query_row("SELECT id FROM memories WHERE global_id = 'erase'", [], |row| row.get(0)).unwrap();
            purge_approved(&tx, ReviewedDelete::from_approved_review("p", &[id])).unwrap();
            tx.commit().unwrap();
        });
        a.db.wake_replica();
        within_two_seconds("permanent delete", || b.count("SELECT count(*) FROM memories") == 1).await;

        first.refuse(true);
        within_two_seconds("cached login refusal", || a_state.get() == State::Unreachable).await;
        a.insert("from-a-refused-login");
        first.refuse(false);
        within_two_seconds("login restored", || a_state.get() == State::On && b.count("SELECT count(*) FROM memories") == 2).await;
        within_two_seconds("both stores caught up", || [&a, &b].into_iter().all(|node| {
            node.trace.idle.load(SeqCst) &&
            node.count("SELECT count(*) FROM shared_rows WHERE shared_rank IS NOT NULL AND credit_number IS NULL AND credit_file IS NULL") == 0
        })).await;

        // Put both streams back to an empty state. No edit or login change
        // wakes the replicas; allow their ordinary hourly check to fall due
        // without waiting an actual hour or accelerating network deadlines.
        server.stop();
        server.replace_data(true);
        server.start().await;
        tokio::time::pause();
        advance(HOUR + seconds(1)).await;
        tokio::time::resume();
        tokio::time::timeout(seconds(15), async {
            let mut observer = server.hub(3);
            let id = test_support::connect(&mut observer).await;
            loop {
                if let Ok(Some(head)) = observer.session(id).head().await {
                    // A nonempty restored head witnesses both visible rows
                    // and the retained rank of the deleted row.
                    let vault = VaultSeal::new(a.vault.clone());
                    vault.refresh(a.vault.as_ref()).await;
                    if mc_share::wire::open_head(&vault, &head.bytes).await.is_ok_and(|(_, head)| head.rows >= 3) {
                        break;
                    }
                }
                tokio::time::sleep(millis(10)).await;
            }
            observer.close().await;
        }).await.expect("the idle replicas restored the hub's missing rows");
        assert_eq!(a.count("SELECT count(*) FROM memories WHERE importance = 65 AND content = 'the person''s edit'"), 1);
        assert_eq!(b.count("SELECT count(*) FROM memories WHERE importance = 65 AND content = 'the person''s edit'"), 1);
        assert_eq!(a.count("SELECT count(*) FROM memories WHERE global_id = 'erase'"), 0);
        assert_eq!(b.count("SELECT count(*) FROM memories WHERE global_id = 'erase'"), 0);
        assert_eq!(a.count("SELECT count(*) FROM memories"), b.count("SELECT count(*) FROM memories"));
        a.stop.send_replace(true);
        b.stop.send_replace(true);
        a_task.await.unwrap();
        b_task.await.unwrap();
    }).await;
}

#[tokio::test]
#[ignore = "measures the real JetStream change-over with 10,000 rows"]
async fn two_legacy_stores_change_over_on_scoped_jetstream() {
    measure_change_over(2, 5_000).await;
}

#[tokio::test]
#[ignore = "measures three scoped computers through a 63,000-row change-over"]
async fn three_legacy_stores_change_over_on_scoped_jetstream() {
    measure_change_over(3, 21_000).await;
}

async fn measure_change_over(computers: usize, rows_per_computer: i64) {
    use crate::replica::{
        nats::{JetStream, NatsHub, STREAM},
        test_support::{TestSealer, KEY},
        Replica,
    };
    use async_nats::jetstream::{self, stream};
    use cortexkit_bus_naming::federation::{
        module_deliver_prefix, HUB_API_PREFIX, HUB_MEMORY_SUBJECT,
    };
    use mc_db::shared_store::change_over::{begin, convert_with_policy, finish, OldStream};

    let Some(binary) = test_support::executable() else {
        return;
    };
    LocalSet::new().run_until(async {
        let server = Server::new(binary, None).await;
        let admin = server.admin().await;
        let proxy = test_support::proxy::Proxy::new(server.port).await;
        let old_stream = stream::Config {
            name: STREAM.into(),
            subjects: vec![HUB_MEMORY_SUBJECT.into()],
            allow_direct: true,
            ..Default::default()
        };
        admin.create_stream(old_stream.clone()).await.unwrap();
        let mut nodes = Vec::new();
        for index in 1..=computers {
            let mut login = FixtureLogin::new(&server, index);
            Arc::get_mut(&mut login).unwrap().port = proxy.port;
            let (node, live) = Node::with_capture(&login.id.to_string(), vec![1], false);
            node.db.with_connection(|conn| conn.execute_batch(&format!(
                "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i < {rows_per_computer})
                 INSERT INTO memories(level,owner_id,category,origin_category,content,normalized_hash,
                      importance,first_seen_at,last_seen_at,created_at,updated_at,status)
                 SELECT 'project','p','swe:architecture','ARCHITECTURE',printf('Computer {index}, row %d',i),
                      printf('hash-{index}-%d',i),10,1,1,1,1,'active' FROM n;"
            )).unwrap());
            let id = test_support::box_id(index);
            let client = server.module_options(index)
                .custom_inbox_prefix(module_deliver_prefix(&id, "magic-context").unwrap())
                .connect(test_support::address(proxy.port)).await.unwrap();
            let transport = Arc::new(NatsHub::new(Arc::new(JetStream::new(jetstream::with_prefix(client, HUB_API_PREFIX)))));
            let replica = Replica::new(node.db.clone(), transport.clone(), TestSealer::new(KEY, 1), id.to_string());
            nodes.push((node, live, login, transport, replica));
        }

        let start = Instant::now();
        tokio::time::timeout(seconds(180), async {
            loop {
                let mut activity = 0;
                for (_, live, _, _, replica) in &nodes {
                    activity += replica.round(&live.gate, Some("one")).await.unwrap().expect("test hub is admitted");
                }
                if activity == 0 { break; }
            }
        }).await.unwrap_or_else(|_| {
            let progress: Vec<_> = nodes.iter().map(|(node, _, _, _, replica)| (
                replica.position().unwrap(),
                node.count("SELECT count(*) FROM replica_outbox"),
            )).collect();
            panic!("legacy stores did not catch up; (position, outbox records) per computer: {progress:?}");
        });
        let legacy = admin.get_stream(STREAM).await.unwrap();
        let tail = legacy.cached_info().state.last_sequence;
        let rows = rows_per_computer * computers as i64;
        for (node, _, _, _, replica) in &nodes {
            assert_eq!(replica.position().unwrap(), tail);
            assert_eq!(node.count("SELECT count(*) FROM memories"), rows);
        }
        let before = proxy.traffic();
        let writer = Contention::start(&nodes[0].0.db.path);
        let cut = Instant::now();
        admin.update_stream(stream::Config { sealed: true, ..old_stream }).await.unwrap();
        server.provision(None, None).await;
        let mut running = Vec::new();
        for (node, live, login, transport, replica) in nodes {
            transport.close().await;
            drop(replica);
            let evidence = OldStream { last_seq: tail, gap: false };
            retry_database(|| begin(&node.db, evidence)).await;
            loop {
                let progress = retry_database(|| convert_with_policy(&node.db, 200, Some(&|_, _| Ok(true)))).await;
                tokio::time::sleep(progress.pause).await;
                if progress.finished && retry_database(|| finish(&node.db)).await == Some(evidence) { break; }
            }
            let seed = running.len() as u64 + 15;
            let task = task::spawn_local(live.run(login.source(), TestClock(Instant::now(), SimTime::seed(seed))));
            running.push((node, task));
        }

        tokio::time::timeout(seconds(180), async {
            loop {
                if running.iter().all(|(node, _)| node.trace.idle.load(SeqCst)
                    && node.count("SELECT count(*) FROM shared_rows WHERE credit_file IS NOT NULL OR credit_number IS NOT NULL") == rows) { break; }
                tokio::time::sleep(millis(5)).await;
            }
        }).await.unwrap_or_else(|_| {
            let progress: Vec<_> = running.iter().map(|(node, _)| (
                node.count("SELECT count(*) FROM shared_rows"),
                node.count("SELECT count(*) FROM shared_rows WHERE credit_file IS NOT NULL OR credit_number IS NOT NULL"),
                node.trace.steps.load(SeqCst),
                node.trace.idle.load(SeqCst),
            )).collect();
            panic!("mailbox stores did not credit {rows} rows; (versions, credited, steps, idle) per computer: {progress:?}");
        });
        let after = proxy.traffic();
        let (wait, writes) = writer.finish();
        eprintln!("{computers} scoped stores with {rows_per_computer} original rows each: legacy {:?}; seal to convergence {:?}; module publishes and API requests {}, outgoing bytes {}, incoming bytes {}, writer longest wait {wait:?} over {writes} writes", cut - start, cut.elapsed(), after.0 - before.0, after.1 - before.1, after.2 - before.2);
        assert!(writes > 0);
        let versions = mc_db::shared_changes::test_support::shared_versions;
        let expected = versions(&running[0].0.db);
        for (node, task) in running {
            assert_eq!(versions(&node.db), expected);
            node.stop.send_replace(true);
            task.await.unwrap();
        }
    }).await;
}

async fn retry_database<T>(mut call: impl FnMut() -> rusqlite::Result<T>) -> T {
    let deadline = Instant::now() + seconds(10);
    loop {
        match call() {
            Err(error)
                if error.sqlite_error_code() == Some(rusqlite::ErrorCode::DatabaseBusy)
                    && Instant::now() < deadline =>
            {
                tokio::time::sleep(millis(5)).await
            }
            result => return result.unwrap(),
        }
    }
}

struct Contention {
    stop: Arc<AtomicBool>,
    writer: Option<std::thread::JoinHandle<(Duration, usize)>>,
}

impl Contention {
    fn start(path: &std::path::Path) -> Self {
        let path = path.to_owned();
        let stop = Arc::new(AtomicBool::new(false));
        let closing = stop.clone();
        let writer = std::thread::spawn(move || {
            let mut conn = rusqlite::Connection::open(path).unwrap();
            conn.busy_timeout(seconds(10)).unwrap();
            conn.execute_batch(
                "CREATE TABLE write_probe (n INTEGER); INSERT INTO write_probe VALUES (0);",
            )
            .unwrap();
            let mut longest = Duration::ZERO;
            let mut writes = 0;
            while !closing.load(SeqCst) {
                let at = std::time::Instant::now();
                let tx = conn
                    .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                    .unwrap();
                longest = longest.max(at.elapsed());
                tx.execute("UPDATE write_probe SET n = n + 1", []).unwrap();
                tx.commit().unwrap();
                writes += 1;
                std::thread::sleep(millis(1));
            }
            (longest, writes)
        });
        Self {
            stop,
            writer: Some(writer),
        }
    }

    fn finish(mut self) -> (Duration, usize) {
        self.stop.store(true, SeqCst);
        self.writer.take().unwrap().join().unwrap()
    }
}

impl Drop for Contention {
    fn drop(&mut self) {
        self.stop.store(true, SeqCst);
        if let Some(writer) = self.writer.take() {
            let _ = writer.join();
        }
    }
}
