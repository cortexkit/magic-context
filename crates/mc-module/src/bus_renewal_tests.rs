use super::*;
use cortexkit_bus_nats::NatsConnectionState;
use cortexkit_bus_trait::WatchEvent;
use std::collections::VecDeque;
use std::process::{Command, Stdio};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot, watch};

// These tests await loopback events. This watchdog only fails a hung exchange;
// it is not a grace, retry, handoff deadline, or successful quiet window. The
// 80-test file took 9.35 s on Linux (about 117 ms per test). Counting Windows
// Arm as 25 times Linux gives about 2.93 s per test, so 180 s retains more than
// 50 times that slow-machine allowance.
const NATS_IO: Duration = Duration::from_secs(180);

fn nats_address(ports: &std::path::Path) -> Option<std::net::SocketAddr> {
    let bytes = std::fs::read(ports).ok()?;
    let listeners: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    listeners["nats"][0]
        .as_str()?
        .strip_prefix("nats://")?
        .parse()
        .ok()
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

/// The harness names a test's thread after it. With one test thread it uses
/// the main thread instead, where a runner that starts one process per test
/// gives the name after `--exact`.
fn running_test() -> String {
    std::thread::current()
        .name()
        .filter(|name| *name != "main")
        .map(str::to_owned)
        .or_else(|| std::env::args().skip_while(|arg| arg != "--exact").nth(1))
        .unwrap_or_else(|| "a bus renewal test".into())
}

struct LocalNats {
    child: std::process::Child,
    _dir: tempfile::TempDir,
    addr: std::net::SocketAddr,
}

impl LocalNats {
    async fn start() -> Option<Self> {
        Self::start_on(-1).await
    }

    async fn start_on(port: i32) -> Option<Self> {
        let dir = tempfile::tempdir().unwrap();
        let child = match Command::new("nats-server")
            .args([
                "-js",
                "-a",
                "127.0.0.1",
                "-p",
                &port.to_string(),
                "--ports_file_dir",
            ])
            .arg(dir.path())
            .arg("-sd")
            .arg(dir.path().join("jetstream"))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(child) => child,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                assert!(
                    std::env::var_os("MC_REQUIRE_NATS_SERVER").is_none(),
                    "nats-server is required by MC_REQUIRE_NATS_SERVER; install NATS Server v2.15.0 from https://github.com/nats-io/nats-server/releases/tag/v2.15.0 and add it to PATH"
                );
                skipped(&running_test());
                return None;
            }
            Err(error) => panic!("could not start nats-server: {error}"),
        };
        let ports = dir.path().join(format!("nats-server_{}.ports", child.id()));
        let mut server = Self {
            child,
            _dir: dir,
            addr: ([127, 0, 0, 1], 0).into(),
        };
        // Process startup and filesystem polling are real work. Keep both on a
        // blocking thread with a real hang guard so a paused policy clock can
        // neither expire this watchdog nor stand in for the ports-file event.
        let (mut server, addr) = tokio::task::spawn_blocking(move || {
            let deadline = std::time::Instant::now() + NATS_IO;
            loop {
                if let Some(addr) = nats_address(&ports) {
                    return (server, addr);
                }
                assert!(
                    server.child.try_wait().unwrap().is_none(),
                    "nats-server exited before writing its ports file"
                );
                assert!(
                    std::time::Instant::now() < deadline,
                    "nats-server reported its listening address"
                );
                std::thread::sleep(Duration::from_millis(20));
            }
        })
        .await
        .expect("nats-server startup task panicked");
        server.addr = addr;
        Some(server)
    }
}

impl Drop for LocalNats {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A loopback link whose next connection can be held until the test has
/// observed the disconnect. The NATS server and auth callback are real.
struct ReconnectProxy {
    addr: std::net::SocketAddr,
    allow: mpsc::UnboundedSender<()>,
    cut: mpsc::UnboundedSender<()>,
    task: tokio::task::JoinHandle<()>,
}

impl ReconnectProxy {
    async fn start(server: &LocalNats) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let upstream = server.addr;
        let (allow, mut allowed) = mpsc::unbounded_channel();
        let (cut, mut cuts) = mpsc::unbounded_channel();
        allow.send(()).unwrap();
        let task = tokio::spawn(async move {
            loop {
                let (mut client, _) = listener.accept().await.unwrap();
                if allowed.recv().await.is_none() {
                    return;
                }
                let mut nats = TcpStream::connect(upstream).await.unwrap();
                tokio::select! {
                    _ = tokio::io::copy_bidirectional(&mut client, &mut nats) => {}
                    _ = cuts.recv() => {}
                }
            }
        });
        Self {
            addr,
            allow,
            cut,
            task,
        }
    }
}

impl Drop for ReconnectProxy {
    fn drop(&mut self) {
        self.task.abort();
    }
}

struct LocalCredential {
    first: Mutex<Option<Credential>>,
    repeat: Mutex<Credential>,
    issues: AtomicU64,
    pause_issue: Option<(tokio::sync::Notify, tokio::sync::Notify)>,
    script: Mutex<CkbusScript>,
    replacement_script: Arc<Mutex<VecDeque<Result<bool, String>>>>,
    pause_clock: Arc<Mutex<Option<tokio::time::Instant>>>,
}

#[derive(Default)]
struct CkbusScript {
    issues: VecDeque<CredentialError>,
    renewals: VecDeque<CredentialError>,
    signs: VecDeque<CredentialError>,
    calls: Vec<(&'static str, tokio::time::Instant)>,
    nonlater_renewal: bool,
    change_renewal_epoch: bool,
}

impl LocalCredential {
    /// Keep the owner's retry pauses independent of real NATS I/O.
    fn freeze_pauses(&self) {
        self.sync_pauses();
    }

    fn sync_pauses(&self) {
        *self.pause_clock.lock().unwrap() = Some(tokio::time::Instant::now());
    }

    fn advance_pauses(&self, duration: Duration) {
        *self
            .pause_clock
            .lock()
            .unwrap()
            .as_mut()
            .expect("frozen pause clock") += duration;
    }

    fn calls(&self) -> Vec<&'static str> {
        self.script
            .lock()
            .unwrap()
            .calls
            .iter()
            .map(|(call, _)| *call)
            .collect()
    }

    fn record(&self, call: &'static str) -> Result<(), CredentialError> {
        let mut script = self.script.lock().unwrap();
        script.calls.push((call, tokio::time::Instant::now()));
        let error = match call {
            "issue" => script.issues.pop_front(),
            "renew" => script.renewals.pop_front(),
            "sign" => script.signs.pop_front(),
            _ => unreachable!(),
        };
        error.map_or(Ok(()), Err)
    }
}

#[async_trait]
impl CredentialProvider for LocalCredential {
    async fn issue(&self) -> Result<Credential, CredentialError> {
        if let (0, Some((entered, release))) = (
            self.issues.fetch_add(1, Ordering::SeqCst),
            &self.pause_issue,
        ) {
            entered.notify_one();
            release.notified().await;
        }
        self.record("issue")?;
        Ok(self
            .first
            .lock()
            .unwrap()
            .take()
            .unwrap_or_else(|| self.repeat.lock().unwrap().clone()))
    }

    async fn renewal(&self, credential: &Credential) -> Result<Renewal, CredentialError> {
        self.record("renew")?;
        let script = self.script.lock().unwrap();
        Ok(Renewal {
            jwt: "fresh-fixture-token".to_owned().into(),
            exp: if script.nonlater_renewal {
                credential.exp
            } else {
                (now_ms() / 1000 + 900).max(credential.exp + 1)
            },
            credential_public: credential.credential_public.clone(),
            user_jwt_id: "renewed".into(),
            spawn_generation: credential.spawn_generation,
            credential_epoch: credential.credential_epoch + u64::from(script.change_renewal_epoch),
        })
    }
}

impl NonceSigner for LocalCredential {
    fn sign<'a>(&'a self, _: &'a str, _: &'a [u8]) -> SignFuture<'a> {
        Box::pin(async {
            self.record("sign")?;
            Ok(vec![0; 64])
        })
    }
}

struct LocalSessions {
    provider: Arc<dyn CredentialProvider>,
    production: ProductionSessions,
    replacement_script: Arc<Mutex<VecDeque<Result<bool, String>>>>,
    stall_next_snapshot: Option<Arc<SnapshotGate>>,
}

#[async_trait]
impl SessionFactory for LocalSessions {
    async fn open(&self) -> Result<BusSession, String> {
        let provider = self.provider.clone();
        Ok(self
            .production
            .open_with(async move { Ok(provider) }, None)
            .await?
            .unwrap())
    }

    async fn replace(&self, session: &mut BusSession, probe: SocketProbe) -> Result<bool, String> {
        if let Some(result) = self.replacement_script.lock().unwrap().pop_front() {
            return result;
        }
        let provider = self.provider.clone();
        let Some(next) = self
            .production
            .open_with(async move { Ok(provider) }, Some(probe))
            .await?
        else {
            return Ok(false);
        };
        *session = next;
        if let Some(gate) = &self.stall_next_snapshot {
            session.registers = Arc::new(GatedRegisters {
                registers: NatsRegisters(session.connection.as_ref().unwrap().clone()),
                gate: gate.clone(),
            });
        }
        Ok(true)
    }
}

fn local_bus(addr: std::net::SocketAddr) -> Arc<Bus> {
    local_bus_with_gate(addr, None)
}

fn local_bus_with_gate(
    addr: std::net::SocketAddr,
    stall_next_snapshot: Option<Arc<SnapshotGate>>,
) -> Arc<Bus> {
    local_bus_at(addr, addr, stall_next_snapshot)
}

fn local_bus_at(
    first_addr: std::net::SocketAddr,
    next_addr: std::net::SocketAddr,
    stall_next_snapshot: Option<Arc<SnapshotGate>>,
) -> Arc<Bus> {
    counted_local_bus(first_addr, next_addr, stall_next_snapshot, false).0
}

fn counted_local_bus(
    first_addr: std::net::SocketAddr,
    next_addr: std::net::SocketAddr,
    stall_next_snapshot: Option<Arc<SnapshotGate>>,
    pause_issue: bool,
) -> (Arc<Bus>, Arc<LocalCredential>) {
    let credential_public = "UTEST".to_owned();
    let repeat = Credential {
        jwt: "original-fixture-token".to_owned().into(),
        exp: now_ms() / 1000 + 900,
        acct: account().account().to_owned(),
        account_public: "fixture-account".into(),
        inbox_prefix: ConnectConfig::new(&credential_public)
            .unwrap()
            .inbox_prefix(),
        server_url: next_addr.to_string(),
        credential_public,
        user_jwt_id: "original".into(),
        spawn_generation: 1,
        credential_epoch: 1,
    };
    let first = if first_addr != next_addr {
        let credential_public = "UFIRST".to_owned();
        Credential {
            server_url: first_addr.to_string(),
            inbox_prefix: ConnectConfig::new(&credential_public)
                .unwrap()
                .inbox_prefix(),
            credential_public,
            ..repeat.clone()
        }
    } else {
        repeat.clone()
    };
    let provider = Arc::new(LocalCredential {
        first: Mutex::new(Some(first)),
        repeat: Mutex::new(repeat),
        issues: 0.into(),
        pause_issue: pause_issue.then(Default::default),
        script: Mutex::default(),
        replacement_script: Arc::default(),
        pause_clock: Arc::default(),
    });
    let mut production = ProductionSessions::new(std::path::PathBuf::new());
    production.lease = Arc::new(tokio::sync::Mutex::new(LeaseOwner::with_test_pause_clock(
        provider.pause_clock.clone(),
    )));
    let bus = Arc::new(Bus::with_factory(Arc::new(LocalSessions {
        provider: provider.clone(),
        replacement_script: provider.replacement_script.clone(),
        stall_next_snapshot,
        production,
    })));
    (bus, provider)
}

async fn registry_bucket(server: &LocalNats) -> async_nats::jetstream::kv::Store {
    crate::tls::ensure_provider();
    use crate::entorhinal_changes::{BUCKET, OWNER};
    let client = async_nats::connect(server.addr.to_string()).await.unwrap();
    let bucket = account().module_bucket_name(OWNER, BUCKET).unwrap();
    async_nats::jetstream::new(client)
        .create_key_value(async_nats::jetstream::kv::Config {
            bucket,
            history: 10,
            ..Default::default()
        })
        .await
        .unwrap()
}

fn answer(code: &str) -> CredentialError {
    CredentialError::answer(Some(code))
}

fn credentials() -> Arc<LocalCredential> {
    let address = ([127, 0, 0, 1], 4222).into();
    counted_local_bus(address, address, None, false).1
}

async fn ready(lease: Arc<LocalLease>) -> Result<Arc<LocalLease>, String> {
    lease.credential.lock().unwrap().validate()?;
    Ok(lease)
}

async fn signing_dial(lease: Arc<LocalLease>) -> Result<Arc<LocalLease>, String> {
    let key = {
        let credential = lease.credential.lock().unwrap();
        credential.validate()?;
        credential.credential_public.clone()
    };
    if let Err(error) = lease.route.sign(&key, b"fixture").await {
        lease.record_sign(Some(error));
        return Err(lease.dial_error());
    }
    lease.record_sign(None);
    Ok(lease)
}

async fn refusing_dial(lease: Arc<LocalLease>) -> Result<Arc<LocalLease>, String> {
    lease.record_nats_refusal();
    Err(lease.dial_error())
}

async fn unavailable_dial(_: Arc<LocalLease>) -> Result<Arc<LocalLease>, String> {
    Err("nats_connect_failed".into())
}

async fn open_owner<F: Future<Output = Result<Arc<LocalLease>, String>>>(
    owner: &mut LeaseOwner,
    provider: &Arc<LocalCredential>,
    dial: impl Fn(Arc<LocalLease>) -> F,
) -> Result<Arc<LocalLease>, String> {
    Ok(
        open_owner_at(owner, provider, dial, || SocketStatus::Down(None))
            .await?
            .unwrap(),
    )
}

async fn open_owner_at<F: Future<Output = Result<Arc<LocalLease>, String>>>(
    owner: &mut LeaseOwner,
    provider: &Arc<LocalCredential>,
    dial: impl Fn(Arc<LocalLease>) -> F,
    socket: impl Fn() -> SocketStatus,
) -> Result<Option<Arc<LocalLease>>, String> {
    let route = provider.clone() as Arc<dyn CredentialProvider>;
    owner.open(async move { Ok(route) }, dial, socket).await
}

fn ended(result: Result<Arc<LocalLease>, String>) -> String {
    result.err().expect("the fixture refuses this attempt")
}

#[tokio::test(start_paused = true)]
async fn terminal_issue_after_rule_five_then_usable_socket_does_not_panic() {
    let provider = credentials();
    let mut owner = LeaseOwner::default();
    let lease = open_owner(&mut owner, &provider, ready).await.unwrap();
    lease.credential.lock().unwrap().exp = now_ms() / 1000 + 299;
    let unknown = "ckbus_new_reason";
    {
        let mut script = provider.script.lock().unwrap();
        script
            .renewals
            .extend(std::iter::repeat_n(answer(unknown), 4));
        script.issues.push_back(answer("ckbus_grant_refused"));
    }
    let since = tokio::time::Instant::now();
    let down = || SocketStatus::Down(Some(since));
    assert_eq!(
        open_owner_at(&mut owner, &provider, ready, down)
            .await
            .err()
            .as_deref(),
        Some(unknown)
    );
    tokio::time::advance(Duration::from_secs(120)).await;
    assert_eq!(
        open_owner_at(&mut owner, &provider, ready, down)
            .await
            .err()
            .as_deref(),
        Some("ckbus_grant_refused")
    );
    assert_eq!(provider.calls(), ["issue", "renew", "renew", "issue"]);
    tokio::time::advance(Duration::from_secs(10)).await;
    assert!(matches!(
        open_owner_at(&mut owner, &provider, ready, || SocketStatus::Usable).await,
        Ok(None)
    ));
    // On another drop before the old terminal deadline, only the renewal
    // error is relevant. The abandoned issue must not block other calls.
    let later = tokio::time::Instant::now();
    let down = || SocketStatus::Down(Some(later));
    assert_eq!(
        open_owner_at(&mut owner, &provider, ready, down)
            .await
            .err()
            .as_deref(),
        Some(unknown)
    );
    tokio::time::advance(Duration::from_secs(60)).await;
    assert!(
        open_owner_at(&mut owner, &provider, ready, || SocketStatus::Usable)
            .await
            .is_ok()
    );
    assert_eq!(provider.issues.load(Ordering::SeqCst), 2);
}

#[tokio::test(start_paused = true)]
async fn abandoned_terminal_fallback_keeps_the_issue_pace() {
    let provider = credentials();
    let mut owner = LeaseOwner::default();
    let lease = open_owner(&mut owner, &provider, ready).await.unwrap();
    lease.credential.lock().unwrap().exp = now_ms() / 1000 + 299;
    {
        let mut script = provider.script.lock().unwrap();
        script
            .renewals
            .extend(std::iter::repeat_n(answer("ckbus_new_reason"), 2));
        script.issues.push_back(answer("ckbus_grant_refused"));
    }
    let start = tokio::time::Instant::now();
    let down = || SocketStatus::Down(Some(start));
    assert!(open_owner_at(&mut owner, &provider, ready, down)
        .await
        .is_err());
    tokio::time::advance(Duration::from_secs(120)).await;
    assert_eq!(
        open_owner_at(&mut owner, &provider, ready, down)
            .await
            .err()
            .as_deref(),
        Some("ckbus_grant_refused")
    );
    tokio::time::advance(Duration::from_secs(1)).await;
    assert!(matches!(
        open_owner_at(&mut owner, &provider, ready, || SocketStatus::Usable).await,
        Ok(None)
    ));

    // A fresh answer selects another issue, but cannot erase the ordinary
    // reservation made before the abandoned fallback request was sent.
    lease.record_sign(Some(answer("ckbus_credential_superseded")));
    let mut result = Ok(None);
    for seconds in [0, 3, 1] {
        tokio::time::advance(Duration::from_secs(seconds)).await;
        result = open_owner_at(&mut owner, &provider, ready, || SocketStatus::Down(None)).await;
    }
    assert!(result.is_ok());
    let issues: Vec<u64> = provider
        .script
        .lock()
        .unwrap()
        .calls
        .iter()
        .filter(|(call, _)| *call == "issue")
        .map(|(_, at)| (*at - start).as_secs())
        .collect();
    assert_eq!(issues, [0, 120, 125]);
}

#[tokio::test(start_paused = true)]
async fn unabandoned_terminal_fallback_waits_for_the_terminal_deadline() {
    let provider = credentials();
    let mut owner = LeaseOwner::default();
    let lease = open_owner(&mut owner, &provider, ready).await.unwrap();
    lease.credential.lock().unwrap().exp = now_ms() / 1000 + 299;
    {
        let mut script = provider.script.lock().unwrap();
        script
            .renewals
            .extend(std::iter::repeat_n(answer("ckbus_new_reason"), 2));
        script.issues.push_back(answer("ckbus_grant_refused"));
    }
    let start = tokio::time::Instant::now();
    let down = || SocketStatus::Down(Some(start));
    assert!(open_owner_at(&mut owner, &provider, ready, down)
        .await
        .is_err());
    tokio::time::advance(Duration::from_secs(120)).await;
    assert_eq!(
        open_owner_at(&mut owner, &provider, ready, down)
            .await
            .err()
            .as_deref(),
        Some("ckbus_grant_refused")
    );

    // The ordinary five-second reservation matures first. Without a usable
    // socket abandoning the request, the terminal sixty-second deadline wins.
    let mut result = Ok(None);
    for seconds in [4, 1, 55] {
        tokio::time::advance(Duration::from_secs(seconds)).await;
        result = open_owner_at(&mut owner, &provider, ready, down).await;
    }
    assert!(result.is_ok());
    let issues: Vec<u64> = provider
        .script
        .lock()
        .unwrap()
        .calls
        .iter()
        .filter(|(call, _)| *call == "issue")
        .map(|(_, at)| (*at - start).as_secs())
        .collect();
    assert_eq!(issues, [0, 120, 180]);
}

#[tokio::test(start_paused = true)]
async fn fresh_renewal_answer_issues_at_once_with_a_usable_socket() {
    let provider = credentials();
    let mut owner = LeaseOwner::default();
    let lease = open_owner(&mut owner, &provider, ready).await.unwrap();
    lease.credential.lock().unwrap().exp = now_ms() / 1000 + 299;
    provider
        .script
        .lock()
        .unwrap()
        .renewals
        .push_back(answer("ckbus_credential_superseded"));
    assert!(matches!(
        open_owner_at(&mut owner, &provider, ready, || SocketStatus::Usable).await,
        Ok(Some(_))
    ));
    assert_eq!(provider.calls(), ["issue", "renew", "issue"]);
}

#[tokio::test(start_paused = true)]
async fn pending_rule_five_issue_in_backoff_keeps_a_usable_socket() {
    let provider = credentials();
    let mut owner = LeaseOwner::default();
    let lease = open_owner(&mut owner, &provider, ready).await.unwrap();
    lease.credential.lock().unwrap().exp = now_ms() / 1000 + 299;
    {
        let mut script = provider.script.lock().unwrap();
        script
            .renewals
            .extend(std::iter::repeat_n(answer("ckbus_new_reason"), 2));
        script
            .issues
            .push_back(CredentialError::Transport("timeout".into()));
    }
    let since = tokio::time::Instant::now();
    let down = || SocketStatus::Down(Some(since));
    assert!(open_owner_at(&mut owner, &provider, ready, down)
        .await
        .is_err());
    tokio::time::advance(Duration::from_secs(120)).await;
    assert_eq!(
        open_owner_at(&mut owner, &provider, ready, down)
            .await
            .err()
            .as_deref(),
        Some("timeout")
    );
    tokio::time::advance(Duration::from_secs(1)).await;
    assert!(matches!(
        open_owner_at(&mut owner, &provider, ready, || SocketStatus::Usable).await,
        Ok(None)
    ));
    assert_eq!(provider.calls(), ["issue", "renew", "renew", "issue"]);
}

async fn fallback_issue_respects_pause(error: CredentialError, pause: u64) {
    let provider = credentials();
    let mut owner = LeaseOwner::default();
    let old = open_owner(&mut owner, &provider, ready).await.unwrap();
    old.record_nats_refusal();
    {
        let mut script = provider.script.lock().unwrap();
        script
            .renewals
            .extend(std::iter::repeat_n(answer("ckbus_new_reason"), 2));
        script.issues.push_back(error.clone());
    }
    assert_eq!(
        ended(open_owner(&mut owner, &provider, ready).await),
        "ckbus_new_reason"
    );
    tokio::time::advance(Duration::from_secs(120)).await;
    assert_eq!(
        ended(open_owner(&mut owner, &provider, ready).await),
        error.code()
    );
    tokio::time::advance(Duration::from_secs(pause - 1)).await;
    assert_eq!(
        ended(open_owner(&mut owner, &provider, ready).await),
        "ckbus_issue_backoff"
    );
    assert_eq!(provider.issues.load(Ordering::SeqCst), 2);
    tokio::time::advance(Duration::from_secs(1)).await;
    assert!(open_owner(&mut owner, &provider, ready).await.is_ok());
    assert_eq!(
        provider.calls(),
        ["issue", "renew", "renew", "issue", "issue"]
    );
}

#[tokio::test(start_paused = true)]
async fn fallback_issue_without_an_answer_retries_at_the_issue_pace() {
    fallback_issue_respects_pause(CredentialError::Transport("timeout".into()), 5).await;
}

#[tokio::test(start_paused = true)]
async fn fallback_issue_with_an_answer_waits_two_minutes_to_retry() {
    fallback_issue_respects_pause(answer("ckbus_not_ready"), 120).await;
}

#[tokio::test(start_paused = true)]
async fn socket_reconnecting_during_the_fallback_step_keeps_its_key() {
    let provider = credentials();
    let mut owner = LeaseOwner::default();
    let lease = open_owner(&mut owner, &provider, ready).await.unwrap();
    lease.credential.lock().unwrap().exp = now_ms() / 1000 + 299;
    provider
        .script
        .lock()
        .unwrap()
        .renewals
        .extend(std::iter::repeat_n(answer("ckbus_new_reason"), 2));
    let since = tokio::time::Instant::now();
    let down = || SocketStatus::Down(Some(since));
    assert!(open_owner_at(&mut owner, &provider, ready, down)
        .await
        .is_err());
    tokio::time::advance(Duration::from_secs(120)).await;
    // The socket's own connection task runs independently of the lease
    // owner. It can reconnect after the post-renewal sample but before issue.
    let observations = std::cell::Cell::new(0);
    let reconnect = || {
        let previous = observations.get();
        observations.set(previous + 1);
        if previous < 2 {
            down()
        } else {
            SocketStatus::Usable
        }
    };
    assert!(matches!(
        open_owner_at(&mut owner, &provider, ready, reconnect).await,
        Ok(None)
    ));
    assert_eq!(provider.calls(), ["issue", "renew", "renew"]);
}

#[tokio::test(start_paused = true)]
async fn a_later_outage_restarts_the_rule_five_clock() {
    let provider = credentials();
    let mut owner = LeaseOwner::default();
    let lease = open_owner(&mut owner, &provider, ready).await.unwrap();
    lease.credential.lock().unwrap().exp = now_ms() / 1000 + 299;
    provider
        .script
        .lock()
        .unwrap()
        .renewals
        .extend(std::iter::repeat_n(answer("ckbus_new_reason"), 3));
    let first = tokio::time::Instant::now();
    assert!(
        open_owner_at(&mut owner, &provider, ready, || SocketStatus::Down(Some(
            first
        )))
        .await
        .is_err()
    );
    tokio::time::advance(Duration::from_secs(100)).await;
    // A reconnect followed by a drop starts a new outage even if no caller
    // asked for a lease in between.
    let second = tokio::time::Instant::now();
    let down = || SocketStatus::Down(Some(second));
    assert!(open_owner_at(&mut owner, &provider, ready, down)
        .await
        .is_err());
    tokio::time::advance(Duration::from_secs(25)).await;
    assert!(open_owner_at(&mut owner, &provider, ready, down)
        .await
        .is_err());
    assert_eq!(provider.issues.load(Ordering::SeqCst), 1);
}

#[tokio::test(start_paused = true)]
async fn unknown_answer_then_only_authless_dial_failures_issues_at_two_minutes() {
    let provider = credentials();
    let mut owner = LeaseOwner::default();
    open_owner(&mut owner, &provider, ready).await.unwrap();
    let code = "ckbus_new_reason";
    provider
        .script
        .lock()
        .unwrap()
        .signs
        .push_back(answer(code));
    assert_eq!(
        ended(open_owner(&mut owner, &provider, signing_dial).await),
        code
    );
    for _ in 0..3 {
        tokio::time::advance(Duration::from_secs(30)).await;
        assert!(open_owner(&mut owner, &provider, unavailable_dial)
            .await
            .is_err());
        assert_eq!(provider.issues.load(Ordering::SeqCst), 1);
    }
    tokio::time::advance(Duration::from_secs(30)).await;
    assert!(open_owner(&mut owner, &provider, unavailable_dial)
        .await
        .is_err());
    assert_eq!(provider.issues.load(Ordering::SeqCst), 2);
}

#[tokio::test(start_paused = true)]
async fn invalid_signature_in_an_outage_reaches_rule_five() {
    let provider = credentials();
    let mut owner = LeaseOwner::default();
    open_owner(&mut owner, &provider, signing_dial)
        .await
        .unwrap();
    let code = "ckbus signature must be 64 bytes";
    provider
        .script
        .lock()
        .unwrap()
        .signs
        .extend(std::iter::repeat_n(
            CredentialError::Invalid(code.into()),
            3,
        ));
    for (delta, count) in [(0, 1), (119, 1), (1, 2)] {
        tokio::time::advance(Duration::from_secs(delta)).await;
        assert_eq!(
            ended(open_owner(&mut owner, &provider, signing_dial).await),
            code
        );
        assert_eq!(provider.issues.load(Ordering::SeqCst), count);
    }
}

#[tokio::test(start_paused = true)]
async fn renew_pause_resets_after_a_successful_renewal() {
    let provider = credentials();
    let mut owner = LeaseOwner::default();
    let lease = open_owner(&mut owner, &provider, ready).await.unwrap();
    lease.credential.lock().unwrap().exp = now_ms() / 1000 + 299;
    let not_ready = answer("ckbus_not_ready");
    provider
        .script
        .lock()
        .unwrap()
        .renewals
        .extend(std::iter::repeat_n(not_ready.clone(), 5));
    let usable = || SocketStatus::Usable;
    for seconds in [0, 5, 10, 20, 40] {
        tokio::time::advance(Duration::from_secs(seconds)).await;
        assert!(matches!(
            open_owner_at(&mut owner, &provider, ready, usable).await,
            Ok(None)
        ));
    }
    tokio::time::advance(Duration::from_secs(60)).await;
    let renewed = open_owner_at(&mut owner, &provider, ready, usable)
        .await
        .unwrap()
        .expect("renewal succeeded");
    renewed.credential.lock().unwrap().exp = now_ms() / 1000 + 299;
    provider
        .script
        .lock()
        .unwrap()
        .renewals
        .push_back(not_ready);
    let before = provider.calls().len();
    assert!(matches!(
        open_owner_at(&mut owner, &provider, ready, usable).await,
        Ok(None)
    ));
    tokio::time::advance(Duration::from_secs(5)).await;
    assert!(matches!(
        open_owner_at(&mut owner, &provider, ready, usable).await,
        Ok(Some(_))
    ));
    assert_eq!(provider.calls()[before..], ["renew", "renew"]);
}

#[tokio::test(start_paused = true)]
async fn dial_pause_resets_after_a_successful_dial() {
    let provider = credentials();
    let mut owner = LeaseOwner::default();
    open_owner(&mut owner, &provider, ready).await.unwrap();
    for seconds in [0, 5, 10, 20, 40] {
        tokio::time::advance(Duration::from_secs(seconds)).await;
        assert_eq!(
            ended(open_owner(&mut owner, &provider, unavailable_dial).await),
            "nats_connect_failed"
        );
    }
    tokio::time::advance(Duration::from_secs(60)).await;
    assert!(open_owner(&mut owner, &provider, ready).await.is_ok());
    let dials = std::cell::Cell::new(0);
    for seconds in [0, 5] {
        tokio::time::advance(Duration::from_secs(seconds)).await;
        assert!(open_owner(&mut owner, &provider, |lease| {
            dials.set(dials.get() + 1);
            unavailable_dial(lease)
        })
        .await
        .is_err());
    }
    assert_eq!(dials.get(), 2);
}

struct SlowRenewal {
    inner: Arc<LocalCredential>,
    starts: Mutex<Vec<tokio::time::Instant>>,
}

impl NonceSigner for SlowRenewal {
    fn sign<'a>(&'a self, key: &'a str, nonce: &'a [u8]) -> SignFuture<'a> {
        self.inner.sign(key, nonce)
    }
}

#[async_trait]
impl CredentialProvider for SlowRenewal {
    async fn issue(&self) -> Result<Credential, CredentialError> {
        self.inner.issue().await
    }

    async fn renewal(&self, _: &Credential) -> Result<Renewal, CredentialError> {
        self.starts
            .lock()
            .unwrap()
            .push(tokio::time::Instant::now());
        std::future::pending().await
    }
}

#[tokio::test(start_paused = true)]
async fn cancelled_callers_cannot_bypass_the_renew_pause() {
    let slow = Arc::new(SlowRenewal {
        inner: credentials(),
        starts: Mutex::default(),
    });
    let route = slow.clone() as Arc<dyn CredentialProvider>;
    let mut owner = LeaseOwner::default();
    let lease = owner
        .open(std::future::ready(Ok(route.clone())), ready, || {
            SocketStatus::Down(None)
        })
        .await
        .unwrap()
        .unwrap();
    lease.credential.lock().unwrap().exp = now_ms() / 1000 + 299;
    let start = tokio::time::Instant::now();
    for second in 0..=20 {
        let tick = start + Duration::from_secs(second);
        tokio::time::advance(tick.saturating_duration_since(tokio::time::Instant::now())).await;
        let result = tokio::time::timeout(
            Duration::from_secs(1),
            owner.open(std::future::ready(Ok(route.clone())), ready, || {
                SocketStatus::Usable
            }),
        )
        .await;
        if second == 0 {
            assert!(
                result.is_err(),
                "the first caller cancels an active renewal"
            );
        }
    }
    let attempts: Vec<_> = slow
        .starts
        .lock()
        .unwrap()
        .iter()
        .map(|at| (*at - start).as_secs())
        .collect();
    assert_eq!(attempts, [0, 5, 15]);
}

#[tokio::test(start_paused = true)]
async fn cancelled_callers_cannot_bypass_the_dial_pause() {
    let provider = credentials();
    let mut owner = LeaseOwner::default();
    open_owner(&mut owner, &provider, ready).await.unwrap();
    let start = tokio::time::Instant::now();
    let attempts = Mutex::new(Vec::new());
    for second in 0..=20 {
        let tick = start + Duration::from_secs(second);
        tokio::time::advance(tick.saturating_duration_since(tokio::time::Instant::now())).await;
        let result = tokio::time::timeout(
            Duration::from_secs(1),
            open_owner_at(
                &mut owner,
                &provider,
                |_| {
                    attempts.lock().unwrap().push(start.elapsed().as_secs());
                    std::future::pending::<Result<Arc<LocalLease>, String>>()
                },
                || SocketStatus::Usable,
            ),
        )
        .await;
        if second == 0 {
            assert!(result.is_err(), "the first caller cancels an active dial");
        }
    }
    assert_eq!(attempts.into_inner().unwrap(), [0, 5, 15]);
}

#[tokio::test(start_paused = true)]
async fn cancelled_attempts_never_error_a_usable_socket() {
    let mut errors = Vec::new();
    let provider = credentials();
    let route = provider.clone() as Arc<dyn CredentialProvider>;
    let mut owner = LeaseOwner::default();
    open_owner(&mut owner, &provider, ready).await.unwrap();
    let start = tokio::time::Instant::now();
    let dials = std::cell::Cell::new(0);
    for second in 0..=180u64 {
        let tick = start + Duration::from_secs(second);
        tokio::time::advance(tick.saturating_duration_since(tokio::time::Instant::now())).await;
        let result = tokio::time::timeout(
            Duration::from_millis(500),
            owner.open(
                std::future::ready(Ok(route.clone())),
                |_| {
                    dials.set(dials.get() + 1);
                    std::future::pending::<Result<Arc<LocalLease>, String>>()
                },
                || SocketStatus::Usable,
            ),
        )
        .await;
        if let Ok(Err(error)) = result {
            errors.push(("dial", second, error));
        }
    }
    assert_eq!(provider.issues.load(Ordering::SeqCst), 1);
    assert_eq!(dials.get(), 6);

    let slow = Arc::new(SlowRenewal {
        inner: credentials(),
        starts: Mutex::default(),
    });
    let route = slow.clone() as Arc<dyn CredentialProvider>;
    let mut owner = LeaseOwner::default();
    let lease = owner
        .open(std::future::ready(Ok(route.clone())), ready, || {
            SocketStatus::Down(None)
        })
        .await
        .unwrap()
        .unwrap();
    lease.credential.lock().unwrap().exp = now_ms() / 1000 + 299;
    let start = tokio::time::Instant::now();
    for second in 0..=180u64 {
        let tick = start + Duration::from_secs(second);
        tokio::time::advance(tick.saturating_duration_since(tokio::time::Instant::now())).await;
        if let Ok(Err(error)) = tokio::time::timeout(
            Duration::from_millis(500),
            owner.open(std::future::ready(Ok(route.clone())), ready, || {
                SocketStatus::Usable
            }),
        )
        .await
        {
            errors.push(("renew", second, error));
        }
    }
    // Cancellation never turns a working socket into a caller-visible error,
    // whether the caller starts I/O or arrives inside its reserved pause.
    assert!(errors.is_empty(), "errors on a usable socket: {errors:?}");
    assert_eq!(slow.inner.issues.load(Ordering::SeqCst), 1);
    let renewals: Vec<u64> = slow
        .starts
        .lock()
        .unwrap()
        .iter()
        .map(|at| (*at - start).as_secs())
        .collect();
    assert_eq!(renewals, [0, 5, 15, 35, 75, 135]);
}

#[tokio::test(start_paused = true)]
async fn cancelled_first_dial_reports_the_placeholder_code() {
    let provider = credentials();
    let mut owner = LeaseOwner::default();
    open_owner(&mut owner, &provider, ready).await.unwrap();
    let _ = tokio::time::timeout(
        Duration::from_secs(1),
        open_owner_at(
            &mut owner,
            &provider,
            |_| std::future::pending::<Result<Arc<LocalLease>, String>>(),
            || SocketStatus::Down(None),
        ),
    )
    .await;
    // The cancelled dial supplied no result to save in its reserved pause.
    // A down caller inside that pause gets the placeholder, not a made-up
    // result from an attempt that never completed.
    let code = open_owner_at(&mut owner, &provider, ready, || SocketStatus::Down(None))
        .await
        .err();
    assert_eq!(code.as_deref(), Some("nats_connect_backoff"));
}

#[tokio::test]
async fn failed_renewal_does_not_retire_the_working_socket() {
    let Some(server) = LocalNats::start().await else {
        return;
    };
    let (bus, provider) = counted_local_bus(server.addr, server.addr, None, false);
    drop(bus.session().await.unwrap());
    provider
        .script
        .lock()
        .unwrap()
        .renewals
        .push_back(answer("ckbus_not_ready"));
    enter_renewal_window(&bus, server.addr).await;
    let connection = bus
        .session()
        .await
        .unwrap()
        .connection
        .as_ref()
        .unwrap()
        .clone();
    assert_eq!(provider.calls(), ["issue", "sign", "renew"]);
    // Shutdown closes every parked connection immediately. A working
    // connection must not be on that list in the first place.
    bus.close_retiring().await;
    assert_ne!(
        *connection.connection_state().borrow(),
        NatsConnectionState::Closed,
        "the working socket was parked for retirement"
    );
    tokio::time::timeout(NATS_IO, connection.client().flush())
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test(start_paused = true)]
async fn terminal_sign_retry_is_not_skipped_by_the_dial_pause() {
    let provider = credentials();
    // Keep an ordinary dial pause pending throughout the test. The due
    // terminal retry cannot use that pause as a second gate.
    provider.freeze_pauses();
    let mut owner = LeaseOwner::with_test_pause_clock(provider.pause_clock.clone());
    open_owner(&mut owner, &provider, signing_dial)
        .await
        .unwrap();
    provider
        .script
        .lock()
        .unwrap()
        .signs
        .push_back(answer("ckbus_grant_refused"));
    let start = tokio::time::Instant::now();
    assert_eq!(
        ended(open_owner(&mut owner, &provider, signing_dial).await),
        "ckbus_grant_refused"
    );
    owner.keep_dial_pause_pending();
    let attempts = Mutex::new(Vec::new());
    for second in (2..=600).step_by(2) {
        let tick = start + Duration::from_secs(second);
        if tick < tokio::time::Instant::now() {
            continue;
        }
        tokio::time::advance(tick.saturating_duration_since(tokio::time::Instant::now())).await;
        // The simulated three-second dial also advances Tokio's clock. Mirror
        // its current value without advancing the real NATS server's timers.
        provider.sync_pauses();
        let _ = open_owner(&mut owner, &provider, |_| async {
            attempts.lock().unwrap().push(start.elapsed().as_secs());
            tokio::time::advance(Duration::from_secs(3)).await;
            Err("nats_connect_failed".into())
        })
        .await;
    }
    assert_eq!(
        attempts.into_inner().unwrap(),
        [60, 120, 180, 240, 300, 360, 420, 480, 540, 600]
    );
}

#[tokio::test(start_paused = true)]
async fn fresh_answer_to_a_terminal_sign_retry_issues_without_another_pause() {
    let provider = credentials();
    let mut owner = LeaseOwner::default();
    open_owner(&mut owner, &provider, ready).await.unwrap();
    provider.script.lock().unwrap().signs.extend([
        answer("ckbus_grant_refused"),
        answer("ckbus_credential_superseded"),
    ]);
    assert_eq!(
        ended(open_owner(&mut owner, &provider, signing_dial).await),
        "ckbus_grant_refused"
    );
    tokio::time::advance(Duration::from_secs(60)).await;
    assert!(open_owner(&mut owner, &provider, signing_dial)
        .await
        .is_ok());
    assert_eq!(provider.calls(), ["issue", "sign", "sign", "issue", "sign"]);
}

#[tokio::test(start_paused = true)]
async fn fresh_answer_during_terminal_renewal_issues_before_the_terminal_deadline() {
    let provider = credentials();
    let mut owner = LeaseOwner::default();
    let lease = open_owner(&mut owner, &provider, ready).await.unwrap();
    lease.credential.lock().unwrap().exp = now_ms() / 1000 + 299;
    provider
        .script
        .lock()
        .unwrap()
        .renewals
        .push_back(answer("ckbus_grant_refused"));
    assert!(matches!(
        open_owner_at(&mut owner, &provider, ready, || SocketStatus::Usable).await,
        Ok(None)
    ));

    // The next fresh issue must have a distinct identity in this fixture.
    let key = "UFRESH";
    {
        let mut repeat = provider.repeat.lock().unwrap();
        repeat.credential_public = key.into();
        repeat.inbox_prefix = ConnectConfig::new(key).unwrap().inbox_prefix();
    }
    // The installed socket's own reconnect gets a definitive key refusal
    // long before the terminal renewal's sixty-second retry deadline.
    lease.record_sign(Some(answer("ckbus_credential_superseded")));
    let replacement = open_owner_at(&mut owner, &provider, ready, || SocketStatus::Down(None))
        .await
        .unwrap()
        .unwrap();
    assert!(!replacement.same_key(&lease));
    assert_eq!(provider.calls(), ["issue", "renew", "issue"]);
}

#[tokio::test(start_paused = true)]
async fn startup_route_connection_is_reserved_before_awaiting_it() {
    let mut owner = LeaseOwner::default();
    let attempts = std::cell::Cell::new(0);
    let connecting = async {
        attempts.set(attempts.get() + 1);
        std::future::pending::<Result<Arc<dyn CredentialProvider>, String>>().await
    };
    let down = || SocketStatus::Down(None);
    assert!(
        tokio::time::timeout(Duration::from_secs(1), owner.open(connecting, ready, down))
            .await
            .is_err()
    );
    let refused_route = || async {
        attempts.set(attempts.get() + 1);
        Err::<Arc<dyn CredentialProvider>, _>("fixture route unavailable".into())
    };
    assert_eq!(
        owner
            .open(refused_route(), ready, down)
            .await
            .err()
            .as_deref(),
        Some("ckbus_issue_backoff")
    );
    assert_eq!(attempts.get(), 1);
    tokio::time::advance(Duration::from_secs(4)).await;
    assert_eq!(
        owner
            .open(refused_route(), ready, down)
            .await
            .err()
            .as_deref(),
        Some("fixture route unavailable")
    );
    tokio::time::advance(Duration::from_secs(9)).await;
    assert_eq!(
        owner
            .open(refused_route(), ready, down)
            .await
            .err()
            .as_deref(),
        Some("ckbus_issue_backoff")
    );
    tokio::time::advance(Duration::from_secs(1)).await;
    assert_eq!(
        owner
            .open(refused_route(), ready, down)
            .await
            .err()
            .as_deref(),
        Some("fixture route unavailable")
    );
    assert_eq!(attempts.get(), 3);
}

#[tokio::test(start_paused = true)]
async fn a_terminal_issue_retry_does_not_spend_its_deadline_on_a_failed_route() {
    let provider = credentials();
    let mut owner = LeaseOwner::default();
    provider
        .script
        .lock()
        .unwrap()
        .issues
        .push_back(answer("ckbus_grant_refused"));
    assert_eq!(
        ended(open_owner(&mut owner, &provider, ready).await),
        "ckbus_grant_refused"
    );
    tokio::time::advance(Duration::from_secs(60)).await;
    let refused_route = std::future::ready(Err::<Arc<dyn CredentialProvider>, _>(
        "fixture route unavailable".into(),
    ));
    assert_eq!(
        owner
            .open(refused_route, ready, || SocketStatus::Down(None))
            .await
            .err()
            .as_deref(),
        Some("fixture route unavailable")
    );
    // The failed route is paced, but it never attempted the issue RPC.
    tokio::time::advance(Duration::from_secs(10)).await;
    assert!(open_owner(&mut owner, &provider, ready).await.is_ok());
    assert_eq!(provider.calls(), ["issue", "issue"]);
}

#[tokio::test(start_paused = true)]
async fn failed_renews_are_paced_for_all_callers_on_a_working_socket() {
    let log = crate::test_log::capture();
    let provider = credentials();
    let mut owner = LeaseOwner::default();
    let lease = open_owner(&mut owner, &provider, ready).await.unwrap();
    lease.credential.lock().unwrap().exp = now_ms() / 1000 + 299;
    provider
        .script
        .lock()
        .unwrap()
        .renewals
        .extend(std::iter::repeat_n(answer("ckbus_not_ready"), 160));
    let start = tokio::time::Instant::now();
    for _ in 0..=150 {
        assert!(
            open_owner_at(&mut owner, &provider, ready, || SocketStatus::Usable)
                .await
                .unwrap()
                .is_none()
        );
        tokio::time::advance(Duration::from_secs(2)).await;
    }
    let script = provider.script.lock().unwrap();
    let renew_attempts: Vec<_> = script
        .calls
        .iter()
        .skip(1)
        .map(|(call, at)| {
            assert_eq!(*call, "renew");
            (*at - start).as_secs()
        })
        .collect();
    assert_eq!(renew_attempts, [0, 6, 16, 36, 76, 136, 196, 256]);
    assert_eq!(
        log.count("credential maintenance failed; keeping the working connection"),
        renew_attempts.len()
    );
    assert_eq!(provider.issues.load(Ordering::SeqCst), 1);
}

#[derive(Clone, Copy)]
enum UnclassifiedRenewal {
    UnknownCode,
    NonlaterExpiry,
    WrongEpoch,
    MalformedReply,
}

async fn unclassified_renewal_after_socket_loss(failure: UnclassifiedRenewal) {
    let provider = credentials();
    let mut owner = LeaseOwner::default();
    let lease = open_owner(&mut owner, &provider, ready).await.unwrap();
    lease.credential.lock().unwrap().exp = now_ms() / 1000 + 299;
    {
        let mut script = provider.script.lock().unwrap();
        match failure {
            UnclassifiedRenewal::UnknownCode => script
                .renewals
                .extend(std::iter::repeat_n(answer("ckbus_new_reason"), 20)),
            UnclassifiedRenewal::NonlaterExpiry => script.nonlater_renewal = true,
            UnclassifiedRenewal::WrongEpoch => script.change_renewal_epoch = true,
            UnclassifiedRenewal::MalformedReply => script.renewals.extend(std::iter::repeat_n(
                CredentialError::Invalid("ckbus_invalid_renewal".into()),
                20,
            )),
        }
    }
    for _ in 0..6 {
        assert!(
            open_owner_at(&mut owner, &provider, ready, || SocketStatus::Usable)
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(
            provider.issues.load(Ordering::SeqCst),
            1,
            "never rotate a working key"
        );
        tokio::time::advance(Duration::from_secs(60)).await;
    }
    let closed = tokio::time::Instant::now();
    let down = || SocketStatus::Down(Some(closed));
    assert!(open_owner_at(&mut owner, &provider, ready, down)
        .await
        .is_err());
    tokio::time::advance(Duration::from_secs(119)).await;
    assert!(open_owner_at(&mut owner, &provider, ready, down)
        .await
        .is_err());
    assert_eq!(provider.issues.load(Ordering::SeqCst), 1);
    tokio::time::advance(Duration::from_secs(1)).await;
    assert!(open_owner_at(&mut owner, &provider, ready, down)
        .await
        .unwrap()
        .is_some());
    assert_eq!(provider.issues.load(Ordering::SeqCst), 2);
}

#[tokio::test(start_paused = true)]
async fn unknown_renewals_cannot_rotate_a_working_key_and_outage_starts_on_close() {
    unclassified_renewal_after_socket_loss(UnclassifiedRenewal::UnknownCode).await;
}

#[tokio::test(start_paused = true)]
async fn unusable_renewal_body_is_unclassified_only_in_a_real_outage() {
    unclassified_renewal_after_socket_loss(UnclassifiedRenewal::NonlaterExpiry).await;
    unclassified_renewal_after_socket_loss(UnclassifiedRenewal::WrongEpoch).await;
}

#[tokio::test(start_paused = true)]
async fn malformed_renewal_reply_is_unclassified_only_in_a_real_outage() {
    unclassified_renewal_after_socket_loss(UnclassifiedRenewal::MalformedReply).await;
}

#[tokio::test(start_paused = true)]
async fn transport_timeouts_preserve_outage_age_and_the_latest_key_answer() {
    let provider = credentials();
    let mut owner = LeaseOwner::default();
    assert!(open_owner(&mut owner, &provider, ready).await.is_ok());
    let unknown = answer("ckbus_new_reason");
    let timeout = CredentialError::Transport("timeout".into());
    provider.script.lock().unwrap().signs.extend([
        unknown.clone(),
        timeout.clone(),
        unknown,
        timeout,
    ]);
    for seconds in [0, 30, 60, 90, 120] {
        let result = open_owner(&mut owner, &provider, signing_dial).await;
        if seconds < 120 {
            assert!(result.is_err());
            assert_eq!(provider.issues.load(Ordering::SeqCst), 1);
            tokio::time::advance(Duration::from_secs(30)).await;
        } else {
            assert!(result.is_ok());
            assert_eq!(provider.issues.load(Ordering::SeqCst), 2);
        }
    }
}

#[tokio::test(start_paused = true)]
async fn mixed_renewal_answers_do_not_restart_the_outage_grace() {
    // Both intervening outcomes leave the outage clock running. The retry
    // code suppresses fallback until the unknown answer at the deadline.
    for interim in [
        CredentialError::Transport("timeout".into()),
        answer("ckbus_not_ready"),
    ] {
        let provider = credentials();
        let mut owner = LeaseOwner::default();
        let old = open_owner(&mut owner, &provider, ready).await.unwrap();
        old.record_nats_refusal();
        let unknown = answer("ckbus_new_reason");
        provider
            .script
            .lock()
            .unwrap()
            .renewals
            .extend([unknown.clone(), interim, unknown]);
        for _ in 0..2 {
            assert!(open_owner(&mut owner, &provider, ready).await.is_err());
            assert_eq!(provider.issues.load(Ordering::SeqCst), 1);
            tokio::time::advance(Duration::from_secs(60)).await;
        }
        assert!(open_owner(&mut owner, &provider, ready).await.is_ok());
        assert_eq!(provider.issues.load(Ordering::SeqCst), 2);
    }
}

#[tokio::test(start_paused = true)]
async fn an_outage_without_a_key_answer_never_issues_again() {
    let provider = credentials();
    let mut owner = LeaseOwner::default();
    assert!(open_owner(&mut owner, &provider, ready).await.is_ok());
    for _ in 0..=20 {
        assert_eq!(
            ended(open_owner(&mut owner, &provider, unavailable_dial).await),
            "nats_connect_failed"
        );
        assert_eq!(provider.issues.load(Ordering::SeqCst), 1);
        tokio::time::advance(Duration::from_secs(30)).await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_known_retry_answer_suppresses_fallback_until_an_unknown_answer_arrives() {
    let provider = credentials();
    let mut owner = LeaseOwner::default();
    let lease = open_owner(&mut owner, &provider, ready).await.unwrap();
    lease.record_nats_refusal();
    provider.script.lock().unwrap().renewals.extend([
        answer("ckbus_new_reason"),
        answer("ckbus_new_reason"),
        answer("ckbus_new_reason"),
        answer("ckbus_not_ready"),
        answer("ckbus_new_reason"),
    ]);
    for (delta, expected) in [
        (0, "ckbus_new_reason"),
        (30, "ckbus_new_reason"),
        (30, "ckbus_new_reason"),
        (30, "ckbus_not_ready"),
        (30, "ckbus_not_ready"),
    ] {
        tokio::time::advance(Duration::from_secs(delta)).await;
        assert_eq!(
            ended(open_owner(&mut owner, &provider, ready).await),
            expected
        );
        assert_eq!(provider.issues.load(Ordering::SeqCst), 1);
    }
    tokio::time::advance(Duration::from_secs(10)).await;
    assert!(open_owner(&mut owner, &provider, ready).await.is_ok());
    assert_eq!(provider.issues.load(Ordering::SeqCst), 2);
}

const FRESH_CODES: [&str; 3] = [
    "ckbus_credential_superseded",
    "ckbus_credential_revoked",
    "ckbus_generation_not_live",
];
const RETRY_CODES: [&str; 3] = [
    "ckbus_spawn_snapshot_unavailable",
    "ckbus_not_ready",
    "ckbus_signing_failed",
];

#[tokio::test(start_paused = true)]
async fn each_proven_renewal_refusal_issues_exactly_once() {
    for code in FRESH_CODES {
        let provider = credentials();
        let mut owner = LeaseOwner::default();
        let old = open_owner(&mut owner, &provider, ready).await.unwrap();
        old.record_nats_refusal();
        provider
            .script
            .lock()
            .unwrap()
            .renewals
            .push_back(answer(code));
        assert!(
            open_owner(&mut owner, &provider, ready).await.is_ok(),
            "{code}"
        );
        assert_eq!(provider.calls(), ["issue", "renew", "issue"], "{code}");
    }
}

#[tokio::test(start_paused = true)]
async fn each_proven_signing_refusal_issues_exactly_once() {
    for code in FRESH_CODES {
        let provider = credentials();
        let mut owner = LeaseOwner::default();
        assert!(open_owner(&mut owner, &provider, signing_dial)
            .await
            .is_ok());
        provider
            .script
            .lock()
            .unwrap()
            .signs
            .push_back(answer(code));
        assert!(
            open_owner(&mut owner, &provider, signing_dial)
                .await
                .is_ok(),
            "{code}"
        );
        assert_eq!(
            provider.calls(),
            ["issue", "sign", "sign", "issue", "sign"],
            "{code}"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn retryable_renewal_refusals_do_not_issue_and_renew_again() {
    for code in RETRY_CODES {
        let provider = credentials();
        let mut owner = LeaseOwner::default();
        let old = open_owner(&mut owner, &provider, ready).await.unwrap();
        old.record_nats_refusal();
        provider
            .script
            .lock()
            .unwrap()
            .renewals
            .extend([answer(code), answer(code)]);
        for _ in 0..2 {
            assert_eq!(ended(open_owner(&mut owner, &provider, ready).await), code);
            tokio::time::advance(Duration::from_secs(120)).await;
        }
        assert!(open_owner(&mut owner, &provider, ready).await.is_ok());
        assert_eq!(
            provider.calls(),
            ["issue", "renew", "renew", "renew"],
            "{code}"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn retryable_signing_and_transport_failures_do_not_issue_and_sign_again() {
    for error in [
        answer("ckbus_spawn_snapshot_unavailable"),
        CredentialError::Transport("route_busy".into()),
        answer("module_reloading"),
    ] {
        let provider = credentials();
        let mut owner = LeaseOwner::default();
        assert!(open_owner(&mut owner, &provider, signing_dial)
            .await
            .is_ok());
        provider
            .script
            .lock()
            .unwrap()
            .signs
            .extend([error.clone(), error.clone()]);
        for _ in 0..2 {
            assert_eq!(
                ended(open_owner(&mut owner, &provider, signing_dial).await),
                error.code()
            );
            tokio::time::advance(Duration::from_secs(120)).await;
        }
        assert!(open_owner(&mut owner, &provider, signing_dial)
            .await
            .is_ok());
        assert_eq!(provider.calls(), ["issue", "sign", "sign", "sign", "sign"]);
    }
}

#[tokio::test(start_paused = true)]
async fn terminal_renewal_refusal_never_issues_and_logs_once() {
    terminal_refusal("renew").await;
}

#[tokio::test(start_paused = true)]
async fn terminal_signing_refusal_never_issues_and_logs_once() {
    terminal_refusal("sign").await;
}

async fn terminal_refusal(call: &str) {
    for code in [
        "ckbus_grant_refused",
        "ckbus_bad_request",
        "ckbus_principal_direct",
        "naming-constructor-absent",
    ] {
        let log = crate::test_log::capture();
        let provider = credentials();
        let mut owner = LeaseOwner::default();
        let first = open_owner(&mut owner, &provider, ready).await.unwrap();
        let refusal = answer(code);
        if call == "renew" {
            first.record_nats_refusal();
            provider
                .script
                .lock()
                .unwrap()
                .renewals
                .extend(std::iter::repeat_n(refusal, 3));
        } else {
            provider
                .script
                .lock()
                .unwrap()
                .signs
                .extend(std::iter::repeat_n(refusal, 3));
        }
        for _ in 0..3 {
            assert_eq!(
                ended(open_owner(&mut owner, &provider, signing_dial).await),
                code
            );
            tokio::time::advance(Duration::from_secs(120)).await;
        }
        assert_eq!(provider.calls(), ["issue", call, call, call]);
        assert_eq!(
            log.count("credential maintenance refused"),
            1,
            "{}",
            log.text()
        );
        assert!(log.text().contains(code));
        assert_eq!(log.count("credential works again"), 0);
    }
}

#[tokio::test(start_paused = true)]
async fn terminal_renewal_retries_at_sixty_seconds_and_recovers_the_same_key() {
    let log = crate::test_log::capture();
    let provider = credentials();
    let mut owner = LeaseOwner::default();
    let first = open_owner(&mut owner, &provider, signing_dial)
        .await
        .unwrap();
    first.record_nats_refusal();
    let code = "ckbus_grant_refused";
    provider
        .script
        .lock()
        .unwrap()
        .renewals
        .push_back(answer(code));
    assert_eq!(
        ended(open_owner(&mut owner, &provider, signing_dial).await),
        code
    );
    tokio::time::advance(Duration::from_secs(59)).await;
    assert_eq!(
        ended(open_owner(&mut owner, &provider, signing_dial).await),
        code
    );
    assert_eq!(provider.calls(), ["issue", "sign", "renew"]);
    tokio::time::advance(Duration::from_secs(1)).await;
    let recovered = open_owner(&mut owner, &provider, signing_dial)
        .await
        .unwrap();
    assert!(recovered.same_key(&first));
    assert!(
        open_owner(&mut owner, &provider, ready).await.is_ok(),
        "a success clears the terminal state"
    );
    assert_eq!(
        provider.calls(),
        ["issue", "sign", "renew", "renew", "sign"]
    );
    assert_eq!(
        log.count("credential maintenance refused"),
        1,
        "{}",
        log.text()
    );
    assert_eq!(log.count("credential works again"), 1, "{}", log.text());
}

#[tokio::test(start_paused = true)]
async fn terminal_startup_issue_retries_at_sixty_seconds_and_connects() {
    let log = crate::test_log::capture();
    let provider = credentials();
    let mut owner = LeaseOwner::default();
    let code = "ckbus_grant_refused";
    provider
        .script
        .lock()
        .unwrap()
        .issues
        .push_back(answer(code));
    assert_eq!(
        ended(open_owner(&mut owner, &provider, signing_dial).await),
        code
    );
    tokio::time::advance(Duration::from_secs(59)).await;
    assert_eq!(
        ended(open_owner(&mut owner, &provider, signing_dial).await),
        code
    );
    assert_eq!(provider.calls(), ["issue"]);
    tokio::time::advance(Duration::from_secs(1)).await;
    assert!(open_owner(&mut owner, &provider, signing_dial)
        .await
        .is_ok());
    assert_eq!(provider.calls(), ["issue", "issue", "sign"]);
    assert!(
        open_owner(&mut owner, &provider, ready).await.is_ok(),
        "a success clears the terminal state"
    );
    assert_eq!(
        log.count("credential maintenance refused"),
        1,
        "{}",
        log.text()
    );
    assert_eq!(log.count("credential works again"), 1, "{}", log.text());
}

#[tokio::test(start_paused = true)]
async fn terminal_signing_retry_renews_a_jwt_that_expired_during_the_pause() {
    for renew_refused in [false, true] {
        let log = crate::test_log::capture();
        let provider = credentials();
        let mut owner = LeaseOwner::default();
        let first = open_owner(&mut owner, &provider, signing_dial)
            .await
            .unwrap();
        let sign_code = "ckbus_grant_refused";
        let renew_code = "ckbus_bad_request";
        provider
            .script
            .lock()
            .unwrap()
            .signs
            .push_back(answer(sign_code));
        let refused_lease = Mutex::new(None);
        let refused = open_owner(&mut owner, &provider, |lease| {
            *refused_lease.lock().unwrap() = Some(lease.clone());
            signing_dial(lease)
        })
        .await;
        assert_eq!(ended(refused), sign_code);
        let refused = refused_lease.into_inner().unwrap().unwrap();
        tokio::time::advance(Duration::from_secs(59)).await;
        assert_eq!(
            ended(open_owner(&mut owner, &provider, signing_dial).await),
            sign_code
        );
        assert_eq!(provider.calls(), ["issue", "sign", "sign"]);
        // The retry clock is monotonic. Simulate the cached JWT crossing its
        // wall-clock expiry while the terminal sign refusal is pending.
        refused.credential.lock().unwrap().exp = now_ms() / 1000 - 1;
        if renew_refused {
            provider
                .script
                .lock()
                .unwrap()
                .renewals
                .push_back(answer(renew_code));
        }
        tokio::time::advance(Duration::from_secs(1)).await;
        let result = open_owner(&mut owner, &provider, signing_dial).await;
        let recovered = if renew_refused {
            assert_eq!(ended(result), renew_code);
            tokio::time::advance(Duration::from_secs(59)).await;
            assert_eq!(
                ended(open_owner(&mut owner, &provider, signing_dial).await),
                renew_code
            );
            assert_eq!(provider.calls(), ["issue", "sign", "sign", "renew"]);
            // Even if wall time moves back, the due call is now renew, not sign.
            refused.credential.lock().unwrap().exp = now_ms() / 1000 + 500;
            tokio::time::advance(Duration::from_secs(1)).await;
            let recovered = open_owner(&mut owner, &provider, signing_dial)
                .await
                .unwrap();
            assert_eq!(
                provider.calls(),
                ["issue", "sign", "sign", "renew", "renew", "sign"]
            );
            recovered
        } else {
            let recovered = result.unwrap();
            assert_eq!(provider.calls(), ["issue", "sign", "sign", "renew", "sign"]);
            recovered
        };
        assert!(recovered.same_key(&first));
        assert_eq!(
            log.count("credential maintenance refused"),
            if renew_refused { 2 } else { 1 },
            "{}",
            log.text()
        );
        assert_eq!(log.count("credential works again"), 1, "{}", log.text());
    }
}

#[tokio::test(start_paused = true)]
async fn generation_mismatch_retries_only_issue_at_owner_deadlines() {
    let provider = credentials();
    let mut owner = LeaseOwner::default();
    let old = open_owner(&mut owner, &provider, ready).await.unwrap();
    let active = open_owner(&mut owner, &provider, ready).await.unwrap();
    assert!(!Arc::ptr_eq(&old, &active));
    active.record_nats_refusal();
    let mismatch = answer("ckbus_generation_not_live");
    {
        let mut script = provider.script.lock().unwrap();
        script.renewals.push_back(mismatch.clone());
        script.issues.extend([mismatch.clone(), mismatch]);
    }
    let start = tokio::time::Instant::now();
    assert_eq!(
        ended(open_owner(&mut owner, &provider, signing_dial).await),
        "ckbus_generation_not_live"
    );
    assert_eq!(
        old.blocked_sign().as_deref(),
        Some("ckbus_generation_not_live")
    );
    for seconds in [5, 10] {
        tokio::time::advance(Duration::from_secs(seconds - 1)).await;
        assert_eq!(
            ended(open_owner(&mut owner, &provider, signing_dial).await),
            "ckbus_issue_backoff"
        );
        tokio::time::advance(Duration::from_secs(1)).await;
        let result = open_owner(&mut owner, &provider, signing_dial).await;
        if seconds == 5 {
            assert_eq!(ended(result), "ckbus_generation_not_live");
        } else {
            assert!(result.is_ok());
        }
    }
    assert_eq!(
        provider.calls(),
        ["issue", "renew", "issue", "issue", "issue", "sign"]
    );
    let script = provider.script.lock().unwrap();
    let attempts: Vec<_> = script
        .calls
        .iter()
        .skip(2)
        .filter_map(|(call, at)| (*call == "issue").then_some((*at - start).as_secs()))
        .collect();
    assert_eq!(attempts, [0, 5, 15]);
}

#[tokio::test(start_paused = true)]
async fn issue_retry_pause_caps_at_sixty_seconds_and_resets_after_success() {
    let provider = credentials();
    let mut owner = LeaseOwner::default();
    let mismatch = answer("ckbus_generation_not_live");
    provider
        .script
        .lock()
        .unwrap()
        .issues
        .extend(std::iter::repeat_n(mismatch.clone(), 6));
    let start = tokio::time::Instant::now();
    assert_eq!(
        ended(open_owner(&mut owner, &provider, ready).await),
        mismatch.code()
    );
    let mut recovered = None;
    for (index, seconds) in [5, 10, 20, 40, 60, 60].into_iter().enumerate() {
        tokio::time::advance(Duration::from_secs(seconds - 1)).await;
        assert_eq!(
            ended(open_owner(&mut owner, &provider, ready).await),
            "ckbus_issue_backoff"
        );
        tokio::time::advance(Duration::from_secs(1)).await;
        let result = open_owner(&mut owner, &provider, ready).await;
        if index == 5 {
            recovered = Some(result.unwrap());
        } else {
            assert_eq!(ended(result), mismatch.code());
        }
    }
    recovered.unwrap().record_nats_refusal();
    {
        let mut script = provider.script.lock().unwrap();
        script.renewals.push_back(mismatch.clone());
        script.issues.push_back(mismatch.clone());
    }
    assert_eq!(
        ended(open_owner(&mut owner, &provider, ready).await),
        mismatch.code()
    );
    tokio::time::advance(Duration::from_secs(4)).await;
    assert_eq!(
        ended(open_owner(&mut owner, &provider, ready).await),
        "ckbus_issue_backoff"
    );
    tokio::time::advance(Duration::from_secs(1)).await;
    assert!(open_owner(&mut owner, &provider, ready).await.is_ok());
    let script = provider.script.lock().unwrap();
    let attempts: Vec<_> = script
        .calls
        .iter()
        .filter_map(|(call, at)| (*call == "issue").then_some((*at - start).as_secs()))
        .collect();
    assert_eq!(attempts, [0, 5, 15, 35, 75, 135, 195, 195, 200]);
}

/// The seconds after the start at which `owner` asks for a key, called once a
/// second for `seconds`.
async fn issue_attempts(
    owner: &mut LeaseOwner,
    provider: &Arc<LocalCredential>,
    seconds: u64,
) -> Vec<u64> {
    let start = tokio::time::Instant::now();
    let before = provider.calls().len();
    for _ in 0..=seconds {
        assert!(open_owner(owner, provider, ready).await.is_err());
        tokio::time::advance(Duration::from_secs(1)).await;
    }
    let script = provider.script.lock().unwrap();
    script.calls[before..]
        .iter()
        .map(|(_, at)| (*at - start).as_secs())
        .collect()
}

/// After a restart ck-bus isn't ready until the person opens the vault.
#[tokio::test(start_paused = true)]
async fn a_bus_that_is_not_ready_yet_is_asked_every_ten_seconds() {
    for error in [
        answer("ckbus_not_ready"),
        CredentialError::Transport("no route".into()),
    ] {
        let provider = credentials();
        let issues = std::iter::repeat_n(error, 20);
        provider.script.lock().unwrap().issues.extend(issues);
        let mut owner = LeaseOwner::default();
        assert_eq!(
            issue_attempts(&mut owner, &provider, 60).await,
            [0, 5, 15, 25, 35, 45, 55]
        );
    }

    let mut owner = LeaseOwner::default();
    let start = tokio::time::Instant::now();
    let attempts = std::cell::RefCell::new(Vec::new());
    for _ in 0..=60 {
        let refused_route = async {
            attempts.borrow_mut().push(start.elapsed().as_secs());
            Err::<Arc<dyn CredentialProvider>, _>("no route".into())
        };
        let opened = owner.open(refused_route, ready, || SocketStatus::Down(None));
        assert!(opened.await.is_err());
        tokio::time::advance(Duration::from_secs(1)).await;
    }
    assert_eq!(attempts.into_inner(), [0, 5, 15, 25, 35, 45, 55]);
}

/// A bus that gave this module a key before and fails now has a fault that
/// frequent asking doesn't end.
#[tokio::test(start_paused = true)]
async fn a_new_key_from_a_bus_that_worked_is_asked_for_up_to_a_minute_apart() {
    let provider = credentials();
    let mut owner = LeaseOwner::default();
    let lease = open_owner(&mut owner, &provider, ready).await.unwrap();
    lease.record_nats_refusal();
    {
        let mut script = provider.script.lock().unwrap();
        script
            .renewals
            .push_back(answer("ckbus_generation_not_live"));
        script
            .issues
            .extend(std::iter::repeat_n(answer("ckbus_not_ready"), 20));
    }
    let attempts = issue_attempts(&mut owner, &provider, 140).await;
    // The renewal that ends the old key, then the attempts for a new one.
    assert_eq!(attempts, [0, 0, 5, 15, 35, 75, 135]);
}

#[tokio::test(start_paused = true)]
async fn unknown_refusals_wait_two_minutes_between_fresh_issues() {
    let log = crate::test_log::capture();
    for (input, shown) in [
        ("ckbus_new_reason", "ckbus_new_reason"),
        ("credential=SECRET", "ckbus_refused"),
    ] {
        let provider = credentials();
        let mut owner = LeaseOwner::default();
        let old = open_owner(&mut owner, &provider, ready).await.unwrap();
        old.record_nats_refusal();
        provider
            .script
            .lock()
            .unwrap()
            .renewals
            .extend(std::iter::repeat_n(answer(input), 5));
        for (elapsed, expected, code) in [
            (0, 1, shown),
            (119, 1, shown),
            (1, 2, "nats_credential_refused"),
            (119, 2, shown),
            (1, 3, "nats_credential_refused"),
        ] {
            tokio::time::advance(Duration::from_secs(elapsed)).await;
            assert_eq!(
                ended(open_owner(&mut owner, &provider, refusing_dial).await),
                code
            );
            assert_eq!(provider.issues.load(Ordering::SeqCst), expected);
        }
        assert_eq!(log.count(&format!("reason={shown}")), 2, "{}", log.text());
    }
    assert!(!log.text().contains("SECRET"));
}

#[tokio::test(start_paused = true)]
async fn nats_repeatedly_refusing_a_renewed_jwt_waits_two_minutes_between_issues() {
    let log = crate::test_log::capture();
    let provider = credentials();
    let mut owner = LeaseOwner::default();
    let old = open_owner(&mut owner, &provider, ready).await.unwrap();
    old.record_nats_refusal();
    for (elapsed, expected) in [(0, 1), (119, 1), (1, 2), (119, 2), (1, 3)] {
        tokio::time::advance(Duration::from_secs(elapsed)).await;
        assert_eq!(
            ended(open_owner(&mut owner, &provider, refusing_dial).await),
            "nats_credential_refused"
        );
        assert_eq!(provider.issues.load(Ordering::SeqCst), expected);
    }
    assert_eq!(
        provider
            .calls()
            .iter()
            .filter(|&&call| call == "renew")
            .count(),
        3
    );
    assert_eq!(log.count("reason=nats_refused_renewed_credential"), 2);
}

#[tokio::test(start_paused = true)]
async fn unknown_signing_answers_use_the_same_two_minute_grace() {
    let provider = credentials();
    let mut owner = LeaseOwner::default();
    assert!(open_owner(&mut owner, &provider, signing_dial)
        .await
        .is_ok());
    let code = "ckbus_not_in_this_build";
    provider
        .script
        .lock()
        .unwrap()
        .signs
        .extend(std::iter::repeat_n(answer(code), 7));
    for (elapsed, expected) in [(0, 1), (119, 1), (1, 2), (119, 2), (1, 3)] {
        tokio::time::advance(Duration::from_secs(elapsed)).await;
        assert_eq!(
            ended(open_owner(&mut owner, &provider, signing_dial).await),
            code
        );
        assert_eq!(provider.issues.load(Ordering::SeqCst), expected);
    }
    assert!(!provider.calls().contains(&"renew"));
}

#[tokio::test]
async fn nats_authorization_refused_at_connect_renews_instead_of_issuing() {
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
    let Some(server) = LocalNats::start().await else {
        return;
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server_addr = server.addr;
    let proxy = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut wire = BufReader::new(socket);
        wire.get_mut().write_all(b"INFO {\"server_id\":\"test\",\"version\":\"2.15.0\",\"proto\":1,\"headers\":true,\"max_payload\":1048576}\r\n").await.unwrap();
        let mut line = String::new();
        wire.read_line(&mut line).await.unwrap();
        assert!(line.starts_with("CONNECT "));
        line.clear();
        wire.read_line(&mut line).await.unwrap();
        assert_eq!(line, "PING\r\n");
        wire.get_mut()
            .write_all(b"-ERR 'Authorization Violation'\r\n")
            .await
            .unwrap();
        drop(wire);
        let (mut client, _) = listener.accept().await.unwrap();
        let mut nats = TcpStream::connect(server_addr).await.unwrap();
        let _ = tokio::io::copy_bidirectional(&mut client, &mut nats).await;
    });
    let (bus, provider) = counted_local_bus(addr, addr, None, false);
    assert_eq!(
        bus.session().await.err().as_deref(),
        Some("nats_credential_refused")
    );
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(5)).await;
    tokio::time::resume();
    assert!(bus.session().await.is_ok());
    assert_eq!(provider.calls(), ["issue", "sign", "renew", "sign"]);
    proxy.abort();
    assert!(proxy.await.unwrap_err().is_cancelled());
}

#[tokio::test]
async fn simultaneous_marker_replica_and_durable_share_the_first_credential_in_both_orders() {
    use crate::entorhinal_changes::{BUCKET, KEY, OWNER};
    let Some(server) = LocalNats::start().await else {
        return;
    };
    let bucket = registry_bucket(&server).await;
    bucket.put(KEY, b"ready".as_slice().into()).await.unwrap();
    run_end_stream(&server).await;
    for replica_first in [false, true] {
        let (bus, source) = counted_local_bus(server.addr, server.addr, None, true);
        let (entered, release) = source.pause_issue.as_ref().unwrap();
        let marker = async {
            let (session, generation) = bus.session_with_generation().await.unwrap();
            let bucket = session.register_bucket(OWNER, BUCKET).unwrap();
            drop(session);
            let mut watch = bucket.watch(KEY).await.unwrap();
            assert!(matches!(
                watch.next().await.unwrap(),
                WatchEvent::Snapshot { .. }
            ));
            generation
        };
        let replica = bus.box_id();
        let durable = bind_reader(&bus);
        tokio::pin!(marker, replica, durable);
        if replica_first {
            assert!(futures_util::poll!(&mut replica).is_pending());
            entered.notified().await;
            assert!(futures_util::poll!(&mut marker).is_pending());
        } else {
            assert!(futures_util::poll!(&mut marker).is_pending());
            entered.notified().await;
            assert!(futures_util::poll!(&mut replica).is_pending());
        }
        assert!(futures_util::poll!(&mut durable).is_pending());
        assert_eq!(source.issues.load(Ordering::SeqCst), 1);
        release.notify_one();
        let (marker_generation, box_id, reader) = tokio::join!(marker, replica, durable);
        // The loopback fixture uses box_test, not a fleet box ID.
        assert_eq!(box_id.unwrap_err(), "the bus account box_test names no box");
        assert_eq!(marker_generation, reader.binding.generation);
        assert_eq!(
            source.issues.load(Ordering::SeqCst),
            1,
            "replica_first={replica_first}"
        );
    }
}

async fn enter_renewal_window(
    bus: &Bus,
    addr: std::net::SocketAddr,
) -> watch::Receiver<NatsConnectionState> {
    let mut slot = bus.session.lock().await;
    let old = slot.as_mut().unwrap();
    let state = old.connection.as_ref().unwrap().connection_state();
    let mut credential = old.lease.as_ref().unwrap().credential.lock().unwrap();
    credential.exp = now_ms() / 1000 + 299;
    credential.server_url = addr.to_string();
    state
}

async fn at_renewal(
    bus: &Bus,
    addr: std::net::SocketAddr,
) -> (watch::Receiver<NatsConnectionState>, u64) {
    let state = enter_renewal_window(bus, addr).await;
    let (new, generation) = bus.session_with_generation().await.unwrap();
    drop(new);
    (state, generation)
}

fn health_fixture(bus: &Arc<Bus>) -> (tempfile::TempDir, crate::transport::Handler) {
    use crate::{child_scopes::ChildScopes, module::Module, store::Store, transport};
    let dir = tempfile::tempdir().unwrap();
    let client = transport::SubcRunnerClient::new(
        "unused-connection-file".into(),
        Arc::new(ChildScopes::new(crate::MODULE_ID)),
    );
    let module = Module::new(
        client,
        crate::pass::Settings::default(),
        Some(ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap()),
        Some(Store::open(&dir.path().join("sessions.db")).unwrap()),
    );
    (dir, transport::Handler::new(module).with_bus(bus.clone()))
}

async fn assert_bus_health(handler: &crate::transport::Handler, connected: bool, degraded: bool) {
    use subc_client_rs::{HealthStatus, ModuleHandler};
    let report = handler.health().await;
    assert_eq!(report.metrics.unwrap()["bus_connected"], connected);
    assert_eq!(
        report.detail.as_deref(),
        degraded.then_some("bus_unreachable")
    );
    assert_eq!(
        report.status,
        if degraded {
            HealthStatus::Degraded
        } else {
            HealthStatus::Ok
        }
    );
}

async fn stop_bus(server: LocalNats, bus: &Bus) -> u64 {
    let (session, generation) = bus.session_with_generation().await.unwrap();
    let mut state = session.connection.as_ref().unwrap().connection_state();
    drop(session);
    drop(server);
    closed(&mut state).await;
    tokio::task::yield_now().await;
    generation
}

#[tokio::test]
async fn bus_health_degrades_at_sixty_seconds_and_recovers_at_sixty_one() {
    let Some(server) = LocalNats::start().await else {
        return;
    };
    let port = server.addr.port();
    let (bus, source) = counted_local_bus(server.addr, server.addr, None, false);
    let (_dir, handler) = health_fixture(&bus);
    let generation = stop_bus(server, &bus).await;
    let start = bus.reachability.outage_since().expect("the socket is down");
    let elapsed = |seconds| {
        bus.reachability
            .set_clock(start, Duration::from_secs(seconds));
    };
    elapsed(59);
    // An installed session still exists, even though its socket is down.
    assert_bus_health(&handler, true, false).await;
    elapsed(60);
    assert_bus_health(&handler, true, true).await;
    elapsed(61);
    let _server = LocalNats::start_on(port.into()).await.unwrap();
    let (_session, current) = bus.session_with_generation().await.unwrap();
    assert_eq!(current, generation + 1);
    assert_eq!(
        source.issues.load(Ordering::SeqCst),
        1,
        "socket loss did not refuse the key"
    );
    assert_bus_health(&handler, true, false).await;
}

#[tokio::test]
async fn bus_health_does_not_add_two_short_outages() {
    let Some(mut server) = LocalNats::start().await else {
        return;
    };
    let port = server.addr.port();
    let bus = local_bus(server.addr);
    let (_dir, handler) = health_fixture(&bus);
    for _ in 0..2 {
        let generation = stop_bus(server, &bus).await;
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(40)).await;
        assert_bus_health(&handler, true, false).await;
        assert!(bus.forget(generation).await);
        tokio::time::resume();
        server = LocalNats::start_on(port.into()).await.unwrap();
        drop(bus.session().await.unwrap());
    }
    assert_bus_health(&handler, true, false).await;
}

#[tokio::test(start_paused = true)]
async fn bus_health_degrades_at_sixty_seconds_without_a_first_connection() {
    let started = tokio::time::Instant::now();
    tokio::time::advance(Duration::from_secs(40)).await;
    let bus = Arc::new(Bus::through_ckbus("unused-connection-file".into(), started));
    let (_dir, handler) = health_fixture(&bus);
    tokio::time::advance(Duration::from_secs(19)).await;
    assert_bus_health(&handler, false, false).await;
    tokio::time::advance(Duration::from_secs(1)).await;
    assert_bus_health(&handler, false, true).await;
}

#[tokio::test]
async fn bus_health_ignores_a_planned_handoff_and_the_old_socket_close() {
    let Some(server) = LocalNats::start().await else {
        return;
    };
    let bus = local_bus(server.addr);
    let (_dir, handler) = health_fixture(&bus);
    drop(bus.session().await.unwrap());
    let (mut old, _) = at_renewal(&bus, server.addr).await;
    bus.close_retiring().await;
    closed(&mut old).await;
    tokio::task::yield_now().await;
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(61)).await;
    assert_eq!(bus.reachability.recorded_outage_start(), None);
    assert_bus_health(&handler, true, false).await;
}

#[tokio::test]
async fn a_failed_replacement_dial_keeps_a_working_socket_and_health() {
    let Some(server) = LocalNats::start().await else {
        return;
    };
    let (bus, provider) = counted_local_bus(server.addr, server.addr, None, false);
    provider.freeze_pauses();
    let (_dir, handler) = health_fixture(&bus);
    drop(bus.session().await.unwrap());
    let installed = *bus.generations().borrow();
    let log = crate::test_log::capture();
    // Port zero cannot be a listening endpoint, so this dial cannot succeed.
    enter_renewal_window(&bus, ([127, 0, 0, 1], 0).into()).await;
    assert!(bus.session().await.is_ok());
    assert!(bus.session().await.is_ok());
    assert_eq!(*bus.generations().borrow(), installed);
    assert_eq!(provider.calls(), ["issue", "sign", "renew"]);
    assert_eq!(
        log.count("credential maintenance failed; keeping the working connection"),
        1
    );
    assert!(log.text().contains("step=\"dial\""));
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(59)).await;
    assert_bus_health(&handler, true, false).await;
    tokio::time::advance(Duration::from_secs(1)).await;
    assert_bus_health(&handler, true, false).await;
    assert_eq!(bus.reachability.recorded_outage_start(), None);
}

#[tokio::test]
async fn malformed_sign_on_replacement_keeps_the_old_socket_and_paces_the_retry() {
    a_sign_failure_keeps_the_socket_and_is_retried_by_the_owner(CredentialError::Invalid(
        "ckbus_invalid_signature".into(),
    ))
    .await;
}

#[tokio::test]
async fn sign_transport_failure_is_not_retried_inside_the_dial() {
    a_sign_failure_keeps_the_socket_and_is_retried_by_the_owner(CredentialError::Transport(
        "timeout".into(),
    ))
    .await;
}

async fn a_sign_failure_keeps_the_socket_and_is_retried_by_the_owner(error: CredentialError) {
    let Some(server) = LocalNats::start().await else {
        return;
    };
    let (bus, provider) = counted_local_bus(server.addr, server.addr, None, false);
    provider.freeze_pauses();
    drop(bus.session().await.unwrap());
    let installed = *bus.generations().borrow();
    enter_renewal_window(&bus, server.addr).await;
    provider.script.lock().unwrap().signs.push_back(error);
    let log = crate::test_log::capture();
    assert!(bus.session().await.is_ok());
    provider.advance_pauses(Duration::from_secs(4));
    assert!(bus.session().await.is_ok());
    assert_eq!(*bus.generations().borrow(), installed);
    assert_eq!(provider.calls(), ["issue", "sign", "renew", "sign"]);
    assert_eq!(
        log.count("credential maintenance failed; keeping the working connection"),
        1
    );
    assert!(log.text().contains("step=\"sign\""));
    provider.advance_pauses(Duration::from_secs(1));
    assert_eq!(bus.session_with_generation().await.unwrap().1, 2);
    assert_eq!(provider.calls(), ["issue", "sign", "renew", "sign", "sign"]);
}

#[tokio::test]
async fn bus_health_keeps_the_outage_start_when_renewal_fails_during_it() {
    let Some(server) = LocalNats::start().await else {
        return;
    };
    let addr = server.addr;
    let bus = local_bus(addr);
    let (_dir, handler) = health_fixture(&bus);
    stop_bus(server, &bus).await;
    let start = bus.reachability.outage_since().expect("the socket is down");
    let elapsed = |seconds| {
        bus.reachability
            .set_clock(start, Duration::from_secs(seconds));
    };
    elapsed(40);
    assert_bus_health(&handler, true, false).await;
    enter_renewal_window(&bus, ([127, 0, 0, 1], 0).into()).await;
    assert!(bus.session().await.is_err());
    assert!(bus.session().await.is_err());
    elapsed(59);
    assert_bus_health(&handler, false, false).await;
    elapsed(60);
    assert_bus_health(&handler, false, true).await;
}

async fn closed(state: &mut watch::Receiver<NatsConnectionState>) {
    tokio::time::timeout(
        NATS_IO,
        state.wait_for(|state| *state == NatsConnectionState::Closed),
    )
    .await
    .expect("retired connection closed")
    .unwrap();
}

async fn marker_event(events: &mut mpsc::UnboundedReceiver<()>) {
    tokio::time::timeout(NATS_IO, events.recv())
        .await
        .expect("marker callback")
        .expect("marker task is alive");
}

#[tokio::test]
async fn past_expiry_renews_before_dialing_and_uses_the_same_key() {
    let Some(server) = LocalNats::start().await else {
        return;
    };
    let (bus, provider) = counted_local_bus(server.addr, server.addr, None, false);
    {
        let session = bus.session().await.unwrap();
        let lease = session.lease.as_ref().unwrap();
        lease.credential.lock().unwrap().exp = now_ms() / 1000 - 1;
        assert!(lease.credential.lock().unwrap().validate().is_err());
    }
    let (session, generation) = bus.session_with_generation().await.unwrap();
    assert_eq!(generation, 2);
    let lease = session.lease.as_ref().unwrap();
    assert_eq!(lease.credential.lock().unwrap().user_jwt_id, "renewed");
    assert_eq!(provider.calls(), ["issue", "sign", "renew", "sign"]);
    assert_eq!(provider.issues.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn terminal_nonce_refusal_is_named_only_by_the_lease_owner() {
    let Some(server) = LocalNats::start().await else {
        return;
    };
    let log = crate::test_log::capture();
    let (bus, provider) = counted_local_bus(server.addr, server.addr, None, false);
    provider
        .script
        .lock()
        .unwrap()
        .signs
        .push_back(answer("ckbus_grant_refused"));
    for _ in 0..3 {
        assert_eq!(
            bus.session().await.err().as_deref(),
            Some("ckbus_grant_refused")
        );
    }
    assert_eq!(provider.calls(), ["issue", "sign"]);
    assert_eq!(log.count("ckbus_grant_refused"), 1, "{}", log.text());
}

#[tokio::test(start_paused = true)]
async fn nonce_signing_refusal_follows_answer_class() {
    let cases = [
        (CredentialError::Transport("timeout".into()), false),
        (answer("route_busy"), false),
        (answer("ckbus_not_ready"), false),
        (answer("ckbus_grant_refused"), false),
        (
            CredentialError::Invalid("ckbus_invalid_signature".into()),
            true,
        ),
        (answer("ckbus_new_reason"), true),
        (answer("ckbus_credential_superseded"), true),
    ];
    for (error, refuses) in cases {
        let provider = credentials();
        let mut owner = LeaseOwner::default();
        let lease = open_owner(&mut owner, &provider, ready).await.unwrap();
        assert!(!lease.refuses_nonce());
        lease.record_sign(Some(error.clone()));
        assert_eq!(lease.refuses_nonce(), refuses, "{}", error.code());
        lease.record_sign(None);
        // A granted signature clears the socket-local answer. A fresh-class
        // answer remains in the shared key cell because the key itself is gone.
        let fresh = refusal_class(&error) == Some(RefusalClass::Fresh);
        assert_eq!(
            lease.refuses_nonce(),
            fresh,
            "after a granted signature: {}",
            error.code()
        );
    }
}

#[tokio::test]
async fn terminal_renewal_still_lets_a_native_reconnect_ask_ckbus_to_sign() {
    let Some(server) = LocalNats::start().await else {
        return;
    };
    for sign_refused in [false, true] {
        let proxy = ReconnectProxy::start(&server).await;
        let (bus, provider) = counted_local_bus(proxy.addr, proxy.addr, None, false);
        let connection = bus
            .session()
            .await
            .unwrap()
            .connection
            .as_ref()
            .unwrap()
            .clone();
        let mut state = connection.connection_state();
        provider
            .script
            .lock()
            .unwrap()
            .renewals
            .push_back(answer("ckbus_grant_refused"));
        enter_renewal_window(&bus, proxy.addr).await;
        assert!(bus.session().await.is_ok());
        if sign_refused {
            provider
                .script
                .lock()
                .unwrap()
                .signs
                .push_back(answer("ckbus_grant_refused"));
        }
        proxy.cut.send(()).unwrap();
        tokio::time::timeout(
            NATS_IO,
            state.wait_for(|state| *state == NatsConnectionState::Disconnected),
        )
        .await
        .unwrap()
        .unwrap();
        proxy.allow.send(()).unwrap();
        if sign_refused {
            closed(&mut state).await;
        } else {
            tokio::time::timeout(
                NATS_IO,
                state.wait_for(|state| *state == NatsConnectionState::Connected),
            )
            .await
            .unwrap()
            .unwrap();
            tokio::time::timeout(NATS_IO, connection.client().flush())
                .await
                .unwrap()
                .unwrap();
        }
        assert_eq!(provider.calls(), ["issue", "sign", "renew", "sign"]);
    }
}

#[tokio::test]
async fn a_kept_socket_ends_its_outage_on_reconnect_without_a_session_call() {
    let Some(server) = LocalNats::start().await else {
        return;
    };
    let proxy = ReconnectProxy::start(&server).await;
    let (bus, provider) = counted_local_bus(proxy.addr, proxy.addr, None, false);
    let (_dir, handler) = health_fixture(&bus);
    let connection = bus
        .session()
        .await
        .unwrap()
        .connection
        .as_ref()
        .unwrap()
        .clone();
    let mut state = connection.connection_state();
    enter_renewal_window(&bus, proxy.addr).await;
    provider
        .script
        .lock()
        .unwrap()
        .renewals
        .push_back(answer("ckbus_new_reason"));

    proxy.cut.send(()).unwrap();
    tokio::time::timeout(
        NATS_IO,
        state.wait_for(|state| *state == NatsConnectionState::Disconnected),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(
        bus.session().await.err().as_deref(),
        Some("ckbus_new_reason")
    );
    assert!(bus.generations().borrow().is_none());
    let first = bus.reachability.outage_since().expect("observed outage");
    assert_bus_health(&handler, false, false).await;

    // Let the same socket reconnect without an owner call. Health must
    // observe the recovery even though no generation has been advertised.
    proxy.allow.send(()).unwrap();
    tokio::time::timeout(
        NATS_IO,
        state.wait_for(|state| *state == NatsConnectionState::Connected),
    )
    .await
    .unwrap()
    .unwrap();
    assert_bus_health(&handler, true, false).await;
    assert_eq!(bus.reachability.outage_since(), None);
    assert!(bus.generations().borrow().is_none());

    proxy.cut.send(()).unwrap();
    tokio::time::timeout(
        NATS_IO,
        state.wait_for(|state| *state == NatsConnectionState::Disconnected),
    )
    .await
    .unwrap()
    .unwrap();
    let second = bus
        .reachability
        .outage_since()
        .expect("observed second outage");
    assert!(
        second > first,
        "the second outage inherited the first clock"
    );
    assert_eq!(provider.calls(), ["issue", "sign", "renew", "sign"]);
}

#[tokio::test]
async fn a_reconnect_hidden_from_the_state_observer_restarts_the_disconnect_clock() {
    let Some(server) = LocalNats::start().await else {
        return;
    };
    let proxy = ReconnectProxy::start(&server).await;
    let (bus, provider) = counted_local_bus(proxy.addr, proxy.addr, None, false);
    // Hold only the production observer task. The real NATS connection and
    // its callbacks keep running, so its state watch coalesces the reconnect.
    let observer = bus.reachability.hold_observer();
    let (connection, lease) = {
        let session = bus.session().await.unwrap();
        (
            session.connection.as_ref().unwrap().clone(),
            session.lease.as_ref().unwrap().clone(),
        )
    };
    let mut state = connection.connection_state();
    enter_renewal_window(&bus, proxy.addr).await;
    provider
        .script
        .lock()
        .unwrap()
        .renewals
        .push_back(answer("ckbus_new_reason"));

    proxy.cut.send(()).unwrap();
    tokio::time::timeout(
        NATS_IO,
        state.wait_for(|state| *state == NatsConnectionState::Disconnected),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(
        bus.session().await.err().as_deref(),
        Some("ckbus_new_reason")
    );
    let first = bus.reachability.outage_since().unwrap();

    proxy.allow.send(()).unwrap();
    tokio::time::timeout(
        NATS_IO,
        state.wait_for(|state| *state == NatsConnectionState::Connected),
    )
    .await
    .unwrap()
    .unwrap();
    proxy.cut.send(()).unwrap();
    tokio::time::timeout(
        NATS_IO,
        state.wait_for(|state| *state == NatsConnectionState::Disconnected),
    )
    .await
    .unwrap()
    .unwrap();

    // No observer sample saw the intervening Connected state. The second
    // disconnect timestamp on the connection must still replace the first.
    let second = bus.reachability.outage_since().unwrap();
    assert!(
        second > first,
        "the second outage inherited the first clock"
    );
    assert_eq!(lease.disconnected_at(), Some(second));
    assert_eq!(provider.calls(), ["issue", "sign", "renew", "sign"]);
    observer.notify_one();
}

#[tokio::test]
async fn reinstalling_a_kept_socket_preserves_its_continuity() {
    let Some(server) = LocalNats::start().await else {
        return;
    };
    let (bus, provider) = counted_local_bus(server.addr, server.addr, None, false);
    let connection = bus
        .session()
        .await
        .unwrap()
        .connection
        .as_ref()
        .unwrap()
        .clone();
    let before = bus.generations().borrow().unwrap();
    enter_renewal_window(&bus, server.addr).await;
    provider
        .replacement_script
        .lock()
        .unwrap()
        .extend([Err("fixture replacement failed".into()), Ok(false)]);
    assert_eq!(
        bus.session().await.err().as_deref(),
        Some("fixture replacement failed")
    );
    assert!(bus.generations().borrow().is_none());
    assert_ne!(
        *connection.connection_state().borrow(),
        NatsConnectionState::Closed
    );

    // The next caller advertises the very same connection again. No dial or
    // signature occurs, and its continuity value survives the missing generation.
    drop(bus.session().await.unwrap());
    let after = bus.generations().borrow().unwrap();
    assert!(after.id > before.id);
    assert_eq!(after.continuity, before.continuity);
    assert_eq!(provider.calls(), ["issue", "sign"]);
}

#[tokio::test]
async fn replacing_a_socket_after_terminal_renewal_keeps_same_key_continuity() {
    use crate::entorhinal_changes::{spawn_marker, WatchState, KEY};
    let Some(server) = LocalNats::start().await else {
        return;
    };
    let bucket = registry_bucket(&server).await;
    bucket.put(KEY, b"one".as_slice().into()).await.unwrap();
    let (bus, provider) = counted_local_bus(server.addr, server.addr, None, false);
    provider.freeze_pauses();
    let (changed, mut events) = mpsc::unbounded_channel();
    let state = Arc::new(WatchState::default());
    let _marker = spawn_marker(bus.clone(), state.clone(), KEY, move || {
        changed.send(()).unwrap()
    });
    marker_event(&mut events).await;
    let installed = *bus.generations().borrow();
    provider
        .script
        .lock()
        .unwrap()
        .renewals
        .push_back(answer("ckbus_grant_refused"));
    enter_renewal_window(&bus, server.addr).await;
    let log = crate::test_log::capture();
    let lease = bus.session().await.unwrap().lease.clone().unwrap();
    assert_eq!(*bus.generations().borrow(), installed);
    // Simulate the auth callback recording a refusal before the socket
    // observer publishes its close; the key is still renewed, not replaced.
    lease.record_nats_refusal();
    provider.advance_pauses(Duration::from_secs(60));
    let (recovered, generation) = bus.session_with_generation().await.unwrap();
    assert!(recovered.lease.as_ref().unwrap().same_key(&lease));
    drop(recovered);
    assert_eq!(generation, 2);
    assert_eq!(
        bus.generations().borrow().unwrap().continuity,
        installed.unwrap().continuity
    );
    bucket.put(KEY, b"two".as_slice().into()).await.unwrap();
    marker_event(&mut events).await;
    assert!(state.is_up());
    assert_eq!(
        log.count("no watch on the registry marker"),
        0,
        "{}",
        log.text()
    );
    assert_eq!(
        provider.calls(),
        ["issue", "sign", "renew", "renew", "sign"]
    );
}

#[tokio::test]
async fn live_nats_authentication_errors_ask_ckbus_before_any_fresh_issue() {
    use tokio::io::AsyncWriteExt as _;
    let Some(server) = LocalNats::start().await else {
        return;
    };
    for (wire_error, revoked) in [
        (b"-ERR 'User Authentication Expired'\r\n".as_slice(), false),
        (b"-ERR 'User Authentication Revoked'\r\n".as_slice(), true),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_addr = server.addr;
        let (cut, trigger) = oneshot::channel::<()>();
        let proxy = tokio::spawn(async move {
            let (mut client, _) = listener.accept().await.unwrap();
            let mut nats = TcpStream::connect(server_addr).await.unwrap();
            tokio::select! {
                result = tokio::io::copy_bidirectional(&mut client, &mut nats) => panic!("first socket closed early: {result:?}"),
                _ = trigger => {}
            }
            client.write_all(wire_error).await.unwrap();
            drop(client);
            drop(nats);
            let mut sockets = tokio::task::JoinSet::new();
            loop {
                let (mut client, _) = listener.accept().await.unwrap();
                sockets.spawn(async move {
                    let mut nats = TcpStream::connect(server_addr).await.unwrap();
                    let _ = tokio::io::copy_bidirectional(&mut client, &mut nats).await;
                });
            }
        });
        let next_addr = if revoked { server.addr } else { addr };
        let (bus, provider) = counted_local_bus(addr, next_addr, None, false);
        let mut state = bus
            .session()
            .await
            .unwrap()
            .connection
            .as_ref()
            .unwrap()
            .connection_state();
        if revoked {
            provider
                .script
                .lock()
                .unwrap()
                .renewals
                .push_back(answer("ckbus_credential_revoked"));
        }
        cut.send(()).unwrap();
        tokio::time::timeout(
            NATS_IO,
            state.wait_for(|state| *state != NatsConnectionState::Connected),
        )
        .await
        .unwrap()
        .unwrap();
        let (session, generation) = bus.session_with_generation().await.unwrap();
        assert_eq!(generation, 2);
        let calls = provider.calls();
        if revoked {
            assert_eq!(calls, ["issue", "sign", "renew", "issue", "sign"]);
            assert_eq!(provider.issues.load(Ordering::SeqCst), 2);
        } else {
            assert_eq!(calls, ["issue", "sign", "renew", "sign"]);
            assert_eq!(provider.issues.load(Ordering::SeqCst), 1);
            assert_eq!(
                session
                    .lease
                    .as_ref()
                    .unwrap()
                    .credential
                    .lock()
                    .unwrap()
                    .user_jwt_id,
                "renewed"
            );
        }
        proxy.abort();
        assert!(proxy.await.unwrap_err().is_cancelled());
    }
}

#[tokio::test]
async fn renewal_retires_the_connection_held_by_a_marker_watch() {
    use crate::entorhinal_changes::{spawn_marker, WatchState, KEY};
    use run_ends::Cursor as _;
    let Some(server) = LocalNats::start().await else {
        return;
    };
    let bucket = registry_bucket(&server).await;
    bucket.put(KEY, b"one".as_slice().into()).await.unwrap();
    let bus = local_bus(server.addr);
    let (change, mut events) = mpsc::unbounded_channel();
    let state = Arc::new(WatchState::default());
    let _task = spawn_marker(bus.clone(), state.clone(), KEY, move || {
        change.send(()).unwrap();
    });
    let fleet_key = "fleet_epoch";
    bucket
        .put(fleet_key, b"one".as_slice().into())
        .await
        .unwrap();
    let fleet = Arc::new(WatchState::default());
    let (epoch_change, mut epochs) = mpsc::unbounded_channel();
    let _fleet_watch = spawn_marker(bus.clone(), fleet.clone(), fleet_key, move || {
        epoch_change.send(()).unwrap();
    });
    let jetstream = run_end_stream(&server).await;
    let mut reader = bind_reader(&bus).await;
    marker_event(&mut events).await;
    marker_event(&mut epochs).await;
    let log = crate::test_log::capture();
    let started = tokio::time::Instant::now();
    let (mut old, generation) = at_renewal(&bus, server.addr).await;
    assert_eq!(generation, 2);
    bucket.put(KEY, b"two".as_slice().into()).await.unwrap();
    bucket
        .put(fleet_key, b"two".as_slice().into())
        .await
        .unwrap();
    let subject = publish_run_end(&jetstream, "handoff").await;
    assert_eq!(reader.next().await.unwrap().unwrap().subject, subject);
    reader.ack().await.unwrap();
    marker_event(&mut events).await;
    marker_event(&mut epochs).await;
    assert!(state.is_up() && fleet.is_up());
    eprintln!(
        "both markers and run-end pull/ack moved in {:?}",
        started.elapsed()
    );
    closed(&mut old).await;
    assert!(state.is_up() && fleet.is_up());
    bucket.put(KEY, b"three".as_slice().into()).await.unwrap();
    bucket
        .put(fleet_key, b"three".as_slice().into())
        .await
        .unwrap();
    marker_event(&mut events).await;
    marker_event(&mut epochs).await;
    for outage in [
        "no watch on the registry marker",
        "no watch on a marker",
        "marker task ended",
    ] {
        assert_eq!(log.count(outage), 0, "{}", log.text());
    }
}

// The hub is separate by construction: replica/live.rs opens its own SDK
// HubClient, using the local Bus only to look up this computer's box id.
#[tokio::test]
async fn after_ckbus_restart_all_local_subscriptions_reopen_on_one_new_key() {
    use crate::entorhinal_changes::{spawn_marker, WatchState, BUCKET, KEY, OWNER};
    let Some(server) = LocalNats::start().await else {
        return;
    };
    let bucket = registry_bucket(&server).await;
    let keys = [KEY, "fleet_epoch", "hub_registry"];
    for key in keys {
        bucket.put(key, b"one".as_slice().into()).await.unwrap();
    }
    let jetstream = run_end_stream(&server).await;

    let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = proxy.local_addr().unwrap();
    let server_addr = server.addr;
    let (cut, cut_first) = oneshot::channel::<()>();
    let (finish_retry, failed_retry) = oneshot::channel::<()>();
    let proxy_task = tokio::spawn(async move {
        let (mut downstream, _) = proxy.accept().await.unwrap();
        let mut upstream = TcpStream::connect(server_addr).await.unwrap();
        tokio::select! {
            result = tokio::io::copy_bidirectional(&mut downstream, &mut upstream) => {
                panic!("first connection ended before the forced cut: {result:?}");
            }
            _ = cut_first => {}
        }
        drop(downstream);
        drop(upstream);
        let (mut retry, _) = proxy.accept().await.unwrap();
        failed_retry.await.unwrap();
        drop(proxy);
        let mut nats = TcpStream::connect(server_addr).await.unwrap();
        let _ = tokio::io::copy_bidirectional(&mut retry, &mut nats).await;
    });

    let (bus, source) = counted_local_bus(proxy_addr, server.addr, None, false);
    let mut markers = Vec::new();
    for key in keys {
        let (change, mut events) = mpsc::unbounded_channel();
        let state = Arc::new(WatchState::default());
        let task = spawn_marker(bus.clone(), state.clone(), key, move || {
            change.send(()).unwrap();
        });
        marker_event(&mut events).await;
        markers.push((key, state, events, task));
    }
    let mut reader = bind_reader(&bus).await;
    assert_eq!(reader.binding.generation, 1);
    assert_eq!(source.issues.load(Ordering::SeqCst), 1);
    let (mut watch, client) = {
        let session = bus.session().await.unwrap();
        (
            session.watch(OWNER, BUCKET, KEY).await.unwrap(),
            session.connection.as_ref().unwrap().client(),
        )
    };
    assert!(matches!(
        watch.next().await.unwrap(),
        WatchEvent::Snapshot { .. }
    ));
    let mut first = bus
        .session()
        .await
        .unwrap()
        .connection
        .as_ref()
        .unwrap()
        .connection_state();
    // ck-bus (not NATS) lost its in-memory keys. The old socket's next
    // nonce-sign request is the first evidence that the lease is unusable.
    source
        .script
        .lock()
        .unwrap()
        .signs
        .push_back(answer("ckbus_credential_superseded"));
    cut.send(()).unwrap();
    tokio::time::timeout(
        NATS_IO,
        first.wait_for(|state| *state == NatsConnectionState::Disconnected),
    )
    .await
    .expect("the first connection observed the disconnect")
    .unwrap();
    let generations = bus.generations();
    {
        let pending = watch.next();
        tokio::pin!(pending);
        tokio::select! {
            biased;
            outcome = &mut pending => panic!("watch returned while reconnect was held: {outcome:?}"),
            () = std::future::ready(()) => {}
        }
        finish_retry.send(()).unwrap();
        tokio::time::timeout(NATS_IO, proxy_task)
            .await
            .expect("the refused reconnect ended")
            .unwrap();
        assert!(tokio::time::timeout(NATS_IO, client.flush())
            .await
            .expect("the exhausted handler rejects commands")
            .is_err());
        closed(&mut first).await;
        assert!(matches!(
            tokio::time::timeout(NATS_IO, pending).await.unwrap(),
            Err(BusError::Unavailable { .. })
        ));
        eprintln!("reconnect exhaustion closed generation 1 and ended its register watch with Unavailable");
    }

    for key in keys {
        bucket.put(key, b"two".as_slice().into()).await.unwrap();
    }
    for (key, state, events, _task) in &mut markers {
        tokio::time::timeout(NATS_IO, events.recv())
            .await
            .unwrap_or_else(|_| panic!("marker {key} never re-established"))
            .expect("the original marker task recovered without a restart");
        assert!(state.is_up(), "marker {key}");
    }
    assert_eq!(generations.borrow().map(|current| current.id), Some(2));
    use run_ends::Cursor as _;
    publish_run_end(&jetstream, "after-refusal").await;
    assert_eq!(
        reader.next().await.unwrap().unwrap().id.as_deref(),
        Some("after-refusal")
    );
    assert_eq!(reader.binding.generation, 2);
    reader.ack().await.unwrap();
    assert_eq!(source.issues.load(Ordering::SeqCst), 2);
    assert!(
        !source.calls().contains(&"renew"),
        "nonce-sign already proved that ck-bus lost the key"
    );
}

#[tokio::test]
async fn reconnect_exhaustion_without_refusal_rebinds_watches_and_reader_on_the_same_key() {
    use crate::entorhinal_changes::{spawn_marker, WatchState, KEY};
    use run_ends::Cursor as _;
    let Some(server) = LocalNats::start().await else {
        return;
    };
    let bucket = registry_bucket(&server).await;
    bucket.put(KEY, b"one".as_slice().into()).await.unwrap();
    let jetstream = run_end_stream(&server).await;
    let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = proxy.local_addr().unwrap();
    let server_addr = server.addr;
    let (cut, trigger) = oneshot::channel::<()>();
    let task = tokio::spawn(async move {
        let (mut client, _) = proxy.accept().await.unwrap();
        let mut nats = TcpStream::connect(server_addr).await.unwrap();
        tokio::select! {
            result = tokio::io::copy_bidirectional(&mut client, &mut nats) => panic!("first socket closed early: {result:?}"),
            _ = trigger => {}
        }
        drop(client);
        drop(nats);
        // The native reconnect runs out of attempts without an auth answer.
        let (native_retry, _) = proxy.accept().await.unwrap();
        drop(native_retry);
        let (mut replacement, _) = proxy.accept().await.unwrap();
        let mut nats = TcpStream::connect(server_addr).await.unwrap();
        let _ = tokio::io::copy_bidirectional(&mut replacement, &mut nats).await;
    });
    let (bus, provider) = counted_local_bus(addr, addr, None, false);
    let (change, mut events) = mpsc::unbounded_channel();
    let state = Arc::new(WatchState::default());
    let _marker = spawn_marker(bus.clone(), state.clone(), KEY, move || {
        change.send(()).unwrap()
    });
    marker_event(&mut events).await;
    let mut reader = bind_reader(&bus).await;
    assert_eq!(reader.binding.generation, 1);
    let mut first = reader.binding.connection.connection_state();
    cut.send(()).unwrap();
    closed(&mut first).await;
    bucket.put(KEY, b"two".as_slice().into()).await.unwrap();
    marker_event(&mut events).await; // No other caller opens before the watch recovers.
    assert!(state.is_up());
    assert_eq!(bus.generation(), 2);
    publish_run_end(&jetstream, "after-close").await;
    assert_eq!(
        reader.next().await.unwrap().unwrap().id.as_deref(),
        Some("after-close")
    );
    reader.ack().await.unwrap();
    assert_eq!(reader.binding.generation, 2);
    assert_eq!(provider.calls(), ["issue", "sign", "sign"]);
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
}

#[tokio::test]
async fn periodic_attribution_commit_wakes_obey_owner_backoff_during_an_outage() {
    use crate::attribution::{Attribution, Purpose};
    use cortexkit_role_compaction::read::SessionRef;
    let Some(server) = LocalNats::start().await else {
        return;
    };
    let (bus, provider) = counted_local_bus(server.addr, server.addr, None, false);
    let connection = bus
        .session()
        .await
        .unwrap()
        .connection
        .as_ref()
        .unwrap()
        .clone();
    let mut socket = connection.connection_state();
    connection.close(Duration::from_secs(1)).await.unwrap();
    closed(&mut socket).await;
    enter_renewal_window(&bus, server.addr).await;
    provider
        .script
        .lock()
        .unwrap()
        .renewals
        .extend(std::iter::repeat_n(
            CredentialError::Transport("timeout".into()),
            31,
        ));
    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    let wake = Arc::new(tokio::sync::Notify::new());
    db.wake_on_attribution_facts(wake.clone());
    let purpose = Purpose::summary(&SessionRef::new("broca", "pi", "ses_head"), None, None);
    let attribution = Attribution {
        db: &db,
        purpose: &purpose,
        deletion_fence: None,
    };
    let publisher = AttributionEvents::over(bus);
    tokio::time::pause();
    let start = tokio::time::Instant::now();
    // Take every commit wake and run its publish round, without relying on
    // the scheduler to coalesce wakes or slow down the producer.
    for i in 0..=30 {
        attribution.record(&SessionRef::new(
            "broca",
            "pi",
            format!("ses_head:mc-summary:{i}"),
        ));
        tokio::time::timeout(Duration::from_secs(1), wake.notified())
            .await
            .expect("the committed fact woke the publisher");
        publisher.publish(&db).await;
        tokio::time::advance(Duration::from_secs(2)).await;
    }
    let script = provider.script.lock().unwrap();
    let renew_attempts: Vec<_> = script
        .calls
        .iter()
        .skip(2)
        .map(|(call, at)| {
            assert_eq!(*call, "renew");
            (*at - start).as_secs()
        })
        .collect();
    assert_eq!(renew_attempts, [0, 6, 16, 36]);
    assert_eq!(provider.issues.load(Ordering::SeqCst), 1);
    assert_eq!(
        db.with_connection(|conn| attribution::unpublished(conn, 50))
            .unwrap()
            .len(),
        31
    );
}

async fn run_end_stream(server: &LocalNats) -> async_nats::jetstream::Context {
    run_end_stream_with_ack_wait(server, Duration::from_secs(30)).await
}

async fn run_end_stream_with_ack_wait(
    server: &LocalNats,
    ack_wait: Duration,
) -> async_nats::jetstream::Context {
    crate::tls::ensure_provider();
    let jetstream =
        async_nats::jetstream::new(async_nats::connect(server.addr.to_string()).await.unwrap());
    let account = account();
    let subjects = run_ends::SUBJECTS.map(|suffix| format!("ck.{}.{suffix}", account.account()));
    let stream = jetstream
        .create_stream(async_nats::jetstream::stream::Config {
            name: account.streams().event.clone(),
            subjects: subjects.to_vec(),
            ..Default::default()
        })
        .await
        .unwrap();
    stream
        .create_consumer(async_nats::jetstream::consumer::pull::Config {
            durable_name: Some(run_ends::DURABLE.to_owned()),
            filter_subjects: subjects.to_vec(),
            ack_wait,
            ..Default::default()
        })
        .await
        .unwrap();
    jetstream
}

async fn publish_run_end(jetstream: &async_nats::jetstream::Context, id: &str) -> String {
    let subject = format!("ck.{}.{}", account().account(), run_ends::SUBJECTS[0]);
    let mut headers = async_nats::HeaderMap::new();
    headers.insert("Nats-Msg-Id", id);
    headers.insert(
        "Ck-Content-Digest",
        ContentDigest::of_bytes(b"").to_string(),
    );
    headers.insert("session_ref", "fixture");
    jetstream
        .publish_with_headers(subject.clone(), headers, Default::default())
        .await
        .unwrap()
        .await
        .unwrap();
    subject
}

async fn bind_reader(bus: &Arc<Bus>) -> RunEndCursor {
    RunEndCursor {
        bus: bus.clone(),
        binding: bind_run_ends(bus).await.unwrap(),
    }
}

struct CountedRegisters(NatsRegisters, Arc<AtomicU64>);

#[async_trait]
impl Registers for CountedRegisters {
    async fn watch(
        &self,
        bucket: &str,
        key: &str,
    ) -> Result<Box<dyn RegisterWatch>, RegisterFailure> {
        self.1.fetch_add(1, Ordering::SeqCst);
        self.0.watch(bucket, key).await
    }
}

#[tokio::test]
async fn failed_renewal_keeps_three_watches_the_run_reader_and_docs_publisher_working() {
    use crate::entorhinal_changes::{spawn_marker, WatchState, KEY};
    use run_ends::Cursor as _;
    let Some(server) = LocalNats::start().await else {
        return;
    };
    let bucket = registry_bucket(&server).await;
    let jetstream = run_end_stream(&server).await;
    let stream = jetstream
        .get_stream(&account().streams().event)
        .await
        .unwrap();
    let mut config = stream.cached_info().config.clone();
    config.subjects.push(format!(
        "ck.{}.event.{}.docs_proposal.v1",
        account().account(),
        crate::MODULE_ID
    ));
    jetstream.update_stream(config).await.unwrap();
    let (bus, provider) = counted_local_bus(server.addr, server.addr, None, false);
    provider.freeze_pauses();
    let (_dir, handler) = health_fixture(&bus);
    let opens = Arc::new(AtomicU64::new(0));
    drop(bus.session().await.unwrap());
    let client = {
        let mut slot = bus.session.lock().await;
        let active = slot.as_mut().unwrap();
        let client = active.connection.as_ref().unwrap().clone();
        active.registers = Arc::new(CountedRegisters(
            NatsRegisters(client.clone()),
            opens.clone(),
        ));
        client
    };
    let generation = bus.generations().borrow().unwrap();
    let keys = [KEY, "fleet_epoch", "hub_registry"];
    let mut markers = Vec::new();
    for key in keys {
        bucket.put(key, b"one".as_slice().into()).await.unwrap();
        let (ready, mut events) = mpsc::unbounded_channel();
        let state = Arc::new(WatchState::default());
        let task = spawn_marker(bus.clone(), state.clone(), key, move || {
            ready.send(()).unwrap()
        });
        marker_event(&mut events).await;
        markers.push((key, state, events, task));
    }
    let mut reader = bind_reader(&bus).await;
    assert_eq!(reader.binding.generation, generation.id);
    let log = crate::test_log::capture();
    provider
        .script
        .lock()
        .unwrap()
        .renewals
        .extend(std::iter::repeat_n(answer("ckbus_not_ready"), 4));
    enter_renewal_window(&bus, server.addr).await;
    assert_eq!(
        bus.session_with_generation().await.unwrap().1,
        generation.id
    );
    for (key, state, events, _) in &mut markers {
        bucket.put(*key, b"two".as_slice().into()).await.unwrap();
        marker_event(events).await;
        assert!(state.is_up(), "marker {key} stayed up");
    }
    for id in ["after-renewal-refusal", "still-pulling"] {
        publish_run_end(&jetstream, id).await;
        assert_eq!(
            reader.next().await.unwrap().unwrap().id.as_deref(),
            Some(id)
        );
        reader.ack().await.unwrap();
    }
    let (proposal, id) = proposed();
    super::publish_without_heads(&DocsNotices::over(bus.clone()), &proposal.db).await;
    assert!(proposal.proposal(id).published_at.is_some());
    assert_eq!(reader.binding.generation, generation.id);
    assert_eq!(
        *bus.generations().borrow(),
        Some(generation),
        "generation and continuity unchanged"
    );
    assert_eq!(opens.load(Ordering::SeqCst), 3, "no marker reopened");
    assert_eq!(log.count("ck-mc: entorhinal changes:"), 0, "{}", log.text());
    assert_eq!(
        log.count("credential maintenance failed; keeping the working connection"),
        1,
        "{}",
        log.text()
    );
    assert_eq!(provider.calls(), ["issue", "sign", "renew"]);
    assert_bus_health(&handler, true, false).await;
    assert_eq!(bus.reachability.recorded_outage_start(), None);

    drop(markers);
    let mut state = client.connection_state();
    client.close(Duration::from_secs(1)).await.unwrap();
    closed(&mut state).await;
    assert_eq!(
        bus.session().await.err().as_deref(),
        Some("ckbus_not_ready")
    );
    assert_eq!(
        provider.calls(),
        ["issue", "sign", "renew"],
        "inside the renewal pause"
    );
    assert_bus_health(&handler, false, false).await;
    assert!(bus.reachability.recorded_outage_start().is_some());
}

#[tokio::test]
async fn the_next_run_end_pull_renews_credentials_in_the_window() {
    use run_ends::Cursor as _;
    let Some(server) = LocalNats::start().await else {
        return;
    };
    let jetstream = run_end_stream(&server).await;
    let bus = local_bus(server.addr);
    let mut reader = bind_reader(&bus).await;
    assert_eq!(reader.binding.generation, 1);
    let _first = enter_renewal_window(&bus, server.addr).await;
    publish_run_end(&jetstream, "renew-by-pull").await;
    assert_eq!(
        reader.next().await.unwrap().unwrap().id.as_deref(),
        Some("renew-by-pull")
    );
    assert_eq!(reader.binding.generation, 2);
    reader.ack().await.unwrap();
}

#[tokio::test]
async fn an_unconfirmed_ack_is_reported_and_the_same_event_is_redelivered() {
    use run_ends::Cursor as _;
    let Some(server) = LocalNats::start().await else {
        return;
    };
    let jetstream = run_end_stream_with_ack_wait(&server, Duration::from_millis(100)).await;
    let bus = local_bus(server.addr);
    let mut reader = bind_reader(&bus).await;
    publish_run_end(&jetstream, "old-delivery").await;
    let original = reader.next().await.unwrap().unwrap();
    assert_eq!(original.id.as_deref(), Some("old-delivery"));
    let (_, generation) = at_renewal(&bus, server.addr).await;
    assert_eq!(generation, 2);
    let mut socket = reader.binding.connection.connection_state();
    reader
        .binding
        .connection
        .close(Duration::from_secs(1))
        .await
        .unwrap();
    closed(&mut socket).await;
    assert_eq!(reader.ack().await.unwrap_err(), "nats_ack_failed");
    drop(reader);

    // The reader binds again after its outage retry. The server, not a
    // second publish, supplies the old delivery on the new connection.
    let mut reader = bind_reader(&bus).await;
    assert_eq!(reader.binding.generation, 2);
    let redelivery = tokio::time::timeout(NATS_IO, async {
        loop {
            if let Some(delivery) = reader.next().await.unwrap() {
                break delivery;
            }
            // An empty pull is a completed request, not a delivery event. Start
            // the next real pull immediately instead of sleeping to guess when
            // the server might redeliver the unacknowledged message.
        }
    })
    .await
    .expect("the same durable redelivers the unacknowledged event");
    assert_eq!(redelivery.id, original.id);
    assert_eq!(redelivery.subject, original.subject);
    reader.ack().await.unwrap();
}

#[tokio::test]
async fn a_failed_ack_stays_failed_and_the_reader_rebinds() {
    use run_ends::Cursor as _;
    let Some(server) = LocalNats::start().await else {
        return;
    };
    let jetstream = run_end_stream(&server).await;
    let bus = local_bus(server.addr);
    let mut reader = bind_reader(&bus).await;
    publish_run_end(&jetstream, "lost-ack").await;
    assert!(reader.next().await.unwrap().is_some());
    let mut socket = reader.binding.connection.connection_state();
    reader
        .binding
        .connection
        .close(Duration::from_secs(1))
        .await
        .unwrap();
    closed(&mut socket).await;
    assert_eq!(reader.ack().await.unwrap_err(), "nats_ack_failed");
    assert_eq!(reader.binding.generation, 1);
    assert!(
        bus.session.lock().await.is_some(),
        "a failed ack does not forget the credential"
    );
    assert_eq!(bind_reader(&bus).await.binding.generation, 2);
}

#[tokio::test]
async fn discarding_the_new_session_leaves_the_old_ack_in_its_grace() {
    use run_ends::Cursor as _;
    let Some(server) = LocalNats::start().await else {
        return;
    };
    let jetstream = run_end_stream(&server).await;
    let bus = local_bus(server.addr);
    let grace = bus.retirements.control_grace();
    let mut reader = bind_reader(&bus).await;
    publish_run_end(&jetstream, "in-hand").await;
    let delivery = reader.next().await.unwrap().unwrap();
    assert_eq!(delivery.id.as_deref(), Some("in-hand"));

    let (mut first, generation) = at_renewal(&bus, server.addr).await;
    assert_eq!(generation, 2);
    let second = bus.session().await.unwrap();
    let holder = second.connection.as_ref().unwrap().clone();
    let mut second_state = holder.connection_state();
    second.discard();

    assert!(
        !bus.retirements.is_stopping(),
        "discard expedited older retirements"
    );
    assert_eq!(
        *grace.plans.lock().unwrap(),
        [Some(Duration::from_secs(4)), Some(Duration::from_secs(4))]
    );
    reader
        .ack()
        .await
        .expect("discarding the next session must not interrupt this ack");
    let stream = jetstream
        .get_stream(&account().streams().event)
        .await
        .unwrap();
    let consumer: async_nats::jetstream::consumer::PullConsumer =
        stream.get_consumer(run_ends::DURABLE).await.unwrap();
    assert_eq!(
        consumer.get_info().await.unwrap().ack_floor.stream_sequence,
        1
    );

    grace.release.send_replace(true);
    closed(&mut first).await;
    closed(&mut second_state).await;
    drop(holder);
}

#[derive(Default)]
struct SnapshotGate {
    waiting: tokio::sync::Notify,
    resume: tokio::sync::Notify,
}

struct GatedRegisters {
    registers: NatsRegisters,
    gate: Arc<SnapshotGate>,
}

#[async_trait]
impl Registers for GatedRegisters {
    async fn watch(
        &self,
        bucket: &str,
        key: &str,
    ) -> Result<Box<dyn RegisterWatch>, RegisterFailure> {
        self.gate.waiting.notify_one();
        self.gate.resume.notified().await;
        self.registers.watch(bucket, key).await
    }
}

#[tokio::test]
async fn retirement_closes_the_old_connection_even_if_a_marker_cannot_move_yet() {
    use crate::entorhinal_changes::{spawn_marker, WatchState, KEY};
    let Some(server) = LocalNats::start().await else {
        return;
    };
    let bucket = registry_bucket(&server).await;
    bucket.put(KEY, b"one".as_slice().into()).await.unwrap();
    let gate = Arc::new(SnapshotGate::default());
    let bus = local_bus_with_gate(server.addr, Some(gate.clone()));
    let (change, mut events) = mpsc::unbounded_channel();
    let state = Arc::new(WatchState::default());
    let _marker = spawn_marker(bus.clone(), state.clone(), KEY, move || {
        change.send(()).unwrap()
    });
    marker_event(&mut events).await;
    let (mut first, generation) = at_renewal(&bus, server.addr).await;
    assert_eq!(generation, 2);
    tokio::time::timeout(NATS_IO, gate.waiting.notified())
        .await
        .unwrap();
    assert!(
        !state.is_up(),
        "the replacement has not delivered its snapshot"
    );
    assert_eq!(
        tokio::time::timeout(NATS_IO, bus.session_with_generation())
            .await
            .expect("the snapshot I/O does not hold the session lock")
            .unwrap()
            .1,
        2,
        "a publisher can acquire the new connection before retirement or snapshot"
    );
    // The replacement snapshot must include writes made while its request
    // was stalled.
    bucket.put(KEY, b"two".as_slice().into()).await.unwrap();
    closed(&mut first).await;
    gate.resume.notify_one();
    marker_event(&mut events).await;
    assert!(
        state.is_up(),
        "the same marker task takes over on the replacement"
    );
    bucket.put(KEY, b"three".as_slice().into()).await.unwrap();
    marker_event(&mut events).await;
}

#[tokio::test]
async fn a_failed_pull_on_a_replaced_binding_rebinds_without_an_outage() {
    use run_ends::Cursor as _;
    let Some(server) = LocalNats::start().await else {
        return;
    };
    let jetstream = run_end_stream(&server).await;
    let peer = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let bus = local_bus(peer.local_addr().unwrap());
    let (waiting, entered) = oneshot::channel();
    let (fail_pull, resume) = oneshot::channel();
    let peer = tokio::spawn(run_end_pull_peer(
        peer,
        Vec::new(),
        Some(PausedPull { waiting, resume }),
    ));
    let mut reader = bind_reader(&bus).await;
    assert_eq!(reader.binding.generation, 1);
    {
        let pull = reader.next();
        tokio::pin!(pull);
        tokio::select! {
            biased;
            _ = &mut pull => panic!("the old pull is held by the peer"),
            entered = entered => entered.unwrap(),
        }
        let (_, generation) = at_renewal(&bus, server.addr).await;
        assert_eq!(generation, 2);
        publish_run_end(&jetstream, "after-stale-failure").await;
        fail_pull.send(()).unwrap();
        let event = pull
            .await
            .unwrap()
            .expect("the same pull recovered on generation 2");
        assert_eq!(event.id.as_deref(), Some("after-stale-failure"));
    }
    assert_eq!(reader.binding.generation, 2);
    reader.ack().await.unwrap();
    peer.await.unwrap();
}

#[tokio::test]
async fn a_failed_pull_on_the_current_binding_is_reported_without_forgetting_it() {
    use run_ends::Cursor as _;
    let peer = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let bus = local_bus(peer.local_addr().unwrap());
    let (waiting, entered) = oneshot::channel();
    let (fail_pull, resume) = oneshot::channel();
    let peer = tokio::spawn(run_end_pull_peer(
        peer,
        Vec::new(),
        Some(PausedPull { waiting, resume }),
    ));
    let mut reader = bind_reader(&bus).await;
    let mut socket = reader.binding.connection.connection_state();
    let pull = reader.next();
    tokio::pin!(pull);
    tokio::select! {
        biased;
        _ = &mut pull => panic!("the old pull is held by the peer"),
        entered = entered => entered.unwrap(),
    }
    fail_pull.send(()).unwrap();
    peer.await.unwrap();
    closed(&mut socket).await;
    assert_eq!(pull.await.err().as_deref(), Some("nats_pull_failed"));
    assert!(
        bus.session.lock().await.is_some(),
        "a failed pull does not forget the credential"
    );
}

#[tokio::test]
async fn shutdown_expedites_retirement_without_waiting_for_the_current_guard() {
    let Some(server) = LocalNats::start().await else {
        return;
    };
    let bus = local_bus(server.addr);
    drop(bus.session().await.unwrap());
    let (mut first, generation) = at_renewal(&bus, server.addr).await;
    assert_eq!(generation, 2);
    let current = bus.session().await.unwrap();
    tokio::time::timeout(NATS_IO, bus.close_retiring())
        .await
        .unwrap();
    assert_eq!(*first.borrow_and_update(), NatsConnectionState::Closed);
    assert!(current.connection.is_some());
    drop(current);
    assert_eq!(
        bus.session().await.err().as_deref(),
        Some("bus_shutting_down")
    );
}

struct ClosedWatchProbe {
    inner: Box<dyn RegisterWatch>,
    ended: bool,
    polled_after_end: Arc<tokio::sync::Notify>,
}

#[async_trait]
impl RegisterWatch for ClosedWatchProbe {
    async fn next(&mut self) -> cortexkit_bus_trait::BusResult<WatchEvent> {
        if self.ended {
            self.polled_after_end.notify_one();
            // Fail the test without repeatedly polling a permanently ended watch.
            return std::future::pending().await;
        }
        let event = self.inner.next().await;
        self.ended = event.is_err();
        event
    }

    fn has_snapshot(&self) -> bool {
        self.inner.has_snapshot()
    }
}

struct ProbedRegisters(NatsRegisters, Arc<tokio::sync::Notify>);

#[async_trait]
impl Registers for ProbedRegisters {
    async fn watch(
        &self,
        bucket: &str,
        key: &str,
    ) -> Result<Box<dyn RegisterWatch>, RegisterFailure> {
        Ok(Box::new(ClosedWatchProbe {
            inner: self.0.watch(bucket, key).await?,
            ended: false,
            polled_after_end: self.1.clone(),
        }))
    }
}

#[tokio::test]
async fn a_closed_marker_with_no_live_replacement_backs_off_instead_of_polling_again() {
    use crate::entorhinal_changes::{spawn_marker, WatchState, BUCKET, KEY, OWNER};
    let Some(server) = LocalNats::start().await else {
        return;
    };
    let bucket = registry_bucket(&server).await;
    bucket.put(KEY, b"one".as_slice().into()).await.unwrap();
    let bus = local_bus(server.addr);
    let mut raw = bus
        .session()
        .await
        .unwrap()
        .watch(OWNER, BUCKET, KEY)
        .await
        .unwrap();
    assert!(matches!(
        raw.next().await.unwrap(),
        WatchEvent::Snapshot { .. }
    ));
    let polled_after_end = Arc::new(tokio::sync::Notify::new());
    {
        let mut slot = bus.session.lock().await;
        let session = slot.as_mut().unwrap();
        session.registers = Arc::new(ProbedRegisters(
            NatsRegisters(session.connection.as_ref().unwrap().clone()),
            polled_after_end.clone(),
        ));
    }
    let (change, mut events) = mpsc::unbounded_channel();
    let state = Arc::new(WatchState::default());
    let _marker = spawn_marker(bus.clone(), state.clone(), KEY, move || {
        change.send(()).unwrap()
    });
    marker_event(&mut events).await;
    let mut first = enter_renewal_window(&bus, server.addr).await;
    let (second, generation) = bus.session_with_generation().await.unwrap();
    assert_eq!(generation, 2);
    // Install and discard the replacement without letting the marker see it.
    second.discard();
    assert_eq!(*bus.generations().borrow(), None);
    closed(&mut first).await;

    assert!(tokio::time::timeout(NATS_IO, raw.next())
        .await
        .unwrap()
        .is_err());
    tokio::select! {
        biased;
        result = raw.next() => assert!(result.is_err()),
        () = std::future::ready(()) => panic!("expected the ended NATS watch to fail immediately again"),
    }

    bucket.put(KEY, b"two".as_slice().into()).await.unwrap();
    tokio::select! {
        biased;
        () = polled_after_end.notified() => panic!("marker polled the ended watch again"),
        event = tokio::time::timeout(NATS_IO, events.recv()) => {
            assert_eq!(event.expect("the marker retries and reads the new snapshot"), Some(()));
        }
    }
    assert_eq!(bus.generation(), 3);
    assert!(state.is_up());
}

#[tokio::test]
async fn a_discard_during_the_replacement_snapshot_recovers_after_backoff() {
    use crate::entorhinal_changes::{spawn_marker, WatchState, KEY};
    let Some(server) = LocalNats::start().await else {
        return;
    };
    let bucket = registry_bucket(&server).await;
    bucket.put(KEY, b"one".as_slice().into()).await.unwrap();
    let gate = Arc::new(SnapshotGate::default());
    let bus = local_bus_with_gate(server.addr, Some(gate.clone()));
    let (change, mut events) = mpsc::unbounded_channel();
    let state = Arc::new(WatchState::default());
    let _marker = spawn_marker(bus.clone(), state.clone(), KEY, move || {
        change.send(()).unwrap()
    });
    marker_event(&mut events).await;
    let log = crate::test_log::capture();
    let (_, generation) = at_renewal(&bus, server.addr).await;
    assert_eq!(generation, 2);
    tokio::time::timeout(NATS_IO, gate.waiting.notified())
        .await
        .unwrap();

    // The snapshot request is held while a third session is installed and
    // discarded. Opening the watch must not keep that session locked.
    let mut second = tokio::time::timeout(NATS_IO, enter_renewal_window(&bus, server.addr))
        .await
        .expect("the snapshot I/O does not hold the session lock");
    let (third, generation) = bus.session_with_generation().await.unwrap();
    assert_eq!(generation, 3);
    third.discard();
    bucket.put(KEY, b"two".as_slice().into()).await.unwrap();
    gate.resume.notify_one();
    marker_event(&mut events).await;
    assert_eq!(bus.generation(), 4);
    assert!(state.is_up());
    closed(&mut second).await;
    let text = log.text();
    let marker_lines: Vec<_> = text
        .lines()
        .filter(|line| {
            line.contains("no watch on the registry marker")
                || line.contains("watching the registry marker")
        })
        .collect();
    assert_eq!(marker_lines.len(), 2, "{text}");
    assert!(
        marker_lines[0].trim_start().starts_with("WARN")
            && marker_lines[0].contains("no watch on the registry marker"),
        "{text}"
    );
    assert!(
        marker_lines[1].trim_start().starts_with("INFO")
            && marker_lines[1].contains("watching the registry marker"),
        "{text}"
    );
}

#[tokio::test]
async fn a_replacement_snapshot_without_the_marker_reports_absence_and_the_returning_value() {
    use crate::entorhinal_changes::{spawn_marker, WatchState, KEY};
    let Some(server) = LocalNats::start().await else {
        return;
    };
    let bucket = registry_bucket(&server).await;
    bucket.put(KEY, b"one".as_slice().into()).await.unwrap();
    let bus = local_bus(server.addr);
    let (change, mut events) = mpsc::unbounded_channel();
    let state = Arc::new(WatchState::default());
    let _marker = spawn_marker(bus.clone(), state.clone(), KEY, move || {
        change.send(()).unwrap()
    });
    marker_event(&mut events).await;

    enter_renewal_window(&bus, server.addr).await;
    let (guard, generation) = bus.session_with_generation().await.unwrap();
    assert_eq!(generation, 2);
    // The marker cannot acquire the replacement session until both writes finish.
    bucket.put(KEY, b"two".as_slice().into()).await.unwrap();
    bucket.delete(KEY).await.unwrap();
    drop(guard);
    marker_event(&mut events).await;
    assert!(state.is_up());
    bucket.put(KEY, b"one".as_slice().into()).await.unwrap();
    marker_event(&mut events).await;
}
