use std::{
    collections::BTreeSet,
    io,
    sync::{
        atomic::{AtomicU16, AtomicUsize, Ordering::Relaxed},
        Arc, Mutex,
    },
};

use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::watch,
    task::{JoinHandle, JoinSet},
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Gate {
    Pass,
    Hold,
    Discard,
}

#[derive(Default)]
struct Counts {
    connects: AtomicUsize,
    closes: AtomicUsize,
    requests: AtomicUsize,
    sent: AtomicUsize,
    received: AtomicUsize,
    held_up: AtomicUsize,
    held_down: AtomicUsize,
    files: Mutex<BTreeSet<String>>,
}

struct CountClose(Arc<Counts>);

impl Drop for CountClose {
    fn drop(&mut self) {
        self.0.closes.fetch_add(1, Relaxed);
    }
}

pub struct Proxy {
    pub port: u16,
    up: watch::Sender<Gate>,
    down: watch::Sender<Gate>,
    cut: watch::Sender<u64>,
    counts: Arc<Counts>,
    target: Arc<Mutex<Option<String>>>,
    backend: Arc<AtomicU16>,
    task: JoinHandle<()>,
}

impl Proxy {
    pub async fn new(server: u16) -> Self {
        Self::start(server, true).await
    }

    pub async fn leaf(server: u16) -> Self {
        // Leaf peers may negotiate compression; only client connections
        // have clear-text NATS publish frames for the traffic counter.
        Self::start(server, false).await
    }

    async fn start(server: u16, count_publishes: bool) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (up, outbound) = watch::channel(Gate::Pass);
        let (down, inbound) = watch::channel(Gate::Pass);
        let (cut, epoch) = watch::channel(0);
        let counts = Arc::new(Counts::default());
        let metrics = counts.clone();
        let target = Arc::new(Mutex::new(None));
        let held_target = target.clone();
        let backend = Arc::new(AtomicU16::new(server));
        let backend_port = backend.clone();
        let task = tokio::spawn(async move {
            let mut links = JoinSet::new();
            loop {
                tokio::select! {
                    result = listener.accept() => {
                        let (socket, _) = result.unwrap();
                        metrics.connects.fetch_add(1, Relaxed);
                        let mut epoch = epoch.clone();
                        epoch.borrow_and_update();
                        let outbound = outbound.clone();
                        let inbound = inbound.clone();
                        let counts = metrics.clone();
                        let target = held_target.clone();
                        let server = backend_port.load(Relaxed);
                        links.spawn(async move {
                            let _close = CountClose(counts.clone());
                            if server == 0 { return; }
                            let Ok(backend) = TcpStream::connect(("127.0.0.1", server)).await else { return };
                            socket.set_nodelay(true).unwrap();
                            backend.set_nodelay(true).unwrap();
                            let (from_client, to_client) = socket.into_split();
                            let (from_server, to_server) = backend.into_split();
                            tokio::select! {
                                _ = epoch.changed() => {},
                                _ = pass(from_client, to_server, outbound, &counts.sent, &counts.held_up, count_publishes.then_some((&*counts, &target))) => {},
                                _ = pass(from_server, to_client, inbound, &counts.received, &counts.held_down, None) => {},
                            }
                        });
                    }
                    _ = links.join_next(), if !links.is_empty() => {},
                }
            }
        });
        Self {
            port,
            up,
            down,
            cut,
            counts,
            target,
            backend,
            task,
        }
    }

    // Keep the leaf's advertised endpoint stable across hub restarts,
    // while new sockets use the listener chosen by the new broker.
    pub(super) fn set_backend(&self, port: Option<u16>) {
        self.backend.store(port.unwrap_or(0), Relaxed);
    }

    pub fn upstream(&self, mode: Gate) {
        self.up.send_replace(mode);
    }
    pub fn hold_upstream_subject(&self, subject: String) {
        *self.target.lock().unwrap() = Some(subject);
        self.upstream(Gate::Hold);
    }
    pub fn downstream(&self, mode: Gate) {
        self.down.send_replace(mode);
    }
    pub fn cut(&self) {
        self.cut.send_modify(|epoch| *epoch += 1);
    }
    pub fn connects(&self) -> usize {
        self.counts.connects.load(Relaxed)
    }
    pub fn closes(&self) -> usize {
        self.counts.closes.load(Relaxed)
    }
    pub fn held_up(&self) -> usize {
        self.counts.held_up.load(Relaxed)
    }
    pub fn held_down(&self) -> usize {
        self.counts.held_down.load(Relaxed)
    }

    pub fn traffic(&self) -> (usize, usize, usize) {
        (
            self.counts.requests.load(Relaxed),
            self.counts.sent.load(Relaxed),
            self.counts.received.load(Relaxed),
        )
    }

    /// Full-set identities whose first part crossed this client's socket.
    /// A losing upload still uses bandwidth and counts; a retry of it does not.
    pub fn full_sets(&self) -> usize {
        self.counts.files.lock().unwrap().len()
    }
}

impl Drop for Proxy {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn pass(
    mut from: impl AsyncRead + Unpin,
    mut to: impl AsyncWrite + Unpin,
    mut gate: watch::Receiver<Gate>,
    wire: &AtomicUsize,
    held: &AtomicUsize,
    requests: Option<(&Counts, &Mutex<Option<String>>)>,
) -> io::Result<()> {
    let mut buffer = [0; 8192];
    let mut frames = Frames::default();
    loop {
        let size = from.read(&mut buffer).await?;
        if size == 0 {
            return Ok(());
        }
        let seen = requests.map(|(_, target)| {
            frames.count_with_files(&buffer[..size], target.lock().unwrap().as_deref())
        });
        let matched = seen.as_ref().is_none_or(|(_, matching, _)| *matching);
        let mut mode = *gate.borrow_and_update();
        if mode == Gate::Hold && matched {
            held.fetch_add(size, Relaxed);
            while mode == Gate::Hold {
                if gate.changed().await.is_err() {
                    return Ok(());
                }
                mode = *gate.borrow_and_update();
            }
        }
        if mode == Gate::Pass || (mode == Gate::Hold && !matched) {
            wire.fetch_add(size, Relaxed);
            if let Some((counts, _)) = requests {
                let (published, _, files) = seen.unwrap();
                counts.requests.fetch_add(published, Relaxed);
                if !files.is_empty() {
                    counts.files.lock().unwrap().extend(files);
                }
            }
            to.write_all(&buffer[..size]).await?;
        }
    }
}

#[derive(Default)]
struct Frames {
    line: Vec<u8>,
    body: usize,
}

impl Frames {
    fn count_with_files(
        &mut self,
        mut bytes: &[u8],
        target: Option<&str>,
    ) -> (usize, bool, Vec<String>) {
        let mut count = 0;
        let mut matched = false;
        let mut files = Vec::new();
        while !bytes.is_empty() {
            if self.body != 0 {
                let take = bytes.len().min(self.body);
                self.body -= take;
                bytes = &bytes[take..];
            } else if let Some(end) = bytes.iter().position(|byte| *byte == b'\n') {
                self.line.extend_from_slice(&bytes[..end]);
                bytes = &bytes[end + 1..];
                if self.line.starts_with(b"PUB ") || self.line.starts_with(b"HPUB ") {
                    let line = std::str::from_utf8(&self.line).unwrap();
                    let subject = line.split_whitespace().nth(1).unwrap();
                    matched |= target.is_none_or(|target| target == subject);
                    if let Some(id) = first_part_file(subject) {
                        files.push(id.into());
                    }
                    self.body = line
                        .split_whitespace()
                        .last()
                        .unwrap()
                        .parse::<usize>()
                        .unwrap()
                        + 2;
                    count += 1;
                }
                self.line.clear();
            } else {
                self.line.extend_from_slice(bytes);
                break;
            }
        }
        (count, matched, files)
    }
}

fn first_part_file(subject: &str) -> Option<&str> {
    use cortexkit_bus_naming::federation::hub_memory_file_part_subject;

    static PATTERN: std::sync::LazyLock<(String, String)> = std::sync::LazyLock::new(|| {
        let sample = hub_memory_file_part_subject("fixture", 0).unwrap();
        let (prefix, suffix) = sample.split_once("fixture").unwrap();
        (prefix.into(), suffix.into())
    });
    let id = subject
        .strip_prefix(PATTERN.0.as_str())?
        .strip_suffix(PATTERN.1.as_str())?;
    (!id.is_empty() && !id.contains('.')).then_some(id)
}

#[cfg(test)]
mod tests {
    use cortexkit_bus_naming::federation::{
        hub_memory_file_part_subject, HUB_MEMORY_FILE_HEAD_SUBJECT,
    };

    use super::*;

    #[test]
    fn counts_file_uploads_by_their_first_part_not_head_or_later_parts() {
        assert_eq!(
            first_part_file(&hub_memory_file_part_subject("first", 0).unwrap()),
            Some("first")
        );
        assert_eq!(
            first_part_file(&hub_memory_file_part_subject("other", 8).unwrap()),
            None
        );
        assert_eq!(first_part_file(HUB_MEMORY_FILE_HEAD_SUBJECT), None);
    }
}
