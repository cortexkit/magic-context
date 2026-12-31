use async_nats::jetstream::{self, stream};
use cortexkit_bus_naming::federation::{
    module_deliver_prefix, HUB_API_PREFIX, HUB_MEMORY_BOX_STREAM, HUB_MEMORY_FILE_STREAM,
    HUB_MEMORY_SUBJECT,
};
use mc_db::shared_store::change_over::{begin, convert_with_policy, finish, OldStream};
use rusqlite::{params, Connection, OpenFlags};
use std::sync::atomic::AtomicU64;

use crate::replica::{
    nats::{HubStream, JetStream, NatsHub, STREAM},
    seal::{SealInput, Sealer},
    test_support::{drain_for_measurement, TestSealer, KEY},
    wire::{self, Body, Envelope, Writer},
    Replica,
};
use crate::sharing_live::{checkpoint::Checkpoint, spawn_owner};

use super::*;

const UNREAD: i64 = 200;
const UNSENT: i64 = 50;
const PRIVACY_CANARY: &str = "fixture-private-not-exportable";
const OLD_STORE: &str = "sealed-fixture";
const PROGRESS_INTERVAL: Duration = Duration::from_secs(5);
const NO_PROGRESS: Duration = Duration::from_secs(60);
const MEASUREMENT_LIMIT: Duration = Duration::from_secs(20 * 60);

fn id(row: i64) -> String {
    format!("fixture.m{row}")
}

fn old_subject() -> String {
    wire::subject("memory", Some("project"), "p").unwrap()
}

/// Publish only the section still needed to witness the old cursors and
/// drain the last computer. The earlier messages were already read long ago.
async fn last_legacy_messages(admin: &jetstream::Context, rows: i64) -> (stream::Config, String) {
    let subject = old_subject();
    let config = stream::Config {
        name: STREAM.into(),
        subjects: vec![HUB_MEMORY_SUBJECT.into()],
        allow_direct: true,
        first_sequence: Some((rows - UNREAD) as u64),
        ..Default::default()
    };
    let created = admin
        .create_stream(config.clone())
        .await
        .unwrap()
        .cached_info()
        .created
        .to_string();
    let seal = TestSealer::new(KEY, 1);
    for row in rows - UNREAD..=rows {
        let global_id = id(row);
        let body = Body {
            kind: "memory".into(),
            global_id: global_id.clone(),
            revision: 1,
            base_revision: 0,
            change: "create".into(),
            writer: Writer {
                box_id: test_support::box_id(0).to_string(),
                store_id: OLD_STORE.into(),
                actor: "agent".into(),
                dreamer_epoch: None,
            },
            snapshot: serde_json::json!({
                "owner_id":"p", "level":"project", "category":"swe:architecture",
                "origin_category":"ARCHITECTURE", "content":format!("Fixture row {row}"),
                "normalized_hash":format!("hash-{row}"), "importance":10,
                "first_seen_at":1, "last_seen_at":1, "created_at":1, "updated_at":1, "status":"active"
            }).as_object().cloned(),
            status_before_archive: None,
            person_edited: None,
        };
        let item = SealInput {
            aad: wire::aad(&global_id, 1, &subject),
            plaintext: zeroize::Zeroizing::new(body.to_bytes()),
        };
        let sealed = seal.seal_batch(&[item]).await.unwrap().remove(0);
        let envelope = Envelope {
            global_id: global_id.clone(),
            revision: 1,
            epoch: sealed.epoch,
            nonce: sealed.nonce,
            ciphertext: sealed.ciphertext,
        };
        let mut headers = async_nats::HeaderMap::new();
        headers.insert(
            async_nats::header::NATS_MESSAGE_ID,
            wire::message_id(&global_id, 1, OLD_STORE),
        );
        let ack = admin
            .publish_with_headers(subject.clone(), headers, envelope.to_bytes().into())
            .await
            .unwrap()
            .await
            .unwrap();
        assert_eq!(ack.sequence, row as u64);
    }
    (config, created)
}

fn seed_legacy(
    node: &Node,
    position: i64,
    created: &str,
    computer: &str,
    edits: bool,
    private: bool,
) {
    node.db.with_connection(|conn| {
        let tx = conn.transaction().unwrap();
        tx.execute("INSERT INTO replica_applying (applying) VALUES (1)", []).unwrap();
        tx.execute(
            "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i < ?1)
             INSERT INTO memories(id,global_id,revision,level,owner_id,category,origin_category,content,normalized_hash,
                    importance,first_seen_at,last_seen_at,created_at,updated_at,status)
             SELECT i,printf('fixture.m%d',i),1,'project','p','swe:architecture','ARCHITECTURE',
                    printf('Fixture row %d',i),printf('hash-%d',i),10,1,1,1,1,'active' FROM n",
            [position],
        ).unwrap();
        tx.execute("INSERT INTO replica_ids(kind,global_id,local_id,revision,seq,level,owner,subject)
                    SELECT 'memory',global_id,id,1,id,'project','p',?1 FROM memories", [old_subject()]).unwrap();
        tx.execute("INSERT INTO replica_applied(global_id,revision,sender)
                    SELECT global_id,1,?1 FROM memories", [OLD_STORE]).unwrap();
        tx.execute("UPDATE replica_state SET stream_seq=?1,stream_message_id=?2,box_id=?3,stream_created=?4,joined_at=1 WHERE id=1",
            params![position, wire::message_id(&id(position), 1, OLD_STORE), computer, created]).unwrap();
        tx.execute("DELETE FROM replica_applying", []).unwrap();
        if edits {
            tx.execute("UPDATE memories SET content=printf('Unsent improvement %d',id),
                        normalized_hash=printf('unsent-%d',id),revision=2 WHERE id<=?1", [UNSENT]).unwrap();
            let pending: i64 = tx.query_row("SELECT count(*) FROM replica_outbox WHERE state='pending'", [], |row| row.get(0)).unwrap();
            assert_eq!(pending, UNSENT);
        }
        if private {
            tx.execute("INSERT INTO context_store_meta(key,value) VALUES (?1,'yes')",
                [format!("{}private-fixture", mc_db::shared_changes::LOCAL_PROJECT_MARK)]).unwrap();
            tx.execute("INSERT INTO memories(global_id,level,owner_id,category,origin_category,content,normalized_hash,
                          importance,first_seen_at,last_seen_at,created_at,updated_at,status)
                        VALUES (?1,'project','private-fixture','swe:architecture','ARCHITECTURE',?1,?1,10,1,1,1,1,'active')",
                [PRIVACY_CANARY]).unwrap();
        }
        tx.commit().unwrap();
    });
}

#[derive(Default)]
struct Work {
    stage: AtomicU64,
    pages: AtomicU64,
    writes: AtomicU64,
    conversion_pauses_ns: AtomicU64,
    checkpoint: Arc<Checkpoint>,
}

struct Computer {
    node: Node,
    proxy: test_support::proxy::Proxy,
    monitor: Connection,
    work: Arc<Work>,
    preparation: task::JoinHandle<(
        std::thread::JoinHandle<()>,
        tokio::sync::oneshot::Receiver<()>,
    )>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Counters {
    phase: &'static str,
    completed_stages: u64,
    position: i64,
    stored: i64,
    credited: i64,
    steps: usize,
    pages: u64,
    writes: u64,
    files: usize,
    frames: usize,
    out: usize,
    incoming: usize,
}

impl Computer {
    fn counters(&self, rows: i64) -> Counters {
        let stage = self.work.stage.load(SeqCst);
        let (position, stored, credited) = self.monitor.query_row(
            "SELECT stream_seq,
                 (SELECT count(*) FROM shared_rows WHERE shared_rank IS NOT NULL),
                 (SELECT count(*) FROM shared_rows WHERE shared_rank IS NOT NULL) -
                 (SELECT count(*) FROM shared_rows WHERE shared_rank IS NOT NULL AND credit_file IS NULL AND credit_number IS NULL)
               FROM replica_state WHERE id=1",
            [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        ).unwrap();
        let (frames, out, incoming) = self.proxy.traffic();
        let files = self.proxy.full_sets();
        let phase = match stage {
            0 => "drain",
            1 => "converting pages",
            _ if credited == rows && self.node.trace.idle.load(SeqCst) => "idle",
            _ if credited == rows => "mail",
            _ if credited > 0 && files == 0 => "merging file",
            _ if files > 0 && credited == 0 => "writing file",
            _ if credited > 0 => "merging file or mail",
            _ => "waiting for first file",
        };
        Counters {
            phase,
            completed_stages: stage,
            position,
            stored,
            credited,
            frames,
            out,
            incoming,
            files,
            steps: self.node.trace.steps.load(SeqCst),
            pages: self.work.pages.load(SeqCst),
            writes: self.work.writes.load(SeqCst),
        }
    }

    fn paused(&self) -> Duration {
        Duration::from_nanos(self.work.conversion_pauses_ns.load(SeqCst))
            + self.work.checkpoint.waited()
    }
}

struct Prepared {
    node: Node,
    live: Live,
    login: Arc<FixtureLogin>,
    proxy: test_support::proxy::Proxy,
}

impl Prepared {
    async fn new(server: &Server, index: usize, rows: i64, created: &str) -> Self {
        let proxy = test_support::proxy::Proxy::new(server.port).await;
        let mut login = FixtureLogin::new(server, index);
        Arc::get_mut(&mut login).unwrap().port = proxy.port;
        let (node, live) = Node::with_capture(&login.id.to_string(), vec![1], false);
        let position = rows - if index == 1 { UNREAD } else { 0 };
        seed_legacy(
            &node,
            position,
            created,
            &login.id.to_string(),
            index == 2,
            index == 1,
        );
        Self {
            node,
            live,
            login,
            proxy,
        }
    }

    fn start(self, rows: i64) -> Computer {
        let Self {
            node,
            mut live,
            login,
            proxy,
        } = self;
        let monitor =
            Connection::open_with_flags(&node.db.path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        let work = Arc::new(Work::default());
        let report = work.clone();
        let db = node.db.clone();
        let preparation = task::spawn_local(async move {
            let client = login
                .options
                .clone()
                .custom_inbox_prefix(module_deliver_prefix(&login.id, "magic-context").unwrap())
                .connect(test_support::address(login.port))
                .await
                .unwrap();
            let wire = Arc::new(JetStream::new(jetstream::with_prefix(
                client,
                HUB_API_PREFIX,
            )));
            let transport = Arc::new(NatsHub::new(wire.clone()));
            let replica = Replica::new(
                db.clone(),
                transport.clone(),
                TestSealer::new(KEY, 1),
                login.id.to_string(),
            );
            let bound = wire.info().await.unwrap();
            assert_eq!(bound.last_seq, rows as u64);
            let position = replica.position().unwrap();
            assert!(position == rows as u64 || position == (rows - UNREAD) as u64);
            while replica.position().unwrap() < bound.last_seq {
                drain_for_measurement(&replica).await.unwrap();
            }
            assert_eq!(replica.position().unwrap(), bound.last_seq);
            assert_eq!(
                wire.info().await.unwrap().last_seq,
                bound.last_seq,
                "the drain did not publish"
            );
            transport.close().await;
            drop(replica);
            report.stage.store(1, SeqCst);
            let old = OldStream {
                last_seq: bound.last_seq,
                gap: false,
            };
            retry_database(|| begin(&db, old)).await;
            loop {
                let progress = retry_database(|| {
                    convert_with_policy(
                        &db,
                        200,
                        Some(&|_, project| Ok(project != "private-fixture")),
                    )
                })
                .await;
                report.pages.fetch_add(1, SeqCst);
                let paused_at = Instant::now();
                tokio::time::sleep(progress.pause).await;
                report
                    .conversion_pauses_ns
                    .fetch_add(paused_at.elapsed().as_nanos() as u64, SeqCst);
                if progress.finished && retry_database(|| finish(&db)).await == Some(old) {
                    break;
                }
            }
            live.store = live
                .store
                .with_project_eligibility(|_, project| Ok(project != "private-fixture"))
                .with_write_checkpoint({
                    let report = report.clone();
                    move |sample| {
                        report.writes.fetch_add(1, SeqCst);
                        report.checkpoint.after_write(sample.work + sample.commit)
                    }
                });
            let while_busy = report.checkpoint.clone();
            live.store = live
                .store
                .with_busy_pause(move |delay| while_busy.pause(delay));
            live.checkpoint = report.checkpoint.clone();
            report.stage.store(2, SeqCst);
            spawn_owner(live, login.source(), Handle::current()).unwrap()
        });
        Computer {
            node,
            proxy,
            monitor,
            work,
            preparation,
        }
    }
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

type PhaseTimes = std::collections::BTreeMap<&'static str, Duration>;

async fn observe(
    computers: &[Computer],
    rows: i64,
    start: Instant,
) -> (Vec<Counters>, Vec<PhaseTimes>) {
    let mut previous = vec![Counters::default(); computers.len()];
    let mut phases = vec![PhaseTimes::new(); computers.len()];
    let mut last_sample = start;
    let mut last_movement = start;
    let mut last_log = start - PROGRESS_INTERVAL;
    loop {
        let current: Vec<_> = computers
            .iter()
            .map(|computer| computer.counters(rows))
            .collect();
        let now = Instant::now();
        for (index, counter) in previous.iter().enumerate() {
            if !counter.phase.is_empty() {
                *phases[index].entry(counter.phase).or_default() += now - last_sample;
            }
        }
        last_sample = now;
        // Pings, retries and repeated work are not forward progress.
        if current.iter().zip(&previous).any(|(new, old)| {
            new.completed_stages != old.completed_stages
                || new.stored != old.stored
                || new.credited != old.credited
        }) {
            last_movement = now;
        }
        if now - last_log >= PROGRESS_INTERVAL {
            for (index, state) in current.iter().enumerate() {
                eprintln!("{:?} computer {}: phase {}; old cursor {}, rows stored {}, credited {}, pages {}, writes {}, steps {}, file attempts {}, frames {}, out {} B, in {} B, paused {:?}",
                    now - start, index + 1, state.phase, state.position, state.stored, state.credited,
                    state.pages, state.writes, state.steps, state.files, state.frames, state.out,
                    state.incoming, computers[index].paused());
            }
            last_log = now;
        }
        if current
            .iter()
            .all(|s| s.phase == "idle" && s.stored == rows)
        {
            return (current, phases);
        }
        assert!(
            now - last_movement < NO_PROGRESS,
            "no computer moved for {NO_PROGRESS:?}: {current:?}"
        );
        assert!(
            now - start < MEASUREMENT_LIMIT,
            "measurement exceeded {MEASUREMENT_LIMIT:?}: {current:?}"
        );
        for (index, computer) in computers.iter().enumerate() {
            assert!(
                !computer.preparation.is_finished() || computer.work.stage.load(SeqCst) == 2,
                "computer {} stopped preparing before it could enter the mailbox",
                index + 1
            );
        }
        previous = current;
        tokio::time::sleep(millis(250)).await;
    }
}

async fn check_stream(admin: &jetstream::Context, stream: &str) {
    let stream = admin.get_stream(stream).await.unwrap();
    let info = stream.cached_info();
    assert!(info.config.max_bytes > 0);
    assert!(info.state.bytes <= info.config.max_bytes as u64);
    eprintln!(
        "{} stored {} messages and {} / {} bytes",
        info.config.name, info.state.messages, info.state.bytes, info.config.max_bytes
    );
}

pub(super) async fn measure(computer_count: usize, rows: i64) {
    use tracing_subscriber::{filter::Targets, prelude::*};

    let _ = tracing_subscriber::registry()
        .with(tracing_subscriber::fmt::layer().with_writer(std::io::stderr))
        .with(
            Targets::new()
                .with_target("mc_db::shared_store", tracing::Level::DEBUG)
                .with_target("mc_module::replica::live", tracing::Level::WARN),
        )
        .try_init();
    let Some(binary) = test_support::executable() else {
        return;
    };
    LocalSet::new().run_until(async {
        let server = Server::new(binary, None).await;
        let admin = server.admin().await;
        let (old, created) = last_legacy_messages(&admin, rows).await;
        let mut prepared = Vec::new();
        for index in 1..=computer_count {
            prepared.push(Prepared::new(&server, index, rows, &created).await);
        }

        let writer = Contention::start(&prepared[0].node.db.path);
        let start = Instant::now();
        admin.update_stream(stream::Config { sealed: true, ..old }).await.unwrap();
        server.provision(None, None).await;
        let computers: Vec<_> = prepared.into_iter().map(|computer| computer.start(rows)).collect();
        let (stats, phases) = observe(&computers, rows, start).await;
        let elapsed = start.elapsed();
        let (wait, writes) = writer.finish();
        for computer in &computers {
            computer.work.checkpoint.stop();
            computer.node.stop.send_replace(true);
        }
        let sums = stats.iter().fold((0, 0, 0, 0), |(files, frames, sent, received), next| (
            files + next.files, frames + next.frames, sent + next.out, received + next.incoming,
        ));
        eprintln!("{computer_count} scoped computers converged with {rows} eligible rows each in {elapsed:?}; full-set upload identities {}, publish/API frames {}, out {} B, in {} B; writer longest wait {wait:?} over {writes} writes", sums.0, sums.1, sums.2, sums.3);
        for (index, times) in phases.iter().enumerate() {
            eprintln!("computer {} sampled phase times at 250ms resolution: {times:?}", index + 1);
        }
        // Each computer may try to install the first snapshot. Once one
        // wins, the others can open that snapshot and exchange the few
        // remaining edits as mail rather than writing another snapshot.
        assert!((1..=computer_count).contains(&sums.0), "too many full-set upload identities: {:?}", sums.0);
        assert!(writes > 0);
        assert!(computers.iter().all(|computer| computer.node.trace.store_retries.load(SeqCst) == 0), "a busy database ended a sharing step");
        check_stream(&admin, HUB_MEMORY_BOX_STREAM).await;
        check_stream(&admin, HUB_MEMORY_FILE_STREAM).await;

        let versions = mc_db::shared_changes::test_support::shared_versions;
        let expected = versions(&computers[0].node.db);
        let count = expected.len();
        assert_eq!(count as i64, rows);
        for (index, computer) in computers.into_iter().enumerate() {
            let (owner, ended) = computer.preparation.await.unwrap();
            let _ = tokio::time::timeout(seconds(10), ended).await.unwrap();
            owner.join().unwrap();
            assert_eq!(versions(&computer.node.db), expected, "computer {} versions diverged", index + 1);
            assert_eq!(computer.node.count("SELECT count(*) FROM memories WHERE content LIKE 'Unsent improvement %'"), UNSENT);
            let private = computer.node.count(&format!("SELECT count(*) FROM memories WHERE global_id = '{PRIVACY_CANARY}'"));
            assert_eq!(private, i64::from(index == 0));
            assert_eq!(computer.node.count(&format!("SELECT count(*) FROM shared_rows WHERE id = '{PRIVACY_CANARY}' AND shared_rank IS NOT NULL")), 0);
        }
    }).await;
}
