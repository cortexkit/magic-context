use std::{
    collections::HashMap,
    net::TcpListener,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::Duration,
};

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
use mc_share_nats::{Dial, NatsHub};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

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
    monitor: u16,
    pub port: u16,
}

const BOXES: usize = 5;

struct Broker {
    binary: PathBuf,
    root: tempfile::TempDir,
    child: Option<Child>,
    port: u16,
    ready_as: &'static str,
}

impl Server {
    pub async fn new(binary: PathBuf, remove_grant: Option<&str>) -> Self {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let leaf_port = free_port();
        let monitor = free_port();
        let mut leaf_users = Vec::new();
        let mut accounts = Vec::new();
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
            let account = format!("fed_{}", box_id(index));
            accounts.push(format!(
                "{account}: {{ jetstream: enabled, users: [{{ user: box{index}, password: box{index}, permissions: {{ publish: {{ allow: {}, deny: {} }}, subscribe: {{ allow: {}, deny: {} }} }} }}] }}",
                serde_json::to_string(&allow).unwrap(),
                serde_json::to_string(&denies[Operation::Publish.as_str()]).unwrap(),
                serde_json::to_string(&grant.subscribe).unwrap(),
                serde_json::to_string(&denies[Operation::Subscribe.as_str()]).unwrap(),
            ));
            let leaf = leaf_user_grant(&box_id(index), &hub_name);
            leaf_users.push(format!(
                "{{ user: leaf{index}, password: leaf{index}, account: HUB, permissions: {{ publish: {}, subscribe: {} }} }}",
                serde_json::to_string(&leaf.publish).unwrap(),
                serde_json::to_string(&leaf.subscribe).unwrap(),
            ));
        }
        let mut hub_server = Broker::new(binary.clone(), HUB_DOMAIN, "admin", format!(
            "http: \"127.0.0.1:{monitor}\"\naccounts {{ HUB: {{ jetstream: enabled, users: [{{user: admin, password: admin}}] }} }}\nleafnodes {{ listen: \"127.0.0.1:{leaf_port}\", no_advertise: true, authorization: {{ users: [{}] }} }}",
            leaf_users.join(",\n"),
        ));
        hub_server.start().await;
        let leaf = proxy::Proxy::new(leaf_port).await;
        let remotes = (0..BOXES).map(|index| format!(
            "{{ url: \"nats-leaf://leaf{index}:leaf{index}@127.0.0.1:{}\", account: fed_{} }}", leaf.port, box_id(index),
        )).collect::<Vec<_>>().join(",\n");
        let mut local_server = Broker::new(
            binary,
            "local",
            "box0",
            format!(
                "accounts {{ {} }}\nleafnodes {{ remotes: [{remotes}] }}",
                accounts.join("\n"),
            ),
        );
        local_server.start().await;
        let server = Self {
            port: local_server.port,
            hub_server,
            _local_server: local_server,
            leaf,
            monitor,
        };
        server.wait_leaves().await;
        server
    }

    pub async fn start(&mut self) {
        self.hub_server.start().await;
        self.wait_leaves().await;
    }

    pub async fn leaf_count(&self) -> usize {
        tokio::time::timeout(PROBE, async {
            let mut socket = tokio::net::TcpStream::connect(("127.0.0.1", self.monitor))
                .await
                .unwrap();
            socket
                .write_all(b"GET /leafz HTTP/1.0\r\n\r\n")
                .await
                .unwrap();
            let mut response = String::new();
            socket.read_to_string(&mut response).await.unwrap();
            let (_, body) = response.split_once("\r\n\r\n").unwrap();
            serde_json::from_str::<serde_json::Value>(body).unwrap()["leafnodes"]
                .as_u64()
                .unwrap() as usize
        })
        .await
        .expect("hub did not answer /leafz")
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
        let client = login("admin", self.hub_server.port).await.unwrap();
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
        hub(self.port, index)
    }
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

pub async fn login(user: &str, port: u16) -> Result<async_nats::Client, async_nats::ConnectError> {
    ConnectOptions::with_user_and_password(user.into(), user.into())
        .connect(address(port))
        .await
}

impl Broker {
    fn new(binary: PathBuf, domain: &str, ready_as: &'static str, extra: String) -> Self {
        let root = tempfile::tempdir().unwrap();
        let port = free_port();
        std::fs::write(root.path().join("server.conf"), format!(
            "listen: \"127.0.0.1:{port}\"\nmax_control_line: 65536\njetstream {{ store_dir: {:?}, domain: {domain} }}\n{extra}\n",
            root.path().join("jetstream"),
        )).unwrap();
        Self {
            binary,
            root,
            child: None,
            port,
            ready_as,
        }
    }

    async fn start(&mut self) {
        assert!(self.child.is_none());
        let log = std::fs::File::create(self.root.path().join("server.log")).unwrap();
        self.child = Some(
            Command::new(&self.binary)
                .arg("-c")
                .arg(self.root.path().join("server.conf"))
                .stdout(Stdio::null())
                .stderr(log)
                .spawn()
                .unwrap(),
        );
        tokio::time::timeout(PROBE, async {
            loop {
                if let Some(status) = self.child.as_mut().unwrap().try_wait().unwrap() {
                    panic!(
                        "nats-server exited {status}: {}",
                        std::fs::read_to_string(self.root.path().join("server.log")).unwrap()
                    );
                }
                if let Ok(client) = login(self.ready_as, self.port).await {
                    if client.flush().await.is_ok() {
                        break;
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

pub fn hub(port: u16, index: usize) -> NatsHub {
    NatsHub::new(box_id(index), move || {
        Ok(Dial {
            address: address(port),
            options: ConnectOptions::with_user_and_password(
                format!("box{index}"),
                format!("box{index}"),
            ),
        })
    })
}

pub async fn connect(hub: &mut impl Hub) -> mc_share::hub::SessionId {
    hub.connect()
        .await
        .unwrap_or_else(|error: Unavailable| panic!("connecting to test hub: {error:?}"))
}
