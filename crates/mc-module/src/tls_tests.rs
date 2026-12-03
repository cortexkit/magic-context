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

#[tokio::test]
async fn nats_client_builds_tls_with_both_providers_linked() {
    use cortexkit_bus_nats::{ConnectConfig, NatsConnection};

    super::ensure_provider();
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

    super::ensure_provider();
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
