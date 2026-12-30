//! Isolated hub and local NATS brokers using the deployed scoped grants.
//! Credentials and JetStream files live in disposable test directories.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering::Relaxed},
        Arc,
    },
    time::Duration,
};

use crate::{Dial, NatsHub};
use async_nats::{
    jetstream::{self, stream},
    ConnectOptions,
};
use cortexkit_bus_naming::{
    federation::{
        hub_memory_box_streams, hub_module_grant, leaf_user_grant, BoxId, HubName, HubStreamSpec,
        HUB_API_PREFIX, HUB_DOMAIN,
    },
    DiscardPolicy, Operation,
};
use mc_share::hub::{Hub, Unavailable};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

mod auth;
pub mod proxy;

pub const PROBE: Duration = Duration::from_secs(5);
const MODULE: &str = "magic-context";

pub fn box_id(index: usize) -> BoxId {
    BoxId::parse(&format!("{index:032x}")).unwrap()
}

pub fn executable() -> Option<PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let binary = std::env::split_paths(&path)
        .map(|path| path.join("nats-server"))
        .find(|path| path.is_file());
    assert!(
        binary.is_some() || std::env::var_os("MC_REQUIRE_NATS_SERVER").is_none(),
        "install the pinned nats-server with scripts/ci/install-nats-server.sh"
    );
    if binary.is_none() {
        use std::io::Write;
        let _ = writeln!(std::io::stderr(), "skipped: nats-server is not on PATH");
    }
    binary
}

pub struct Server {
    hub_server: Broker,
    _local_server: Broker,
    pub leaf: proxy::Proxy,
    modules: Vec<ConnectOptions>,
    refused: Vec<Arc<AtomicBool>>,
    pub port: u16,
}

const BOXES: usize = 5;

struct Broker {
    binary: PathBuf,
    root: tempfile::TempDir,
    child: Option<Child>,
    port: u16,
    monitor: Option<u16>,
    ready_as: ConnectOptions,
}

#[derive(Deserialize)]
struct BoundPorts {
    nats: Vec<String>,
    #[serde(default)]
    monitoring: Vec<String>,
}

fn listener_port(url: &str) -> u16 {
    url.rsplit_once(':').unwrap().1.parse().unwrap()
}

impl Server {
    pub async fn new(binary: PathBuf, remove_grant: Option<&str>) -> Self {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let hub_operator = auth::Operator::new();
        let hub_account = auth::Account::new("hub", true);
        let administrator = hub_account.credential("admin", json!({}), json!({}));
        let local_operator = auth::Operator::new();
        let mut local_accounts = Vec::new();
        let mut modules = Vec::new();
        let mut leaf_users = Vec::new();
        let hub_name = HubName::parse("0123456789abcdef").unwrap();
        for index in 0..BOXES {
            let grant = hub_module_grant(&box_id(index), MODULE).unwrap();
            let mut allow = grant.publish;
            if let Some(subject) = remove_grant {
                let before = allow.len();
                allow.retain(|allowed| allowed != subject);
                assert_eq!(before, allow.len() + 1);
            }
            let mut denies: HashMap<_, Vec<_>> = HashMap::new();
            for entry in grant.denies {
                denies
                    .entry(entry.operation.as_str())
                    .or_default()
                    .push(entry.subject);
            }
            let account = auth::Account::new(&format!("fed_{}", box_id(index)), true);
            let login = account.credential(
                MODULE,
                json!({"allow":allow,"deny":denies[Operation::Publish.as_str()]}),
                json!({"allow":grant.subscribe,"deny":denies[Operation::Subscribe.as_str()]}),
            );
            modules.push(ConnectOptions::with_credentials(&login).unwrap());
            local_accounts.push(account);
            let leaf = leaf_user_grant(&box_id(index), &hub_name);
            leaf_users.push(hub_account.credential(
                &format!("leaf{index}"),
                json!({"allow":leaf.publish}),
                json!({"allow":leaf.subscribe}),
            ));
        }
        let mut hub_server = Broker::new(
            binary.clone(),
            HUB_DOMAIN,
            ConnectOptions::with_credentials(&administrator).unwrap(),
            |root| {
                let authentication = hub_operator.config(root, &[hub_account]);
                format!("{authentication}\nhttp: \"127.0.0.1:-1\"\nleafnodes {{ listen: \"127.0.0.1:-1\", no_advertise: true }}")
            },
        );
        hub_server.start().await;
        let leaf = proxy::Proxy::leaf(hub_server.leaf_port().await).await;
        let mut local_server = Broker::new(binary, "local", modules[0].clone(), |root| {
            let remotes = local_accounts
                .iter()
                .zip(leaf_users)
                .enumerate()
                .map(|(index, (account, login))| {
                    let path = root.join(format!("leaf{index}.creds"));
                    std::fs::write(&path, login).unwrap();
                    format!(
                        "{{ url: \"nats-leaf://127.0.0.1:{}\", credentials: {:?}, account: {} }}",
                        leaf.port,
                        path,
                        account.public_key()
                    )
                })
                .collect::<Vec<_>>()
                .join(",\n");
            let authentication = local_operator.config(root, &local_accounts);
            format!("{authentication}\nleafnodes {{ remotes: [{remotes}] }}")
        });
        local_server.start().await;
        let server = Self {
            port: local_server.port,
            hub_server,
            _local_server: local_server,
            leaf,
            modules,
            refused: (0..BOXES)
                .map(|_| Arc::new(AtomicBool::new(false)))
                .collect(),
        };
        server.wait_leaves().await;
        server
    }

    pub async fn start(&mut self) {
        self.hub_server.start().await;
        self.leaf
            .set_backend(Some(self.hub_server.leaf_port().await));
        self.wait_leaves().await;
    }

    pub async fn leaf_count(&self) -> usize {
        self.hub_server.monitoring("/leafz").await["leafnodes"]
            .as_u64()
            .unwrap() as usize
    }

    pub async fn wait_leaves(&self) {
        tokio::time::timeout(PROBE, async {
            while self.leaf_count().await != BOXES {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("leaf links did not become ready");
    }

    pub fn stop(&mut self) {
        self.leaf.set_backend(None);
        self.hub_server.stop();
    }

    pub fn save(&self) {
        assert!(self.hub_server.child.is_none());
        let saved = self.hub_server.root.path().join("saved");
        if saved.exists() {
            std::fs::remove_dir_all(&saved).unwrap();
        }
        copy_tree(&self.hub_server.root.path().join("jetstream"), &saved);
    }

    pub fn replace_data(&self, restore: bool) {
        assert!(self.hub_server.child.is_none());
        let data = self.hub_server.root.path().join("jetstream");
        std::fs::remove_dir_all(&data).unwrap();
        if restore {
            copy_tree(&self.hub_server.root.path().join("saved"), &data);
        }
    }

    pub async fn admin(&self) -> jetstream::Context {
        let client = self.hub_server.client().await.unwrap();
        jetstream::with_prefix(client, HUB_API_PREFIX)
    }

    pub async fn provision(&self, box_capacity: Option<i64>, file_capacity: Option<i64>) {
        let admin = self.admin().await;
        for (spec, capacity) in hub_memory_box_streams()
            .into_iter()
            .zip([box_capacity, file_capacity])
        {
            let mut config = stream_config(spec);
            if let Some(capacity) = capacity {
                config.max_bytes = capacity;
            }
            admin.create_stream(config).await.unwrap();
        }
    }

    pub fn hub(&self, index: usize) -> NatsHub {
        self.hub_at(self.port, index)
    }

    pub fn hub_at(&self, port: u16, index: usize) -> NatsHub {
        let options = self.module_options(index);
        let refused = self.refused[index].clone();
        let invalid = ConnectOptions::with_user_and_password("refused".into(), "refused".into());
        NatsHub::new(box_id(index), move || {
            Ok(Dial {
                address: address(port),
                options: if refused.load(Relaxed) {
                    invalid.clone()
                } else {
                    options.clone()
                },
            })
        })
    }

    /// Make this box's next adapter dials use invalid credentials, or restore
    /// its scoped login. Already established sessions are not affected.
    pub fn refuse_login(&self, index: usize, refuse: bool) {
        self.refused[index].store(refuse, Relaxed);
    }

    pub fn module_options(&self, index: usize) -> ConnectOptions {
        self.modules[index].clone()
    }
}

impl Broker {
    fn new(
        binary: PathBuf,
        domain: &str,
        ready_as: ConnectOptions,
        config: impl FnOnce(&Path) -> String,
    ) -> Self {
        let root = tempfile::tempdir().unwrap();
        let extra = config(root.path());
        // Let NATS hold its own dynamically assigned ports. Releasing a
        // probe socket before spawn lets another process claim the port.
        std::fs::write(root.path().join("server.conf"), format!(
            "listen: \"127.0.0.1:-1\"\nmax_control_line: 65536\njetstream {{ store_dir: {:?}, domain: {domain} }}\n{extra}\n",
            root.path().join("jetstream"),
        )).unwrap();
        Self {
            binary,
            root,
            child: None,
            port: 0,
            monitor: None,
            ready_as,
        }
    }

    async fn client(&self) -> Result<async_nats::Client, async_nats::ConnectError> {
        self.ready_as.clone().connect(address(self.port)).await
    }

    async fn monitoring(&self, path: &str) -> Value {
        tokio::time::timeout(PROBE, async {
            let mut socket = tokio::net::TcpStream::connect(("127.0.0.1", self.monitor.unwrap()))
                .await
                .unwrap();
            socket
                .write_all(format!("GET {path} HTTP/1.0\r\n\r\n").as_bytes())
                .await
                .unwrap();
            let mut response = String::new();
            socket.read_to_string(&mut response).await.unwrap();
            let (_, body) = response.split_once("\r\n\r\n").unwrap();
            serde_json::from_str(body).unwrap()
        })
        .await
        .unwrap_or_else(|_| panic!("hub did not answer {path}"))
    }

    async fn leaf_port(&self) -> u16 {
        // The ports file omits the leaf listener; /varz reports the bound port.
        tokio::time::timeout(PROBE, async {
            loop {
                if let Some(port) = self.monitoring("/varz").await["leaf"]["port"]
                    .as_u64()
                    .filter(|port| *port != 0)
                {
                    return u16::try_from(port).unwrap();
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("hub did not publish its leaf listener port")
    }

    fn ports_file(&self, pid: u32) -> PathBuf {
        let binary = self.binary.file_name().unwrap().to_string_lossy();
        self.root.path().join(format!("{binary}_{pid}.ports"))
    }

    async fn start(&mut self) {
        assert!(self.child.is_none());
        let log = std::fs::File::create(self.root.path().join("server.log")).unwrap();
        let child = Command::new(&self.binary)
            .arg("-c")
            .arg(self.root.path().join("server.conf"))
            .arg("--ports_file_dir")
            .arg(self.root.path())
            .stdout(Stdio::null())
            .stderr(log)
            .spawn()
            .unwrap();
        let ports_file = self.ports_file(child.id());
        self.child = Some(child);
        self.port = 0;
        self.monitor = None;
        tokio::time::timeout(PROBE, async {
            loop {
                if let Some(status) = self.child.as_mut().unwrap().try_wait().unwrap() {
                    panic!(
                        "nats-server exited {status}: {}",
                        std::fs::read_to_string(self.root.path().join("server.log")).unwrap()
                    );
                }
                if self.port == 0 {
                    if let Ok(bytes) = std::fs::read(&ports_file) {
                        if let Ok(ports) = serde_json::from_slice::<BoundPorts>(&bytes) {
                            self.port = listener_port(&ports.nats[0]);
                            self.monitor = ports.monitoring.first().map(|url| listener_port(url));
                        }
                    }
                }
                if self.port != 0 {
                    if let Ok(client) = self.client().await {
                        if client.flush().await.is_ok() {
                            break;
                        }
                    }
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("nats-server did not start");
    }

    fn stop(&mut self) {
        if let Some(mut child) = self.child.take() {
            // SIGKILL is intentional: the server must recover its file store
            // without a graceful connection drain.
            let _ = child.kill();
            child.wait().unwrap();
            let _ = std::fs::remove_file(self.ports_file(child.id()));
        }
    }
}

impl Drop for Broker {
    fn drop(&mut self) {
        self.stop();
    }
}

fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        if entry.file_type().unwrap().is_dir() {
            copy_tree(&entry.path(), &to.join(entry.file_name()));
        } else {
            std::fs::copy(entry.path(), to.join(entry.file_name())).unwrap();
        }
    }
}

pub fn stream_config(spec: HubStreamSpec) -> stream::Config {
    let stream = spec.stream;
    assert!(!stream.work_queue);
    stream::Config {
        name: stream.name,
        subjects: stream.subjects,
        storage: stream::StorageType::File,
        max_age: stream.max_age,
        max_bytes: stream.max_bytes.try_into().unwrap(),
        max_consumers: stream.max_consumers.unwrap_or(-1),
        discard: match stream.discard {
            DiscardPolicy::New => stream::DiscardPolicy::New,
            DiscardPolicy::Old => stream::DiscardPolicy::Old,
        },
        max_message_size: stream.max_message_size.unwrap_or(-1),
        max_messages_per_subject: stream.max_msgs_per_subject.unwrap_or(-1),
        duplicate_window: stream.duplicate_window.unwrap_or_default(),
        num_replicas: spec.replicas.unwrap_or(1),
        allow_direct: spec.allow_direct,
        allow_rollup: spec.allow_rollup_hdrs,
        deny_delete: spec.deny_delete,
        discard_new_per_subject: spec.discard_new_per_subject,
        // Test restores copy stopped on-disk files, so acknowledged bytes
        // must be present in those files even when the process was killed.
        persist_mode: Some(stream::PersistenceMode::Default),
        ..Default::default()
    }
}

pub fn address(port: u16) -> async_nats::ServerAddr {
    format!("nats://127.0.0.1:{port}").parse().unwrap()
}

pub async fn connect(hub: &mut impl Hub) -> mc_share::hub::SessionId {
    hub.connect()
        .await
        .unwrap_or_else(|error: Unavailable| panic!("connecting to test hub: {error:?}"))
}
