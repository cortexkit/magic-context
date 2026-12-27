use std::net::Ipv4Addr;
use std::time::Duration;

use rustls::NamedGroup::{self, X25519, X25519MLKEM768};
use tokio::io::AsyncReadExt;
use tokio::net::TcpListener;

// Reqwest doesn't expose its TLS config. Read what the real connector sends
// instead; the listener never needs a certificate or to complete a handshake.
async fn offered_groups(listener: TcpListener) -> Vec<NamedGroup> {
    let (mut socket, _) = listener.accept().await.unwrap();
    let mut acceptor = rustls::server::Acceptor::default();
    let mut buffer = [0; 4096];
    loop {
        let length = socket.read(&mut buffer).await.unwrap();
        assert_ne!(length, 0, "client closed before sending its ClientHello");
        let mut bytes = &buffer[..length];
        while !bytes.is_empty() {
            assert_ne!(acceptor.read_tls(&mut bytes).unwrap(), 0);
            if let Some(accepted) = acceptor.accept().map_err(|(err, _)| err).unwrap() {
                return accepted.client_hello().named_groups().unwrap().to_vec();
            }
        }
    }
}

#[tokio::test]
async fn http_client_prefers_hybrid_tls_with_x25519_fallback() {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let endpoint = format!("https://{}", listener.local_addr().unwrap());
    let client = crate::embedding::client_for(&endpoint).unwrap();
    let groups = tokio::select! {
        groups = offered_groups(listener) => groups,
        result = client.head(&endpoint).send() => panic!("HTTP client ended before ClientHello: {result:?}"),
        () = tokio::time::sleep(Duration::from_secs(5)) => panic!("no HTTP ClientHello"),
    };
    assert_eq!(groups.first(), Some(&X25519MLKEM768));
    assert!(groups.contains(&X25519));
}

/// A certificate authority and a certificate for 127.0.0.1 that it signed.
fn authority() -> (String, rustls::ServerConfig) {
    use rcgen::{BasicConstraints, CertificateParams, IsCa, Issuer, KeyPair};

    crate::tls::ensure_provider();
    let mut params = CertificateParams::new(vec![]).unwrap();
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let key = KeyPair::generate().unwrap();
    let root = params.self_signed(&key).unwrap().pem();
    let issuer = Issuer::new(params, key);
    let key = KeyPair::generate().unwrap();
    let certificate = CertificateParams::new(vec!["127.0.0.1".into()])
        .unwrap()
        .signed_by(&key, &issuer)
        .unwrap();
    let config = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(
            vec![certificate.der().clone()],
            rustls::pki_types::PrivatePkcs8KeyDer::from(key.serialize_der()).into(),
        )
        .unwrap();
    (root, config)
}

/// The computer's list is read once per process and `SSL_CERT_FILE` stands for
/// it, so each case asks from a process of its own.
#[tokio::test]
async fn an_issuer_only_the_computer_knows_is_accepted_and_an_unknown_one_is_not() {
    use std::io::{Read, Write};

    const ENDPOINT: &str = "MC_TEST_TLS_ENDPOINT";
    if let Ok(endpoint) = std::env::var(ENDPOINT) {
        let client = crate::embedding::client_for(&endpoint).unwrap();
        let answer = client.get(&endpoint).send().await;
        println!("answered: {}", answer.is_ok());
        return;
    }

    let (known, config) = authority();
    let (unknown, _) = authority();
    let config = std::sync::Arc::new(config);
    let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let endpoint = format!("https://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for socket in listener.incoming() {
            let connection = rustls::ServerConnection::new(config.clone()).unwrap();
            let mut stream = rustls::StreamOwned::new(connection, socket.unwrap());
            if stream.read(&mut [0; 4096]).is_ok_and(|length| length > 0) {
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                );
                let _ = stream.flush();
            }
        }
    });

    let folder = tempfile::tempdir().unwrap();
    let (_, test) = concat!(
        module_path!(),
        "::an_issuer_only_the_computer_knows_is_accepted_and_an_unknown_one_is_not"
    )
    .split_once("::")
    .unwrap();
    for (list, answered) in [(known, true), (unknown, false)] {
        let file = folder.path().join("list.pem");
        std::fs::write(&file, list).unwrap();
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", test, "--nocapture"])
            .env(ENDPOINT, &endpoint)
            .env("SSL_CERT_FILE", &file)
            .env_remove("SSL_CERT_DIR")
            .output()
            .unwrap();
        let output = String::from_utf8_lossy(&child.stdout);
        assert!(
            output.contains(&format!("answered: {answered}")),
            "{output}{}",
            String::from_utf8_lossy(&child.stderr)
        );
    }
}

/// The variables belong to the whole process, so the requests run in one of
/// their own.
#[tokio::test]
async fn remote_endpoints_take_the_computers_proxy_and_local_ones_do_not() {
    use std::io::{BufRead, BufReader, Write};

    const LOCAL: &str = "MC_TEST_LOCAL_ENDPOINT";
    if let Ok(local) = std::env::var(LOCAL) {
        for endpoint in [
            "http://embedding.invalid",
            "https://embedding.invalid",
            &local,
        ] {
            let client = crate::embedding::client_for(endpoint).unwrap();
            let answer = client.get(format!("{endpoint}/v1")).send().await;
            println!("answered: {}", answer.is_ok());
        }
        return;
    }

    // Answers each request and keeps its first line.
    fn server(answer: &'static str) -> (String, std::sync::mpsc::Receiver<String>) {
        let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (send, asked) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for socket in listener.incoming() {
                let mut socket = socket.unwrap();
                let mut lines = BufReader::new(socket.try_clone().unwrap()).lines();
                let _ = send.send(lines.next().unwrap().unwrap());
                while lines
                    .next()
                    .is_some_and(|line| line.is_ok_and(|line| !line.is_empty()))
                {}
                let _ = write!(
                    socket,
                    "HTTP/1.1 {answer}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                );
            }
        });
        (url, asked)
    }
    let (proxy, through_proxy) = server("403 Forbidden");
    let (local, direct) = server("200 OK");

    let mut child = std::process::Command::new(std::env::current_exe().unwrap());
    for name in ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "NO_PROXY"] {
        child.env_remove(name).env_remove(name.to_lowercase());
    }
    let (_, test) = concat!(
        module_path!(),
        "::remote_endpoints_take_the_computers_proxy_and_local_ones_do_not"
    )
    .split_once("::")
    .unwrap();
    let child = child
        .args(["--exact", test, "--nocapture"])
        .env(LOCAL, &local)
        .env("ALL_PROXY", &proxy)
        .output()
        .unwrap();
    let output = String::from_utf8_lossy(&child.stdout);
    let answers: Vec<_> = output
        .lines()
        .filter_map(|line| line.split_once("answered: "))
        .map(|(_, answer)| answer)
        .collect();
    // The refused `https` request never goes round the proxy. Over `http` the
    // proxy's refusal is an ordinary response.
    assert_eq!(answers, ["true", "false", "true"], "{output}");
    assert_eq!(
        through_proxy.try_iter().collect::<Vec<_>>(),
        [
            "GET http://embedding.invalid/v1 HTTP/1.1",
            "CONNECT embedding.invalid:443 HTTP/1.1"
        ]
    );
    assert_eq!(direct.try_iter().collect::<Vec<_>>(), ["GET /v1 HTTP/1.1"]);
}

#[tokio::test]
async fn nats_client_builds_tls_with_both_providers_linked() {
    use cortexkit_bus_nats::{ConnectConfig, NatsConnection};

    crate::tls::ensure_provider();
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let url = format!("tls://{}", listener.local_addr().unwrap());
    let connection = NatsConnection::connect(
        url,
        async_nats::ConnectOptions::new().tls_first(),
        ConnectConfig::new("UTEST").unwrap(),
    );
    let groups = tokio::select! {
        groups = offered_groups(listener) => groups,
        result = connection => panic!("bus client ended before ClientHello: {:?}", result.err()),
        () = tokio::time::sleep(Duration::from_secs(5)) => panic!("no bus ClientHello"),
    };
    assert_eq!(groups.first(), Some(&X25519MLKEM768));
}

#[test]
#[ignore = "requires internet access to models.cortexkit.io"]
fn models_endpoint_negotiates_hybrid_tls() {
    use std::io::{BufRead, BufReader, Write};
    use std::net::{TcpStream, ToSocketAddrs};
    use std::sync::Arc;

    const HOST: &str = "models.cortexkit.io";
    const TIMEOUT: Duration = Duration::from_secs(10);

    crate::tls::ensure_provider();
    let roots = rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let config = rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let mut tls =
        rustls::ClientConnection::new(Arc::new(config), HOST.try_into().unwrap()).unwrap();
    let mut socket = (HOST, 443)
        .to_socket_addrs()
        .unwrap()
        .find_map(|addr| TcpStream::connect_timeout(&addr, TIMEOUT).ok())
        .expect("models endpoint TCP connection");
    socket.set_read_timeout(Some(TIMEOUT)).unwrap();
    socket.set_write_timeout(Some(TIMEOUT)).unwrap();
    tls.complete_io(&mut socket).unwrap();
    let group = tls.negotiated_key_exchange_group().unwrap().name();
    println!("{HOST}: negotiated {group:?}");
    assert_eq!(group, X25519MLKEM768);

    let mut https = rustls::Stream::new(&mut tls, &mut socket);
    write!(
        https,
        "HEAD / HTTP/1.1\r\nHost: {HOST}\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    https.flush().unwrap();
    let mut status = String::new();
    BufReader::new(https).read_line(&mut status).unwrap();
    assert!(status.starts_with("HTTP/1.1 "), "{status:?}");
    println!("HEAD /: {}", status.trim_end());
}
