//! Two stores share memories through a real `nats-server`, over the live
//! hub (`mc_module::replica::nats`): JetStream in the `hub` domain, the
//! `HUB_MEMORY` stream made from `cortexkit_bus_naming`'s specification. A
//! create, an edit and a delete travel between them, and they go on
//! exchanging after the server restarts. A second case fills a small copy
//! of the stream to check how the server's refusal is read.
//!
//! A local run may skip if `nats-server` is not on PATH. CI sets
//! `MC_REQUIRE_NATS_SERVER`, which makes a missing server an error.

use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use async_nats::jetstream;
use async_trait::async_trait;
use cortexkit_bus_naming::federation::{hub_memory_stream, HubStreamSpec};
use mc_module::context_db::ContextDb;
use mc_module::replica::hub::{Hub, HubError};
use mc_module::replica::hub_gate::{HubGate, HubStatus, MoveStatus};
use mc_module::replica::nats::{Fault, HubStream, JetStream, NatsHub, STREAM_FULL};
use mc_module::replica::seal::{OpenInput, Opened, SealError, SealInput, Sealed, Sealer};
use mc_module::replica::wire::{decode, encode};
use mc_module::replica::Replica;

// Failure-only watchdog. Both NATS cases together took 4.25 s on Linux;
// at 25x on Windows Arm that is 106.25 s, including the server restart.
const WATCHDOG: Duration = Duration::from_secs(6_000);

/// The `nats-server` on PATH, if there is one.
fn nats_server() -> Option<PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let binary = std::env::split_paths(&path)
        .map(|dir| dir.join("nats-server"))
        .find(|candidate| candidate.is_file());
    assert!(
        binary.is_some() || std::env::var_os("MC_REQUIRE_NATS_SERVER").is_none(),
        "nats-server is required by MC_REQUIRE_NATS_SERVER; install NATS Server v2.15.0 from https://github.com/nats-io/nats-server/releases/tag/v2.15.0 and add it to PATH"
    );
    binary
}

/// Written to stderr itself: the test harness hides what a passing test
/// prints, and a test skipped this way counts as passed.
fn skipped(test: &str) {
    use std::io::Write;
    let _ = writeln!(
        std::io::stderr(),
        "skipped: {test}: nats-server is not on PATH"
    );
}

/// A `nats-server` with JetStream in the `hub` domain, its store in a
/// folder of its own, on a port of its own.
struct Server {
    binary: PathBuf,
    dir: tempfile::TempDir,
    port: u16,
    child: Option<Child>,
}

impl Server {
    fn start(binary: PathBuf) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let port = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        std::fs::write(
            dir.path().join("server.conf"),
            format!(
                "listen: \"127.0.0.1:{port}\"\njetstream {{\n  store_dir: \"{}\"\n  domain: hub\n}}\n",
                dir.path().join("js").display()
            ),
        )
        .unwrap();
        let mut server = Self {
            binary,
            dir,
            port,
            child: None,
        };
        server.run();
        server
    }

    /// Start the process. The NATS client's first flush confirms it is ready.
    fn run(&mut self) {
        let child = Command::new(&self.binary)
            .arg("-c")
            .arg(self.dir.path().join("server.conf"))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        self.child = Some(child);
    }

    fn stop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    fn url(&self) -> String {
        format!("nats://127.0.0.1:{}", self.port)
    }

    /// A JetStream context in the hub's domain, on a connection of its own
    /// that reconnects for as long as it is needed.
    async fn hub(&self) -> jetstream::Context {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        tokio::time::timeout(WATCHDOG, async {
            let client = async_nats::ConnectOptions::new()
                .retry_on_initial_connect()
                .connect(self.url())
                .await
                .unwrap();
            client.flush().await.unwrap();
            jetstream::with_domain(client, "hub")
        })
        .await
        .expect("nats-server never completed its first flush")
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop();
    }
}

/// The stream configuration a hub provisions from `spec`.
fn stream_config(spec: HubStreamSpec) -> jetstream::stream::Config {
    use cortexkit_bus_naming::DiscardPolicy;
    let stream = spec.stream;
    assert!(!stream.work_queue);
    jetstream::stream::Config {
        name: stream.name,
        subjects: stream.subjects,
        storage: jetstream::stream::StorageType::File,
        max_age: stream.max_age,
        max_bytes: stream.max_bytes as i64,
        discard: match stream.discard {
            DiscardPolicy::New => jetstream::stream::DiscardPolicy::New,
            DiscardPolicy::Old => jetstream::stream::DiscardPolicy::Old,
        },
        max_message_size: stream.max_message_size.unwrap_or(-1),
        max_messages_per_subject: stream.max_msgs_per_subject.unwrap_or(-1),
        duplicate_window: stream.duplicate_window.unwrap_or_default(),
        num_replicas: spec.replicas.unwrap_or(1),
        allow_direct: spec.allow_direct,
        allow_rollup: spec.allow_rollup_hdrs,
        deny_delete: spec.deny_delete,
        ..Default::default()
    }
}

/// A seal that keeps the plaintext as it is and names the additional data
/// in the nonce, so opening checks that it is the same. The vault's
/// sealing is tested on its own; this case is about the stream.
struct Plain;

#[async_trait]
impl Sealer for Plain {
    async fn seal_batch(&self, items: &[SealInput]) -> Result<Vec<Sealed>, SealError> {
        Ok(items
            .iter()
            .map(|item| Sealed {
                epoch: 1,
                nonce: encode(&item.aad),
                ciphertext: encode(&item.plaintext),
            })
            .collect())
    }

    async fn open_batch(&self, items: &[OpenInput]) -> Result<Vec<Opened>, SealError> {
        Ok(items
            .iter()
            .map(|item| match decode(&item.ciphertext) {
                Ok(plaintext) if item.nonce == encode(&item.aad) => {
                    Opened::Plaintext(plaintext.into())
                }
                _ => Opened::Refused {
                    code: "not_opened".into(),
                    class: "permanent".into(),
                },
            })
            .collect())
    }
}

/// One computer: its store, and its engine on the live hub.
struct Computer {
    db: Arc<ContextDb>,
    hub: Arc<NatsHub>,
    replica: Replica,
    _dir: tempfile::TempDir,
}

impl Computer {
    async fn new(server: &Server, n: u8) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(ContextDb::create(&dir.path().join("context.db")).unwrap());
        let hub = Arc::new(NatsHub::new(Arc::new(JetStream::new(server.hub().await))));
        let replica = Replica::new(
            Arc::clone(&db),
            hub.clone(),
            Arc::new(Plain),
            format!("{n:x}").repeat(32),
        );
        Self {
            db,
            hub,
            replica,
            _dir: dir,
        }
    }

    fn execute(&self, sql: &str, params: &[&dyn rusqlite::ToSql]) {
        self.db
            .with_connection(|conn| conn.execute(sql, params))
            .unwrap();
    }

    fn remember(&self, content: &str) {
        self.execute(
            "INSERT INTO memories (level, owner_id, category, origin_category, content,
                 normalized_hash, first_seen_at, created_at, updated_at, last_seen_at)
             VALUES ('project', 'pj-a', 'swe:architecture', 'ARCHITECTURE', ?1, ?2, 1, 1, 1, 1)",
            &[
                &content,
                &mc_module::memory_writes::normalized_hash(content),
            ],
        );
    }

    fn edit(&self, from: &str, to: &str) {
        self.execute(
            "UPDATE memories SET content = ?2, normalized_hash = ?3 WHERE content = ?1",
            &[&from, &to, &mc_module::memory_writes::normalized_hash(to)],
        );
    }

    fn forget(&self, content: &str) {
        self.execute("DELETE FROM memories WHERE content = ?1", &[&content]);
    }

    /// Every memory's text, in order.
    fn contents(&self) -> Vec<String> {
        self.db.with_connection(|conn| {
            conn.prepare("SELECT content FROM memories ORDER BY content")
                .unwrap()
                .query_map([], |row| row.get(0))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap()
        })
    }
}

const TEST_HUB: &str = "fixture hub";

struct Installed;

#[async_trait]
impl MoveStatus for Installed {
    async fn read(&self) -> Option<HubStatus> {
        Some(HubStatus {
            state: "installed".into(),
            installed_hub_id: Some(TEST_HUB.into()),
        })
    }
}

/// Publish one local change, then consume through that position. The round
/// returns after applying the delivered messages, not just seeing them on NATS.
async fn exchange(source: &Computer, destination: &Computer, seq: u64, contents: &[&str]) {
    let gate = HubGate::new(Arc::new(Installed));
    let mut failures: [Option<String>; 2] = [None, None];
    let transfer = tokio::time::timeout(WATCHDOG, async {
        loop {
            match source.replica.round(&gate, Some(TEST_HUB)).await {
                Ok(Some(_)) => break,
                Ok(None) => panic!("the installed hub refused the round"),
                Err(error) => failures[0] = Some(error),
            }
        }
        assert_eq!(source.hub.info().await.unwrap().last_seq, seq);
        while destination.replica.position().unwrap() < seq {
            // Wait for delivery on an existing consumer. A lost consumer also
            // wakes arrival; the next round starts another at the stored position.
            if !destination
                .hub
                .starts_consumer(destination.replica.position().unwrap())
                .await
            {
                destination.hub.arrival().await;
            }
            match destination.replica.round(&gate, Some(TEST_HUB)).await {
                Ok(Some(_)) => {}
                Ok(None) => panic!("the installed hub refused the round"),
                Err(error) => failures[1] = Some(error),
            }
        }
    })
    .await;
    assert!(
        transfer.is_ok(),
        "never exchanged message {seq}: {failures:?}"
    );
    assert_eq!(destination.replica.position().unwrap(), seq);
    assert_eq!(destination.contents(), contents);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_stores_share_a_create_an_edit_and_a_delete_and_go_on_after_a_restart() {
    let Some(binary) = nats_server() else {
        skipped("two_stores_share_a_create_an_edit_and_a_delete_and_go_on_after_a_restart");
        return;
    };
    let mut server = Server::start(binary);
    server
        .hub()
        .await
        .create_stream(stream_config(hub_memory_stream()))
        .await
        .unwrap();
    let a = Computer::new(&server, 1).await;
    let b = Computer::new(&server, 2).await;

    a.remember("The parser rejects empty input.");
    exchange(&a, &b, 1, &["The parser rejects empty input."]).await;

    b.edit(
        "The parser rejects empty input.",
        "The parser rejects empty and blank input.",
    );
    exchange(&b, &a, 2, &["The parser rejects empty and blank input."]).await;

    a.forget("The parser rejects empty and blank input.");
    exchange(&a, &b, 3, &[]).await;

    server.stop();
    server.run();
    b.remember("Releases need one reviewer.");
    exchange(&b, &a, 4, &["Releases need one reviewer."]).await;
    a.edit(
        "Releases need one reviewer.",
        "Releases need two reviewers.",
    );
    exchange(&a, &b, 5, &["Releases need two reviewers."]).await;
    assert_eq!(a.contents(), b.contents());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_full_stream_is_read_as_full_and_a_message_it_holds_is_still_acknowledged() {
    let Some(binary) = nats_server() else {
        skipped("a_full_stream_is_read_as_full_and_a_message_it_holds_is_still_acknowledged");
        return;
    };
    let server = Server::start(binary);
    let context = server.hub().await;
    let mut spec = hub_memory_stream();
    spec.stream.max_bytes = 4096;
    context.create_stream(stream_config(spec)).await.unwrap();
    let stream = JetStream::new(context);
    let subject = "ck.fleet.memory.global.all";
    let mut stored = 0;
    let refusal = loop {
        match stream
            .publish(subject, &format!("s.o{stored}@1"), vec![b'x'; 512])
            .await
        {
            Ok(ack) => {
                stored += 1;
                assert_eq!(ack.seq, stored);
                assert!(stored < 100, "the stream never filled");
            }
            Err(fault) => break fault,
        }
    };
    assert!(stored > 0);
    assert!(matches!(refusal, Fault::BytesFull(_)), "{refusal:?}");
    let hub = NatsHub::new(Arc::new(stream));
    let info = hub.info().await.unwrap();
    assert_eq!(info.last_seq, stored);
    assert_eq!(info.space.limit_bytes.map(|limit| limit.get()), Some(4096));
    assert!((stored * 512..=4096).contains(&info.space.used_bytes));
    assert_eq!(
        hub.publish(subject, "s.o999@1", vec![b'x'; 512]).await,
        Err(HubError(STREAM_FULL.into()))
    );
    let again = hub
        .publish(subject, "s.o0@1", vec![b'x'; 512])
        .await
        .unwrap();
    assert!(again.duplicate && again.seq == 1, "{again:?}");
}
