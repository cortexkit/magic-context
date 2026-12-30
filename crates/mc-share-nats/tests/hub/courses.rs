use std::{
    collections::BTreeMap,
    path::PathBuf,
    time::{Duration, Instant},
};

use cortexkit_bus_naming::federation::HUB_MEMORY_FILE_STREAM;
use mc_share::{
    row_id,
    store::{MemoryStore, Store},
    test_support::{Keys, SimTime},
    Activity, Change, Content, Engine, Entropy, Lease, Rank, Runtime, Version,
};
use mc_share_nats::NatsHub;

use crate::support::{box_id, executable, proxy::Proxy, Server};

struct Node {
    engine: Engine,
    store: MemoryStore,
    keys: Keys,
    hub: NatsHub,
}

impl Node {
    fn new(server: &Server, index: usize, port: u16) -> Self {
        Self {
            engine: Engine::new(box_id(index).as_str().into()),
            store: MemoryStore::default(),
            keys: Keys::new([1]),
            hub: server.hub_at(port, index),
        }
    }

    async fn step(&mut self, time: &mut Clock) -> Activity {
        self.engine
            .step(&mut self.hub, &mut self.store, &self.keys, time)
            .await
    }

    fn put(&mut self, version: Version, shared: bool) {
        let expected = self
            .store
            .rows
            .get(version.id())
            .and_then(|row| row.winner())
            .map(Version::rank);
        assert!(self.store.commit_local(expected, version, shared).unwrap());
    }

    fn shared(&self) -> BTreeMap<String, Version> {
        self.store
            .rows
            .iter()
            .filter_map(|(id, row)| {
                row.shared
                    .as_ref()
                    .map(|version| (id.clone(), version.clone()))
            })
            .collect()
    }
}

struct Clock(SimTime, i64);

impl Clock {
    fn new(seed: u64) -> Self {
        let sim = SimTime::seed(seed);
        let now = sim.now_ms();
        Self(sim, now)
    }
}

impl Runtime for Clock {
    fn now_ms(&self) -> i64 {
        self.1
    }
    fn random(&mut self) -> u128 {
        self.0.random()
    }
}

fn edit(
    seed: u64,
    step: usize,
    node: &mut Node,
    time: &mut Clock,
    oracle: &mut BTreeMap<String, Version>,
) {
    let draw = time.random() as u64;
    let shared = !draw.is_multiple_of(5);
    let id = row_id(u128::from(seed) << 32 | u128::from(draw % 12));
    let before = node
        .store
        .rows
        .get(&id)
        .and_then(|row| row.winner())
        .map_or(Rank::default(), Version::rank);
    let change = match draw % 11 {
        0 => Change::Delete,
        1 => Change::Removal,
        2 => Change::Move,
        3..=4 => Change::Agent,
        5..=6 => Change::Person,
        7..=8 => Change::Nightly {
            at_move: before.moves,
            lease: Lease {
                created: 1 + (draw >> 8) % 3,
                number: (draw >> 16) % 6,
            },
        },
        _ => Change::Automatic,
    };
    let random = time.random();
    let entropy = Entropy {
        actor: random as u64,
        last: (random >> 64) as u64,
        tie: random.rotate_left(21) as u64,
    };
    let Some(rank) = before.advance(change, time.now_ms() + step as i64, entropy) else {
        return;
    };
    let version = match change {
        Change::Delete => Version::deleted(id.clone()),
        Change::Removal => Version::new(
            id.clone(),
            rank,
            Content::Removed {
                computers: vec![box_id(draw as usize % 3).as_str().into()],
                extra: Default::default(),
            },
        )
        .unwrap(),
        _ => body(id.clone(), rank, format!("seed {seed}, step {step}")),
    };
    node.put(version.clone(), shared);
    if shared
        && oracle
            .get(&id)
            .is_none_or(|previous| version.rank() > previous.rank())
    {
        oracle.insert(id, version);
    }
}

fn body(id: String, rank: Rank, text: String) -> Version {
    Version::new(
        id,
        rank,
        Content::Body {
            fields: serde_json::json!({"text": text, "links": [row_id(123)]})
                .as_object()
                .unwrap()
                .clone(),
        },
    )
    .unwrap()
}

async fn drain(seed: u64, nodes: &mut [Node], time: &mut Clock) {
    for node in &mut *nodes {
        node.engine.check_now();
    }
    let mut previous_idle = false;
    let mut last = Vec::new();
    for _ in 0..160 {
        last.clear();
        for node in &mut *nodes {
            let result = node.step(time).await;
            if let Activity::WaitUntil(wake) = result {
                time.1 = time.1.max(wake);
            }
            last.push(result);
        }
        if last.iter().all(|activity| *activity == Activity::Idle)
            && nodes
                .iter_mut()
                .all(|node| !node.store.has_pending().unwrap())
        {
            if previous_idle {
                return;
            }
            previous_idle = true;
            for node in &mut *nodes {
                node.engine.check_now();
            }
        }
    }
    panic!("seed {seed} did not reach idle: {last:?}");
}

async fn course(seed: u64, binary: PathBuf) {
    let fault = seed % 4;
    let mut server = Server::new(binary, None).await;
    server.provision(Some(6_000), None).await;
    let proxy = Proxy::new(server.port).await;
    let mut time = Clock::new(seed);
    let mut nodes: Vec<_> = (0..3)
        .map(|index| Node::new(&server, index, proxy.port))
        .collect();
    let mut oracle = BTreeMap::new();
    for step in 0..15 {
        let node = time.random() as usize % nodes.len();
        edit(seed, step, &mut nodes[node], &mut time, &mut oracle);
        nodes[node].step(&mut time).await;
    }
    drain(seed, &mut nodes, &mut time).await;
    if fault == 2 {
        server.stop();
        server.save();
        server.start().await;
    }
    nodes[0].keys = Keys::new([1, 2]);
    nodes[0].engine.check_now();
    for step in 15..40 {
        let node = time.random() as usize % nodes.len();
        edit(seed, step, &mut nodes[node], &mut time, &mut oracle);
        let other = time.random() as usize % nodes.len();
        nodes[other].step(&mut time).await;
        if step == 24 {
            match fault {
                0 => proxy.cut(),
                1 => {
                    server.stop();
                    server.start().await;
                }
                2 | 3 => {
                    server.stop();
                    server.replace_data(fault == 2);
                    server.start().await;
                    if fault == 3 {
                        server.provision(Some(6_000), None).await;
                    }
                }
                _ => unreachable!(),
            }
        }
    }
    for node in &mut nodes {
        node.keys = Keys::new([1, 2]);
    }
    drain(seed, &mut nodes, &mut time).await;
    for (index, node) in nodes.iter().enumerate() {
        assert_eq!(node.shared(), oracle, "seed {seed}, store {index}");
    }
    // This replica cannot republish any pre-fault local state. Its result
    // comes entirely from the newest file and surviving mailbox.
    let mut fresh = Node::new(&server, 4, server.port);
    fresh.keys = Keys::new([1, 2]);
    drain(seed, std::slice::from_mut(&mut fresh), &mut time).await;
    assert_eq!(fresh.shared(), oracle, "seed {seed}, fresh replica");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn generated_engine_courses() {
    let Some(binary) = executable() else { return };
    let first = std::env::var("MC_NATS_SEED").map_or(6500, |value| value.parse::<u64>().unwrap());
    let count = std::env::var("MC_NATS_RUNS").map_or(24, |value| value.parse::<u64>().unwrap());
    let start = Instant::now();
    let mut tasks = tokio::task::JoinSet::new();
    for worker in 0..4 {
        let binary = binary.clone();
        tasks.spawn(async move {
            for offset in (worker..count).step_by(4) {
                let seed = first + offset;
                tokio::time::timeout(Duration::from_secs(30), course(seed, binary.clone()))
                    .await
                    .unwrap_or_else(|_| panic!("seed {seed} timed out"));
            }
        });
    }
    while let Some(done) = tasks.join_next().await {
        done.unwrap();
    }
    eprintln!(
        "{count} real-server courses from seed {first} in {:.2?}",
        start.elapsed()
    );
}

#[tokio::test]
#[ignore = "manual measurement over three full witness heartbeat intervals"]
async fn measure_idle_session_wire() {
    use mc_share::hub::{Hub, Session};

    let Some(binary) = executable() else { return };
    let server = Server::new(binary, None).await;
    server.provision(None, None).await;
    let proxy = Proxy::new(server.port).await;
    let mut hub = server.hub_at(proxy.port, 0);
    let session = hub.connect().await.unwrap();
    let mut wakeups = hub.arrivals();
    let before = *wakeups.borrow_and_update();

    // Let the handshake and first heartbeat finish before sampling the
    // client socket. The sample includes heartbeats and NATS keepalives.
    tokio::time::sleep(Duration::from_secs(65)).await; // timing-ok: Exclude setup and the first heartbeat from the live traffic sample.
    let initial = proxy.traffic();
    let sample = 180;
    tokio::time::sleep(Duration::from_secs(sample)).await; // timing-ok: Measure wire traffic over three live heartbeat intervals.
    let (requests, sent, received) = proxy.traffic();
    let sent = sent - initial.1;
    let received = received - initial.2;
    assert_eq!(requests - initial.0, 0);
    assert_eq!(
        *wakeups.borrow(),
        before,
        "heartbeats are not mail arrivals"
    );
    assert_eq!(hub.session(session).head().await, Ok(None));
    eprintln!("idle wire over {sample}s: {sent} bytes to server, {received} bytes from server; projected per hour: {} bytes to server, {} bytes from server", sent * 3600 / sample as usize, received * 3600 / sample as usize);
}

#[tokio::test]
#[ignore = "manual traffic and peak resident memory measurement on Linux"]
async fn measure_engine_traffic_and_rss() {
    let Some(binary) = executable() else { return };
    let server = Server::new(binary, None).await;
    server.provision(None, None).await;
    let proxy = Proxy::new(server.port).await;
    let mut time = Clock::new(9876);
    let mut node = Node::new(&server, 0, proxy.port);
    drain(9876, std::slice::from_mut(&mut node), &mut time).await;

    let idle = proxy.traffic();
    assert_eq!(node.step(&mut time).await, Activity::Idle);
    print_delta("one idle step", idle, proxy.traffic());

    for index in 0..200 {
        node.put(
            body(
                row_id(index),
                Rank::default(),
                format!("shared version {index}"),
            ),
            true,
        );
    }
    let sending = proxy.traffic();
    drain(9876, std::slice::from_mut(&mut node), &mut time).await;
    print_delta("send and read back 200 versions", sending, proxy.traffic());
    drop(node);

    // Measure writing separately from ordinary publishing: a first store
    // with an empty hub must write its snapshot before sending mail.
    server
        .admin()
        .await
        .delete_stream(HUB_MEMORY_FILE_STREAM)
        .await
        .unwrap();
    let spec = cortexkit_bus_naming::federation::hub_memory_box_streams()
        .into_iter()
        .find(|spec| spec.stream.name == HUB_MEMORY_FILE_STREAM)
        .unwrap();
    server
        .admin()
        .await
        .create_stream(crate::support::stream_config(spec))
        .await
        .unwrap();
    let mut writer = Node::new(&server, 1, proxy.port);
    for index in 0..260 {
        writer.put(
            body(
                row_id(1000 + index),
                Rank::default(),
                specimen(&mut time, 100_000),
            ),
            true,
        );
    }
    let writing = proxy.traffic();
    let peak = Rss::start();
    drain(9876, std::slice::from_mut(&mut writer), &mut time).await;
    print_delta(
        "write full set (includes reading existing mailbox)",
        writing,
        proxy.traffic(),
    );
    peak.finish("write full set");
    let file = server
        .admin()
        .await
        .get_stream(HUB_MEMORY_FILE_STREAM)
        .await
        .unwrap();
    let bytes = file.cached_info().state.bytes;
    eprintln!("full-set stream: {bytes} stored bytes");
    assert!((19_000_000..22_000_000).contains(&bytes));
    drop(writer);

    let mut reader = Node::new(&server, 4, proxy.port);
    let merging = proxy.traffic();
    let peak = Rss::start();
    drain(9876, std::slice::from_mut(&mut reader), &mut time).await;
    print_delta("fresh replica merge", merging, proxy.traffic());
    peak.finish("merge full set");
    assert_eq!(reader.store.rows.len(), 460);
}

fn specimen(time: &mut Clock, len: usize) -> String {
    const SYMBOLS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut text = String::with_capacity(len);
    let mut random = 0;
    for index in 0..len {
        if index % 20 == 0 {
            random = time.random();
        }
        text.push(char::from(SYMBOLS[(random & 63) as usize]));
        random >>= 6;
    }
    text
}

fn print_delta(name: &str, before: (usize, usize, usize), after: (usize, usize, usize)) {
    eprintln!(
        "{name}: {} requests, {} bytes to server, {} bytes from server",
        after.0 - before.0,
        after.1 - before.1,
        after.2 - before.2
    );
}

struct Rss {
    initial: usize,
    stop: std::sync::mpsc::Sender<()>,
    sampler: std::thread::JoinHandle<usize>,
}

impl Rss {
    fn start() -> Self {
        let initial = rss_kib();
        let (stop, finished) = std::sync::mpsc::channel();
        let sampler = std::thread::spawn(move || {
            let mut max = initial;
            loop {
                max = max.max(rss_kib());
                if finished.recv_timeout(Duration::from_millis(2))
                    != Err(std::sync::mpsc::RecvTimeoutError::Timeout)
                {
                    return max;
                }
            }
        });
        Self {
            initial,
            stop,
            sampler,
        }
    }

    fn finish(self, name: &str) {
        self.stop.send(()).unwrap();
        eprintln!(
            "{name}: RSS baseline {} KiB, peak {} KiB",
            self.initial,
            self.sampler.join().unwrap()
        );
    }
}

fn rss_kib() -> usize {
    std::fs::read_to_string("/proc/self/status")
        .unwrap()
        .lines()
        .find_map(|line| line.strip_prefix("VmRSS:"))
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap()
        .parse()
        .unwrap()
}
